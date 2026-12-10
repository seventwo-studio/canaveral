#include "CanaveralVMHelperPower.h"
#include <IOKit/IOMessage.h>
#include <IOKit/pwr_mgt/IOPMLib.h>
#include <dispatch/dispatch.h>
#include <stdlib.h>

struct CanaveralPowerWatch {
    io_connect_t connection;
    IONotificationPortRef port;
    io_object_t notifier;
    void *context;
    CanaveralPowerCallback callback;
};

static void power_message(void *context, io_service_t service, natural_t message, void *argument) {
    (void)service;
    CanaveralPowerWatch *watch = context;
    switch (message) {
    case kIOMessageCanSystemSleep:
        IOAllowPowerChange(watch->connection, (intptr_t)argument);
        break;
    case kIOMessageSystemWillSleep:
        watch->callback(watch->context, true, (intptr_t)argument);
        break;
    case kIOMessageSystemHasPoweredOn:
        watch->callback(watch->context, false, 0);
        break;
    }
}

CanaveralPowerWatch *canaveral_power_watch(void *context, CanaveralPowerCallback callback) {
    CanaveralPowerWatch *watch = calloc(1, sizeof(*watch));
    if (watch == NULL) return NULL;
    watch->context = context;
    watch->callback = callback;
    watch->connection = IORegisterForSystemPower(watch, &watch->port, power_message, &watch->notifier);
    if (watch->connection == 0 || watch->port == NULL) {
        if (watch->notifier != 0) IODeregisterForSystemPower(&watch->notifier);
        if (watch->port != NULL) IONotificationPortDestroy(watch->port);
        if (watch->connection != 0) IOServiceClose(watch->connection);
        free(watch);
        return NULL;
    }
    IONotificationPortSetDispatchQueue(watch->port, dispatch_get_global_queue(QOS_CLASS_USER_INITIATED, 0));
    return watch;
}

bool canaveral_power_acknowledge(CanaveralPowerWatch *watch, intptr_t acknowledgement) {
    return IOAllowPowerChange(watch->connection, acknowledgement) == kIOReturnSuccess;
}

bool canaveral_verifier_matches(const uint8_t *left, const uint8_t *right) {
    volatile uint8_t different = 0;
    for (size_t i = 0; i < 32; ++i) {
        different |= left[i] ^ right[i];
    }
    return different == 0;
}
