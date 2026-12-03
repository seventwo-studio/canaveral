#!/bin/sh
# Prototype acceptance, run inside the lab VM after:
#   build.sh 1; build.sh 2; build.sh 3 --broken
# Checks that release 1 boots, that an update to 2 trial-boots and is blessed,
# and that release 3, which fails its health probe, rolls back to 2.
set -eu
. "$(dirname "$0")/lib.sh"
node=${1:-node-1}
dir=$(node_dir "$node")
[ "$mirror_port" = 8080 ] || { echo "the image's sysupdate transfers expect the mirror on port 8080" >&2; exit 2; }

cleanup() { node_stop "$node"; mirror_stop; }
trap cleanup EXIT
trap 'exit 130' INT TERM

step() { printf '\n== %s\n' "$*"; }
die() { echo "FAIL: $*" >&2; exit 1; }

# Run a shell line on the node, print its output, and fail unless both the
# serial round trip and the command succeed.
run() {
  run_off=$(log_size "$node"); run_tag="__done_$(date +%s%N)"
  node_send "$node" "$1; echo $run_tag rc=\$?" || return 1
  node_wait "$node" "^$run_tag rc=" "$run_off" "${2:-120}" || return 1
  run_out=$(node_log "$node" "$run_off" | sed -n "/; echo $run_tag/,/^$run_tag rc=/p")
  printf '%s\n' "$run_out" | sed '1d;$d'
  printf '%s\n' "$run_out" | tail -n 1 | grep -q "^$run_tag rc=0\$"
}
expect() { # expect "description" "output" "pattern"
  printf '%s\n' "$2" | grep -a -q -- "$3" || die "$1: expected '$3' in:
$2"
  echo "ok: $1"
}
# Wait for release VERSION to pass its probe after byte OFFSET, then for the shell.
booted() {
  node_wait "$node" "canaveral-health: OK release $1" "$2" 900 || die "release $1 did not pass its probe"
  booted_end=$(( $(date +%s) + 120 ))
  until run true 10 >/dev/null 2>&1; do
    [ "$(date +%s)" -lt "$booted_end" ] || die "no shell on release $1"
    sleep 3
  done
}
update() {
  update_out=$(run "/usr/lib/systemd/systemd-sysupdate --verify=no update" 900) || die "sysupdate failed:
$update_out"
  printf "%s\n" "$update_out" | grep -a "Successfully installed" || die "sysupdate installed nothing"
}
reboot_node() { reboot_off=$(log_size "$node"); node_send "$node" "systemctl reboot"; }

node_stop "$node"; mirror_stop
rm -rf "$dir" "$work/mirror"; mkdir -p "$dir"
cp --sparse=always "$work/releases/1/canaveral_1.raw" "$dir/disk.raw"
cp /usr/share/AAVMF/AAVMF_VARS.fd "$dir/vars.fd"
mirror_start

step "1. install and boot release 1"
node_start "$node"; booted 1 0
out=$(run "grep IMAGE_VERSION /usr/lib/os-release; findmnt -n -o PARTLABEL /; findmnt -n -o PARTLABEL /var; findmnt -n -o OPTIONS / | tr , '\n' | grep -x ro; systemctl is-enabled systemd-sysupdate.timer || true; ls /efi/EFI/Linux")
echo "$out"
expect "release 1 runs" "$out" 'IMAGE_VERSION="1"'
expect "root is slot canaveral_1" "$out" '^canaveral_1$'
expect "root is read-only" "$out" '^ro$'
expect "/var is the state partition" "$out" '^canaveral-var$'
expect "automatic updates are off" "$out" '^disabled$'
run "echo node-state-survives > /var/lib/canaveral-marker" >/dev/null || die "cannot write /var"

step "2. update to release 2"
publish 2
update
out=$(run "ls /efi/EFI/Linux")
expect "release 2 staged with 3 tries" "$out" 'canaveral_2+3-0\.efi'
reboot_node; off=$reboot_off
booted 2 "$off"
node_wait "$node" "Finished.*systemd-bless-boot" "$off" 60 || die "release 2 was not blessed"
out=$(run "grep IMAGE_VERSION /usr/lib/os-release; findmnt -n -o PARTLABEL /; ls /efi/EFI/Linux; cat /var/lib/canaveral-marker")
echo "$out"
expect "release 2 runs" "$out" 'IMAGE_VERSION="2"'
expect "root is slot canaveral_2" "$out" '^canaveral_2$'
expect "release 2 blessed" "$out" 'canaveral_2\.efi'
expect "/var kept across the update" "$out" '^node-state-survives$'

step "3. update to release 3, which fails its probe"
publish 3
update
out=$(run "ls /efi/EFI/Linux")
expect "release 3 staged with 3 tries" "$out" 'canaveral_3+3-0\.efi'
reboot_node; off=$reboot_off
node_wait "$node" "canaveral-health: FAIL" "$off" 900 || die "release 3 never ran its probe"
echo "release 3 failed its probe; waiting for its tries to run out"
booted 2 "$off"
log=$(node_log "$node" "$off")
boots=$(printf '%s\n' "$log" | grep -a -c "Kernel command line: root=PARTLABEL=canaveral_3 " || true)
fails=$(printf '%s\n' "$log" | grep -a -c "canaveral-health: FAIL" || true)
echo "release 3: $boots boots, $fails failed probes"
[ "$boots" -eq 3 ] || die "expected 3 boots of release 3, saw $boots"
[ "$fails" -eq 3 ] || die "expected 3 failed probes, saw $fails"
out=$(run "grep IMAGE_VERSION /usr/lib/os-release; findmnt -n -o PARTLABEL /; ls /efi/EFI/Linux; cat /var/lib/canaveral-marker")
echo "$out"
expect "fell back to release 2" "$out" 'IMAGE_VERSION="2"'
expect "release 3 marked bad" "$out" 'canaveral_3+0-3\.efi'
expect "/var kept across the rollback" "$out" '^node-state-survives$'

step "PASS"
