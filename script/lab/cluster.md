# Three-guest Linux cluster rehearsal

## Provision and build

Set `CANAVERAL_LAB_PROFILE=cluster` and set `CANAVERAL_LAB_HOME` to a
short, absolute, dedicated directory. Use the same values in each terminal.
The profile gives each guest 2 vCPUs, 4 GiB RAM and a 16 GiB sparse disk.
The total is 6 vCPUs, 12 GiB RAM and up to 48 GiB of disk. The guard
reserves four logical CPUs and 8 GiB for a host build worker, keeps
50 GiB free on the Lima volume, and requires one-minute load below 12.

Set `SOURCE` to the trusted source worktree and `REF` to the full daemon
commit SHA. Run the following in Bash with the lab profile and home
exported. Start c1 first, archive the ref into it, and build there.

```sh
set -euo pipefail
lab=script/lab/lab
ensure_guest() {
  local guest=$1
  if [ -d "$CANAVERAL_LAB_HOME/$guest" ]; then
    "$lab" start "$guest"
  else
    "$lab" create "$guest"
  fi
}
ensure_guest cnv-lab-c1
"$lab" sync cnv-lab-c1 "$SOURCE" "$REF"
"$lab" run cnv-lab-c1 -- cargo build --locked -p canaverald
```

Start c2 and c3 through the same capacity checks. Stream the c1 binary
to each guest and verify its SHA-256 before making it available there.
Keep the printed digest with the rehearsal evidence.

```sh
binary=/opt/canaveral-lab/bin/canaverald
"$lab" run cnv-lab-c1 -- install -m 0755 /opt/canaveral-lab/target/debug/canaverald "$binary"
digest=$("$lab" run cnv-lab-c1 -- sha256sum "$binary" | awk 'NR == 1 {print $1}')
[[ $digest =~ ^[0-9a-f]{64}$ ]]
printf 'canaverald sha256 %s\n' "$digest"
for guest in cnv-lab-c2 cnv-lab-c3; do
  ensure_guest "$guest"
  "$lab" run cnv-lab-c1 -- cat "$binary" |
    "$lab" run "$guest" -- bash -ec '
      destination=/opt/canaveral-lab/bin/canaverald
      incoming=$(mktemp "$destination.XXXXXXXX")
      trap '\''rm -f -- "$incoming"'\'' EXIT
      cat >"$incoming"
      printf "%s  %s\n" "$1" "$incoming" | sha256sum --check
      chmod 0755 "$incoming"
      mv -T -- "$incoming" "$destination"
    ' bash "$digest"
done
```

For container workload rehearsals, sync a trusted ref with the ARM64
runtime pins into each fresh guest before running
`"$lab" container-runtime "$guest"`. The
installer checks the sizes and SHA-256 digests in the synced ARM64 pins and installs
containerd, ctr, containerd-shim-runc-v2 and runc under
`/opt/canaveral-container-runtime`. This lab verified containerd **2.4.2**
and runc **1.5.3**. For a retained guest, verify those binaries and their
versions against the synced pins before reusing them.

```sh
for guest in cnv-lab-c1 cnv-lab-c2 cnv-lab-c3; do
  "$lab" run "$guest" -- bash -ec '
    cd /opt/canaveral-container-runtime
    sha256sum --check binaries.sha256
    bin/containerd --version
    bin/runc --version
  '
done
```

## Verify guest and network prerequisites

Mesh uses kernel WireGuard and nftables. Project networks also need
network namespaces, bridges, veth pairs, nftables bridge rules and
`nsenter` from `util-linux`. The daemon wiring must supply the trusted
artifact digests for `ip`, `nsenter` and `nft`.
Provisioning installs `wireguard-tools`, `kmod`, `iproute2`, `iputils-ping`,
`tcpdump`, `nftables`, `conntrack` and `iputils-arping`. Ext4 and loop
mount tooling comes from `e2fsprogs` and `util-linux`.

```sh
for guest in cnv-lab-c1 cnv-lab-c2 cnv-lab-c3; do
  "$lab" run "$guest" --root -- bash -s <<'GUEST'
set -eu
uname -r
modprobe wireguard
lsmod | grep '^wireguard '
for tool in wg nft conntrack arping ip ping tcpdump; do command -v "$tool"; done
nft list tables
conntrack -S
test "$(stat -fc %T /sys/fs/cgroup)" = cgroup2fs
cat /sys/fs/cgroup/cgroup.controllers
grep -w overlay /proc/filesystems
df -h /
free -h
ip -br -4 addr show
ss -H -ltnu
status=$(curl --proto '=https' --max-time 20 -sS -o /dev/null -w '%{http_code}' \
  https://registry-1.docker.io/v2/)
printf 'Registry HTTPS %s\n' "$status"
test "$status" = 401
GUEST
done
```

