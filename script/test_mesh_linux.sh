#!/usr/bin/env bash
# Runs only in two disposable namespaces. The adapter itself invokes no tools.

expect_reconnect() {
  local rebuilt_ns=$1 rebuilt_address=$2 peer_ns=$3 peer_address=$4
  # Fixture 2 runs on one grant from its last start while later stages wait
  # out fixture 1 deadlines. Renew it so a slow run cannot let it lapse and
  # drop the replies this check needs.
  if [[ -n ${renew_fixture_2:-} ]]; then
    gate_applied 2 60000
  fi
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
  command_to 1 'reject-live-gate' '^OK reject-live-gate$'
  grep '^DRIFT_FENCE ' "$scratch/1.log"
  assert_closed_wire drift
}

assert_closed_wire() {
  local label=$1 log="$scratch/$1-wire.log" ping_status=0
  local -a probe=(ip netns exec "$a" ping -n -c1 -W1 -w1 10.123.42.2)
  start_capture "$log" "$b" uplink 3 "$wire_a"
  "${probe[@]}" >/dev/null || ping_status=$?
  assert_capture "$label" "$log" "$capture" 0
  capture=''
  if [[ $ping_status != 1 ]]; then
    failure="expected post-fence overlay ping to time out / ping exit $ping_status"
    printf -v failure_command '%q ' "${probe[@]}"
    failure_status=$ping_status
    return 1
  fi
}

assert_capture() {
  local label=$1 log=$2 pid=$3 expected=$4 status=0 packets
  local command
  command=$(sed -n '1s/^Command: //p' "$log")
  wait "$pid" || status=$?
  if [[ $status != 0 && $status != 124 ]] || ! grep -Fxq '0 packets dropped by kernel' "$log" ||
    ! packets=$(awk '/^[0-9]+ packets? captured$/ { print $1; n++ } END { if (n != 1) exit 1 }' "$log"); then
    failure="expected completed lossless capture in ${log##*/} / tcpdump status $status or missing capture totals"
    failure_command=${command:-"wait $pid (capture ${log##*/})"}
    failure_status=$status
    failure_output=$log
    return 1
  fi
  # Count all packets accepted by the capture filter, even if the ping received a reply.
  if [[ $packets != "$expected" ]]; then
    echo "WIRE_ASSERT_FAIL $label" >&2
    failure="expected $expected matching packets in ${log##*/} / captured $packets"
    failure_command=${command:-"wait $pid (capture ${log##*/})"}
    failure_status=$status
    failure_output=$log
    echo "$failure" >&2
    delivery_state >&2
    return 1
  fi
  if [[ ${MESH_FIXTURE_MUTATION:-} == "$label" ]]; then
    failure="mutation escaped / capture matched the unmutated expectation"
    failure_command=${command:-"wait $pid (capture ${log##*/})"}
    failure_status=$status
    failure_output=$log
    return 1
  fi
}

