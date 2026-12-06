#!/usr/bin/env bash
# Run in the disposable hosted Linux job.
set -euo pipefail

sudo -n test -c /dev/kvm || { echo 'Required hosted /dev/kvm is absent' >&2; exit 1; }
sudo -n test -c /dev/net/tun || { echo 'Required hosted /dev/net/tun is absent' >&2; exit 1; }
sudo -n test -f /sys/fs/cgroup/cgroup.controllers
work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT
version=v1.18.0
arch=x86_64
release="release-${version}-${arch}"
archive="firecracker-${version}-${arch}.tgz"
store=/run/canaveral-firecracker
runner_group="/sys/fs/cgroup/canaveral-firecracker-${GITHUB_RUN_ID}-${GITHUB_RUN_ATTEMPT}"

curl --fail --location --retry 3 -o "$work/$archive" \
    "https://github.com/firecracker-microvm/firecracker/releases/download/$version/$archive"
printf '%s  %s\n' 1ac8eec866dd5eea14efecf6323e22b23eea24054545338a5b34bc5bca6623cd "$work/$archive" | sha256sum --check
tar -xzf "$work/$archive" -C "$work" "$release/firecracker-$version-$arch" "$release/jailer-$version-$arch"
sudo -n install -d -o root -g root -m 0755 "$store/$version/$arch"
for tool in firecracker jailer; do
    sudo -n install -o root -g root -m 0555 "$work/$release/$tool-$version-$arch" "$store/$version/$arch/$tool"
done

# A regular but unverified executable for the driver refusal case.
sudo -n install -d -o root -g root -m 0755 "$store/refusal/$version/$arch"
for tool in firecracker jailer; do
    sudo -n install -o root -g root -m 0555 /usr/bin/false "$store/refusal/$version/$arch/$tool"
done

kernel=linux-6.12.63
curl --fail --location --retry 3 -o "$work/$kernel.tar.xz" \
    "https://cdn.kernel.org/pub/linux/kernel/v6.x/$kernel.tar.xz"
printf '%s  %s\n' 9502c5ffe4b894383c97abfccf74430a84732f04ee476b9c0d87635b29df7db3 "$work/$kernel.tar.xz" | sha256sum --check
tar -xJf "$work/$kernel.tar.xz" -C "$work"
(
    cd "$work/$kernel"
    make tinyconfig
    for option in 64BIT SMP CC_OPTIMIZE_FOR_SIZE PRINTK TTY SERIAL_8250 SERIAL_8250_CONSOLE \
        BINFMT_ELF BLOCK PCI NET INET NETDEVICES VIRTIO_MENU VIRTIO_MMIO VIRTIO_MMIO_CMDLINE_DEVICES \
        VIRTIO_BLK VIRTIO_NET VSOCKETS VIRTIO_VSOCKETS EXT4_FS DEVTMPFS DEVTMPFS_MOUNT; do
        scripts/config --enable "$option"
    done
    make olddefconfig
    for option in VIRTIO_BLK VIRTIO_NET VIRTIO_MMIO_CMDLINE_DEVICES VIRTIO_VSOCKETS EXT4_FS; do
        grep -qx "CONFIG_${option}=y" .config
    done
    make -j"${CARGO_BUILD_JOBS:-2}" vmlinux
)
mkdir -p "$work/root/dev"
cc -static -O2 -Wall -Wextra -Werror -o "$work/root/init" crates/canaveral-vm/tests/fixtures/firecracker-init.c
truncate -s 16M "$work/root.ext4"
mkfs.ext4 -q -F -d "$work/root" "$work/root.ext4"
sudo -n install -o root -g root -m 0444 "$work/$kernel/vmlinux" "$store/kernel"
sudo -n install -o root -g root -m 0444 "$work/root.ext4" "$store/root.ext4"
sudo -n mkdir "$runner_group"
{
    printf 'CNV_FC_STORE=%s\n' "$store"
    printf 'CNV_FC_CGROUP=%s\n' "$runner_group"
} >> "$GITHUB_ENV"
