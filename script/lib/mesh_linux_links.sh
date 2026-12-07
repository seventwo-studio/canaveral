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
