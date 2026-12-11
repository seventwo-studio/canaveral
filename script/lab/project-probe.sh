#!/usr/bin/env bash
set -euo pipefail
umask 077

usage() {
  cat <<'HELP'
Usage: script/lab/project-probe.sh GUEST CONTAINERD_NAMESPACE SERVICE_ID [QUERIES [INTERVAL]]

Probes a Canaveral service from inside its project network on GUEST. It
uses the network namespace of a running task in CONTAINERD_NAMESPACE
(org-<32 hex>) that listens on TCP 8080 and asks that task's project
resolver for the A record of svc-SERVICE_ID.cnv QUERIES times (default
10, 1-3600) INTERVAL seconds apart (default 3, 0.1-10, at most three
decimals) on a fixed schedule. It then fetches http://<answer>:8080/
from the same namespace. Each query prints its send time, the rcode (or
`timeout`) and the answer. A query counts as answered when it returns
NOERROR with the address of a task listening on 8080, the same address
every time. The probe prints the answered count, every unanswered query
and the longest unanswered run, then the HTTP status. Exit 0 only when
every query was answered and HTTP was 200. Several probes may run at
once. CANAVERAL_LAB_CONTAINERD_SOCKET and CANAVERAL_LAB_CTR override the
guest's private containerd socket and ctr paths.
HELP
}

bad_usage() {
  printf 'project-probe: %s\n' "$1" >&2
  usage >&2
  exit 2
}

if [[ $# == 1 && $1 == --help ]]; then usage; exit 0; fi
[[ $# -ge 3 && $# -le 5 ]] || bad_usage 'expected GUEST CONTAINERD_NAMESPACE SERVICE_ID [QUERIES [INTERVAL]]'
guest=$1
namespace=$2
service=$3
queries=${4:-10}
interval=${5:-3}
[[ $namespace =~ ^org-[0-9a-f]{32}$ ]] || bad_usage 'invalid containerd namespace'
[[ $service =~ ^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$ ]] ||
  bad_usage 'invalid service ID'
if [[ ! $queries =~ ^[1-9][0-9]{0,3}$ ]] || (( queries > 3600 )); then
  bad_usage 'QUERIES must be 1-3600'
fi
[[ $interval =~ ^([0-9]{1,2})(\.([0-9]{1,3}))?$ ]] || bad_usage 'INTERVAL must be 0.1-10 seconds'
fraction=${BASH_REMATCH[3]}000
interval_ms=$(( 10#${BASH_REMATCH[1]} * 1000 + 10#${fraction:0:3} ))
(( interval_ms >= 100 && interval_ms <= 10000 )) || bad_usage 'INTERVAL must be 0.1-10 seconds'
socket=${CANAVERAL_LAB_CONTAINERD_SOCKET:-/var/lib/canaveral-host/run/containerd.sock}
ctr=${CANAVERAL_LAB_CTR:-/opt/canaveral-container-runtime/bin/ctr}
[[ $socket == /* && $ctr == /* ]] || bad_usage 'socket and ctr paths must be absolute'
lab=$(dirname "${BASH_SOURCE[0]}")/lab

exec "$lab" run "$guest" --root -- bash -s -- "$namespace" "$service" "$queries" "$interval_ms" "$socket" "$ctr" <<'GUEST'
set -euo pipefail
namespace=$1 service=$2 queries=$3 interval_ms=$4 socket=$5 ctr=$6
tasks() { "$ctr" --address "$socket" --namespace "$namespace" tasks list; }
seconds() { printf '%d.%03d' $(($1 / 1000)) $(($1 % 1000)); }
date -u +%FT%T.%3NZ
pids=() addresses=()
for pid in $(tasks | awk 'NR > 1 && $3 == "RUNNING" {print $2}' | sort -n); do
  if nsenter --target "$pid" --net -- ss -H -ltn 'sport = :8080' | grep -q .; then
    pids+=("$pid")
    addresses+=("$(nsenter --target "$pid" --net -- ip -4 -o addr show scope global |
      awk 'NR == 1 {sub(/\/.*/, "", $4); print $4}')")
  fi
done
if [[ ${#pids[@]} == 0 ]]; then
  printf 'expected a running task listening on TCP 8080, found none\n' >&2
  exit 3
fi
pid=${pids[0]}
resolver=$(awk '$1 == "nameserver" {print $2; exit}' "/proc/$pid/root/etc/resolv.conf")
[[ -n $resolver ]]
printf 'from task %s address %s resolver %s; task addresses on 8080: %s\n' \
  "$pid" "${addresses[0]}" "$resolver" "${addresses[*]}"
answered=0 run=0 longest=0 expected='' failures=()
start=$(date +%s%N)
for (( i = 1; i <= queries; i++ )); do
  sent=$(date -u +%T.%3N)
  reply=$(nsenter --target "$pid" --net -- dig +tries=1 +time=1 +noall +comments +answer \
    @"$resolver" "svc-$service.cnv" A |
    awk '/status:/ {s = $6; sub(/,$/, "", s)} /IN[ \t]+A[ \t]/ {a = $NF} END {print (s == "" ? "timeout" : s), a}')
  read -r rcode answer <<<"$reply"
  ok=0
  if [[ $rcode == NOERROR && -n ${answer:-} && " ${addresses[*]} " == *" $answer "* ]]; then
    if [[ -z $expected ]]; then expected=$answer; fi
    if [[ $answer == "$expected" ]]; then ok=1; fi
  fi
  printf '%s dns %s %s\n' "$sent" "$rcode" "${answer:--}"
  if (( ok )); then
    answered=$((answered + 1)) run=0
  else
    failures+=("$sent $rcode ${answer:--}")
    run=$((run + 1))
    if (( run > longest )); then longest=$run; fi
  fi
  if (( i < queries )); then
    # Keep a fixed schedule so a slow reply does not stretch the sample.
    next=$((start + i * interval_ms * 1000000))
    wait=$(( next - $(date +%s%N) ))
    if (( wait > 0 )); then sleep "$(printf '%d.%09d' $((wait / 1000000000)) $((wait % 1000000000)))"; fi
  fi
done
elapsed=$(( ($(date +%s%N) - start) / 1000000 ))
printf 'dns answered %s/%s over %s s; longest unanswered run %s queries (%s s)\n' \
  "$answered" "$queries" "$(seconds "$elapsed")" "$longest" "$(seconds $((longest * interval_ms)))"
for failure in "${failures[@]}"; do printf 'unanswered %s\n' "$failure"; done
status=none
if [[ -n $expected ]]; then
  status=$(nsenter --target "$pid" --net -- curl -sS -m 5 -o /dev/null -w '%{http_code} %{size_download}' \
    "http://$expected:8080/" || true)
fi
printf 'http %s:8080 from the task network namespace: %s\n' "${expected:-none}" "$status"
[[ $answered == "$queries" && $status == 200\ * ]]
GUEST
