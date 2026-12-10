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
default of 900. The issuer adds ten committed seconds to the nominal TTL.
Lists expose metadata and the consuming node ID.

| Token state | Entry | Redeemer response |
| --- | --- | --- |
| Available | Operator creation before the deadline. | Enrol the node and atomically bind the token to its node ID and public mesh key. |
| Used | Successful enrolment. | An unexpired, unrevoked token can replay its original claim while the same incarnation remains joining or active with the enrolled key. The same operation ID still requires the original fingerprint. An active replay has no side effects. Other claims return invalid credentials. |
| Expired | The deadline passes. Expiry is derived from read time for lists. | Invalid credentials. |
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
while the bound incarnation remains joining or active and the token is unexpired
and unrevoked. Reusing the original operation ID with a different fingerprint
returns operation conflict. A receipt can contain the earlier joining outcome,
so the transport reads the current node before activation. After activation it
can reissue a certificate for the enrolled public key without a second
activation. Reject an unknown token, a
revoked or expired token, or a token used by another claim with the same
invalid-credentials response. A valid claim can separately fail due to
incarnation, control-role, reservation, or inventory and budget constraints.
Public identity fields and revisions are durable. Signing, private keys,
trust distribution and mesh behavior belong to the transport and mesh
packages. The public HTTP API exposes operator configuration, token
management, node records and placement previews.

An operator can read `GET /installation/join-material` for the installation
ID, advertised enrolment addresses and public CA certificates with their
SHA-256 fingerprints. The client generates the credential secret and
combines it with this material. The [join string fixture](../../api/fixtures/join-string-v1.json)
pins the exact version-one encoding.

## Capacity ledger

| Rule | Enforcement |
| --- | --- |
| Capacity | CPU millicores, memory bytes, disk bytes and GPU memory bytes are checked separately. Missing disk or GPU inventory contributes zero in that dimension. |
| Budgets | Permanent, ephemeral and headroom together must fit reported capacity. A 422 problem points to the budget and carries a dimension-specific code. An explicit failover reserve must fit within ephemeral budget. |
| Admission | A cluster-wide assignment can hold a reservation on one node at a time. Dropping a host role with live reservations is refused. A reservation requires an active node, matching architecture and the requested host role. It uses a cluster-wide assignment UUID, separate from a tenant-scoped workload ID. The expected ledger revision is compared before writing. |
| Assign | An active control node supplies the request and target revision. Only a permanent failover can charge the configured failover reserve, and only for the part that exceeds free permanent budget. The borrowed part consumes ephemeral capacity. |
| Reduction | Lowering a budget or reporting lower physical capacity can put the ledger over commitment. Existing allocations remain. New reservations return `node_over_committed` until usage fits. |
| Unassign | After confirmed stop or fencing, an active control node releases the allocation. Releasing an absent allocation at the current revision is a no-op. |

Each node can hold up to 1,024 reservations. The operator node resource
advertises this limit as `cluster.reservationLimit`. At the limit, admission
returns `reservation_limit_exceeded`. A fencing commit therefore clears at
most 1,024 assignment indexes for that node.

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
macOS guest reservations. The container driver remains responsible for
running containers inside their organisation's VM on shared nodes.

Operators can use `GET /placement` to preview a hypothetical request. The
response contains the placement decision and each node's result in UUID
order. It contains no workload IDs, tenant names or existing reservations.

Assignment and release receipts share a namespace per active control
incarnation, across all targets. Each namespace retains up to 60,000
receipts for five minutes of committed time plus the ten-second issuer margin.
An authorised retry replays the original outcome while its receipt remains. A separate FIFO prunes up to 32
expired scheduler receipts per apply,
independently of the ordinary queue with its 24-hour nominal window. An expired receipt may still
replay until pruned. After the window, an active control node can use
`AssignmentNode` to look up a workload's current node and incarnation before
using a fresh operation ID. Pruning leaves reservations intact. A previously
rejected attempt can succeed if retried after pruning at an unchanged
revision. For example, an assignment blocked by a reservation on another
node can succeed once that reservation is released. Other command quotas
and windows keep their foundation values.