Check for cgroup v2 CPU, memory and PID controllers. From each guest,
ping both other guests' displayed Lima `user-v2` addresses and check TCP/22.
The preparation run passed all six directed ICMP and TCP/22 checks and
exchanged UDP/41820 probes between all peers with temporary listeners.
The baseline sockets included UDP/5353 for mDNS and UDP/68 for DHCP,
with DNS on loopback. Provisioning leaves no daemon or HTTP listener.
The registry's HTTP 401 challenge confirms HTTPS with system trust
before a pull.

## Start the direct runtime and verify the image

Open a root guest shell with `lab run` and `--root -- bash` in each guest.
Run these commands in each shell. Leave containerd in the foreground and
save the printed paths for later guest commands. The private socket and
state live beside the ext4 engine mount, with the journal on the guest
filesystem outside the mount. No system service is installed.

```sh
set -eu
export PATH=/opt/canaveral-container-runtime/bin:$PATH
work=$(mktemp -d)
mkdir "$work/root" "$work/state" "$work/journal"
truncate -s 1G "$work/cache.ext4"
mkfs.ext4 -q "$work/cache.ext4"
mount -o loop,nodev,nosuid "$work/cache.ext4" "$work/root"
trap 'umount "$work/root"' EXIT
socket=$work/containerd.sock
cat >"$work/config.toml" <<CONFIG
version = 3
root = "$work/root"
state = "$work/state"
disabled_plugins = ["io.containerd.cri.v1.images", "io.containerd.cri.v1.runtime", "io.containerd.nri.v1.nri"]
[grpc]
  address = "$socket"
CONFIG
printf 'socket=%s\njournal=%s\n' "$socket" "$work/journal"
containerd --config "$work/config.toml"
```

From a second root shell in guest 1, set `socket` to the printed address
and check the version. Use the manifest digest from the verified ARM64
variant of `docker.io/nginxinc/nginx-unprivileged:stable-alpine`
(25,938,928 compressed layer bytes). Containerd pulls from Docker Hub
over HTTPS using system trust. The image serves HTTP on TCP/8080 with
its default configuration.

```sh
export PATH=/opt/canaveral-container-runtime/bin:$PATH
image=docker.io/nginxinc/nginx-unprivileged@sha256:4d831b13e3a78d153ba888f43a784a519944cb8f65a0fad07219a42e5db59456
ctr --address "$socket" version
ctr --address "$socket" --namespace hello-smoke images pull --platform linux/arm64 "$image"
```

The preparation pull ran this digest and got HTTP 200 on
`http://127.0.0.1:8080/` inside a guest network namespace with only
loopback and no default route. The smoke used a temporary runtime and
cleaned up its task and mounts. The eventual service uses the same
digest. An alternate image is `docker.io/library/httpd:2.4-alpine` on TCP/80.
Resolve and verify its ARM64 manifest before using it.

## Form durable membership

Use the copied binary and a fresh private directory inside each guest.
Start the durable single-voter control daemon in c1. Its tenant API and
replication bind to loopback. The dedicated TLS enrolment listener and
advertised mesh endpoint use the guest's Lima address.

```sh
base=/opt/canaveral-lab/formation
"$lab" run cnv-lab-c1 -- bash -s -- "$binary" "$base" <<'GUEST'
set -euo pipefail
umask 077
binary=$1
base=$2
mkdir -m 700 "$base"
mkdir -m 700 "$base/state" "$base/runtime"
address=$(ip -4 -o addr show dev eth0 scope global | awk 'NR == 1 {sub(/\/.*/, "", $4); print $4}')
test -n "$address"
nohup "$binary" --output json serve --state-dir "$base/state" --runtime-dir "$base/runtime" \
  --node-name cnv-lab-c1 --bind 127.0.0.1:18080 --replication-bind 127.0.0.1:18444 \
  --enrolment-bind "$address:18443" --mesh-advertise "$address:51820" \
  </dev/null >"$base/daemon.log" 2>&1 &
printf '%s\n' "$!" >"$base/daemon.pid"
deadline=$((SECONDS + 30))
until test -f "$base/state/operator-setup.token" &&
  grep -Fq '"message":"control role listening"' "$base/daemon.log" &&
  grep -Fq '"message":"node enrolment listening"' "$base/daemon.log"; do
  (( SECONDS < deadline ))
  sleep 1
done
cli() {
  "$binary" --output json --api http://127.0.0.1:18080 --session-file "$base/session.json" "$@"
}
openssl rand -base64 36 >"$base/password"
cli setup --credential-file "$base/state/operator-setup.token" --password-file "$base/password" \
  --display-name "Cluster rehearsal operator" >"$base/account.json"
cli login "$(jq -er .id "$base/account.json")" --password-file "$base/password" >/dev/null
printf '%s\n' '{"control":false,"host":["vm"]}' >"$base/host-roles.json"
GUEST
```

