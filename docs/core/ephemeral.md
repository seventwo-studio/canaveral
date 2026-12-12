# The ephemeral queue and leases

A request ID belongs to one project. A PUT with the same ID and body returns
the current request. A different body returns `ephemeral_intent_conflict`.
Replaying the same operation ID returns its recorded outcome, which may be
older than the current request. No command in this package starts or stops
an environment.

Each submission that creates a record gets a generation: a per-project
number that starts at 1 and is never reused, even after the record is
forgotten or the project is deleted. Every lifecycle command names the
generation it acts on: cancel, renew and release in the request body, and
the host and control commands through the lease they carry. A command for
another generation returns `ephemeral_transition` and changes nothing, so a
late retry cannot act on a successor that reuses the request ID or the lease
ID. Apply checks the operation receipt first, then the generation, so a
retry with the same operation ID returns its recorded outcome after the
request has ended, after its record was forgotten and after a successor
took its ID.

## Requests, quotas and leases

A request gives its kind, image reference and source, architecture, workload
kind, CPU, memory, disk and GPU memory, duration, network access, priority
from 0 to 7, preemptibility and a queue deadline. Linux sandboxes and desktops
use the VM host role. Mobile devices and browser sessions use their own roles.
The workload kind identifies macOS guests and iOS simulators for the existing
placement guards. The driver must confirm those claims against the actual
image or device before starting it. The domain validates the syntax of the
reference and the requested access. It does not resolve images or configure
networks.

Under the lead's reading of the architecture, the operator sets each
organisation's ceiling. Organisation owners set policy within that ceiling.
Project owners set policy within the organisation's effective limits. Each policy sets
separate waiting and held quotas for count, CPU, memory, disk and GPU memory.
Both policies must allow size, lifetime, image source and network access.
The default count limits are 100,000 waiting and 1,024 held per scope, with
each resource dimension bounded by the largest exact JSON integer. The nominal maximum lifetime and queue horizon each default to 24 hours
and may be set lower. Changes to image, access and size rules apply to new requests
and admission of queued requests. Changes to lifetime also constrain
renewal. Existing lease deadlines remain valid.

| State | How it is reached | Capacity |
| --- | --- | --- |
| `waiting` | A valid submission fits both waiting quotas and could fit a configured node when empty | Charges waiting quota |
| `refused` | Policy forbids the request, either quota would prevent queuing or eventual admission, or no configured empty node could fit it | None |
| `cancelled` | The client cancels a waiting request before its queue deadline | None |
| `deadline_passed` | The queue deadline is already past at submission, or the client cancels or control expires a waiting request at or after its deadline | None |
| `admitted` | Control commits the current fair candidate and the expected ledger revision | Holds quota and capacity |
| `ready` | The assigned node incarnation confirms readiness before the lease deadline | Holds quota and capacity |
| `preemption_notice` | Control selects a preemptible lease and records its notice deadline | Holds quota and capacity |
| `released` | The client releases an admitted, ready or notified lease before its lease deadline | Holds quota and capacity |
| `expired` | Control expires, the client releases, the host reports failure of, or control completes the notice of a lease at or after its lease deadline | Holds quota and capacity |
| `preempted` | Control completes the notice at or after the notice deadline and before the lease deadline | Holds quota and capacity |

Deadlines follow one rule. Apply compares them with the committed logical
clock, and a deadline is reached at its own second. A cancel or expiry of a
waiting request at or after the queue deadline records `deadline_passed`;
before it, a cancel records `cancelled` and an expiry is refused. A release,
failure report, preemption completion or expiry of a lease at or after its
lease deadline records `expired`. Renewal at or after the lease deadline is
refused. The outcome therefore depends only on committed time, not on which
of two racing commands commits first.
| `destroyed` | The assigned node confirms a terminal lease is gone, reports a failed environment is already gone, or control confirms fencing | Returns quota and capacity once |

Refusal reasons are `ephemeral_quota`, `ephemeral_policy_denied` and
`ephemeral_unsatisfiable`. Submission checks current waiting usage and
whether the request could fit an empty held quota. Admission checks current
held usage. A lower valid policy or ceiling takes effect at commit even if
usage exceeds it. Running leases retain their deadlines. Renewal is refused
while held usage exceeds the new limit. An over-limit waiting scope cannot
admit work. As the bounded clock sweep visits requests in that scope, it
refuses them with `ephemeral_policy_denied` until usage fits. New submissions use the new
limits immediately. Policy writes return the counts of requests in each
over-limit bucket at commit, without identifying requests. A request charges
waiting quota until admission, cancellation
or expiry commits. An admitted request charges held quota until confirmed
destruction or fencing. Fencing clears reservations, assignment indexes and
held quota in the same commit, recording the terminal reason or `expired`
for a live lease. It also marks the lease as fenced.

