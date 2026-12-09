# Project networks

Each project has one implicit private network. The Linux adapter gives members
of that project a private IPv4 subnet and resolves ready services and replicas
inside the project. Local operation needs a trusted caller on the node.
Enrolled Linux hosts can also use committed routed project slices.

| Operation | Local contract |
| --- | --- |
| Ensure | Install the project generation on a subnet selected deterministically from the configured private range. Probe other subnets in a deterministic order when a live project already holds the first choice. |
| Ensure routed | Install the exact committed /26 and verify the host and mesh ranges before adding the bridge. |
| Attach | Reserve an address and return a handle bound to the project, assignment and attachment. The Linux consumer supplies an open descriptor for a network namespace that contains only loopback. Outbound attachments need an uplink and timed attachments need at least four seconds remaining at admission. |
| Attach routed | Install the exact reserved address on the routed slice. The workload namespace routes the project's /20 through the slice gateway, whatever its egress, so it reaches the project's slices on other hosts; only `Egress::Outbound` adds a default route. This path requires an attachment deadline and permits project traffic only. |
| Ready | Add or withdraw the service and replica name from the project's `cnv` DNS zone. |
| Renew deadline | Replace a live attachment's cutoff with a strictly later certified deadline in the same boot. The exact handle and previously installed cutoff bind the change. |
| Fence | Withdraw all endpoints of the assignment and block their traffic. An optional deadline also fences the endpoints in the kernel. |
| Detach | Require retirement proof for the exact handle, withdraw its rules and verify its veth and tracked flows are absent before releasing the address. The workload namespace may already be gone. |
| Remove | Remove an empty network, verify its subnet has no tracked flows and retain the retired generation. |
| Observe and recover | Report current inventory or hold uncertain effects. Opening and recovery read back interrupted effects and retry owned operations when sufficient evidence is available. |
| Seal | Retire an acknowledged prefix after the caller commits the prefix independently. |

Use monotonic operation IDs within one journal. An exact replay returns its
recorded result. An Attach receipt returns `Retired` after the exact handle
is gone. An ID with a different command or namespace identity returns
a conflict. Use a fresh observe or recover ID for current inventory. A held
operation reserves its address and holds its project. A fence can tighten a
held project and never grants network access to a pending attachment.
Recovery can finish a confirmed attachment, or remove its owned partial
objects and verify the prior inventory. In the latter case the old operation
ID returns `InvalidTarget` and the caller can retry with a fresh ID and live
namespace descriptor. A known peer port can disappear while Ready or Attach
completes. Ready checks the installed policy. Attach also verifies every
remaining port and requires the new port to be present. The departed port’s
address stays reserved until Detach completes. Reopening checks engine inventory before restoring
names from a ready checkpoint. Recovery retires a missing generation only
after the engine proves its ports and routes are gone and clears any owned
rules and tracked flows. A boot change also retires lost pending generations
before new grants. Unconfirmed objects remain held. An installer starts a
retired project with a newer generation.

## Authority and recovery

The controller persists intent before dispatch and records positive completion
before acknowledging it. The `CNVNET04` checkpoint and its independent SQLite
watermark use rollback journals with `synchronous=EXTRA` and full sync enabled.
A save commits the candidate, commits its digest to the watermark, then
promotes the candidate. The format stores pending intents by project and
rejects older checkpoints. A restart can promote only the candidate named by the
watermark. An initialized lock file prevents reopening an empty pair of
databases. Keep the root private and local to the node. An operator resetting a
root must first remove or contain every workload and owned network object.

Supply a current `AuthorityFloors` from trusted state independent of the runtime
root on every call and at open. Commit a prefix of at least N before sealing N.
Keep each project's generation floor until an older configuration can no longer
be recovered. Keep exact retired networks and attachments and the node-wide
`fenced_assignments` set until stale requests that use those identities can
no longer arrive. A committed newer generation floor allows the journal to
prune a removed project. Committed exact attachment and assignment
exclusions allow local copies of those exclusions to be pruned.
Each call can supply up to 64 project floors and up to 4,096 entries in each
exact-ID set. Restore of a matching old checkpoint and watermark is outside
their local integrity boundary. Independently committed floors protect retired
IDs on that path.

