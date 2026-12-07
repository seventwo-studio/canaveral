#define _POSIX_C_SOURCE 200809L
#include <arpa/inet.h>
#include <netinet/in.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/time.h>
#include <time.h>
#include <unistd.h>

static const char response[] =
    "HTTP/1.1 200 OK\r\nContent-Length: 15\r\nConnection: close\r\n\r\nhello-canaveral";
static const uint16_t port = 8080;

static int write_all(int fd, const char *bytes, size_t count) {
    while (count != 0) {
        ssize_t sent = send(fd, bytes, count, MSG_NOSIGNAL);
        if (sent <= 0) return 0;
        count -= (size_t)sent;
        bytes += sent;
    }
    return 1;
}

static void timeout(int fd) {
    const struct timeval limit = { .tv_sec = 1 };
    (void)setsockopt(fd, SOL_SOCKET, SO_RCVTIMEO, &limit, sizeof limit);
    (void)setsockopt(fd, SOL_SOCKET, SO_SNDTIMEO, &limit, sizeof limit);
}

static int serve(void) {
    for (;;) {
        int server = socket(AF_INET, SOCK_STREAM, 0);
        if (server < 0) return 1;
        const int yes = 1;
        if (setsockopt(server, SOL_SOCKET, SO_REUSEADDR, &yes, sizeof yes)) return 2;
        struct sockaddr_in local = { .sin_family = AF_INET, .sin_port = htons(port) };
        if (bind(server, (struct sockaddr *)&local, sizeof local) || listen(server, 8)) return 3;
        int served = 0;
        while (!served) {
            int client = accept(server, NULL, NULL);
            if (client < 0) return 4;
            timeout(client);
            char request[256] = {0};
            size_t received = 0;
            while (received < sizeof request - 1) {
                ssize_t count = recv(client, request + received, sizeof request - 1 - received, 0);
                if (count <= 0) break;
                received += (size_t)count;
                if (strstr(request, "\r\n\r\n") != NULL) {
                    if (received >= 6 && !memcmp(request, "GET / ", 6))
                        served = write_all(client, response, sizeof response - 1);
                    break;
                }
            }
            close(client);
        }
        // Exercise D37 by withdrawing the listener while the task stays alive.
        close(server);
        const struct timespec unready = { .tv_sec = 15 };
        (void)nanosleep(&unready, NULL);
    }
}

static int lookup(const char *name, struct in_addr *address) {
    char resolver[INET_ADDRSTRLEN];
    FILE *config = fopen("/etc/resolv.conf", "r");
    if (config == NULL) return 0;
    int parsed = fscanf(config, "nameserver %15s", resolver);
    fclose(config);
    struct sockaddr_in gateway = { .sin_family = AF_INET, .sin_port = htons(53) };
    if (parsed != 1 || inet_pton(AF_INET, resolver, &gateway.sin_addr) != 1) return 0;
    unsigned char question[128] = {0x43, 0x4e, 1, 0, 0, 1};
    size_t size = 12;
    const char *zone = strchr(name, '.');
    if (zone == NULL || strcmp(zone, ".cnv") || zone - name > 63 || zone == name) return 0;
    size_t label = (size_t)(zone - name);
    question[size++] = (unsigned char)label;
    memcpy(question + size, name, label);
    size += label;
    const unsigned char suffix[] = {3, 'c', 'n', 'v', 0, 0, 1, 0, 1};
    memcpy(question + size, suffix, sizeof suffix);
    size += sizeof suffix;
    int fd = socket(AF_INET, SOCK_DGRAM, 0);
    if (fd < 0) return 0;
    timeout(fd);
    unsigned char answer[512];
    ssize_t count = -1;
    if (!connect(fd, (struct sockaddr *)&gateway, sizeof gateway)
        && send(fd, question, size, 0) == (ssize_t)size)
        count = recv(fd, answer, sizeof answer, 0);
    close(fd);
    if (count != (ssize_t)(size + 16) || answer[0] != question[0] || answer[1] != question[1]
        || !(answer[2] & 0x80) || (answer[3] & 15) || answer[6] || answer[7] != 1
        || memcmp(answer + 12, question + 12, size - 12)
        || memcmp(answer + size, "\xc0\x0c\x00\x01\x00\x01", 6)
        || answer[size + 10] || answer[size + 11] != 4) return 0;
    memcpy(address, answer + size + 12, sizeof *address);
    return 1;
}