report_failure() {
  local result=$1 details=$2
  printf 'FAILED: %s: %s\nCommand: %s\nExit status: %s\nStderr or capture output (last 14 lines):\n%s\n' \
    "$assertion" "${failure:-expected fixture success / exit $result}" \
    "${failure_command:-exit $result}" "${failure_status:-$result}" "${details:-(empty)}" >&2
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
  for mutation in default revision removal rotation drift egress deadline generation late-renewal downstream-qdisc relay-deadline killed restart missing-pin; do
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
pida='' pidb='' capture='' far_capture='' flow_a='' flow_b='' mounted=''
assertion='preflight'
failure=''
failure_command='' failure_status='' failure_output=''
stage_stderr="$scratch/stage-stderr.log"
exec {report_fd}>&2 2>"$stage_stderr"
stage() {
  assertion=$1
  : >"$stage_stderr"
  echo "ASSERT $assertion"
}

record_failure() {
  if [[ -z $failure_command ]]; then
    failure_command=$2
    failure_status=$1
  fi
}

trap 'record_failure "$?" "$BASH_COMMAND"' ERR
cleanup() {
  local result=$?
  trap - EXIT ERR
  exec 2>&"$report_fd"
  if [[ $result != 0 ]]; then
    echo "Mesh wire test failed. Fixture and capture logs:" >&2
    for log in "$scratch"/*.log; do
      if [[ -f $log ]]; then
        echo "--- ${log##*/} ---" >&2
        cat "$log" >&2 || true
      fi
    done
  fi
  for pid in "$pida" "$pidb" "$capture" "$far_capture" "$flow_a" "$flow_b"; do
    if [[ -n $pid ]]; then kill -KILL "$pid" 2>/dev/null || true; wait "$pid" 2>/dev/null || true; fi
  done
  ip netns del "$a" 2>/dev/null || true
  ip netns del "$b" 2>/dev/null || true
  if [[ -n $mounted ]]; then
    if ! umount "$pins"; then
      echo "Could not unmount fixture bpffs at $pins" >&2
      result=1
      if [[ -z $failure_command ]]; then
        failure="expected bpffs unmounted / umount failed at $pins"
        record_failure 1 "umount $pins"
      fi
    fi
  fi
  local details
  details=$(tail -n 14 "${failure_output:-$stage_stderr}" 2>/dev/null || true)
  if ! rm -rf "$scratch"; then
    result=1
    if [[ -z $failure_command ]]; then
      failure="expected fixture directory removed / cleanup failed at $scratch"
      record_failure 1 "rm -rf $scratch"
    fi
  fi
  if [[ $result != 0 ]]; then
    report_failure "$result" "$details"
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
    if [[ -f $file ]] && tail -n "+$((after + 1))" "$file" | grep -E "$pattern" >/dev/null; then return 0; fi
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
    printf -v failure_command 'invoke %q %q %q' "$ns" "$node" "$key"
    failure_status=1
    failure_output=$log
    return 1
  fi
}

command_to() {
  local node=$1 text=$2 pattern=$3
  local log="$scratch/$node.log" offset
  offset=$(wc -l <"$log")
  if [[ $text =~ ^gate\ ([0-9]+)\ ([0-9]+)$ ]]; then
    pattern="^OK gate [0-9]+ ${BASH_REMATCH[1]} ${BASH_REMATCH[2]}$"
  fi
  if [[ $node == 1 ]]; then printf '%s\n' "$text" >&3; else printf '%s\n' "$text" >&4; fi
  local status=0
  poll_log "$log" "$offset" "$pattern" || status=$?
  if [[ $status != 0 ]]; then
    printf -v failure_command 'fixture node %q: %s' "$node" "$text"
    failure_status=$status
    # Keep the actual panic in the tail even when libtest prints a footer.
    sed -n '/panicked at/,+2p' "$log" >&2
    return "$status"
  fi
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
  local ns=$1 address=$2 attempt status=0
  local -a probe=(ip netns exec "$ns" ping -n -c1 -W1 -w1 "$address")
  for ((attempt=0; attempt<15; attempt++)); do
    "${probe[@]}" >/dev/null && return 0
    status=$?
    [[ $status == 1 ]] || break
  done
  failure="expected overlay delivery from $ns to $address / no echo reply"
  printf -v failure_command '%q ' "${probe[@]}"
  failure_status=$status
  echo "$failure" >&2
  delivery_state >&2
  return 1
}

wire_a='src host 198.18.123.1 and udp src port 51820'
wire_b='src host 198.18.123.2 and udp src port 51820'
# tcpdump's UDP payload size excludes the eight-byte UDP header.
transport_672='udp[4:2] = 680'