Pipe each new offer to the intended member's standard input. Keep shell
tracing off. The host writes no copy of either offer.

```sh
for guest in cnv-lab-c2 cnv-lab-c3; do
  "$lab" run cnv-lab-c1 -- bash -ec '
    set -o pipefail
    "$1" --output json --api http://127.0.0.1:18080 --session-file "$2/session.json" \
      join-token create --name "$3" --roles-file "$2/host-roles.json" | jq -er .joinString
  ' bash "$binary" "$base" "$guest" |
    "$lab" run "$guest" -- bash -ec '
      umask 077
      mkdir -m 700 "$2"
      mkdir -m 700 "$2/state" "$2/runtime"
      "$1" --output json join --name "$3" --state-dir "$2/state" >"$2/join.json" 2>"$2/join.stderr"
      jq -e "has(\"nodeId\") and has(\"installationId\")" "$2/join.json" >/dev/null
    ' bash "$binary" "$base" "$guest"
  "$lab" run "$guest" -- bash -s -- "$binary" "$base" <<'GUEST'
set -euo pipefail
umask 077
address=$(ip -4 -o addr show dev eth0 scope global | awk 'NR == 1 {sub(/\/.*/, "", $4); print $4}')
test -n "$address"
nohup "$1" --output json serve --control false --state-dir "$2/state" --runtime-dir "$2/runtime" \
  --mesh-advertise "$address:51820" </dev/null >"$2/daemon.log" 2>&1 &
printf '%s\n' "$!" >"$2/daemon.pid"
deadline=$((SECONDS + 30))
until "$1" --output json status --local --state-dir "$2/state" --runtime-dir "$2/runtime" |
  jq -e .daemonRunning >/dev/null; do
  (( SECONDS < deadline ))
  sleep 1
done
GUEST
done

"$lab" run cnv-lab-c1 -- bash -ec '
  set -o pipefail
  "$1" --output json --api http://127.0.0.1:18080 --session-file "$2/session.json" node list |
    jq -e '"'"'.items | map({id,name,state:.cluster.state,incarnation:.cluster.incarnation,roles:.cluster.roles})
      | if length == 3 and (map(.id) | unique | length) == 3 and all(.[]; .state == "active") then . else error("expected three distinct active nodes") end'"'"'
' bash "$binary" "$base"
for guest in cnv-lab-c1 cnv-lab-c2 cnv-lab-c3; do
  "$lab" run "$guest" -- bash -ec '
    set -o pipefail
    "$1" --output json status --local --state-dir "$2/state" --runtime-dir "$2/runtime" |
      jq "{daemonRunning,mesh}"
    free -m
  ' bash "$binary" "$base"
done
```

## Qualify the managed mesh

The membership rehearsal reached three active nodes. The mesh remains
pending a documented cross-guest uplink setup. At the daemon ref,
`docs/core/mesh.md` requires a managed outside bridge with an owned uplink
and a permanent local ingress deny hook. The native fixture connects two
namespaces within one guest with a veth. Before starting mesh workers across
guests, provision the corresponding cross-guest uplinks with separate
authority traffic, private bpffs and adapter lock directories as required by
the operator documentation.

Collect an open gate, peer revisions, handshake ages and verified direct
paths from each node. Ping over the managed interface in all six directions.
Restart the c2 daemon with its existing state and capture its mesh status again.

## Prove HTTP reachability

1. **DAEMON PLACEHOLDER** Deploy the digest-pinned service and a distinct
   HTTP client workload in the same project on the service's host.
   Set workload egress to none. Wait for readiness, fetch the service
   from the client workload, and require exactly 200.
2. **DAEMON PLACEHOLDER** Expose the service through a guest-loopback
   listener. In a separate Mac terminal, open a foreground tunnel with
   `lab forward cnv-lab-c1 18080 GUEST_HTTP_PORT` using the serving guest
   and its listener port. Fetch from `http://127.0.0.1:18080` on the Mac
   and require exactly 200. Stop the foreground tunnel with Ctrl-C.
3. **DAEMON PLACEHOLDER** Remove the service and client and verify both
   are gone. Stop the daemons, then stop the foreground containerd
   processes, release guest mounts and cgroups, and stop the three guests
   with `lab stop`. Retain the guests for the next run.
