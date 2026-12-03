#!/bin/sh
# Create the Canaveral OS lab VM on an Apple silicon Mac with Lima.
# Nested virtualization needs an M3 or later chip and macOS 15 or later.
# Usage: lab-vm.sh [create|provision|delete]
#   provision installs the lab packages again; it is idempotent and runs as
#   part of create.
set -eu
name=${CANAVERAL_OS_LAB:-canaveral-os-lab}
repo=$(cd "$(dirname "$0")/../../.." && pwd)

provision() {
  limactl shell "$name" -- sudo sh -c '
    set -eu
    export DEBIAN_FRONTEND=noninteractive
    apt-get update -qq
    apt-get install -y -qq mkosi qemu-system-arm qemu-efi-aarch64 \
      systemd-boot systemd-boot-efi systemd-ukify systemd-repart \
      dosfstools mtools erofs-utils busybox-static socat rsync \
      systemd-container curl jq >/dev/null
    usermod -aG kvm "$SUDO_USER"'
  # Restart if the kvm group does not apply to the lab user's sessions yet.
  if ! limactl shell "$name" -- test -w /dev/kvm; then
    limactl stop "$name" && limactl start --tty=false "$name"
    limactl shell "$name" -- test -w /dev/kvm
  fi
}

case "${1:-create}" in
create)
  limactl create --tty=false --name "$name" --vm-type vz \
    --cpus 8 --memory 16 --disk 80 \
    --set ".nestedVirtualization=true | .mounts=[{\"location\":\"$repo\",\"mountPoint\":\"/src\",\"writable\":false}]" \
    template:debian-13
  limactl start --tty=false "$name"
  provision
  echo "lab VM $name ready; the repository is mounted read-only at /src"
  ;;
provision)
  provision
  ;;
delete)
  limactl delete --force "$name"
  ;;
*)
  echo "usage: $0 [create|provision|delete]" >&2; exit 2 ;;
esac
