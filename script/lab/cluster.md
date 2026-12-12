# Three-guest Linux cluster rehearsal

**Requires a compatible ref that main does not yet provide.** This recipe
uses `script/core/host-executor-fixture.sh`, the `canaveral-network` crate,
the daemon `mesh_linux_wire` test, `script/provision_mesh_linux.sh` and
`script/lib/mesh_linux_links.sh`, and none of them is on main. Choose a
ref that contains them. The `networks-native`, `mesh-native` and
`executor-native` commands check their own files in the ref and stop before
syncing when one is missing. The other steps below do not check the ref
first; check it yourself before running them.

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
For an enrolled executor rehearsal, run
`script/lab/lab executor-native cnv-lab-c1 "$SOURCE" "$REF"` after starting
c1 and before rebuilding or replacing any live daemon. Continue only
after the isolated fixture passes.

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
`/opt/canaveral-container-runtime`. A prior run on its named ref verified
containerd **2.4.2** and runc **1.5.3**; that is unverified for this pull
request. For a retained guest, verify those binaries and their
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

Mesh uses kernel WireGuard and TCX. Project networks need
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
A prior preparation run on its named ref passed all six directed ICMP and
TCP/22 checks (unverified for this pull request) and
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

Cluster provisioning persists `net.ipv4.ip_forward = 1` inside the guest
because the routed mesh forwards packets between the Lima interface and
the owned mesh veth. For retained cluster guests, apply the same setting
in each guest before preparing routes.

```sh
for guest in cnv-lab-c1 cnv-lab-c2 cnv-lab-c3; do
  "$lab" run "$guest" --root -- bash -ec '
    sysctl -n net.ipv4.ip_forward
    printf "net.ipv4.ip_forward = 1\n" >/etc/sysctl.d/90-canaveral-lab-mesh.conf
    chmod 0644 /etc/sysctl.d/90-canaveral-lab-mesh.conf
    sysctl -p /etc/sysctl.d/90-canaveral-lab-mesh.conf
  '
done
```

Inspect the guest's forward chains before and after the change. The
provisioner leaves the firewall as configured.

A `systemd-networkd` restart, for example by unattended upgrades, removes
the peer routes that prepare installed on `eth0`. The gate stays open,
but the WireGuard peers stop receiving and no direct path verifies. Check
`ip -4 route show proto 99` in each guest before a run. Re-add any missing
`198.18.124.N/32 via <peer LAN address> proto 99` route exactly as prepare
printed it. A guest without a forwarding
filter can now forward any routable IPv4 transit traffic.

Sync the daemon's exact ref into each guest so the route provisioner and
its helper come from the same trusted source. Use the existing installation
and node UUIDs, recorded at enrolment. In each guest, set `THIS` to its
number (1, 2, or 3), `INSTALLATION` to the installation UUID, and `NODE`
to its node UUID. Replace the three example `LAN` entries with the guests'
management IPs. Run the dry-run on all three guests before running prepare.
Check the dry-run output and compare the `eth0` address, link settings,
and default route before and after prepare.
On refs that require `--acknowledge-host-forwarding`, review the complete
guest policy with `sudo nft list ruleset` and `sudo iptables-legacy-save`
where available before passing the acknowledgment.

```sh
LAN=(unused 192.0.2.11 192.0.2.12 192.0.2.13)
: "${THIS:?}" "${INSTALLATION:?}" "${NODE:?}"
endpoint="198.18.124.$THIS"
provision=(
  --namespace cnv-mesh --host-link cnv-mesh-host
  --installation "$INSTALLATION" --node "$NODE"
  --endpoint "$endpoint" --gateway 169.254.241.1
)
for peer in 1 2 3; do
  if [[ $peer != "$THIS" ]]; then
    provision+=(--peer "198.18.124.$peer=${LAN[$peer]}")
  fi
done
sudo bash script/provision_mesh_linux.sh prepare --dry-run "${provision[@]}"
# After all three dry-runs have been reviewed:
sudo bash script/provision_mesh_linux.sh prepare --acknowledge-host-forwarding "${provision[@]}"
```

Still inside each guest, set `base` to its existing formation directory
and `binary` to the copied daemon. The worker runs in a transient systemd
unit under the same UID as the daemon, with the documented mesh capabilities.

```sh
state=$base/state
runtime=$base/runtime
uid=$(stat -c %u "$state")
gid=$(stat -c %g "$state")
sudo install -d -m 0700 -o "$uid" -g "$gid" "$state/mesh-adapter" "$runtime/mesh-bpffs"
mountpoint -q "$runtime/mesh-bpffs" ||
  sudo mount -t bpf -o mode=0700 bpf "$runtime/mesh-bpffs"
sudo chown "$uid:$gid" "$runtime/mesh-bpffs"
sudo systemd-run --unit=canaveral-lab-mesh-worker --uid="$uid" --gid="$gid" \
  -p NetworkNamespacePath=/run/netns/cnv-mesh \
  -p 'AmbientCapabilities=CAP_NET_ADMIN CAP_BPF' \
  -p 'CapabilityBoundingSet=CAP_NET_ADMIN CAP_BPF' \
  "$binary" --output json mesh-worker --socket "$runtime/mesh.sock" \
  --bpffs "$runtime/mesh-bpffs" --adapter-runtime "$state/mesh-adapter" \
  --inside g-in --outside g-out --underlay mesh-lan
```

Wait for the worker unit to be active and for `$runtime/mesh.sock` to
exist. Restart each daemon with its existing serve arguments, changing
only `--mesh-advertise` to `"$endpoint:51820"`. Keep the same state and
runtime directories and authority listeners. Before sending a signal to
a saved PID, confirm that it still refers to this daemon.

Use the local status command above to record an open gate and two verified
direct paths per guest, including each peer's revision and handshake age.
Use the member inventory to map each peer's node ID to its overlay address.
In each guest, test both peer addresses over the managed interface.

```sh
sudo ip netns exec cnv-mesh ping -6 -n -I cnvwg0 -c 3 -W 2 -w 8 "$peer_overlay_address"
```

Restart c2's daemon with the same state, runtime, and routed endpoint.
Leave the worker running. Record c2's local status after the gate reopens
and both verified paths return. Confirm the three node IDs and incarnations
are still active in the control inventory.

## Prepare the enrolled executor

Read the pinned source's `docs/core/containers.md` three-node runbook
and `docs/core/workload-networks.md` before starting the supervisor.
Use c2 for direct container placement. Add c3 as a second container host
for the spread check, and from `e48b202e` make c1 a third, as described
below. Before `e48b202e` the c1 bootstrap node had no member enrolment
file: starting its supervisor at `ca7774b2` returned
`host_executor_enrolment_missing`, so c1 stayed control only.

Enrol c2 as guest root from the start with a token for the container role
(`{"control":false,"host":["container"]}`). Keep the state, runtime, and
executor queue root-owned with mode 0700. Use a private guest input file or
pipe for the token. Set `CANAVERAL_HOST_EXECUTOR_QUEUE` to the same absolute
path for `serve` and the separate `host-executor` unit.

For an existing service-account member, confirm both reservation buckets
are empty with `node usage`. Stop only that member and its mesh worker.
Use the mesh provisioning script from the pinned archive with
`script/lib/mesh_linux_links.sh` present. Tear down the old topology using
its original arguments, then dry-run and prepare it as above for the same
node ID. Remove the node without forcing removal, issue a fresh token,
and join with `--node-id` and `--previous-incarnation` in a fresh root-owned
state directory. Keep the old state and let the join save the new identity
and verified checkpoint. Restart the root-owned mesh worker and wait for
its socket. Set `HOME=/root` in a transient root `serve` unit and wait for
the gate and both direct paths before proceeding.

Use the operator's current node version for the dedicated tenancy and
permanent budget. On refs with `node update --tenancy-file`, pass the
tenancy JSON with `--roles-file` and `--budgets-file`. At `ca7774b2`,
use `PATCH /api/v1/nodes/{nodeId}` with the operator bearer session,
`Operation-Id`, and `If-Match` for tenancy. Set a budget within reported
capacity and large enough for both workloads. The initial budget is zero.

Use the pinned tools, a private containerd socket, and a separate bounded
cache filesystem as above. For the enrolled executor, use a transient
containerd unit with `UMask=0022`, a 0700 socket directory, and socket mode
0600. Poll `ctr --address "$socket" version` until the server answers before
setting the socket mode and starting the executor.
Enable CPU, memory, and PID in the cgroup v2 subtree and use an empty child
cgroup outside the daemon, supervisor, and containerd. Follow the runbook
for forwarding, reverse-path filtering, and the optional bridge netfilter
sysctl in the executor's network namespace. Reserve a project range that
doesn't overlap guest prefixes or existing non-default routes.

