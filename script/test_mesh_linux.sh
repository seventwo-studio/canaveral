#!/usr/bin/env bash
# Runs only in two disposable namespaces. The adapter itself invokes no tools.

expect_reconnect() {
  local rebuilt_ns=$1 rebuilt_address=$2 peer_ns=$3 peer_address=$4
  # The rebuilt side has no session. The unchanged side can still send with
  # its old session until WireGuard's roughly 15-second new-handshake timer fires.
  expect_ping "$rebuilt_ns" "$peer_address" && expect_ping "$peer_ns" "$rebuilt_address"
}

gate_applied() {
  local node=$1 lifetime=$2 revision
  revision=$(awk '/^OK apply [0-9]+$/ { applied=$3 } END { if (!applied) exit 1; print applied }' "$scratch/$node.log") || return
  command_to "$node" "gate $revision $lifetime" '^OK gate '
}

assert_drift_fence() {
  local log="$scratch/drift-wire.log" ping_status=0
  command_to 1 'reject-live-gate' '^OK reject-live-gate$'
  grep '^DRIFT_FENCE ' "$scratch/1.log"
  start_drift_capture "$log"
  ip netns exec "$a" ping -n -c1 -W1 -w1 10.123.42.2 >/dev/null || ping_status=$?
  assert_drift_capture "$log"
  if [[ $ping_status != 1 ]]; then
    failure="expected post-fence overlay ping to time out / ping exit $ping_status"
    return 1
  fi
}

assert_drift_capture() {
  local log=$1 status=0 packets
  wait "$capture" || status=$?
  capture=''
  if [[ $status != 0 && $status != 124 ]] || ! grep -Fxq '0 packets dropped by kernel' "$log" ||
    ! packets=$(awk '/^[0-9]+ packets? captured$/ { print $1; n++ } END { if (n != 1) exit 1 }' "$log"); then
    failure="expected completed lossless post-fence capture / tcpdump status $status or missing capture totals"
    return 1
  fi
  # Count all packets accepted by the capture filter, even if the ping received a reply.
  if [[ $packets != 0 ]]; then
    echo 'WIRE_ASSERT_FAIL drift' >&2
    failure="expected zero new A datagrams (length any) / saw $packets at the far uplink"
    echo "$failure" >&2
    delivery_state >&2
    return 1
  fi
}

# Let the portable regressions exercise fixture sequencing without creating namespaces.
if [[ ${BASH_SOURCE[0]} != "$0" ]]; then return; fi
set -Eeuo pipefail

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
if [[ ${MESH_FIXTURE_SUITE_CHILD:-0} == 0 ]]; then
  MESH_FIXTURE_SUITE_CHILD=1 bash "$0" "$fixture"
  mutation_log=$(mktemp)
  trap 'rm -f "$mutation_log"' EXIT
  for mutation in egress revision deadline drift; do
    if MESH_FIXTURE_SUITE_CHILD=1 MESH_FIXTURE_MUTATION="$mutation" bash "$0" "$fixture" >"$mutation_log" 2>&1; then
      echo "FAILED: $mutation mutation: expected its wire assertion to fail / fixture passed" >&2
      exit 1
    fi
    if ! grep -Fxq "WIRE_ASSERT_FAIL $mutation" "$mutation_log"; then
      echo "Wire suite failed before exercising the $mutation mutation" >&2
      cat "$mutation_log" >&2
      exit 1
    fi
    echo "MUTATION caught $mutation"
  done
  exit
fi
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
pida='' pidb='' capture='' far_capture='' inner_capture='' flow_a='' flow_b='' mounted=''
assertion='preflight'
failure=''
stage() {
  assertion=$1
  echo "ASSERT $assertion"
}

record_failure() {
  if [[ -z $failure ]]; then
    failure="expected successful command / $2 exited $1"
  fi
}

