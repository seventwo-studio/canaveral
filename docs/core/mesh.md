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
overlay IPs (IPv4 /32 or IPv6 /128). They identify the candidate endpoints and
whether a peer can be reached through a relay. Workload-network route
distribution belongs to a later layer.

The apply order is close the gate, durably reserve the revision, atomically
replace the peer set, read back and compare the enforced state, and durably
record the confirmed revision. Only then can paths and a still-current gate
be restored and an acknowledgement returned. Closing the gate invalidates
packets awaiting release under its former configuration. Initial startup and
epoch change also close the gate before using any adapter state. An error
after acceptance starts leaves forwarding closed, including if native
enforcement succeeded but verification failed. A higher committed revision
can reconcile the outcome. The adapter may stage individual updates in
private while the gate is closed. It must expose only a complete old or new
revision and read back actual enforcement, including peer keys, addresses,
overlap and revision. Echoing the requested configuration is insufficient.
Path updates must preserve verified admissions and may change only the
endpoint for the named identity.

On a rotation the adapter invalidates pre-cutover sessions and removes old
outgoing routes before acknowledging. The new key owns outgoing traffic.
An optional overlap authorizes the previous key to establish fresh inbound
sessions for the same incarnation and addresses. Every such packet requires
the regular gate and must arrive before the overlap deadline. The adapter
cuts off those sessions at the deadline independently of the daemon. A later
revision can shorten or remove this overlap. It cannot extend it or restore a
removed overlap. A changed incarnation needs a new key and has no overlap.
The control role owns long-term key retirement, including history across
removed peers and restarts.

### Durable state

The file store keeps the installation, local node, most recent epoch, highest
reserved revision and last confirmed revision for that epoch. It takes an
exclusive lock in a node-owned private directory, synchronizes a temporary
record, atomically replaces the journal, then synchronizes the directory.
Provisioning and reopening are explicit operations. Missing, invalid or
locked state fails closed. An interrupted provision needs reconciliation of
the existing files by the owner of the state directory. A CMR1 journal record
is 62 bytes. The stable lock file carries no data.

A new authorized epoch is recorded before its mesh instance can operate. An
older epoch can never reopen that journal. A failed apply may burn a revision
even if it never reached the adapter. An uncertain reply or restart requires
a new revision greater than the floor, including when desired peers are
identical. Deadlines, path observations, relay registrations, sessions and
gate state are boot-local. They are never reloaded as authority. An overlap
cannot start after a restart without an already enforced predecessor.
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
A relay result also requires the pair's live registration on that relay.
Packet observations alone cannot authorize an endpoint.

The selector keeps a fresh direct path, otherwise chooses another fresh
direct path or its most recent reachable relay. Call `refresh_path` on a
probe or expiry tick even when no response arrives. Switches obey the
hold-down, so an unavailable path can remain selected briefly. Removal,
rotation or loss of authorization still clears that path immediately.
Same-identity direct evidence for retained candidates can survive a revision
change within its original freshness window. Relay proof is revision-bound.

## Opaque UDP relay

One relay controller serves a mesh instance for its lifetime. Each
registration names the local relay node, exact scope and peer revision, two
enforced relay-enabled identities (including their current keys), the
listener and both observed source tuples in canonical peer order. The
trusted `RelayAuthority` must authenticate the control plane, authorize
those exact values and confirm recent UDP return routability from that
listener to both peer tuples. A TLS source address, an unsolicited UDP
packet or a claimed address is insufficient. Obtaining the proofs and
assigning listeners are the daemon's responsibility. The two peers can
send outbound to the listener to establish NAT mappings. A relay accepts one
listener tuple per pair in the active revision and never trusts a peer ID
from UDP payload bytes.

`Relay::forward` takes socket receive metadata and an untruncated UDP
payload. It tests the local gate, registration expiry, source binding and
quotas, and hands the adapter at most one unchanged payload. The adapter
sends it from the registered listener directly to the other tuple, outside
its own tunnel. A datagram from an unverified tuple generates no response
and no forwarding. Forwarding never amplifies input. WireGuard at the
endpoints authenticates and decrypts the datagrams.

Renewal or rebinding within a revision requires a higher registration
sequence and fresh authorization. The old egress is revoked before a
replacement becomes active. Explicit authenticated revoke removes the
listener binding, rejects re-registration for that pair at that revision
and requires the adapter to invalidate its pending sends before returning.
Every revision change invalidates prior registrations. Expired and revoked
entries consume capacity until the next revision, so cycling registrations
cannot bypass replay checks. On adapter hand-off the datagram carries the
registration and admission gate. Native egress rechecks the registration
deadline, sequence, peer revision and local gate, including at release from
any buffering. Receive-side buffering must also honor the gate.

| Bound | Default or limit |
| --- | --- |
| Peer plan | At most 1,024 peers, 32 overlay addresses and 16 candidate endpoints per peer. Local interface maximum is 32 overlay addresses. |
| Key overlap | One former key per peer, disabled by default, at most 30 seconds from acceptance. |
| Path evidence | 15 seconds from original send, one timestamp per direct candidate and one relay candidate per peer. |
| Path hold-down | 5 seconds between changes within the authorized peer state. |
| Relay registration | 60-second maximum lifetime, one per pair and one pair per listener. Up to 1,024 entries per active revision, including tombstones. |
| UDP payload | 1 to 2,048 bytes. Drop a datagram that was truncated or exceeds the limit. |
| Per-pair quota | 512 packets and 512 KiB per continuous-clock second by default, combined across both directions. |
| Per-source quota | 1,024 packets and 1 MiB per continuous-clock second by default, keyed by source IP across ports and pairs. |
| Quota storage | Up to 1,024 pair buckets and 2,048 IP buckets per second. Buckets survive registration changes within a window. |

Quota windows align to whole seconds and permit up to two windows' quota
around a boundary. Limits and quotas may be reduced or changed when
constructing the relay within the entry caps and the `u32` packet and byte
counters. Zero disables the corresponding budget. A full table drops unknown
entries. The relay holds no packet queue and charges attempts once they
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

Portable tests exercise revision, identity, path and gate decisions and an
in-memory wire. Adapters and real machines must establish all of the
following before claiming native enforcement.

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