The configured address range is RFC 1918 IPv4. The parent prefix is /16 through
/28, the project prefix is /24 through /30, and the difference is at most 10.
One root holds up to 64 live or pending projects and 64 live or pending
attachments. The first usable address of a project subnet is its gateway.
Local retention is bounded independently at 4,096 project identities and
4,096 fenced assignments. Live, pending and retained retired attachment IDs
share a 4,096-entry budget so detaching a live attachment can always record
its retirement. The 256
normal receipts have 32 additional refusal slots. The journal caps a checkpoint
at 32 MiB.

## Linux data path

The adapter uses pinned `ip`, `nsenter`, `nft` and `conntrack` executables with absolute
paths, explicit argument vectors, and an empty tool environment. The
installation supplies digests from its trusted artifact inventory. The adapter
sets and reads back link aliases before allowing traffic. Recovery uses the
journaled name and creation MAC to identify a down, unlabelled bridge or
host veth whose creation was interrupted. Subsequent changes require the
ownership label, and teardown requires read-back. Use a dedicated managed
network namespace and keep host-level
network administration with trusted processes. The range must avoid configured
denied addresses, existing nondefault routes and interface prefixes. The
adapter allows only the expected kernel routes and addresses for its own
verified bridges. Before releasing an address or subnet, the adapter checks all
four IPv4 tuple addresses in the conntrack listing. It deletes matching flows
with exact address filters in batches of at most 16. A fresh listing must
show zero matches before reuse.
A peer does not drain flows when a remote address or slice is withdrawn.
Every rule on the mesh path, the slice's mesh lines and the namespace's
`cnv_project_boundary` table, matches addresses and interfaces only: none
reads conntrack state and none rewrites an address. A leftover peer entry
therefore neither admits nor redirects a packet, and it expires on its
normal timeout. The withdrawn address loses its path at the peer's
WireGuard allowed IPs and routes, and its owning host drains its own flows
before any reuse. Control never reuses a released slice, and an address
reused within a slice stays in the same project. A NAT or connection-state
rule on the mesh path would need a peer drain too. A policy test fails on
any such rule, so that change cannot land unnoticed.

| Traffic | Decision |
| --- | --- |
| Between members | Allow IPv4 and ARP between owned ports of the same bridge. The source must match the port's assigned IPv4 and MAC. ARP must carry the same sender IPv4 and MAC. Forwarded IPv4 must also match the destination port's IPv4 and MAC. |
| To the node | Permit UDP and TCP DNS to the assigned project gateway port from its own bridge. Per-source meters drop UDP queries over 32 a second, new TCP connections over 4 a second (burst 8) and a third open TCP connection before the resolver sees them. Drop other local traffic, including control listeners. |
| Between projects | Drop routed and bridged traffic across project boundaries. |
| Over the mesh | Match the WireGuard interface and the project prefix in both directions. On receipt, the raw prerouting guard admits only sources in the project's own /20 outside the local slice, towards the local slice; host addresses and other projects' sources are dropped before routing. The local bridge still requires the live attachment address and MAC. |
| External egress | Default to `Egress::None`. `Egress::Outbound` can use the configured uplink with NAT. It excludes private, loopback, link-local, carrier NAT, benchmark, multicast and configured node, mesh and control addresses. Return traffic must be tracked and use the same uplink. The product default belongs to the owner. |
| IPv6 and other Ethernet types | Drop at the bridge guard. This adapter assigns IPv4 addresses. Every project link (bridge, host port and workload side, in both modes) has kernel IPv6 address generation off before it comes up, so it holds no fe80:: address or route. In routed mode such a route through a port would be a path around the mesh gate, which the worker refuses. |

Placement does not consider egress. The host executor attaches every
workload with `Egress::None`, and the service specification has no egress
requirement to place against. Adding one, with a host egress capability and
a placement reason for hosts without it, is an owner decision and a format
change.

Configure the denied list with all additional node, mesh and control-plane
destinations reachable through the uplink. The threat model includes malformed
DNS and forged Ethernet, IPv4 and ARP source addresses from a workload.
A privileged host process can change its kernel, firewall or persistent state
and is part of the trusted host boundary.