start_capture() {
  local log=$1 ns=$2 iface=$3 duration=$4 filter=$5
  local -a command=(ip netns exec "$ns" timeout -k 2 -s INT "$duration" tcpdump --immediate-mode -n -l -tt -c1 -i "$iface" "$filter")
  printf 'Command: %s\n' "$(printf '%q ' "${command[@]}")" >"$log"
  "${command[@]}" >>"$log" 2>&1 &
  capture=$!
  local status=0
  poll_log "$log" 0 "listening on $iface" || status=$?
  if [[ $status != 0 ]]; then
    printf -v failure_command '%q ' "${command[@]}"
    failure_status=$status
    failure_output=$log
    return "$status"
  fi
}

assert_existing_session() {
  local label=$1 expected=$2 log="$scratch/$1"
  start_capture "$log-wire.log" "$b" uplink 3 "$wire_b and $transport_672"
  far_capture=$capture
  start_capture "$log-inner.log" "$a" mesh-wg 3 'icmp[0] = 8 and src host 10.123.42.2'
  if [[ $expected == 1 ]]; then
    ip netns exec "$b" ping -n -c1 -W1 -w1 -s601 10.123.42.1 >/dev/null
  else
    ip netns exec "$b" ping -n -c1 -W1 -w1 -s601 10.123.42.1 >/dev/null || [[ $? == 1 ]]
  fi
  assert_capture "$label-ciphertext" "$log-wire.log" "$far_capture" 1
  far_capture=''
  assert_capture "$label" "$log-inner.log" "$capture" "$expected"
  capture=''
}

assert_flow_loss() {
  awk '/packets transmitted/ { found=1; bad=($1 < 230 || $1-$4 > 2) } END { if (!found || bad) exit 1 }' "$1"
}

wait_deadline() {
  local deadline=$1
  [[ $deadline =~ ^[0-9]+$ ]]
  for ((attempt=0; attempt<200; attempt++)); do
    if awk -v deadline="$deadline" 'NR == 1 { exit !(1000*$1 >= deadline+30) }' /proc/uptime; then
      return 0
    fi
    sleep .05
  done
  echo "Boot clock did not reach the deadline" >&2
  return 1
}

wait_stopped() {
  local pid=$1 attempt
  for ((attempt=0; attempt<200; attempt++)); do
    if awk '$1 == "State:" { stopped=($2 == "T") } END { exit !stopped }' "/proc/$pid/status"; then return 0; fi
    sleep .05
  done
  echo "Process $pid did not reach the stopped state" >&2
  record_failure 1 "wait_stopped $pid"
  return 1
}

assert_netem_backlog() {
  ip netns exec "$a" tc -s qdisc show dev g-in | grep -E 'backlog [1-9][0-9]*b [1-9][0-9]*p' >/dev/null
}