### Add c3 as a second container host

c3 joined as a root member with the container role, so it needs no new
enrolment. Repeat c2's host setup in c3: the private containerd unit, the
bounded image cache filesystem, the executor cgroup and the forwarding
sysctls. Copy c2's executor configuration and give c3 its own project
range, for example `10.82.0.0/24`; the pinned tool digests must match.
Stop c3's member unit and start it again with the same arguments and
`CANAVERAL_HOST_EXECUTOR_QUEUE` set, wait for the gate and both direct
paths, then start the host executor unit. Last, give c3 the dedicated
tenancy and permanent budget with `node update` from the operator session.

### Make c1, the first control node, a container host

From `e48b202e`, follow the pinned source's "Use the first control node as
the container host" steps in `docs/core/containers.md`. In this cluster
they map to these actions:

1. Keep c1's root-owned state directory and its API, TLS and replication
   arguments. Check that the `--enrolment-bind` address is bound on c1's
   `eth0`. In these guests it is a DHCP address, so it must not change
   while c1 is the control node.
2. The mesh worker for c1's node ID is already running from the mesh
   qualification; leave it running. Create the private queue directory
   with mode 0700. Stop the control unit, then start `serve` again with the
   same arguments plus `--control true --host true`, keeping
   `--ordinary-renewal true`, and with `CANAVERAL_HOST_EXECUTOR_QUEUE` set
   to the queue. Wait for `node-enrolment.json` in the state directory, then
   for an open gate with both direct paths in `status --local`.
3. From the operator session, run `node update` on c1 with roles
   `{"control":true,"host":["container"]}`, the dedicated tenancy and the
   permanent budget. c1 was formed with `{"control":true,"host":["vm"]}`
   and shared tenancy. Repeat c3's host setup in c1: containerd, the
   bounded cache, the executor cgroup and the sysctls. Give c1 its own
   project range, for example `10.83.0.0/24`. Pin c1's own tool digests: its
   `nft` package was a different build from c2's, so a copied configuration
   names the wrong digest. Start the host executor unit with the same
   state directory and queue.

Check c1's own mesh admission from the mesh worker's status file, as root:
`runtime/mesh-status.json` field `kernelDeadline` holds the boot ID and the
CLOCK_BOOTTIME deadline. Control admits c1's own poll only when the
remaining time is between 10 and 20 seconds. The daemon logs at INFO, and
poll failures are DEBUG, so a refused self-poll doesn't show in the
journal.

## Submit the digest-pinned service

In the c1 guest, create the organisation with `org create --self-owner`
and the project with `project --organisation ID create`. Keep the output
of `key --organisation ID --project ID create` private in the guest.
Check the project's `ephemeral-policy` for the registry source. The operator
session can change that policy. Verify that every host needed for the pull
receives the Docker Hub `/v2/` authentication challenge over HTTPS with
system trust.

Create a mode-0600 catalogue owned by the control user. Use a fresh image
UUID in both the project-bound catalogue and the service spec. The
verified Docker Hub index selects the ARM64 manifest listed above.

```sh
reference=registry-1.docker.io/nginxinc/nginx-unprivileged@sha256:f5116ed4606f3eb015dd4a8e28cb9b351476dc0ad4bc6e9f93b19cec130cdf03
jq -n --arg org "$ORG" --arg project "$PROJECT" --arg image "$SERVER_IMAGE" \
  --arg ref "$reference" \
  '[{project:{organisationId:$org,projectId:$project},imageId:$image,reference:$ref}]' \
  >hello-imports.json
```

Keep the existing control state and listeners when starting control with
`--registry-imports PATH`. Use `--ordinary-renewal true` only with a
supporting ref and the sole replicated control voter. At `ca7774b2`
ordinary renewal is disabled in production.

Follow the pinned runbook for the ARM64, one-replica service spec. For
nginx, use its default entrypoint and the named TCP port `http` at 8080.
Submit it with `permanent --organisation ID --project ID service create`
and inspect it with `service show` under the same prefix. The corresponding
API creates the resource with PUT and updates it with PATCH using the
current version. HTTP 201 establishes desired state. Record placement,
the serving host's pull and task, and the committed Ready observation
before checking the service address.

On `723d67db`, c1 reopened the existing store with ordinary renewal.
c2 accepted the service placement and verified the registry pull. The
supervisor then logged `host_executor_image_process_unsupported` because
the pinned nginx configuration sets `ArgsEscaped: true`. The control API
reported `remote_executor_refused`. The fixed image digest can be used to
repeat that stop. Use an admitted image before testing task start, readiness
or HTTP.

Require the HTTP client to run as a separate Canaveral workload in the
same project on c2 with no workload egress. Use the pinned runbook's
project DNS name and require exactly 200 from the client. A serving-host
fetch is diagnostic evidence. The runbook's sample client checks the
sample server's exact response and needs its own published image, with
the service DNS name in its entrypoint.

## Check project DNS from inside the project network

Before creating the client, probe the server from its own task network
namespace. The containerd namespace is `org-` followed by the
organisation UUID without hyphens. The probe asks the task's project
resolver for `svc-<server UUID>.cnv` on a fixed schedule and then
fetches the task address directly. It prints the answered count and the
longest unanswered run. It exits 0 only when every query returns the
task address and HTTP returns 200. A query from the guest's root
namespace times out by design.

```sh
script/lab/project-probe.sh cnv-lab-c2 "org-${ORG//-/}" "$SERVER" 100 1
```

Run at least 90 one-second queries. One answer is not enough. INTERVAL
takes fractions down to 0.1 seconds, and several probes may run at once,
one per service name; each accepts only the address of a task listening
on 8080. If the probe fails, keep its per-query lines. Also sample the service's
observed sequence and the c2 queue files `<permit>-probe-acks.json` and
`<permit>-probes.json` every half second. The probe reports `SERVFAIL`
when the supervisor's endpoint evidence has expired. It reports
`NXDOMAIN` when control has no ready endpoint for the name.

## Create the client under capture

Start the capture first, then create the client in a second terminal.
The capture covers UDP/53 within the project subnet and TCP to the
server's project address on port 8080. It listens on every interface:
frames between two workloads pass from port to port and never reach the
bridge device, so a capture on the bridge alone sees DNS but no TCP. It
stops after the given number of seconds or 64 packets. It never
overwrites earlier evidence.

```sh
script/lab/capture-http.sh cnv-lab-c2 "$EVIDENCE/client" "$SERVER_ADDRESS" 150
```

Create the client with `service create` from the operator session on c1.
Record `service show` every two seconds. Keep `state`, `observed[].exits`,
`observed[].restarts` and the conditions. On c1, find
`committed remote container exit` in the control journal; it gives the
client's exit status. Control prunes the host's queue files for the
permit after the terminal report. Read the c2 executor journal for the
permit's warnings while they last.

If the client exits nonzero, repeat its command in a labelled containerd
namespace `diag` on c2. Use the same image digest and UID 65534. Share
the server task's network namespace with `--with-ns network:/proc/PID/ns/net`.
Bind a copy of the task's `/etc/resolv.conf`; runc refuses a
`/proc/PID/root` source. Capture stdout and stderr. Then remove the
images, content, snapshots and namespace. A function cannot run through
`xargs`, so call `ctr` by its path in cleanup loops.

## Restart, delete and recreate

Restart c2's daemon unit alone and then the supervisor unit alone. Probe
after each restart. The daemon restart reopens the mesh gate. The direct
paths verify again, and the task keeps running. The supervisor restart
contains the running replica. Control records it as stopped with
`absence_confirmed` and places a new permit.

Before deleting, record on c2 the tasks, `ip netns`, the queue's `netns`
files, the project bridge and veths, `nft list tables` and the UDP/53
listener. Delete the client and then the server with `service delete` and
the current version. Poll until the service returns 404. Record the same
inventory again, then recreate the server and probe it.

## Check replica spreading

With c2 and c3 both container hosts, create a copy of the server spec
under another name with two replicas. Map each replica's permit to its
host by the `<permit>-intent.json` file in that host's executor queue.
Expect one replica per host. Scale to three replicas (two plus one), then
to two, then to one, then back to two. The new replica must land on the
host left without one. After each step, resolve the service name from a
task on each host and fetch every answer. A host resolves only its own
replicas; cross-host resolution isn't built. Delete the service at the
end.

## Check placement status

From 1b42a89b, `service show` reports each replica's placement under
`replicaSteps[].remotePlacement`: `state` is `pending`, `placed` or
`blocked`, `nodeId` names the host of a placed replica, and `reason`
explains a blocked one. Compare `nodeId` with the host whose executor
queue holds the permit's `<permit>-intent.json`.