enum fetch_result { FETCH_OK, FETCH_DNS = 6, FETCH_TCP, FETCH_RESPONSE };

static enum fetch_result fetch(const char *name) {
    struct sockaddr_in server = { .sin_family = AF_INET, .sin_port = htons(port) };
    if (!lookup(name, &server.sin_addr)) return FETCH_DNS;
    int fd = socket(AF_INET, SOCK_STREAM, 0);
    if (fd < 0) return FETCH_TCP;
    timeout(fd);
    if (connect(fd, (struct sockaddr *)&server, sizeof server)) {
        close(fd);
        return FETCH_TCP;
    }
    const char request[] = "GET / HTTP/1.1\r\nHost: canaveral\r\nConnection: close\r\n\r\n";
    char body[sizeof response];
    size_t size = 0;
    if (write_all(fd, request, sizeof request - 1)) {
        while (size != sizeof body) {
            ssize_t count = recv(fd, body + size, sizeof body - size, 0);
            if (count <= 0) break;
            size += (size_t)count;
        }
    }
    close(fd);
    return size == sizeof response - 1 && !memcmp(body, response, size)
        ? FETCH_OK : FETCH_RESPONSE;
}

// Exit statuses of `steady`, each naming one failure. 6 to 8 are shared with
// `fetch`: no DNS answer ever, no TCP connection, no verified response.
enum steady_result { STEADY_LOOKUP_LOST = 9, STEADY_ADDRESS_CHANGED = 10 };

// Once the name first resolves, every lookup every 250 ms for `seconds` must
// return the same address, and only then is the single request sent. The
// request comes last because the server stops listening for a while after
// serving one. Lookups are made from this container's own namespace.
static int steady(const char *name, unsigned long seconds) {
    struct in_addr first, again;
    const struct timespec retry = { .tv_nsec = 100000000 };
    unsigned attempt = 0;
    while (!lookup(name, &first)) {
        if (++attempt == 120) return FETCH_DNS;
        (void)nanosleep(&retry, NULL);
    }
    const struct timespec step = { .tv_nsec = 250000000 };
    for (unsigned long sample = 0; sample < seconds * 4; ++sample) {
        (void)nanosleep(&step, NULL);
        if (!lookup(name, &again)) return STEADY_LOOKUP_LOST;
        if (again.s_addr != first.s_addr) return STEADY_ADDRESS_CHANGED;
    }
    enum fetch_result result = fetch(name);
    if (result == FETCH_DNS) return STEADY_LOOKUP_LOST;
    if (result != FETCH_OK) return result;
    const struct timespec running = { .tv_sec = 2 };
    (void)nanosleep(&running, NULL);
    return 0;
}

int main(int argc, char **argv) {
    if (argc == 2 && !strcmp(argv[1], "serve")) return serve();
    if (argc == 4 && !strcmp(argv[1], "steady")) {
        char *end = NULL;
        unsigned long seconds = strtoul(argv[3], &end, 10);
        if (end == argv[3] || *end || seconds == 0 || seconds > 600) return 5;
        return steady(argv[2], seconds);
    }
    if (argc != 3 || strcmp(argv[1], "fetch")) return 5;
    const struct timespec retry = { .tv_nsec = 100000000 };
    enum fetch_result furthest = FETCH_DNS;
    for (unsigned attempt = 0; attempt < 120; ++attempt) {
        enum fetch_result result = fetch(argv[2]);
        if (result == FETCH_OK) {
            const struct timespec running = { .tv_sec = 2 };
            (void)nanosleep(&running, NULL);
            return 0;
        }
        if (result > furthest) furthest = result;
        (void)nanosleep(&retry, NULL);
    }
    return furthest;
}
