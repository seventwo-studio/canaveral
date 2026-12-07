# shellcheck shell=bash
# Shared by the routed mesh provisioner and its Linux wire fixture.
mesh_run() {
  local status
  if "$@"; then return 0; else status=$?; fi
  printf 'mesh command failed (exit %d):' "$status" >&2
  printf ' %q' "$@" >&2
  printf '\n' >&2
  return "$status"
}

mesh_wait_link() {
  local required=$1 device=$2 limit=$((SECONDS + 5)) link
  shift 2
  while :; do
    link=$(mesh_run ip "$@" -j link show dev "$device") || return
    if jq -e --arg required "$required" '
      length == 1 and (.[0] | (.flags | index("UP") != null) and
        ($required == "admin" or ((.flags | index("LOWER_UP") != null) and
          (.operstate == "UP" or .operstate == "UNKNOWN"))))
    ' <<<"$link" >/dev/null; then
      return 0
    fi
    if ((SECONDS >= limit)); then
      printf 'mesh link did not reach %s: ip' "$required" >&2
      printf ' %q' "$@" -j link show dev "$device" >&2
      printf '\n%s\n' "$link" >&2
      return 1
    fi
    sleep .1
  done
}

mesh_verify_ipv4_route() {
  local target=$1 protocol=$2 field=$3 value=$4 route
  # Numeric output makes protocol ownership independent of rt_protos aliases.
  route=$(mesh_run ip -N -j -d -4 route show table main exact "$target/32") || return
  if jq -e --arg target "$target" --arg proto "$protocol" --arg field "$field" --arg value "$value" '
    type == "array" and length == 1 and (.[0] |
      (.dst == $target or .dst == ($target + "/32")) and
      (.protocol | tostring) == $proto and
      ((.type // "unicast" | tostring) as $type | $type == "unicast" or $type == "1") and
      .nhid == null and .nexthops == null and .via == null and .[$field] == $value and
      (if $field == "dev" then
        .gateway == null and ((.scope | tostring) as $scope | $scope == "253" or $scope == "link")
      else true end))
  ' <<<"$route" >/dev/null; then
    return 0
  fi
  printf 'IPv4 route read-back differs\n  expected: one main-table unicast %s/32, protocol %s, %s %s' \
    "$target" "$protocol" "$field" "$value" >&2
  if [[ $field == dev ]]; then printf ', scope link, no gateway' >&2; fi
  printf '\n  observed: %s\n' "$route" >&2
  return 1
}
