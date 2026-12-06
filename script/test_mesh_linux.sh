#!/usr/bin/env bash
# Runs only in two disposable namespaces. The adapter itself invokes no tools.

expect_reconnect() {
  local rebuilt_ns=$1 rebuilt_address=$2 peer_ns=$3 peer_address=$4
  # The rebuilt side has no session. The unchanged side can still send with
  # its old session until WireGuard's retry timer starts a new handshake.
  expect_ping "$rebuilt_ns" "$peer_address" && expect_ping "$peer_ns" "$rebuilt_address"
}

# Let the portable regression exercise the ping order without creating a namespace.
if [[ ${BASH_SOURCE[0]} != "$0" ]]; then return; fi
set -euo pipefail

if [[ $# == 0 ]]; then
  artifacts=$(cargo test -p canaveral-mesh --lib --features linux-wire-tests --locked --no-run --message-format=json)
  set -- "$(jq -er 'select(.reason == "compiler-artifact" and .target.name == "canaveral_mesh" and .profile.test) | .executable' <<<"$artifacts")"
fi
if [[ $# != 1 || ! -x $1 ]]; then
  echo "usage: sudo bash script/test_mesh_linux.sh /absolute/path/to/canaveral_mesh_unit_test" >&2
  exit 2
fi
if [[ $EUID != 0 ]]; then
  exec sudo -n bash "$0" "$1"
fi
fixture=$1
for tool in ip wg tc tcpdump ping mount umount stat modprobe timeout awk xxd; do
  command -v "$tool" >/dev/null || { echo "mesh wire test requires $tool" >&2; exit 1; }
done
echo "PREFLIGHT kernel $(uname -srvm)"
echo "PREFLIGHT host capabilities (effective mask; BPF=39, NET_ADMIN=12, SYS_ADMIN=21)"
awk '/^(Uid|CapEff|CapBnd|Seccomp):/' /proc/self/status
for module in wireguard sch_netem; do
  if modprobe "$module"; then
    echo "PREFLIGHT modprobe $module OK"
  else
    echo "PREFLIGHT modprobe $module failed; checking the live facility for built-in support"
  fi
done
scratch=$(mktemp -d)
pins="$scratch/bpffs"
a="cnv-mesh-a-$$"
b="cnv-mesh-b-$$"
pida='' pidb='' capture='' mounted=''
cleanup() {
  local result=$?
  trap - EXIT
  if [[ $result != 0 ]]; then
    echo "Mesh wire test failed. Fixture and capture logs:" >&2
    for log in "$scratch"/*.log; do
      if [[ -f $log ]]; then
        echo "--- ${log##*/} ---" >&2
        cat "$log" >&2 || true
      fi
    done
  fi
  for pid in "$pida" "$pidb" "$capture"; do
    if [[ -n $pid ]]; then kill -KILL "$pid" 2>/dev/null || true; wait "$pid" 2>/dev/null || true; fi
  done
  ip netns del "$a" 2>/dev/null || true
  ip netns del "$b" 2>/dev/null || true
  if [[ -n $mounted ]]; then
    if ! umount "$pins"; then
      echo "Could not unmount fixture bpffs at $pins" >&2
      exit 1
    fi
  fi
  rm -rf "$scratch"
  exit "$result"
}
trap cleanup EXIT
# ip netns exec remounts /sys in the child mount namespace. A mount under
# this scratch directory remains visible there and is shared across restarts.
mkdir -m 700 "$pins"
mount -t bpf -o mode=0700 bpf "$pins" || { echo "PREFLIGHT missing writable bpffs or CAP_SYS_ADMIN at $pins" >&2; exit 1; }
mounted=1
preflight_failed=0
for ns in "$a" "$b"; do
  ip netns add "$ns" || { echo "PREFLIGHT cannot create network namespace $ns" >&2; exit 1; }
  echo "PREFLIGHT $ns capabilities (effective mask; BPF=39, NET_ADMIN=12, SYS_ADMIN=21)"
  ip netns exec "$ns" awk '/^(Uid|CapEff|CapBnd|Seccomp):/' /proc/self/status
  # 0xcafe4a11 is BPF_FS_MAGIC; %T's spelling depends on coreutils.
  if fs=$(ip netns exec "$ns" stat -f -c '%t' "$pins") && [[ $fs == cafe4a11 ]]; then
    echo "PREFLIGHT $ns bpffs visible at $pins"
  else
    echo "PREFLIGHT $ns missing bpffs at $pins (filesystem: ${fs:-unavailable})" >&2
    preflight_failed=1
  fi
done
if ip -n "$a" link add wg-probe type wireguard; then
  echo "PREFLIGHT kernel WireGuard link creation OK"
  if ip netns exec "$a" wg show wg-probe listen-port; then
    echo "PREFLIGHT WireGuard generic-netlink device read OK"
  else
    echo "PREFLIGHT WireGuard generic-netlink device read failed" >&2
    preflight_failed=1
  fi
  ip -n "$a" link del wg-probe
else
  echo "PREFLIGHT kernel WireGuard link creation failed (CONFIG_WIREGUARD or CAP_NET_ADMIN)" >&2
  preflight_failed=1
fi
installation=00000000-0000-0000-0000-000000000011
for node in 1 2; do
  ns=$a
  [[ $node == 1 ]] || ns=$b
  owner="canaveral/$installation/00000000-0000-0000-0000-00000000000$node"
  mkdir -m 700 "$scratch/$node"
  ip -n "$ns" link add mesh-lan type bridge
  ip -n "$ns" link add mesh-wan type bridge
  ip -n "$ns" link add g-in type veth peer name g-out
  ip -n "$ns" link set g-in master mesh-lan
  ip -n "$ns" link set g-out master mesh-wan
  for device in mesh-lan mesh-wan g-in g-out; do ip -n "$ns" link set "$device" alias "$owner"; done
  for device in mesh-wan g-in g-out; do ip -n "$ns" link set "$device" addrgenmode none; done
  ip -n "$ns" addr add "198.18.123.$node/24" dev mesh-lan
  for device in lo mesh-lan mesh-wan g-in g-out; do ip -n "$ns" link set "$device" up; done
done

if ip netns exec "$a" tc qdisc add dev g-in root netem delay 1ms; then
  ip netns exec "$a" tc qdisc del dev g-in root
  echo "PREFLIGHT netem qdisc add and delete OK"
else
  echo "PREFLIGHT netem qdisc unavailable (CONFIG_NET_SCH_NETEM or CAP_NET_ADMIN)" >&2
  preflight_failed=1
fi
if ! ip netns exec "$a" env "MESH_FIXTURE_PINS=$pins" \
  "$fixture" --exact linux::native::qualification::linux_kernel_preflight --ignored --nocapture; then
  preflight_failed=1
fi
if [[ $preflight_failed != 0 ]]; then
  echo "PREFLIGHT failed. The required Linux wire assertions did not run." >&2
  exit 1
fi
ip -n "$a" link add uplink type veth peer name uplink netns "$b"
for ns in "$a" "$b"; do
  ip -n "$ns" link set uplink addrgenmode none
  ip -n "$ns" link set uplink master mesh-wan
  ip -n "$ns" link set uplink up
done

invoke() {
  local ns=$1 node=$2 key=$3
  shift 3
  exec ip netns exec "$ns" env "MESH_FIXTURE_DIR=$scratch/$node" "MESH_FIXTURE_PINS=$pins" \
    "MESH_FIXTURE_NODE=$node" "MESH_FIXTURE_KEY=$key" "$@" \
    "$fixture" --exact linux::native::qualification::linux_wire_fixture --ignored --nocapture
}

poll_log() {
  local file=$1 after=$2 pattern=$3
  for ((attempt=0; attempt<200; attempt++)); do
    if tail -n "+$((after + 1))" "$file" | grep -Eq "$pattern"; then return 0; fi
    if grep -q 'panicked at' "$file"; then break; fi
    sleep .05
  done
  echo "Timed out waiting for $pattern in ${file##*/}" >&2
  return 1
}

start() {
  local ns=$1 node=$2 key=$3
  local fifo="$scratch/$node.in" log="$scratch/$node.log"
  rm -f "$fifo"
  mkfifo "$fifo"
  if [[ $node == 1 ]]; then
    exec 3<>"$fifo"
    invoke "$ns" "$node" "$key" <&3 >"$log" 2>&1 &
    pida=$!
  else
    exec 4<>"$fifo"
    invoke "$ns" "$node" "$key" <&4 >"$log" 2>&1 &
    pidb=$!
  fi
  if ! poll_log "$log" 0 '^OK ready$'; then
    echo "Mesh adapter in namespace $ns failed to become ready. Adapter output follows:" >&2
    cat "$log" >&2
    return 1
  fi
}

command_to() {
  local node=$1 text=$2 pattern=$3
  local log="$scratch/$node.log" offset
  offset=$(wc -l <"$log")
  if [[ $node == 1 ]]; then printf '%s\n' "$text" >&3; else printf '%s\n' "$text" >&4; fi
  poll_log "$log" "$offset" "$pattern"
}

delivery_state() {
  local node ns
  awk 'NR == 1 { printf "Boot clock at delivery failure %.0f ms\n", 1000*$1 }' /proc/uptime || true
  for node in 1 2; do
    ns=$a
    [[ $node == 1 ]] || ns=$b
    echo "Fixture $node ($ns) revision and grant history"
    awk '/^OK (apply|gate) |^GATE_STATE /' "$scratch/$node.log" || true
    echo "Live link"
    ip -n "$ns" -d link show dev mesh-wg || true
    echo "Live overlay routes"
    ip -n "$ns" route show dev mesh-wg || true
    echo "Peer public keys and latest handshake (Unix seconds, 0 if none)"
    ip netns exec "$ns" wg show mesh-wg latest-handshakes || true
    echo "Peer endpoints"
    ip netns exec "$ns" wg show mesh-wg endpoints || true
  done
}

expect_ping() {
  local ns=$1 address=$2 attempt
  for ((attempt=0; attempt<15; attempt++)); do
    if ip netns exec "$ns" ping -n -c1 -W1 -w1 "$address" >/dev/null; then return 0; fi
  done
  echo "Expected overlay delivery from $ns to $address" >&2
  delivery_state >&2
  return 1
}

expect_drop() {
  if ip netns exec "$1" ping -n -c1 -W1 -w1 "$2" >/dev/null; then
    echo "Unexpected overlay delivery from $1 to $2" >&2
    delivery_state >&2
    return 1
  fi
}

wait_deadline() {
  local deadline=$1
  for ((attempt=0; attempt<200; attempt++)); do
    if awk -v deadline="$deadline" 'NR == 1 { exit !(1000*$1 >= deadline+30) }' /proc/uptime; then
      return 0
    fi
    sleep .05
  done
  echo "Boot clock did not reach the deadline" >&2
  return 1
}

key_fixture() {
  local byte
  printf -v byte '%03o' "$1"
  for ((i=0; i<32; i++)); do printf '%b' "\\$byte"; done |
    base64 -w0 | wg pubkey | base64 -d | od -An -v -tx1 | tr -d ' \n'
}
key_a=$(key_fixture 11)
key_b=$(key_fixture 22)
key_rotated=$(key_fixture 33)
key_spare=$(key_fixture 44)

echo "ASSERT foreign interface remains untouched"
ip -n "$a" link add mesh-wg type wireguard
(invoke "$a" 1 11 MESH_EXPECT_FOREIGN=1) >"$scratch/unmarked.log" 2>&1
grep -q '^OK foreign$' "$scratch/unmarked.log"
ip -n "$a" -d link show mesh-wg >"$scratch/unmarked-link.log"
if grep -q 'alias ' "$scratch/unmarked-link.log"; then
  echo "Adapter marked an existing unowned WireGuard link" >&2
  exit 1
fi
ip -n "$a" link set mesh-wg alias foreign-fixture
(invoke "$a" 1 11 MESH_EXPECT_FOREIGN=1) >"$scratch/foreign.log" 2>&1
grep -q '^OK foreign$' "$scratch/foreign.log"
ip -n "$a" -d link show mesh-wg | grep -q 'alias foreign-fixture'
ip -n "$a" link del mesh-wg
ip -n "$a" link add other-wg type wireguard
ip -n "$a" link set other-wg alias foreign-fixture

start "$a" 1 11
ip -n "$a" -d link show other-wg | grep -q 'alias foreign-fixture'
ip -n "$a" -d link show mesh-wg | grep -q "alias canaveral/$installation/"
start "$b" 2 22
command_to 1 "apply 1 2 $key_b 3 $key_spare" '^OK apply 1$'
command_to 2 "apply 1 1 $key_a" '^OK apply 1$'
command_to 1 'path 2' '^OK path$'
command_to 2 'path 1' '^OK path$'
command_to 2 'gate 1 60000' '^OK gate '
echo "ASSERT default drop and required revision ahead"
expect_drop "$b" 10.123.42.1
command_to 1 'gate 2 60000' '^OK gate '
expect_drop "$b" 10.123.42.1

echo "ASSERT two peers exchange encrypted overlay traffic"
command_to 1 'gate 1 60000' '^OK gate '
expect_ping "$a" 10.123.42.2
expect_ping "$b" 10.123.42.1
command_to 1 'stats 2' '^OK stats$'
command_to 1 'capture' '^OK capture$'
grep '^NETLINK_FIXTURE ' "$scratch/1.log"

echo "ASSERT peer removal and fresh handshake after re-add"
command_to 1 "apply 2 3 $key_spare" '^OK apply 2$'
expect_drop "$b" 10.123.42.1
command_to 1 "apply 3 2 $key_b 3 $key_spare" '^OK apply 3$'
command_to 1 'path 2' '^OK path$'
expect_reconnect "$a" 10.123.42.1 "$b" 10.123.42.2

echo "ASSERT zero-overlap rotation"
command_to 1 "apply 4 2 $key_rotated 3 $key_spare" '^OK apply 4$'
command_to 1 'path 2' '^OK path$'
# Force B's old key to attempt a new handshake instead of reusing its session.
command_to 2 'gate 1 60000' '^OK gate '
expect_drop "$b" 10.123.42.1
printf 'quit\n' >&4
wait "$pidb"
pidb=
start "$b" 2 33
command_to 2 "apply 2 1 $key_a" '^OK apply 2$'
command_to 2 'path 1' '^OK path$'
command_to 2 'gate 2 60000' '^OK gate '
expect_reconnect "$b" 10.123.42.2 "$a" 10.123.42.1

echo "ASSERT out-of-band widened native allowed prefix fails read-back"
rotated_base64=$(printf '%s' "$key_rotated" | xxd -r -p | base64 -w0)
ip netns exec "$a" wg set mesh-wg peer "$rotated_base64" allowed-ips 10.123.42.0/24
command_to 1 'mismatch' '^OK mismatch$'
command_to 1 "apply 5 2 $key_rotated 3 $key_spare" '^OK apply 5$'
expect_reconnect "$a" 10.123.42.1 "$b" 10.123.42.2

echo "ASSERT kernel grant expires while daemon is stopped"
command_to 1 'gate 5 5000' '^OK gate '
deadline=$(awk '/^OK gate / { deadline=$3 } END { print deadline }' "$scratch/1.log")
kill -STOP "$pida"
expect_reconnect "$a" 10.123.42.1 "$b" 10.123.42.2
wait_deadline "$deadline"
expect_drop "$b" 10.123.42.1
kill -CONT "$pida"

wire_capture() {
  local file=$1
  ip netns exec "$b" timeout -s INT 6 tcpdump -U -n -l -c1 -i uplink 'udp dst port 4506' >"$file" 2>&1 &
  capture=$!
  poll_log "$file" 0 'listening on uplink'
}

echo "ASSERT local UDP relay egress crosses the boundary"
command_to 1 'gate 5 60000' '^OK gate '
command_to 1 'bind-relay' '^OK bind-relay$'
ip netns exec "$b" bash -c 'printf "%s" "relay receive fixture" > /dev/udp/198.18.123.1/4505'
command_to 1 'receive-relay' '^OK receive-relay$'
wire_capture "$scratch/relay.log"
command_to 1 'relay 2 3 5000' '^OK relay$'
wait "$capture"
capture=
grep -q '1 packet captured' "$scratch/relay.log"
command_to 1 'revoke-relay' '^OK revoke-relay$'

echo "ASSERT netem-queued relay packet cannot leave after the grant expires"
ip netns exec "$a" tc qdisc add dev g-in root netem delay 3500ms
wire_capture "$scratch/queued.log"
command_to 1 'gate 5 1500' '^OK gate '
deadline=$(awk '/^OK gate / { deadline=$3 } END { print deadline }' "$scratch/1.log")
command_to 1 'relay 2 3 5000' '^OK relay$'
ip netns exec "$a" tc -s qdisc show dev g-in | grep -Eq 'backlog [1-9][0-9]*b [1-9][0-9]*p'
wait_deadline "$deadline"
command_to 1 'gate 5 60000' '^OK gate '
ip netns exec "$a" tc -s qdisc show dev g-in | grep -Eq 'backlog [1-9][0-9]*b [1-9][0-9]*p'
set +e
wait "$capture"
status=$?
set -e
capture=
[[ $status == 124 ]]
grep -q '0 packets captured' "$scratch/queued.log"
ip netns exec "$a" tc qdisc del dev g-in root

echo "ASSERT SIGKILL drops immediately and restart begins closed"
command_to 1 'gate 5 60000' '^OK gate '
expect_reconnect "$a" 10.123.42.1 "$b" 10.123.42.2
kill -KILL "$pida"
wait "$pida" 2>/dev/null || true
pida=
expect_drop "$b" 10.123.42.1
start "$a" 1 11
expect_drop "$b" 10.123.42.1
command_to 1 "apply 6 2 $key_rotated 3 $key_spare" '^OK apply 6$'
command_to 1 'path 2' '^OK path$'
expect_drop "$b" 10.123.42.1
command_to 1 'gate 6 60000' '^OK gate '
expect_reconnect "$a" 10.123.42.1 "$b" 10.123.42.2

echo "ASSERT uninstall removes the owned interface and BPF pins"
command_to 1 'uninstall' '^OK uninstall$'
wait "$pida"
pida=
if ip -n "$a" link show mesh-wg; then
  echo "Owned WireGuard link survived uninstall" >&2
  exit 1
fi
[[ ! -e "$pins/$installation-00000000-0000-0000-0000-000000000001" ]]