The operator-only `GET /nodes/{nodeId}/usage` reads aggregate capacity at
one ledger revision. Each bucket reports its configured budget, charged
reservations and free budget per resource. Free budget is clamped at
zero. A borrowed permanent reservation counts against the ephemeral
bucket. The response includes configured headroom and omits assignment
and organisation identifiers. Use placement previews to check whether a
specific new workload can run on a node.

### Open placement decisions

The owner has yet to decide whether non-preemptible ephemeral environments
may occupy the failover reserve. Today they may use it while it is free and
keep their allocation until the deadline. The alternative caps their usage
at the ephemeral budget minus the reserve. One admission function implements
both readings, with the shared policy selected today.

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

### Store and replication formats

The cluster integration writes command envelope version 2 and outcome envelope
version 1. SQLite schema and state format are both 34, and Raft format is 31.
The merged tree combines permanent resources, volumes, the ephemeral queue
and committed clock with the protected execution ledger, keyed renewal
confirmations, loss-prefix holds, service replica health and retirement,
and remote service placement, image pins and progress, container admissions
bound to the launch digest, declared service commands, proven absence and
committed project network allocations, ingress delegations and claims, and ingress attachment reservations.
Replication uses snapshot magic `CNVSNP26`, frame magic `CNVP` and TLS ALPN
`canaveral-store/24`.

Predecessor identities require fresh state and a uniform protocol across
the cluster:

| Layout | Schema and state / Raft | Snapshot magic | Frame magic | TLS ALPN |
| --- | --- | --- | --- | --- |
| Permanent resources, reconciliation and volumes | 21 / 18 | `CNVSNP03` | `CNV1` | `canaveral-store/1` |
| Queue join with protected executions and its single-voter clock | 22 / 19 | `CNVSNP14` | `CNVC` | `canaveral-store/12` |
| Service replicas and volumes | 22 / 19 | `CNVSNP03` | `CNV1` | `canaveral-store/1` |
| Renewal with protected executions and keyed receipts | 23 / 20 | `CNVSNP15` | `CNVD` | `canaveral-store/13` |
| Renewal with loss-prefix holds and snapshot boundary identities | 24 / 21 | `CNVSNP16` | `CNVE` | `canaveral-store/14` |
| Joined queue and renewal with loss-prefix holds | 25 / 22 | `CNVSNP17` | `CNVF` | `canaveral-store/15` |
| Joined permanent resources, volumes, queue and renewal | 26 / 23 | `CNVSNP18` | `CNVG` | `canaveral-store/16` |
| Joined service replica health and retirement | 27 / 24 | `CNVSNP19` | `CNVH` | `canaveral-store/17` |
| Reserved for the separate loss-record line | 28 / 25 | `CNVSNP20` | `CNVI` | `canaveral-store/18` |
| Joined remote service placement and progress | 29 / 26 | `CNVSNP21` | `CNVJ` | `canaveral-store/19` |
| Joined container supervisor admission | 30 / 27 | `CNVSNP22` | `CNVK` | `canaveral-store/20` |
| Container supervisor execution, commands and absence | 31 / 28 | `CNVSNP23` | `CNVL` | `canaveral-store/21` |
| Routed project networks | 32 / 29 | `CNVSNP24` | `CNVM` | `canaveral-store/22` |
| Public TCP ingress | 33 / 30 | `CNVSNP25` | `CNVN` | `canaveral-store/23` |

The version 1 ingress exchange uses the enrolled-node mutual TLS listener.
Projection responses echo the nonce and bind the controller and recipient
incarnations. Control commits each projection allowance before returning it.
A grant has a nominal 25-second window plus the committed-clock issuer
margin. The proxy uses the original request's boot-clock sample, a
three-second freshness bound, an 11-second margin against the grant and
the mesh lease cutoff. A newer projection can withdraw an exact backend
permit before new sockets are prepared. The packet adapter must supply
verified listeners and verified paths from the exact project attachment.

