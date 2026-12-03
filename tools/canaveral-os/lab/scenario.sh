#!/bin/sh
# Prototype acceptance, run inside the lab VM after:
#   build.sh 1; build.sh 2; build.sh 3 --broken
# Checks that release 1 boots, that an update to 2 trial-boots and is blessed,
# and that release 3, which fails its health probe, rolls back to 2.
set -eu
. "$(dirname "$0")/lib.sh"
node=${1:-node-1}
dir=$(node_dir "$node")
step() { printf '\n== %s\n' "$*"; }
die() { echo "FAIL: $*" >&2; node_stop "$node"; mirror_stop; exit 1; }
clean_log() { tail -c +"$(($1 + 1))" "$dir/serial.log" | strip_escapes; }

# Run a shell line on the node and print its output.
run() {
  run_off=$(log_size "$node"); tag="__done_$(date +%s%N)"
  node_send "$node" "$1; echo $tag"
  node_wait "$node" "^$tag" "$run_off" "${2:-120}"
  clean_log "$run_off" | sed -n "/; echo $tag/,/^$tag/p" | sed '1d;$d'
}
expect() { # expect "description" "output" "pattern"
  printf '%s\n' "$2" | grep -a -q -- "$3" || die "$1: expected '$3'"
  echo "ok: $1"
}
# Wait for release VERSION to pass its probe, then for the shell.
booted() {
  node_wait "$node" "canaveral-health: OK release $1" "$2" 900
  until run true 10 >/dev/null 2>&1; do sleep 3; done
}
update_and_reboot() {
  run "/usr/lib/systemd/systemd-sysupdate --verify=no update" 900 >&2
  reboot_off=$(log_size "$node"); node_send "$node" "systemctl reboot"; echo "$reboot_off"
}

node_stop "$node"; mirror_stop
rm -rf "$dir" "$work/mirror"; mkdir -p "$dir"
cp --sparse=always "$work/releases/1/canaveral_1.raw" "$dir/disk.raw"
cp /usr/share/AAVMF/AAVMF_VARS.fd "$dir/vars.fd"
mirror_start

step "1. install and boot release 1"
node_start "$node"; booted 1 0
out=$(run "grep IMAGE_VERSION /usr/lib/os-release; findmnt -n -o PARTLABEL /; findmnt -n -o PARTLABEL /var; systemctl is-enabled systemd-sysupdate.timer; ls /efi/EFI/Linux")
echo "$out"
expect "release 1 runs" "$out" 'IMAGE_VERSION="1"'
expect "root is slot canaveral_1" "$out" '^canaveral_1$'
expect "/var is the state partition" "$out" '^canaveral-var$'
expect "automatic updates are off" "$out" '^disabled$'
run "echo node-state-survives > /var/lib/canaveral-marker"

step "2. update to release 2"
publish 2
off=$(update_and_reboot)
booted 2 "$off"
sleep 5
out=$(run "grep IMAGE_VERSION /usr/lib/os-release; findmnt -n -o PARTLABEL /; systemctl is-active systemd-bless-boot.service; ls /efi/EFI/Linux; cat /var/lib/canaveral-marker")
echo "$out"
expect "release 2 runs" "$out" 'IMAGE_VERSION="2"'
expect "root is slot canaveral_2" "$out" '^canaveral_2$'
expect "release 2 blessed" "$out" 'canaveral_2\.efi'
expect "/var kept across the update" "$out" '^node-state-survives$'

step "3. update to release 3, which fails its probe"
publish 3
off=$(update_and_reboot)
node_wait "$node" "canaveral-health: FAIL" "$off" 900
echo "release 3 failed its probe; waiting for its tries to run out"
booted 2 "$off"
out=$(run "grep IMAGE_VERSION /usr/lib/os-release; findmnt -n -o PARTLABEL /; ls /efi/EFI/Linux; cat /var/lib/canaveral-marker")
echo "$out"
fails=$(clean_log "$off" | grep -a -c "canaveral-health: FAIL" || true)
echo "release 3 boots that failed their probe: $fails"
[ "$fails" -eq 3 ] || die "expected 3 failed trial boots, saw $fails"
expect "fell back to release 2" "$out" 'IMAGE_VERSION="2"'
expect "release 3 marked bad" "$out" 'canaveral_3+0-3\.efi'
expect "/var kept across the rollback" "$out" '^node-state-survives$'

node_stop "$node"; mirror_stop
step "PASS"