The clock follows the lead's proposed design. Bootstrap establishes its
epoch once. The single-voter daemon measures elapsed seconds with a monotonic
timer and proposes `AdvanceClock` on behalf of control. A tick compares the
expected clock and adds between one and five seconds exactly once. Other
commands and reads use committed time and ignore caller timestamps. Leases,
sessions, setup and join credentials, and receipt retention share that time.
A replicated store refuses ticks at local and forwarded proposal admission.
The replication interface needs to carry the authenticated proposer and the
accepting leadership term for validation against the committed log entry.
The control driver must also reset its monotonic baseline at each leadership
change. A leadership check made before submission can race a term change.

Each handoff discards less than one second of uncommitted fractional time,
plus downtime and time spent without successful ticks. A tick delayed by more
than five seconds discards the excess. The driver's next baseline accounts
for elapsed seconds even if the tick fails to commit. The logical clock
therefore cannot advance faster than the sole proposer's monotonic timer.
Apply accepts one 1–5 second step from the internal actor per expected
committed position. The local driver controls tick frequency and the position
check makes delayed or duplicate proposals harmless. These delays extend
wall time to expiry, with no finite bound during an unbounded outage. A bad wall
clock after bootstrap cannot change elapsed lifetime. Absolute timestamps
are anchored to bootstrap time and can drift from UTC. Lease deadline and
renewal checks use logical time, with no timeout reads inside apply. Each new deadline adds ten committed seconds to the requested or configured
duration, allowing for an in-flight tick and the next accumulating interval.
With timely, exact-rate ticks, physical time to the computed deadline ranges
from the nominal duration to that duration plus ten seconds. Lost intervals
and delayed apply can extend it further. Existing lease or queue deadlines
can shorten a dependent hold or notice. A later host supervisor must enforce its own deadline while control is
unavailable.

The replicated clock advances only on a stable single voter with a
confirmed command in the same term. With multiple voters it stands still. Leases,
sessions, setup credentials, join tokens, preemption holds and notices do not
expire during that interval. Receipt retention also stops. Refusal windows do not reopen. The daemon
returns `ephemeral_clock_unavailable` (503) for new submissions, renewals and
placement explanations while the store cannot advance time. A submission or
renewal is checked against its operation receipt first, with the same
authentication and authorisation as apply: a retry of an operation that
committed before the clock stopped returns its recorded outcome, and reusing
its operation ID with a different body returns `operation_conflict`. Only new
work waits for the clock. Reading existing requests, cancelling and releasing
work remain available when the store can provide its usual consistency
guarantees.

