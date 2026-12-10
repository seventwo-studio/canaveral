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
observations. The desired generation changes only when the spec changes.
Old observations stay visible with their own generation.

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
container placement. Shared placement also needs the VM role and platform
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
receipt quota. Operation identity is independent of receipt accounting. Same-shape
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

The store uses schema and state format 10, Raft format 7 and snapshot format
`CNVSNP05`. Open refuses earlier stores before replay, and snapshot install
refuses earlier images. Snapshots include intent, observations,
report permits, quota totals, live-list indexes and final tombstones.
Tests check the permanent state after every applied command, with the
ephemeral queue's check: the live-list copy and quota totals match the
intent, permits, observations and execution fences name live slots and
issued permit IDs, retired and removed slots hold no assignment, and every
assignment records the ledger revision it was placed at.

Conditions are objects with a type, stable reason code, and optional message
and choices. Reconcilers can supply detail as they learn more.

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