Each resolver listens on its project gateway and the firewall admits queries
only through the matching project bridge. It serves ready service and
replica names with TTL zero, including multi-replica A records. It handles one
IN question per UDP packet, up to 512 bytes, and accepts a single EDNS(0)
OPT record. It ignores query AD and CD flags and returns FORMERR on invalid
queries with a readable header. It admits up to 32 UDP queries per live attachment per second. Each poll drains up to one
datagram per admissible endpoint, so a datagram dropped for its sender's
budget does not cost another querier its turn. The kernel meters in the
input guard enforce the same budget per source address first, so one querier
cannot fill the shared receive queue or TCP accept backlog. Each meter rule
carries a counter that rises when it drops, and the bridge's inet table lists
the metered sources in the `dns_queries`, `dns_connects` and
`dns_connections` sets. Each set holds 256 sources, four times the
endpoints a bridge admits. If a set were full anyway, nf_tables would skip
the metering rule rather than drop; the rule after each meter refuses a
source the set does not hold, so a full set refuses new sources instead of
admitting them unmetered. Meters reset when the bridge table is replaced:
on every membership change, including a fence, and on every deadline
renewal, which a running timed attachment makes about every four seconds.
Each reset gives every source one fresh burst (32 queries and 8
connections) and stops counting its open TCP connections. With n timed
attachments on a bridge, one source can therefore pass about 32 + 8n
queries a second instead of 32: a few times the budget on a small bridge,
which is accepted for now, but about 16 times it near the 64-endpoint cap.
The resolver's own per-attachment budget and connection share do not
reset, so this widens only what reaches the shared receive queue and accept
backlog. Keeping the meters across replacements needs their sets outside
the replaced table. Meters need nf_tables dynamic sets
with `limit` and `ct count`. The native packet fixture proves on the
target kernel that the meters drop a flood, admit a start-up burst of
parallel lookups and their retries, admit two TCP connections from one
source and refuse a third, and that a full set refuses a new source. A UDP answer
that would exceed 512 bytes sets TC. TCP serves one length-prefixed request
per connection for up to 500 ms, with a 512-byte request and 800-byte reply
limit. It admits two live TCP connections per exact attachment, the number
the kernel admits per source, so it never discards a connection the kernel
allowed, and 128 per project. The resolver rechecks the attachment before answering. With configured outbound access, A and AAAA
questions outside the project zone can go to one configured public upstream.
The resolver answers from a view the network controller publishes at every
journal write and authority refresh, never from the controller itself, so a
network operation in flight does not delay a lookup. `lookup` answers from
the same members as the view.

What takes a member out of DNS is scoped to what it changes. A member that
is out of DNS is neither named in an answer nor answered as a querier.

| Scope | Cause | Why |
| --- | --- | --- |
| Host | Journal unhealthy, another boot's clock, a floor that retires a network generation, or a floor the controller cannot take | Nothing the controller holds can be trusted |
| Project | Project removed or held (installed inventory unconfirmed), or a pending Ensure or Remove | These change the bridge and subnet every member uses |
| Member | A pending Attach, Ready or Detach; a fence pending on the project network; a floor that retires its attachment or fences its assignment, in the controller or ahead of it in the resolver | Each rewrites only that member's port, rule entry or readiness, and every other member's committed state stays installed |
| None | A pending deadline renewal | The committed deadline it replaces stays installed until the renewal commits, and every lookup checks it against the boot clock |