Create a copy of the server spec whose container asks for more CPU than
any host's permanent budget, for example 2000 millicores against 1000.
Expect `state: blocked` and a `placement_blocked` condition with reason
`insufficient_budget`. Edit the service back to 100 millicores; the
condition must clear and the replica must become Ready. Delete the
service.

Draining or fencing a host needs a membership change, which this recipe
avoids, so only the budget case is checked.

Then create a two-replica service, one replica per host, and restart
c3's supervisor unit alone. The c3 replica must stop, and a new permit
must reach Ready on c3. Control must commit no exit for the old permit.
`observed` must show `exits: 0` for both replicas, and the private
containerd on c3 must list only the new task.

## Check the first node as a host

With c1 a container host, create a three-replica copy of the server spec.
Expect one replica per host and `replicaSteps` naming c1, c2 and c3, and a
task on each host that resolves its own replica and answers HTTP 200.

Run three checks while it runs, recording each host's queue, containerd
tasks with PIDs and the workload cgroups with process count and `frozen`.

- Restart c1's control unit (`serve` with control and host). c1's task must
  keep its PID and permit and stay Ready.
- Restart c1's supervisor unit alone. Its cgroup must be frozen and empty
  and a new permit must reach Ready on c1, with no exit committed.
- Stop c1's control unit and leave it stopped. Each queued
  `<permit>-execution.json` holds `armed_deadline.due` in CLOCK_BOOTTIME
  nanoseconds. Convert it to wall time and sample each host's cgroups every
  250 ms in a transient guest unit. Every workload must be frozen and empty
  at its last armed deadline, about 88 seconds after the last renewal.
  Start the control unit again with the same arguments and environment.
  The gate must reopen and every replica must come back.

## Recorded results

Each section below records a prior run on the ref it names. None was rerun
for this pull request, so none is evidence for it.

## Result at 021928ad (single-machine rehearsal)

These results come from three guests on one Mac. They are not
separate-machine acceptance.

- The three members were active, the gates were open and nginx was
  Ready on c2. HTTP from the task namespace returned 200 with 896 bytes.
- The project DNS probe answered A 10.81.0.194 (TTL 0) for 2 of 8 queries
  over 30 seconds. Every other query returned `SERVFAIL`. Queries returned
  `NXDOMAIN` while the service was `not_ready`. Readiness flapped: the
  observed sequence went from 2 to 10 in 12 minutes.
- Observations committed about every 6.2 seconds. Probe acknowledgements
  advanced about every 12 seconds. Control sets an endpoint's
  `valid_until` to `min(observed_at + 25, probe_at + 28)`. The supervisor
  publishes only while `valid_until − clock` exceeds its 19-second margin.
  That left about two seconds of answers in each 12-second cycle.
- The BusyBox client queried A and AAAA, received `NXDOMAIN` for both and
  exited 1. It opened no TCP connection. Control logged
  `execution_start_indeterminate`. The supervisor logged
  `host_executor_renewal_refused` (`WrongExecution`) and then
  `host_executor_lease_expired`. The same command in a `diag` namespace
  printed `wget: bad address` eight times out of eight.
- The daemon restart kept the task and HTTP 200. The supervisor restart
  replaced the replica, which became Ready 75 seconds later.
- The client deletion stayed `deleting` with `removal_unconfirmed`, a
  known defect at this ref. The server deletion finished in 101 seconds.
  The task, container, netns file and veth were removed. The project bridge
  (down), its two nftables tables and the resolver listener remained.
- The recreated server became Ready in 50 seconds and served HTTP 200.
  Its DNS answered 0 of 10 queries.

## Result at e9c6a447 (single-machine rehearsal)

The same three guests on one Mac ran this result too. It is not
separate-machine acceptance. The store from 021928ad opened unchanged.

- After the upgrade, the client deletion stuck at 021928ad completed.
  nginx was Ready again 34 seconds after the supervisor restarted.
- Project DNS answered 100 of 100 one-second queries with A 10.81.0.194.
  The longest unanswered run was 0 seconds. HTTP returned 200 with 896
  bytes. Readiness did not change in 150 samples over five and a half
  minutes.
- Under capture, the client queried A and AAAA and got A 10.81.0.194. It
  opened TCP from 10.81.0.195 to 10.81.0.194:8080, sent `GET /` and
  received `HTTP/1.1 200 OK`. Control committed `exit_status 0` from the
  host receipt. The replica ended `stopped` with `absence_confirmed`,
  one exit and no restarts. Three client runs each committed exit 0. One
  logged `host_executor_execution_held`
  (`host_executor_engine_unavailable`) and still completed.
- Each client deletion finished within 7 seconds.
- The daemon restart reopened the gate with both direct paths verified
  in 5 seconds. The task stayed Ready, DNS answered 20 of 20 and HTTP
  returned 200. The supervisor restart stopped the replica with
  `absence_confirmed`. Its replacement was Ready 33 seconds later and
  passed the same probe.
- The server deletion finished in 101 seconds. Lease renewal was refused
  with `NotAdmitted`. The task stopped only after
  `host_executor_lease_expired`, 88 seconds after the delete. The task,
  container, netns file, veth and queue files were removed. The project
  bridge (down), its two nftables tables and the resolver listener
  remained; they belong to the project network.
- The recreated server was Ready in 29 seconds. DNS answered 30 of 30
  and HTTP returned 200.
- Queried every 250 ms for five minutes, DNS answered 1200 of 1200 with
  one server. With a second server from the same spec on c2, parallel
  probes of both names each answered 1200 of 1200. Neither server's
  readiness changed. Deleting the second server took 97 seconds, again
  through lease expiry.

## Result at f66dacc4 (single-machine rehearsal)

The same three guests on one Mac ran this result too. It is not
separate-machine acceptance. The new binary replaced the e9c6a447 one on
all three guests and opened the existing store. All three members
stayed active and both member gates reopened with two verified paths.

- The supervisor restart during the upgrade replaced nginx, and the new
  replica was Ready about 50 seconds later.
- Queried every 250 ms for five minutes, project DNS answered 1200 of
  1200 with one server. With a second server from the same spec on c2,
  parallel probes of both names each answered 1200 of 1200. No query
  went unanswered, and neither server's readiness changed.
- Deleting the running second server took 8 seconds. Control fenced its
  execution (`host_executor_assignment_fenced`) instead of waiting for
  lease expiry.
- Under capture, the client queried A and AAAA and got A 10.81.0.194. It
  connected from 10.81.0.195 to 10.81.0.194:8080, sent `GET /` and
  received `HTTP/1.1 200 OK`. Control committed `exit_status 0`. Its
  deletion took 4 seconds.
- Deleting the running nginx took 10 seconds. The task, container,
  netns file, veth and queue files were removed; the project bridge
  (down), its nftables tables and the resolver listener remained. The
  recreated server was Ready in 33 seconds and its DNS answered at once.
- The daemon restart reopened the gate in 6 seconds and kept the same
  task. DNS answered 40 of 40 and HTTP returned 200.
- The executor logged no `host_executor_thread_panicked`,
  `host_executor_endpoint_reads_stopped`,
  `host_executor_dns_thread_restarted`, `host_executor_dns_unavailable`
  or `host_executor_dns_poll_gap` condition. Its only warnings were the
  two fences.

## Result at f38e30e4 (single-machine rehearsal)

The same three guests on one Mac ran this result too. It is not
separate-machine acceptance. The new binary opened the existing store on
all three guests. c3 became a second container host; c1 stayed control
only.

- Overnight, unattended upgrades restarted `systemd-networkd` in every
  guest and removed the mesh peer routes. The gates stayed open, but no
  direct path verified until the routes were re-added; then all six paths
  verified.
- For the single-host checks, c3's permanent budget was set to zero so
  every service landed on c2. Project DNS answered 1200 of 1200 queries
  at 250 ms with one server and 1200 of 1200 for each of two parallel
  servers, with no readiness change. While both ran, c2 logged
  `lease renewal contact failed` with `RateLimited` seven times; no lease
  was lost.
- Deleting the running second server took 8 seconds. Under capture, the
  client resolved A 10.81.0.194, fetched `HTTP/1.1 200 OK`, and control
  committed `exit_status 0`. Deleting the running nginx took 9 seconds;
  the recreated server was Ready in 36 seconds. The daemon restart reopened
  the gate in 7 seconds and kept the same task.
- With c3's budget restored, a two-replica service placed one replica on
  each host. Three replicas placed one on c2 and two on c3. Scaling 3, 2,
  1, 2 kept the c2 replica and placed the new one on c3, the host left
  without one. Deleting the service took 9 seconds.
