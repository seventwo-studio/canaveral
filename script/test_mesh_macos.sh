#!/usr/bin/env bash
set -euo pipefail

if [[ ${GITHUB_ACTIONS:-} != true || ${RUNNER_OS:-} != macOS || $(uname -m) != arm64 ]]; then
  echo "macOS wire qualification requires a disposable Apple silicon GitHub runner" >&2
  exit 1
fi

echo "PREFLIGHT $(sw_vers -productVersion), $(uname -srvm)"
if ! sudo -n /usr/bin/true; then
  echo "PREFLIGHT macOS wire qualification requires passwordless sudo for utun and PF_ROUTE" >&2
  exit 1
fi
artifacts=$(cargo test -p canaveral-mesh --lib --features macos-wire-tests --locked --no-run --message-format=json)
fixture=$(jq -er 'select(.reason == "compiler-artifact" and .target.name == "canaveral_mesh" and .profile.test) | .executable' <<<"$artifacts")
sudo -n /usr/bin/env MESH_MACOS_HOSTED=1 "$fixture" \
  --exact macos::native::qualification::macos_wire_fixture --ignored --nocapture
