#!/usr/bin/env bash
set -euo pipefail
umask 077

usage() {
  cat <<'HELP'
Usage: script/lab/capture-http.sh GUEST OUTPUT_DIRECTORY SERVER_PROJECT_IPV4 [SECONDS]

Captures project DNS (UDP 53) and HTTP to SERVER_PROJECT_IPV4:8080 on every
interface of GUEST, limited to the subnet of the Canaveral project bridge
that routes to that address (workload-to-workload frames bypass the bridge
device itself), for at most
SECONDS (default 120, 10-600) or 64 packets. Start it before creating the
client. It writes client-http.pcap, client-http-capture.log and
client-http-decoded.log to OUTPUT_DIRECTORY and refuses to overwrite them.
Exit 0 only when the capture holds a DNS query and answer, a GET and an
HTTP/1.1 200 OK response.
HELP
}

bad_usage() {
  printf 'capture-http: %s\n' "$1" >&2
  usage >&2
  exit 2
}

if [[ $# == 1 && $1 == --help ]]; then usage; exit 0; fi
[[ $# == 3 || $# == 4 ]] || bad_usage 'expected GUEST OUTPUT_DIRECTORY SERVER_PROJECT_IPV4 [SECONDS]'
guest=$1
output=$2
address=$3
seconds=${4:-120}
octet='(25[0-5]|2[0-4][0-9]|1[0-9][0-9]|[1-9]?[0-9])'
[[ $address =~ ^$octet\.$octet\.$octet\.$octet$ ]] || bad_usage 'invalid IPv4 address'
if [[ ! $seconds =~ ^[1-9][0-9]{1,2}$ ]] || (( seconds < 10 || seconds > 600 )); then
  bad_usage 'SECONDS must be 10-600'
fi
[[ -n $output ]] || bad_usage 'empty output directory'
lab=$(dirname "${BASH_SOURCE[0]}")/lab
mkdir -p -- "$output"
set -o noclobber

status=0
"$lab" run "$guest" --root -- bash -s -- "$address" "$seconds" \
  >"$output/client-http.pcap" 2>"$output/client-http-capture.log" <<'GUEST' || status=$?
set -euo pipefail
address=$1
seconds=$2
bridge=$(ip -j route get "$address" |
  jq -er 'if length==1 then .[0].dev else error("ambiguous route") end')
ip -j -details link show dev "$bridge" | jq -e '
  length==1 and .[0].linkinfo.info_kind=="bridge" and
  (.[0].ifalias|startswith("canaveral-network:"))' >/dev/null
subnet=$(ip -j -4 route show dev "$bridge" proto kernel scope link |
  jq -er 'if length==1 then .[0].dst else error("expected one project route") end')
# Port-to-port traffic between workloads never reaches the bridge device,
# so capture every interface and keep only this project's DNS and server.
printf 'Capturing project %s (bridge %s) for DNS and %s:8080 from %s\n' \
  "$subnet" "$bridge" "$address" "$(date -u +%FT%T.%3NZ)" >&2
exec timeout --signal=INT "$seconds" tcpdump -p -n -U -s 0 -c 64 -i any -w - \
  "(udp port 53 and net $subnet) or (ip and tcp and host $address and port 8080)"
GUEST
[[ $status == 0 || $status == 124 ]] || exit "$status"

decoded=$output/client-http-decoded.log
tcpdump -nn -tttt -A -r "$output/client-http.pcap" >"$decoded" \
  2>>"$output/client-http-capture.log"
missing=()
grep -aFq '.53: ' "$decoded" || missing+=('DNS query')
grep -aFq '.53 > ' "$decoded" || missing+=('DNS answer')
grep -aFq 'GET / HTTP/' "$decoded" || missing+=('GET')
grep -aFq 'HTTP/1.1 200 OK' "$decoded" || missing+=('HTTP/1.1 200 OK')
grep -aE '\.53: |\.53 > |GET / HTTP/|HTTP/1\.1 200 OK' "$decoded" || true
if (( ${#missing[@]} )); then
  printf 'capture-http: capture lacks: %s\n' "${missing[*]}" >&2
  exit 1
fi
