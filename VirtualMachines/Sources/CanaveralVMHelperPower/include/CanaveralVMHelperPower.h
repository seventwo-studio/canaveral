#ifndef CANAVERAL_VM_HELPER_POWER_H
#define CANAVERAL_VM_HELPER_POWER_H
#include <stdbool.h>
#include <stdint.h>

typedef void (*CanaveralPowerCallback)(void *context, bool sleeping, intptr_t acknowledgement);
typedef struct CanaveralPowerWatch CanaveralPowerWatch;
CanaveralPowerWatch *canaveral_power_watch(void *context, CanaveralPowerCallback callback);
bool canaveral_power_acknowledge(CanaveralPowerWatch *watch, intptr_t acknowledgement);
bool canaveral_verifier_matches(const uint8_t *left, const uint8_t *right);
#endif
