# Cluster domain contract

The first node still creates an installation and starts active with control
intent. Phase 1 stores records for more than one node. The daemon supplies its
own node ID from the store's local identity marker to `LocalNode { node_id }`.
A node's platform and architecture are in its inventory. The API keeps the
existing node fields and adds `cluster` for lifecycle and configuration.

| Node state | Entry | Allowed transitions |
| --- | --- | --- |
| Joining | A join token reserves an ID and incarnation. Public mesh key and advertised endpoints are recorded. | An active control node can activate it after certificate issuance, or the operator can remove it. |
| Active | Bootstrap, or activation records the certificate fingerprint. | It can report inventory, rotate its mesh key and endpoints, or be removed. |
| Removed | The operator removes it. The record and incarnation remain reserved. | An operator can enrol the retired ID with a fresh token and fresh mesh key at a higher incarnation. If the caller supplies the previous incarnation, it must match. |

The first incarnation is 1. Every re-enrolment increments it. Node-originated
commands carry the authenticated node ID and incarnation. The store rejects
stale actors and stale target incarnations before returning a receipt.
Reports can update only the reporting node. Duplicate or older reports
produce an empty outcome. A report cannot change platform or architecture.

Roles are control intent and a set of phase 1 host capabilities. The
membership package turns intent into actual membership. The domain refuses
to remove or demote the last active node with control intent. Join tokens cannot put active nodes back into joining. Returning nodes under D32 belong to recovery, where they prove identity, confirm what they run, advance incarnation, and get a new mesh key. Removal requires an
empty capacity ledger unless forced. Forced removal retains outstanding
reservations until the control plane confirms fencing or the workload stops.
Re-enrolment requires those reservations to be cleared.

The installation-wide defaults are a singleton. An operator can revise them
with If-Match. New enrolments take their budgets from these defaults, and
their roles from the token's optional override or the defaults. Defaults do
not revise existing nodes. Validate their structure when stored and their
capacity requirements against each joining node's inventory. Bootstrap uses
zero workload budgets and keeps its existing inventory reporting behavior.

## Join credentials and transport handoff

The client generates a fresh 32-byte random credential in the same canonical
format and entropy rules as setup, with prefix `cnv_join_`. Submit it once
through the operator's token creation endpoint. The daemon computes the
verifier before proposal and applies the same per-source rate limiting at the
enrolment boundary as for setup. Token TTL is 60 to 86,400 seconds, with a
default of 900. Lists expose metadata and the consuming node ID.

| Token state | Entry | Redeemer response |
| --- | --- | --- |
| Available | Operator creation before the deadline. | Enrol the node and atomically bind the token to its node ID and public mesh key. |
| Used | Successful enrolment. | An unrevoked token can replay its original claim while the same incarnation remains joining or active with the enrolled key. Before the deadline this also covers a claim without an enrolment key. After it, a replay must name the bound enrolment key, whose possession the transport proves. The same operation ID still requires the original fingerprint. An active replay has no side effects. Other claims return invalid credentials. |
| Expired | The deadline passes before the token is used. Expiry is derived from read time for lists. | Invalid credentials. |
| Revoked | Operator revocation, with the current version. | Invalid credentials, including on an otherwise matching retry. |

