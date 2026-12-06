#include "SlotAnchor.h"
#include <fcntl.h>
#include <stdatomic.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <unistd.h>

struct CNVSlotAnchor {
    _Atomic uint64_t sequence;
};

_Static_assert(ATOMIC_LLONG_LOCK_FREE == 2, "slot watermark must be process-shared and lock-free");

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

uint64_t cnv_slot_sequence(const CNVSlotAnchor *anchor) {
    return atomic_load(&anchor->sequence);
}

bool cnv_slot_advance(CNVSlotAnchor *anchor, uint64_t previous, uint64_t next) {
    return next > previous && atomic_compare_exchange_strong(&anchor->sequence, &previous, next);
}

void cnv_slot_close(CNVSlotAnchor *anchor) {
    munmap(anchor, sizeof(CNVSlotAnchor));
}
