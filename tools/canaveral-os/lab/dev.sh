#!/bin/sh
# Canaveral OS dev loop, run inside the lab VM (or any arm64 Linux host with
# KVM, systemd-nspawn and mkosi). The dev image boots as a systemd-nspawn
# container with the source checkout at /src, /dev/kvm passed through and
# canaverald running from /src/coordination/dist. See docs/canaveral-os.md#dev-loop.
#
#   dev.sh image            build the dev image (incremental)
#   dev.sh up               boot it, building first if there is no image
#   dev.sh restart          restart canaverald and wait until its local API answers
#   dev.sh os               stop, rebuild the image and boot again
#   dev.sh sh CMD...        run CMD in the container
#   dev.sh logs [N]         canaverald's journal
#   dev.sh api PATH         GET PATH from the local API with the dev credential
#   dev.sh post PATH JSON   POST JSON to the local API
#   dev.sh template         add a Debian cloud image as the linux-server template
#   dev.sh down             stop the container
#   dev.sh reset            stop the container and delete canaverald's dev state
set -eu
src=${CANAVERAL_OS_SRC:-/src}
work=${CANAVERAL_OS_WORK:-$HOME/canaveral-os}
machine=canaveral-dev
unit=$machine.service
node_version=24.11.0
node_sha256=33a6673b2c7bffeae9deec7f9f8b31aad9119b08f13d49b2ca3ee3bebfe8260f
template_url=https://cloud.debian.org/images/cloud/trixie/20261103-2651/debian-13-genericcloud-arm64-20261103-2651.qcow2
template_sha512=5d3ecec46fd29605db4084388a1e2eb82fd19a80202898f962840ea73793261de721e505e3877c829ae86c37fdd2f6c205b0b3b1337a89d0d4b98d9081adc0c2
auth=/var/lib/canaveral/dev-auth.header
socket=/var/lib/canaveral/agent/local-api/api.sock

# Everything this script deletes as root lives under $dev, a real directory
# directly inside an absolute work root.
case $work in /?*) ;; *) echo "CANAVERAL_OS_WORK must be an absolute path" >&2; exit 2 ;; esac
[ "$work" != / ] && [ ! -L "$work" ] || { echo "unsafe work directory: $work" >&2; exit 2; }
dev=$work/dev
image_dir=$dev/image
state=$dev/state
vms=$dev/vms
templates=$dev/templates

in_machine() { sudo systemd-run --machine="$machine" --quiet --wait --pipe --collect "$@"; }
# Running until both the transient unit is inactive or failed (deactivating
# counts as running) and machined has dropped the machine.
running() {
  case $(sudo systemctl is-active "$unit" 2>/dev/null) in inactive|failed) ;; *) return 0 ;; esac
  sudo machinectl show "$machine" >/dev/null 2>&1
}
wait_for() { # wait_for SECONDS DESCRIPTION COMMAND...
  wf_end=$(( $(date +%s) + $1 )); wf_what=$2; shift 2
  until "$@" >/dev/null 2>&1; do
    [ "$(date +%s)" -lt "$wf_end" ] || { echo "timed out: $wf_what" >&2; return 1; }
    sleep 0.5
  done
}
not_running() { ! running; }

stop() {
  running || return 0
  sudo machinectl poweroff "$machine" 2>/dev/null || true
  if ! wait_for 30 "container poweroff, killing it" not_running; then
    # The payload runs in machined's own scope, not in $unit.
    sudo machinectl kill --kill-whom=all --signal=KILL "$machine" 2>/dev/null || true
    sudo systemctl kill --signal=KILL "$unit" 2>/dev/null || true
    wait_for 30 "container kill" not_running
  fi
}

# Node.js 24 is not in Debian 13. Use the same pinned release as the guest
# builder, verify it, and publish the extracted tree only once it is complete.
node_tree() {
  dir=$work/node-$node_version
  if [ ! -x "$dir/usr/local/bin/node" ]; then
    tarball=$work/cache/node-v$node_version-linux-arm64.tar.xz
    mkdir -p "$work/cache"
    [ -f "$tarball" ] || {
      curl -fLsS -o "$tarball.part" "https://nodejs.org/dist/v$node_version/node-v$node_version-linux-arm64.tar.xz"
      mv "$tarball.part" "$tarball"
    }
    echo "$node_sha256  $tarball" | sha256sum -c --quiet || { rm -f "$tarball"; exit 1; }
    tmp=$(mktemp -d "$work/node.XXXXXX")
    mkdir -p "$tmp/usr/local"
    tar -xJf "$tarball" -C "$tmp/usr/local" --strip-components=1 --exclude='*/include' --exclude='*/share'
    rm -rf "$dir"; mv "$tmp" "$dir"
  fi
  echo "$dir"
}

image() {
  nodedir=$(node_tree)
  # Built as root so the tree has real ownership when it boots in a container;
  # an unprivileged build leaves every file owned by the building user.
  sudo mkdir -p "$dev/tree" "$dev/cache/packages"
  sudo rsync -a --delete --exclude mkosi.output --exclude mkosi.cache "$src/tools/canaveral-os/" "$dev/tree/"
  (cd "$dev/tree" && sudo mkosi --profile=dev --format=directory --bootable=no --incremental=yes \
    --image-version=dev --output=image \
    --package-cache-dir="$dev/cache/packages" --cache-dir="$dev/cache" \
    --output-dir="$dev" --extra-tree="$nodedir:/" -f build)
}

