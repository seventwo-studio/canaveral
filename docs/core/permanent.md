# Permanent resources

Projects own VMs, services and routes. The API records desired state and
host observations. A successful write commits intent. The local reconciliation interface can drive an injected engine. Media and
secret resolution, actual engines and ingress are separate packages.

## Owner decisions, 6 December 2026

- **D36.** Asked what one replica means for a service with several
  containers, the owner answered “The whole service”. One replica places
  and reserves all its containers together on one node. Declare a separate
  service to scale a container independently.
- **D37.** Asked what to do when a health check keeps failing while the
  container is running, the owner answered “Stop sending traffic only”.
  A failed check marks the replica unready. The engine considers restarting
  only after a container exits, following its `always`, `on_failure` or
  `never` policy with bounded backoff.

## Desired state and API

The project paths end in `vms`, `services` or `routes`. Lists return an
opaque pagination cursor and project watch checkpoint. The existing project
watch carries all three resource kinds. An upsert identifies the kind,
project and ID. A final removal emits a delete event. Installation watch
and operator views omit tenant resources. A project viewer can read and
watch. A project member can also write. A `project:read` key can read and
watch, and a `permanent:write` key can create, edit and delete. Keys can carry
both actions. A write-only key receives only the version and ETag on success.
An authorized version conflict carries the current ETag. Project owners can explicitly adopt or release management.

The spec has `schemaVersion: 1`. Its workload tag determines its shape.
A Linux VM references a project image. A macOS VM requires Apple silicon,
and the scheduler shares the existing limit of two macOS guests per Mac
with ephemeral guests. A Windows VM declares x86-64, UEFI, vTPM and an
operator-supplied install media reference. Windows placement requires a
Linux node that reports KVM, UEFI and vTPM capability. The local inventory
leaves firmware and TPM capability unset until a driver can report them.

A service has one to eight containers and one to 32 whole replicas.
Zero replicas returns `invalid_request`. Container names, named TCP ports
and port numbers are unique within the service.
A container may declare `command` and `args` under the Kubernetes override
rule: `command` replaces the image's `Entrypoint` and drops its `Cmd`,
`args` replaces `Cmd`, and `args` alone keeps the image's `Entrypoint`. The
process is the resulting entrypoint followed by its arguments, so `command`
alone runs without arguments. A declared `command` starts
with an absolute, normalized executable of at most 256 bytes. Together
with `args` it has at most 64 items, each at most 4096 bytes without NUL,
and at most 16384 bytes in total. Arguments alone continue the image's
`Entrypoint`. The API refuses a violation with `invalid_request`, and the
host checks the merged process again with the same rule. Omit a field to
keep the image default; `null` is not a write value. A merge patch replaces
the whole `containers` array, so leave the field out of the patched
container to restore the image default. Environment is not part of this extension.
Health-check intervals and timeouts are durations in seconds. A route
has one HTTPS hostname or TCP port, one backend (a service's named port or
an ephemeral request's numbered port) and one audience (public, project
members or mesh only). Hosts receive no publication authority from the
desired route alone. Imaging, volume and secret references are typed IDs
implicitly scoped to the project's records. The API keeps unresolved IDs
and sets `reference_unresolved`. It accepts no host paths. Routes also
report `publication_pending`. Ephemeral route activation must later bind
the concrete lease and its logical lifetime. This API has no expiry input.

Use `PUT` to create with a client-chosen UUID. Use `PATCH` with an RFC 7396 merge patch in the `spec` field. Omitted keys
stay intact, null removes an optional key, and arrays are replaced in full.
Switching a tagged variant requires clearing fields of the old variant.
Readers ignore additive response fields and validate known fields. `PATCH`, `DELETE` and `PUT …/management` require
`If-Match` on the current ETag. All writes take an operation ID and replay
the recorded outcome. The resource version increments on writes and host
observations. Every spec change advances the desired generation, including
a rename. Generation-bound execution permits must be replaced even for
cosmetic edits, so a running replica must stop before it can restart under
the new permit. Old observations stay visible with their own generation.

The resource records `direct` or a `stack` manager with an ID. GitOps and
Terraform tags are reserved. A spec edit by a different manager takes
effect and records the editor as drift while keeping the original manager.
While drift exists, only the recorded drifter may edit. Other managers
receive `permanent_management_conflict` until the project owner resolves it. A project owner resolves drift through the conditional
management route. A stack assertion on a spec write also requires project
ownership. Delete requires direct management without drift. Delete records
`deleting`, retains capacity and returns the resource with its new ETag.
Control confirms removal only after the assigned replicas have stopped or
been fenced and their reservations are gone. The final tombstone reserves
the ID and is absent from get and list. Projects cannot be removed while
permanent intent or pending removals exist.

