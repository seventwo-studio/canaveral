# Permanent resources

Projects own VMs, services and routes. The API records desired state and
host observations. A successful write commits intent. The phase does not
start a workload, fetch media, inject a secret or configure ingress.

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

A service has one to eight containers and up to 32 whole replicas. Container
names, named TCP ports and port numbers are unique within the service.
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

A running reservation prevents quota release even with a stop report. An
unpermitted slot with no reservation counts as stopped. Reconciliation must
make the permit a prerequisite to execution, including ingress, and must
prove stop or fencing before releasing a reservation. Routine observations
have their own five-minute receipt budget. Terminal commands for stops,
fencing, unassignment and removal use the same replay window with no
receipt quota, under the rules in
[Execution and receipt invariants](#execution-and-receipt-invariants). Operation identity is independent of receipt accounting. Same-shape
scale-up needs no stop. Scale-down clears the removed slots and their
observations after evidence. Placement shape edits require the old slots to
be clear. Above-limit components may stay flat or shrink, and new replicas
must fit current policy. The reconciler must couple assignment, permit and
generation to its supervised execution, and release the ledger only after
verified stop or fencing. It must keep capacity while a run is uncertain.
A replay can return a superseded grant. Before any execution, the reconciler
must verify the permit ID and desired generation against the current grant.
The reconciliation package must expose a current-grant check for the node
to use, including after a delayed reply or restart.

Stack apply and export reuse this API. File format, transfer and prune
semantics, automatic spread and rolling updates remain open. No default
failover protection or egress policy is selected. Ingress still needs
publication authority, DNS ownership, authenticated member TCP decisions
and a verified readiness and lease feed before enabling traffic.

The store requires schema and state format 36 and Raft format 33 at open
before replay, and `CNVSNP28` at snapshot install. It refuses the earlier
permanent-model markers 35, 32 and `CNVSNP27` and the lease-key draft markers
10, 7 and `CNVSNP05`. Snapshots include intent, observations,
report permits, quota totals, live-list indexes and final tombstones.
Tests check the permanent state after every applied command, with the
ephemeral queue's check: the live-list copy and quota totals match the
intent, permits, observations and execution fences name live slots and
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
packages add injection names and typed command, argument and environment
fields. Windows integration adds operator media authority while preserving the
project image reference for other guests. Ingress ties an environment route
to a concrete lease so request lifetime and garbage collection cannot change
its target. These extensions add fields under the API compatibility rule.

Stack and Terraform need an address that survives re-creation while deleted
IDs remain reserved. Stable stack addresses, name uniqueness and unattended
manager identity require a separate decision. Project owners can assert a
stack ID today. Project keys default to direct management.
