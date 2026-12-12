# Mesh control contract

`canaveral-mesh` reconciles peer admission, selects endpoints and makes relay
forwarding decisions. The daemon supplies authenticated committed plans and
local lease grants. The Linux and macOS adapters enforce those decisions in the
packet path. The crate uses no WireGuard implementation.

The public signatures are in [the crate root](../../crates/canaveral-mesh/src/lib.rs),
[the revision store](../../crates/canaveral-mesh/src/journal.rs),
[path selection](../../crates/canaveral-mesh/src/path.rs) and
[the relay](../../crates/canaveral-mesh/src/relay.rs). The memory adapter exposes
an independent simulated data path and deterministic faults.

## Peer state and revisions

| State | Entry and exit |
| --- | --- |
| Unknown | The peer has no entry in the local plan. A committed plan can introduce it. |
| Planned | The receiver has validated the plan and is staging the complete peer set with forwarding closed. |
| Enforced | The adapter has installed and read back the revision, and the receiver has recorded the confirmation durably. Each packet still needs a live gate grant. |
| Revoking | A revision removes admission or changes a key, incarnation or address. Forwarding closes while the adapter invalidates affected routes, sessions and queued packets. |
| Revoked | Enforcement has confirmed the change. The removed identity has no overlay or relay permission. A planned key overlap makes the narrowly scoped exception below. |

Unknown and revoked both drop at the packet gate. The control role keeps the
membership and revocation history. A later plan may enroll a returning node
with its new incarnation and key. The daemon must authenticate the plan and
verify the recipient's identity and incarnation before calling the crate.

`Mesh::apply(PeerPlan) -> Result<AppliedRevision, MeshError>` orders full
snapshots by `(epoch, revision)`. A mesh instance serves one installation and
epoch. It rejects a foreign plan and any revision at or below its durable
floor. Invalid and stale inputs leave the live configuration alone. Plans
bind node IDs and incarnations to unique keys and non-overlapping exact
overlay IPs (IPv4 /32 or IPv6 /128). They identify the candidate endpoints,
whether a peer can be reached through a relay and each committed project slice
it owns.

The apply order is close the gate, durably reserve the revision and its native
projection, atomically replace the peer set, read back and compare the enforced state, and durably
record the confirmed revision. Only then can paths and a still-current gate
be restored and an acknowledgement returned. Closing the gate invalidates
packets awaiting release under its former configuration. Initial startup and
epoch change also close the gate before using any adapter state. An error
after acceptance starts leaves forwarding closed, including if native
enforcement succeeded but verification failed. A higher committed revision
can reconcile the outcome. The adapter may stage individual updates in
private while the gate is closed. It must expose only a complete old or new
revision and read back `Enforcement`. It contains the stamp read from the
native gate and peers keyed by their actual WireGuard public keys. Each entry
contains the allowed addresses, routed project slices and any configured inbound
grace, with its old key and deadline. Adapter inputs contain this same projection. Installation
identity, node IDs, incarnations, endpoint candidates and relay permissions
stay in mesh control. The adapter must keep the enforced stamp readable while
admission is closed and consult the native gate and tunnel for read-back.
Read-back accepts exact /32 and /128 overlay addresses and aligned /26 project slices
from the project pool. It preserves the prefix length so a wider route cannot pass
as an exact address.
Path updates must preserve verified admissions and may change only the
endpoint for the named identity.

The daemon reads adapter capabilities through `Mesh::capabilities` and
advertises its receive-only key overlap and kernel deadline support to the
controller. A plan requesting unsupported overlap fails before closing the
gate or reserving its revision. The daemon uses `Mesh` to bind relay listeners,
receive datagrams, inspect selected native endpoints and uninstall the adapter.

Every node's overlay interface uses one inner MTU, `MESH_MTU` (1280 bytes, the
IPv6 minimum), so a packet one node accepts fits every peer and no inner
packet vanishes between platforms. The encrypted datagram is at most 80 bytes
larger over an IPv6 underlay. Adapters set the MTU and refuse to grant
admission while the interface reports another value.

On a rotation the adapter invalidates pre-cutover sessions and removes old
outgoing routes before acknowledging. The new key owns outgoing traffic.
An optional overlap authorizes the previous key to establish fresh inbound
sessions for the same incarnation and addresses. Every such packet requires
the regular gate and must arrive before the overlap deadline. The adapter
cuts off those sessions at the deadline independently of the daemon.
`Rotation { id, previous_key, max_overlap }` uses the committed revision that
introduces the rotation as its ID. On first acceptance, if the predecessor is
enforced with the same addresses and incarnation, mesh control converts the
duration to a local deadline and reserves it durably with the revision. Later
plans use the original deadline, even when the first install or read-back
failed. A later revision can shorten or remove overlap. A node that missed
the introduction installs the current key without grace. An overlap cannot
be extended or restored. A changed incarnation needs a new key.
The control role owns long-term key retirement, including history across
removed peers and restarts.

### Durable state

The file store keeps the installation, local node, most recent epoch, highest
reserved revision, last confirmed revision, local rotation records and the
reserved native projection with its repair intent. Earlier CMR2 records omit
the projection and remain readable. The projection is an additive field, so the
format stays CMR2. A binary from before projections that loads a newer record
and saves it drops the projection under the same floor. The newer reader
opens such a record closed: it fences the gate, cannot repair without a
recorded projection, refuses every revision up to the floor and admits
traffic again only after a plan above it. Both versions require authority
above the floor after a restart, so a downgrade and upgrade never reopen
admission on their own. CMR2 checksums the header and complete
payload with CRC-32. The
stable lock file carries no data. Provisioning and reopening are explicit
operations in a node-owned private directory. Missing, invalid or locked
state fails closed. An interrupted provision needs reconciliation of the
existing files by the owner of the state directory.

`Mesh::new` closes the native gate before calling the journal opener. The
daemon must pass open or provisioning as that callback. If open fails, leave
the native gate closed and preserve the original files. Use the independent
authority lane to authenticate the node and obtain the authoritative epoch,
a floor covering every revision the node could have attempted in that epoch,
and the control plane's retired-key history. If the floor cannot be established,
stay fenced until the control plane authorizes a new epoch. Preserve the old
directory and use `initialize_reconciled` in a fresh private directory with
the authoritative floor. Require a higher committed plan that respects the
retired-key history before installing a fresh lease. Empty initialization is
for first enrollment only.

On Unix the store synchronizes a temporary file, replaces the journal
atomically and synchronizes its parent directory. On Windows the store
creates a stable journal file, then rewrites and flushes that same file
under the exclusive lock. This avoids opening a directory through the
ordinary file API and avoids replacing the name during later writes.
An interrupted Windows write can leave a torn record and require state
reconciliation. The checksum causes reopen to reject the record. The store
never falls back to an earlier revision or provisions fresh state on reopen.
The hosted Windows test job exercises successful write and reopen, refused
concurrent open, revision and epoch rollback, corruption handling and the
fence-before-open startup order. It does not simulate power loss during a
Windows write or verify hardware flush behavior.

A new authorized epoch is recorded before its mesh instance can operate. An
older epoch can never reopen that journal. A failed apply may burn a revision
even if it never reached the adapter. An uncertain reply or restart requires
a new revision greater than the floor, including when desired peers are
identical. Path observations, relay registrations, sessions and lease gates
are discarded on restart. The journal binds a rotation deadline to a
boot identity provided by the continuous clock. A same-boot daemon restart
can resume the unexpired window with a higher plan revision. A machine reboot
discards the window, even if its continuous clock starts at a lower tick.
The daemon owns the authenticated epoch transition and must give the mesh
exclusive management of its adapter and journal.

## Packet gate

`admits(now, enforced, gate)` permits a packet only if the gate and enforced
stamp both exist, their epochs match, the stamp meets the required revision,
and `now < deadline`. A gate can be installed before its required revision,
but will drop until that revision has been verified. Deadline equality drops.
Ticks come from the same boot-local continuous clock, including suspend.
Lease duration and replay protection belong to the lease protocol. The
adapter must use the platform's suspend-aware clock and must not extend a
deadline in translation.

The native check covers overlay ingress and egress, workload or ingress
forwarding through the mesh, and local relay egress. It runs without a daemon
callback at the last controllable release boundary. Adapter operations must
close or isolate traffic when they report an uncertain mutation. Changing
revision or closing the gate invalidates any queued admissions from before
the change. If a queue can outlive a gate grant, packets retain the original
admission context and must pass both its deadline and the active gate at
release. Flushing such queues before reopening is also valid. A renewed grant
cannot release a packet queued through a suspend past its previous deadline.
When both the old and new grants admit the same enforced stamp and the old
deadline has yet to expire, renewal continues the existing admission. It
updates the deadline and required revision without closing the gate or
discarding sessions. A revision fence, deliberate closure or expired lease
requires fresh admission and invalidates the previous generation.
This includes receive, tunnel, traffic-control and transmit queues. Packets
already released on a physical link cannot be recalled.

## Direct and relay paths

A reachable observer reports the source address seen for an outbound
datagram. The authenticated control plane can publish it as a peer's
candidate endpoint. Probe both peers' candidates from their intended tunnel
sockets. Restricted NAT can admit the other peer after outbound traffic, and
a peer with a destination-dependent mapping can open toward the reachable
relay even if the direct probes fail. The daemon or adapter handles emitting
probes, nonce tracking and authentication. `PathEvidence` is a trusted
result bound to the peer's identity, path, installation, epoch, revision and
original local send time. It requires a bidirectional authenticated response.
A relay result also requires the pair's live registration on that relay and
the listener tuple among the relay peer's planned endpoint candidates.
Packet observations alone cannot authorize an endpoint.

The selector keeps a fresh direct path, otherwise chooses another fresh
direct path or its most recent reachable relay. Call `refresh_path` on a
probe or expiry tick even when no response arrives. Switches obey the
hold-down, so an unavailable path can remain selected briefly. Removal,
rotation or loss of authorization still clears that path immediately.
Evidence for unchanged identities, listener candidates and relay permissions
can survive a revision change within its original freshness window. New
evidence must bind to the current revision.

