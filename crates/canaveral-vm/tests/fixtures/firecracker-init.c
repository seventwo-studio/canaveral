/* Minimal guest init for the hosted KVM fixture. Uses no external guest tools. */
#include <arpa/inet.h>
#include <errno.h>
#include <fcntl.h>
#include <linux/vm_sockets.h>
#include <net/if.h>
#include <poll.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/socket.h>
#include <unistd.h>

static void check(int ok, const char *what)
{
    if (!ok) {
        perror(what);
        exit(1);
    }
}

static void host_reachable(int fd)
{
    /* Confirm reachability to the TAP canary before PID 1 exits. */
    check(send(fd, "!", 1, MSG_NOSIGNAL) == 1, "confirm host TCP reachability");
    fputs("host TCP was reachable\n", stderr);
    exit(1);
}

static void check_network(void)
{
    int fd = socket(AF_INET, SOCK_STREAM | SOCK_NONBLOCK, 0);
    check(fd >= 0, "IPv4 socket");
    struct ifreq link = { .ifr_name = "eth0" };
    struct sockaddr_in local = { .sin_family = AF_INET };
    inet_pton(AF_INET, "192.0.2.2", &local.sin_addr);
    memcpy(&link.ifr_addr, &local, sizeof(local));
    check(ioctl(fd, SIOCSIFADDR, &link) == 0, "assign guest address");
    inet_pton(AF_INET, "255.255.255.0", &local.sin_addr);
    memcpy(&link.ifr_netmask, &local, sizeof(local));
    check(ioctl(fd, SIOCSIFNETMASK, &link) == 0, "assign guest netmask");
    check(ioctl(fd, SIOCGIFFLAGS, &link) == 0, "read guest NIC flags");
    link.ifr_flags |= IFF_UP;
    check(ioctl(fd, SIOCSIFFLAGS, &link) == 0, "bring guest NIC up");

    struct sockaddr_in host = { .sin_family = AF_INET, .sin_port = htons(1024) };
    inet_pton(AF_INET, "192.0.2.1", &host.sin_addr);
    if (connect(fd, (struct sockaddr *)&host, sizeof(host)) == 0) {
        host_reachable(fd);
    }
    check(errno == EINPROGRESS, "send TCP probe through guest NIC");
    struct pollfd pending = { .fd = fd, .events = POLLOUT };
    int events = poll(&pending, 1, 1500);
    check(events >= 0, "wait for TCP response");
    if (events > 0) {
        int error = 0;
        socklen_t len = sizeof(error);
        check(getsockopt(fd, SOL_SOCKET, SO_ERROR, &error, &len) == 0, "read TCP probe status");
        if (error == 0) {
            host_reachable(fd);
        }
    }
    close(fd);
}

int main(void)
{
    check(if_nametoindex("eth0") != 0, "guest NIC missing");
    check_network();
    int disk = open("/fixture-write", O_WRONLY);
    check(disk >= 0, "open writable guest disk");
    check(write(disk, "sandbox", 7) == 7 && fsync(disk) == 0, "write guest disk");
    close(disk);
    int server = socket(AF_VSOCK, SOCK_STREAM, 0);
    check(server >= 0, "vsock");
    struct sockaddr_vm address = {
        .svm_family = AF_VSOCK, .svm_cid = VMADDR_CID_ANY, .svm_port = 1024
    };
    check(bind(server, (struct sockaddr *)&address, sizeof(address)) == 0, "bind vsock");
    check(listen(server, 4) == 0, "listen vsock");
    for (;;) {
        int client = accept(server, NULL, NULL);
        check(client >= 0, "accept vsock");
        char bytes[256];
        ssize_t count;
        while ((count = read(client, bytes, sizeof(bytes))) > 0) {
            ssize_t offset = 0;
            while (offset < count) {
                ssize_t sent = write(client, bytes + offset, (size_t)(count - offset));
                check(sent > 0, "echo vsock");
                offset += sent;
            }
        }
        close(client);
    }
}
