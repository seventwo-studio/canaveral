#!/usr/bin/env bash
set -euo pipefail
umask 077

usage() {
  cat <<'HELP'
Usage: script/lab/project-probe.sh GUEST CONTAINERD_NAMESPACE SERVICE_ID [QUERIES]

Probes a Canaveral service from inside its project network on GUEST. It
selects the single running task in CONTAINERD_NAMESPACE (org-<32 hex>) that
listens on TCP 8080, asks the task's project resolver for the A record of
svc-SERVICE_ID.cnv QUERIES times (default 10, 1-60) three seconds apart from
that task's network namespace, then fetches http://<task address>:8080/ from
the same namespace. It prints one line per query and the HTTP status line.
Exit 0 only when every query returned the task address and HTTP was 200.
CANAVERAL_LAB_CONTAINERD_SOCKET and CANAVERAL_LAB_CTR override the guest's
private containerd socket and ctr paths.
HELP
}

bad_usage() {
  printf 'project-probe: %s\n' "$1" >&2
  usage >&2
  exit 2
}

if [[ $# == 1 && $1 == --help ]]; then usage; exit 0; fi
[[ $# == 3 || $# == 4 ]] || bad_usage 'expected GUEST CONTAINERD_NAMESPACE SERVICE_ID [QUERIES]'
guest=$1
namespace=$2
service=$3
queries=${4:-10}
[[ $namespace =~ ^org-[0-9a-f]{32}$ ]] || bad_usage 'invalid containerd namespace'
[[ $service =~ ^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$ ]] ||
  bad_usage 'invalid service ID'
if [[ ! $queries =~ ^[1-9][0-9]?$ ]] || (( queries > 60 )); then
  bad_usage 'QUERIES must be 1-60'
fi
socket=${CANAVERAL_LAB_CONTAINERD_SOCKET:-/var/lib/canaveral-host/run/containerd.sock}
ctr=${CANAVERAL_LAB_CTR:-/opt/canaveral-container-runtime/bin/ctr}
[[ $socket == /* && $ctr == /* ]] || bad_usage 'socket and ctr paths must be absolute'
lab=$(dirname "${BASH_SOURCE[0]}")/lab

exec "$lab" run "$guest" --root -- bash -s -- "$namespace" "$service" "$queries" "$socket" "$ctr" <<'GUEST'
set -euo pipefail
namespace=$1 service=$2 queries=$3 socket=$4 ctr=$5
tasks() { "$ctr" --address "$socket" --namespace "$namespace" tasks list; }
date -u +%FT%T.%3NZ
pids=()
for pid in $(tasks | awk 'NR > 1 && $3 == "RUNNING" {print $2}'); do
  if nsenter --target "$pid" --net -- ss -H -ltn 'sport = :8080' | grep -q .; then pids+=("$pid"); fi
done
if [[ ${#pids[@]} != 1 ]]; then
  printf 'expected one running task listening on TCP 8080, found %s\n' "${#pids[@]}" >&2
  exit 3
fi
pid=${pids[0]}
resolver=$(awk '$1 == "nameserver" {print $2; exit}' "/proc/$pid/root/etc/resolv.conf")
address=$(nsenter --target "$pid" --net -- ip -4 -o addr show scope global |
  awk 'NR == 1 {sub(/\/.*/, "", $4); print $4}')
[[ -n $resolver && -n $address ]]
printf 'task %s address %s resolver %s\n' "$pid" "$address" "$resolver"
answered=0
for (( i = 1; i <= queries; i++ )); do
  reply=$(nsenter --target "$pid" --net -- dig +tries=1 +time=1 +noall +comments +answer \
    @"$resolver" "svc-$service.cnv" A | awk '/status:/ {s = $6} /IN[ \t]+A[ \t]/ {a = $NF} END {print s, a}')
  printf '%s dns %s\n' "$(date -u +%T.%1N)" "$reply"
  if [[ $reply == "NOERROR, $address" ]]; then answered=$((answered + 1)); fi
  if (( i < queries )); then sleep 3; fi
done
printf 'dns answered %s/%s\n' "$answered" "$queries"
status=$(nsenter --target "$pid" --net -- curl -sS -m 5 -o /dev/null -w '%{http_code} %{size_download}' \
  "http://$address:8080/" || true)
printf 'http %s:8080 from the task network namespace: %s\n' "$address" "$status"
[[ $answered == "$queries" && $status == 200\ * ]]
GUEST