The CLI uses `permanent --organisation ID --project ID vm|service|route`
with `create`, `list`, `show`, `edit`, `delete`, `adopt`, `release` and
`watch`. Create requires the client-chosen ID, which is returned, and a JSON
spec. Edit reads a JSON merge patch. When a write fails with 412, the CLI
prints the current ETag if the server provided it. Watch reads one matching
event or checkpoint and returns its cursor for the next call.

## Quota and placement

The existing operator organisation ceiling and owner organisation and project
policies share their held count and CPU, memory, disk and GPU limits across
permanent desired intent and admitted ephemeral leases. Permanent VMs count
as one, services count once per complete replica and routes count as one
with zero compute. Each replica must fit the effective maximum size.
Permanent intent charges quota from creation through confirmed removal.
Ephemeral waiting quotas, rank and service debt stay separate. Lowered
limits take effect immediately. Existing use can drain or be reduced.
Neither bucket may increase a dimension beyond the new limit. On the node,
the scheduler still uses distinct permanent and ephemeral budgets within
one ledger.

`PermanentSpec::placement_for` returns the request to evaluate for one
replica on a candidate node. The resource dimensions sum across containers.
On shared Linux and all Macs, placement includes a conservative per-replica
runtime VM charge of 100 millicores and 128 MiB. Dedicated Linux uses direct
container placement, which a node keeps only while it stays dedicated (see
[Execution and receipt invariants](#execution-and-receipt-invariants)). Shared placement also needs the VM role and platform
capability. An unknown or unavailable Mac hypervisor makes isolated
service placement ineligible. Node ledger overhead is separate from the tenant's declared
compute quota. The replacement for the conservative charge belongs with
the organisation runtime VM and atomic ledger integration.

## Observations and next packages

Control allocates a unique permit ID for one replica, desired generation and
node incarnation. Compute permits also bind the ledger reservation revision
at assignment. Routine reports use that permit's generation, ID and sequence.
A retiring permit remains valid for stop evidence at its own generation.
A new permit requires proof that its predecessor stopped or was fenced.
Neither removal nor a higher incarnation supplies that proof. A committed
fence records an incarnation watermark, or control attests positive proof
for a specific permit via `FencePermanentExecution`. The latter can record
proof for an old incarnation after re-enrolment. Clearing a scheduling hold
does not clear durable fence evidence.

When control commits replacement, slot retirement or deletion, it removes
fenced runs from the resource's tracked runs so they cannot block the slot.
If the run's node is still current at the same incarnation, its host index
keeps the retiring run until the host stops and destroys the engine objects
and reports `Cleaned`. The host can finish this cleanup after the resource
has been removed. Cleanup updates require the run's current revision.
Node removal and re-enrolment discard detached cleanup rows for the outgoing
incarnation in the same commit. Resource retirement also discards tracked
runs and their index rows on removed, missing or superseded incarnations.
Releasing a permit still requires stop or
fence proof, and a current, unfenced host must finish cleanup for its tracked
run. Engine objects left by an earlier incarnation are outside this cleanup.

A running reservation prevents quota release even with a stop report. An
unpermitted slot with no reservation counts as stopped. Reconciliation must
make the permit a prerequisite to execution, including ingress, and must
prove stop or fencing before releasing a reservation. Routine observations
have their own five-minute receipt budget. Terminal commands for stops,
fencing, unassignment and removal use the same replay window with no
receipt quota, under the rules in
[Execution and receipt invariants](#execution-and-receipt-invariants). Operation identity is independent of receipt accounting. A replica-count-only edit keeps the execution generation and grants for
retained slots. Scale-up adds ordinals and checks quota and placement.
Scale-down commits the lower desired count and retires the highest removed
ordinal first. It keeps charges and evidence until that ordinal is cleaned
and unassigned. The `scaling_down` condition persists until the last removal.
Growth and shape edits wait for pending retirement. Placement shape edits
require the old slots to be clear. Above-limit components may stay flat or shrink, and new replicas
must fit current policy. The reconciler must couple assignment, permit and
generation to its supervised execution, and release the ledger only after
verified stop or fencing. It must keep capacity while a run is uncertain.
A replay can return a superseded grant. Before any execution, the reconciler
must verify the permit ID and desired generation against the current grant.
The reconciliation package must expose a current-grant check for the node
to use, including after a delayed reply or restart.

Stack apply and export reuse this API. File format, transfer and prune
semantics and rolling updates remain open. Service replicas spread across
eligible hosts ([replica placement](containers.md#replica-placement)). No default
failover protection or egress policy is selected. Ingress still needs
publication authority, DNS ownership, authenticated member TCP decisions
and a verified readiness and lease feed before enabling traffic.

The store requires schema and state format 50 and Raft format 47 at open
before replay, and `CNVSNP42` at snapshot install. These persist hostname claims and certificate orders. Formats 49, 46 and `CNVSNP41` persist ingress delegations, claims and attachments. Formats 48, 45 and `CNVSNP40` persist project network
allocations. Formats 47, 44 and `CNVSNP39` bound container admissions
to the launch digest and record proven absence. Formats 46, 43 and `CNVSNP38`
added host observations.
Formats 45, 42 and `CNVSNP37` added remote placement
progress and issuer margins to formats 44, 41 and `CNVSNP36`, which added
protected execution records. Formats 43, 40 and `CNVSNP35` added leader-proven
internal commands, renewal confirmations and the loss prefix hold to formats
42, 39 and `CNVSNP34`, which added leaf pins,
endpoint updates, departing-voter dispositions, domain-effect versions and
trust checkpoint archives to formats 41, 38 and `CNVSNP33`, which added service replica
health, retiring replica spans and restart streaks to formats 40, 37 and
`CNVSNP32`, which added control membership intents, effects, receipts and
trust evidence. Formats 39, 36 and `CNVSNP31`
added volume records to 38, 35 and `CNVSNP30`, which carried forward the
lease-key and permanent reconcile records for control replication.
Formats 37, 34 and `CNVSNP29` added permanent reconcile records to formats
36, 33 and `CNVSNP28`, which introduced lease-key records and one-time claim
receipts. The store refuses all earlier markers. Snapshots include intent,
observations, report permits, tracked and detached execution runs,
restart deadlines, quota totals, live-list indexes and final tombstones,
incomplete service retirements, per-permit probe watermarks and per-slot
restart counters.
Tests check the permanent state after every applied command, with the
ephemeral queue's check: the live-list copy and quota totals match the
intent, the per-node run index matches tracked and detached cleanup runs,
permits, observations and execution fences name live slots and
issued permit IDs, retired and removed slots hold no assignment, and every
assignment records the ledger revision it was placed at, no shared node
holds a direct reservation, and every receipt sits in exactly one budget
queue within that budget's quota.

Conditions are objects with a type, stable reason code, and optional message
and choices. Reconcilers can supply detail as they learn more.

## Execution and receipt invariants

Apply enforces each rule below. In tests, `check_invariants` in
`apply/permanent.rs` and `check_receipts` in `apply/maintenance.rs` assert
the state properties after every applied command.

**Direct containers need a dedicated node (A4).** A reservation is direct
when it holds the container role for a general workload, so the container
runs outside an organisation VM. The scheduler refuses a direct reservation
on a shared node with `node_tenancy_mismatch`. A node may change from
dedicated to shared only when no direct reservation, permanent or ephemeral,
remains on it. Otherwise the change is refused with
`node_has_direct_reservations` (409) and the operator drains the node first.
State property: no shared node holds a direct reservation. The reverse
change, shared to dedicated for the organisation whose VMs it hosts, keeps
those VM-isolated reservations, so isolation never weakens. A new permit
for such a replica is refused until the reconciler places it again, because
the permit compares the reservation with the placement for the node as it
is now. That affects liveness only. A change of the dedicated organisation
is refused with `node_has_reservations` while a reservation names another
organisation. Ephemeral work never reserves directly: it uses the VM,
device and browser roles, and iOS simulators require a dedicated Mac.

**Placement binds to a live slot.** A permanent `Assign` names its slot: the
resource, replica and desired generation. The workload ID must be the
slot's assignment ID (a UUID version 8 derived from the resource and
replica). At commit the architecture, role, bucket, resources, organisation,
workload kind, preemptibility and required node must match the spec's
placement for that node. The scheduler evaluates the failover flag and
excluded nodes independently. A replacement execution permit still requires
proof that the previous execution stopped or was fenced. At commit the
assignment is refused with `permanent_placement_stale` (409) if these
spec-derived fields differ, the resource is no longer live and desired at
that generation, or the replica is outside the current count. An assignment
with a version 8 workload UUID and no slot is refused with `invalid_request`.
Deletion moves the resource to `deleting`, confirmation tombstones it and a spec edit
moves the generation, so each of them invalidates placements still in
flight. State property, already checked: retired and removed slots hold no
assignment.

**Each terminal fact is recorded once.** Terminal commands only return
capacity or record that execution ended: a stop report, unassignment,
removal confirmation, execution fencing, a first fenced hold on a node,
ephemeral destroy and fail, and cancelling a preemption notice. From a node
principal they use that node's terminal budget, which has no quota. The
quota-free path is available once per resource, slot, desired generation and
terminal fact. The first completion writes one receipt. Its reply and
receipt carry `recorded`, the version its write produced, instead of the
resource, so every terminal receipt has a fixed size. A redundant report
(the same permit already stopped, the execution already fenced, the node
already fenced) and a rejected one write no receipt and no state; they are
answered from existing state. A retry of the first completion with its
operation ID still replays while that receipt lasts.

**Capacity returns are always admitted.** No other command class can fill
the terminal budget, so no volume of scheduler, observation or ordinary
commands can refuse a terminal command. The budget is still bounded,
because each terminal fact ends an object or moves it forward through a
finite lifecycle, at most once: unassignment ends a reservation that a
metered assignment created, a stop or fence ends a permit that a metered
permit command issued, removal confirmation ends a resource that a metered
write created, destroy and fail end a lease, cancellation ends one
preemption notice, and a node's fenced hold follows its enrolment or an
unfence. Terminal facts in any period are therefore at most the objects
live at its start plus the objects metered commands created during it.
A principal's own HTTP deletes and cancellations use its ordinary budget,
which only that principal fills; the capacity itself returns through the
terminal commands of control and the hosts.

**Receipt budgets and the admission property.** Each metered budget keeps
its own receipt queue, oldest first: one ordinary budget per principal and,
for each node incarnation, a scheduler and an observation budget. When a
budget is full, admission first prunes that budget's own oldest receipt if
it has left the window. Recording prunes up to two of the budget's own
expired receipts before appending, so a budget that keeps recording cannot
build an expired backlog. The shared maintenance queue holds one visit per
budget that holds receipts, plus session and setup entries, and each tick
prunes at most 32 rows.

No principal can, by any volume of valid or invalid commands, prevent
another principal's commands or any capacity-returning command from being
admitted:

1. Admission reads only the command's own budget. Another principal's
   commands write receipts only to their own budgets.
2. A quota refusal takes no receipt. A committed rejection takes a slot in
   the sender's own budget only, and a rejected terminal command takes none.
3. A full budget recovers on its own clock, because admission prunes its own
   expired head. No backlog elsewhere, including in the shared queue,
   delays it, and a principal's volume adds at most one shared-queue entry.
4. Capacity-returning commands use the unmetered terminal budget.

The receipt rows held at any time are bounded by:

| Budget | Bound |
| --- | --- |
| Ordinary, per principal | 256 receipts (24-hour window) |
| Scheduler, per node incarnation | 60,000 receipts (five-minute window) |
| Observation, per node incarnation | 60,000 receipts (five-minute window) |
| Terminal, per node incarnation | terminal facts in the last five minutes, plus expired receipts not yet pruned |

So total receipt storage is at most 256 × principals + 120,000 × node
incarnations + terminal receipts not yet pruned. The terminal receipts
recorded in any window are at most the reservations, permits, leases,
notices and permanent resources live at its start plus those created by
metered commands during it. Each receipt
adds one queue entry, and the budget one queue row. A terminal receipt with
its key, queue entry and queue row stays under 2 KiB encoded. Ordinary,
scheduler and observation receipts keep their recorded outcome as before.
Expired receipts leave a budget two at a time as it records and through the
background, 32 rows a tick shared across listed budgets, so a budget that
stops recording is emptied within its share of ticks. The tick interval of
a running cluster sets how long that takes; it has not been measured.

## Additive extensions

Storage adds volume mount targets and access modes. The secret and container
packages add injection names and typed environment fields. Typed command and
argument fields are part of the service container spec. Windows integration adds operator media authority while preserving the
project image reference for other guests. Ingress ties an environment route
to a concrete lease so request lifetime and garbage collection cannot change
its target. These extensions add fields under the API compatibility rule.

Stack and Terraform need an address that survives re-creation while deleted
IDs remain reserved. Stable stack addresses, name uniqueness and unattended
manager identity require a separate decision. Project owners can assert a
stack ID today. Project keys default to direct management.

## Local reconciliation

Control scans a bounded page of committed intent and handles one replica per
turn. It advances across every replica even when a read or a report fails.
Failed slots, superseded executions and unreadable index pages get a retry
delay. An unreadable page can advance by its index key so later entries still
run. If the key lookup also fails, that scan retries on a later pass.
The scan cursor carries no execution state and can start over after a
restart. Local placement uses the scheduler and the same node ledger as
other work. `AssignPermanent` checks the desired generation and slot inside
the reservation transaction and records the target incarnation. The
reservation slot is stable across process restarts and desired revisions.
The permit ID identifies one execution of that slot. A new desired
generation retires the old local execution before placing its successor.
A service count edit preserves the generation and the permits of retained
ordinals. Scale-up admits each new slot against the ledger. Scale-down
withdraws and visits every removed ordinal. A hold in one slot leaves the
others free to stop, detach their volumes and release their node
reservations. The committed replica span and project quota contract from
highest ordinal to lowest, after each slot has proved cleanup and released
its reservation. Retained replicas keep running. The service reports
`replica_retirement_pending` and refuses scale-up until the trailing slots
finish retiring.

The host journals its pending operation and commits the first dispatch ID
before calling the driver. A fresh permit can create when the engine reports
unknown and committed state shows no effect could have been dispatched.
That recovery also covers a crash after the journal write and before the
dispatch marker. If the first Create ID is already committed and the driver
still reports unknown with no committed sample, the host replays that exact
ID while the grant is runnable. The engine deduplicates the replay across
process restarts. On retirement the driver can seal an undelivered Create ID
and attest absence through observation. Other unknown operations remain held
until the engine supplies evidence. Operation IDs survive daemon restarts. The
driver labels its owned objects with the execution identity and must
observe the effect of pending operations. An ambiguous operation remains held with its step and original
ID. The local host integration can read and clear that hold through
the in-process `WorkloadHolds` handle while the daemon runs. The committed
clear records the node actor. An authenticated operator route and individual
operator attribution remain to be implemented. Clearing resumes observation
of the same operation. It grants no fence or stop proof. Deleting intent
remains charged until the driver proves its owned objects are absent, the
host reports stop evidence, and control removes the reservation and confirms
the resource removal.

Ready and unready are separate running observations. Ingress can consider a
replica ready only with an observation for its current permit and desired
generation. A health failure does not start, replace or reschedule the
replica. A service adapter identifies the exited container and supplies
monotonic exit and restart counts for the whole replica. Each engine assigns
a strictly increasing observation sequence at sampling time for the exact
execution. It retains that sequence across restarts. The domain refuses
older samples even when their counters match. It also tracks the sequence
of indeterminate samples that the engine attributes to the execution. A
sample without an established identity carries no sequence authority. The
container's restart policy applies after an observed exit. VM exits use
the always policy. The domain records the logical time of the first accepted
exit observation and waits an exponential backoff of up to 64 seconds.

`serve_with_workloads` runs the injected driver and control API in one
process. It refuses to start when the store cannot advance the committed
logical clock, including stores with multiple voters. The embedding daemon
drives that clock for a standalone control voter.
The standard binary has no registered engine in this package. VM
adapters need generation-scoped engine ownership, idempotent operations and
authoritative stop and cleanup evidence. Container adapters need the same
for the whole service, plus per-container exit and readiness evidence.
Reference resolution remains an adapter dependency. Routes never dispatch
to a driver here.

Remote delivery has no transport in this package. An authenticated control
actor would deliver the resource and slot, target node incarnation, permit
ID, desired generation and committed reservation revision. A recipient must
authenticate the sender as control and use a linearizable read to verify the
exact committed grant and its own incarnation before acting. Delivery and
old replies carry no independent execution authority. Protected dispatch is
refused before the local driver runs. P10 owns the lease and fencing checks
that would authorize it.

### Retirement, holds and recovery

A permit starts at most one execution generation. Desired generation changes,
deletion, fencing and a committed drain make the old grant unrunnable. The
drain stores a permit watermark and clearing it does not restore authority.
Once local retirement starts, it is also committed before a cleanup effect.
After positive destruction and unassignment, the slot can receive a new
permit and reservation instance. The desired revision can remain the same.
A separate per-incarnation index keeps dispatched grants visible after
supersession. The host can stop and destroy those grants, and records
confirmed cleanup. The resource remains readable until tracked cleanup is
complete or the tracked run is obsolete. A replacement local grant stays
blocked while a current, unfenced host owes cleanup for an older grant in
its slot.

The host keeps observing holds with bounded backoff. An observation call
that fails or times out is retried and does not by itself create operator
work. An indeterminate or unknown driver state records a hold with the
step for both live and retiring executions. The same condition is available
while deleting or cleaning up a superseded grant. The condition names the
step, such as `execution_start_indeterminate`. A remote start hold names
what control saw instead, as described in
[containers](containers.md#enrolled-linux-host-supervisor). A definite observation
with a resolved pending operation clears the hold and records the evidence
in the same commit that accepts the observation. A rejected observation
leaves the hold in place.
The domain records an observed container exit even during a hold. The exit
alone cannot resolve a replica-wide hold. `WorkloadHolds` also permits an
explicit operator clear and committed drain during daemon operation. The
committed hold is authoritative across restart, including when a crash
precedes the journal update. Rejected observations appear in the log and
the local issue handle. The loop scans in yielding batches of 64 turns,
with at most 4,096 steps per wake.
It preserves its cursor when waiting for a change or the next periodic tick.

Absent means the engine can authoritatively account for the execution and
confirm that none of its owned objects remains. An engine that has forgotten
an execution reports unknown. Confirmed absence without matching exit
evidence keeps the restart decision pending and exposes `exit_evidence_missing`.
An operator can observe again, and a project writer can delete the workload.
Deletion uses the
engine's absence proof without choosing a restart policy. Process absence, a missing PID, loss of a
connection and an uncertain helper exit are insufficient. Positive,
generation-matched absence after an observed exit confirms a stop. The
domain retires the permit and preserves the restart deadline from the first
committed observation of the exit. Control then releases the reservation
through normal cleanup. If the restart policy allows it, control
places the replica with a new reservation and permit when that deadline
passes. A policy that declines the restart suppresses replacement at the
same desired generation. Exit attempts accumulate across replacement permits
at that generation, with the backoff capped at 64 seconds. The old permit
stays retired. Restart-deadline behavior across leadership changes awaits
the multi-voter committed clock.
The engine never restarts work on its own. It seals an operation ID forever when reporting
final non-application. The reconciler
can issue a fresh attempt ID after that proof. It observes before deciding
and never reuses a completed or sealed ID for another effect. Control
proposals with an operation ID still replay it after a lost commit reply.
Internal engine samples use the execution sequence as their replay watermark.
Run control commands use the five-minute scheduler receipt budget. The
terminal budget stays reserved for one-time facts such as a stop or fence.

A failover-protected class is committed alongside the resource and captured
by every permit. Changing that class advances desired generation. Ordinary
placement and dispatch refuse protected execution. No public protection
write is exposed by this package.

The project's restrictive reading of A4 and Fencing requires a separate
supervisor for a direct containerd execution on a dedicated Linux node.
Its admission binds the exact committed project, service, replica, generation,
node incarnation, reservation revision and permit. Ordinary renewal
revalidates that binding against current committed state. Shared hosts need
an organisation-specific runtime VM. A VM role on the node supplies no
authority for a direct container execution.

### VM adapter specification

Resolve immutable media before dispatch. Derive the VM instance identity
from the complete execution identity and durably associate operation IDs
with `InstanceHandle`, `RunRef`, exit counts and restart counts. Serialize
blocking engine calls and observe before deciding whether an operation can
be retried. Start acknowledges dispatch before guest boot. Running and
paused guests have separate readiness observations. Require positive
generation-matched stop and scoped cleanup evidence. `NotOwned`, a missing
PID and an uncertain Apple helper exit require further evidence.

### Service readiness and endpoints

D36 makes a service replica the unit of placement and lifecycle. D37
withdraws traffic on health failure while the execution and reservation
stay in place. The project's reading uses `always`, `on_failure` and `never` for
a container's confirmed exit. The whole replica is stopped and cleaned
before an allowed restart uses a fresh permit on the same live reservation.
Restart deadlines are 2, 4, 8, 16, 32 and 64 seconds apart, capped at 64
seconds across confirmed exits at the same slot and generation. A lifecycle
generation change or retirement resets this count. Restart deadlines use
committed logical time.
An absence without matching exit evidence keeps `exit_evidence_missing`.
The project's placement reading keeps deterministic placement with explicit
exclusions. Automatic spread, rollouts and autoscaling remain separate.

The adapter observes all members of the replica. It reports a whole-replica
running sample only when that state is established. It schedules configured
checks independently, with the declared interval and timeout, and returns
at most one new result per configured container in a `probe_service` call,
up to eight results. The control report is
`ReportServiceProbe { work, report: { version: 1, container, sequence, passed } }`.
Container ordinals refer to the granted spec. Each container sequence
increases within the exact execution and survives adapter restart. A failed
or timed-out probe is a failed result. Samples for earlier permits and
duplicates at or below the sequence watermark leave current readiness unchanged.
Each container can normally report once per committed second for its
current execution, including when observation receipts are exhausted.
A ready probe can also accept consecutive failures within that second,
up to its failure threshold. Recovery waits for the clock to advance.
Loss of running evidence resets probe readiness and preserves the probe
sequence and pacing watermark.
Each execution, including a cleanup run that outlives its resource,
accepts a lifecycle sample once per committed second
unless the evidence changes its observed state, hold or resolution.
Repeated sequence-only samples within that second write nothing and
leave the last accepted sequence in place.
A service without probes still requires a fresh running observation.

Readiness needs a fresh running sample and all configured probes ready.
The implementation default is two consecutive passes to recover readiness.
The configured failure threshold counts consecutive failures. A running
sample has a nominal lifetime of 15 seconds. An individual probe has a nominal
lifetime of three intervals plus its timeout, and never less than 15
seconds: probe results share the execution's report channel with running
samples, so missing results cannot be detected sooner. Both are measured
from commit with the ten-second issuer margin. A host reports a probe
result in place of a running sample, only while its running receipt is
current, so an accepted result also refreshes a current running
observation. It never revives a lapsed one. Expired samples withdraw
endpoints immediately and reconciliation refreshes the resource status.
Probe failures and expiry leave lifecycle effects unchanged.

| Committed evidence or intent | Replica transition | Traffic and accounting |
| --- | --- | --- |
| Desired slot fits one node | Reserve for all containers, grant a permit, track it and mark the first dispatch before calling the driver | Charge the whole replica. Publish no endpoints until ready. |
| Fresh running sample and all configured probes ready | Ready for the exact permit | Publish eligible endpoints. Keep the reservation. |
| Probe failure threshold reached, evidence expired, or volume access uncertain | Withdraw endpoints and refresh readiness when needed | No restart from health evidence. Keep the reservation. |
| Confirmed container exit | Apply the container's restart policy. When allowed, retire and clean the whole execution before a fresh permit after backoff. | Withdraw traffic. An allowed service restart can reuse the allocation. |
| Removed ordinal or deleted intent | Retire the permit, stop and destroy its execution, then detach its volumes | Withdraw traffic immediately. Release node capacity after cleanup and release removed-ordinal quota from highest to lowest. |
| Execution or cleanup outcome uncertain | Hold that execution pending definite evidence | Withdraw traffic, retain charges and continue reconciling other slots. |

`ServiceEndpoints { object, consumer, after, limit }` is a linearizable
internal query. Control nodes can request a service. Other active hosts
supply an exact runnable consumer execution in the same project. Its page
returns `revision`, committed `clock`, endpoint items and `nextAfter`.
It returns `service_clock_unavailable` (503) when the store cannot advance its
committed clock. The cursor is the pair of replica ordinal and port number.
A page scan uses the same revision and clock across pages. Each row has the
service ID, stable service and replica names derived from that ID and ordinal, the declared
port name and number, the stable assignment ID, and the exact execution
including node incarnation and reservation revision. Service IDs and derived
names are unique within each project. Networks and ingress key by project
and name. Each row also carries `validUntil`, the earliest logical expiry
of its running sample and all configured probes. A heartbeat or probe
that changes endpoint readiness publishes a service upsert and advances
the resource version and endpoint page revision. A deadline-only
refresh is visible on re-reading at the pinned clock without an upsert.
A committed fence or retirement that withdraws an endpoint also advances it.

Consumers must re-read on revision or clock changes. For cached traffic
decisions, start with `validUntil - clock` at the read and subtract
`SERVICE_ENDPOINT_CONSUMER_MARGIN_SECONDS`, eleven seconds: one second for
clock granularity and the ten-second issuer margin, since after the read
the committed clock can still charge one in-flight tick and one accumulated
interval. Count the remainder from before the request was sent. Do not also
subtract the evidence's age: control set the lifetime from commit, and a
consumer that subtracts it again leaves a healthy replica unserved between
reports. Freshness starts at commit time, so report delivery delay adds to
the age of the evidence, and a probe result can be up to its interval plus
timeout old when reported.
Expire the result with a monotonic timer even if no watch event arrives.
A re-read at the same revision and clock may shorten the timer.
Extending it requires a fresh read with an advanced revision or clock.
Withdraw traffic when the margin consumes the remaining lifetime, when
the delay cannot be bounded, or when the clock is unavailable.

Map each daemon operation ID to one increasing local engine ID in a
durable adapter mapping. Repeat only the same ID with the same execution
and payload. The committed first Create marker permits same-ID recovery
while the execution and its prerequisites are current. On retired grants,
seal an exact undelivered Create and prove absence before releasing it.
A partial dispatch stays held until the engine can account for the whole
replica. Seal a local engine receipt prefix after reconciling its replies.
The engine must never restart an individual component on its own.

A service with any writable volume reference accepts a single desired
replica. The stable refusal is `volume_writer_busy`. Actual volume
attachment remains a prerequisite to replica dispatch.

## Remote service dispatch

The control daemon reconciles remote service replicas on enrolled Linux
container hosts dedicated to the service's organisation. It reads the
committed host roles, incarnation, tenancy, capacity ledger, holds and mesh
admission. It prefers a fit that uses no failover reserve, then the lowest
node UUID. An enrolled host cannot issue assignments or permits.

Before reserving a replica, control resolves every image ID under that
service's project and commits the immutable descriptors for its generation.
The control daemon's private `--registry-imports` file binds a project and
image ID to a digest-pinned repository reference. The lookup is exact and
registry access must also be allowed by the effective project policy. This
path uses anonymous reads of public repositories. A missing binding or
uncertain resolution leaves `registry_resolution_unconfirmed` and issues
no permit. Later replicas of the same generation reuse the committed pins.
A service read shows each replica's placement step and any
`placement_blocked` reason ([placement status](containers.md#placement-status)).
Check the selected host's executor journal for launch refusals. The
always-present `resolver_pending` condition is gone; reads drop it from
records stored before its removal.

The operator `GET /api/v1/placement` endpoint explains the supplied capacity
request. `workloadKind=isolated_service` asks for a VM-backed runtime and
checks hypervisor capabilities. For a budget check on a dedicated Linux
container host, use `workloadKind=general`, `role=container`,
`bucket=permanent`, the service organisation and resource requirements,
and `requiredNode` set to that host's ID. This preview leaves live mesh
admission, image resolution and execution authority to remote placement.

The host pulls one current offer over enrolment mTLS. The request proves
that the host's local mesh worker still has a verified direct path to the
answering control node and a live gate. Control commits a short admission
bound to the host's exact mesh identity revision and the answering control
node's boot clock. The admission expires after five committed seconds or
five seconds on the same suspend-counting boot clock, whichever comes first.
A multi-voter cluster refuses these writes while the committed clock is
frozen. A permit and its reservation identify the replica, exact node
incarnation and service generation. The host checks both before accepting.
It records intent durably before reporting acceptance and records the
execution boundary before calling the executor. A lost response retries the
same result. After crossing the execution boundary, a restart only observes
that execution. A confirmed exit carries the container index and exit
status. Uncertainty holds the execution until observation can establish the
result. After a cleanup in which stop, destroy and detach are each proven
without a natural exit, the host reports `absent`. Control records the
replica as stopped with `absence_confirmed`, clears the start hold and
releases the permit before a fresh offer. Any unproven cleanup step leaves
the report unknown and the execution held. The same lane carries readiness probes for the current permit.
Observations of running tasks refresh the committed service health watermark.

The current host reports `no_executor` when no supervised service executor
is configured. The executor receives the exact dispatch, including project
scope, spec, permit and immutable image descriptors. It is responsible for
launching under the permit and for obtaining observations through its own
runtime journal. It does not choose placement or modify the offer.
