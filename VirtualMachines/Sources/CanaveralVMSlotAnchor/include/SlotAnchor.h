#ifndef CANAVERAL_SLOT_ANCHOR_H
#define CANAVERAL_SLOT_ANCHOR_H

#include <stdbool.h>
#include <stdint.h>

typedef struct CNVSlotAnchor CNVSlotAnchor;

CNVSlotAnchor *cnv_slot_open(const char *name);
uint64_t cnv_slot_sequence(const CNVSlotAnchor *anchor);
bool cnv_slot_advance(CNVSlotAnchor *anchor, uint64_t previous, uint64_t next);
void cnv_slot_close(CNVSlotAnchor *anchor);

#endif