## Opaque UDP relay

One relay controller serves a mesh instance for its lifetime. Each
registration names the local relay node, exact scope and peer revision, two
enforced relay-enabled identities (including their current keys), the
listener and both observed source tuples in canonical peer order. The
trusted `RelayAuthority` must authenticate the control plane, authorize
those exact values and confirm recent UDP return routability from that
listener to both peer tuples. A TLS source address, an unsolicited UDP
packet or a claimed address is insufficient. Obtaining the proofs and
assigning listeners are the daemon's responsibility. The authority must reject
relay listeners as peer destinations, including listeners on other relays and
any aliases. This relay rejects its own interface and listener tuples as
destinations, and refuses a new listener that would turn an existing peer
endpoint into a relay destination. The two peers can
send outbound to the listener to establish NAT mappings. A relay accepts one
listener tuple per pair in the active revision and never trusts a peer ID
from UDP payload bytes.

`Relay::forward` takes socket receive metadata and an untruncated UDP
payload. It tests the local gate, registration expiry, source binding and
quotas, and hands the adapter at most one unchanged payload. The adapter
sends it from the registered listener directly to the other tuple, outside
its own tunnel. A datagram from an unverified tuple generates no response
and no forwarding. A spoofed datagram that matches a verified tuple can be
forwarded once and is charged to that tuple. WireGuard at the endpoints
authenticates and decrypts the datagrams.

`Mesh::receive_relay` returns a `RelayReceipt`: the listener, the source,
the payload's length in the caller's buffer, and the adapter's admission
generation (`Adapter::admission`) at the read. Only the mesh makes one, and
`Relay::forward` consumes it. The generation moves on every close and every
fresh admission and never on an in-place renewal, so a payload held across
`set_gate(None)`, a fresh grant, `apply` or `uninstall` is refused by one
comparison, even when the new grant admits
(`a_relay_receipt_is_refused_once_its_admission_has_ended`). Input still
queued in a listener when a fresh admission opens is the adapter's: the macOS
adapter discards it in the admission's fence
(`fresh_admission_discards_queued_relay_input`). On Linux the generation
moves with every close of the kernel gate, and the namespace fixture checks
that it moves exactly when the kernel gate generation does.

Renewal or rebinding within a revision requires a higher registration
sequence and fresh authorization. The old egress is revoked before a
replacement becomes active. Explicit authenticated revoke removes the
listener binding, rejects re-registration for that pair at that revision
and requires the adapter to invalidate its pending sends before returning.
Across revisions the relay retains registrations and tombstones only for
identities that have stayed relay-enabled and unchanged through every
accepted transition in the same scope. Removal or rekey invalidates a
registration even if the same identity reappears before the next relay call.
Existing expiry and
sequence limits continue to apply. A revoke for an untracked pair fails at
capacity if the tombstone cannot be recorded. On adapter hand-off the datagram
carries its original registration, current enforced stamp and admission gate.
Native egress rechecks the registration deadline, sequence, current stamp,
peer keys and local gate, including at release from any buffering. A revision
change invalidates pending sends tagged with the old stamp. Receive-side
buffering must also honor the gate.

| Bound | Default or limit |
| --- | --- |
| Peer plan | At most 1,024 peers, 32 overlay addresses and 16 candidate endpoints per peer. Local interface maximum is 32 overlay addresses. |
| Key overlap | One former key per peer, disabled by default, at most 30 seconds from acceptance. |
| Path evidence | 15 seconds from original send, one timestamp per direct candidate and one relay candidate per peer. |
| Path hold-down | 5 seconds between changes within the authorized peer state. |
| Relay registration | 60-second maximum lifetime, one per pair and one pair per listener. Up to 1,024 entries, including expired sequence records and tombstones. |
| Revision journal | One CMR2 record, up to 4 MiB and 1,024 rotation records. |
| UDP payload | 1 to 2,048 bytes. Drop a datagram that was truncated or exceeds the limit. |
| Per-pair quota | 512 packets and 512 KiB per continuous-clock second by default, combined across both directions. |
| Per-source quota | 1,024 packets and 1 MiB per continuous-clock second by default, keyed by source IP across ports and pairs. |
| Quota storage | Up to 1,024 pair buckets and 2,048 IP buckets per second. Buckets survive registration changes within a window. |

Quota windows align to whole seconds and permit up to two windows' quota
around a boundary. Limits and quotas may be reduced or changed when
constructing the relay within the entry caps and the `u32` packet and byte
counters. A zero quota or capacity permits no traffic against that limit.
A full table drops unknown entries. The relay holds no packet queue and charges attempts once they
reach the egress adapter, including a failed egress.

## Authority lane and native acceptance

The authority lane uses independently authenticated TLS and must stay
reachable during fencing, including for a node that can only dial out or
has to reach the authority through a relay. This crate neither admits
authority-lane packets to an expired data gate nor provides a TLS service or
control-plane relay. A revoked WireGuard key cannot send overlay or opaque
relay traffic. Independently authenticated rejoin and heartbeat are the
returning node's only authority-lane permissions until enrolled again. The
TLS lane owns that restriction, proof of identity, lease validation and
admission to that separate traffic path.

The daemon's node-scoped mesh admission is the project's reading of D10 and
the network fence. A linearizable read must establish an active matching
incarnation, its published WireGuard identity and the complete peer set.
The control node replies on the existing authenticated enrolment TLS lane
and echoes the recipient's one-use challenge. A 20-second gate deadline
starts at the worker's local boot-time challenge, including RPC and transport
delay. The gate grants only mesh packet admission. Protected execution,
storage release and dispatch keep their separate committed authority.
A lost quorum gives no new mesh grant. The authority namespace still
allows TLS contact while the data gate is closed.

The host commits only its public WireGuard key and a `wg://` endpoint on
the existing node identity using `RotateNodeIdentity`. The endpoint is
distinct from the TLS enrolment addresses. Local key rotation is
conditional on the previous public key. A voter can relay only the
conditional tagged mesh publication for the authenticated node. The
domain transaction preserves its other endpoints and certificate identity.
Plans project the active nodes
from one read and use its committed revision. Repeated reads of unchanged
peers can renew an already verified local stamp, but the worker needs a
fresh challenge and cannot extend an earlier response. A restarted worker
needs a higher revision than the journal floor, even if the peers match.
The worker returns its durable read-back watermark on its next control
request. The control node keeps the latest reported watermark in memory for deduplicating
its diagnostic log. The report is neither persisted by control nor included in
control status, and gives no authority to another
node. Membership and existing store formats did not change.

The direct-path fixture stages only exact committed candidates for probes.
It sends a one-use nonce on a socket bound to the WireGuard interface and
checks the decrypted response, peer address, native endpoint and plan
revision before reporting a selected path. Workload delivery must require
that reported proof before attaching traffic to a path. Automatic discovery
and relay rendezvous are separate from this directly reachable topology.

Portable tests exercise revision, identity, path and gate decisions and an
in-memory wire. The required `core/mesh-control` matrix in `core.yaml` runs
the mesh crate's unit tests and seeded integration tests on Ubuntu 24.04,
macOS 15 and Windows Server 2025 on every pull request. Adapters and real
machines must establish all of the following before claiming native enforcement.

- Complete replacement and read-back over netlink on Linux and the eventual
  WireGuard implementation on macOS, with session and route revocation
  observed on both ends.
- Receive-only grace with a fresh old-key session and a hard expiry, even if a
  native WireGuard implementation needs separate keys, interfaces or
  routing rules to enforce it.
- Gate placement and fail-closed behavior with daemon or adapter failure,
  including actual sleep, interface restarts, relay and ingress sockets,
  kernel/NIC queues and gate renewal after wake.
- Direct, asymmetric and relayed reachability under real NATs and firewalls.
  Verify outbound rendezvous, endpoint verification, listener binding, opaque
  UDP forwarding, queue revocation and no amplification on the physical link.
- Full trials 3, 5 and 9 with the lease, authority lane and VM supervisor
  wired together, and journal durability on the supported filesystems.

## macOS WireGuard dependency

The supported macOS mesh target is Apple silicon. The locked
`curve25519-dalek` 4.1.3 builds the affected AVX-512 backend only for x86-64
SIMD builds on nightly, and selects it at runtime only on CPUs with
AVX-512 IFMA and VL. Apple silicon cannot compile that backend. Backend
selection depends on the target and compiler configuration, so a Cargo
feature graph alone cannot enforce this restriction. Re-examine the
adapter's supported targets and the advisory before adding x86-64 macOS.

## macOS overlay route guard

Before starting the adapter, the network administrator provisions an unscoped,
nonexpiring static reject or blackhole route on `lo0` for each dedicated overlay
prefix. Provisioning must exclude unrelated more-specific routes into those
prefixes. The adapter verifies the guard before adding owned utun host routes
and during grant read-back. At configure, install, every grant and every
read-back it also dumps the routing table for each prefix's address family and
refuses any route that could carry a packet for an overlay address past the
guard:

- An unscoped route inside a prefix (equal or more specific). A less specific
  unscoped route, such as the underlay default, loses to the guard by longest
  match.
- An interface-scoped route on any interface other than the owned utun that
  overlaps a prefix: inside it, equal to it, or covering it. A socket bound to
  that interface (`IP_BOUND_IF`, or a source address on it) searches its
  scope first, and XNU keeps a scoped net route over a more specific unscoped
  one, so a scoped `/16` on `en0` would carry overlay traffic past a `/24`
  guard.

It allows the guard itself, reject and blackhole routes (scoped or not), and
exactly the routes the adapter and XNU install for the owned utun: a direct
host route on the owned utun to an owned peer address or to a local address
(the point-to-point destination route), and a direct host route on `lo0` to a
local address. A route that outlived the daemon would otherwise carry
plaintext. A refused check closes the gate.