A member-level floor still holds every non-recovery network operation on
the host until the member is fenced locally; only DNS narrows. An Ensure or
Remove cannot be pending while a member is live: Ensure needs an absent or
removed project, and Remove needs an empty one. A member's own endpoint also
leaves DNS when its committed deadline passes. A caller floor reaches the
resolver before the controller refreshes with it. Each executor thread adds or
removes only its own assignments in the resolver's copy, never replacing it,
so one thread's commit cannot drop another's fence that has not reached the
controller. An assignment leaves the copy once the controller's floor holds
it, or when its execution is reaped; a failed commit leaves it fenced until
then. The enrolled executor polls a
`DnsServer` every 20 ms on a thread of its own, which takes neither the
controller lock nor the runtime lock, and supplies a separate live projection
of committed endpoint evidence. A lookup is answered within one poll period
while a renewal, an attachment, a pull or an unpack before the runtime lock
runs. A create holds the container runtime lock, and the execution loop
needs that lock to observe its task. A long create can therefore outlast the
loop's local DNS bound, which ends 3 s after the last running sample. That
happens when the first replica of an organisation on a host unpacks inside
create, or when the import falls back to create after the preparer failed.
After that, the other replicas' names answer SERVFAIL, not their addresses,
until their loops observe their tasks again.
`poll_dns` refreshes the floors and then serves the same way.
For a name of a service the host runs, the answer is its current addresses
or SERVFAIL. It is never NXDOMAIN: clients treat NXDOMAIN as final, stop
retrying and may cache it, while an unready replica, lapsed evidence, a
fenced attachment or an unavailable projection can recover within seconds.
`poll_dns` without the committed projection keeps answering NXDOMAIN for an
empty local result. A cached local address still requires a live local
attachment. All addresses expire on the host boot clock. The worker shares
one committed endpoint snapshot per project across its executions. A snapshot holds one address per ready replica regardless of
named port count. Control admits at most eight slices per node and a separate
budget of 64 endpoint reads per five seconds. Service answers list local
replicas first. Within each group, the resolver sorts by replica number and
rotates left by the query counter modulo group size. The counter starts at
zero and advances for each lookup, scoped to the listener, attachment and
normalized name. Each attachment retains up to 64 names. Adding another
name evicts the lexicographically first entry from that attachment's table.

