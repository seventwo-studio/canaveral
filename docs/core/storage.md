# Volumes

A volume belongs to one project and has a stable UUID, desired logical size
and placement, an optimistic version and a desired generation. Create, list,
read, grow and delete use the project volume routes and the same operation
receipts, strong ETags and conditional writes as permanent workloads.
Growth advances the desired generation. Size is a multiple of 4 KiB, from
4 KiB to 1 TiB. Each project can reserve 4 TiB and each organisation can
reserve 16 TiB. A named node or a scheduled single copy can satisfy intent.
The reserved replicated placement class returns `volume_topology_unsupported`.
`StorageKind` reserves bucket, database, share, image, snapshot and backup.
Volume permissions apply only to volumes. Each future kind has its own
permission boundary before it gets routes or project-key grants.

Project members and owners can write. Viewers and project read keys can
read. The permanent-write key action covers volume writes and carries only
a version receipt when the key lacks read authority. Watches expose volume
intent, conditions and observed size, copy ID and attachment status.
References resolve within the workload's project. A reference to a foreign
ID looks the same as a missing ID.

## Accounting and placement

Logical quota is charged when the intent commits and returned at confirmed
deletion. Allocation compares the volume version and the proposed node's
ledger revision in one apply transaction. A node contributes logical bytes
through `NodeBudgets.volumeBytes` and must have the Volume role. Zero disables
contribution. The ledger also checks physical disk capacity with compute
reservations and headroom. A compute shortage identifies the failing budget.
A node can reserve 1,024 copies. Grow reserves the additional logical bytes
before the engine runs and returns `volume_writer_busy` while a copy is
attached or any dispatch is in flight. Each copy retains its full charge
through drain, fencing and removal of compute assignments. A node with a
copy keeps its Volume role and tenancy. Force removal marks the copy
`stale_copy` and retains its charge and writer claim. Re-enrolment is
refused until the operator discards the stale copies. Verified resync
is deferred. A durable delete report returns the copy's charge and retires
the volume and copy IDs. Re-enrolment does not recover the old disk. A
returned host whose root still contains a discarded copy fails the engine
floor check until that root is repaired or a clean root is provisioned.

A workload can receive placement only where all its local copies are ready.
The reconciler commits attachments for the whole replica before allowing a
compute start. Apply checks attachment readiness when committing the
compute dispatch marker. All containers in a service replica share its placement. The
first attachment claim excludes other executions. An attempted second writer
sets the affected replica's `volume_writer_busy` condition. Other blocking
conditions are `volume_not_ready` and `volume_detach_held`. Existing workload
health and traffic policy follows D36 and D37.

## Host contract

Volumes stay `allocation_pending` until the storage host wiring drives
allocation. That wiring will call `PlanVolume` for deterministic placement
and commit `AllocateVolume` with the planned volume version, target node
incarnation, ledger revision and a new copy UUID. The assigned node reads
`VolumeCopy` and requests
`BeginVolumeOperation { object, copyId, generation, epoch, operation }`.
The committed result carries a nonzero operation ID, desired generation and
attachment epoch, an optional full workload execution, and the engine
generation and consumer UUID. Provision and grow dispatches include their
committed `sizeBytes`. The engine generation is fixed for the copy.
It is distinct from the desired generation used to refuse stale reports.
Engine epochs start at one. Use the copy UUID for the initial non-workload
consumer and `volume_consumer_id(work)` for a writer. Preserve the most recent
engine consumer for detached metadata operations. Use `volume_engine_id(object)`
as the engine's volume UUID. It includes the project scope, so a deletion in
one project cannot retire a volume with the same public UUID in another.
One private engine root
per node uses the committed increasing operation sequence.

A new attachment has no first-dispatch ID. `Attach { exposure }` commits that
ID and the exposure mode before the engine call. Use `descriptor` for an
inherited locked descriptor and `path` for an adapter that opens the disk
by path. A retry uses the same dispatch ID and mode. The adapter checks the
current committed execution and attachment before every attach call. If
replay yields no owned handle, report uncertainty and retain the claim. An
unstarted claim can be discarded after its execution loses start authority.

`ReportVolume { object, report }` carries the operation ID, copy ID, desired
generation, attachment epoch, strictly increasing sample sequence, optional
full consumer execution, and one event. Reports must come from the assigned
node incarnation. The events are `provisioned(sizeBytes)`,
`grown(sizeBytes)`, `attached`, `detached(proofId?)`, `detach_unknown`,
`deleted`, `refused(reason)` and `observed(state, sizeBytes?)`. A final
refusal ends the matching dispatch and exposes `engine_refused`. The engine
can report `missing`, `unowned`, `ownership_mismatch`, `rejected` or `never_attached`.
Use `never_attached` only for a durable final Attach refusal that proves
the engine never recorded a holder for that attempt. That claim can close
after committed stop evidence for its exact execution and a fresh owned
`Ready` observation at the reserved size. There is no engine holder to
detach in this case. Ownership
doubt keeps the byte charge and any writer claim. For a first provision,
definite absence permits a new provision dispatch. An owned, detached
observation can recover known size after a failed grow. Delete may proceed
through the ordinary engine proof after refusal. A confirmed delete is
required before a charge for potentially existing bytes returns. Observation classifications
match the engine's Ready, AttachedLive, AttachedUncertain, Missing,
OwnershipMismatch, Unowned and Deleted results.