The transport package connects to a reachable control node over TLS with the
expected cluster trust material. It passes a verified join credential, an
operation ID, stable node UUID, optional prior incarnation, node name,
inventory, public mesh key and endpoints to `EnrolNode`. The transport must
prove possession of the supplied key before proposing enrolment. The store
returns the joining node and assigned incarnation. The issuing control node
proposes `ActivateNode` with that incarnation, the issued certificate
fingerprint, its own node ID and its CA fingerprint. The issuer must match
the trust bundle. A mismatch returns `untrusted_certificate_issuer`. A node
or operator can rotate the mesh key and endpoints. The certificate
fingerprint and issuer stay fixed during rotation. A certificate fingerprint
or mesh key already held by another non-removed node is refused.
Enrolment can be retried after a lost reply using the same token, UUID and keys
while the bound incarnation remains joining or active and the token is
unrevoked. Expiry ends new claims only: after the deadline, a retry must carry
the bound enrolment key, so a member whose activation reply was lost recovers
its committed identity by proving possession of that key. Reusing the original operation ID with a different fingerprint
returns operation conflict. A receipt can contain the earlier joining outcome,
so the transport reads the current node before activation. After activation it
can reissue a certificate for the enrolled public key without a second
activation. Reject an unknown token, a
revoked token, an expired token for a new claim, or a token used by another
claim with the same invalid-credentials response. A valid claim can separately fail due to
incarnation, control-role, reservation, or inventory and budget constraints.
Public identity fields and revisions are durable. Signing, private keys,
trust distribution and mesh behavior belong to the transport and mesh
packages. The public HTTP API exposes operator configuration, token
management, node records and placement previews.

## Capacity ledger

| Rule | Enforcement |
| --- | --- |
| Capacity | CPU millicores, memory bytes, disk bytes and GPU memory bytes are checked separately. Missing disk or GPU inventory contributes zero in that dimension. |
| Budgets | Permanent, ephemeral and headroom together must fit reported capacity. A 422 problem points to the budget and carries a dimension-specific code. An explicit failover reserve must fit within ephemeral budget. |
| Admission | A cluster-wide assignment can hold a reservation on one node at a time. Dropping a host role with live reservations is refused. A reservation requires an active node, matching architecture and the requested host role. It uses a cluster-wide assignment UUID, separate from a tenant-scoped workload ID. The expected ledger revision is compared before writing. |
| Assign | An active control node supplies the request and target revision. Only a permanent failover can charge the configured failover reserve, and only for the part that exceeds free permanent budget. The borrowed part consumes ephemeral capacity. |
| Reduction | Lowering a budget or reporting lower physical capacity can put the ledger over commitment. Existing allocations remain. New reservations return `node_over_committed` until usage fits. A budget change that would push non-preemptible usage into the failover reserve is refused with `failover_reserve_occupied` instead (see failover reserve admission). |
| Unassign | After confirmed stop or fencing, an active control node releases the allocation. Releasing an absent allocation at the current revision is a no-op. |

Each node holds at most 1,024 ordinary reservations: every reservation that
is not a failover claim, preemptible or not. Failover claims do not count
toward that number and are never refused for lack of a slot (owner decision,
10 December 2026). The operator node resource advertises the number as
`cluster.reservationLimit`. Past it, placement and `Assign` return
`reservation_limit_exceeded` for an ordinary reservation and leave the ledger
unchanged.

A failover claim is a permanent, non-preemptible reservation admitted by a
committed `Assign` whose placement request sets `failover`. Each stored
reservation records whether it is one, and only a failover claim may borrow
from the failover reserve. Admission refuses any other reservation marked as
a claim with `invalid_request`, so the count of ordinary reservations is read
from stored records and never from a caller's argument.

The `failover` mark is the active control node's assertion. This package
does not check it against a prior assignment, a fenced source node or a
recovery record, because the failover package that commits those records does
not exist yet. An active control node can therefore admit a fresh permanent,
non-preemptible reservation as a claim, and a restored snapshot is trusted on
the stored mark. Tenants and nodes without the control role cannot set it.
When the failover package lands it must derive the mark from committed
recovery state and carry that evidence through snapshot and restore.

Because claims are not counted, their number on one node is bounded by the
capacity they fit, not by a fixed count. A ledger with very many small claims
can exceed the default 32 MiB snapshot frame and makes one fencing commit
correspondingly large. A surviving quorum can still unassign or fence, and
receivers can raise the frame limit. Bounded snapshot frames for reservation
records and chunked cleanup after fencing are follow-up work.