A host may report a failed, already-gone environment as destroyed with
`lease.endedAs = failed`. The same command releases the ledger and quota.
Admitted leases can end before readiness. Fencing can go straight to
destroyed. Destroy and fail are terminal commands: a rejected or redundant
one writes no receipt, and the first completion records a fixed-size
outcome (see
[Permanent resources](permanent.md#execution-and-receipt-invariants)).
Once the lease has ended, the host uses a new operation ID and should
reuse that ID if it retries the same successful report.

The queue compares an unsatisfiable request against the configured nodes at
submission. A refusal keeps that ID refused while the record is retained.
A clock sweep visits at most 32 waiting entries per tick and ends stranded
requests after a policy or node change. It also clears expired terminal
records, up to 32 per tick. The newest 1,024 terminal records per project are
retained for up to 24 logical hours plus the issuer margin and bounded-batch
sweep lag. This count
also caps stored refusals. An organisation can retain up to 1,024 terminal
records per existing project. There is no organisation project-count limit,
so the per-project bound gives no fixed organisation-wide history limit.
Each project can create up to 128 refused requests
per logical minute. Additional refusals return `rate_limited` with
`Retry-After: 60` and leave the operation ID available for retry. A retained
operation receipt still replays its recorded outcome. Once the resource record
is forgotten, a different operation ID starts a new request with fresh placement
and quota checks even if the earlier receipt still exists. Reusing the original
operation ID starts a new request only after its receipt has also expired. A
forgotten request has already returned any reservation.

## Fair admission

Control reads `PlanEphemeralAdmission` and proposes `AdmitEphemeral` with
the returned project, request, node and ledger revision. Apply calculates
the candidate again and invokes the scheduler's assignment checks in the
same transaction as the quota changes. A different candidate or revision
returns `ephemeral_admission_changed`.

Sorted indexes hold the active organisations and the active projects within
each organisation. Within a project, the fit index groups requests with the
same placement requirements, policy inputs and base priority. The scheduler
checks fit once per group. It looks at the oldest eligible request only in a
group that fits. A request with its own preemption hold is checked separately.
Requests gain one priority level per eight project admissions, up to 7, with
original sequence breaking ties. Cancelling and resubmitting resets request
age and preserves service debt.

Both scopes pay the sum of CPU rounded up to 100 millicores, memory and GPU
memory rounded up to 64 MiB each, and disk rounded up to 1 GiB. Each
admission charges at least one unit, and splitting cannot reduce the charge.
Work counters saturate at the largest 64-bit value. A served scope also
moves behind the scopes it tied with, using the queue's admission sequence,
so saturated peers rotate instead of the lowest ID winning every turn. Every
replica applies the same committed sequence, so the order is the same
everywhere. When selected, every scope accounts from at least its
parent's service floor, even if it kept an unplaceable request waiting.
It can catch up at the next turn, without collecting credit for every
admission it missed. Equal-charge continuously fitting peers starting at
equal service get a turn within N and N × P admissions respectively. With
unequal sizes, the comparison is work: a maximum one-request charge separates
continuously eligible peers starting at equal service. The equal-charge
turn bound does not apply to unequal charges or temporarily blocked requests.
The generated regression prints its seed, which can be replayed with
`CANAVERAL_EPHEMERAL_FAIRNESS_SEED`.

Once work counters saturate, ties rotate. At each level, organisations and
then projects within an organisation, a continuously backlogged scope whose
head fits waits at most A − 1 admissions at that level, where A is the number
of scopes active at that level when it was last served. The bound holds only
once the parent's service floor has saturated as well. At the transition,
while the floor still trails a saturated scope, a newly active peer accounts
from the floor and enters below that scope, so the saturated scope can wait
longer than A − 1 admissions. Within a project, a
fitting request reaches priority 7 after at most 8 × (7 − p) project
admissions, at most 56, and then waits only behind older requests at
priority 7. A regression seeds saturated counters and fails if one scope
monopolises admission.

For a project with W waiting requests in S distinct fit groups, one admission
checks at most S groups against eligible nodes and reads at most W FIFO rows.
FIFO reads normally stop after one live head per fitting group and can skip
expired heads awaiting collection. A non-fitting group reads no FIFO rows,
regardless of its depth. For each organisation visited, its waiting count caps
the sum of W across its projects, and each project's waiting count caps its
own contribution. Across organisations, add those bounds for each visited
scope, plus the node scan and reserved-trigger checks. Both count limits are
at most 100,000 per scope. The fit index is persistent and updated in the
same transaction as the queue. Every supported format writes the index with
the queue. As a defence, the bounded waiting sweep backfills a waiting row
that lacks its index entry, and its project uses the priority index until the
fit index is complete. Tests count group and request reads with 1,000,
10,000 and 100,000 blocked requests. With 100,000 fitting requests across
1,000 projects, they require one admission within 100 ms and drain within
30 seconds: 10,000 admissions when every project repeats one shape, and
5,000 when each of a project's 100 requests has its own fit group (25 sizes
by 4 priorities).

A full node counts as no room. That includes a node at the scheduler's limit
of 1,024 ordinary reservations: the queue skips it, and the request keeps
waiting until a node fits, never refused for that reason.

A full-node request can still wait behind small requests when no node
drains. Automatically holding shared nodes for old requests would change the
capacity and isolation policy. The tenant can reduce the requested footprint
or ask the operator to provide dedicated capacity for that workload. A later
drain policy would need rules for contention between tenants.

## Preemption

Under the lead's conservative reading of D11, priority preemption can select
victims only in the requesting organisation. Permanent failover stays
cluster-wide. Preemption compares base priority. Queue aging affects admission
order only. Work already ending or past its deadline counts toward projected
capacity and can eliminate the need for another notice.

The search chooses the fewest live victims, then the least total CPU, memory,
disk and GPU memory in that order, then lower victim priorities and IDs, then
the node ID. Multidimensional subset selection can be combinatorial. If it
cannot prove the minimum in 16,384 trials, the command refuses with
`unavailable` and issues no notice. A successful command returns the hold it
took: its node, its hold ID, its expiry and the selected leases with project,
request, generation, lease, node and hold identities and notice deadlines. It
holds the node for 60 logical seconds plus the issuer margin, bounded by the
request's queue deadline. Failover identifies the workload, placement shape
and ledger revision. During the hold, only that trigger may reserve on the
node. Confirmed destruction still precedes capacity reuse. A retry of the
same trigger under a new operation ID while its hold is in force returns that
hold and the notices it still has outstanding, and takes nothing more. When
the trigger fits without a hold, or no node can be freed for it, the command
returns no hold.

The trigger's identity for this recovery is the project, request ID and
generation of a priority trigger, and the node actor (node and incarnation),
workload ID and whole placement shape of a failover trigger. The ledger
revision is not part of it: destroying one of the hold's victims moves the
revision, so a retry necessarily carries a newer one. A failover retry checks
the node incarnation and that the workload is not yet placed, then looks for
an unexpired hold on the node with this identity before it checks the
revision a new hold would need. A caller that lost the first response
therefore learns the hold ID with the stale or the refreshed revision. A
trigger for another workload or another shape never matches, so recovery
cannot hand a hold to it. A caller that cannot name a hold still has a way
out: the hold expires at its own deadline, and the sweep restores the notices
it has outstanding.

A hold is gone at its expiry, measured against the committed clock, even
while the bounded sweep has yet to remove its row. From that second no
command acts through it: a withdrawal records an empty outcome, a finish of
one of its notices returns `ephemeral_transition`, cancelling or expiring its
waiting trigger leaves it to the sweep, admission and assignment place
without consuming it, placement planning and admission stop excluding other
work for it, and a retry of its trigger does not recover it. The sweep then
restores its notices. Until the sweep clears the row, no new hold is taken on
that node, although the trigger may fit there without one.

Cancelling a waiting trigger or withdrawing a named failover restores notices
that have yet to finish. Hold expiry does the same. Withdrawing a failover
names the hold ID that notice command returned. A hold ID is never reused, so
a delayed withdrawal for a hold that has already gone, whether withdrawn,
consumed by its placement or swept at expiry, changes nothing and records an
empty outcome, even when a later hold for the same workload stands on the
same node. Each notice records the hold that issued it, and finishing a
notice names that hold ID. A lease that was restored and noticed again keeps
its generation and lease ID, so only the hold ID tells the two notices apart:
a finish for the earlier hold returns `ephemeral_transition` and changes
nothing.

A client ID can name a new request once the old one is forgotten, so no
ephemeral index acts on a request by client ID alone. A hold records each
victim's generation and lease ID and restores a notice only on that lease,
and only while the lease is under this hold's notice.
Each hold has its own ID, the position of its deadline row, and the deadline
and trigger indexes name a hold by node and hold ID. A trigger can take a
replacement hold on another node while its expired hold awaits the sweep;
the trigger index then names the replacement, and clearing the old hold
leaves it in place. The assignment index is keyed by lease ID and is followed
only to a request that still holds that lease. A history entry records the
request's sequence, and forgetting it, or deleting its project, removes the
record only while it is that generation. The waiting sweep acts on the stored
request only while it is the waiting generation its row names. Tests check
all of these references against the whole ephemeral state after every
applied command, in both directions: every waiting, priority and fit-index
row is a live waiting request of the generation and sequence it was written
for, a scope is ranked exactly while it has waiting requests and its waiting
usage counts them, and a lease under notice names a hold recorded on its node
that lists it. The domain tests run the check after each command, and the
in-memory store runs it after every proposal in test and fixture builds,
which covers the daemon's HTTP tests. Notices last 15 seconds plus the issuer margin
or until the original lease deadline, whichever comes first. The assignment
must still pass revision, quota and capacity checks.

### Command identities

Every command and query in the ephemeral and cluster-preemption set, with the
identities it carries and the ones apply checks against current state. A
command that targets a hold or one of its notices carries the hold ID and is
checked against the current one, and only while that hold is in force at
the commit time. Lifecycle commands from hosts and control have no HTTP route
in this package; control and hosts propose them to the store. Authentication,
authorisation and the actor guards run first: host reports must come from an
active node, and control commands from an active node with the control role.
None of these reads the request. Every receipted command then replays its
recorded outcome by operation ID, before the generation binding and any check
below.

| Command or query | Surface | Carries | Checks before acting |
| --- | --- | --- | --- |
| `SubmitEphemeral` | `PUT …/ephemeral-requests/{id}` (`submitEphemeral`) | project, client request ID, spec | Same ID and body returns the current record, another body `ephemeral_intent_conflict`; a new record gets a new generation |
| `CancelEphemeral` | `PUT …/cancel` (`cancelEphemeral`), body `generation` | project, request ID, generation | Generation. A waiting request withdraws its own hold, reached only through the trigger index: the reference resolves by node and hold ID, the hold must be in force and its trigger must name this generation; an expired hold is left to the sweep |
| `RenewEphemeral` | `PUT …/renew` (`renewEphemeral`), body `generation`, `ttlSeconds` | project, request ID, generation, deadline | Generation, running state, lease and policy limits |
| `ReleaseEphemeral` | `PUT …/release` (`releaseEphemeral`), body `generation` | project, request ID, generation | Generation, running state. Ends the lease, under notice or not; a hold never acts on an ended lease |
| `SetEphemeralPolicy`, `SetEphemeralCeiling` | `PUT …/ephemeral-policy`, `PUT …/ephemeral-ceiling` | scope | The scope exists; no request, lease or hold |
| `AdmitEphemeral` | control | project, request ID, generation, node actor, ledger revision, new lease ID | The recomputed fair candidate (project, request ID, generation, node actor and ledger revision) must equal the carried one, else `ephemeral_admission_changed`. The new lease ID is checked separately: it must not already name a reservation (`assignment_already_reserved`). Consumes the node's hold only while it is in force and its trigger is this generation; it does not name a hold, because such a hold exists only to let this admission through |
| `ReadyEphemeral` (host acknowledgement) | host | project, request ID, generation, lease ID | Sender is the active node incarnation the lease names, generation, lease ID |
| `FailEphemeral`, `DestroyEphemeral` (host reports) | host | project, request ID, generation, lease ID | As `ReadyEphemeral`. A failure ends a lease under notice without acting on the notice |
| `ExpireEphemeral` | control | project, request ID, generation | Generation and committed deadline. A waiting request withdraws its own hold as `CancelEphemeral` does |
| `NoticeEphemeralPreemption`, priority trigger | control | project, request ID, generation | Generation, waiting, organisation active, quota fits. Returns the hold: node, hold ID, expiry and notices, each with generation, lease ID and hold ID |
| `NoticeEphemeralPreemption`, failover trigger | control | node actor, workload ID, ledger revision, placement shape | Node incarnation current, workload not yet placed; then an in-force hold on the node for the same node actor, workload and shape (any revision) is returned as is; only a new hold checks the ledger revision. Returns the hold as above |
| `CancelEphemeralPreemption` (failover withdrawal) | control | node actor, workload ID, **hold ID** | Node incarnation current; the hold ID must be the hold recorded on the node and in force, else an empty no-op outcome; that hold must be the workload's failover hold, else `not_found` |
| `FinishEphemeralPreemption` | control | project, request ID, generation, lease ID, **hold ID** | Generation, lease ID, the lease's current notice was issued by this hold ID, notice deadline reached, and that hold is still recorded on the lease's node and in force; else `ephemeral_transition` |
| `Assign` (failover placement) | scheduler | node actor, ledger revision, workload ID, placement shape | Ledger revision, workload not yet placed. Refused with `unavailable` while another trigger's hold is in force on the node. Consumes the node's hold only while it is in force and its trigger is this workload and shape; like admission, it does not name a hold |
| `SetPlacementHold` with `fenced` | control | node actor, ledger revision | Ledger revision. Fences each lease by lease ID through the assignment index, followed only to a request that still holds that lease on that node |
| `Unassign` | scheduler | node actor, ledger revision, workload ID | Refused with `ephemeral_transition` for an ephemeral lease |
| `AdvanceClock` sweep | control | expected clock | Hold expiry follows a deadline row to its hold by node and hold ID; history follows an entry by sequence; the waiting sweep acts only on the generation and sequence its row names |
| `Delete` of a project | owner | project | No waiting or held usage; each history entry removes its record only at the recorded sequence |
| `PlanEphemeralAdmission` | control | none | Returns the project, request ID, generation, node and ledger revision that `AdmitEphemeral` must carry. Skips nodes held for another trigger while that hold is in force |
| `PlanPlacement` | scheduler | workload ID, placement shape | Workload not yet placed; skips each node whose in-force hold names another workload or another shape. Returns the placement decision |
| `listEphemeral` | `GET …/ephemeral-requests` with `cursor` and `limit` | project, page cursor | A page of current records, each with its generation; no host, hold or queue identity |
| `getEphemeral` | `GET …/ephemeral-requests/{id}` | project, request ID | The current record, with its generation; no host, hold or queue identity |
| `explainEphemeral` | `GET …/ephemeral-requests/{id}/placement` | project, request ID | A coarse fit result (`fits` and a reason), counting a hold only while it is in force and not this request's own; no node, hold or queue identity |
| `EphemeralPolicy`, `EphemeralCeiling`, `getEphemeralQueue` | `GET` policy, ceiling and queue resources | scope | Aggregates only |

The scheduler owns the failover reserve rule, and admission uses it
unchanged. A non-preemptible environment may not occupy the reserve: it must
fit within the ephemeral budget less the reserve. Preemptible environments
may use the reserve, because failover can reclaim it. Only a failover claim
borrows from the reserve, and the borrowed part stays charged to the
ephemeral bucket until that reservation is released
(`CapacityLedger::usage`). Whether borrowed reserve should be reclassified
as permanent capacity before release is still open. The failover package
decides when to invoke this entry point and must confirm fencing before
retrying an uncertain workload elsewhere.

Fencing a node's leases reads and writes each affected quota scope once,
however many leases share it. The work is linear in the number of leases on
the node plus the number of their distinct projects and organisations, and a
test counts the writes.

## API and credentials

The API adds 14 operations. Under a project, `ephemeral-requests` supports
list, submit, read, placement explanation, cancel, renew and release.
Submission optionally specifies `queueTtlSeconds`, which defaults to the
effective queue lifetime limit. Cancel, renew and release carry the
request's `generation` in the body. Renewal also specifies `ttlSeconds` of
remaining time at apply and must extend the current deadline within the
existing lease and policy limits. A new submission returns the resource
with HTTP 201 even when its state is refused. Project owners and members may
submit and act on leases. Viewers may list, read and see placement readiness.
A project key can independently carry `ephemeral:use` for these operations.
The existing watch grant is separate. Foreign projects and missing requests
are indistinguishable to a caller without access. Placement explanations
show fit or a coarse blockage. Tenant responses omit host identity, queue
position and other tenants' names, IDs, counts and policy. A fit result reveals whether
the cluster can place that shape at the instant of the read. An organisation
quota refusal can reveal that the caller's own organisation lacks capacity
under its policy. Neither observation includes another organisation's usage. Operators can read
only the aggregate committed waiting count through `GET /ephemeral-queue`.
Organisation and project owners read and write their respective
`ephemeral-policy` resource. Operators read and write each organisation's
`ephemeral-ceiling`.

The submitter can claim a lease key when its request is admitted. Capability
access uses that key after the environment is ready. The key expires with
the committed deadline or when the lease ends. [Lease capability routes](capabilities.md#lease-capability-routes)

The ephemeral queue first used SQLite schema and state format 9, Raft
format 6 and snapshot format `CNVSNP04`. Schema and state format 36, Raft
format 33 and snapshot format `CNVSNP28` combined the permanent resource
model with lease-key records and one-time claim receipts. Schema and state
format 37, Raft format 34 and snapshot format `CNVSNP29` add permanent
reconcile records. Schema and state format 38, Raft format 35 and snapshot
format `CNVSNP30` carry these records forward for control replication. Volume
records extend the formats to schema and state 39, Raft 36 and `CNVSNP31`.
Schema and state 40, Raft 37 and `CNVSNP32` add control membership intents,
effects, receipts and trust evidence.
Schema and state 41, Raft 38 and `CNVSNP33` add service replica health,
retiring replica spans and restart streaks.
Schema and state 42, Raft 39 and `CNVSNP34` add leaf pins, endpoint updates,
departing-voter dispositions, domain-effect versions and trust archives.
Schema and state 43, Raft 40 and `CNVSNP35` add leader-proven internal
commands, renewal confirmations and the loss prefix hold.
Schema and state 44, Raft 41 and `CNVSNP36` add protected executions.
Schema and state 50, Raft 47 and `CNVSNP42` persist hostname claims and certificate orders.
Schema and state 49, Raft 46 and `CNVSNP41` persist ingress delegations, claims and attachments.
Schema and state 48, Raft 45 and `CNVSNP40` persist project network allocations.
Schema and state 47, Raft 44 and `CNVSNP39` bound container admissions to the
launch digest and record proven absence. Schema and state 46, Raft 43 and
`CNVSNP38` added host observations.
Schema and state 45, Raft 42 and `CNVSNP37` added remote placement and issuer margins.
Earlier markers are refused. The command envelope stays
at 2 and the outcome envelope at 1.
