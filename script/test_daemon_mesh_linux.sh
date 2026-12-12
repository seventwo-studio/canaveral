#!/usr/bin/env bash
# Two disposable mesh namespaces. The TLS lane uses the original namespace.
set -Eeuo pipefail
# shellcheck source=script/lib/mesh_linux_links.sh
source "$(dirname "$0")/lib/mesh_linux_links.sh"

if [[ $# == 0 ]]; then
  artifacts=$(cargo build --locked -p canaverald -p canaveral-cli --message-format=json)
  set -- "$(jq -er 'select(.reason == "compiler-artifact" and .target.name == "canaverald" and .executable != null) | .executable' <<<"$artifacts")"
fi
[[ $# == 1 && -x $1 ]]
if [[ $EUID != 0 ]]; then
  exec sudo -n bash "$0" "$1"
fi

daemon=$1
client="$(dirname "$daemon")/canaveral"
[[ -x $client ]]
umask 077
scratch=$(mktemp -d)
pins="$scratch/bpffs"
a="cnv-daemon-a-$$"
b="cnv-daemon-b-$$"
host_a="cnv-host-a-$$"
host_b="cnv-host-b-$$"
router="cnv-router-$$"
guest="cnv-guest-$$"
provision="$(dirname "$0")/provision_mesh_linux.sh"
topology_a=false topology_b=false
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
  if [[ $topology_a == true ]]; then
    prepare_topology teardown "$host_a" "$a" "$control_node" 1 2 192.0.2.2 || { ip netns del "$a"; result=1; }
  fi
  if [[ $topology_b == true ]]; then
    prepare_topology teardown "$host_b" "$b" "$member_node" 2 1 192.0.2.6 || { ip netns del "$b"; result=1; }
  fi
  for ns in "$host_a" "$host_b" "$router" "$guest"; do ip netns del "$ns" 2>/dev/null || true; done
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

for ns in "$host_a" "$router" "$host_b"; do
  ip netns add "$ns"
  ip netns exec "$ns" sysctl -qw net.ipv4.ip_forward=1
  ip -n "$ns" link set lo up
done
ip -n "$host_a" link add lab0 type veth peer name lan-a netns "$router"
ip -n "$host_b" link add lab0 type veth peer name lan-b netns "$router"
ip -n "$host_a" addr add 192.0.2.1/30 dev lab0
ip -n "$host_b" addr add 192.0.2.5/30 dev lab0
ip -n "$router" addr add 192.0.2.2/30 dev lan-a
ip -n "$router" addr add 192.0.2.6/30 dev lan-b
ip -n "$host_a" link set lab0 up
ip -n "$host_b" link set lab0 up
ip -n "$router" link set lan-a up
ip -n "$router" link set lan-b up
mesh_wait_link carrier lab0 -n "$host_a"
mesh_wait_link carrier lab0 -n "$host_b"
mesh_wait_link carrier lan-a -n "$router"
mesh_wait_link carrier lan-b -n "$router"
mesh_run ip -n "$router" -4 route add 198.18.124.1/32 via 192.0.2.1 dev lan-a
mesh_run ip -n "$router" -4 route add 198.18.124.2/32 via 192.0.2.5 dev lan-b
# Each daemon runs in its host namespace, as on a provisioned host: the
# host routes to the mesh endpoints are in the namespace the daemon checks.
# The hosts reach each other's management address through the router.
management_path() {
  mesh_run ip -n "$1" -4 route add "$2" via "$3" dev lab0
}
management_path "$host_a" 192.0.2.4/30 192.0.2.2
management_path "$host_b" 192.0.2.0/30 192.0.2.6

ip netns exec "$host_a" "$daemon" --output json serve --state-dir "$control_dir" --runtime-dir "$control_dir/runtime" \
  --bind 127.0.0.1:0 --replication-bind 127.0.0.1:27131 --enrolment-bind 192.0.2.1:0 \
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
  ip netns exec "$host_a" "$client" --output json --api "http://$api" --session-file "$scratch/session.json" "$@"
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
ip netns exec "$host_b" "$daemon" --output json join --state-dir "$member_dir" --offer-file "$scratch/offer" >"$scratch/member"
installation=$(jq -er .installationId "$scratch/member")
member_node=$(jq -er .nodeId "$scratch/member")

prepare_topology() {
  local mode=$1 host=$2 namespace=$3 id=$4 number=$5 peer=$6 next_hop=$7
  # Enter only the network namespace. The provisioner publishes its
  # named mesh namespace in this fixture's shared mount namespace.
  local -a approval=()
  if [[ $mode == prepare ]]; then approval=(--acknowledge-host-forwarding); fi
  nsenter --net="/run/netns/$host" bash "$provision" "$mode" "${approval[@]}" --namespace "$namespace" --host-link cnvhost0 \
    --installation "$installation" --node "$id" --gateway 169.254.241.1 \
    --endpoint "198.18.124.$number" --peer "198.18.124.$peer=$next_hop"
}

management_route() {
  local route
  route=$(mesh_run ip -n "$1" -j -4 route get "$2") || return
  jq -ce 'select(type == "array" and length == 1) | .[0] |
    select(.dev | type == "string") | {dev, prefsrc, gateway, via}' <<<"$route" ||
    { printf 'Expected one management route to %s in %s, observed: %s\n' "$2" "$1" "$route" >&2; return 1; }
}
assert_management_route() {
  local namespace=$1 target=$2 expected=$3 actual
  actual=$(management_route "$namespace" "$target") || return
  jq -en --argjson expected "$expected" --argjson actual "$actual" '$expected == $actual' >/dev/null ||
    { printf 'Management route to %s in %s changed\n  expected: %s\n  observed: %s\n' "$target" "$namespace" "$expected" "$actual" >&2; return 1; }
}
old_a=$(management_route "$host_a" 192.0.2.2)
old_b=$(management_route "$host_b" 192.0.2.6)
prepare_topology prepare "$host_a" "$a" "$control_node" 1 2 192.0.2.2
topology_a=true
prepare_topology prepare "$host_b" "$b" "$member_node" 2 1 192.0.2.6
topology_b=true
prepare_topology prepare "$host_a" "$a" "$control_node" 1 2 192.0.2.2
prepare_topology prepare "$host_b" "$b" "$member_node" 2 1 192.0.2.6
assert_management_route "$host_a" 192.0.2.2 "$old_a"
assert_management_route "$host_b" 192.0.2.6 "$old_b"
echo 'ASSERT ACTUAL_DAEMON_MESH_ROUTED_PROVISION'

# A routed host executor adds project bridges and their host ports to the
# mesh namespace. A provisioning rerun recognises them by their network
# labels and still refuses any other link.
project_hash=0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef
project_bridge="cb${project_hash:0:12}"
project_label="canaveral-network:00000000-0000-4000-8000-000000000001:$project_hash"
ip netns add "$guest"
mesh_run ip -n "$b" link add "$project_bridge" type bridge
mesh_run ip -n "$b" link set "$project_bridge" alias "$project_label"
mesh_run ip -n "$b" link add cv00112233aabb type veth peer name eth0 netns "$guest"
mesh_run ip -n "$b" link set cv00112233aabb alias "$project_label:fixture"
mesh_run ip -n "$b" link set cv00112233aabb master "$project_bridge"
prepare_topology prepare "$host_b" "$b" "$member_node" 2 1 192.0.2.6
mesh_run ip -n "$b" link add stray0 type dummy
if prepare_topology prepare "$host_b" "$b" "$member_node" 2 1 192.0.2.6 2>"$scratch/stray.err"; then
  echo 'Provisioning accepted a foreign link in the mesh namespace' >&2
  exit 1
fi
grep -q 'namespace contains an unowned interface' "$scratch/stray.err"
mesh_run ip -n "$b" link del stray0
mesh_run ip -n "$b" link del cv00112233aabb
mesh_run ip -n "$b" link del "$project_bridge"
ip netns del "$guest"
echo 'ASSERT ACTUAL_DAEMON_MESH_PROVISION_PROJECT_LINKS'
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
ip netns exec "$host_b" "$daemon" --output json serve --control false --state-dir "$member_dir" \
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

# The worker repairs drift on its own: nothing here asks it to check. A
# deleted peer route comes back through its route notification or its
# periodic check, and traffic resumes after a fresh grant.
worker_logged() {
  grep -q "$2" "$1-worker.log"
}
peer_route() {
  [[ -n $(ip -n "$1" -6 route show "$2" dev cnvwg0) ]]
}
peer_route "$a" "$b_overlay"
mesh_run ip -n "$a" -6 route del "$b_overlay" dev cnvwg0
wait_for 15 worker_logged "$control_dir" mesh_enforcement_repaired
worker_logged "$control_dir" mesh_enforcement_diverged
peer_route "$a" "$b_overlay"
wait_for 40 both_paths
wait_for 15 ping_peer "$a" "$b_overlay"
echo 'ASSERT ACTUAL_DAEMON_MESH_WORKER_REPAIR'

# A network manager that restarts and renews DHCP drops and re-adds the
# uplink address. The kernel then removes every route through the uplink
# without a route notification, the provisioned host route to the peer
# among them, and the manager restores only its own routes.
owned_peer_route() {
  [[ -n $(ip -n "$host_b" -4 route show exact 198.18.124.1/32 proto 99) ]]
}
underlay_missing() {
  status "$member_dir" | jq -e --arg peer "$control_node" '
    .mesh.needsOperator == "mesh_underlay_route_missing" and
    any(.mesh.peers[]; .nodeId == $peer and .underlayRouteMissing and (.directPathVerified | not))' >/dev/null
}
underlay_clear() {
  status "$member_dir" | jq -e '.mesh.needsOperator == null and all(.mesh.peers[]; .underlayRouteMissing | not)' >/dev/null
}
daemon_logged() {
  grep -q "\"condition\":\"$2\"" "$scratch/$1.log"
}
owned_peer_route
mesh_run ip -n "$host_b" addr del 192.0.2.5/30 dev lab0
mesh_run ip -n "$host_b" addr add 192.0.2.5/30 dev lab0
management_path "$host_b" 192.0.2.0/30 192.0.2.6
if owned_peer_route; then
  echo 'The address flap left the provisioned peer route in place' >&2
  exit 1
fi
wait_for 5 underlay_missing
wait_for 5 daemon_logged member mesh_underlay_route_missing
if ping_peer "$b" "$a_overlay"; then
  echo 'Overlay traffic passed without the underlay route' >&2
  exit 1
fi
# The condition names the operator's fix: rerun the provisioner.
prepare_topology prepare "$host_b" "$b" "$member_node" 2 1 192.0.2.6
owned_peer_route
wait_for 5 underlay_clear
wait_for 5 daemon_logged member mesh_underlay_route_restored
wait_for 40 both_paths
wait_for 15 ping_peer "$b" "$a_overlay"
echo 'ASSERT ACTUAL_DAEMON_MESH_UNDERLAY_ROUTE_RESTORE'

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

for pid in "${pids[@]}"; do kill -KILL "$pid" 2>/dev/null || true; done
for pid in "${pids[@]}"; do wait "$pid" 2>/dev/null || true; done
pids=()
prepare_topology teardown "$host_a" "$a" "$control_node" 1 2 192.0.2.2
topology_a=false
prepare_topology teardown "$host_b" "$b" "$member_node" 2 1 192.0.2.6
topology_b=false
prepare_topology teardown "$host_a" "$a" "$control_node" 1 2 192.0.2.2
assert_management_route "$host_a" 192.0.2.2 "$old_a"
assert_management_route "$host_b" 192.0.2.6 "$old_b"
echo 'ASSERT ACTUAL_DAEMON_MESH_ROUTED_TEARDOWN'