assert_netem_released() {
  ip netns exec "$a" tc -s qdisc show dev g-in | grep -E 'Sent [1-9][0-9]* bytes [1-9][0-9]* pkt' >/dev/null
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
  record_failure 0 "grep -q 'alias ' $scratch/unmarked-link.log"
  exit 1
fi
ip -n "$a" link set mesh-wg alias foreign-fixture
(invoke "$a" 1 11 MESH_EXPECT_FOREIGN=1) >"$scratch/foreign.log" 2>&1
grep -q '^OK foreign$' "$scratch/foreign.log"
ip -n "$a" -d link show mesh-wg | grep 'alias foreign-fixture' >/dev/null
ip -n "$a" link del mesh-wg
ip -n "$a" link add other-wg type wireguard
ip -n "$a" link set other-wg alias foreign-fixture

stage "crash intent refuses an independently created link"
# A matching create intent is not ownership evidence on its own. A link someone
# else created under the configured name, active or inert, must stay untouched.
intent="$scratch/1/$installation-00000000-0000-0000-0000-000000000001.create"
intent_nonce=5eed0001
printf '%s\nmesh-wg\n%s\n' "$(cat /proc/sys/kernel/random/boot_id)" "$intent_nonce" >"$intent"
ip -n "$a" link add mesh-wg type wireguard
ip -n "$a" link set mesh-wg up
(invoke "$a" 1 11 MESH_EXPECT_FOREIGN=1) >"$scratch/foreign-active.log" 2>&1
grep -q '^OK foreign$' "$scratch/foreign-active.log"
ip -n "$a" link del mesh-wg
ip -n "$a" link add mesh-wg type wireguard
independent_index=$(ip -n "$a" -o link show mesh-wg | awk -F: '{print $1}')
(invoke "$a" 1 11 MESH_EXPECT_FOREIGN=1) >"$scratch/foreign-inert.log" 2>&1
grep -q '^OK foreign$' "$scratch/foreign-inert.log"
[[ $(ip -n "$a" -o link show mesh-wg | awk -F: '{print $1}') == "$independent_index" ]]
if ip -n "$a" -d link show mesh-wg | grep -q 'alias '; then
  echo "Adapter adopted an independently created WireGuard link" >&2
  exit 1
fi
[[ -e $intent ]]
ip -n "$a" link del mesh-wg

stage "interrupted creation recovers only the adapter's own link"
# The adapter aborts after its exclusive creation and before marking the link.
# Restart adopts that link through the nonce it recorded before creating it.
if (invoke "$a" 1 11 MESH_FIXTURE_ABORT_AFTER_CREATE=1) >"$scratch/abort-create.log" 2>&1; then
  echo "Adapter did not stop at the creation failpoint" >&2
  exit 1
fi
[[ -e $intent ]]
recorded_nonce=$(sed -n 3p "$intent")
[[ $recorded_nonce =~ ^[0-9a-f]{8}$ && $recorded_nonce != "$intent_nonce" ]]
ip -n "$a" -d link show mesh-wg >"$scratch/abort-create-link.log"
grep -Eq "group $((16#$recorded_nonce))( |\$)" "$scratch/abort-create-link.log"
if grep -q 'alias ' "$scratch/abort-create-link.log"; then
  echo "Interrupted creation left a marked link" >&2
  exit 1
fi
created_index=$(ip -n "$a" -o link show mesh-wg | awk -F: '{print $1}')
start "$a" 1 11
[[ $(ip -n "$a" -o link show mesh-wg | awk -F: '{print $1}') == "$created_index" ]]
[[ ! -e $intent ]]
ip -n "$a" -d link show other-wg | grep 'alias foreign-fixture' >/dev/null
ip -n "$a" -d link show mesh-wg | grep "alias canaveral/$installation/" >/dev/null
start "$b" 2 22
command_to 1 "apply 1 2 $key_b 3 $key_spare" '^OK apply 1$'
command_to 2 "apply 1 1 $key_a" '^OK apply 1$'
command_to 1 'path 2' '^OK path$'
command_to 2 'path 1' '^OK path$'
command_to 2 'gate 1 60000' '^OK gate '

stage "default drop and required revision ahead"
# A leaked WireGuard handshake would reach B even if B cannot reply.
assert_closed_wire default
stage "grant requiring a newer revision blocks egress"
command_to 1 'gate 2 60000' '^OK gate '
# Initiate from A on the newly reset peer so rekey backoff cannot fake this drop.
assert_closed_wire revision

stage "two peers exchange encrypted overlay traffic"
command_to 1 'gate 1 60000' '^OK gate '
expect_ping "$a" 10.123.42.2
expect_ping "$b" 10.123.42.1

stage "mesh MTU is enforced in both directions"
for ns in "$a" "$b"; do
  ip -n "$ns" -o link show mesh-wg | grep -E ' mtu 1280 ' >/dev/null
done
ip netns exec "$a" ping -n -c1 -W1 -w1 -M 'do' -s1252 10.123.42.2 >/dev/null
ip netns exec "$b" ping -n -c1 -W1 -w1 -M 'do' -s1252 10.123.42.1 >/dev/null
# One byte over the mesh MTU (1253 + 28 = 1281) must be refused at the sender.
for pair in "$a 10.123.42.2" "$b 10.123.42.1"; do
  read -r ns address <<<"$pair"
  if ip netns exec "$ns" ping -n -c1 -W1 -w1 -M 'do' -s1253 "$address" >"$scratch/mtu-over.log" 2>&1 ||
    ! grep -qi 'message too long' "$scratch/mtu-over.log"; then
    failure="expected a 1281-byte DF probe from $ns refused by the 1280-byte mesh MTU"
    failure_command="ip netns exec $ns ping -M do -s1253 $address"
    failure_status=0
    failure_output="$scratch/mtu-over.log"
    exit 1
  fi
done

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
# Positive controls prove the ciphertext length and both capture points before testing denials.
assert_existing_session positive 1
stage "peer removal and fresh handshake after re-add"
if [[ ${MESH_FIXTURE_MUTATION:-} != removal ]]; then
  command_to 1 "apply 2 3 $key_spare" '^OK apply 2$'
fi
# A kept the gate open under the new revision. Prove removal prevents decryption,
# even when B is still sending under the old established session.
assert_existing_session removal 0
command_to 1 "apply 3 2 $key_b 3 $key_spare" '^OK apply 3$'
command_to 1 'path 2' '^OK path$'
expect_reconnect "$a" 10.123.42.1 "$b" 10.123.42.2

stage "zero-overlap rotation"
if [[ ${MESH_FIXTURE_MUTATION:-} != rotation ]]; then
  command_to 1 "apply 4 2 $key_rotated 3 $key_spare" '^OK apply 4$'
  command_to 1 'path 2' '^OK path$'
fi
# An old key that retains a usable session would put plaintext on A's tunnel.
assert_existing_session rotation 0
printf 'quit\n' >&4
wait "$pidb"
pidb=
start "$b" 2 33
command_to 2 "apply 2 1 $key_a" '^OK apply 2$'
command_to 2 'path 1' '^OK path$'
command_to 2 'gate 2 60000' '^OK gate '
renew_fixture_2=1
expect_reconnect "$b" 10.123.42.2 "$a" 10.123.42.1

if [[ -z ${MESH_FIXTURE_MUTATION:-} ]]; then
  stage "deleted and re-metriced peer routes repair under a closed gate"
  ip -n "$a" route del 10.123.42.2/32 dev mesh-wg proto 99
  ip -n "$a" route del 10.123.42.3/32 dev mesh-wg proto 99
  ip -n "$a" route add 10.123.42.3/32 dev mesh-wg proto 99 metric 47
  command_to 1 'repair 4' '^OK repair 4$'
  assert_closed_wire repaired-routes
  command_to 1 'path 2' '^OK path$'
  gate_applied 1 60000
  expect_reconnect "$a" 10.123.42.1 "$b" 10.123.42.2
fi

stage "out-of-band widened native allowed prefix fails read-back"
rotated_base64=$(printf '%s' "$key_rotated" | xxd -r -p | base64 -w0)
ip netns exec "$a" wg set mesh-wg peer "$rotated_base64" allowed-ips 10.123.42.0/24
# Check for leakage caused by a new probe after the live renewal has failed closed.
assert_drift_fence
if [[ -z ${MESH_FIXTURE_MUTATION:-} ]]; then
  stage "widened AllowedIPs repair at the same revision"
  command_to 1 'repair 4' '^OK repair 4$'
  assert_closed_wire repaired-allowed-ips
  command_to 1 'path 2' '^OK path$'
  gate_applied 1 60000
  expect_reconnect "$a" 10.123.42.1 "$b" 10.123.42.2
fi
# Revision 5 also routes a project /26 through B.
command_to 1 'project 2 10.128.0.64' '^OK project$'
command_to 1 "apply 5 2 $key_rotated 3 $key_spare" '^OK apply 5$'
command_to 1 'path 2' '^OK path$'
gate_applied 1 60000
expect_reconnect "$a" 10.123.42.1 "$b" 10.123.42.2

if [[ -z ${MESH_FIXTURE_MUTATION:-} ]]; then
  stage "project /26 and host routes repair while the gate holds packets"
  [[ -n $(ip -n "$a" route show exact 10.128.0.64/26 dev mesh-wg) ]]
  ip -n "$a" route del 10.128.0.64/26 dev mesh-wg proto 99
  ip -n "$a" route del 10.123.42.2/32 dev mesh-wg proto 99
  offset=$(wc -l <"$scratch/1.log")
  # The fixture pauses after the rewrite and before the stamp: every route
  # is back, so only the closed gate keeps packets off the wire.
  command_to 1 'hold-repair 5' '^INSTALLING$'
  [[ -n $(ip -n "$a" route show exact 10.128.0.64/26 dev mesh-wg) ]]
  [[ -n $(ip -n "$a" route show exact 10.123.42.2/32 dev mesh-wg) ]]
  assert_closed_wire held-repair
  : >"$scratch/1/continue-install"
  poll_log "$scratch/1.log" "$offset" '^OK repair 5$'
  [[ -n $(ip -n "$a" route show exact 10.128.0.64/26 dev mesh-wg) ]]
  command_to 1 'path 2' '^OK path$'
  gate_applied 1 60000
  expect_reconnect "$a" 10.123.42.1 "$b" 10.123.42.2
fi

if [[ -z ${MESH_FIXTURE_MUTATION:-} ]]; then
  stage "a changed listen port needs an operator and is never rewritten"
  port=$(ip netns exec "$a" wg show mesh-wg listen-port)
  ip netns exec "$a" wg set mesh-wg listen-port $((port + 1))
  # The spare peer's deleted route is restorable drift. It stays deleted
  # while the port drift holds, which shows no repair rewrote the projection.
  ip -n "$a" route del 10.123.42.3/32 dev mesh-wg proto 99
  command_to 1 'needs-operator' '^OK needs-operator$'
  assert_closed_wire needs-operator
  [[ -z $(ip -n "$a" route show exact 10.123.42.3/32 dev mesh-wg) ]]
  ip netns exec "$a" wg set mesh-wg listen-port "$port"
  command_to 1 'repair 5 reported' '^OK repair 5$'
  [[ -n $(ip -n "$a" route show exact 10.123.42.3/32 dev mesh-wg) ]]
  command_to 1 'path 2' '^OK path$'
  gate_applied 1 60000
  expect_reconnect "$a" 10.123.42.1 "$b" 10.123.42.2
fi

stage "expired grant drops A's egress while the daemon is stopped"
gate_applied 1 5000
deadline=$(awk '/^OK gate / { deadline=$3 } END { print deadline }' "$scratch/1.log")
kill -STOP "$pida"
wait_stopped "$pida"
expect_ping "$a" 10.123.42.2
wait_deadline "$deadline"
# A's own ping would emit a WireGuard transport packet with the egress hooks open.
assert_closed_wire egress
kill -CONT "$pida"
# A reopening after real expiry must discard its old WireGuard session.
gate_applied 1 60000
[[ $(ip netns exec "$a" wg show mesh-wg latest-handshakes | awk '{sum += $2} END {print sum+0}') == 0 ]]
expect_reconnect "$a" 10.123.42.1 "$b" 10.123.42.2
start_capture "$scratch/positive-a.log" "$b" uplink 3 "$wire_a and $transport_672"
ip netns exec "$a" ping -n -c1 -W1 -w1 -s601 10.123.42.2 >/dev/null
assert_capture positive-a "$scratch/positive-a.log" "$capture" 1
capture=''

stage "ordinary WireGuard datagram queued before expiry is dropped without renewal"
ip netns exec "$a" tc qdisc add dev g-in root netem delay 3000ms
start_capture "$scratch/deadline-wire.log" "$b" uplink 5 "$wire_a and $transport_672"
gate_applied 1 1500
deadline=$(awk '/^OK gate / { deadline=$3 } END { print deadline }' "$scratch/1.log")
ip netns exec "$a" ping -n -c1 -W1 -w1 -s601 10.123.42.2 >/dev/null || true
assert_netem_backlog
wait_deadline "$deadline"
# A marked WG transport datagram would cross to B if the release deadline check were removed.
assert_capture deadline "$scratch/deadline-wire.log" "$capture" 0
capture=''
assert_netem_released
ip netns exec "$a" tc qdisc del dev g-in root

stage "normal WG queue from a closed generation stays excluded after fresh admission"
gate_applied 1 60000
expect_reconnect "$a" 10.123.42.1 "$b" 10.123.42.2
ip netns exec "$a" tc qdisc add dev g-in root netem delay 3000ms
start_capture "$scratch/generation-wire.log" "$b" uplink 5 "$wire_a and $transport_672"
ip netns exec "$a" ping -n -c1 -W1 -w1 -s601 10.123.42.2 >/dev/null || true
assert_netem_backlog
command_to 1 'close' '^OK close$'
gate_applied 1 60000
assert_netem_backlog
# This ordinary datagram has no relay permit. Only its old generation can stop it now.
assert_capture generation "$scratch/generation-wire.log" "$capture" 0
capture=''
assert_netem_released
ip netns exec "$a" tc qdisc del dev g-in root

stage "renewal stalled past the old deadline cannot release its queued datagram"
expect_reconnect "$a" 10.123.42.1 "$b" 10.123.42.2
# Shorten the live grant so the stall below crosses it while the datagram waits.
live_before=$(grep -c "^GATE_UPDATE " "$scratch/1.log" || true)
gate_applied 1 2500
[[ $(grep -c "^GATE_UPDATE " "$scratch/1.log") == $((live_before + 1)) ]]
ip netns exec "$a" tc qdisc add dev g-in root netem delay 4500ms
start_capture "$scratch/late-renewal-wire.log" "$b" uplink 7 "$wire_a and $transport_672"
ip netns exec "$a" ping -n -c1 -W1 -w1 -s601 10.123.42.2 >/dev/null || [[ $? == 1 ]]
assert_netem_backlog
# The adapter's own clock says the renewal is live; it then stalls until the
# boot clock is past the old deadline before committing the extension.
command_to 1 'pause-renewal' '^OK pause-renewal$'
gate_applied 1 60000
grep -Fx 'RENEWAL_PAUSE crossed old deadline before publication' "$scratch/1.log" >/dev/null
assert_netem_backlog
# Publishing a later deadline under the same generation would release it.
assert_capture late-renewal "$scratch/late-renewal-wire.log" "$capture" 0
capture=''
assert_netem_released
grep -Fx 'RENEWAL_COMMIT refused expired' "$scratch/1.log" >/dev/null
ip netns exec "$a" tc qdisc del dev g-in root

stage "downstream qdisc is refused before grant opens"
command_to 1 'close' '^OK close$'
ip netns exec "$a" tc qdisc add dev uplink root netem delay 3000ms
# A queued transmission after acceptance would make the release check insufficient.
command_to 1 'reject-downstream' '^OK reject-downstream$'
ip netns exec "$a" tc qdisc del dev uplink root
command_to 1 "apply 6 2 $key_rotated 3 $key_spare" '^OK apply 6$'
command_to 1 'path 2' '^OK path$'

stage "local UDP relay egress crosses the boundary"
gate_applied 1 60000
command_to 1 'bind-relay' '^OK bind-relay$'
ip netns exec "$b" bash -c 'printf "%s" "relay receive fixture" > /dev/udp/198.18.123.1/4505'
command_to 1 'receive-relay' '^OK receive-relay$'
start_capture "$scratch/relay.log" "$b" uplink 6 'udp dst port 4506'
command_to 1 'relay 2 3 5000' '^OK relay$'
assert_capture relay "$scratch/relay.log" "$capture" 1
capture=
command_to 1 'revoke-relay' '^OK revoke-relay$'

stage "netem-queued relay packet cannot leave after the grant expires"
ip netns exec "$a" tc qdisc add dev g-in root netem delay 3500ms
start_capture "$scratch/queued.log" "$b" uplink 6 'udp dst port 4506'
gate_applied 1 1500
deadline=$(awk '/^OK gate / { deadline=$3 } END { print deadline }' "$scratch/1.log")
command_to 1 'relay 2 3 5000' '^OK relay$'
assert_netem_backlog
wait_deadline "$deadline"
gate_applied 1 60000
assert_netem_backlog
assert_capture relay-deadline "$scratch/queued.log" "$capture" 0
capture=
assert_netem_released
ip netns exec "$a" tc qdisc del dev g-in root

stage "SIGKILL drops egress after the process is reaped"
gate_applied 1 60000
expect_reconnect "$a" 10.123.42.1 "$b" 10.123.42.2
if [[ ${MESH_FIXTURE_MUTATION:-} == killed ]]; then
  command_to 1 'keep-permits-on-death' '^OK keep-permits-on-death$'
fi
kill -KILL "$pida"
status=0
wait "$pida" 2>/dev/null || status=$?
pida=
[[ $status == 137 ]]
assert_closed_wire killed

stage "restarted adapter stays closed through apply and path selection"
start_capture "$scratch/restart-wire.log" "$b" uplink 6 "$wire_a"
# Exercise traffic through startup as well as after the new endpoint is ready.
ip netns exec "$a" ping -n -i .1 -w 4 10.123.42.2 >"$scratch/restart-probe.log" 2>&1 &
flow_a=$!
start "$a" 1 11
command_to 1 "apply 7 2 $key_rotated 3 $key_spare" '^OK apply 7$'
command_to 1 'path 2' '^OK path$'
ip netns exec "$a" ping -n -c1 -W1 -w1 10.123.42.2 >/dev/null || [[ $? == 1 ]]
wait "$flow_a" || [[ $? == 1 ]]
flow_a=''
assert_capture restart "$scratch/restart-wire.log" "$capture" 0
capture=''
gate_applied 1 60000
expect_reconnect "$a" 10.123.42.1 "$b" 10.123.42.2

stage "missing TCX pins force the owned boundary down"
pin_dir="$pins/$installation-00000000-0000-0000-0000-000000000001"
# With both pins missing even a surviving daemon must refuse renewal and bring the boundary down.
rm "$pin_dir/overlay-in" "$pin_dir/overlay-out"
command_to 1 'reject-gate' '^OK reject-gate$'
for device in mesh-wg g-in; do
  link=$(ip -n "$a" -o link show "$device")
  if [[ $link =~ [\<,]UP[,\>] ]]; then
    echo 'WIRE_ASSERT_FAIL missing-pin' >&2
    failure="expected fenced link $device down / $link"
    failure_command="ip -n $a -o link show $device"
    failure_status=0
    exit 1
  fi
done

stage "interrupted uninstall is retryable after device removal"
# An extra directory blocks final rmdir; a fresh process must finish cleanup without the veth.
mkdir "$pin_dir/leftover"
command_to 1 'deferred-uninstall' '^OK deferred-uninstall$'
wait "$pida"
pida=
rmdir "$pin_dir/leftover"
(invoke "$a" 1 11 MESH_FIXTURE_RESUME_UNINSTALL=1) >"$scratch/uninstall-retry.log" 2>&1
grep -q '^OK uninstall-retry$' "$scratch/uninstall-retry.log"
ip -n "$a" -o link show | awk -F ': ' '$2 == "mesh-wg" { print "Owned WireGuard link survived uninstall" > "/dev/stderr"; exit 1 }'
[[ ! -e $pin_dir ]]