A continuously healthy replica resolves continuously, and an answer never
outlives the grant from control. The worker requests project snapshots at
most every 700 ms, independently of supervision, renewals and fence reads. Control runs each read as the host that authenticated it, and the domain refuses a consumer that is not one of that host's executions. The resolver serves a read until the earliest
of three bounds, all counted from the read's send time on the boot clock:
the send time plus three seconds, five seconds after the last read that
saw the clock advance, and the send time plus `validUntil - clock` minus the
11-second consumer margin. The supervision loop separately keeps a local bound of
three seconds after its last running sample, or its probes' lifetime. Local
addresses need both bounds. Remote addresses also need a verified mesh path. A read lost in transit keeps the
previous bound. A refused consumer permit fences its own querier and leaves
other members' evidence available. A project clock or integrity refusal
withdraws the shared snapshot. A committed probe failure,
fence or retirement stops answers within three seconds, a stopped committed
clock stops answers within five seconds of the last read that saw it
advance. An expired local supervision sample withdraws that local address
within three seconds, before the kernel attachment deadline.
See [service readiness](containers.md#service-readiness-timing) for the
report cadence that keeps `validUntil` ahead of these bounds.
Upstream sockets are nonblocking. Up to 64 requests are in flight across
projects for up to 300 ms each. A reply is delivered only while its exact
client attachment still has outbound authority.

A deadline uses the Linux boot identity and `CLOCK_BOOTTIME`. The bridge
uses a kernel set timeout and an absolute wall-clock cutoff for both directions.
Rule preparation reserves the two-second tool budget and rounds down to whole
seconds. An attachment needs at least four seconds of remaining time at
preflight. The controller withdraws expired DNS records independently of the
resolver polling cadence. Installing or tightening a deadline requires an
admitted local operation. The kernel applies installed deadlines with the
controller idle.

## Integration seams

- The container integration needs to supply an owned, empty Linux network
  namespace descriptor before releasing tasks and retain the returned
  attachment handle. For containerd, the executor supplies the private
  bind-mounted namespace and resolver source through `AttachedNetwork`.
  The runtime journals these pins for the exact project and execution when
  it prepares the container records. After preparation, install the
  attachment, persist the exact handle and then request Start. The runtime
  checks prepared tasks' namespace and resolver inodes before releasing
  them. Keep the sources visible to the
  private containerd and runc until stop and detach finish. Configure the
  resolver source with `nameserver <gateway>` and `search cnv` and the
  network engine with DNS port 53. The local zone resolves only qualified
  `name.cnv` names. Supply each controller's committed
  authority floors independently, use explicit readiness for DNS, and
  prove retirement of the exact handle before detach. A `Degraded` replica
  observation supplies neither readiness nor retirement proof.
- `canaveral-vm` needs a driver-owned namespace or a future TAP adapter that
  binds the virtual NIC to the attachment. Keep the identity with the VM
  generation and drain the attachment before releasing the driver resource.
- The mesh gets a versioned prefix projection bound to the peer's node
  key and incarnation. Linux installs and reads back the peer AllowedIPs
  and the matching routes under the closed mesh gate.

This package covers the local and routed Linux IPv4 data paths. Ingress
and public route publication are separate packages.
macOS needs an execution-VM or native attachment engine. Windows needs an
equivalent host-owned attachment and filtering engine. The contract, journal
and resolver tests run on all three platforms. The Ubuntu packet fixture
uses separate network and mount namespaces and a synthetic uplink.

## Routed ingress attachments

The host executor can own a TCP ingress attachment alongside its workload
attachments. It installs the committed project source address in a private
network namespace and attaches the veth to the existing routed project bridge.
The mesh-side veth and its peer disable IPv6 address generation before link-up.
In the mesh namespace, the attachment adds a port to the bridge. The bridge
has the usual connected IPv4 /26. The same-project /20 route via the bridge
gateway lives inside the private attachment namespace.

The existing project bridge and mesh guards still apply. The private
namespace adds a default-drop inet table. It allows TCP only between the
assigned source and the exact projected backend IP and port. New backend
connections require fresh authority. Established connections have the earlier
cutoff of the backend's readiness, the node lease and the forwarding grant.
The public TCP listener binds to an explicitly approved address in the host
namespace. The ingress worker never bridges the public and project networks.

The executor records the attachment identity before creating it. A restart
drops the old sockets and lets the journal recover or remove their veths.
A confirmed fence stops routing the old slice. The ingress source address
stays reserved until its grant expires or control receives exact withdrawal
proof, even when the publication can no longer be served.

Ingress gate rules combine a Linux set timeout with an absolute
`meta time` cutoff. Set timeouts bound forwarding while the kernel is awake
and still expire if wall time moves backwards. The wall cutoff covers
suspend, when jiffies can stop. This combination assumes wall time is
maintained across suspend. The Rust reactor separately checks Linux
`CLOCK_BOOTTIME`, which includes suspend, against its grant deadline.

## Routed Linux hosts

Control allocates a /20 from `10.128.0.0/12` for each active project, up to 256.
Each project has up to 64 /26 host slices. The first usable address is the
gateway and 61 addresses are available to members. The slice belongs to a
project, node incarnation and generation. Placement refuses a full pool,
project, slice or host with `project_network_pool_exhausted`,
`project_host_slices_exhausted`, `project_host_addresses_exhausted` or
`host_project_network_limit`. The latter admits eight slices per host,
including cleanup holds.

Use a disjoint configured local range. The executor rejects an overlapping
range, underlay, overlay address or unexpected host route with
`host_executor_project_network_range_conflict`. Route ownership is read with
`ip -N` (numeric protocol and type, iproute2 from 2019 onwards; Ubuntu 24.04
and Debian 12 ship 6.1), because the names in `/etc/iproute2` are host
aliases: Ubuntu names the mesh route protocol 99 `openr`. An `ip` without
`-N` fails the read, and a route reported by name is never treated as owned. The mesh namespace must
use the Linux layout in [the mesh contract](mesh.md#linux-adapter). Follow the
[host preparation commands](../../crates/canaverald/README.md#provision-a-routed-namespace-on-each-linux-host)
to create the namespace and set its IPv4 forwarding and bridge netfilter settings.
Keep the executor process, control TLS and image pulls in their original
namespace. The executor networking tools enter the provisioned mesh
namespace, and its DNS sockets bind there.

Set the optional `routedNetwork` object in the executor settings.

| Field | Value |
| --- | --- |
| `namespace` | Absolute path to the configured native mesh network namespace. |
| `interface` | WireGuard interface name in that namespace. |
| `meshRuntime` | Private directory holding the enrolment daemon's live mesh status. |
| `projectGuard` | Absolute path to a readiness file under a mode-0700 directory owned by the shared executor and mesh-worker UID. Use the same path for the worker's `--project-guard`. |

The executor installs the network guard, checks its read-back and writes the
mode-0600 readiness file before it confirms the local prefix. The operator
creates the parent directory. The mesh worker requires the file to match the
current boot and namespace before accepting project prefixes. Omitting
`--project-guard` leaves project prefixes disabled. The worker's route check
allows only the project bridge's exact connected route. Both the mesh
admission gate and the project packet filter must allow traffic. The executor
only returns remote addresses for read-back prefixes on a verified mesh path.
A thread of its own re-reads them every 250 ms, so a slow read never delays
DNS, and DNS uses a read only for one second; if that thread stalls or ends,
remote addresses stop being answered. The enrolment daemon refreshes the
mesh status from the worker every 500 ms, also while it waits for the
authority, and stamps each report as usable for 1.5 s on the boot clock. A
report without that bound, past it, from another boot, or past its kernel
deadline counts as no path. So does a peer whose host route to its mesh
endpoint is missing in the daemon's namespace, which the daemon checks on
every refresh; see
[mesh route loss](../../crates/canaverald/README.md#provision-a-routed-namespace-on-each-linux-host). A remote address therefore stops being answered
within about two seconds of the worker closing its gate, including when a
repair closes it or a busy worker stops replying. TCP ingress
reaches remote backends through the same read and takes its admission
grant from the same report under the same bound, so remote replicas leave its
backend set on the same signal. To keep these reads cheap,
the worker reads WireGuard handshake times for status at most every three
seconds; the ages it reports are still computed when asked.
Workloads have no WAN egress through this routed mode.

Set or remove `routedNetwork` only on a host with no project networks.
Local project bridges live in the host namespace and routed slices in the
mesh namespace, so an executor of the other mode would find them gone and
retire them while their kernel state remains. The executor therefore
refuses to start while its journal holds networks of the other mode, with
`host_executor_network_mode_change_requires_drain`, and logs each one as
`project/generation`.

Both modes name a host network by the generation of the project's committed
slice on that host, so a local placement also asks control for its slice.
Control gives a host a new slice, with a new generation, only after the host
has cleaned and released the old one. A retired network of either mode
therefore never blocks the next placement of the same project, in the same
mode or after a switch. The cleanup sweep follows the journal, not the
current mode: a local network is removed by its own subnet, and a removal the
other mode already confirmed is acknowledged without being observed again.

To switch a host:

1. Remove, or move to other hosts, every service replica placed on it,
   and [withdraw](ingress.md#withdraw-the-publication) every ingress
   publication bound to it. There is no operator drain hold for hosts yet.
   A replica or ingress attachment that stays keeps its network, and
   step 3 names it.
2. Keep the executor running in its current mode while its cleanup sweep
   removes each empty network. A committed retirement waits three seconds
   before its cleanup. If the host stops before control acknowledges a
   removal, the new mode acknowledges it; nothing is left to do by hand.
3. Stop the executor, change `routedNetwork`, and start it. If it refuses
   with `host_executor_network_mode_change_requires_drain`, a network or an
   unfinished removal of the other mode remains: start it again in the old
   mode, remove the replicas of the projects it names, wait for cleanup and
   retry.
4. After the switch, `host_executor_network_binding_unconfirmed` on a
   placement means the executor could not read that placement's committed
   slice and address from control; check that control is reachable.
   `host_executor_network_unavailable` from creating the network means the
   journal refused the slice's generation as already retired. Control never
   reuses a released slice, so report it as a defect.

When the last reservation leaves, the slice stops authorizing traffic.
The host waits at least three seconds after observing the committed
retirement. It then removes that generation's bridge, project filter
tables and resolver, verifies network and conntrack cleanup, and confirms
release to control. A single address in a still-populated slice stays out
of allocation until the same grace period and exact conntrack cleanup
have been confirmed. A confirmed node fence can reclaim that incarnation's
slices. Complete cleanup before removing a host, or confirm fencing before
re-enrolment or reassignment to a different tenant.

The two-namespace packet fixture uses a synthetic routed link to test
project isolation and TCP traffic. Its cross-project check gives the client a
route to the other project through its gateway, so counters on both sides of
the forward guard show the guard, not a missing route, refuses it. After
detach it checks that each guest namespace keeps no project route. Actual encrypted traffic, relay and
revocation across hosts require the enrolled Linux lab.