trap 'record_failure "$?" "$BASH_COMMAND"' ERR
cleanup() {
  local result=$?
  trap - EXIT ERR
  if [[ $result != 0 ]]; then
    echo "Mesh wire test failed. Fixture and capture logs:" >&2
    for log in "$scratch"/*.log; do
      if [[ -f $log ]]; then
        echo "--- ${log##*/} ---" >&2
        cat "$log" >&2 || true
      fi
    done
  fi
  for pid in "$pida" "$pidb" "$capture" "$far_capture" "$inner_capture" "$flow_a" "$flow_b"; do
    if [[ -n $pid ]]; then kill -KILL "$pid" 2>/dev/null || true; wait "$pid" 2>/dev/null || true; fi
  done
  ip netns del "$a" 2>/dev/null || true
  ip netns del "$b" 2>/dev/null || true
  if [[ -n $mounted ]]; then
    if ! umount "$pins"; then
      echo "Could not unmount fixture bpffs at $pins" >&2
      result=1
      failure="expected bpffs unmounted / umount failed at $pins"
    fi
  fi
  if ! rm -rf "$scratch"; then
    result=1
    failure="expected fixture directory removed / cleanup failed at $scratch"
  fi
  if [[ $result != 0 ]]; then
    echo "FAILED: $assertion: ${failure:-expected fixture success / exit $result}" >&2
  fi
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
  for device in lo mesh-lan mesh-wan; do ip -n "$ns" link set "$device" up; done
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
  node=1
  [[ $ns == "$a" ]] || node=2
  ip -n "$ns" link set uplink alias "canaveral/$installation/00000000-0000-0000-0000-00000000000$node"
  ip -n "$ns" link set uplink up
done

invoke() {
  local ns=$1 node=$2 key=$3
  shift 3
  local mutation=''
  [[ $node != 1 ]] || mutation=${MESH_FIXTURE_MUTATION:-}
  exec ip netns exec "$ns" env "MESH_FIXTURE_DIR=$scratch/$node" "MESH_FIXTURE_PINS=$pins" \
    "MESH_FIXTURE_NODE=$node" "MESH_FIXTURE_KEY=$key" "MESH_FIXTURE_MUTATION=$mutation" "$@" \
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
  failure="expected overlay delivery from $ns to $address / no echo reply"
  echo "$failure" >&2
  delivery_state >&2
  return 1
}

expect_drop() {
  if ip netns exec "$1" ping -n -c1 -W1 -w1 "$2" >/dev/null; then
    failure="expected overlay drop from $1 to $2 / received an echo reply"
    echo "$failure" >&2
    delivery_state >&2
    return 1
  fi
}

start_wire_capture() {
  ip netns exec "$b" tcpdump -n -l -tt -i uplink 'udp src port 51820' >"$scratch/far-wire.log" 2>&1 &
  far_capture=$!
  poll_log "$scratch/far-wire.log" 0 'listening on uplink'
}

start_drift_capture() {
  local log=$1
  # Open a fresh packet socket after the fixture's fence acknowledgement.
  # Stop on the first leak or at the capture deadline once the probe has run.
  ip netns exec "$b" timeout -k 2 -s INT 3 tcpdump --immediate-mode -n -l -tt -c1 \
    -i uplink 'src host 198.18.123.1 and udp src port 51820' >"$log" 2>&1 &
  capture=$!
  poll_log "$log" 0 'listening on uplink'
}

start_inner_capture() {
  ip netns exec "$a" tcpdump -n -l -tt -Q in -i mesh-wg 'icmp and src 10.123.42.2' >"$scratch/inner.log" 2>&1 &
  inner_capture=$!
  poll_log "$scratch/inner.log" 0 'listening on mesh-wg'
}

wire_count() {
  local node=$1 payload_size=${2:-}
  awk -v source="198.18.123.$node.51820" -v size="$payload_size" \
    '$3 == source && /UDP, length/ && (size == "" || $NF == size) { hits++ } END { print hits+0 }' "$scratch/far-wire.log"
}