What this guarantees: a failover claim is not refused because of the
reservation count. It still passes every other admission check, including
architecture, role, tenancy, fencing and draining, and it needs free permanent
budget or free failover reserve, with physical capacity and headroom, as
reported now. A node that reports lower capacity, or whose reserve is already
borrowed, can still refuse it, or answer `preemption_required` until
preemptible environments are stopped. Changing the limit or what counts
toward it changes how a committed assignment applies, so it needs a new Raft
format.

The work of one fencing commit, which clears every reservation and assignment
index of the fenced node, is therefore bounded by 1,024 ordinary reservations
plus the failover claims that the node's free permanent budget and failover
reserve fit. That is not a fixed number: it depends on the size of the claims.
Admission enforces the ordinary limit, and snapshot install refuses an image
whose ledger holds more than 1,024 ordinary reservations or a reservation
marked as a failover claim without a claim's shape. A committed fence clears a
ledger in full whatever its size rather than stopping Raft apply, because its
rows are consistent; only a mismatched assignment index is a corrupt-store
error.

The ledger and node summary update in the same transaction. The internal
`CapacityLedger` query returns the assignments and revision for one current
incarnation. Public node watches show node state, ledger revision and whether
it is over-committed. They do not expose assignment IDs. Tests cover node
identity, stale incarnations, one-time token use and replay, last-control and
reservation guards, and the ledger's bounds across mixed updates.

## Placement

`PlacementSnapshot` carries a request, one node and ledger per candidate, and
whether the workload already has an assignment. The pure `place` function
uses no clock or I/O. It picks a node that can use only its own bucket
before a node that must borrow from the failover reserve, then the lowest
UUID in byte order. If no node fits, report the reason from the candidate
that got furthest through request filters, lifecycle and holds, role checks,
then capacity. The lowest UUID breaks ties. An empty snapshot reports
`no_eligible_node`.

`PlanPlacement` reads the assignment index and node ledgers in one snapshot
for a current active control node. `Assign` validates the target incarnation
and exact ledger revision, reruns the same admission checks, and updates the
assignment index and ledger in one transaction. `SetPlacementHold` advances the
revision when a control node changes the fencing or draining flags. A fenced
hold records confirmed exclusion and clears the node's reservations and
assignment indexes atomically, including after forced removal. Removing a
node does not establish exclusion. A draining hold preserves reservations.
Role, tenancy and budget changes and reports that change physical capacity
also invalidate earlier revisions.

The reserve caps what a failover can borrow from currently free ephemeral
budget. Ephemeral reservations record whether they are preemptible. A
failover that would fit after preemption returns `preemption_required` and
the minimum resource shortfall that preemptible reservations could free.
The scheduler does not select or stop workloads. The recovery package
confirms storage and network exclusion before requesting failover.

A dedicated node admits only workloads naming its organisation. A shared
node accepts general workloads. iOS simulators require a Mac dedicated to
their organisation, and macOS guests require a Mac with fewer than two
macOS guest reservations. A shared node never holds a direct container
reservation: the scheduler refuses one, and a dedicated node becomes shared
only after its direct reservations are gone, or the change is refused with
`node_has_direct_reservations`. The container driver remains responsible
for running containers inside their organisation's VM on shared nodes.

Operators can use `GET /placement` to preview a hypothetical request. The
response contains the placement decision and each node's result in UUID
order. It contains no workload IDs, tenant names or existing reservations.

Assignment and release receipts share an operation namespace per active
control incarnation, across all targets. Assignment receipts count against
that incarnation's scheduler budget of 60,000 receipts for five minutes of
committed time. An authorised retry replays the
original outcome while its receipt remains. Each budget keeps its own
receipt queue: a full budget first prunes its own oldest expired receipt,
and each new receipt prunes up to two, independently of every other
budget. Releases and other capacity returns use a
separate unmetered terminal budget with the same window and record a
receipt only the first time they change state. An expired receipt may still
replay until pruned. After the window, an active control node can use
`AssignmentNode` to look up a workload's current node and incarnation before
using a fresh operation ID. Pruning leaves reservations intact. A previously
rejected attempt can succeed if retried after pruning at an unchanged
revision. For example, an assignment blocked by a reservation on another
node can succeed once that reservation is released. Other command quotas
and windows keep their foundation values.