An uncertain detach keeps the writer claim and the bytes. While an
attachment is still recorded as live, a definite `AttachedLive` observation
at the reserved size restores readiness. The host checks that the engine's
holder identity matches the dispatch's copy, engine generation,
attachment epoch and consumer. An in-flight or unresolved detach still
requires detach proof.
Detach requires committed stop evidence for the exact consumer execution.
For path exposure, the dispatch also carries a proof ID bound to that
execution, the engine volume ID, the copy ID, the fixed engine generation
and the attachment epoch. Pass the attestation to the engine and echo the
ID in the detached report. A descriptor detach still reports successful
close, exclusive lock and flush with no proof ID. Resolving a lost handle
also requires the engine's successful exclusive lock and flush. Path
resolution uses the same proof identity as normal path detach. The helper
`volume_detach_proof_id` computes the identity. Only a committed dispatch
authorizes its use. A ready observation, expired lease or missing process
cannot substitute for stop evidence. Observing an unowned copy stops
provisioning and preserves its reservation while the engine resolves
ownership. The public view exposes no engine paths or handles.

Before opening the engine, read every page of `VolumeEngineFloors` as the
assigned active node. Use one floor revision across all pages and restart
the scan if it changes. Pass the fixed engine generation and
`answeredEpoch` for copies with an engine-confirmed epoch. A newly granted
epoch may be ahead of the engine, so pass it as part of the call authority
after the next dispatch commits. Pass all deleted volume IDs at open.
Before each engine call, read `VolumeEngineFloor` by engine volume ID.
The call requires a current floor and a matching committed dispatch.
It must satisfy the floor's generation, epoch and deletion constraints.
Attach requires `attachAuthorized`. Confirmed detach clears that flag for
the same epoch and invalidates earlier Attach replay, while detached
metadata operations continue using that epoch. Deleted IDs remain retired
across inventory changes, node incarnation changes and snapshots.

## Operator recovery

The operator can read `GET …/volumes/{resourceId}/recovery` or
`volume recovery` for the copy ID, epoch, stale flag and hold flag.
`PUT …/clear-hold` (`volume clear-hold`) and `PUT …/discard-copy`
(`volume discard-copy`) take the copy ID and epoch. Both record the
operator account, operation ID, target, node incarnation, action and
logical time in the replicated audit. Clear removes the hold while preserving writer
ownership and stop-proof requirements. Clearing a current copy with no
hold is an audited no-op. Discard requires a stale copy, retires its engine
and copy IDs and returns its node charge. The project keeps its logical
quota charge until a tenant finishes deleting the volume. A stale copy
cannot receive reports from the former or replacement incarnation.

Recovery audit records, terminal report reasons, dispatch sizes and
the updated engine floor records were introduced in schema and state format 39,
Raft format 36 and snapshot marker `CNVSNP31`. These add volume records to
38, 35, and `CNVSNP30`, which carry forward the permanent reconcile records
of 37, 34, and `CNVSNP29` for control replication. The store refuses
older or mixed markers before replay or snapshot install. Schema and state
40, Raft 37 and snapshot marker `CNVSNP32` carry the volume records forward
and add control membership intents, effects, receipts and trust evidence.
Schema and state 41, Raft 38 and `CNVSNP33` carry these records forward
and add service replica health, retiring replica spans and restart streaks.
Schema and state 42, Raft 39 and `CNVSNP34` carry them forward and add leaf
pins, endpoint updates and trust checkpoint archives to the control state.
Schema and state 43, Raft 40 and `CNVSNP35` carry them forward and add
leader-proven internal commands, renewal confirmations and the loss prefix
hold. Schema and state 44, Raft 41 and `CNVSNP36` add protected executions.
Schema and state 50, Raft 47 and `CNVSNP42` persist hostname claims and certificate orders.
Schema and state 49, Raft 46 and `CNVSNP41` persist ingress delegations, claims and attachments.
Schema and state 48, Raft 45 and `CNVSNP40` persist project network allocations.
Schema and state 47, Raft 44 and `CNVSNP39` bound container admissions to the
launch digest and record proven absence. Schema and state 46, Raft 43 and
`CNVSNP38` added host observations.
Schema and state 45, Raft 42 and `CNVSNP37` added remote placement progress
and committed-clock issuer margins.

This package defines the domain and host exchange. The local adapter owns
actual provision, I/O and attach. The local engine's raw sparse binding and
engine-private snapshots stay behind that interface. Replication, shared
writes, backups and restore remain open. Root on a node can tamper with
that node's local storage and engine.