Scoped default routes are tolerated by the scan, because they are ordinary:
macOS keeps one per active interface with a router. So is the host route XNU
clones from one for a socket bound to that interface: a route with
`RTF_HOST`, `RTF_IFSCOPE` and `RTF_WASCLONED` and none of `RTF_STATIC`,
`RTF_DYNAMIC` or `RTF_LLINFO`. The hosted runner showed such a clone
(flags `0x45020005`: up, host, cloned, scoped, global) inside the prefix after
a bound send, beside the planted host route (`0x805`) and the scoped `/16`
(`0x01010801`), which both carry `RTF_STATIC` and are refused. The scoped
parent of a clone is still judged on its own, and the route monitor ignores a
clone's messages for the same reason
(`a_kernel_clone_for_a_bound_send_is_left_to_the_packet_filter`).

**Routes alone do not keep plaintext off the underlay.** On the hosted kernel
a socket bound to a foreign interface with a scoped default reaches overlay
addresses whatever the route table holds: XNU keeps the unscoped result of a
scoped lookup only when it passes the interface check. Route changes after a
scan cannot all be seen either: a cloned route need not emit `RTM_RESOLVE`,
and a host entry can lose `RTF_REJECT`. The packet filter below is what stops
those packets. The scan and the monitor still refuse what they can see, so a
shadowing route closes the gate and shows in read-back.

Between full scans the adapter listens on a `PF_ROUTE` socket. Every message
type that can alter forwarding for a prefix counts as a change, whatever the
route is and whoever made it (the guard and the adapter's own routes
included): `RTM_ADD`, `RTM_CHANGE`, `RTM_DELETE`, `RTM_REDIRECT`,
`RTM_LOSING`, `RTM_RESOLVE`, `RTM_OLDADD` and `RTM_OLDDEL` for a route inside
a prefix or a scoped route covering one, and `RTM_NEWADDR` or `RTM_DELADDR`
for an interface address inside a prefix. `RTM_IFINFO` and `RTM_IFINFO2`
count when the owned utun is no longer up and running (`IFF_UP` and
`IFF_RUNNING`); every grant's read-back also requires both flags. Lookups and
their replies (`RTM_GET` and its variants), misses, metric locks, other
interfaces' state and multicast membership do not change which route a mesh
packet takes and are ignored. An unknown type, a message that does not parse, a read error, or a
queue that does not empty counts as a change.

A change bumps the adapter's route generation before the monitor's lock is
released, and a grant admits only under the generation its full scan was
taken at. The driver reads the monitor before each batch and a grant before
its scan. A relay send on a caller's thread holds the monitor lock from
reading the queued messages through its admission check and its send
syscall, so a change any thread reads is ordered wholly before the check,
which then refuses, or wholly after the send
(`a_route_change_read_during_a_relay_send_is_ordered_after_it`). The gate stays closed until a
grant passes a full scan again; the grant reads the messages already queued
before its scan, so its own installs do not close it. The monitor cannot see:

- changes while no driver runs and no grant or relay send reads it; the next
  grant's full scan covers what was missed;
- messages XNU drops from a full socket buffer without reporting an error;
- anything that is not a route message, such as NECP and content filter
  policy, or an interface address change except through the routes it
  creates. Packet filter changes are the filter watcher's (below).

Closing the gate stops the adapter's own traffic within one driver wakeup. It
cannot stop a plaintext packet that an application sends over a shadowing
route, because the kernel forwards that packet without the adapter. The
monitor bounds how long the overlay keeps working over a changed table; the
packet filter is what drops such a packet, and the guard keeps overlay
destinations off the underlay default route. The guard belongs to the installation and remains
in the kernel when a daemon exits, crashes or uninstalls its utun. Remove it
only during clean installation teardown, after withdrawing overlay workloads
and removing all owned utun routes. Without the guard, an overlay destination
could fall through to the underlay default route after daemon death.