up() {
  if ! running; then
    [ -d "$image_dir" ] || image
    # canaverald refuses a state directory that is not its own with mode 0700;
    # VM storage and templates follow docs/running.md#libvirt-vm-storage.
    sudo install -d -m 0700 -o root -g root "$state"
    sudo install -d -m 2750 -o root -g 10002 "$templates" "$vms"
    set --
    [ ! -f "$dev/etc/host.json" ] || set -- "--bind-ro=$dev/etc:/etc/canaveral"
    # --volatile=overlay keeps the built image untouched; writes go to a tmpfs
    # overlay and are lost on reboot, except the bind mounts: canaverald state
    # and VM disks on the lab disk, templates read-only.
    # Private network: the image's networkd must not configure the lab VM's NICs.
    # The slot layout does not exist in a container: no /var or ESP partition,
    # and the health probe (which reboots on failure) checks that layout, so
    # those units are masked. The VM lane covers them.
    # KVM: the container creates its own /dev/kvm and /dev/vhost-net (see the
    # dev profile's tmpfiles), allowed on nspawn's machine scope.
    sudo systemd-run --unit="$machine" --collect \
      systemd-nspawn --quiet --boot --machine="$machine" --directory="$image_dir" \
        --property="DeviceAllow=/dev/kvm rwm" --property="DeviceAllow=/dev/vhost-net rwm" \
        --private-network --volatile=overlay --bind-ro="$src:/src" \
        --bind="$state:/var/lib/canaveral" --bind="$vms:/var/lib/libvirt/images/canaveral" \
        --bind-ro="$templates:/var/lib/canaveral-templates" "$@" \
        systemd.mask=systemd-networkd-wait-online.service \
        systemd.mask=var.mount systemd.mask=efi.automount systemd.mask=efi.mount \
        systemd.mask=canaveral-health.service
  fi
  wait_for 60 "container boot" in_machine true
  in_machine systemctl is-system-running --wait >/dev/null 2>&1 || true
  credential
  wait_for 30 "canaverald local API" api_ok
  api /v1/host; echo
}

# Create the dev owner's local API credential once. The secret only ever
# exists inside the container's state directory, as a 0600 curl header file,
# so it never appears in a process's arguments.
credential() {
  in_machine sh -euc '
    [ -f "$1" ] && exit 0
    umask 077; t=$(mktemp -d)
    /usr/local/bin/node /src/coordination/dist/src/canaverald.js local-api credential create \
      --state /var/lib/canaveral/agent --owner dev --name dev \
      --scope host:read --scope host:access --scope host:write --output "$t/token" >/dev/null
    printf "Authorization: Bearer %s\n" "$(cat "$t/token")" > "$1"
    rm -rf "$t"' sh "$auth"
}

api_path() {
  case $1 in /v1/*) ;; *) echo "API path must start with /v1/: $1" >&2; exit 2 ;; esac
  case $1 in *[!A-Za-z0-9/_.:-]*) echo "unexpected characters in API path: $1" >&2; exit 2 ;; esac
}
curl_api() { # curl_api EXTRA_CURL_FLAG PATH [curl args...]
  in_machine sh -euc 'flag=$1 auth=$2 socket=$3 path=$4; shift 4
    curl -sS $flag --unix-socket "$socket" -H @"$auth" "$@" "http://localhost$path"' \
    sh "$@"
}
api() { api_path "$1"; curl_api -g "$auth" "$socket" "$1"; }
api_ok() { curl_api -f "$auth" "$socket" /v1/host; }
post() {
  api_path "$1"
  printf '%s\n' "$2" | curl_api -g "$auth" "$socket" "$1" -H content-type:application/json --data-binary @-
}

# A template must be owned by the daemon, group canaveral-vm, mode 0640, in a
# directory QEMU can search (docs/running.md#libvirt-vm-storage). The image's
# SHA-512 is pinned here. The config with the template replaces /etc/canaveral
# on the next boot.
template() {
  [ -d "$image_dir" ] || image
  sudo install -d -m 2750 -o root -g 10002 "$templates"
  if [ ! -f "$templates/linux-server.qcow2" ]; then
    tmp=$(mktemp -d "$work/dl.XXXXXX")
    curl -fLsS -o "$tmp/image.qcow2" "$template_url"
    echo "$template_sha512  $tmp/image.qcow2" | sha512sum -c --quiet || { rm -rf "$tmp"; exit 1; }
    sudo install -m 0640 -o root -g 10002 "$tmp/image.qcow2" "$templates/linux-server.qcow2"
    rm -rf "$tmp"
  fi
  sudo install -d -m 0755 "$dev/etc"
  jq '.templates = [{id: "linux-server", revision: "1", os: "linux", arch: "arm64", mode: "headless",
        image: "/var/lib/canaveral-templates/linux-server.qcow2",
        minimum: {cpu: 1, memoryMiB: 1024, diskGiB: 10}}]' "$image_dir/etc/canaveral/host.json" |
    sudo tee "$dev/etc/host.json" >/dev/null
}

case "${1:-}" in
image) stop; image ;;
up) up ;;
restart)
  running || up
  in_machine systemctl restart canaverald-dev.service
  wait_for 30 "canaverald local API" api_ok
  api /v1/host; echo ;;
os)
  # Stop first: the container runs on the image directory that a build replaces.
  stop; image; up ;;
sh) shift; in_machine "$@" ;;
logs) in_machine journalctl -u canaverald-dev.service --no-pager -n "${2:-100}" ;;
api) api "${2:-/v1/host}"; echo ;;
post) [ $# -eq 3 ] || { echo "usage: dev.sh post PATH JSON" >&2; exit 2; }; post "$2" "$3"; echo ;;
template) template; stop; up ;;
down) stop ;;
reset) stop; sudo rm -rf -- "$state" "$vms" ;;
*) sed -n '2,18p' "$0" >&2; exit 2 ;;
esac