Earlier permanent-line prototypes at 11 / 8, 12 / 9, 13 / 10, 14 / 11,
15 / 12, 16 / 13, 17 / 14, 19 / 16 and 20 / 17 shared the original
snapshot and wire magic. Both the standalone and replicated 10 / 7
layouts remain incompatible. The store also rejects the separate
loss-retention prototype that reused the 23 / 20 identity.
Managed snapshots need a 32 MiB frame limit for the control header.
The membership policy screens local proposals and first-voter bootstrap.
Inbound appends, snapshot install and empty learner startup follow the
committed intent without running that policy. The store rejects older
prototype formats at open.

The issuer computes new deadlines as committed time plus the nominal duration
plus ten seconds. An in-flight tick and the next accumulating interval can
charge up to five seconds each from before issuance. If neither does, the
deadline is ten logical seconds beyond the nominal lifetime. Slow ticks and
outages can extend physical lifetimes without a finite upper bound.

The committed clock advances on a standalone store or under a proven,
stable single voter. A healthy multi-voter cluster can serve quorum reads
and ordinary writes, but it does not expire sessions, setup credentials,
join tokens or receipts. Queue operations that need a ticking clock return
`ephemeral_clock_unavailable`. Service endpoints refuse with
`service_clock_unavailable`.
For development, use a fresh state directory.

### Replicated control constraints

The fresh control process provisions one voter in epoch 1. Its ready marker
requires the original database and local identity. An enrolled host stays
outside the replica until committed membership authorizes its exact
incarnation. Two voters require both votes for quorum and therefore
lose write and linearizable read availability when either is unavailable.
There is no survivor bootstrap or automatic removal. Reads and forwarded
writes continue to use the store's ReadIndex and receipt rules.

A member advances automatically when a majority of its last verified
control set signs the next checkpoint. A sole voter is a majority of one,
and operators can see which members have confirmed the current set.
Someone holding the first node's CA key could mislead a member that was
offline since before the installation grew (D35).
A joint set requires a majority of each constituent.

An enrolled host persists the verified checkpoint and then confirms its
position over the enrolment connection. The control process resolves the
position against exact committed evidence before it records the host's
confirmation. The installation operator can read
`GET /installation/control-set` to see the current voter set, pending
membership intent, and the last confirmed set for each host still awaiting
confirmation. The query requires a ReadIndex barrier.

Voter transitions require three durable steps. Commit the joint
configuration, commit a majority of the predecessor voters' signatures over
that exact checkpoint, then commit the final configuration. The operator
resumes each step with the original operation ID. The pending intent must
show when the joint checkpoint is waiting for signatures. Members need to
be able to verify that archived checkpoint after the old voters leave. A
member that cannot reach a source for the chain keeps its existing pins.

The daemon leaves loss decisions disabled. The store supplies the exact
configuration at the assigned index, timed admission using the local
grant cutoff, and historical pins retired in the domain apply transaction.
The store keeps the resolving log prefix until every pinned voter has
applied it. The control integration still needs the loss command, the domain
projection, timed authorization and a membership policy that refuses changes
while a grant is unexpired.

Replicated clock commands use the store’s leader-proven command path. A
confirmation in the intent’s originating term establishes that the leader
observed that intent committed and applied. The daemon admits ticks only for
one stable voter, with a permit tied to that membership revision. The
multi-voter clock package must account for leadership changes before it can
resume committed-time expiry in a larger cluster.

Ordinary lease renewals use a FIFO daemon lane of 64 authenticated requests,
including the active writer. The lane submits one request at a time to
the store, whose leader-command queue holds eight commands including the
active write. A timeout or disconnect withdraws a request still waiting to
write. Once dispatched, the store holds the daemon's turn until the write
finishes, even if the request has timed out. A full daemon lane returns
`busy`. A full store queue returns `unavailable` with a
`not_submitted` marker. Either refusal leaves the host's previous
submission state intact. After uncertain delivery, the same term and original
heartbeat can recover its exact confirmation or make the first proposal.

The store retains the latest confirmation for each execution generation, up
to 512 per epoch. A successful retirement frees that execution's slot in
the same transaction as the domain change. At capacity, a new generation
receives `receipt_quota_exceeded`. A superseded or retired confirmation
cannot authorize a retry.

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
