#define _POSIX_C_SOURCE 200809L
#include <time.h>

int main(void) {
    const struct timespec run = { .tv_sec = 120, .tv_nsec = 0 };
    return nanosleep(&run, 0) != 0;
}
