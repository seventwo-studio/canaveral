#include "SlotAnchor.h"
#include <fcntl.h>
#include <stdatomic.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <unistd.h>

struct CNVSlotAnchor {
    _Atomic uint64_t sequence;
    uint32_t version;
    uint8_t boot[CNV_SLOT_ID_SIZE];
    uint8_t journal[CNV_SLOT_ID_SIZE];
};

_Static_assert(ATOMIC_LLONG_LOCK_FREE == 2, "slot watermark must be process-shared and lock-free");

static const uint32_t format_version = 1;
static const uint8_t zero_id[CNV_SLOT_ID_SIZE];

CNVSlotAnchor *cnv_slot_open(const char *name) {
    long page_size = sysconf(_SC_PAGESIZE);
    if (page_size < (long)sizeof(CNVSlotAnchor)) {
        return NULL;
    }
    int fd = shm_open(name, O_CREAT | O_RDWR, 0600);
    if (fd < 0) {
        return NULL;
    }

    struct stat info;
    if (fstat(fd, &info) != 0 || info.st_uid != geteuid() || (info.st_mode & 077) != 0) {
        close(fd);
        return NULL;
    }
    // Darwin shared memory is sized once, rounded to the page size. If another
    // sizes it first, fstat below still verifies the resulting object.
    if (info.st_size == 0) {
        (void)ftruncate(fd, page_size);
    }
    if (fstat(fd, &info) != 0 || info.st_size != page_size) {
        close(fd);
        return NULL;
    }
    void *view = mmap(NULL, sizeof(CNVSlotAnchor), PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    close(fd);
    return view == MAP_FAILED ? NULL : view;
}

bool cnv_slot_read(const CNVSlotAnchor *anchor, uint64_t *sequence,
                   uint8_t boot[CNV_SLOT_ID_SIZE], uint8_t journal[CNV_SLOT_ID_SIZE]) {
    *sequence = atomic_load(&anchor->sequence);
    bool empty_boot = memcmp(anchor->boot, zero_id, sizeof(zero_id)) == 0;
    bool empty_journal = memcmp(anchor->journal, zero_id, sizeof(zero_id)) == 0;
    // The first format stored only the counter. Its identity is unbound;
    // a nonzero legacy counter can be imported only by explicit provisioning.
    bool unbound = anchor->version == 0 && empty_boot && empty_journal;
    bool bound = anchor->version == format_version && *sequence > 0 && !empty_boot && !empty_journal;
    if (!unbound && !bound) {
        return false;
    }
    memcpy(boot, anchor->boot, sizeof(anchor->boot));
    memcpy(journal, anchor->journal, sizeof(anchor->journal));
    return true;
}

bool cnv_slot_advance(CNVSlotAnchor *anchor, uint64_t previous, uint64_t next,
                      const uint8_t boot[CNV_SLOT_ID_SIZE], const uint8_t journal[CNV_SLOT_ID_SIZE]) {
    uint64_t saved;
    uint8_t saved_boot[CNV_SLOT_ID_SIZE], saved_journal[CNV_SLOT_ID_SIZE];
    if (next <= previous || !cnv_slot_read(anchor, &saved, saved_boot, saved_journal) || saved != previous ||
        memcmp(boot, zero_id, sizeof(zero_id)) == 0 || memcmp(journal, zero_id, sizeof(zero_id)) == 0) {
        return false;
    }
    if (anchor->version == format_version) {
        if (memcmp(saved_boot, boot, sizeof(saved_boot)) != 0 ||
            memcmp(saved_journal, journal, sizeof(saved_journal)) != 0) {
            return false;
        }
    } else {
        // The helper holds the host-wide file lock during all accesses.
        // An interrupted header write is invalid and blocks admission.
        memcpy(anchor->boot, boot, sizeof(anchor->boot));
        memcpy(anchor->journal, journal, sizeof(anchor->journal));
        anchor->version = format_version;
    }
    return atomic_compare_exchange_strong(&anchor->sequence, &previous, next);
}

void cnv_slot_close(CNVSlotAnchor *anchor) {
    munmap(anchor, sizeof(CNVSlotAnchor));
}
