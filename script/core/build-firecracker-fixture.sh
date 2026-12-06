#!/usr/bin/env bash
# Run in the disposable hosted job or a nested Linux lab guest.
set -euo pipefail

if [[ ${CNV_FIXTURE_SOURCE_HEAD+x} && ${CNV_FIXTURE_SOURCE_DIRTY+x} ]]; then
    # A lab snapshot has no Git metadata. Supply these from the source checkout.
    source_head=$CNV_FIXTURE_SOURCE_HEAD
    source_dirty=$CNV_FIXTURE_SOURCE_DIRTY
else
    source_head=$(git --no-optional-locks rev-parse HEAD)
    source_dirty=false
    if [[ -n $(git --no-optional-locks status --porcelain) ]]; then source_dirty=true; fi
fi
[[ $source_head =~ ^[0-9a-f]{40}$ && $source_dirty =~ ^(true|false)$ ]]
printf 'Firecracker fixture source %s dirty=%s\n' "$source_head" "$source_dirty"

sudo -n test -c /dev/kvm || { echo 'Required hosted /dev/kvm is absent' >&2; exit 1; }
sudo -n test -c /dev/net/tun || { echo 'Required hosted /dev/net/tun is absent' >&2; exit 1; }
sudo -n test -f /sys/fs/cgroup/cgroup.controllers
work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT
version=v1.18.0
arch=$(uname -m)
case "$arch" in
    x86_64)
        archive_sha=1ac8eec866dd5eea14efecf6323e22b23eea24054545338a5b34bc5bca6623cd
        kernel_sha=2e818477d7d6a7af007af7c3617c18da3ba23d146cfe08aee1c2ee604ec02aa7
        ;;
    aarch64)
        archive_sha=2a6130ff0338901ff9d7fbd73ce046c6b1c6123889dc84a34d678aa53bd0c0c2
        kernel_sha=ca8c4e93815bc02680665030779fb5c99da46e90bc5bce90a7e9a4f759f3b509
        ;;
    *) printf 'Unsupported Firecracker fixture architecture: %s\n' "$arch" >&2; exit 1 ;;
esac
release="release-${version}-${arch}"
archive="firecracker-${version}-${arch}.tgz"
store=/var/lib/canaveral-firecracker
runner_group="/sys/fs/cgroup/canaveral-firecracker-${GITHUB_RUN_ID}-${GITHUB_RUN_ATTEMPT}"

curl --fail --location --retry 3 -o "$work/$archive" \
    "https://github.com/firecracker-microvm/firecracker/releases/download/$version/$archive"
printf '%s  %s\n' "$archive_sha" "$work/$archive" | sha256sum --check
tar -xzf "$work/$archive" -C "$work" "$release/firecracker-$version-$arch" "$release/jailer-$version-$arch"
sudo -n install -d -o root -g root -m 0755 "$store/$version/$arch"
for tool in firecracker jailer; do
    sudo -n install -o root -g root -m 0555 "$work/$release/$tool-$version-$arch" "$store/$version/$arch/$tool"
done

# Keep the other member valid in each case.
for bad in firecracker jailer; do
    sudo -n install -d -o root -g root -m 0755 "$store/refusal-$bad/$version/$arch"
    for tool in firecracker jailer; do
        source="$work/$release/$tool-$version-$arch"
        if [[ $bad == "$tool" ]]; then source=/usr/bin/false; fi
        sudo -n install -o root -g root -m 0555 "$source" "$store/refusal-$bad/$version/$arch/$tool"
    done
done

# Firecracker CI publishes an ELF kernel on x86_64 and a bootable Image on
# aarch64 under the same object name. Pin the build path and exact bytes.
kernel="firecracker-ci/20261202-5d68cf7f7993-0/$arch/vmlinux-6.18.62"
curl --fail --location --retry 3 -o "$work/kernel" "https://s3.amazonaws.com/spec.ccfc.min/$kernel"
printf '%s  %s\n' "$kernel_sha" "$work/kernel" | sha256sum --check
mkdir -p "$work/root/dev"
printf default > "$work/root/fixture-write"
cc -static -O2 -Wall -Wextra -Werror -o "$work/root/init" crates/canaveral-vm/tests/fixtures/firecracker-init.c
truncate -s 16M "$work/root.ext4"
mkfs.ext4 -q -F -d "$work/root" "$work/root.ext4"
sudo -n install -o root -g root -m 0444 "$work/kernel" "$store/kernel"
sudo -n install -o root -g root -m 0444 "$work/root.ext4" "$store/root.ext4"
sudo -n mkdir "$runner_group"
{
    printf 'CNV_FC_STORE=%s\n' "$store"
    printf 'CNV_FC_CGROUP=%s\n' "$runner_group"
    printf 'CARGO_TARGET_%s_UNKNOWN_LINUX_GNU_RUNNER=%s\n' "${arch^^}" "$PWD/script/core/run-firecracker-fixture.sh"
} >> "$GITHUB_ENV"
