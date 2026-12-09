#!/usr/bin/env bash
# Provision an owned, routed IPv4 underlay for the Canaveral Linux mesh worker.
set -Eeuo pipefail
umask 077
# shellcheck source=script/lib/mesh_linux_links.sh
source "$(dirname "$0")/lib/mesh_linux_links.sh"

usage() {
  cat <<'HELP'
Usage: provision_mesh_linux.sh prepare|teardown [--dry-run]
       [--acknowledge-host-forwarding]
       --namespace NAME --host-link NAME --installation UUID --node UUID
       --endpoint IPV4 --gateway IPV4 --peer IPV4=NEXT_HOP [--peer ...]

Endpoint and gateway addresses must be reserved for this mesh. Each peer
address needs an on-link next hop in the current host namespace. The script
adds exact IPv4 host routes and creates its own veth, bridges and namespace.
Review the host firewall before acknowledging host forwarding for prepare.
Run teardown with the same topology arguments after stopping the mesh worker.
HELP
}
fail() { printf 'mesh provisioning: %s\n' "$*" >&2; exit 1; }
dry_run=false
acknowledge_host_forwarding=false
mode=${1:-}
case "$mode" in
  --help|-h) usage; exit 0 ;;
  prepare|teardown) shift ;;
  *) usage >&2; exit 2 ;;
esac
namespace='' host_link='' installation='' node='' endpoint='' gateway=''
peers='' peer_count=0
peer_hop() { awk -F= -v address="$1" '$1 == address { print $2 }' <<<"$peers"; }

ipv4() {
  local octet
  local IFS=.
  [[ $1 =~ ^(0|[1-9][0-9]{0,2})(\.(0|[1-9][0-9]{0,2})){3}$ ]] || return 1
  local -a octets
  read -ra octets <<<"$1"
  for octet in "${octets[@]}"; do ((octet <= 255)) || return 1; done
}
unicast() {
  ipv4 "$1" || return 1
  local first=${1%%.*}
  ((first > 0 && first != 127 && first < 224))
}
interface_name() { [[ $1 =~ ^[a-zA-Z0-9][a-zA-Z0-9_-]{0,14}$ && $1 != lo ]]; }
uuid() { [[ $1 =~ ^[0-9a-f]{8}(-[0-9a-f]{4}){3}-[0-9a-f]{12}$ && $1 != 00000000-0000-0000-0000-000000000000 ]]; }
while (($#)); do
  case "$1" in
    --dry-run) dry_run=true; shift; continue ;;
    --acknowledge-host-forwarding) acknowledge_host_forwarding=true; shift; continue ;;
    --namespace) field=namespace ;;
    --host-link) field=host_link ;;
    --installation) field=installation ;;
    --node) field=node ;;
    --endpoint) field=endpoint ;;
    --gateway) field=gateway ;;
    --peer)
      [[ ${2:-} == *=* ]] || fail '--peer requires IPV4=NEXT_HOP'
      address=${2%%=*}
      hop=${2#*=}
      if ! unicast "$address" || ! unicast "$hop"; then fail 'peer and next hop must be canonical unicast IPv4'; fi
      [[ -z $(peer_hop "$address") && $address != "$hop" ]] || fail 'duplicate or self-routed peer address'
      peers+="$address=$hop"$'\n'
      peer_count=$((peer_count + 1))
      shift 2
      continue ;;
    *) fail "unknown option $1" ;;
  esac
  [[ -n ${2:-} && $2 != --* && -z ${!field} ]] || fail "missing or repeated $1"
  printf -v "$field" '%s' "$2"
  shift 2
done
if [[ ! $namespace =~ ^[a-zA-Z0-9][a-zA-Z0-9_-]{0,47}$ ]] || ! interface_name "$host_link"; then
  fail 'invalid or missing namespace or host link'
