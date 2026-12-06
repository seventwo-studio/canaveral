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
reservations and headroom. There is no compute architecture check for a
volume copy. A node can reserve 1,024 copies. Grow reserves the additional
logical bytes before the engine runs. Each copy retains its full charge
through drain, fencing and removal of compute assignments. A node with a
copy keeps its Volume role and tenancy. Forced node removal retains the
charge and ownership. A durable delete
report returns the charge and keeps the volume and copy IDs retired.

A workload can receive placement only where all its local copies are ready.
The reconciler commits attachments for the whole replica before allowing a
compute start. All containers in a service replica share its placement. The
first attachment claim excludes other executions. An attempted second writer
sets the affected replica's `volume_writer_busy` condition. Other blocking
conditions are `volume_not_ready` and `volume_detach_held`. Existing workload
health and traffic policy follows D36 and D37.

## Host contract

Control uses `PlanVolume` and `AllocateVolume`. The latter supplies the
planned volume version, target node incarnation, ledger revision and a new
copy UUID. The assigned node reads `VolumeCopy` and requests
`BeginVolumeOperation { object, copyId, generation, epoch, operation }`.
The committed result carries a nonzero operation ID, desired generation and
attachment epoch, an optional full workload execution, and the engine
generation and consumer UUID. The engine generation is fixed for the copy.
It is distinct from the desired generation used to refuse stale reports.
Engine epochs start at one. Use the copy UUID for the initial non-workload
consumer and `volume_consumer_id(work)` for a writer. Preserve the most recent
engine consumer for detached metadata operations. One private engine root
per node uses the committed increasing operation sequence.

A new attachment has no first-dispatch ID. Attach commits that ID before
the adapter calls the engine. Recovery uses the same operation and identity. The adapter checks the current
committed execution and attachment before every attach call. A receipt proves
an operation was recorded and may outlive that execution's authority. If a replay returns no owned handle, report uncertainty. An ambiguous
result records a hold. An unstarted claim can be discarded
using committed evidence after its execution loses start authority.

`ReportVolume { object, report }` carries the operation ID, copy ID, desired
generation, attachment epoch, strictly increasing sample sequence, optional
full consumer execution, and one event. Reports must come from the assigned
node incarnation. The events are `provisioned(sizeBytes)`,
`grown(sizeBytes)`, `attached`, `detached(proofId?)`, `detach_unknown`,
`deleted` and `observed(state, sizeBytes?)`. Observation classifications
match the engine's Ready, AttachedLive, AttachedUncertain, Missing,
OwnershipMismatch, Unowned and Deleted results.

An uncertain detach keeps the writer claim and the bytes. A recorded
operator clear removes the hold display and preserves writer ownership.
A normal detach reports the engine's successful close, exclusive lock and
flush for the exact holder. Resolving a lost handle requires committed
stop evidence, an exact proof ID and the engine's successful lock and flush.
A ready observation, expired lease or missing process cannot substitute for
this proof. Observing an unowned copy stops provisioning and preserves its
reservation while the engine resolves ownership. The public view exposes no engine paths or handles.

This package defines the domain and host exchange. The local adapter owns
actual provision, I/O and attach. The local engine's raw sparse binding and
engine-private snapshots stay behind that interface. Replication, shared
writes, backups and restore remain open. Root on a node can tamper with
that node's local storage and engine.
