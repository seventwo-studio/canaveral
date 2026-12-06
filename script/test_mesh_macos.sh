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
logs=$(mktemp -d)
trap 'rm -rf "$logs"' EXIT

# run_fixture NAME [MUTATION LABEL]
# Without a mutation the fixture must pass. With one, the test-only switch
# disables that admission check and the fixture must fail at LABEL: the
# designated assertion, not an earlier or unrelated one.
run_fixture() {
  local name=$1 mutation=${2:-} label=${3:-}
  local log="$logs/$name${mutation:+-$mutation}.log" status=0
  # Keep the diagnostics readable by the runner account after the privileged test.
  # shellcheck disable=SC2024
  sudo -n /usr/bin/env MESH_MACOS_HOSTED=1 ${mutation:+MESH_MACOS_MUTATION=$mutation} "$fixture" \
    --exact "macos::native::qualification::$name" --ignored --nocapture >"$log" 2>&1 || status=$?
  if [[ -n $mutation ]]; then
    if ((status != 0)) && grep -q "WIRE_ASSERT_FAIL $label$" "$log"; then
      echo "MUTATION caught $mutation at $label"
      return
    fi
    cat "$log" >&2
    observed=$(awk '/WIRE_ASSERT_FAIL / { sub(/^.*WIRE_ASSERT_FAIL /, ""); print; exit }' "$log")
    printf 'FAILED: mutation %s: expected WIRE_ASSERT_FAIL %s / %s\n' "$mutation" "$label" "${observed:-fixture exited $status}" >&2
    exit 1
  fi
  if ((status == 0)); then
    cat "$log"
    return
  fi
  cat "$log" >&2
  assertion=$(awk '/^ASSERT / { sub(/^ASSERT /, ""); last=$0 } END { print last }' "$log")
  observed=$(awk '/FIXTURE_PANIC / { sub(/^.*FIXTURE_PANIC /, ""); print; exit }' "$log")
  printf 'FAILED: %s: %s: expected success / %s\n' "$name" "${assertion:-macOS fixture startup}" "${observed:-fixture exited $status}" >&2
  exit "$status"
}

run_fixture macos_wire_fixture
run_fixture macos_production_route_fixture
run_fixture macos_production_route_fixture deadline deadline-egress
run_fixture macos_production_route_fixture revision required-revision-egress