fi
if ! uuid "$installation" || ! uuid "$node"; then fail 'invalid or missing installation or node UUID'; fi
unicast "$endpoint" && unicast "$gateway" && [[ $endpoint != "$gateway" ]] || fail 'endpoint and gateway must be distinct canonical unicast IPv4'
((peer_count > 0 && peer_count <= 64)) || fail 'provide between 1 and 64 peers'
peers=$(printf '%s' "$peers" | LC_ALL=C sort)
for peer in $peers; do
  address=${peer%%=*}; hop=${peer#*=}
  [[ $address != "$endpoint" && $address != "$gateway" && $hop != "$endpoint" && $hop != "$gateway" && -z $(peer_hop "$hop") ]] ||
    fail 'an endpoint or gateway overlaps a peer or a next hop'
done
if [[ $mode == prepare && $dry_run == false && $acknowledge_host_forwarding == false ]]; then
  fail 'review the host IPv4 forwarding policy with --dry-run, then pass --acknowledge-host-forwarding'
fi
if [[ $dry_run == false && $EUID != 0 ]]; then fail 'prepare and teardown require root'; fi
for program in ip jq ss sysctl; do command -v "$program" >/dev/null || fail "missing $program"; done

describe_forwarding() {
  local forwarding=$1 rules summary
  printf 'Host IPv4 forwarding setting: %s\n' "$forwarding"
  if rules=$(nft -j list ruleset 2>/dev/null) &&
    summary=$(jq -er '
      .nftables | if type != "array" then error("missing nftables rules") else . end |
      [ .[] | .chain? // empty | select(.hook == "forward" and (.family == "ip" or .family == "inet")) |
        {family, table, chain: .name, priority: .prio, policy: (.policy // "accept")} ] |
      if length == 0 then "none"
      else (sort_by(.priority) | map(@json) | join("\n")) end
    ' <<<"$rules" 2>/dev/null); then
    printf 'nftables IPv4/inet forward base chains: %s\n' "$summary"
  else
    printf 'nftables IPv4/inet forward base chains: unknown (inspection unavailable)\n'
  fi
  if rules=$(iptables-legacy-save 2>/dev/null); then
    summary=$(awk '
      /^\*/ { table = substr($0, 2) }
      /^:FORWARD / { print table " " $2; found = 1 }
      END { if (!found) print "none" }
    ' <<<"$rules")
    printf 'Legacy iptables IPv4 FORWARD policies: %s\n' "$summary"
  else
    printf 'Legacy iptables IPv4 FORWARD policies: unknown (inspection unavailable)\n'
  fi
  printf 'Forwarding rules and allowed traffic require operator review. Without a restricting policy, other routable IPv4 transit can pass.\n'
}

if [[ $mode == prepare || $dry_run == true ]]; then
  forwarding=$(sysctl -n net.ipv4.ip_forward) || fail 'cannot inspect host IPv4 forwarding'
  if [[ $dry_run == true ]]; then describe_forwarding "$forwarding"; fi
  if [[ $mode == prepare && $forwarding != 1 ]]; then fail 'host IPv4 forwarding must already be enabled'; fi
fi

owner="canaveral/$installation/$node"
state_dir=/run/canaveral-mesh
marker="$state_dir/$namespace"
route_protocol=99
manifest() {
  printf '%s\n' "$owner" "$host_link" "$endpoint" "$gateway"
  printf '%s\n' "$peers"
}
describe() {
  printf '%s namespace %s via owned %s, endpoint %s/32, gateway %s/32\n' "$mode" "$namespace" "$host_link" "$endpoint" "$gateway"
  for peer in $peers; do printf '  peer %s/32 via %s\n' "${peer%%=*}" "${peer#*=}"; done
}
if [[ $dry_run == false ]]; then
  command -v flock >/dev/null || fail 'missing flock'
  [[ ! -L $state_dir ]] || fail 'unexpected state directory'
  if [[ ! -d $state_dir ]]; then install -d -m 0700 "$state_dir"; fi
  [[ $(stat -c '%u:%a' "$state_dir") == 0:700 && ! -L $state_dir/.lock ]] || fail 'state directory must be root-only'
  exec 9>"$state_dir/.lock"
  flock -x 9
fi
run() { if [[ $dry_run == true ]]; then printf '%q ' "$@"; printf '\n'; else mesh_run "$@"; fi; }

namespace_exists() {
  local names
  names=$(ip netns list) || fail 'cannot inspect network namespaces'
  awk -v ns="$namespace" '$1 == ns { found = 1 } END { exit !found }' <<<"$names"
}
owned_link() {
  local name=$1 kind=$2
  shift 2
  ip "$@" -j -d link show dev "$name" |
    jq -e --arg owner "$owner" --arg kind "$kind" '
      length == 1 and .[0].ifalias == $owner and .[0].linkinfo.info_kind == $kind
    ' >/dev/null
}
verify_links() {
  if ! namespace_exists || ! owned_link "$host_link" veth; then fail 'owned namespace or host link is missing'; fi
  for link in mesh-lan mesh-wan; do owned_link "$link" bridge -n "$namespace" || fail "foreign or missing $link"; done
  for link in g-in g-out uplink; do owned_link "$link" veth -n "$namespace" || fail "foreign or missing $link"; done
  # A routed host executor adds its project bridges (cb) and their host
  # ports (cv) here, each named by the hash in its own network label.
  ip -n "$namespace" -j -d link show |
    jq -e --arg owner "$owner" '
      def project_label: (.ifalias // "") | test("^canaveral-network:[0-9a-f-]{36}:[0-9a-f]{64}(:|$)");
      def project_bridge: .linkinfo.info_kind == "bridge" and project_label and
        ((.ifalias | split(":"))[2][:12] as $hash | .ifname == ("cb" + $hash));
      def project_port: .linkinfo.info_kind == "veth" and project_label and
        (.ifname | test("^cv[0-9a-f]{12}$")) and ((.master // "") | test("^cb[0-9a-f]{12}$"));
      all(.[]; . as $link |
      $link.ifname == "lo" or ($link | project_bridge) or ($link | project_port) or ($link.ifalias == $owner and
        (["mesh-lan", "mesh-wan", "g-in", "g-out", "uplink", "cnvwg0"] | index($link.ifname) != null) and
        ($link.ifname != "cnvwg0" or $link.linkinfo.info_kind == "wireguard")))' >/dev/null ||
    fail 'namespace contains an unowned interface'
}
absent_route() {
  local found
  found=$(ip -N -j -4 route show table main exact "$1/32") || fail 'cannot inspect host routes'
  jq -e 'length == 0' <<<"${found:-[]}" >/dev/null
}
direct_hop() {
  mesh_run ip -j -4 route get "$1" |
    jq -er 'select(length == 1) | .[0] |
      select(.dev != null and .dev != "lo" and .gateway == null and (.type // "unicast") == "unicast") | .dev'
}
# The kernel removes host routes through an uplink without a route
# notification when the uplink loses its last IPv4 address, as when a
# network manager restarts and renews DHCP. A rerun of prepare restores an
# owned route from the marker, but only where its exact /32 is absent.
restored=false
restore_routes() {
  local peer address hop
  if absent_route "$endpoint"; then
    run ip -4 route add "$endpoint/32" dev "$host_link" proto "$route_protocol" scope link
    restored=true
  fi
  for peer in $peers; do
    address=${peer%%=*}; hop=${peer#*=}
    absent_route "$address" || continue
    direct_hop "$hop" >/dev/null || fail "next hop $hop is not directly reachable on a host link"
    run ip -4 route add "$address/32" via "$hop" proto "$route_protocol"
    restored=true
  done
}
verify_routes() {
  mesh_verify_ipv4_route "$endpoint" "$route_protocol" dev "$host_link" || fail 'endpoint route differs from the owned route'
  for peer in $peers; do
    mesh_verify_ipv4_route "${peer%%=*}" "$route_protocol" gateway "${peer#*=}" || fail "peer route differs for ${peer%%=*}"
  done
}

if [[ -e $marker || -L $marker ]]; then
  [[ ! -L $marker && -f $marker && $(stat -c '%u:%a' "$marker") == 0:600 ]] || fail 'unexpected ownership marker'
  [[ $(cat "$marker") == "$(manifest)" ]] || fail 'arguments differ from the owned topology'
  verify_links
  if [[ $mode == prepare ]]; then
    restore_routes
    # A dry run only prints the routes it would restore.
    if [[ $restored == false || $dry_run == false ]]; then verify_routes; fi
    describe
    exit 0
  fi
  verify_routes
  processes=$(ip netns pids "$namespace") || fail 'cannot inspect namespace processes'
  [[ -z $processes ]] || fail 'stop the mesh worker and any other namespace processes before teardown'
  for peer in $peers; do
    run ip -4 route del "${peer%%=*}/32" via "${peer#*=}" proto "$route_protocol"
  done
  run ip -4 route del "$endpoint/32" dev "$host_link" proto "$route_protocol"
  run ip link del "$host_link"
  run ip netns del "$namespace"
  run rm "$marker"
  exit 0
fi
if namespace_exists; then fail 'namespace exists without an ownership marker'; fi
links=$(ip -j link show) || fail 'cannot inspect host links'
if jq -e --arg name "$host_link" 'any(.[]; .ifname == $name)' <<<"$links" >/dev/null; then
  fail 'host link already exists without an ownership marker'
fi
if [[ $mode == teardown ]]; then printf 'mesh topology is already absent\n'; exit 0; fi

route_table=$(ip -j -4 route show table all | jq -er '[.[] | .dst // "default"] | .[]') || fail 'cannot inspect host routes'
sockets=$(ss -H -ntu) || fail 'cannot inspect host sockets'
ipv4_number() {
  local a b c d
  IFS=. read -r a b c d <<<"$1"
  printf '%u' "$(( (a << 24) | (b << 16) | (c << 8) | d ))"
}
check_unused() {
  local target=$1 route base width network number mask socket peer
  number=$(ipv4_number "$target")
  while IFS= read -r route; do
    [[ $route != default ]] || continue
    base=${route%/*}; width=32
    if [[ $route == */* ]]; then width=${route#*/}; fi
    if ! ipv4 "$base" || [[ ! $width =~ ^(0|[1-9][0-9]?)$ ]] || ((width > 32)); then
      fail "cannot interpret host route $route"
    fi
    network=$(ipv4_number "$base")
    mask=$(( (0xffffffff << (32 - width)) & 0xffffffff ))
    (((number & mask) != (network & mask))) || fail "$target overlaps the existing host route $route"
  done <<<"$route_table"
  while read -r socket; do
    peer=${socket%:*}
    peer=${peer#\[}; peer=${peer%\]}; peer=${peer#::ffff:}
    [[ $peer != "$target" ]] || fail "$target is in use by a host socket"
  done < <(awk '{print $NF}' <<<"$sockets")
}
check_unused "$endpoint"
check_unused "$gateway"
for peer in $peers; do
  address=${peer%%=*}; hop=${peer#*=}
  check_unused "$address"
  hop_device=$(direct_hop "$hop") || fail "next hop $hop is not directly reachable on a host link"
  if [[ $dry_run == false ]]; then mesh_wait_link carrier "$hop_device"; fi
done
describe

# The only opened links are created below. The gate pair stays down until
# the worker has installed the permanent outside-bridge ingress deny hook.
new_namespace=false new_host_link=false new_endpoint=false
new_peers=''
rollback() {
  local result=$?
  if ((result != 0)) && [[ $dry_run == false ]]; then
    for peer in $new_peers; do ip -4 route del "${peer%%=*}/32" via "${peer#*=}" proto "$route_protocol" || true; done
    if [[ $new_endpoint == true ]]; then ip -4 route del "$endpoint/32" dev "$host_link" proto "$route_protocol" || true; fi
    if [[ $new_host_link == true ]]; then ip link del "$host_link" || true; fi
    if [[ $new_namespace == true ]]; then ip netns del "$namespace" || true; fi
  fi
}
trap rollback EXIT
run ip netns add "$namespace"; new_namespace=true
run ip link add "$host_link" type veth peer name uplink netns "$namespace"; new_host_link=true
run ip link set "$host_link" alias "$owner"
for link in mesh-lan mesh-wan; do run ip -n "$namespace" link add "$link" type bridge; done
run ip -n "$namespace" link add g-in type veth peer name g-out
for link in mesh-lan mesh-wan g-in g-out uplink; do
  run ip -n "$namespace" link set "$link" alias "$owner"
  run ip -n "$namespace" link set "$link" addrgenmode none
done
run ip -n "$namespace" link set g-in master mesh-lan
run ip -n "$namespace" link set g-out master mesh-wan
run ip -n "$namespace" link set uplink master mesh-wan
run ip -n "$namespace" addr add "$endpoint/32" dev mesh-lan
run ip link set "$host_link" addrgenmode none
run ip addr add "$gateway/32" dev "$host_link"
run ip link set "$host_link" up
for link in lo mesh-lan mesh-wan uplink; do run ip -n "$namespace" link set "$link" up; done
run mesh_wait_link carrier "$host_link"
run mesh_wait_link carrier uplink -n "$namespace"
run mesh_wait_link carrier mesh-wan -n "$namespace"
# The IPv4 FIB needs IFF_UP for mesh-lan. Its only port is the closed
# gate, so loss of carrier here is expected and cannot authorize traffic.
run mesh_wait_link admin mesh-lan -n "$namespace"
run ip -n "$namespace" -4 route add "$gateway/32" dev mesh-lan scope link src "$endpoint"
run ip -4 route add "$endpoint/32" dev "$host_link" proto "$route_protocol" scope link
new_endpoint=true
for peer in $peers; do
  address=${peer%%=*}; hop=${peer#*=}
  run ip -4 route add "$address/32" via "$hop" proto "$route_protocol"
  new_peers+="$peer"$'\n'
  run ip -n "$namespace" -4 route add "$address/32" via "$gateway" dev mesh-lan src "$endpoint"
done
if [[ $dry_run == false ]]; then
  temporary=$(mktemp "$state_dir/.topology.XXXXXXXX")
  manifest >"$temporary"
  mv -T -- "$temporary" "$marker"
fi
trap - EXIT