- Each host resolved the service name only to its own replicas: c2 to its
  one address and c3 to one or both of its own. Every address answered
  HTTP 200 from a task on the same host. Cross-host resolution isn't
  built.

## Result at 1b42a89b (single-machine rehearsal)

The same three guests on one Mac ran this result too. It is not
separate-machine acceptance. The same binary was installed on all three
guests, and the existing store opened without changes. The mesh routes were
intact before the swap. Both gates reopened with two verified paths.
The supervisor restart that installed the binary replaced the running nginx
replica with a new permit. That permit was Ready 35 seconds after the restart,
with no conditions.

- Two `executor-native` runs, the containerd/runc fixture and the network
  packet and coverage fixtures passed in c1. The client watcher answered
  187 of 187 queries in each run, 30 ms at most. No thread panicked,
  stopped or restarted, and the logs show no DNS polling gap.
- With c3's budget set to zero, project DNS answered 480 of 480 queries at
  250 ms over two minutes, with no readiness change. Under capture, the
  client fetched `HTTP/1.1 200 OK` and control committed `exit_status 0`.
  Deleting the running nginx took 8 seconds, and the recreated server was
  Ready in 32 seconds.
- With c3's budget restored, the spread check repeated the f38e30e4
  placement exactly: 1+1, then 1+2, then 1+1, then c2 only, then the new
  replica on c3. Deleting the service took 9 seconds. Each host still
  resolved only its own replicas.
- `replicaSteps` named the right host for every placed replica, matching
  the host that ran and later fenced each permit.
- A 2000-millicore service showed `blocked` with `placement_blocked` /
  `insufficient_budget`. After an edit to 100 millicores, it was Ready on
  c3 in 32 seconds with no conditions.
- The client showed `blocked` with `images_unresolved` for about two
  seconds while its image was resolved, then `placed`.
- Restarting c3's supervisor while a two-replica service ran stopped the
  c3 replica. A new permit was Ready on c3 31 seconds later. Control
  committed no exit for the old permit. `observed` showed `exits: 0` for
  both replicas, and c3's containerd held only the new task.
- After the swap, the only warnings were one `assignment_fenced` per
  deleted or scaled-down permit and one `execution_held`
  (`host_executor_engine_unavailable`) on c3, 88 ms after a fence during
  the scale from 3 to 2. The shim exited 242 ms later and the scale-down
  settled normally.

## Result at e48b202e (single-machine rehearsal)

The same three guests on one Mac ran this result too. It is not
separate-machine acceptance. c1, the first control voter, became a third
container host by the first-node steps; c2 and c3 were unchanged.

- Overnight the daily `systemd-networkd` restart removed the mesh peer
  routes again. nginx's replica was lost; the guest journals had rotated,
  so when is unknown. After the routes were re-added, all six paths
  verified, and control placed nginx again, Ready 45 seconds later.
- One `executor-native` run, the containerd/runc fixture, the network
  packet and coverage fixtures and the Linux mesh wire fixture passed in
  c1. The client watcher's first five queries (2.3 seconds) went
  unanswered before it answered; at 1b42a89b the first query answered.
- The same binary was installed on all three guests. c2 and c3 reopened
  their gates with both paths verified.
- On c1, `node-enrolment.json` appeared one second after `serve` started
  with `--control true --host true`, and the gate was open with both paths
  five seconds later. c1 reported its own mesh read-back as node and
  incarnation 1.
- Over 180 seconds, c1's kernel gate deadline was bound to the current
  boot and refreshed every 5.0 seconds, with 14.96 to 19.95 seconds
  remaining. It never left the 10–20 second self-admission window; c2
  matched.
- A three-replica service put one replica on each host in 33 seconds.
  `replicaSteps` named c1, c2 and c3, and each host's task resolved its
  own replica and answered HTTP 200.
- Restarting c1's control unit reopened the gate in 7 seconds. The c1
  task kept its PID and permit and stayed Ready.
- Restarting c1's supervisor froze and emptied the old cgroup at once.
  The new permit was Ready 34 seconds later, with no committed exit.
- With control stopped, every container ran until its last armed
  deadline. The first 250 ms sample after the deadline found its cgroup
  frozen and empty: c3 by 128 ms, c2 by 34 and 167 ms, c1 by 41 ms. All
  ended `host_executor_lease_expired`, about 88 seconds after the last
  renewal. After the control unit started again, the API answered in
  12 seconds, and all four replicas were Ready 40 seconds after the start.
- With c1 and c3 budgets at zero, two servers on c2 answered 1200 and
  1199 of 1200 DNS queries at 250 ms. The only miss was the second
  server's first query, a SERVFAIL as it turned Ready. Readiness didn't
  change, and c2 logged no `RateLimited` renewal failure.
- Under capture, the client resolved A 10.81.0.195, fetched
  `HTTP/1.1 200 OK`, and control committed `exit_status 0`. Deleting the
  running second server took 9 seconds.
- New services showed `pending`, then `placed`, with no `blocked` or
  `images_unresolved`, polled every 0.3 seconds.
- Scaling a six-replica service (2+2+2) to three fenced one replica per
  host. No `host_executor_engine_unavailable` appeared on any host.
- From a tenant task on c1 or c2, only UDP 53 on the bridge gateway
  answered. c1's control ports 18080, 18443 and 18444 timed out on the
  gateway, because the project input guard drops all other bridge input.
  The primary, mesh endpoint and overlay addresses were unreachable: the
  task network has only its on-link /28 and no default route. This was a
  hand-made probe from the task's network namespace.
- While control was down, c2 and c3 logged the mesh plan fetch and
  inventory contact failures as `could not authenticate a control node
  with the configured trust bundle`, although nothing was listening.

## Result at 8d4053b0 (single-machine rehearsal)

The same three guests on one Mac ran this result too. It is not
separate-machine acceptance. A new installation was formed: c1 runs
control, and c2 and c3 left and joined again from a clean state with the
8d4053b0 binary. Both hosts run routed project networks behind the mesh
namespace, with a /26 slice per host in a /20 per project.

- The first placements on the re-joined hosts were refused on both hosts
  as `host_executor_prepare_unconfirmed`. The container journal recorded
  `Refused: Ownership`: the organisation's containerd namespace still
  carried the `canaveral.journal` label of the executor state from before
  the re-join. Neither the executor log nor control named the reason.
  After its images were removed and the namespace was deleted, the next
  placement was Ready. The completed clean-state step is below.
- A host switched from local to routed after its last project was
  deleted placed the same project again, Ready in 31 seconds, with its
  mesh gate open. Project links generated no IPv6 address.
- Single host: nginx Ready in 33 seconds. Queried every 250 ms for two
  minutes, project DNS answered 480 of 480 and HTTP returned 200. A
  busybox client fetched the page and control committed `exit_status 0`.
  Deletes took 6 to 13 seconds.
- Two replicas, one on c2 and one on c3, were Ready in 35 seconds. A
  busybox client on each host resolved both addresses with its own host's
  replica first, and fetched `HTTP/1.1 200 OK` from the other host's
  replica. Captures on both hosts show the flow on `cnvwg0` and the
  WireGuard packets between the two endpoints.
- A second project's client got SERVFAIL for the first project's name and
  `Network unreachable` for its addresses: its task network routes only
  its own project's /20. A capture in the mesh namespace showed no frame
  towards the other project. From a project task, the host and peer
  addresses, mesh endpoints and control ports were unreachable; SYNs to
  the project gateway's TCP 22 and to another host's project resolver got
  no reply. Only port 53 on the task's own gateway answered.
- Scaling from two replicas to one: the other host's client stopped
  receiving the removed replica's address 0.58 seconds after the edit,
  and the removed replica's own host 0.12 seconds after it.
- Stopping c3's supervisor: c2's client stopped receiving c3's address
  5.4 seconds later. c3's own workloads got no DNS answers until the
  supervisor started again, because the supervisor serves the project
  resolver. When it started 90 seconds later, it contained both c3 tasks
  and control placed them again; c3's address returned to c2's answers
  35 seconds after the restart.
- Deleting a project's only workload on a host removed that host's
  slice: its bridge, route, nftables tables and conntrack entries within
  7 seconds, and the peer's route and `AllowedIPs` entry by the time the
  delete finished. Two unreplied UDP entries on the peer expired on their
  normal timeout instead of being flushed.
- Closing a host's gate by deleting one mesh route: the worker logged
  `mesh_enforcement_diverged`, repaired the route and logged
  `mesh_enforcement_repaired`. Remote answers stopped 0.32 seconds after
  the deletion and returned 2.1 seconds after it. Stopping the mesh
  worker with SIGSTOP ended remote answers in 1.8 seconds; 10 seconds
  later the member logged `mesh_unavailable` and the resolver returned
  SERVFAIL for local names too, until the worker continued.
