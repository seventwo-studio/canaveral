#!/usr/bin/env bash
set -euo pipefail
umask 077

baseline_schematic=3fd91d15e6d15abdbdfccc77644f6a023dcd4d52d356947038ce7efcdbd60505
baseline_image="factory.talos.dev/installer/$baseline_schematic@sha256:e8e661f380c6bf0ed6ae68c7570f914664104cade8716cd2dd71ee72edbfb600"
candidate_schematic=c8982d6b9f0c03063568d5b443c05531f1193b54e10c0158dedf503650358859
candidate_image="factory.talos.dev/installer/$candidate_schematic@sha256:6e127741b95b6612d18242dd323ddd93655f7a54f26563e5f63910112e490d9b"
old_version=v1.13.7
new_version=v1.14.7
fixture_dir="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"

lab="$(mktemp -d "${RUNNER_TEMP:-/tmp}/talos-libvirt.XXXXXX")"
vm_pid=
cleanup() {
  local result=$?
  trap - EXIT
  if [[ -n "$vm_pid" ]]; then
    kill "$vm_pid" 2>/dev/null || true
    wait "$vm_pid" 2>/dev/null || true
  fi
  if (( result != 0 )); then
    tail -n 80 "$lab/console.log" "$lab/qemu.log" 2>/dev/null || true
  fi
  rm -rf -- "$lab"
  exit "$result"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

[[ "$(uname -m)" == x86_64 ]]
test -c /dev/kvm
printf 'Runner virtualization flags: '
awk '/^flags/ {for (i=1;i<=NF;i++) if ($i=="vmx" || $i=="svm") printf "%s ",$i; print ""; exit}' /proc/cpuinfo
for file in /sys/module/kvm_{intel,amd}/parameters/nested; do
  if [[ -r "$file" ]]; then
    printf '%s = %s\n' "$file" "$(cat "$file")"
  fi
done

download_ctl() {
  local version=$1 expected=$2
  curl --fail --silent --show-error --location --retry 3 \
    "https://github.com/siderolabs/talos/releases/download/$version/talosctl-linux-amd64" \
    --output "$lab/talosctl-$version"
  printf '%s  %s\n' "$expected" "$lab/talosctl-$version" | sha256sum --check --strict
  chmod 0700 "$lab/talosctl-$version"
}
download_ctl "$old_version" 97d08e5584e56114659f131e95e227910d1f3b427d26360dca2af3ed821b71f8
download_ctl "$new_version" 823deb86e20d79f08d000b266e63e4bffc772ee80364ce405bad5659bcacfb18

curl --fail --silent --show-error --location --retry 3 --max-time 180 \
  "https://factory.talos.dev/image/$baseline_schematic/$old_version/metal-amd64.iso" \
  --output "$lab/talos.iso"
qemu-img create -f qcow2 "$lab/disk.qcow2" 16G
qemu-system-x86_64 \
  -accel kvm -machine q35 -cpu host -smp 2 -m 6144 \
  -display none -monitor none -serial "file:$lab/console.log" \
  -drive "file=$lab/disk.qcow2,if=virtio,format=qcow2" -cdrom "$lab/talos.iso" \
  -boot order=cd \
  -nic user,model=virtio-net-pci,hostfwd=tcp:127.0.0.1:50000-:50000 \
  >"$lab/qemu.log" 2>&1 &
vm_pid=$!

old_ctl="$lab/talosctl-$old_version"
cfg="$lab/config"
export TALOSCONFIG="$cfg/talosconfig"
endpoint=127.0.0.1
client_version="$old_version"

talos() {
  timeout 15s "$lab/talosctl-$client_version" --endpoints "$endpoint" --nodes "$endpoint" "$@"
}

wait_for() {
  local attempts=$1 description=$2
  local attempt
  shift 2
  for (( attempt = 1; attempt <= attempts; attempt++ )); do
    if "$@"; then
      printf 'Verified %s\n' "$description"
      return
    fi
    kill -0 "$vm_pid" || return
    sleep 5
  done
  printf 'Timed out waiting for %s\n' "$description" >&2
  return 1
}

version_is() {
  talos version --json 2>/dev/null | jq -e --arg expected "$1" '.version.tag == $expected' >/dev/null
}

cat >"$lab/sans.yaml" <<'YAML'
machine:
  certSANs: [127.0.0.1]
YAML
"$old_ctl" gen config disposable-talos "https://10.0.2.15:6443" \
  --install-disk /dev/vda --install-image "$baseline_image" \
  --config-patch "@$lab/sans.yaml" \
  --config-patch "@$fixture_dir/libvirt-files.yaml" \
  --with-docs=false --with-examples=false --output-dir "$cfg"
maintenance_ready() {
  talos version --insecure --json 2>/dev/null | jq -e '.version.tag != null' >/dev/null
}
wait_for 18 'Talos maintenance API' maintenance_ready
talos apply-config --insecure --file "$cfg/controlplane.yaml"
wait_for 24 "$old_version installed from the pinned baseline" version_is "$old_version"
talos version --short
talos get extensions

# Do not wait for a Ready Kubernetes node on the intentionally unbootstrapped VM.
timeout 8m "$old_ctl" --endpoints "$endpoint" --nodes "$endpoint" upgrade \
  --image "$candidate_image" --drain=false --reboot-mode=powercycle --wait=false
client_version="$new_version"
wait_for 18 "$new_version installed from the pinned candidate" version_is "$new_version"
talos version --short
talos get extensions | tee "$lab/extensions.txt"
grep -F 'libvirtd' "$lab/extensions.txt"

socket_ready() {
  talos ls /run/libvirt/virtqemud-sock 2>/dev/null | grep -Fq virtqemud-sock
}

test_libvirt() {
  local mode=$1
  wait_for 8 'virtqemud socket' socket_ready || {
    talos service ext-virtqemud status
    talos logs ext-virtqemud --tail 30
    return 1
  }

  local probe
  probe="$(base64 -w0 "$fixture_dir/guest-probe.sh")" || return
  timeout 4m "$lab/talosctl-$client_version" --endpoints "$endpoint" --nodes "$endpoint" debug \
    docker.io/library/ubuntu@sha256:562111b88caa79c71391c0c4d3c2114a7d5c35915c20561fd893cb1e07929e6b \
    --args "/bin/bash,-c,echo $probe | base64 -d | /bin/bash -s -- $mode" </dev/null | tee "$lab/probe.log" || return
  # Require the probe's completion marker even if the debug stream closes early.
  grep -Fxq 'Verified non-root KVM guest boot and stop' "$lab/probe.log"
}

read_new_boot_id() {
  local observed
  observed="$(talos read /proc/sys/kernel/random/boot_id 2>/dev/null)" || return
  [[ -n "$observed" && "$observed" != "$previous_boot_id" ]]
}

cat "$cfg/controlplane.yaml" "$fixture_dir/libvirt-accounts.yaml" >"$lab/candidate.yaml"
talos apply-config --mode=no-reboot --file "$lab/candidate.yaml"
probe_failed=0
test_libvirt seed || probe_failed=$?
if (( probe_failed == 0 )); then
  for reboot_number in 1 2; do
    previous_boot_id="$(talos read /proc/sys/kernel/random/boot_id)"
    talos reboot --mode=powercycle --wait=false
    wait_for 24 "candidate reboot $reboot_number" read_new_boot_id
    version_is "$new_version"
    test_libvirt verify || { probe_failed=$?; break; }
  done
fi

# Remove the new configuration documents before booting the older image.
talos apply-config --mode=no-reboot --file "$cfg/controlplane.yaml"
previous_boot_id="$(talos read /proc/sys/kernel/random/boot_id)"
talos rollback
# The extension's pre-shutdown hook alone can take up to 5m10s.
wait_for 80 'reboot after rollback request' read_new_boot_id
if version_is "$old_version"; then
  printf 'Verified boot-slot rollback to %s\n' "$old_version"
else
  talos version --short
  echo 'Boot-slot rollback did not load the baseline. Rehearsing recovery with the pinned baseline installer.'
  timeout 8m "$lab/talosctl-$client_version" --endpoints "$endpoint" --nodes "$endpoint" upgrade \
    --image "$baseline_image" --drain=false --reboot-mode=powercycle --wait=false
fi
client_version="$old_version"
wait_for 24 "recovery boot to $old_version" version_is "$old_version"
talos version --short
talos get extensions | tee "$lab/recovered-extensions.txt"
grep -F "$baseline_schematic" "$lab/recovered-extensions.txt"
exit "$probe_failed"