### Failover reserve admission

Decided by the owner on 10 December 2026: only preemptible environments may
occupy the failover reserve. Non-preemptible ephemeral usage is capped at the
ephemeral budget minus the reserve; a request beyond that cap is refused at
admission with the dimension's `insufficient_*` code, and the ephemeral
queue, which is outside this package, keeps it waiting. Preemptible
environments may use any free ephemeral budget, including the reserve.
Reason: a non-preemptible environment keeps its allocation until its
deadline, so letting it into the reserve could block a failover until then.
Non-preemptible environments therefore never hold the reserve's capacity,
so a failover claim that fits the free reserve never waits on one. It may
first have to preempt preemptible environments (`preemption_required`), and
it remains subject to the node's reported capacity and the other admission
checks. It is never refused for lack of a reservation slot.

The cap is part of the ledger's commitment check, so it holds after every
command and in every resource dimension. A node budget change that would
leave existing non-preemptible usage above the new ephemeral budget minus the
new reserve, for example raising the reserve or lowering the ephemeral
budget, is refused with `failover_reserve_occupied` (409) and changes
nothing. This is the one budget reduction that is refused rather than left
over-committed: non-preemptible usage shrinks only as environments reach
their deadlines, so an over-committed reserve would block failovers until
then. Reported capacity, defaults, removal, holds and releases do not change
the budgets or add usage, so they cannot break the cap.

### Open placement decisions

Borrowed charges stay on the ledger until release. The architecture leaves
open whether to transfer an existing charge back to permanent budget when
space frees up. It also leaves open whether to spread replicas automatically.
Placement keeps its deterministic order and explicit exclusion list.

## Certificate authority custody

Each control node has its own CA (D34). Its private key stays on that node.
The replicated trust bundle is the set of public CA entries on active control
nodes. Activation publishes the new control node’s CA in the same commit.
An already active control node, such as the bootstrap node or a promoted host,
can publish its initial CA with `PublishControlCa`. A CA key belongs to one
control node. Removal or loss of the control role clears the node’s trust
entry in the same commit as the node update. The certificate issuer remains on
node identities as issuance history.

Operators can read the entries in `Node.cluster.controlCa` on the existing
node resources. Each entry contains a public X.509 CA certificate in base64
DER and its SHA-256 fingerprint. The transport issues short-lived node
certificates, verifies possession of the CA key before proposing publication,
and distributes bundle updates before peers can accept a new control CA or
reject a removed one. Once peers remove a trust entry, they reject certificates
signed by that CA. The signing key was held only by the removed control node.

The enrolled TLS public key is independent of the WireGuard mesh key. A
mutual-TLS connection requires a certificate issued by a CA in the current
bundle and the active node's enrolled key, installation ID and incarnation.
Renewal signs that key again. The fingerprint and issuer recorded at
activation describe first issuance. A control node may replace the TLS key
with `ReplaceNodeEnrolmentKey` after authenticating the old key and verifying
possession of the replacement. The change retains issuance history and
rejects duplicate enrolled keys. `LocalCluster` is an internal query for the
installation ID and current node records, including the public trust entries.

Encrypted replication of a shared CA key was rejected because it copies the
key and requires separately recoverable wrapping authority. Keeping a single
CA on the bootstrap node was rejected because loss of that node could halt
issuance before custody was transferred.

## Deferred decisions