assert_no_wire() {
  local label=$1 before=$2 payload_size=${3:-}
  local after
  after=$(wire_count 1 "$payload_size")
  if [[ $after != "$before" ]]; then
    echo "WIRE_ASSERT_FAIL $label" >&2
    failure="expected zero new A datagrams (length ${payload_size:-any}) / saw $((after-before)) at the far uplink"
    echo "$failure" >&2
    delivery_state >&2
    return 1
  fi
}

plain_count() {
  awk '/ICMP echo request/ { hits++ } END { print hits+0 }' "$scratch/inner.log"
}

assert_rejected_existing_session() {
  local wire_before plain_before
  wire_before=$(wire_count 2 672)
  plain_before=$(plain_count)
  ip netns exec "$b" ping -n -c1 -W1 -w1 -s601 10.123.42.1 >/dev/null || true
  if [[ $(wire_count 2 672) -le $wire_before || $(plain_count) != "$plain_before" ]]; then
    echo "Expected old-session ciphertext at the uplink and no decrypted traffic at A" >&2
    delivery_state >&2
    return 1
  fi
}

assert_flow_loss() {
  awk '/packets transmitted/ { found=1; bad=($1 < 230 || $1-$4 > 2) } END { if (!found || bad) exit 1 }' "$1"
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

stage "capability probe refuses before creating lock and pins"
# An adapter that mutates state before checking privileges would leave the fixture's files.
(invoke "$a" 1 11 MESH_EXPECT_PROBE_REFUSAL=1) >"$scratch/probe-refusal.log" 2>&1
grep -q '^OK probe-refusal$' "$scratch/probe-refusal.log"

stage "foreign interface remains untouched"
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

stage "crash intent adopts only an inert link"
# An abandoned marked request may be retried, but an active unmarked VPN must stay untouched.
intent="$scratch/1/$installation-00000000-0000-0000-0000-000000000001.create"
printf '%s\nmesh-wg\n' "$(cat /proc/sys/kernel/random/boot_id)" >"$intent"
ip -n "$a" link add mesh-wg type wireguard
ip -n "$a" link set mesh-wg up
(invoke "$a" 1 11 MESH_EXPECT_FOREIGN=1) >"$scratch/foreign-active.log" 2>&1
grep -q '^OK foreign$' "$scratch/foreign-active.log"
ip -n "$a" link del mesh-wg
ip -n "$a" link add mesh-wg type wireguard
created_index=$(ip -n "$a" -o link show mesh-wg | awk -F: '{print $1}')
start "$a" 1 11
[[ $(ip -n "$a" -o link show mesh-wg | awk -F: '{print $1}') == "$created_index" ]]
[[ ! -e $intent ]]
ip -n "$a" -d link show other-wg | grep -q 'alias foreign-fixture'
ip -n "$a" -d link show mesh-wg | grep -q "alias canaveral/$installation/"
start "$b" 2 22
start_wire_capture
command_to 1 "apply 1 2 $key_b 3 $key_spare" '^OK apply 1$'
command_to 2 "apply 1 1 $key_a" '^OK apply 1$'
command_to 1 'path 2' '^OK path$'
command_to 2 'path 1' '^OK path$'
command_to 2 'gate 1 60000' '^OK gate '

stage "default drop and required revision ahead"
# A leaked WireGuard handshake would reach B even if B cannot reply.
before=$(wire_count 1)
expect_drop "$a" 10.123.42.2
assert_no_wire default "$before"
command_to 1 'gate 2 60000' '^OK gate '
# Initiate from A on the newly reset peer so rekey backoff cannot fake this drop.
before=$(wire_count 1)
ip netns exec "$a" ping -n -c1 -W1 -w1 10.123.42.2 >/dev/null || true
assert_no_wire revision "$before"

stage "two peers exchange encrypted overlay traffic"
command_to 1 'gate 1 60000' '^OK gate '
expect_ping "$a" 10.123.42.2
expect_ping "$b" 10.123.42.1

if [[ -z ${MESH_FIXTURE_MUTATION:-} ]]; then
  stage "ten live 5-second gate renewals preserve sessions and bidirectional flows"
  handshake_before=$(ip netns exec "$a" wg show mesh-wg latest-handshakes)
  # Recreating peers resets the handshake/counters and causes loss at heartbeat cadence.
  ip netns exec "$a" ping -n -i .2 -w 53 10.123.42.2 >"$scratch/flow-a.log" 2>&1 &
  flow_a=$!
  ip netns exec "$b" ping -n -i .2 -w 53 10.123.42.1 >"$scratch/flow-b.log" 2>&1 &
  flow_b=$!
  for _ in {1..10}; do
    sleep 5
    command_to 1 'gate 1 60000' '^OK gate '
    command_to 2 'gate 1 60000' '^OK gate '
  done
  wait "$flow_a"
  flow_a=''
  wait "$flow_b"
  flow_b=''
  awk '/packets transmitted/' "$scratch/flow-a.log" "$scratch/flow-b.log"
  assert_flow_loss "$scratch/flow-a.log"
  assert_flow_loss "$scratch/flow-b.log"
  [[ $(ip netns exec "$a" wg show mesh-wg latest-handshakes) == "$handshake_before" ]]
  awk '/^GATE_UPDATE live_us=/ { split($2,value,"="); if (++n == 1 || value[2]+0 < min) min=value[2]+0; if (value[2]+0 > max) max=value[2]+0; sum+=value[2] } END { if (n<10) exit 1; printf "LIVE RENEWAL samples=%d min_us=%d mean_us=%.1f max_us=%d\n",n,min,sum/n,max }' "$scratch/1.log"
fi

command_to 1 'stats 2' '^OK stats$'
command_to 1 'capture' '^OK capture$'
grep '^NETLINK_FIXTURE ' "$scratch/1.log"

stage "positive controls for ciphertext length and inner capture"
start_inner_capture
# Positive controls prove the ciphertext length and both capture points before testing denials.
wire_before=$(wire_count 2 672)
plain_before=$(plain_count)
ip netns exec "$b" ping -n -c1 -W1 -w1 -s601 10.123.42.1 >/dev/null
for _ in {1..20}; do
  if [[ $(wire_count 2 672) -gt $wire_before && $(plain_count) -gt $plain_before ]]; then break; fi
  sleep .05
done
[[ $(wire_count 2 672) -gt $wire_before && $(plain_count) -gt $plain_before ]]
stage "peer removal and fresh handshake after re-add"
command_to 1 "apply 2 3 $key_spare" '^OK apply 2$'
# A kept the gate open under the new revision. Prove removal prevents decryption,
# even when B is still sending under the old established session.
assert_rejected_existing_session
command_to 1 "apply 3 2 $key_b 3 $key_spare" '^OK apply 3$'
command_to 1 'path 2' '^OK path$'
expect_reconnect "$a" 10.123.42.1 "$b" 10.123.42.2

stage "zero-overlap rotation"
command_to 1 "apply 4 2 $key_rotated 3 $key_spare" '^OK apply 4$'
command_to 1 'path 2' '^OK path$'
# An old key that retains a usable session would put plaintext on A's tunnel.
assert_rejected_existing_session
kill -INT "$inner_capture"
wait "$inner_capture"
inner_capture=''
printf 'quit\n' >&4
wait "$pidb"
pidb=
start "$b" 2 33
command_to 2 "apply 2 1 $key_a" '^OK apply 2$'
command_to 2 'path 1' '^OK path$'
command_to 2 'gate 2 60000' '^OK gate '
expect_reconnect "$b" 10.123.42.2 "$a" 10.123.42.1

stage "out-of-band widened native allowed prefix fails read-back"
rotated_base64=$(printf '%s' "$key_rotated" | xxd -r -p | base64 -w0)
ip netns exec "$a" wg set mesh-wg peer "$rotated_base64" allowed-ips 10.123.42.0/24
# Check for leakage caused by a new probe after the live renewal has failed closed.
assert_drift_fence
command_to 1 "apply 5 2 $key_rotated 3 $key_spare" '^OK apply 5$'
command_to 1 'path 2' '^OK path$'
gate_applied 1 60000
expect_reconnect "$a" 10.123.42.1 "$b" 10.123.42.2

stage "expired grant drops A's egress while the daemon is stopped"
gate_applied 1 5000
deadline=$(awk '/^OK gate / { deadline=$3 } END { print deadline }' "$scratch/1.log")
kill -STOP "$pida"
expect_ping "$a" 10.123.42.2
wait_deadline "$deadline"
# A's own ping would emit a WireGuard transport packet with the egress hooks open.
before=$(wire_count 1)
ip netns exec "$a" ping -n -c1 -W1 -w1 10.123.42.2 >/dev/null || true
assert_no_wire egress "$before"
kill -CONT "$pida"
# A reopening after real expiry must discard its old WireGuard session.
gate_applied 1 60000
[[ $(ip netns exec "$a" wg show mesh-wg latest-handshakes | awk '{sum += $2} END {print sum+0}') == 0 ]]
expect_reconnect "$a" 10.123.42.1 "$b" 10.123.42.2
wire_before=$(wire_count 1 672)
ip netns exec "$a" ping -n -c1 -W1 -w1 -s601 10.123.42.2 >/dev/null
for _ in {1..20}; do
  if [[ $(wire_count 1 672) -gt $wire_before ]]; then break; fi
  sleep .05
done
[[ $(wire_count 1 672) -gt $wire_before ]]

stage "ordinary WireGuard datagram queued before expiry is dropped without renewal"
ip netns exec "$a" tc qdisc add dev g-in root netem delay 3000ms
gate_applied 1 1500
deadline=$(awk '/^OK gate / { deadline=$3 } END { print deadline }' "$scratch/1.log")
before=$(wire_count 1 672)
ip netns exec "$a" ping -n -c1 -W1 -w1 -s601 10.123.42.2 >/dev/null || true
ip netns exec "$a" tc -s qdisc show dev g-in | grep -Eq 'backlog [1-9][0-9]*b [1-9][0-9]*p'
wait_deadline "$deadline"
# A marked WG transport datagram would cross to B if the release deadline check were removed.
sleep 2
assert_no_wire deadline "$before" 672
ip netns exec "$a" tc qdisc del dev g-in root

stage "normal WG queue from a closed generation stays excluded after fresh admission"
gate_applied 1 60000
expect_reconnect "$a" 10.123.42.1 "$b" 10.123.42.2
ip netns exec "$a" tc qdisc add dev g-in root netem delay 3000ms
before=$(wire_count 1 672)
ip netns exec "$a" ping -n -c1 -W1 -w1 -s601 10.123.42.2 >/dev/null || true
ip netns exec "$a" tc -s qdisc show dev g-in | grep -Eq 'backlog [1-9][0-9]*b [1-9][0-9]*p'
command_to 1 'close' '^OK close$'
gate_applied 1 60000
ip netns exec "$a" tc -s qdisc show dev g-in | grep -Eq 'backlog [1-9][0-9]*b [1-9][0-9]*p'
# This ordinary datagram has no relay permit. Only its old generation can stop it now.
sleep 3
assert_no_wire generation "$before" 672
ip netns exec "$a" tc qdisc del dev g-in root

stage "downstream qdisc is refused before grant opens"
command_to 1 'close' '^OK close$'
ip netns exec "$a" tc qdisc add dev uplink root netem delay 3000ms
# A queued transmission after acceptance would make the release check insufficient.
command_to 1 'reject-gate' '^OK reject-gate$'
ip netns exec "$a" tc qdisc del dev uplink root
command_to 1 "apply 6 2 $key_rotated 3 $key_spare" '^OK apply 6$'
command_to 1 'path 2' '^OK path$'

wire_capture() {
  local file=$1
  ip netns exec "$b" timeout -s INT 6 tcpdump -U -n -l -c1 -i uplink 'udp dst port 4506' >"$file" 2>&1 &
  capture=$!
  poll_log "$file" 0 'listening on uplink'
}

stage "local UDP relay egress crosses the boundary"
gate_applied 1 60000
command_to 1 'bind-relay' '^OK bind-relay$'
ip netns exec "$b" bash -c 'printf "%s" "relay receive fixture" > /dev/udp/198.18.123.1/4505'
command_to 1 'receive-relay' '^OK receive-relay$'
wire_capture "$scratch/relay.log"
command_to 1 'relay 2 3 5000' '^OK relay$'
wait "$capture"
capture=
grep -q '1 packet captured' "$scratch/relay.log"
command_to 1 'revoke-relay' '^OK revoke-relay$'

stage "netem-queued relay packet cannot leave after the grant expires"
ip netns exec "$a" tc qdisc add dev g-in root netem delay 3500ms
wire_capture "$scratch/queued.log"
gate_applied 1 1500
deadline=$(awk '/^OK gate / { deadline=$3 } END { print deadline }' "$scratch/1.log")
command_to 1 'relay 2 3 5000' '^OK relay$'
ip netns exec "$a" tc -s qdisc show dev g-in | grep -Eq 'backlog [1-9][0-9]*b [1-9][0-9]*p'
wait_deadline "$deadline"
gate_applied 1 60000
ip netns exec "$a" tc -s qdisc show dev g-in | grep -Eq 'backlog [1-9][0-9]*b [1-9][0-9]*p'
set +e
wait "$capture"
status=$?
set -e
capture=
[[ $status == 124 ]]
grep -q '0 packets captured' "$scratch/queued.log"
ip netns exec "$a" tc qdisc del dev g-in root

stage "SIGKILL drops immediately and restart begins closed"
gate_applied 1 60000
expect_reconnect "$a" 10.123.42.1 "$b" 10.123.42.2
kill -KILL "$pida"
wait "$pida" 2>/dev/null || true
pida=
# Capture covers the interval before readiness, including the restart itself.
before=$(wire_count 1)
ip netns exec "$a" ping -n -i .1 -w 4 10.123.42.2 >"$scratch/restart-probe.log" 2>&1 &
flow_a=$!
start "$a" 1 11
command_to 1 "apply 7 2 $key_rotated 3 $key_spare" '^OK apply 7$'
command_to 1 'path 2' '^OK path$'
wait "$flow_a" || true
flow_a=''
assert_no_wire restart "$before"
gate_applied 1 60000
expect_reconnect "$a" 10.123.42.1 "$b" 10.123.42.2

stage "missing TCX pins force the owned boundary down"
pin_dir="$pins/$installation-00000000-0000-0000-0000-000000000001"
# With both pins missing even a surviving daemon must refuse renewal and bring the boundary down.
rm "$pin_dir/overlay-in" "$pin_dir/overlay-out"
command_to 1 'reject-gate' '^OK reject-gate$'
ip -n "$a" -o link show mesh-wg | awk '$0 ~ /<[^>]*[,<]UP[,>]/ {exit 1}'
ip -n "$a" -o link show g-in | awk '$0 ~ /<[^>]*[,<]UP[,>]/ {exit 1}'

stage "interrupted uninstall is retryable after device removal"
# An extra directory blocks final rmdir; a fresh process must finish cleanup without the veth.
mkdir "$pin_dir/leftover"
command_to 1 'deferred-uninstall' '^OK deferred-uninstall$'
wait "$pida"
pida=
rmdir "$pin_dir/leftover"
(invoke "$a" 1 11 MESH_FIXTURE_RESUME_UNINSTALL=1) >"$scratch/uninstall-retry.log" 2>&1
grep -q '^OK uninstall-retry$' "$scratch/uninstall-retry.log"
if ip -n "$a" link show mesh-wg; then
  echo "Owned WireGuard link survived uninstall" >&2
  exit 1
fi
[[ ! -e $pin_dir ]]
