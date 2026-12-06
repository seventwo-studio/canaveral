#!/usr/bin/env bash
set -euo pipefail

summary=${GITHUB_STEP_SUMMARY:-/dev/stdout}
# The network namespace disappears on exit, even on failure.
sudo -n unshare --net -- sh -ec '
  ip link set lo up
  ping -c 1 -W 2 127.0.0.1
'
echo 'Network namespace: created and loopback verified.' >> "$summary"

if [[ ! -c /dev/kvm ]]; then
  echo 'KVM: /dev/kvm absent on this runner. KVM tests cannot run here.' >> "$summary"
elif sudo -n sh -ec 'exec 3<>/dev/kvm'; then
  echo 'KVM: /dev/kvm present and opens read-write with runner sudo.' >> "$summary"
  # Add the KVM driver smoke test here when the driver lands.
else
  echo 'KVM: /dev/kvm present but cannot be opened with runner sudo.' >> "$summary"
  exit 1
fi