- `systemctl restart systemd-networkd` on c2 removed both peer routes
  with or without the `networkd.conf.d` drop-in from the README. networkd
  drops and re-adds the DHCP address on start, and the kernel deletes
  every route through that subnet. No condition was logged, the gate
  stayed open with unverified paths, and cross-host traffic stayed down
  until the routes were added by hand. `provision_mesh_linux.sh prepare`
  refused to check the topology (`namespace contains an unowned
  interface`) because the routed project bridges live in the mesh
  namespace. With `KeepConfiguration=dhcp` in a drop-in for the uplink's
  `.network` file as well as the README drop-in, the restart interrupted
  nothing; either setting alone did not.
- Confirmation at 55526783: the binary replaced 8d4053b0 on all three
  guests; all gates reopened with both paths and the two replicas were
  Ready 35 seconds after the host restarts. The Linux mesh wire fixture,
  including the repair stages, and the `core/linux-mesh-wire` coverage
  check passed in c1. The networkd restart behaved as at 8d4053b0: with
  the README drop-in only, both peer routes went, no condition was
  logged and traffic stayed down until the routes were added by hand;
  with both drop-ins, nothing was interrupted.

## Historical mesh and container rehearsal at 28c086b9

The same three guests on one Mac ran this result. It is not
separate-machine acceptance. 28c086b9 contains 17e5ebc1, which adds the
underlay route check, and it replaced 55526783 on all three guests in
place. All gates reopened with both paths and the two replicas were
Ready 35 seconds after the host restarts.

| Check | Head | Result |
| --- | --- | --- |
| Routed project networks: a /26 slice per host, no IPv6 on project links | 8d4053b0 | Pass |
| Cross-host names and HTTP between replicas on c2 and c3 over `cnvwg0` | 8d4053b0 | Pass |
| Project isolation: other projects, host, peers, endpoints and control unreachable; only the task's own gateway port 53 answers | 8d4053b0 | Pass |
| Scale-down withdraws the removed replica's name (0.58 s remote, 0.12 s local) | 8d4053b0 | Pass |
| Last workload on a host removes its slice locally and on the peer | 8d4053b0 | Pass |
| Mesh route deleted: diverged, repaired, remote names back in 2.1 s | 8d4053b0 | Pass |
| Linux mesh wire fixture (`test_mesh_linux.sh`) | 28c086b9 | Pass |
| Daemon mesh script, eight asserts including `ACTUAL_DAEMON_MESH_PROVISION_PROJECT_LINKS` and `ACTUAL_DAEMON_MESH_UNDERLAY_ROUTE_RESTORE`; `core/linux-mesh-wire` coverage check | 28c086b9 | Pass |
| networkd restart without drop-ins: `mesh_underlay_route_missing` logged and in status, remote names stop, gate stays open | 28c086b9 | Pass |
| `provision_mesh_linux.sh prepare` restores the routes with project bridges present; `mesh_underlay_route_restored` logged | 28c086b9 | Pass |
| networkd restart with both drop-ins: no interruption, no condition | 28c086b9 | Pass |

- networkd restart on c2 without the drop-ins, run twice. Both peer
  routes went. The member logged `mesh_underlay_route_missing` for both
  endpoints and peers 0.08 and 0.39 seconds after the restart. Local
  status showed `needsOperator: mesh_underlay_route_missing` and both
  peers `underlayRouteMissing` with no verified path by the next poll,
  0.30 and 0.47 seconds after it. c2's client stopped receiving c3's
  replica address 0.30 and 0.50 seconds after the restart. Every gate
  stayed open, and c1 and c3 kept their verified path to each other.
  c1 and c3 marked c2 unverified 16.8 and 18.2 seconds after the
  restart, and c3's client stopped receiving c2's address at 18.3
  seconds.
- Recovery: `prepare` ran 25.2 and 25.5 seconds after the restart and
  exited 0 with the project bridges present. The member logged
  `mesh_underlay_route_restored` 0.36 and 0.39 seconds after `prepare`
  started, and `needsOperator` cleared at the next poll. HTTP from c2's
  client to c3's replica returned 1.8 and 3.2 seconds after `prepare`
  started; both answers were back in every client 3.6 and 5.2 seconds
  after it.
- Observation: during the episode c2's own client also lost the name of
  c2's healthy local replica. It got SERVFAIL from 23.8 and 27.9 seconds
  after the restart (in the second run, 9.7 seconds after c3 marked c2
  unverified) until 2.1 and 3.5 seconds after `prepare` started, and the
  local address came back 1.5 and 1.6 seconds after the remote one. The local
  resolver serves a name only while control's committed endpoint
  evidence is current, and no log line names the lapse.
- With both drop-ins on c2, `systemctl restart systemd-networkd`
  re-acquired the DHCP address and changed nothing: for 75 seconds
  every sample on c1, c2 and c3 showed both answers, HTTP 200, all paths
  verified and no condition, and the three peer routes stayed.
- The mesh wire fixture failed once at 17e5ebc1 in the stage
  "restarted adapter stays closed through apply and path selection": no
  echo reply over the overlay to 10.123.42.2, with no handshake on the
  fixture's peers. It passed at 55526783, 7ab446c2 and 28c086b9, so it
  is recorded as an intermittent failure without a
  cause.

The two drop-ins on each host:

```ini
# /etc/systemd/networkd.conf.d/canaveral-mesh.conf
[Network]
ManageForeignRoutes=no
ManageForeignRoutingPolicyRules=no
```

```ini
# /etc/systemd/network/<uplink .network file name>.network.d/keep-dhcp.conf
# (10-netplan-eth0.network.d in these guests)
[Network]
KeepConfiguration=dhcp
```

Without them, rerun `provision_mesh_linux.sh prepare` with the host's
original arguments after networkd restarts.

## Historical mesh and executor follow-up

The same three guests on one Mac ran these checks. They are not
separate-machine acceptance. 9e87f027 replaced 28c086b9 on all three
guests in place; the executor restarts replaced every task and the two
replicas were Ready again about 38 seconds after the host restarts.

| Check | Head | Result |
| --- | --- | --- |
| `core/container-native` job: `containerd_native`, including the fresh journal reading a foreign namespace and the operator clear; fixture cleanup; both library tests; coverage check | 4cd7de88 | Pass |
| Host executor fixture | e477a073 | Pass |
| Host executor fixture with the container output case: `exit_status 42` committed, known stderr read | 1ccc93e5 | Pass |
| Mesh worker frozen 20 s on c3: kernel attachment deadline keeps advancing | 28c086b9 | Pass |
| Host executor stopped 120 s on c3: kernel cuts traffic at the attachment deadline, tasks keep running until the executor returns | 9e87f027 | Pass |

### Mesh worker frozen on c3 (28c086b9)

SIGSTOP to `canaveral-lab6-mesh-worker` on c3 for 20.3 seconds. The
executor reaches control over the LAN, not the mesh, and kept doing so.
Both attachments' kernel deadlines were renewed every 2.5 seconds and
stayed 82 to 87 seconds ahead throughout. c2's replica left c3's answers
after 2.2 seconds and status showed `mesh_unavailable` with the gate
closed at 5.6 seconds. c3's own replica name returned SERVFAIL from 12.2
seconds until after SIGCONT, and came back 6.7 seconds after it (16
seconds in an earlier repeat). With the gate closed the host stops
reporting running work to control, and control's endpoint row for the
local replica lapses.

### Host executor stopped on c3 (9e87f027)

`systemctl stop canaveral-lab6-executor` on c3 for 120 seconds; the
member daemon and mesh worker kept running. Seconds from the stop:

| t (s) | c3 tasks | Kernel attachment | Workload traffic | Names |
| --- | --- | --- | --- | --- |
| 0 | Running | Deadlines stop advancing, 82 and 84 s left | Normal | c3 queries refused (ICMP); the resolver runs in the executor |
| 5 | Running | Counting down | Normal | Control shows `execution_supervision_lost`; c2 drops c3's address at 6.5 s |
| 83 to 85 | Running | Set elements expire | Cut: c2 to c3's replica at 83.2 s, c3 to c2's replica at 85.3 s | c3 queries time out |
| 120.1 | Running | None | Cut | Executor started |
| 121.6 | Both stopped by the executor, deleted by 128.6 s | | | |
| 133.4 | | | | Executor logs `host_executor_namespace_removed` with two images |
| 150 to 153 | Replacements running | New attachments | c2 to the new replica: HTTP 200 at 150.7 s | |
| 164.1 | Replacement Ready | | | c3's address back in c2's answers |

- The replacement served 30.6 seconds after the executor returned and
  was Ready after 44 seconds. About 16 seconds of that followed the
  namespace removal, which deleted the two images the replacement then
  needed again.