The guard protects routing after process death. It does not enforce the lease
deadline in the kernel. macOS reports `deadline_in_kernel: false` and checks
deadlines in userspace at release. The hosted SIGKILL fixture verifies both
the persistent prefix and the route selected for a formerly permitted address
before it restarts the daemon.
[RustSec advisory](https://rustsec.org/advisories/RUSTSEC-2026-0620.html)

## macOS packet filter

The kernel packet filter (pf) enforces overlay isolation on the egress path.
The stock main ruleset ends with `anchor "com.apple/*" all`, which evaluates
every anchor directly under `com.apple` in name order, and a `quick` match
ends evaluation. Canaveral uses two of those anchors, so the main ruleset is
not changed:

- `com.apple/001.canaveral`, the block anchor, laid down by installation
  provisioning from its rules file (`MacosConfig::provisioning`). The
  adapter changes it only to load that file's rules again after drift, and
  only while the file still holds the rules the adapter was configured with
  (below). Per prefix it holds:

  ```text
  block drop quick inet from any to 198.18.221.0/24
  block drop quick inet from 198.18.221.0/24 to any
  ```

- `com.apple/000.canaveral.<node id>`, the pass anchor, owned by one adapter
  and evaluated first. Per local overlay address it holds the two `lo0` rules
  from configure on, and the two utun rules only while a grant is open:

  ```text
  pass quick on lo0 inet from any to 198.18.221.1 no state
  pass quick on lo0 inet from 198.18.221.1 to any no state
  pass out quick on utun5 inet from 198.18.221.1 to 198.18.221.0/24 no state
  pass in quick on utun5 inet from 198.18.221.0/24 to 198.18.221.1 no state
  ```

IPv6 prefixes get the same rules with `inet6`. Every other packet to or from a
prefix is dropped in both directions on every interface, whatever route it
took: a socket bound to another interface, a scoped default, a planted host
route or a scoped `/16`. Pass rules keep no state, so a withdrawn rule stops
the next packet.

**Ownership.** The pass anchor is system-wide, so the runtime directory's
owner lock cannot guard it: a second opener with another runtime directory
would hold a different lock. Open therefore also takes a system-wide lock on
the anchor, `/var/run/canaveral-mesh/000.canaveral.<node id>.lock` (the
directory is created with mode 0700 and checked like the runtime directory),
and refuses with `WouldBlock`, touching nothing in pf, while anyone else
holds it: another live adapter, or a sentinel still emptying the anchor for
a run that ended. Beside the lock lies the owner record (`.owner`):
installation, node and boot ID. Configure writes it before this owner first
loads rules into the anchor; uninstall and drop remove it once they have
emptied the anchor, and open removes a stale one once it has emptied and
verified the anchor, so a record exists only while the anchor may hold this
owner's rules (`a_clean_teardown_removes_the_owner_record`). Open flushes
rules it finds in the anchor only when the record names this installation,
node and boot; a missing, foreign or older record with rules in the anchor
is refused as `Unowned`, never flushed
(`startup_refuses_rather_than_flushes_rules_without_ownership_evidence`,
`a_second_opener_with_another_runtime_directory_cannot_flush_live_rules`).
This is the evidence rule the Linux adapter applies to its creation nonce.
The record says who last loaded the anchor through the adapter. It cannot
attest to what root changed in the anchor afterwards: open flushes such
rules on a matching record along with the owner's own.

**Sentinel.** Pass rules name the utun, and XNU reuses a utun name once its
last descriptor closes. Right after configure opens the utun, before any
pass can name it, the adapter starts a sentinel: `/bin/sh` running a fixed
script, in its own process group, holding a copy of the utun descriptor and
of the anchor lock, with its input on a pipe from the adapter and nothing
else inherited. Uninstall and drop clear the pass anchor first and then
release the sentinel, which ends without touching pf. If the adapter's
process ends any other way (SIGKILL, a crash, or a clear that failed at
drop), the sentinel's input reaches end of file: it ignores hang-up,
interrupt and termination, flushes the anchor and retries every second until
pfctl reads it back absent or empty with a zero exit, and only then exits.
Until then the utun name and the anchor lock stay held, so no other owner can
take the name while a pass names it, and no new opener can take the anchor
(`an_abandoned_sentinel_empties_the_anchor_before_it_lets_go`,
`the_sentinel_is_released_only_after_the_pass_anchor_is_clear`). Each of
its pfctl runs is bounded like the adapter's own: a timer kills a run after
2 s, and returned failures are retried. pfctl, the timer and
`sleep` get none of the held descriptors, so no child outlives the sentinel
holding the utun or the lock
(`a_sentinel_kills_a_pfctl_run_past_its_bound_and_retries`). A pfctl that
does not end even on SIGKILL keeps the sentinel waiting, and with it the
name and the lock: that is fail-closed, and a restart is refused with
`WouldBlock` until it ends.

The watcher polls the sentinel and a grant checks it before loading passes
and again before admitting. When either observes its exit, it advances the
enforcement epoch and reports `sentinel_lost`. Admission stays closed until
uninstall and configure start a new sentinel. The watcher attempts to withdraw
utun passes before doing any further verification or repair. It retries
returned failures and reports them as `withdrawal_failed` until it confirms
withdrawal or clears the anchor. An unreaped pfctl can stall the attempt.
At drop, if clearing fails, the adapter tries to start and abandon a
replacement sentinel when the original has exited.

**Ordering.** Open takes the owner lock and the anchor lock, empties this
node's pass anchor on the evidence above and requires the provisioned state.
Configure takes a pf enable reference (`pfctl -E`), loads the `lo0` rules and
reads everything back before it creates the utun, so the block is in force
before the utun exists, and starts the sentinel before anything else is done
with the utun. A grant loads the utun rules and reads them back before it
checks routes, and admits only if no withdrawal, failed check, restart
or supervision lapse changed the enforcement epoch
(`a_grant_admits_only_at_the_filter_epoch_it_was_verified_at`). Every send
syscall, overlay or relay, checks the epoch immediately before it: a refused
verification moves the epoch before the grant is revoked, so a relay send in
that gap is refused too
(`a_relay_send_refuses_between_a_failed_verification_and_the_revoke`).
Closing the gate invalidates admission before attempting to withdraw the
utun rules. A child loading utun passes holds the sentinel's input pipe open
until it exits. If the adapter dies mid-load, the sentinel waits for that
child before it starts cleanup.
Uninstall empties the pass anchor before the utun goes; if that fails, the
utun and the sentinel are kept, so the name cannot reach another owner while a
pass names it. It then releases the sentinel and its enable reference
(`pfctl -X`). Drop does the same; if the clear fails there, it abandons the
sentinel, which keeps the utun until it has emptied the anchor. The deadline
is still enforced in userspace at release: a utun pass that outlives a lapsed
deadline lets packets reach only the adapter, which drops them, and the
watcher attempts withdrawal on its next pass.

**Read-back and drift.** Configure, every grant and every read-back check, in
five pfctl runs: pf is enabled; the main ruleset reaches `anchor
"com.apple/*" all` with nothing before it but scrub, `scrub-anchor`,
`dummynet-anchor`, block rules and pass rules without `quick`; no anchor
under `com.apple` other than this adapter's own pass anchor sorts before the
block anchor; the block anchor holds exactly the provisioned rules; and the
pass anchor holds exactly what the adapter loaded. Exactly means the same rules,
each the same number of times, in any order: pfctl's default optimizer
reorders a load (hosted macOS 15 printed the dual-stack utun passes grouped
by interface and direction), and every rule in one of these anchors is a
quick rule of the same action, so order cannot change what it decides. Any
added, missing, changed or repeated rule is drift. Before any of that, each
check reads the provisioning file through a nonblocking, no-follow open and
validates the opened descriptor before reading. It checks the file again
after reading back the anchors. A missing, untrusted or different file
refuses as `Superseded`. The watcher polls about once per second after a
completed pass, with an early wake on revocation. A pfctl that reaches 2 s
is sent SIGKILL. A stuck reap can block that worker indefinitely, so neither
polling nor kernel repair has a fixed completion time.

**Earlier foreign anchors.** Any anchor that `pfctl -a com.apple -s Anchors`
lists before the block anchor, other than this adapter's own pass anchor
matched by its exact name, refuses as `EarlierAnchor`, whatever its rules
read back as. A name that only starts like a pass anchor, such as
`000.canaveral.vendor`, refuses too, and so does another node's pass
anchor: verification reads back only the adapter's own pass anchor, so
any other one could hold a rule that passes overlay traffic
(`a_sibling_named_like_a_pass_anchor_refuses`). The check does not read
that anchor's filter rules, because an empty listing does not show that it
passes nothing. A flow it passed on a non-mesh interface leaves a pf state
that outlives a flush of its rules, and pf accepts packets on a state before
it evaluates the block anchor's `quick` rules. A translation rule with a
pass action (`nat pass`, `rdr pass`) does not appear in the filter-rule
listing at all. Flushing the anchor does not clear the refusal either: pf
keeps a flushed anchor and still lists it (seen on hosted macOS 15). While it
is listed, open refuses, every grant is refused and the watcher reports
degraded isolation; the adapter never changes or removes another owner's
anchor. To restore admission, an operator stops whatever loads the anchor
(or has it load its rules under a name that sorts after
`com.apple/001.canaveral`) and then restarts the host. pf keeps anchors and
states only in kernel memory, so the restart removes the listed anchor and
any state it created; nothing short of that is a supported way to clear the
refusal.

**Several nodes on one host: production and fixture.** In production one
node runs per host, and its adapter exempts exactly its own pass anchor, so
a second node's pass anchor on the same host refuses like any other earlier
anchor. The hosted fixture runs several nodes on one runner (the two wire
nodes and the pfctl survey's), and pf keeps listing a pass anchor after it
is flushed, so each fixture adapter also exempts those other fixture nodes'
pass anchors, by exact name. That list (`MacosConfig::fixture_peers`, applied
by `PacketFilter::with_fixture_peers`) exists only in the fixture build,
`cargo test` with the `macos-wire-tests` feature: neither the field nor the
method is compiled into the library otherwise, so no production
configuration can name a peer. Every other listed anchor that sorts first
still refuses in the fixture, which `macos_foreign_anchor_fixture` shows
with a pass rule in its foreign anchor, then a block rule, then the anchor
flushed: each ends in exactly `EarlierAnchor` and a refused grant.

**Watcher heartbeat.** A passing check credits the time it started, using
the continuous clock that counts sleep. The watcher publishes that proof
and tests the previous heartbeat's age together under the same short lock.
Each admission check and grant commit also checks expiry under that lock.
Once the heartbeat reaches 5 s, the next reader or publisher advances the
enforcement epoch. A check that straddled expiry cannot publish a fresh
heartbeat for an old grant. A subsequent full, timely check in the new
epoch restores supervision, and a grant needs its own full verification
before committing. A datagram already past its release check can still
leave. The deadline covers the adapter's admission, while pf continues to
apply whatever rules the kernel has at the time.

**Repair.** A refusal advances the epoch before any repair runs. A grant
issued under an older epoch cannot send or renew in place. The watcher
tries to restore pf's enable reference, the block anchor, or its own
`lo0` passes where applicable, then reads them back. A successful repair
does not reinstate a grant. A failed check is visible while repair runs,
and a refusal that persists keeps admission closed for that epoch.

Block repair and enable take the host-wide installer lock without waiting
and re-read the provisioning file under that lock before writing. A
superseded adapter leaves the block anchor and pf enable state alone. It
can still withdraw passes from its own anchor. If a writer bypasses the
lock, a competing load can overwrite that writer's anchor even if a later
check reports supersession. Open also requires the file to hold the
adapter's configured prefixes.

### Supervision

Every component that isolation depends on, and what happens to admission
and to the kernel rules when it ends, hangs or is wrong.

| Component | Ends | Hangs | Wrong | Proof |
| --- | --- | --- | --- | --- |
| Adapter process | A live sentinel waits for any utun pass writer to exit, then clears and checks the anchor before releasing its descriptors | The adapter still owns the utun. In-flight releases and pf operations may finish | Trusted component | `a_pass_writer_postpones_sentinel_cleanup_until_it_exits`; fixtures `killed-pass-cleared`, `killed-name-reuse-dropped` |
| Packet driver thread | Error or panic closes admission and relay release | A stalled batch can delay a grant. One datagram per checked send in flight may leave | Trusted component | `packet_driver_panic_closes_admission_and_relay_release` |
| Watcher thread | Panic permanently closes admission for this adapter and reports `watcher_lost`. The worker stays alive to retry withdrawal | A 5 s old heartbeat refuses admission, including grant commits. Status remains available without the worker | Trusted component | `a_watcher_that_ends_closes_admission_and_is_reported`, `a_pause_before_heartbeat_publication_cannot_revive_an_old_grant`, `a_grant_cannot_commit_after_its_watch_epoch_expires` |
| Adapter pfctl run | A nonzero exit is a refusal | SIGKILL is sent at 2 s. A stuck reap can stall the operation indefinitely. Status and heartbeat expiry do not wait for it | Strict parsing refuses unrecognized output | `every_drift_refuses_and_moves_the_epoch`, `pfctl_runs_are_bounded_and_get_a_fixed_environment`, `status_remains_available_during_a_stuck_pfctl` |
| Sentinel process | Once observed by a watch pass or grant, its exit closes admission until reconfigure. Withdrawal is attempted and retried, with returned failures reported | Cleanup keeps the name and owner lock if a pfctl child never exits. A new open is refused | Trusted component | `the_sentinel_ending_first_closes_admission_and_withdraws_the_utun_passes`, `failed_withdrawal_after_sentinel_loss_is_reported_and_retried_first`, `a_sentinel_kills_a_pfctl_run_past_its_bound_and_retries` |
| Provisioning file | Missing is `Superseded`. The adapter leaves the block anchor and enable state alone | FIFO opens do not wait for a writer. Filesystem I/O can still stall the worker | A changed or untrusted file refuses. Repair re-reads under the installer lock | `provisioning_rejects_a_fifo_without_waiting_for_a_writer`, `the_provisioned_rules_file_is_trusted_only_as_the_service_wrote_it`, `installer_completing_before_the_repair_lock_keeps_its_anchor` |
| Owner record | Missing at open with rules in the anchor refuses as `Unowned` | A stalled open admits nothing | Foreign or older records are treated as missing. A matching record cannot attest to later edits by root | `startup_refuses_rather_than_flushes_rules_without_ownership_evidence` |

### Failure states

The guard route on `lo0` persists in these cases. Each row describes the
named failure with otherwise verified surroundings. "Closed" in the admission
column means the adapter refuses release checks, subject to the in-flight
datagram limit. Kernel rules and traffic outside the adapter can remain
uncertain after admission closes. The next watch pass normally starts one
second after the previous one finishes. A stalled worker can delay detection
and cleanup indefinitely.

| Failure | pf anchors | utun and routes | Admission | What can pass | Verdict | Proof |
| --- | --- | --- | --- | --- | --- | --- |
| Block anchor flushed or drifted | Missing or wrong until the watcher reloads it from the provisioning file | Kept | Closed when detected or the heartbeat expires | Plaintext to or from a prefix on another interface until the block anchor is restored. The window can be unbounded | Uncertain for that window, then fail-closed; counted in `restored`, or reported as `degraded` while the repair fails | `the_watcher_reloads_the_deny_rules_first_and_reports_what_it_cannot`; fixture `block-restored`, `flushed-block-restored` |
| pf disabled (`pfctl -d` or every reference released) | Loaded but not enforced until the adapter enables pf | Kept | As above | As above, until pf is enabled | As above | Same unit test; fixture `pf-reenabled` |
| Pass anchor drifted | Reloaded with the `lo0` passes | Kept | Closed at the next check | A widened pass admits plaintext into or out of a prefix, wherever it allows, until the next check sees it | Uncertain until the check, then fail-closed | Same unit test; fixture `extra-pass-rule` |
| Hook detached, earlier rule or anchor, pfctl failing or hung | Not repairable by the adapter | Kept | Closed until a check passes | Plaintext on another interface, wherever the remaining rules allow it, until someone repairs it | Uncertain, unbounded, reported as `degraded` | Same unit test; fixture `earlier-anchor-pass-rule`, `earlier-anchor-block-rule`, `earlier-anchor-flushed-refused`, `anchor-detached` |
| Reprovisioned while running: the provisioning file changed, is missing or is untrusted | The block anchor and enable state are left to provisioning. The adapter may withdraw its own passes | Kept | Closed for the old epoch. A new grant requires matching provisioning and a fresh check | What the new provisioning allows | Fail-closed for this adapter, reported as `degraded` (`Superseded`) | `a_superseded_adapter_rewrites_nothing_and_reports_it`, `the_provisioned_rules_file_is_trusted_only_as_the_service_wrote_it`; fixture `block-superseded-kept` |
| Clear fails at uninstall | Pass anchor may still name the utun | Utun, routes and sentinel kept; error returned | Closed | Nothing: the name is still owned | Fail-closed | `uninstall_keeps_the_utun_while_the_pass_anchor_cannot_be_withdrawn` |
| Clear fails at drop | As above | The sentinel keeps the utun and the anchor lock and retries the flush; if it had ended, a fresh one is abandoned in its place | Gone with the adapter | Nothing, provided a sentinel runs and the block anchor and hook are intact. If no sentinel can be started, the name is released while a pass names it | Fail-closed with a live sentinel; otherwise uncertain until the next open | `the_sentinel_is_released_only_after_the_pass_anchor_is_clear`, `an_abandoned_sentinel_empties_the_anchor_before_it_lets_go`, `drop_abandons_a_fresh_sentinel_when_the_first_ended_and_the_clear_fails` |
| SIGKILL or crash of the adapter | Flushed by a live sentinel after any pending utun pass writer exits | Utun held by the sentinel until then; host routes go with it | Gone | Nothing passes a later owner of the name, provided the sentinel is alive and the block anchor and hook are intact | Fail-closed with a live sentinel and intact surrounding rules | Sentinel unit tests; fixture `killed-pass-cleared`, `killed-name-reuse-dropped`, `killed-node-dropped` |
| Sentinel ends first, adapter alive | Withdrawal attempted before verification and retried on returned failure | Kept by the adapter | Refused from the next check or grant until uninstall and configure; `sentinel_lost` | The adapter holds the utun. If it dies before confirmed cleanup, the name may be reused while a stale pass names it | Admission closes once seen. The stale-pass risk lasts until confirmed cleanup | `the_sentinel_ending_first_closes_admission_and_withdraws_the_utun_passes`, `a_sentinel_that_was_killed_reads_as_ended` |
| SIGKILL of the adapter and its sentinel | Stale passes name a released utun | Gone | Gone | Packets from the node's addresses into a prefix on a new owner of that name, until the next open | Uncertain | Native only: not covered, needs a deliberate sentinel kill on a native host |
| Sentinel cleanup stuck: pf refuses the flush, or a pfctl run does not end even on SIGKILL | Passes stay | Utun and anchor lock held by the sentinel, which retries returned failures after one second | Gone; a restart is refused with `WouldBlock` until the flush succeeds | Nothing: the name is held | Fail-closed, unbounded; reported by the refused open | `a_sentinel_kills_a_pfctl_run_past_its_bound_and_retries`, `an_abandoned_sentinel_empties_the_anchor_before_it_lets_go`; a pfctl that survives SIGKILL is native only |
| Watcher thread panics | The worker retries withdrawal and stops verification and repair | Kept | Closed for the rest of the adapter's life; `watcher_lost` | What any later drift allows, until the adapter restarts | Fail-closed for the adapter, reported; uncertain after any later drift | `a_watcher_that_ends_closes_admission_and_is_reported` |
| Watcher hangs or stalls (pfctl, a kill that cannot reap, suspend) | Not checked or repaired meanwhile. The resumed watcher attempts withdrawal before a recovery check | Kept | Closed once the heartbeat is 5 s old. `watcher_stalled` persists until a timely verification in the new epoch | What any drift during the stall allows | Fail-closed for the adapter, reported; uncertain if pf drifts meanwhile | `a_stalled_watcher_closes_admission_and_revokes_when_it_resumes` |
| Restart, same runtime directory | Flushed at open on the owner record | New utun | Closed until a grant. The open is refused with `WouldBlock` while the old sentinel still holds the anchor lock | Nothing | Fail-closed | `open_requires_the_provisioned_packet_filter_and_clears_a_stale_pass`, `a_second_opener_with_another_runtime_directory_cannot_flush_live_rules`; fixture `restart-fenced` |
| Restart with another runtime directory while the first owner or its sentinel lives | Untouched | Untouched | The new open is refused | What the live owner admits | Fail-closed | `a_second_opener_with_another_runtime_directory_cannot_flush_live_rules` |
| Open finds rules without matching owner record | Untouched | None opened | The open is refused (`Unowned`) | What those rules' owner admits | Fail-closed for this adapter | `startup_refuses_rather_than_flushes_rules_without_ownership_evidence` |
| Relay send between a refused check and the revoke | Unchanged | Unchanged | Refused by the moved epoch, except a send already past its admission check (the release guarantee: one datagram per send in flight) | That datagram, encrypted | Fail-closed | `a_relay_send_refuses_between_a_failed_verification_and_the_revoke` |

**Running pfctl.** The adapter starts `/sbin/pfctl` by absolute path with
`posix_spawn`, an explicit argument vector, no shell, the environment
`PATH=/usr/bin:/bin:/usr/sbin:/sbin` and `LC_ALL=C`, the working directory
`/`, and rules on standard input. `POSIX_SPAWN_CLOEXEC_DEFAULT` lets the child inherit its three pipes plus
one explicitly retained descriptor for a block update or utun pass load.
That descriptor is the installer lock or the sentinel cleanup pipe,
respectively. It stays open until the child exits even if the adapter dies. Output is capped at 64 KiB and must be UTF-8. It is parsed
strictly: any line the parser does not recognise refuses. The expected
output is pinned by recordings from the hosted runner (macOS 15); the fixtures
print every pfctl run as `PFCTL_RECORD` lines with the macOS version, so a
changed format fails the job. No raw `/dev/pf` ioctls are used.

macOS 15 reports an anchor that does not exist with a zero exit, no output
and `pfctl: DIOCGETRULES: Invalid argument` after the ALTQ notice. Only that
exact shape, for the one anchor asked for, reads as absent; any other
diagnostic line is still unrecognised. Absence is accepted only where nothing
is expected: the pass anchor before anything is loaded or after it is
flushed. A block anchor that is absent or empty is `NotProvisioned`, and a
pass anchor that is absent while rules are loaded is `PassDrift`. Every `-f` load prints a
fixed three-line notice about flushing main-ruleset rules; a load is accepted
with that notice only whole and in order beside a zero exit. Read-back compares
text with what was loaded, which pf renders unchanged (pinned by hosted
captures for IPv4 and IPv6). pfctl's default optimizer drops a rule that is a
subset of an earlier `quick` rule; none of the adapter's rules is, since each
names its own interface and direction, and any rewrite would fail the
comparison and close the gate.

**Enable references.** `pfctl -E` returns a token that keeps pf enabled until
it is released. XNU drops no token when a process exits, and `pfctl -d`
invalidates every token at once, after which a value can be handed out
again. So the adapter releases only the token it took, and forgets it, never
releasing it, once it has seen pf disabled. A killed adapter leaks its
reference, which leaves pf enabled.

**Installer requirement.** Not built yet. Installation provisioning must:

- write the block rules for the configured prefixes (`block_rules`, as above),
  exactly, one per line, to a root-owned file with mode 0644 at the path the
  daemon passes as `MacosConfig::provisioning`, replacing it atomically;
- take an exclusive BSD `flock(2)` on
  `/var/run/canaveral-mesh/block.lock` before publishing provisioning or
  changing the block anchor. Use a regular root-owned lock file (0600) in
  the root-owned 0700 directory. Keep the same inode while anyone might
  hold it. Hold the lock through atomic file replacement, rule load and
  read-back. If a writer uses a child process, that child must retain the
  lock until it exits;
- run a root launchd daemon at boot (`RunAtLoad`) that takes the same lock,
  runs `/sbin/pfctl -E` and loads
  `/sbin/pfctl -a com.apple/001.canaveral -f <that file>`, next to the route
  guard provisioning. Reprovisioning uses the same lock and order;
- leave `/etc/pf.conf` alone: the stock `anchor "com.apple/*"` reaches the
  anchor.

Open verifies the rules and provisioning file and returns a typed refusal:
`Superseded` (the file does not hold the adapter's prefixes, is missing or is
untrusted), `Disabled`, `NotReached` (no hook), `EarlierRule`,
`EarlierAnchor`, `NotProvisioned` (no block anchor), `BlockDrift` or
`Unavailable` (pfctl failed or printed something unrecognised).

**Operator status.** `MacosAdapter::packet_filter` reads a snapshot without
waiting for pfctl, provisioning I/O or the devices lock. It reports whether
utun passes may remain and the adapter's recorded enable reference, along
with the last completed check, repair count, degraded reason,
`withdrawal_failed`, `sentinel_lost`, `watcher_lost` and `watcher_stalled`.
The snapshot records completed observations and known supervision failures.

**Not guaranteed:**

- Kernel isolation before boot provisioning finishes, or between drift
  and repair. Pass drift may admit what the altered rules permit.
  Withdrawals and repairs may be delayed indefinitely by a stuck child,
  filesystem I/O, an unavailable installer lock or an external writer.
- Order between repair and an installer that bypasses or replaces the
  lock. Detection of supersession cannot undo a stale load.
- Third-party VPNs and network extensions. A content filter, transparent
  proxy or packet tunnel provider can see or divert packets outside pf's
  interface hooks; a VPN's own pf anchor sorted before the block anchor is
  refused at check time, but its network extension is not inspected.
- `nat pass` and `rdr pass` rules in any anchor, which skip filter rules for
  the packets they translate; the adapter does not check translation rules.
- A pf.conf managed by MDM or an administrator. An earlier `quick` pass or a
  missing hook is refused and closes the gate; the adapter does not repair
  it.
- Apple changing the stock anchors. A missing hook is refused; a change in how
  children of `com.apple` are ordered would not be seen, so each macOS image
  must pass the hosted fixture.
- pf states created before the block anchor was loaded keep passing their
  flow until they expire, since pf checks states before rules.
- A sentinel killed with SIGKILL before it has emptied the anchor, for
  example by a signal to its process group sent after it started, or by root
  killing it directly, once the adapter is gone too. The utun name can then be
  released with the pass still naming it: if another process takes that name
  before the next open, packets from the node's overlay addresses into the
  prefix pass on it. The block anchor itself stays (`killed-node-dropped`),
  and the next open of the same installation and node in the same boot
  empties the anchor. While the adapter lives it notices the sentinel's end
  at a subsequent check or grant and attempts withdrawal. If the adapter
  dies before cleanup is confirmed, the same stale-pass risk applies.
- A sentinel cleanup that never completes, because pf refuses the flush or a
  pfctl run survives SIGKILL, holds the utun and the anchor lock with no
  bound. A subsequent open reports the lock contention until the sentinel
  releases the name.
- Root can change pf at will. A successful poll checks the rules it reads at
  the time of the poll.

## macOS adapter

The runtime directory holds the owner lock. The adapter opens the directory
once, without following a symbolic link, and refuses to open unless that
descriptor is a directory owned by the service's effective user with mode
0700, as on Linux. It opens the lock and writes its records relative to that
descriptor, so replacing the path afterwards cannot redirect them.

The adapter moves packets in userspace. `Adapter::packet_driver` (reached
through `Mesh::packet_driver`) starts the one thread that reads the utun and
the UDP socket, encrypts, decrypts and releases; nothing else encrypts or sends
overlay traffic. The daemon holds the returned handle for as long as the mesh
runs, and dropping or stopping it ends the thread. Each driver has its own stop
flag, so stopping or dropping an old handle ends only its own thread, never a
driver started after the adapter was configured again. A handle holds nothing but
that flag, the thread's join handle and the adapter's stopper slot, a weak
reference used to wake the thread, so it keeps no descriptor alive. A stopping
handle holds the slot's lock for as long as it holds the shared state, and
drop empties the slot first, so a stop running concurrently with drop cannot
keep the shared state past it
(`a_concurrent_handle_stop_cannot_keep_the_shared_state_past_drop`). Uninstall closes the utun and the UDP
socket before it returns. Dropping the adapter closes the devices and the
relay listeners, stops every driver thread it started and waits until each has
returned and released the shared state, so the route monitor and the wake pipe
are closed when the drop returns, whatever old handles remain. The wait cannot
deadlock: the drop holds no lock while it waits, the thread's sockets are
nonblocking, and the wakeup ends its `poll`. A second driver is
refused while one runs. The thread waits with `poll` on the utun, the UDP socket and a
wake pipe. On each wakeup it moves up to 64 frames from each descriptor, and
every 250 ms it runs the WireGuard timers and resets GotaTun's per-source
handshake counters directly, so a source over the limit of 100 handshakes is
answered again after GotaTun's one-second period whatever the peer state. Inbound
datagrams find their peer through an endpoint index, so per-packet cost does not
grow with the peer count; the timer pass is O(peers) every 250 ms, up to the
1,024-peer limit. `MacosAdapter::drive` runs one such batch without waiting.

Adapter methods and the driver share the devices, the relay sockets and the
admission state under three locks, always taken in that order. The route
monitor's lock sits between the relay and admission locks; only a relay send
holds it while taking another. Closing the
gate takes the devices lock first, so it returns only after any batch in
flight has finished. If a batch returns an error or panics, on the driver
thread or in `drive`, it closes admission and the adapter fails; it then
refuses every grant, every relay send and every new driver until it is
uninstalled and configured again. A poisoned lock fails closed the same way.

A send that fails because a queue is full or the underlay cannot reach the
destination now (`EWOULDBLOCK`, `ENOBUFS`, `EHOSTUNREACH`, `ENETUNREACH`,
`EHOSTDOWN`, `ENETDOWN`) drops that datagram, as a full or broken link would,
and WireGuard retries. Any other send error counts. After 32 consecutive
counted failures with no successful send between them, the batch ends with an
error and the adapter fails closed as above, so a persistent error is reported
and neither spins the driver nor ends it silently. Each send answers one input
or timer, so failed sends cannot loop on their own.

The two output directions, to the network and to the utun, are tracked
separately. After 8 consecutive unavailable-path failures in one direction,
that direction backs off: for 10 ms, doubling after each further failed
attempt up to 1 s, it drops its outputs without a send attempt, and utun input
bound for the network is dropped before it is encrypted. The first successful
send resets that direction only. `MacosAdapter::output_health` reports, per
direction, the consecutive counted and unavailable failures, the current
backoff, when it ends, and how many outputs it has dropped in total, so an
operator can see a path that keeps failing.

**Admission.** Set-gate holds the devices lock, so no batch runs while it
decides. It stages a renewal under the admission lock, then checks the route
generation, enforcement epoch and clock before making it visible. If the old
lease has lapsed, fresh admission clears every WireGuard session and discards
everything queued on the utun, the UDP socket and the relay sockets, in full
passes until one pass reads nothing (at most 4,096 reads, or the grant fails).
The adapter checks the epoch and deadline again before committing. Input
that arrives before its queue's last empty read is discarded.
While the gate is closed the driver keeps reading and discards utun, UDP and
relay input as it arrives, so the backlog a fresh admission meets is what
arrived since the driver's last pass.

**Release guarantee.** `deadline_in_kernel` is false on macOS. The driver checks
admission immediately before each send syscall, for overlay traffic and for
relay datagrams alike. A driver that is not scheduled sends nothing. After a
stall between that check and the syscall, at most one datagram can leave after
the deadline or revocation for each checked send syscall in flight: one on the
driver thread, plus one for each relay send in progress on a caller's thread; receivers that have applied
the revocation reject it. For a node with `deadline_in_kernel: false`, the lease
model's network exclusion rests on the receivers having applied the revocation,
or run out of lease, never on the sender's own deadline. Placement decisions
that need a sender-side bound belong to the control side and must read this
capability.

The utun is created with the mesh MTU (`MESH_MTU`, 1280 bytes, as on Linux).
Configure and every grant read it back and refuse admission if it differs.
Overlay packets longer than the MTU are dropped in both directions, and
datagrams longer than the largest transport message are dropped before
decryption.

Every `apply` closes the gate and rebuilds all peers with fresh sessions, as on
Linux, so a revocation committed anywhere drops every session on every node.
Inbound traffic from a peer that still holds its old session can stay
undeliverable for up to about 15 seconds, until WireGuard's new-handshake timer
on that peer fires. An in-place renewal keeps sessions. Endpoint pinning is
strict: the adapter accepts a datagram only from the endpoint the path selector
installed for that peer, and WireGuard roaming is not used.

The wire format matches Linux. A recorded Linux handshake initiation is replayed
into a `Wire` holding the responder's key, which answers it, and the recorded
transport packet is decrypted independently with the capture's published keys
(see `src/macos/fixtures/README.md`).

The required `macOS mesh wire` job runs three privileged fixtures on a
disposable Apple silicon runner. Each first surveys pfctl: it runs every
output shape the adapter and the fixtures parse (pf as found and enabled,
the main ruleset, the anchor list, absent anchors, IPv4 and IPv6 block and
pass rules loaded, read back and flushed, the reference taken and released),
parses each, prints `PFCTL_SURVEY` per step and goes on after a mismatch,
then restores pf and fails listing every mismatch. Each then provisions pf as the installer would
(an enable reference, the root-owned provisioning file and the block anchor
loaded from it), checks the exact read-back, and
on exit, pass or fail, removes the file, flushes what it loaded, releases its reference,
disables pf only if pf was disabled before it started, and fails unless pf is
as it found it (`PF_RESTORED`). The two-node fixture puts both adapters on one
host and therefore uses interface-scoped routes with an IP gateway; it checks
first-grant and revision fencing, relay release, removal and rotation,
host-route drift, a stopped and killed daemon, restart, and that a foreign
route inside the prefix fails read-back. After the SIGKILL it checks that pf
is still enabled with the block anchor intact and that a send to the killed
node's address is dropped (`killed-node-dropped`), that the killed node's
sentinel emptied its pass anchor before its utun went (`killed-pass-cleared`),
and that a new owner of that same utun name, given the killed node's address,
cannot send into the prefix (`killed-name-reuse-dropped`). Sockets bound to a foreign
utun, one with a foreign source and one with the node's own overlay address,
are dropped over a scoped default (`scoped-default-dropped`, after which
read-back still passes: `scoped-default-tolerated`; hosted macOS refuses the
send from the node's own address itself, with `EADDRNOTAVAIL`). Datagrams
from inside the prefix to the node's address, written into the foreign utun,
do not reach a socket bound to that address (`foreign-ingress-dropped`): only
the node's own utun may pass them in. Sockets on the foreign utun are also
dropped over a scoped `/16`
(`scoped-overlap-dropped`, and read-back refuses it), and over a planted host
route (`planted-route-dropped`). A control datagram to a non-overlay address
over the same route is carried each time, so the capture is shown to see the
route. The packet filter fixture opens a grant, then drifts pf in five ways
and requires the watcher to close the gate each time: an extra pass rule, a
removed block rule, a flushed block anchor, a detached hook, and pf
disabled (run only when pf was disabled before the fixture,
since nothing here disables a filter someone else enabled). After the block
anchor drifts and after pf is disabled it requires the adapter to have loaded
the provisioned rules and enabled pf again (`block-restored`,
`flushed-block-restored`, `pf-reenabled`); after the detached hook it
requires degraded isolation to be reported, and after each repair or
restore a passing watcher check before it grants again. After the stopped node resumes
in the two-node fixture, it likewise renews once the watcher has verified pf
again. It then
reprovisions the host for another prefix set, file and anchor, and requires
the adapter to report itself superseded and to leave the new block anchor
as loaded through two further checks (`block-superseded-kept`), then
restores provisioning and grants again. It then uninstalls, takes the released utun name
again and requires a send from the old node address through it to be dropped
(`stale-pass-dropped`). The foreign anchor fixture runs alone and last in
the job, because pf keeps listing the anchor it loads and every other
fixture's provisioning refuses while it is listed. With a grant open it
loads a pass rule for the prefix into `com.apple/000.early` and requires
the gate to close (`earlier-anchor-pass-rule`). It then replaces that rule
with a block rule (`earlier-anchor-block-rule`) and finally flushes the
anchor (`earlier-anchor-flushed-refused`). In each phase pf must still list
the anchor, two further watcher checks must end in exactly
`EarlierAnchor` for it with degraded isolation reported, and a grant must
be refused. Each node's route monitor closes its gate on
the other node's route changes, so the fixture grants a node again after the
other one installs routes. Its negative checks are captured on `lo0` from node
1's UDP socket; node 1 runs in a child process, so their windows are the fixed
300 ms ones. The production-route fixture runs one adapter
in the production route mode (unscoped host routes with a link gateway, and
applications bound to the overlay address without an interface scope) against a
peer simulated in the same process with GotaTun on a loopback UDP socket. It
checks default drop, required-revision fencing, both directions, in-place
renewal across the replaced deadline without a new handshake, deadline expiry,
a renewal stalled past the old deadline (`stalled-renewal-egress`: sessions
cleared and the datagram queued during the stall never sent), input that lands
during a fresh admission's drain (`fresh-admission-backlog`), a planted host
route inside the prefix, an inert route added and deleted inside the prefix
(the monitor closes the gate although the full scan passes), removal of the
reject route, a driver panic, and a restart after uninstall and configure in
which the old driver handle stops only its own thread. Each negative check is
backed by a `tcpdump` capture on `lo0` of everything the watched UDP socket
sends. Control datagrams sent from that same socket open and close the window,
and the capture must record both, so its filter is shown to match the socket's
sends at each end. In-process windows end on an observed event: the driver
has read three of the test datagrams and finished another full pass. While pf
holds no utun pass for the adapter (before a grant, or once the watcher has
withdrawn a lapsed one), pf drops the datagrams before the utun and the
driver never reads them, so those windows, like a failed driver's, are fixed
in length. When the
runner permits it, the same fixture provisions an IPv6 reject route and utun
address and checks both directions over IPv6. It skips IPv6 only when the
runner refuses it with `EPERM`, `EACCES` or `EOPNOTSUPP`, and prints
`IPV6_UNAVAILABLE` with that errno; any other error fails. The job then
reruns fixtures four times with a test-only switch (`MESH_MACOS_MUTATION`)
that breaks one check: `deadline` and `revision` disable an admission check
in the production-route fixture, `pf-widen-pass` drops the interface from the
utun pass rules in the two-node fixture, and `pf-keep-pass` keeps the pass
rules after close and uninstall in the packet filter fixture. Each run must
fail its own labelled assertion (`deadline-egress`,
`required-revision-egress`, `foreign-ingress-dropped` and
`stale-pass-dropped`) with traffic that was observed: the fixture prints
`WIRE_ASSERT_FAIL <label> captured=<count>` only when the `lo0` capture
recorded datagrams from the watched socket in that window, or, for the packet
filter checks, when datagrams were read from the foreign utun they were routed
out of or by the socket they were written into the foreign utun for, and the
job requires a count above zero. A timeout, such as a driver that never read
the test datagrams, or a missing precondition prints no label and fails the
fixture plainly, so it can never qualify a mutation run. Every run must show
that libtest ran exactly one test, and the job prints one `FIXTURE_RUN` or
`MUTATION_RUN` line per run (the latter with the captured count) and fails if
any of the seven is missing.

Remaining native gaps on macOS:

- No live exchange between a Linux and a macOS node has run. Interoperability
  rests on the recorded Linux capture. A live exchange in both directions
  needs root on a Mac host and an approved Linux peer.
- The simulated peer uses the same GotaTun code as the adapter, so the
  production-route fixture does not check interoperability.
- IPv6 runs only when the hosted runner permits the reject route and the utun
  address; a run that prints `IPV6_UNAVAILABLE` has not exercised it.
- The release bound above is userspace: one datagram per checked send in
  flight can leave late after a stall.
- Plaintext isolation rests on the packet filter, with the limits listed in
  its section. The hosted runner has only virtual interfaces: real Wi-Fi or
  Ethernet egress, third-party VPNs and network extensions, and boot
  provisioning by the installer (not built yet) need a real Mac.
- Two-node negative windows are fixed 300 ms windows, because node 1 runs in
  a child process whose driver counters the fixture cannot read. Downstream kernel and NIC queues, physical suspend,
  and trials 3, 5 and 9 are not covered by the hosted runner.

## Linux adapter

Linux requires kernel 6.6 or later with WireGuard, TCX, BPF syscall support
including `BPF_PROG_RUN` for a SCHED_CLS program, network namespaces, bridges
and veth. The capability probe that runs before the adapter creates its lock
or pins also runs a program with `BPF_PROG_RUN`.
Provision a private bpffs directory and
a separate private directory for the adapter lock and creation intent. Use a
dedicated service identity and mode 0700 directories owned by that identity.
The installer service
must grant `CAP_NET_ADMIN` for rtnetlink, generic netlink, TCX and marked UDP
sockets, and `CAP_BPF` for program and map creation. In a systemd unit grant
both with `AmbientCapabilities=CAP_NET_ADMIN CAP_BPF` and include them in
`CapabilityBoundingSet`. Provisioning the network namespace and mounting
bpffs are privileged setup operations. The running adapter enters an
already-provisioned namespace at service launch and needs neither
`CAP_SYS_ADMIN` nor the capability to load modules. The service sandbox must
allow the `bpf` syscall, netlink sockets and access to both private directories.

The device private key passes through netlink in two places: the request that
sets it, and every WireGuard generic netlink GET reply, which always includes
it (the kernel has no flag to leave it out). The adapter builds the set request
in one allocation of its exact size, keeps request frames, batch buffers,
receive buffers and replies in buffers that are wiped when dropped, and grows a
batch buffer by copying into a new buffer and wiping the old one, so a
reallocation leaves no unwiped copy behind. Parsing a reply keeps only whether
a private key is set.

The adapter opens in a dedicated data-plane namespace. An addressed inside
bridge has exactly one port, the inside end of the owned veth pair. The outside
end of that pair connects to a separate, unaddressed bridge with the uplink.
Both ends of the gate pair are in the same namespace so the skb mark survives
the veth hop. Provision routes so WireGuard and bound relay sockets can use
only the inside bridge for external destinations. The outside segment carries
no routes or local sockets for the mesh. The outside bridge has one owned
uplink in addition to the veth. The adapter verifies `noqueue` on the outside
veth, the outside bridge, the uplink and the configured WireGuard interface
before granting admission. It sets the WireGuard link to the mesh MTU and
refuses admission while the link reports another MTU. Provision both gate veth ends down until the first
`open` attaches the deny chains. The lease and TLS authority traffic must use
a separate namespace process or a socket created outside the mesh namespace
so lease renewal and recovery still work when the data gate closes. Keep
other workloads off this path. A permanent deny hook at the outside bridge's local ingress prevents
the host stack from accepting packets directly on that segment. Only the
network administrator may change the managed topology, qdiscs or programs.
[Linux veth implementation](https://github.com/torvalds/linux/blob/v6.12/drivers/net/veth.c)

On separate hosts, the outside uplink can be one end of a new routed veth.
Its peer stays in the original host namespace. The original interface
and its management addresses stay there as well. The WireGuard endpoint
is a dedicated address on the inside bridge. Host routes carry it across
the veth and carry each remote endpoint through an existing on-link next
hop. The worker attaches the outside bridge's local ingress deny hook
before it brings the gate pair up. See the operator procedure in the
[daemon README](../../crates/canaverald/README.md#provision-a-routed-namespace-on-each-linux-host).

This placement uses TCX at egress before the veth qdisc and at peer ingress
after that queue. Egress records the active grant generation. Peer ingress
checks it again against the kernel map and checks the boot-time deadline.
Closing or expiring a grant invalidates its generation before admitting
traffic again. Overlay WireGuard ingress and
egress have additional local checks. Relay sockets issue a distinct kernel
permit bound to the applied stamp and active generation, limited by the
registration and grant deadlines. Revocation deletes that permit. The tag is
local skb metadata and is cleared at release. After a real fence the
adapter replaces WireGuard peers and relay receive sockets before reopening
to flush endpoint queues. Live renewal retains the same links, generation,
peers and sockets. After checking topology and native read-back, the adapter
runs a private, unattached BPF program once with `BPF_PROG_RUN`. It replaces
the state value in one map update, only if the value is still the one the
renewal was built from and `bpf_ktime_get_boot_ns`, read immediately before
the update, is below both the current and the proposed deadline. The in-time
decision is therefore made in the kernel at commit, not from the daemon's
earlier clock sample. A daemon that stalls between its own check and the
commit, for example when stopped or descheduled, cannot publish a later
deadline under a generation whose grant has already run out, so it cannot
release a datagram queued under that grant. A refused renewal takes the
fresh-admission path, which advances the generation and replaces peers and
relay sockets. The commit's remaining window is the few instructions between
its clock read and the update inside one non-sleeping program run. That is
the same class of residual as the release hook's own check before forwarding:
interrupts, kernel preemption and hypervisor stalls. The fixture measures the
complete renewal path at five-second cadence. After the last managed release check the kernel still
has to forward and submit the frame to the uplink. No software qdisc may
hold it on that segment. Scheduler time and physical NIC buffering after
release have no measured deadline bound yet and are part of the hardware trial.

The kernel reads `bpf_ktime_get_boot_ns`. A suspended or stopped process is
unnecessary for expiry. Each hook has a pinned deny link. The preceding
permit link is held only by a close-on-exec daemon descriptor, so process
death removes permission and leaves deny installed. After the process is reaped,
the permit descriptors are closed and new traffic reaching the managed hooks
is dropped even if the old deadline is still in the future. Frames already
past the release hook can still reach the uplink. Restart verifies the
owned interface, reciprocal veth, TCX links and deny program tags, then opens
the journal with admission closed. Each pinned link has a program pin whose
ID and tag must match the link and a freshly loaded deny program. An older
pin layout or a state pin lost while boundary pins remain requires reprovisioning
with the veth down. Detected missing or changed admission hooks put the owned
tunnel and inside veth down on grant update. The runtime lock also protects a
boot-bound create intent written before the exclusive WireGuard creation
transaction. The intent records a random creation nonce, and the creation
request sets that nonce as the link's device group, which the kernel applies
before it registers the link. Restart adopts an unmarked link only when the
intent matches, the link carries that nonce and it is down with no key, peers,
listen port or mark. Any other link with the configured name, including an
inert one someone else created, is refused and left untouched, and the intent
stays until the name is free. The alias and the group are public markers that
any administrator with `CAP_NET_ADMIN` in the namespace can copy; the nonce
only proves the adapter's own creation against links made without reading the
private intent. Buffers that carry the WireGuard private key, the set-device
request and device dumps, are scrubbed after use. Uninstall deletes the owned WireGuard link and veth pair before
removing the pins. `LinuxAdapter::resume_uninstall` can finish pin removal
after an interrupted cleanup once the configured names are absent. The
installer owns cleanup of surrounding bridges and the namespace.

An nftables set timeout would sit before the transmit qdisc and its jiffies
timeout does not express a suspend-aware absolute deadline. TCX on the
physical transmit interface alone also runs before its qdisc. The paired
software boundary places a check after the managed queue and supports
drop-on-death using independent link lifetimes. The short eBPF program is
assembled from the Linux UAPI in Rust and loaded directly with `BPF_PROG_LOAD`.
There is no prebuilt object or extra compiler. It uses MIT-compatible helpers
and links no WireGuard implementation. The `libc` dependency
provides socket, clock and syscall bindings, and `zeroize` (MIT or
Apache-2.0, already in the workspace graph) scrubs key-bearing buffers.
[Linux BPF UAPI](https://github.com/torvalds/linux/blob/v6.12/include/uapi/linux/bpf.h)

The Linux adapter accepts **zero receive-only key overlap**. WireGuard has one
peer owner for an exact allowed prefix. Installing the old and new key on
the same device would move that prefix between them. The controller must
supply zero overlap for Linux nodes. Installation closes the gate while
removing native peers and their sessions, rebuilding the complete key and
host-prefix set in bounded netlink batches, and publishing its stamp. Read-back
compares the native device identity, listen port, disabled fwmark, preshared
keys and persistent keepalive, the allowed addresses and exact overlay routes.
`apply` and grant updates check for out-of-band changes through these reads.
The Linux mesh worker also checks every three seconds while serving the local
authority connection. IPv4 and IPv6 rtnetlink notifications for its WireGuard
routes can trigger an earlier check, at most once per 500 ms; a notification
sooner than that defers the check to the end of the 500 ms, so none is lost.
If notifications stop, or a receive on the notification socket returns zero
bytes (a closed socket), the worker logs `mesh_route_notifications_unavailable`
at warning level, drops the socket and keeps the three-second check.
Notifications only prompt a read-back. The periodic check also catches WireGuard
peer changes and missed route notifications. These are polling intervals. A
stalled worker or netlink operation can delay detection until the native grant
expires.

On divergence the worker logs `mesh_enforcement_diverged` at warning level and
fences admission. It records the repair intent, reinstalls the exact peer and
route projection from the journal, reads it back and records completion. It
logs `mesh_enforcement_repaired` at warning level after confirming the repair.
A failed reinstall logs `mesh_enforcement_repair_failed` at warning level once
per episode, with the consecutive failure count, and again at most once a
minute while the repair keeps failing; other failed attempts log at debug
level. A successful repair or a newer plan ends the episode. It keeps
admission fenced and retries after a wait that starts at two seconds and
doubles per consecutive failure up to 30 seconds; checks fall on the
three-second tick, so a retry can come up to one tick later. A newer
authenticated plan ends the repair and the wait at once: a challenge issued
before a failed retry stays valid, because only a plan above the durable
floor can answer it while the repair is pending. A successful repair
invalidates that challenge. The worker serves a ready request before a due
check. Repair still runs on the worker's request loop, so one attempt,
bounded by the netlink timeout, can delay a reply. Repair reinstalls only the
projection the journal recorded for the confirmed revision; a peer or route
the journal lacks is removed, never kept.
Some drift no reinstall can restore: a changed WireGuard device identity,
listen port or fwmark, or a route through the tunnel the worker does not
recognise (another table, protocol or type, or a duplicate). Before each
repair attempt and each new plan, the adapter checks for it read-only. When it
finds it, nothing is rewritten and no revision is reserved: the worker logs
`mesh_enforcement_needs_operator` once for the episode, keeps admission
fenced and checks again on every three-second tick without backoff. A repair
that succeeds after an operator restores the host ends the episode, and a
later drift logs the condition again.
It clears previous path observations, and admission requires a fresh authenticated
grant. The same committed revision can serve that grant after a successful repair
in the running worker. A restart or uncertain journal write requires authority
above the durable floor. A revision the worker only observed by renewing an
unchanged plan was never reserved, so it is above that floor. A conflicting
foreign route needs operator reconciliation.
The managed release hook drops new packets while fenced. Frames already past it
can still arrive at the uplink.

An independent endpoint read reports each peer's one roaming endpoint. Path
installation confirms the chosen endpoint, and WireGuard can update it on
authenticated traffic.

After one side rebuilds its peers, the hosted fixture initiates traffic from
that side to establish a fresh session before testing the reverse direction.
The other side may still send with its previous session until WireGuard's
roughly 15-second new-handshake timer fires. During revocation and rotation the
fixture observes old-session ciphertext and checks that it produces no plaintext
on the rebuilt interface. It checks delivery after the remote node switches keys.

The required Ubuntu 24.04 `Linux mesh wire` job uses disposable namespaces
and the same script available to operators. It checks WireGuard and TCX
availability, first-grant and revision fencing, the mesh MTU in both
directions (a 1280-byte probe passes and a 1281-byte one is refused), ten live
renewals with traffic in both directions, removal and rotation, refusal to
reopen after drift, a stopped and killed daemon, restart, relayed UDP, deadline
and generation drops with an ordinary WireGuard datagram held in netem, a
renewal that stalls past the old deadline with such a datagram held, refusal of
a downstream qdisc, missing admission pins, ownership (refusing an
independently created link that matches a create intent, and recovering the
adapter's own creation interrupted before marking) and uninstall.
Far-uplink captures check fenced egress independently of the reply path. Each
probe opens its own capture after the transition it tests, including the drift
acknowledgement and process reap. The restart capture starts before the new
process, with traffic running through startup, apply and path selection. The
queue checks arm before enqueueing their marked datagrams and keep the same
capture through the release opportunity.

The fixture reruns each denial with one condition removed, and each mutation
must fail its own labelled wire assertion. Most mutations disable one check in
the adapter under a test-only switch: the revision, deadline, egress,
generation and relay-deadline branches of the BPF programs; the kernel renewal
commit (`late-renewal` publishes from userspace on the daemon's earlier clock
sample, the design this commit replaced); the downstream qdisc check; fencing
the links when pins are missing; the read-back fence (`drift`); and path
selection that opens admission without a grant, before the first grant
(`default`) and after restart (`restart`). In the death mutation, temporary
pins preserve the permit links across process reap. The removal and rotation
mutations skip the fixture's apply step instead. No single adapter check
blocks those sessions: removal is the native peer replacement itself, and an
adapter that skipped it is caught first by the read-back that `Mesh::apply`
performs after every install, before admission reopens.
The required mesh-control matrix also runs the pure netlink codec
and instruction tests on Ubuntu, macOS and Windows. The hosted runner
cannot establish physical suspend behavior or downstream NIC buffering.
The hosted wire fixture deletes a peer host route and a project /26, pauses
the repair after peers and routes are rewritten but before the stamp is
published, and checks that no tunnel packet leaves while every route is
back. The hosted daemon fixture deletes a peer route under a running worker
and checks that the worker repairs it on its own, through its route
notification or periodic check, and that traffic resumes after a fresh
grant.
Use the native mesh fixture to qualify route-deletion notification, periodic
detection of AllowedIPs changes, exact route and peer restoration, and packet
fencing through repair. Exercise a peer host route and a remote project /26 on
the routed two-host setup. Confirm that forwarding resumes after a fresh grant
and test a network-manager restart with preservation configured.
For trial 3, put an authorized physical Linux test node to sleep with
nonexpired queued traffic, wake it after the boot-clock deadline, and
capture beyond the release boundary before and after fresh admission.
Trials 5 and 9 still need the integrated control lane and VM supervisor.
