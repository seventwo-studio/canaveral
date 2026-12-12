#define _POSIX_C_SOURCE 200809L
#include <arpa/inet.h>
#include <errno.h>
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

/* Task stdio is a pipe or /dev/null. send() only works on sockets. */
static int write_stdio(int fd, const char *bytes, size_t count) {
    while (count != 0) {
        ssize_t written = write(fd, bytes, count);
        if (written < 0 && errno == EINTR) continue;
        if (written <= 0) {
            if (written < 0) perror("fixture write to task stdio");
            return 0;
        }
        count -= (size_t)written;
        bytes += written;
    }
    return 1;
}

static void timeout(int fd) {
    const struct timeval limit = { .tv_sec = 1 };
    (void)setsockopt(fd, SOL_SOCKET, SO_RCVTIMEO, &limit, sizeof limit);
    (void)setsockopt(fd, SOL_SOCKET, SO_SNDTIMEO, &limit, sizeof limit);
}

static int serve(void) {
    const char ready[] = "fixture: running output\n";
    if (!write_stdio(STDOUT_FILENO, ready, sizeof ready - 1)) return 5;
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

// How one lookup ended. A silent resolver and an answer without the address
// point at different causes, so the client reports them apart.
enum lookup_result { LOOKUP_OK, LOOKUP_SILENT, LOOKUP_NO_ADDRESS };

// One A query for `name` to the first nameserver in `config`. On an answer
// without the address, `rcode` holds its response code (0 for an answer
// that was malformed or empty).
static enum lookup_result query(const char *config_path, const char *name,
                                struct in_addr *address, int *rcode) {
    *rcode = 0;
    char resolver[INET_ADDRSTRLEN];
    FILE *config = fopen(config_path, "r");
    if (config == NULL) return LOOKUP_NO_ADDRESS;
    int parsed = fscanf(config, "nameserver %15s", resolver);
    fclose(config);
    struct sockaddr_in gateway = { .sin_family = AF_INET, .sin_port = htons(53) };
    if (parsed != 1 || inet_pton(AF_INET, resolver, &gateway.sin_addr) != 1)
        return LOOKUP_NO_ADDRESS;
    unsigned char question[128] = {0x43, 0x4e, 1, 0, 0, 1};
    size_t size = 12;
    const char *zone = strchr(name, '.');
    if (zone == NULL || strcmp(zone, ".cnv") || zone - name > 63 || zone == name)
        return LOOKUP_NO_ADDRESS;
    size_t label = (size_t)(zone - name);
    question[size++] = (unsigned char)label;
    memcpy(question + size, name, label);
    size += label;
    const unsigned char suffix[] = {3, 'c', 'n', 'v', 0, 0, 1, 0, 1};
    memcpy(question + size, suffix, sizeof suffix);
    size += sizeof suffix;
    int fd = socket(AF_INET, SOCK_DGRAM, 0);
    if (fd < 0) return LOOKUP_SILENT;
    timeout(fd);
    unsigned char answer[512];
    ssize_t count = -1;
    if (!connect(fd, (struct sockaddr *)&gateway, sizeof gateway)
        && send(fd, question, size, 0) == (ssize_t)size)
        count = recv(fd, answer, sizeof answer, 0);
    close(fd);
    if (count < 4 || answer[0] != question[0] || answer[1] != question[1]
        || !(answer[2] & 0x80)) return LOOKUP_SILENT;
    *rcode = answer[3] & 15;
    if (count != (ssize_t)(size + 16) || *rcode || answer[6] || answer[7] != 1
        || memcmp(answer + 12, question + 12, size - 12)
        || memcmp(answer + size, "\xc0\x0c\x00\x01\x00\x01", 6)
        || answer[size + 10] || answer[size + 11] != 4) return LOOKUP_NO_ADDRESS;
    memcpy(address, answer + size + 12, sizeof *address);
    return LOOKUP_OK;
}

static enum lookup_result lookup(const char *name, struct in_addr *address) {
    int rcode;
    enum lookup_result result = query("/etc/resolv.conf", name, address, &rcode);
    // Task output is not collected today; this line serves a future log.
    if (result != LOOKUP_OK)
        (void)fprintf(stderr, "lookup %s: %s rcode %d\n", name,
                      result == LOOKUP_SILENT ? "silent" : "no-address", rcode);
    return result;
}

enum fetch_result { FETCH_OK, FETCH_DNS = 6, FETCH_TCP, FETCH_RESPONSE };

static enum fetch_result request(struct in_addr address) {
    struct sockaddr_in server = { .sin_family = AF_INET, .sin_port = htons(port),
                                  .sin_addr = address };
    int fd = socket(AF_INET, SOCK_STREAM, 0);
    if (fd < 0) return FETCH_TCP;
    timeout(fd);
    if (connect(fd, (struct sockaddr *)&server, sizeof server)) {
        close(fd);
        return FETCH_TCP;
    }
    const char get[] = "GET / HTTP/1.1\r\nHost: canaveral\r\nConnection: close\r\n\r\n";
    char body[sizeof response];
    size_t size = 0;
    if (write_all(fd, get, sizeof get - 1)) {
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

static enum fetch_result fetch(const char *name) {
    struct in_addr address;
    if (lookup(name, &address) != LOOKUP_OK) return FETCH_DNS;
    return request(address);
}

// Exit statuses of `steady`, each naming one failure. 6 to 8 are shared with
// `fetch`: no DNS answer ever, no TCP connection, no verified response.
enum steady_result {
    STEADY_NO_ADDRESS = 9,
    STEADY_ADDRESS_CHANGED = 10,
    STEADY_RESOLVER_SILENT = 11,
};

// Once the name first resolves, every lookup every 250 ms for `seconds` must
// return the same address, and the request goes to the address of the last
// one. The request comes last because the server stops listening for a
// while after serving one. Lookups are made from this container's own
// namespace.
static int steady(const char *name, unsigned long seconds) {
    struct in_addr first, again;
    const struct timespec retry = { .tv_nsec = 100000000 };
    unsigned attempt = 0;
    while (lookup(name, &first) != LOOKUP_OK) {
        if (++attempt == 120) return FETCH_DNS;
        (void)nanosleep(&retry, NULL);
    }
    again = first;
    const struct timespec step = { .tv_nsec = 250000000 };
    for (unsigned long sample = 0; sample <= seconds * 4; ++sample) {
        (void)nanosleep(&step, NULL);
        switch (lookup(name, &again)) {
        case LOOKUP_OK: break;
        case LOOKUP_SILENT: return STEADY_RESOLVER_SILENT;
        case LOOKUP_NO_ADDRESS: return STEADY_NO_ADDRESS;
        }
        if (again.s_addr != first.s_addr) return STEADY_ADDRESS_CHANGED;
    }
    enum fetch_result result = request(again);
    if (result != FETCH_OK) return result;
    const struct timespec running = { .tv_sec = 2 };
    (void)nanosleep(&running, NULL);
    return 0;
}

// The fixture's observer: from a namespace it joined with nsenter, look up
// `name` every 250 ms for `seconds` through the nameserver in `config`, and
// print one timestamped line per lookup, starting with `label`. Attached
// mode requires the first query to resolve within the fixture's bound.
static int watch(const char *name, unsigned long seconds, const char *config,
                 const char *label, int require_first) {
    const struct timespec step = { .tv_nsec = 250000000 };
    for (unsigned long sample = 0; sample < seconds * 4; ++sample) {
        struct timespec sent, started, done;
        struct in_addr address;
        int rcode;
        (void)clock_gettime(CLOCK_REALTIME, &sent);
        (void)clock_gettime(CLOCK_MONOTONIC, &started);
        enum lookup_result result = query(config, name, &address, &rcode);
        (void)clock_gettime(CLOCK_MONOTONIC, &done);
        char text[INET_ADDRSTRLEN] = "-";
        if (result == LOOKUP_OK) (void)inet_ntop(AF_INET, &address, text, sizeof text);
        long took = (done.tv_sec - started.tv_sec) * 1000 + (done.tv_nsec - started.tv_nsec) / 1000000;
        (void)fprintf(stderr, "%s %lld.%03ld #%lu %s rcode=%d address=%s took_ms=%ld\n",
                      label, (long long)sent.tv_sec, sent.tv_nsec / 1000000, sample,
                      result == LOOKUP_OK ? "ok"
                          : result == LOOKUP_SILENT ? "silent" : "no-address",
                      rcode, text, took);
        if (require_first && sample == 0 && (result != LOOKUP_OK || took > 250))
            return FETCH_DNS;
        (void)nanosleep(&step, NULL);
    }
    return 0;
}

static int seconds_argument(const char *text, unsigned long *seconds) {
    char *end = NULL;
    *seconds = strtoul(text, &end, 10);
    return end != text && !*end && *seconds != 0 && *seconds <= 600;
}

static int fail_with_output(void) {
    const char line[] = "fixture: known container stderr\n";
    return write_stdio(STDERR_FILENO, line, sizeof line - 1) ? 42 : 5;
}

int main(int argc, char **argv) {
    unsigned long seconds;
    if (argc == 2 && !strcmp(argv[1], "fail-with-output")) return fail_with_output();
    if (argc == 2 && !strcmp(argv[1], "serve")) return serve();
    if (argc == 4 && !strcmp(argv[1], "steady"))
        return seconds_argument(argv[3], &seconds) ? steady(argv[2], seconds) : 5;
    if ((argc == 5 || argc == 6)
        && (!strcmp(argv[1], "watch") || !strcmp(argv[1], "watch-attached")))
        return seconds_argument(argv[3], &seconds)
            ? watch(argv[2], seconds, argv[4], argc == 6 ? argv[5] : "client-dns",
                    !strcmp(argv[1], "watch-attached")) : 5;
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
