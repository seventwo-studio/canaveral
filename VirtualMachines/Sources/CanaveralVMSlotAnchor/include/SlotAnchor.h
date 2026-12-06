#ifndef CANAVERAL_SLOT_ANCHOR_H
#define CANAVERAL_SLOT_ANCHOR_H

#include <stdbool.h>
#include <stdint.h>

typedef struct CNVSlotAnchor CNVSlotAnchor;

#define CNV_SLOT_ID_SIZE 16

CNVSlotAnchor *cnv_slot_open(const char *name);
bool cnv_slot_read(const CNVSlotAnchor *anchor, uint64_t *sequence,
                   uint8_t boot[CNV_SLOT_ID_SIZE], uint8_t journal[CNV_SLOT_ID_SIZE]);
bool cnv_slot_advance(CNVSlotAnchor *anchor, uint64_t previous, uint64_t next,
                      const uint8_t boot[CNV_SLOT_ID_SIZE], const uint8_t journal[CNV_SLOT_ID_SIZE]);
void cnv_slot_close(CNVSlotAnchor *anchor);

#endif