- From 191.8 to 198.0 seconds c2's answers dropped c3's address once
  more, with one SERVFAIL, and control briefly showed
  `execution_supervision_lost`. No log line names a cause; HTTP stayed
  up.

### Intermittent fixture failures

- Host executor fixture at 887f43ba: the control store failed to reopen
  in the main case's setup (`renewal_tests.rs:213`, `RaftStartup`,
  after openraft logged `to-Raft tx send error`). The same case passed
  at 7ab446c2, e477a073 and 1ccc93e5.
- `test_mesh_linux.sh` at 17e5ebc1: the restarted-adapter stage failed
  once. The cause is a fixture timing race; c9396608 renews the second
  fixture's grant before each reconnect.

## Local names at 7fed6382 (single-machine rehearsal)

The same three guests on one Mac ran these checks. They are not
separate-machine acceptance. 7fed6382 replaced 9e87f027 on all three
guests in place. Each check compares with the earlier measurement above.
Times are seconds from the action.

| Check | Expected | Result |
| --- | --- | --- |
| Mesh worker frozen 20 s on c3 | Local name answers throughout; remote name withdrawn and back; `placement_poll_withheld` once | Pass |
| networkd restart on c2 without the drop-ins | Local name answers throughout; rest as before | Pass |
| c3 cut off from control for 40 s | Local name answers; no `host_executor_local_name_withdrawn` | Fail: withdrawn at 2.6 s |
| c3 cut off from control for 100 s | Local name ends no later than the attachment deadline, withdrawal logged with a cause | Ended at 3.3 s with cause `read_failed`; tasks stopped at the lease expiry |
| Executor stopped 30 s on c3 | Images kept, replacement much sooner than 30.6 s | Images kept; replacement served after 26.6 s |

- Mesh worker freeze: c3's client got c3's own replica address in every
  answer. c2's replica left the answers at 2.2 seconds and returned at
  20.8 seconds, 0.35 seconds after SIGCONT. The gate was closed from
  5.3 to 20.3 seconds. The member logged `placement_poll_withheld`
  (`executing: 2`) once, at 2.7 seconds, and `mesh_unavailable` at
  10.2 seconds. No local-name withdrawal or restore was logged.
- networkd restart: c2's client got c2's own replica address throughout.
  `mesh_underlay_route_missing` was logged at 0.5 seconds; c3's address
  left c2's answers at 0.7 seconds. c2 logged `placement_poll_withheld`
  at 13.9 seconds. `prepare` ran at 25.5 seconds and
  `mesh_underlay_route_restored` followed 0.05 seconds later; HTTP to
  c3's replica returned 2.1 seconds and both answers 2.8 seconds after
  `prepare` started.
- Control cut: an `inet` table in c3's host namespace dropped output to
  and input from control's LAN address, 192.168.104.1, and was deleted
  afterwards. Mesh traffic to c1's endpoint was not affected and both
  peers stayed verified. With 40 seconds the executor logged
  `host_executor_local_name_withdrawn` with cause `read_failed` for both
  of c3's permits at 2.6 and 2.7 seconds, and c3's client got SERVFAIL
  from 3.3 seconds. The member logged `lease renewal contact failed`
  (`Tls`), the mesh worker `mesh plan fetch failed` (`could not
  authenticate a control node with the configured trust bundle`), and
  the gate went `expired` at 18.5 seconds, which cut HTTP to c2's
  replica at 20.2 seconds. After the rules were removed at 40.2 seconds
  the gate reopened at 40.8 seconds, the withdrawals were logged again
  with cause `row_absent`, `placement_poll_withheld` was logged at 42.3
  seconds, and `host_executor_local_name_restored` followed at 43.9
  seconds for the client and 55.9 seconds for the replica; the replica's
  address returned to the answers at 56.0 seconds.
- With 100 seconds the local name ended at 3.3 seconds as before, the
  gate expired at 15.5 seconds and queries timed out at 85.7 seconds when
  the kernel attachment expired. The executor logged
  `host_executor_lease_expired` for both permits at 86.6 and 87.6
  seconds and the tasks were gone by 88.5 seconds. After the rules were
  removed at 100.2 seconds, replacement tasks ran at 115.7 and 127.8
  seconds.
- Executor stopped 30 seconds: the restarted executor stopped both tasks
  within 0.4 seconds and logged no `host_executor_namespace_removed`.
  The replacements ran 18.6 and 26.7 seconds after the restart, HTTP
  from c2 to the new replica returned at 26.6 seconds and the replica
  was Ready at 41.7 seconds. Control dispatched the replacement after it
  had observed the old task stopped. In the 155 seconds after the
  restart, names stayed stable and no `placement_poll_withheld` was
  logged on c3.
- Control on c1 logged `mesh plan fetch failed` with `Store unavailable
  (unavailable)` at 20:56:57, 20:58:12, 21:00:32, 21:01:02, 21:01:17 and
  21:02:17 UTC, none during the executor stop.

## Ingress native fixture at e646bcf2 (single-machine rehearsal)

The host executor fixture ran in c1 with the ingress case
`routed_ingress_admits_exact_ports_and_withdraws_before_address_reuse`.
It is ingress's first native run to reach the traffic checks. The main
host executor case passed.

| Section | Result |
| --- | --- |
| Production preparation, one ingress link, no IPv6 address or route on either side | Pass |
| Forwarding to a local backend and to a remote backend over the synthetic mesh link | Pass |
| Exact-port isolation: denied destinations refused | Pass |
| Cutoffs: new connections refused after the admission cutoff, no payload forwarded after the flow cutoff | Pass |
| Withdrawal: ports and gates removed, exact port refused, a live stream closed | Pass |
| Journal recovery: a restarted worker clears the previous worker's row and links | Pass |
| Fence cleanup | Fail |

The fence cleanup fails at `native.rs:677`: the restarted worker's
`prepare` for the second, fenced publication returned no ports where one
was expected. Earlier heads failed sooner: 3558259d at the IPv6 check,
which expected one `ip -j -6 addr` entry with empty `addr_info` where
iproute2 6.1 prints `[]` for a link without IPv6, and 7ab446c2 because
the fixture's journal roots were not private.

## Ingress native fixture at 4d90c57c (single-machine rehearsal)

The host executor fixture ran once in c1 with the ingress case, and the
ingress case ran twice more from the same test binary.

| Run | Result |
| --- | --- |
| Fixture: main case, ingress case (23.2 s), both ingress unit tests | Pass, all seven sections |
| Ingress case, repeat 2 | Fail in the withdrawal section |
| Ingress case, repeat 3 (24.1 s) | Pass, all seven sections |

Repeat 2 failed at `native.rs:622` with `Elapsed`: after the cutoffs the
platform prepared again, and a direct probe to the exact local backend
was not accepted within the wait. The only worker diagnostic in that run
was `ingress packet gate update deferred kind=NotConnected`. The fence
cleanup section, which failed at e646bcf2, passed in both other runs.

Linking the fixture's test binary needs about 2.5 GB of memory. With
six build jobs on a 2-CPU, 4 GB guest without swap the kernel killed
`ld`; two jobs linked it.

## Ingress native case at f4c48ed0 (single-machine rehearsal)

The ingress case ran three times in a row in c1 from one test binary,
built with two jobs.

| Run | Result |
| --- | --- |
| 1 (26.9 s) | Pass |
| 2 | Fail at `native.rs:656`, `Elapsed` |
| 3 (28.6 s) | Pass |

The worker's timings were the same in all three runs: attachment
preparation 729 to 1485 ms when cold and 141 to 224 ms afterwards, gate
installation 110 to 121 ms with `installed=true` every time. Run 2
failed at the same step as the earlier 4d90c57c failure: after the flow
cutoff the fixture waited for the listener and its gate, the gate was
installed in 118 ms, and the direct probe to the exact local backend was
still not accepted within the wait. Three passes in a row were not
reached.

## Ingress native case at 993d5a48 (single-machine rehearsal)

This commit rounds the combined gate deadline once and admits against the
kernel's effective cutoffs. The ingress case ran five times in a row in
c1 from one test binary, built with two jobs. The plan was three runs,
then two more if all three passed, because the earlier failure rate was
one in three.

| Run | Result |
| --- | --- |
| 1 (27.4 s) | Pass |
| 2 (25.3 s) | Pass |
| 3 (25.8 s) | Pass |
| 4 (26.4 s) | Pass |
| 5 (27.1 s) | Pass |

