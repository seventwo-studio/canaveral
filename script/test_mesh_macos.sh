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

ran="$logs/ran"
: >"$ran"

# ran_exactly LOG OUTCOME: libtest ran one test and it had OUTCOME. A filter
# that matches nothing runs zero tests and exits 0, so exit status alone does
# not show that the named fixture ran.
ran_exactly() {
  local log=$1 outcome=$2
  grep -qx 'running 1 test' "$log" || return 1
  case $outcome in
  ok) grep -Eq '^test result: ok\. 1 passed; 0 failed' "$log" ;;
  failed) grep -Eq '^test result: FAILED\. 0 passed; 1 failed' "$log" ;;
  esac
}

# run_fixture NAME [MUTATION LABEL]
# Without a mutation the fixture must pass. With one, the test-only switch
# disables that admission check and the fixture must fail at LABEL: the
# designated assertion, not an earlier or unrelated one, with egress the lo0
# capture observed. A timeout or a missing precondition prints no
# captured count, so it never qualifies.
run_fixture() {
  local name=$1 mutation=${2:-} label=${3:-}
  local log="$logs/$name${mutation:+-$mutation}.log" status=0 captured
  # Keep the diagnostics readable by the runner account after the privileged test.
  # shellcheck disable=SC2024
  sudo -n /usr/bin/env MESH_MACOS_HOSTED=1 ${mutation:+MESH_MACOS_MUTATION=$mutation} "$fixture" \
    --exact "macos::native::qualification::$name" --ignored --nocapture >"$log" 2>&1 || status=$?
  if [[ -n $mutation ]]; then
    captured=$(sed -nE "s/^.*WIRE_ASSERT_FAIL $label captured=([1-9][0-9]*)$/\1/p" "$log" | head -n 1)
    if ((status != 0)) && ran_exactly "$log" failed && grep -qx "MUTATION $mutation" "$log" &&
      [[ -n $captured ]]; then
      grep -E '^(MUTATION |ASSERT )|WIRE_ASSERT_FAIL ' "$log"
      echo "MUTATION_RUN mutation=$mutation fixture=$name failed_at=$label captured=$captured required_failure=yes" | tee -a "$ran"
      return
    fi
    cat "$log" >&2
    observed=$(awk '/WIRE_ASSERT_FAIL / { sub(/^.*WIRE_ASSERT_FAIL /, ""); print; exit }' "$log")
    printf 'FAILED: mutation %s: expected WIRE_ASSERT_FAIL %s captured=N with N > 0 / %s\n' "$mutation" "$label" "${observed:-fixture exited $status}" >&2
    exit 1
  fi
  if ((status == 0)) && ran_exactly "$log" ok; then
    cat "$log"
    echo "FIXTURE_RUN fixture=$name result=passed" | tee -a "$ran"
    return
  fi
  cat "$log" >&2
  if ((status == 0)); then
    printf 'FAILED: %s: the fixture did not run exactly one test\n' "$name" >&2
    exit 1
  fi
  assertion=$(awk '/^ASSERT / { sub(/^ASSERT /, ""); last=$0 } END { print last }' "$log")
  observed=$(awk '/FIXTURE_PANIC / { sub(/^.*FIXTURE_PANIC /, ""); print; exit }' "$log")
  printf 'FAILED: %s: %s: expected success / %s\n' "$name" "${assertion:-macOS fixture startup}" "${observed:-fixture exited $status}" >&2
  exit "$status"
}

run_fixture macos_wire_fixture
run_fixture macos_wire_fixture pf-widen-pass foreign-ingress-dropped
run_fixture macos_packet_filter_fixture
run_fixture macos_packet_filter_fixture pf-keep-pass stale-pass-dropped
run_fixture macos_production_route_fixture
run_fixture macos_production_route_fixture deadline deadline-egress
run_fixture macos_production_route_fixture revision required-revision-egress
# Last and alone: pf keeps listing the foreign anchor this fixture loads
# before the block anchor, even once flushed, and every other fixture's
# provisioning refuses while it is listed. The runner is discarded after.
run_fixture macos_foreign_anchor_fixture

# Every run must have left its line; a skipped or silently passing run fails.
expected=(
  "FIXTURE_RUN fixture=macos_wire_fixture result=passed"
  "MUTATION_RUN mutation=pf-widen-pass fixture=macos_wire_fixture failed_at=foreign-ingress-dropped captured=[1-9][0-9]* required_failure=yes"
  "FIXTURE_RUN fixture=macos_packet_filter_fixture result=passed"
  "MUTATION_RUN mutation=pf-keep-pass fixture=macos_packet_filter_fixture failed_at=stale-pass-dropped captured=[1-9][0-9]* required_failure=yes"
  "FIXTURE_RUN fixture=macos_production_route_fixture result=passed"
  "MUTATION_RUN mutation=deadline fixture=macos_production_route_fixture failed_at=deadline-egress captured=[1-9][0-9]* required_failure=yes"
  "MUTATION_RUN mutation=revision fixture=macos_production_route_fixture failed_at=required-revision-egress captured=[1-9][0-9]* required_failure=yes"
  "FIXTURE_RUN fixture=macos_foreign_anchor_fixture result=passed"
)
for line in "${expected[@]}"; do
  if ! grep -qx "$line" "$ran"; then
    printf 'FAILED: missing run record: %s\n' "$line" >&2
    exit 1
  fi
done
echo "QUALIFIED macOS wire: ${#expected[@]} runs recorded"
