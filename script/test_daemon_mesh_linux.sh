#!/usr/bin/env bash
# Two disposable mesh namespaces. The TLS lane uses the original namespace.
set -Eeuo pipefail

if [[ $# == 0 ]]; then
  artifacts=$(cargo build --locked -p canaverald --message-format=json)
  set -- "$(jq -er 'select(.reason == "compiler-artifact" and .target.name == "canaverald" and .executable != null) | .executable' <<<"$artifacts")"
fi
[[ $# == 1 && -x $1 ]]
if [[ $EUID != 0 ]]; then
  exec sudo -n bash "$0" "$1"
fi

daemon=$1
umask 077
scratch=$(mktemp -d)
pins="$scratch/bpffs"
a="cnv-daemon-a-$$"
b="cnv-daemon-b-$$"
pids=()
cleanup() {
  local result=$?
  for pid in "${pids[@]}"; do kill -KILL "$pid" 2>/dev/null || true; done
  for pid in "${pids[@]}"; do wait "$pid" 2>/dev/null || true; done
  if ((result != 0)); then
    for log in "$scratch"/*.log; do
      if [[ -f $log ]]; then
        printf '%s\n' "${log##*/}" >&2
        awk '!(/"level":"INFO"/ && /RaftMsg::ExternalCommand, cmd: Heartbeat/)' "$log" | tail -n 25 >&2
      fi
    done
  fi
  ip netns del "$a" 2>/dev/null || true
  ip netns del "$b" 2>/dev/null || true
  if mountpoint -q "$pins"; then umount "$pins" || result=1; fi
  rm -rf "$scratch"
  exit "$result"
}
trap cleanup EXIT

diagnostics() {
  local name=$1 dir=$2 worker_log="$2-worker.log"
  [[ -n $dir ]] || return 0
  printf '%s mesh status\n' "$name" >&2
  "$daemon" --output json status --local --state-dir "$dir" --runtime-dir "$dir/runtime" |
    jq -c '{daemonRunning, mesh}' >&2 || true
  printf '%s mesh worker last error\n' "$name" >&2
  local last_error=""
  if [[ -f $worker_log ]]; then
    last_error=$(jq -Rrc 'fromjson? | select(.level == "WARN" or .level == "ERROR" or .code != null)' "$worker_log" | tail -n 2)
  fi
  printf '%s\n' "${last_error:-No error logged by the worker.}" >&2
}

wait_for() {
  local limit=$((SECONDS + $1))
  shift
  until "$@"; do
    if ((SECONDS >= limit)); then
      printf 'Daemon mesh condition timed out: %s\n' "$1" >&2
      diagnostics control "${control_dir:-}"
      diagnostics member "${member_dir:-}"
      return 1
    fi
    sleep .2
  done
}

control_dir="$scratch/a"
member_dir="$scratch/b"
mkdir -p "$control_dir/runtime" "$member_dir/runtime" "$pins"
mount -t bpf -o mode=0700 bpf "$pins"
touch "$scratch/control.log" "$scratch/member.log"
printf 'Daemon mesh fixture operator password\n' >"$scratch/password"

"$daemon" --output json serve --state-dir "$control_dir" --runtime-dir "$control_dir/runtime" \
  --bind 127.0.0.1:0 --replication-bind 127.0.0.1:0 --enrolment-bind 127.0.0.1:0 \
  --mesh-advertise 198.18.124.1:51820 >"$scratch/control.log" 2>&1 &
control_pid=$!
pids+=("$control_pid")

log_address() {
  jq -Rrj --arg name "$1" 'fromjson? | select(.fields.message == $name) | .fields.address' "$scratch/control.log"
}
control_listening() {
  api=$(log_address 'control role listening')
  enrolment=$(log_address 'node enrolment listening')
  [[ -n $api && -n $enrolment && -f $control_dir/operator-setup.token ]]
}
wait_for 30 control_listening
cli() {
  "$daemon" --output json --api "http://$api" --session-file "$scratch/session.json" "$@"
}
cli setup --credential-file "$control_dir/operator-setup.token" --password-file "$scratch/password" \
  --display-name "Fixture operator" >"$scratch/account"
account=$(jq -er .id "$scratch/account")
cli login "$account" --password-file "$scratch/password" >/dev/null
cli node list >"$scratch/nodes"
control_node=$(jq -er '.items[0].id' "$scratch/nodes")
printf '{"control":false,"host":["vm"]}\n' >"$scratch/host-roles"
cli join-token create --endpoint "$enrolment" --roles-file "$scratch/host-roles" >"$scratch/offer.json"
jq -er .joinString "$scratch/offer.json" >"$scratch/offer"
"$daemon" --output json join --state-dir "$member_dir" --offer-file "$scratch/offer" >"$scratch/member"
installation=$(jq -er .installationId "$scratch/member")
member_node=$(jq -er .nodeId "$scratch/member")

ip netns add "$a"
ip netns add "$b"
ip -n "$a" link add uplink type veth peer name uplink netns "$b"
topology() {
  local ns=$1 id=$2 number=$3 owner="canaveral/$installation/$2"
  ip -n "$ns" link add mesh-lan type bridge
  ip -n "$ns" link add mesh-wan type bridge
  ip -n "$ns" link add g-in type veth peer name g-out
  ip -n "$ns" link set g-in master mesh-lan
  ip -n "$ns" link set g-out master mesh-wan
  ip -n "$ns" link set uplink master mesh-wan
  for device in mesh-lan mesh-wan g-in g-out uplink; do ip -n "$ns" link set "$device" alias "$owner"; done
  for device in mesh-wan g-in g-out uplink; do ip -n "$ns" link set "$device" addrgenmode none; done
  ip -n "$ns" addr add "198.18.124.$number/24" dev mesh-lan
  for device in lo mesh-lan mesh-wan uplink; do ip -n "$ns" link set "$device" up; done
  [[ -n $id ]]
}
topology "$a" "$control_node" 1
topology "$b" "$member_node" 2
start_worker() {
  local ns=$1 directory=$2
  mkdir "$directory/adapter"
  ip netns exec "$ns" "$daemon" --output json mesh-worker --socket "$directory/runtime/mesh.sock" \
    --bpffs "$pins" --adapter-runtime "$directory/adapter" \
    --inside g-in --outside g-out --underlay mesh-lan >"$directory-worker.log" 2>&1 &
  pids+=("$!")
}
start_worker "$a" "$control_dir"
start_worker "$b" "$member_dir"
"$daemon" --output json serve --control false --state-dir "$member_dir" \
  --runtime-dir "$member_dir/runtime" --mesh-advertise 198.18.124.2:51820 >"$scratch/member.log" 2>&1 &
pids+=("$!")

status() {
  "$daemon" --output json status --local --state-dir "$1" --runtime-dir "$1/runtime"
}
data_path() {
  status "$1" | jq -er --arg peer "$2" '
    select(.daemonRunning and .mesh.gate == "open") |
    .mesh.peers[] | select(.nodeId == $peer and .directPathVerified and .revisionApplied > 0) |
    .overlayAddress'
}
both_paths() {
  a_overlay=$(data_path "$member_dir" "$control_node") &&
  b_overlay=$(data_path "$control_dir" "$member_node")
}
wait_for 60 both_paths
ping_peer() {
  ip netns exec "$1" ping -6 -n -c1 -W1 -w1 "$2" >/dev/null
}
wait_for 15 ping_peer "$a" "$b_overlay"
wait_for 15 ping_peer "$b" "$a_overlay"
echo 'ASSERT ACTUAL_DAEMON_MESH_TRAFFIC'

kill -STOP "$control_pid"
member_gate_expired() {
  status "$member_dir" | jq -e '.daemonRunning and .mesh.gate == "expired"' >/dev/null
}
wait_for 35 member_gate_expired
if ping_peer "$b" "$a_overlay"; then
  echo 'Expired daemon grant passed overlay traffic' >&2
  exit 1
fi
kill -CONT "$control_pid"
wait_for 40 both_paths
wait_for 15 ping_peer "$b" "$a_overlay"
echo 'ASSERT ACTUAL_DAEMON_MESH_AUTHORITY_RECOVERY'

remove_member() {
  cli node show "$member_node" >"$scratch/member-node" &&
  cli node remove "$member_node" --version "$(jq -er .version "$scratch/member-node")" >/dev/null
}
wait_for 15 remove_member
withdrawn() {
  status "$control_dir" | jq -e --arg peer "$member_node" \
    '.mesh.condition == "mesh_enforced" and all(.mesh.peers[]; .nodeId != $peer)' >/dev/null
}
wait_for 20 withdrawn
if ping_peer "$a" "$b_overlay"; then
  echo 'Removed peer remains reachable' >&2
  exit 1
fi
echo 'ASSERT ACTUAL_DAEMON_MESH_REVOCATION'