No probe timed out, so the fixture's network dump never ran. The
worker's timings matched the earlier runs. Attachment preparation took
197 to 1884 ms, plus one 0 ms re-preparation in each run. Gate
installation took 104 to 124 ms, with `installed=true` every time. The
`native.rs` step that failed at 4d90c57c (line 622) and at f4c48ed0
(line 656) passed all five times. Five passes in a row is evidence
against the earlier one-in-three rate. It does not prove the race is
gone, and it covers only this guest on one machine.

## Guest journal size

Control logs every Raft heartbeat at INFO, about ten lines a second, for
example:

```json
{"level":"INFO","fields":{"message":"openraft::core::raft_core::RaftCore<_, _, _, _>::handle_api_msg: received RaftMsg::ExternalCommand, cmd: Heartbeat"},"target":"openraft::core::raft_core"}
```

The target is the `openraft::core::raft_core` module. Within one session
this filled c1's journal to 1 GB and, with the build output, left too
little space to link the fixtures. Vacuum the journal on the control
guest before a build, for example `journalctl --vacuum-size=300M`.

## Control cut and journal volume at ce1c50a2 (single-machine rehearsal)

The same three guests on one Mac ran these checks. They are not
separate-machine acceptance. ce1c50a2 replaced 7fed6382 on all three
guests in place; 7fed6382 stays the rollback. The control path was cut
on c3 as before, with an `inet` table dropping host-namespace packets to
and from control's LAN address. Permit 82 is c3's nginx replica and
permit 83 c3's busybox client. Times are seconds from the cut.

| Check | Result |
| --- | --- |
| 40 s cut: c3's own names during the cut | Held throughout; no withdrawal |
| 40 s cut: after the path returns | Both withdrawn with `row_absent` at 41.4 s; client restored 3.3 s after the path returned, nginx 18.7 s after, following `permanent_report_stale` for its report |
| 100 s cut: c3's own names | Held until the kernel attachment deadline: queries timed out at 87.7 s; `host_executor_lease_expired` at 88.3 and 89.7 s stopped both tasks |
| Control journal | About 580 lines a minute before, none in five minutes after |
| `control_store_unavailable` | None on any guest after the deploy |
| Mesh worker freeze and networkd restart | Local names held, as at 7fed6382 |

- 40 s cut: c2's replica left c3's answers at 3.0 seconds and c3's left
  c2's answers at 13.5 seconds. The gate expired at 19.1 seconds and cut
  HTTP to c2's replica at 21.0 seconds. The path returned at 40.2
  seconds; the gate reopened at 41.6 seconds. Both of c3's names were
  then withdrawn with cause `row_absent`, and c3's client got SERVFAIL
  until 49.5 seconds for the remote name and 58.7 seconds for its own
  replica. The client's name was restored at 43.6 seconds. The nginx
  report was refused with `permanent_report_stale` at 42.0 seconds and
  its name was restored at 58.9 seconds.
- 100 s cut: both names were withdrawn with cause `read_failed` at 2.0
  and 2.1 seconds and restored 0.4 seconds later; c3's client saw one
  SERVFAIL. c3's own replica then answered until 87.7 seconds, when the
  kernel attachment expired. No local-name withdrawal was logged at the
  deadline; the lease expiry stopped the tasks instead. After the path
  returned at 100.2 seconds, replacements ran at 117.6 and 129.7 seconds
  and c3's address returned to c2's answers at 142.5 seconds.
- Mesh worker freeze: c3's own replica answered every second; the remote
  name left at 1.2 seconds and returned at 20.8 seconds;
  `placement_poll_withheld` was logged once.
- networkd restart on c2 without the drop-ins: c2's own replica answered
  throughout; `prepare` restored the routes and both names returned 1.1
  seconds after it started.
- Control logged 2897 lines in five minutes before the deploy, all but
  one from `openraft`, and none in five minutes after it.
- Afterwards nginx had two Ready replicas and both clients were Ready.

## Control cut, executor stop and a crash at 5cef7ae0 (single-machine rehearsal)

The same three guests on one Mac ran these checks. They are not
separate-machine acceptance. 5cef7ae0 replaced ce1c50a2 on all three
guests in place, and ce1c50a2 stays the rollback. It adds two things:
9b0b42ab resynchronises a report that control refuses as out of
sequence, and 5cef7ae0 adds the replacement milestone lines. Times
below come from journal timestamps.

| Check | Result |
| --- | --- |
| 40 s cut: c3's names after the path returns | Both withdrawn with `row_absent` 0.4 and 0.5 s after the path returned. Client (permit 88) restored after 3.2 s, nginx (permit 89) after 10.3 s. No `permanent_report_stale` and no `placement_report_resync`, so the resync path did not run |
| Executor stop for 30 s on c3 | Both old permits were classified `absent` with `reported_as_exit=false`, and no back-off was held. Offer to task start took 7.3 s for the client and 15.1 s for nginx |
| SIGKILL of c3's nginx main process | Classified `exited` (137, `reported_as_exit=true`) after 0.6 s. Control logged `control_restart_backoff_held` 3.6 s after the kill and never released it. The replica stayed stopped for more than 150 s because the spec says `restartPolicy: never` |
| Final state | nginx 2/2 Ready after two spec edits (see below), both clients Ready |
| Store unavailability since the deploy | Five lines on c1 and one on c2, against none after the ce1c50a2 deploy (see below) |

40 s cut. Times are seconds from the cut.

- The gate expired at 17.4 s and HTTP to c2's replica stopped at 19.0 s.
- The path returned at 40.1 s. The gate reopened at 40.8 s and HTTP
  returned at 42.1 s.
- c3's names were withdrawn at 40.5 s (client) and 40.6 s (nginx), both
  with cause `row_absent`. c3's client got SERVFAIL from 41.3 to 48.5 s.
- The client's name was restored at 43.3 s and nginx's at 50.4 s. c2's
  client saw c3's address again at 49.7 s.
- The member logged `placement_poll_withheld` once. No report was refused,
  so the 9b0b42ab change was not exercised. The nginx delay matches its
  readiness being re-established after the lapse: two health-check
  successes at a 5 s interval. That explanation is an inference; no log
  line records it.

Executor stop for 30 s on c3: the stop was at 22:23:49.5 and the restart
at 22:24:19.7. Permit 92 is the client's replacement and permit 93 is
nginx's.

| Milestone | Client (92) | nginx (93) |
| --- | --- | --- |
| Old permit classified `absent` | 22:24:24.0 (permit 88) | 22:24:25.4 (permit 89) |
| `control_replacement_offered` for cleanup | 26.9 | 28.9 |
| `control_replacement_offered` for the new permit | 28.9 | 30.9 |
| `placement_dispatch_received` | 30.08 | 30.93 |
| `placement_start_handed_off` | 30.18 | 31.03 |
| `taken` (queued ms) | 30.27 (93) | 31.36 (349) |
| `authorized` | 30.56 | 31.65 |
| `images_pulled` | 32.61 | 42.48 |
| `images_ready` | 33.45 | 43.32 |
| `created` | 34.41 | 44.25 |
| `network_attached` | 35.03 | 44.89 |
| `task_started` | 36.21 | 46.02 |
| `placement_start_confirmed` | 37.21 | 47.86 |
| Ready in the service view | Not polled; the client has no health check | Between 57 and 61 (polled every 4 s) |

- Control logs `control_replacement_offered` both when it offers the old
  permit for cleanup and when it offers the new one
  (`remote_placement.rs`, the `ready_to_clean` branch). The first line
  for each service was the cleanup offer. No
  `control_replacement_reserved` line appeared, because the replacement
  reused the existing reservation on c3.
- From the new-permit offer to task start took 7.3 s for the client and
  15.1 s for nginx. Image work dominates: the `authorized` to
  `images_pulled` step took 2.0 s for busybox and 10.8 s for nginx.
  Unpacking took 0.8 s, create about 1 s, network attach 0.6 s and task
  start 1.1 to 1.2 s.
- The two tasks started 9.8 s apart, and 8.8 s of that is the nginx pull.
  Before the pulls, the offers were 2.0 s apart and the dispatches 0.85 s
  apart. During the restore rollouts below, nginx's pull also took 9.1
  to 10.8 s alone, on both c2 and c3. So its length comes from the image
  itself, not from contention.
- The executor took 4.4 and 5.7 s after its restart to classify the two
  old permits. Control offered the new permits 4.9 and 5.5 s after that.

SIGKILL of nginx on c3. The kill was at 22:27:19.30, against the nginx
master process of permit 93.

| Time | Line |
| --- | --- |
| +0.59 s | c3: `host_executor_exit_classified`, `result=exited`, `natural_exit=(0, 137)`, `reported_as_exit=true` |
| +1.21 s | control: committed remote container exit, status 137 |
| +1.65 s | control: `control_replacement_offered` (cleanup of permit 93) |
| +3.64 s | control: `control_restart_backoff_held` |
| +3.65 s | control: `control_replacement_offered` (cleanup again) |
| Then nothing for 150 s | No release, no dispatch. The service shows `93:stopped:x1`, `r0:placed@c3` and `replica_unready` |