This slice covers identity, roles, budgets, placement and reservation accounting.
Liveness, leases, promises, loss, fencing, failover execution, recovery,
maintenance, mesh behavior, certificate signing and private material are
outside this contract. [The ephemeral queue](ephemeral.md) uses the same
placement and capacity ledger.

Inventory reports can show separate GPU and host memory figures. The hardware
package must settle how shared physical memory is reported on unified-memory
hosts. Recommend conservative capacity reporting until the hardware tests can
prove that the two reported capacities can be reserved safely together.

The scheduler writes command envelope version 2 and outcome envelope
version 1. SQLite schema and state format 38, Raft format 35 and snapshot
`CNVSNP30` carry the scheduler, ephemeral and permanent records forward for
control replication. Volume records extend those formats to schema and state
39, Raft 36 and `CNVSNP31`. Schema and state 40, Raft 37 and `CNVSNP32`
add control membership intents, effects, receipts and trust evidence. Schema
and state 41, Raft 38 and `CNVSNP33` add service replica health, retiring
replica spans, restart streaks and the service probe, readiness and
scale-down commands.
Schema and state 42, Raft 39 and `CNVSNP34` add leaf pins, endpoint and pin
updates, departing-voter dispositions, versioned membership domain effects
and archived checkpoint signatures.
Schema and state 43, Raft 40 and `CNVSNP35` add leader-proven internal
commands, exact committed renewal confirmations across snapshot and restart,
and a loss log prefix that holds until all pinned voters apply the resolving
slot. Schema and state 44, Raft 41 and `CNVSNP36` add protected execution
admissions, renewal identities and retirement records. Control checkpoints
sign committed HTTP API endpoints alongside enrolment endpoints and peer pins.
Schema and state 50, Raft 47 and `CNVSNP42` persist hostname claims and certificate orders.
Schema and state 49, Raft 46 and `CNVSNP41` persist ingress delegations, claims and attachments.
Schema and state 48, Raft 45 and `CNVSNP40` persist project network allocations.
Schema and state 47, Raft 44 and `CNVSNP39` bound container admissions to the
launch digest and record proven absence. Schema and state 46, Raft 43 and
`CNVSNP38` added host observations.
Schema and state 45, Raft 42 and `CNVSNP37` added remote placement progress
and committed-clock issuer margins. Wire v30 uses `CNVV` and ALPN `canaveral-store/30`.
The store exposes applied trust evidence
for the last 16 membership positions.
`CNVSNP29` added permanent reconcile records to `CNVSNP28`. Open checks the
exact SQLite schema and Raft markers before
replay, and snapshot install checks the exact image marker.
For development, use a fresh state directory. A fresh control daemon
starts standalone unless a replication bind provisions the first voter. SQLite records the store mode before
Raft starts and refuses to open a replica in standalone mode.

Operators can read `GET /nodes/{nodeId}/usage` for configured, reserved,
and free capacity in both buckets at one ledger revision. Borrowed
permanent capacity is charged to the ephemeral bucket.
`GET /installation/join-material` returns the installation ID, advertised
enrolment addresses and public control CA certificates. The
[join-string fixture](../../api/fixtures/join-string-v1.json)
pins the version-one encoding.

Members cannot yet verify that a trust bundle or endpoint change was
committed, so a member keeps the authorities and endpoints from its join
string and refuses every change (fail closed). A member therefore keeps a
removed control's CA until re-enrolment and cannot learn a new control. The
checkpoint verifier checks a signed chain against a supplied trust anchor,
including both majorities across a joint configuration. The member protocol
does not fetch or apply those proofs.

The store side of managed control membership is in place for that work.
Committed trust configurations carry each control's leaf SPKI pin and its
separately committed replication, enrolment and HTTP API endpoints. A
transition names the disposition of every departing voter, and one versioned
membership domain effect, provisioned identically on every control, projects
a removed control authority into domain rows in the same apply transaction.
The final step of a joint change waits until every retained checkpoint edge
through the joint step holds archived quorum signatures, so a member can
verify the control set after the voters that signed an anchor have left.
`leader_barrier` returns the producing leader and, once committed, its API address
for request forwarding. Enrolled peers use the committed issuer and leaf pins.

