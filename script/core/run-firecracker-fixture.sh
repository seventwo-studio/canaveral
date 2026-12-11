#!/usr/bin/env bash
set -euo pipefail

if [[ ${1:-} == --fixture-ns ]]; then
    store=$2
    group=$3
    shift 3
    ip link set lo up
    ip addr add 192.0.2.1/24 dev lo
    exec env CNV_FC_STORE="$store" CNV_FC_CGROUP="$group" CNV_FC_FIXTURE_NS=1 "$@"
fi

log=$(mktemp)
trap 'rm -f -- "$log"' EXIT
# Put a reachable canary in the caller's network namespace. The sandbox
# creates its own namespace and can reach neither this canary nor the host.
command=(sudo -n unshare --net bash "${BASH_SOURCE[0]}" --fixture-ns "${CNV_FC_STORE:?}" "${CNV_FC_CGROUP:?}" "$@")
status=0
"${command[@]}" 2>"$log" || status=$?
if (( status != 0 )); then
    printf 'Command:' >&2
    printf ' %q' "${command[@]}" >&2
    printf '\nExit status: %s\nStderr:\n' "$status" >&2
    cat "$log" >&2
fi
exit "$status"
