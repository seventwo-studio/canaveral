#!/bin/sh
# Canaveral OS dev loop, run inside the lab VM (or any arm64 Linux host with
# KVM, systemd-nspawn and mkosi). The dev image boots as a systemd-nspawn
# container with the source checkout at /src, /dev/kvm passed through and
# canaverald running from /src/coordination/dist. See docs/canaveral-os.md#dev-loop.
#
#   dev.sh image      build the dev image (incremental)
#   dev.sh up         boot it, rebuilding first if there is no image
#   dev.sh restart    restart canaverald and wait until its local API answers
#   dev.sh os         rebuild the image and reboot the container
#   dev.sh sh CMD     run CMD in the container
#   dev.sh logs       canaverald's journal
#   dev.sh api PATH   GET PATH from the local API with the dev credential
#   dev.sh post PATH JSON   POST JSON to the local API
#   dev.sh template   add a Debian cloud image as the linux-server template
#   dev.sh down       stop the container
#   dev.sh reset      stop the container and delete canaverald's dev state
set -eu
src=${CANAVERAL_OS_SRC:-/src}
work=${CANAVERAL_OS_WORK:-$HOME/canaveral-os}
machine=canaveral-dev
tree=$work/dev/image
state=$work/dev/state
node_version=24.11.0
node_sha256=33a6673b2c7bffeae9deec7f9f8b31aad9119b08f13d49b2ca3ee3bebfe8260f
template_url=https://cloud.debian.org/images/cloud/trixie/20261103-2651/debian-13-genericcloud-arm64-20261103-2651.qcow2
templates=$work/dev/templates
vms=$work/dev/vms
token=/var/lib/canaveral/dev-token
socket=/var/lib/canaveral/agent/local-api/api.sock

in_machine() { sudo systemd-run --machine="$machine" --quiet --wait --pipe --collect "$@"; }
running() { machinectl show "$machine" >/dev/null 2>&1; }
stop() {
  running || return 0
  sudo machinectl poweroff "$machine" 2>/dev/null || true
  i=0; while running; do
    i=$((i + 1)); [ $i -lt 60 ] || { sudo machinectl terminate "$machine" 2>/dev/null || true; }
    sleep 0.5
  done
}

# Node.js 24 is not in Debian 13. Use the same pinned release as the guest
# builder and verify it before it goes into the image.
node_tree() {
  tarball=$work/cache/node-v$node_version-linux-arm64.tar.xz
  if [ ! -d "$work/node/usr/local/bin" ]; then
    mkdir -p "$work/cache" "$work/node/usr/local"
    if [ ! -f "$tarball" ]; then
      curl -fLsS -o "$tarball.part" "https://nodejs.org/dist/v$node_version/node-v$node_version-linux-arm64.tar.xz"
      mv "$tarball.part" "$tarball"
    fi
    echo "$node_sha256  $tarball" | sha256sum -c --quiet
    tar -xJf "$tarball" -C "$work/node/usr/local" --strip-components=1 \
      --exclude='*/include' --exclude='*/share'
  fi
  echo "$work/node"
}

image() {
  nodedir=$(node_tree)
  # Built as root so the tree has real ownership when it boots in a container;
  # an unprivileged build leaves every file owned by the building user.
  sudo mkdir -p "$work/dev/tree" "$work/dev/cache/packages"
  sudo rsync -a --delete --exclude mkosi.output --exclude mkosi.cache "$src/tools/canaveral-os/" "$work/dev/tree/"
  cd "$work/dev/tree"
  sudo mkosi --profile=dev --format=directory --bootable=no --incremental=yes \
    --image-version=dev --output=image \
    --package-cache-dir="$work/dev/cache/packages" --cache-dir="$work/dev/cache" \
    --output-dir="$work/dev" --extra-tree="$nodedir:/" -f build
}