Replicated clock commands can use the store's leader-proven command path. A
confirmation in the intent's originating term establishes that the leader
observed that intent committed and applied. The clock driver resets its elapsed-time
baseline whenever authority changes. Only a stable single voter can confirm
ticks. Bare ticks, joint configurations and multi-voter configurations
leave the replicated clock unchanged.

### Inert loss recording and retention

A loss record names one host-only incarnation. It preserves allocation,
placement, permit, lease and revocation state. Failover will need independent
physical stop evidence, mesh session exclusion and per-engine writer exclusion
before placing work elsewhere. Control voters and learners being promoted
remain outside recording authority. Fresh admission uses the deciding
leader's suspend-counting clock. It waits from the later of leader
installation and the target's applicable cut-offs. A heartbeat must be
bound to the enrolled incarnation even when it runs no protected
executions. Inventory fields reported during enrolment carry no evidence
of a later heartbeat.

Operator-only `GET /installation/diagnostics` reports `loss_retention_held`
from the answering store. It shows the held span, byte thresholds and voters
whose durable progress through the resolving slot remains unproved. The hold
has no expiry. At 4,096 held entries the store refuses fresh loss intents.
At the byte limit it also refuses ordinary writes with `loss_retention_full`.
Resolution and release remain admissible. Restore connectivity to the
original voter database so the store can prove every pinned voter's applied
progress. Monitor disk use and preserve the database for operator recovery
if the required history cannot be recovered.

The version 1 ingress exchange uses the enrolled-node mutual TLS listener.
Projection responses echo the nonce and bind the controller and recipient
incarnations. Control commits each projection allowance before returning it.
A grant has a nominal 25-second window plus the committed-clock issuer
margin. The proxy uses the original request's boot-clock sample, a
three-second freshness bound, an 11-second margin against the grant and
the mesh lease cutoff. A newer projection can withdraw an exact backend
permit before new sockets are prepared. The packet adapter must supply
verified listeners and verified paths from the exact project attachment.


### Store diagnostics

These log lines only name what happened; none changes an outcome.

The daemon logs at INFO, but Raft (the `openraft` crate) logs only from WARN
up: its INFO lines narrate every heartbeat and command, several a second on
a control node.

| Condition | When | Fields |
|---|---|---|
| `raft_store_startup_timed_out` | The store did not become ready within its 10 s startup bound. Opening fails as before. | `limit_ms` |
| `raft_store_startup_refused` | A startup check refused before that bound. Opening fails as before. | `limit_ms` |
| `raft_store_task_outlived_shutdown` | When `shutdown` returned, something other than the store still held its replication lane, through which it can reach the Raft handle. | `holders` |
| `control_store_unavailable` | Control answered a host's report or mesh plan fetch `unavailable`, or its own in-process mesh worker's plan fetch failed. Logged once per change of cause for each request kind; any other answer ends the stretch. | `request` (`report`, `mesh_plan` or `local_mesh_plan`), `cause` |

When control failed for a named local reason, that reason is the cause.
A mesh plan and the node's project slices are read at one applied
position. When the store applies another entry between the two reads,
control reads the snapshot again and issues the plan again, up to two
times within the same fetch. `mesh_plan_position_moved` means the store
kept moving through every retry; the host then fetches again at its next
contact. Any other local reason is logged under its own name. Otherwise
the cause is read from the store's state when control answers, in this order:
`gate_fault` (a consensus gate refused at persistence and Raft is stopping),
`raft_stopped`, `writer_busy` (the SQLite writer has been held for at least
1 s, now or within the last 5 s), `no_leader`, then `clock_unavailable`
when a replicated control's service clock permit is refused, and otherwise
`unclassified`.
