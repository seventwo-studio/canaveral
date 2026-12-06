#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <linux/netlink.h>
#include <sched.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mount.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/types.h>
#include <sys/wait.h>
#include <unistd.h>

static int denied(int result) {
    return result == -1 && errno == EPERM;
}

static int pids_limited(void) {
    int descriptors[2];
    if (pipe2(descriptors, O_CLOEXEC) != 0) return 0;
    pid_t children[128];
    size_t spawned = 0;
    int limited = 0;
    while (spawned < sizeof(children) / sizeof(*children)) {
        pid_t child = fork();
        if (child == -1) {
            limited = errno == EAGAIN && spawned >= 16 && spawned <= 32;
            break;
        }
        if (child == 0) {
            close(descriptors[1]);
            char value;
            _exit(read(descriptors[0], &value, 1) == 0 ? 0 : 1);
        }
        children[spawned++] = child;
    }
    close(descriptors[1]);
    close(descriptors[0]);
    for (size_t i = 0; i < spawned; ++i) {
        int status = 0;
        if (waitpid(children[i], &status, 0) != children[i] || status != 0) limited = 0;
    }
    return limited;
}

static int tmpfs_limited(void) {
    const size_t mib = 1024 * 1024;
    static char data[1024 * 1024];
    int file = open("/tmp/write-budget", O_WRONLY | O_CREAT | O_EXCL, 0600);
    if (file < 0) return 0;
    size_t total = 0;
    int limited = 0;
    while (total < 66 * mib) {
        ssize_t written = write(file, data, sizeof(data));
        if (written == -1) {
            limited = errno == ENOSPC && total >= 63 * mib && total <= 64 * mib;
            break;
        }
        if (written <= 0) break;
        total += (size_t)written;
    }
    close(file);
    unlink("/tmp/write-budget");
    return limited;
}

static int baseline(void) {
    if (geteuid() == 0) return 20;
    int netlink = socket(AF_NETLINK, SOCK_DGRAM | SOCK_CLOEXEC, NETLINK_ROUTE);
    if (netlink < 0) return 18;
    close(netlink);
    int uptime = open("/proc/uptime", O_RDONLY | O_CLOEXEC);
    char sample;
    if (uptime < 0 || read(uptime, &sample, 1) != 1) return 19;
    close(uptime);
    return 0;
}

int main(int argc, char **argv) {
    if (argc == 2 && strcmp(argv[1], "--baseline") == 0) return baseline();
#if defined(__x86_64__)
    pid_t child = (pid_t)syscall(SYS_fork);
    if (child == 0) _exit(0);
    if (child < 0) {
        perror("native raw fork");
        return 21;
    }
    int status;
    if (waitpid(child, &status, 0) != child || status != 0) return 21;
    const char *path = "/tmp/legacy-io";
    int legacy_file = (int)syscall(SYS_creat, path, 0600);
    if (legacy_file < 0) {
        perror("native raw creat");
        return 22;
    }
    if (close(legacy_file) != 0) return 22;
    legacy_file = (int)syscall(SYS_open, path, O_RDONLY, 0);
    if (legacy_file < 0) {
        perror("native raw open");
        return 22;
    }
    if (close(legacy_file) != 0 || unlink(path) != 0) return 22;
#endif
    if (!denied(unshare(CLONE_NEWNS))) return 10;
    if (!denied(mount("tmpfs", "/tmp", "tmpfs", 0, "size=4096"))) return 11;
    if (!denied(socket(AF_VSOCK, SOCK_STREAM, 0))) return 12;
    int root = open("/was-writable", O_WRONLY | O_CREAT | O_EXCL, 0600);
    if (root != -1 || errno != EROFS) return 13;
    int kcore = open("/proc/kcore", O_RDONLY);
    if (kcore >= 0) {
        char sample;
        if (read(kcore, &sample, 1) != 0) return 14;
        close(kcore);
    } else if (errno != EACCES && errno != EPERM && errno != ENOENT) {
        return 14;
    }
    if (!denied(mknod("/tmp/unwanted-device", S_IFCHR | 0600, 0))) return 15;
    if (!pids_limited()) return 16;
    if (!tmpfs_limited()) return 17;
    if (!denied(socket(AF_NETLINK, SOCK_DGRAM | SOCK_CLOEXEC, NETLINK_ROUTE))) return 18;
    int uptime = open("/proc/uptime", O_RDONLY | O_CLOEXEC);
    if (uptime < 0) return 19;
    char sample;
    if (read(uptime, &sample, 1) != 0) return 19;
    close(uptime);
    return 0;
}