up() {
  if running; then echo "$machine is already running"; return 0; fi
  [ -d "$tree" ] || image
  sudo install -d -m 2750 -o root -g 10002 "$templates" "$vms"
  etc_bind=; [ ! -f "$work/dev/etc/host.json" ] || etc_bind="--bind-ro=$work/dev/etc:/etc/canaveral"
  # canaverald refuses a state directory that is not its own with mode 0700.
  sudo install -d -m 0700 -o root -g root "$state"
  # --volatile=overlay keeps the built image untouched; writes go to a tmpfs
  # overlay and are lost on reboot, except the bind mounts: canaverald state
  # and VM disks on the lab disk, templates read-only.
  # Private network: the image's networkd must not configure the lab VM's NICs.
  # The slot layout does not exist in a container: no /var or ESP partition,
  # and the health probe (which reboots on failure) checks that layout, so
  # those units are masked. The VM lane covers them.
  sudo systemd-run --unit="$machine" --collect --property=Delegate=yes \
    --property=DeviceAllow='/dev/kvm rw' --property=DeviceAllow='/dev/net/tun rw' \
    --property=DeviceAllow='/dev/vhost-net rw' \
    systemd-nspawn --quiet --boot --machine="$machine" --directory="$tree" \
      --private-network --volatile=overlay --bind-ro="$src:/src" --bind="$state:/var/lib/canaveral" \
      --bind-ro="$templates:/var/lib/canaveral-templates" $etc_bind \
      --bind="$vms:/var/lib/libvirt/images/canaveral" \
      --bind=/dev/kvm --bind=/dev/net/tun --bind=/dev/vhost-net \
      systemd.mask=systemd-networkd-wait-online.service \
      systemd.mask=var.mount systemd.mask=efi.automount systemd.mask=efi.mount \
      systemd.mask=canaveral-health.service
  i=0; until in_machine true 2>/dev/null; do
    i=$((i + 1)); [ $i -lt 60 ] || { echo "$machine did not boot" >&2; exit 1; }; sleep 1
  done
  in_machine systemctl is-system-running --wait >/dev/null 2>&1 || true
  credential
  wait_api
}

# Create the dev owner's local API credential once; it lives in the state bind mount.
credential() {
  in_machine test -f "$token" && return 0
  in_machine /usr/local/bin/node /src/coordination/dist/src/canaverald.js local-api credential create \
    --state /var/lib/canaveral/agent --owner dev --name dev \
    --scope host:read --scope host:access --scope host:write --output "$token" >/dev/null
}

api() {
  in_machine sh -c "curl -sS --unix-socket $socket -H \"Authorization: Bearer \$(cat $token)\" http://localhost$1"
}
post() {
  in_machine sh -c "curl -sS --unix-socket $socket -H \"Authorization: Bearer \$(cat $token)\" -H content-type:application/json --data-binary @- http://localhost$1" <<JSON
$2
JSON
}

# A template must be owned by the daemon, group canaveral-vm, mode 0640, in a
# directory QEMU can search (docs/running.md#libvirt-vm-storage). The image is
# checked against Debian's SHA512SUMS. The config with the template replaces
# /etc/canaveral on the next boot.
template() {
  sudo install -d -m 2750 -o root -g 10002 "$templates"
  if [ ! -f "$templates/linux-server.qcow2" ]; then
    tmp=$(mktemp -d "$work/dl.XXXXXX")
    curl -fLsS -o "$tmp/image.qcow2" "$template_url"
    curl -fLsS -o "$tmp/SHA512SUMS" "${template_url%/*}/SHA512SUMS"
    sum=$(grep " ${template_url##*/}\$" "$tmp/SHA512SUMS" | cut -d" " -f1)
    [ -n "$sum" ] || { echo "no checksum for $template_url" >&2; exit 1; }
    echo "$sum  $tmp/image.qcow2" | sha512sum -c --quiet
    sudo install -m 0640 -o root -g 10002 "$tmp/image.qcow2" "$templates/linux-server.qcow2"
    rm -rf "$tmp"
  fi
  sudo install -d -m 0755 "$work/dev/etc"
  sudo sh -c "jq '.templates = [{id: \"linux-server\", revision: \"1\", os: \"linux\", arch: \"arm64\", mode: \"headless\", image: \"/var/lib/canaveral-templates/linux-server.qcow2\", minimum: {cpu: 1, memoryMiB: 1024, diskGiB: 10}}]' \"$work/dev/image/etc/canaveral/host.json\" > \"$work/dev/etc/host.json\""
}

wait_api() {
  i=0; until in_machine sh -c "curl -fsS --unix-socket $socket -H \"Authorization: Bearer \$(cat $token)\" http://localhost/v1/host" >/dev/null 2>&1; do
    i=$((i + 1))
    [ $i -lt 60 ] || { echo "canaverald local API did not answer; see: dev.sh logs" >&2; exit 1; }
    sleep 0.5
  done
  api /v1/host; echo
}

case "${1:-}" in
image) image ;;
up) up ;;
restart)
  running || up
  in_machine systemctl restart canaverald-dev.service
  wait_api ;;
os)
  # Stop first: the container runs on the image directory that a build replaces.
  stop
  image
  up ;;
sh) shift; in_machine "$@" ;;
logs) shift; in_machine journalctl -u canaverald-dev.service --no-pager -n "${1:-100}" ;;
api) api "${2:-/v1/host}"; echo ;;
post) post "$2" "$3"; echo ;;
template) template; stop; up ;;
down) stop ;;
reset) stop; sudo rm -rf "$state" "$vms" ;;
*) sed -n '2,19p' "$0" >&2; exit 2 ;;
esac