- The hold never ended because the spec says `restartPolicy: never`. For
  a single-container service, control's `PermanentRestart` record then
  has no retry time, so `restart_blocked` stays true. That is the
  specified behaviour, but the log line names it as a restart back-off.
  `containers.md` defines that line as waiting out 2^exits s plus the
  10 s margin. A crash test with a timed back-off needs a service with
  `onFailure` or `always`.
- `containers.md` says a slot whose restart policy suppressed a
  replacement reads `pending`. Here the step stayed `placed@c3`.
- Restoring nginx: resubmitting the same spec only raised the record
  version (163 to 164) and kept generation 1, so nothing was replaced.
  Editing the health-check timeout from 3 s to 2 s opened generation 2,
  and editing it back opened generation 3. Each rollout reached 2/2 Ready
  in 46 s. The spec is unchanged from before the test.

Store unavailability: since the deploy, control logged
`control_store_unavailable` once, for a `mesh_plan` request at 22:21:46.4
with cause `unclassified`. That was 50 s after the cut's path returned.
c2's mesh worker logged the matching fetch failure. c1's own mesh worker
logged `mesh plan fetch failed: Store unavailable` at 22:23:50.9,
22:25:25.8, 22:28:55.8 and 22:29:50.8. The ce1c50a2 sweep found none. No
effect on serving was visible.

## Control cuts at 27215d3d and regressions at 2a53105c and 6f726bf9 (single-machine rehearsal)

The same three guests on one Mac ran these checks. They are not
separate-machine acceptance. 27215d3d replaced 5cef7ae0 on all three
guests in place, and 5cef7ae0 stays the rollback. It adds three changes:

- ad2f7367 holds the own name until the first blackholed read is
  recorded.
- d1d1af1a names the attachment deadline when the own name's hold ends.
- 27215d3d retries an unreached placement report at the next 250 ms
  step.

Each cut dropped c3's host-namespace packets to and from control, as
before. Permits 98 and 102 are c3's busybox client and permits 99 and
103 its nginx replica. A poller on c1 read both services every 0.25 s.

| Check | Result |
| --- | --- |
| Own names during a cut (eleven cuts) | No `read_failed` withdrawal and no SERVFAIL or missing own address on c3 while any cut was in place |
| 10 s cuts (five) | No withdrawal during the cut. After the path returned, cuts 1 to 3 withdrew both names with `row_absent` for 1.1 to 3.4 s; cuts 4 and 5 withdrew nothing |
| 100 s cut | Own names answered until the kernel deadline. `host_executor_local_name_withdrawn` with cause `attachment_deadline` at +86.58 s (client) and +88.48 s (nginx), each 0.05 s before `host_executor_lease_expired` |
| 40 s cuts (five, start offsets 0 to 2.4 s across a 3 s period) | Both names withdrawn with `row_absent` on recovery every time. nginx was refused with `permanent_report_stale` followed by `placement_report_resync` in all five cuts |
| Store unavailability | Twelve `mesh plan fetch failed: Store unavailable` lines from c1's own mesh worker on a 15 s grid, not tied to the cuts; no `control_store_unavailable` |
| Ingress case at 2a53105c, three runs | Pass, Pass, Pass (23.2, 26.4 and 24.2 s) |
| Host executor fixture with container output at 6f726bf9, one run | Fail: panic at `host_executor_native.rs:1075` (see below) |
| Final state | nginx 2/2 Ready, both clients Ready |

40 s cuts. Times are seconds after the path returned. "Resync" is the
`permanent_report_stale` refusal and the `placement_report_resync` line,
logged together. "First nginx report" is when the poller saw the replica
`not_ready`, which is the first report control accepted after the
resync.

| Cut (offset) | Names withdrawn | Client name back | Resync | First nginx report | nginx name back |
| --- | --- | --- | --- | --- | --- |
| 1 (0.0 s) | 1.12, 1.19 | 3.80 | 3.58 | 4.26 | 10.88 |
| 2 (0.6 s) | 0.24, 0.32 | 3.88 | 3.89 | 4.66 | 11.54 |
| 3 (1.2 s) | 0.20, 0.30 | 3.09 | 3.07 | 3.82 | 13.76 |
| 4 (1.8 s) | 0.42, 0.55 | 4.09 | 3.81 | 4.49 | 14.60 |
| 5 (2.4 s) | 0.30, 0.39 | 1.05 | 1.56 | 2.29 | 12.41 |

- At 5cef7ae0 the client's name came back after 3.2 s and nginx's after
  10.3 s, without a refusal. Here the client took 1.05 to 4.09 s and
  nginx 10.9 to 14.6 s, so recovery is no faster.
- The first report accepted after the path returned came 1.6 to 3.9 s
  later. That is not the single 250 ms step that 27215d3d describes.
  Debug logs on `canaverald::node_enrolment::placement` would show the
  held report, but the daemon's log filter is fixed at INFO with no
  environment override (`main.rs`), so the deployed binary cannot emit
  them without a code change. Socket counts sampled every 0.25 s did not
  settle the question.
- After the resync, nginx's name returned 7.3 to 10.9 s later. That
  matches the documented open question: after the lapse, control needs
  one running report and then two passing probe reports at a 5 s
  interval.
- Every cut hit the refused-report path, so the author's 1 s
  health-check recipe was not needed.
- Gate timeline in each 40 s cut: the gate expired 15.5 to 17.8 s into
  the cut and reopened 0.5 to 1.7 s after the path returned.

10 s cuts. Times are seconds after the path returned. A dash means
nothing was withdrawn.

| Cut | Client withdrawn / back | nginx withdrawn / back |
| --- | --- | --- |
| 1 | 1.40 / 3.77 | 2.67 / 5.16 |
| 2 | 2.01 / 3.26 | 2.01 / 5.85 |
| 3 | 3.51 / 6.17 | 0.39 / 2.58 |
| 4 | - | - |
| 5 | - | - |

The service view stayed Ready, with no conditions, throughout all five
10 s cuts. c2's client also lost c3's nginx address for about 3 s in
cuts 1 to 3, so control's endpoint page dropped the rows. A likely
mechanism, inferred and not logged: a row's validity runs from its last
committed report, the running grant of 25 s less the consumer's 11 s
margin. A 10 s cut plus up to 3 s of report cadence can therefore reach
the edge before the first report after the path returns lands. A 10 s
cut therefore does not always keep the names published.

100 s cut. The kernel's live set elements expired at +84.18 and +86.18
s. The `meta time` cutoffs were +86.0 and +88.0 s, 1.8 s later. c3's
client query timed out at +84.56 s. The two `attachment_deadline` lines
came 0.58 and 0.48 s after their `meta time` cutoffs. After the path
returned at +100.1 s, replacements started at +116 and +127 s, and
nginx was 2/2 Ready at +137.7 s.

Container output fixture at 6f726bf9. It passed at 1ccc93e5. In this
one run the server reached `task_started`, its probes passed and its
lease renewed. Then, 49.9 s into the test:

```
thread 'node_enrolment::control::renewal_tests::host_executor_native::enrolled_container_stops_when_its_control_grants_end' panicked at crates/canaverald/src/node_enrolment/host_executor_native.rs:1075:22:
called `Result::unwrap()` on an `Err` value: Api(PermanentReportAuthority)
```

The line is the `.unwrap()` on `planner.step(...)` in the steady-phase
loop, before the container output step. It ran once, as asked, and was
not repeated.

Afterwards 27215d3d was installed on all three guests and nginx had
generation 3 with its original spec: two replicas, 5 s health checks
and `restartPolicy: never`. nginx had two Ready replicas and both
clients were Ready. Both drop-ins were in place on c2, and no cut table
was left.

To leave and join again from a clean state, stop the host's units, then
remove its containerd tasks and containers, the images of the
organisation's namespace and the namespace itself, before the new
executor starts. Add both networkd drop-ins on every host.
`project-probe.sh` uses the first task listening on 8080 in the
organisation's namespace, so run it while only the project under test
has such a task.

Remove the client and server through Canaveral after verification. Check
that the task, namespace, veth, rules and DNS answer are gone before
releasing the guest runtime and stopping the guests. Retain the guests
for the next rehearsal.

Retained guests fill their 15 GiB disks. Before a build, remove the
inactive `/opt/canaveral-lab/target` directory when no `cargo` or
`rustc` process is running; removing only `debug/incremental` left too
little space to link the mesh wire test and the daemon in one target.
Move a kept binary out of the target with `mv` rather than copying it.
