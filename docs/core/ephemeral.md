# The ephemeral queue and leases

A request ID belongs to one project. A PUT with the same ID and body returns
the current request. A different body returns `ephemeral_intent_conflict`.
Replaying the same operation ID returns its recorded outcome, which may be
older than the current request. No command in this package starts or stops
an environment.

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
each resource dimension bounded by the largest exact JSON integer. The nominal
maximum lifetime and queue horizon each default to 24 hours and may be set lower. An edit that would reduce a quota below current
usage fails. Changes to image, access and size rules apply to new requests
and admission of queued requests. Changes to lifetime also constrain
renewal. Existing lease deadlines remain valid.

| State | How it is reached | Capacity |
| --- | --- | --- |
| `waiting` | A valid submission fits both waiting quotas and could fit a configured node when empty | Charges waiting quota |
| `refused` | Policy forbids the request, either quota would prevent queuing or eventual admission, or no configured empty node could fit it | None |
| `cancelled` | The client cancels a waiting request before its queue deadline | None |
| `deadline_passed` | The queue deadline is already past at submission, or control expires a waiting request at or after its deadline | None |
| `admitted` | Control commits the current fair candidate and the expected ledger revision | Holds quota and capacity |
| `ready` | The assigned node incarnation confirms readiness before the lease deadline | Holds quota and capacity |
| `preemption_notice` | Control selects a preemptible lease and records its notice deadline | Holds quota and capacity |
| `released` | The client releases an admitted, ready or notified lease | Holds quota and capacity |
| `expired` | Control expires an admitted, ready or notified lease at or after its lease deadline | Holds quota and capacity |
| `preempted` | Control completes the notice at or after its deadline | Holds quota and capacity |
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
A replicated store uses the leader-command path to commit a tick for the
exact stable single-voter revision and leadership term. Ordinary and forwarded
replicated proposals cannot advance the clock. The driver discards the prior
monotonic interval when its authority changes.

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

With multiple voters the clock stands still, including when quorum remains
healthy. Multi-voter clock advancement is a separate protocol. Leases,
sessions, setup credentials, join tokens, preemption holds and notices do not
expire during that interval. Receipt retention also stops. Refusal windows
do not reopen. The daemon
returns `ephemeral_clock_unavailable` (503) for submissions, renewals and
placement explanations while the store cannot advance time. Reading existing
requests, cancelling and releasing work remain available when the store can
provide its usual consistency guarantees.

A host may report a failed, already-gone environment as destroyed with
`lease.endedAs = failed`. The same command releases the ledger and quota.
Admitted leases can end before readiness. Fencing can go straight to
destroyed. A premature destruction rejection is receipted. Once the lease
has ended, the host uses a new operation ID and should reuse that ID if it
retries the same successful report.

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
memory rounded up to 64 MiB each, and disk rounded up to 1 GiB. Work counters
saturate. Each admission charges at least one unit, and splitting cannot
reduce the charge. When selected, every scope accounts from at least its
parent's service floor, even if it kept an unplaceable request waiting.
It can catch up at the next turn, without collecting credit for every
admission it missed. Equal-charge continuously fitting peers starting at
equal service get a turn within N and N × P admissions respectively. With
unequal sizes, the comparison is work: a maximum one-request charge separates
continuously eligible peers starting at equal service. The equal-charge
turn bound does not apply to unequal charges or temporarily blocked requests.
The generated regression prints its seed, which can be replayed with
`CANAVERAL_EPHEMERAL_FAIRNESS_SEED`.

For a project with W waiting requests in S distinct fit groups, one admission
checks at most S groups against eligible nodes and reads at most W FIFO rows.
FIFO reads normally stop after one live head per fitting group and can skip
expired heads awaiting collection. A non-fitting group reads no FIFO rows,
regardless of its depth. For each organisation visited, its waiting count caps
the sum of W across its projects, and each project's waiting count caps its
own contribution. Across organisations, add those bounds for each visited
scope, plus the node scan and reserved-trigger checks. Both count limits are
at most 100,000 per scope. The fit index is persistent and updated in the
same transaction as the queue. The bounded waiting sweep backfills older
format-8 queues. Projects being backfilled use their original priority index
until their fit index is complete. Tests count group and request reads with
1,000, 10,000 and 100,000 blocked requests and measure the first 10,000
admissions from 100,000 fitting requests across 1,000 projects.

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
`unavailable` and issues no notice. A successful command returns the selected
leases with project, request and node identities and notice deadlines. It
holds the node for 60 logical seconds plus the issuer margin, bounded by the
request's queue deadline. Failover identifies the workload, placement shape
and ledger revision. During the hold, only that trigger may reserve on the
node. Confirmed destruction still precedes capacity reuse.

Cancelling a waiting trigger or withdrawing a named failover restores notices
that have yet to finish. Hold expiry does the same. Notices use a nominal 15 seconds plus the issuer margin,
bounded by the original lease deadline. The assignment
must still pass revision, quota and capacity checks.

The existing single scheduler function still owns the failover reserve
rule. Non-preemptible ephemeral workloads can use the reserve today.
Reclassifying borrowed reserve stays open. The failover package decides
when to invoke this entry point and must confirm fencing before retrying
an uncertain workload elsewhere.

## API and credentials

Under a project, `ephemeral-requests` supports list, submit, read, placement
explanation, cancel, renew and release. Submission optionally specifies
`queueTtlSeconds`, which defaults to the effective queue lifetime limit.
Renewal specifies `ttlSeconds` of remaining time at apply and must extend
the current deadline within the existing lease and policy limits. A new submission returns the resource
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
`ephemeral-policy` resource.

A lease key remains deferred. It needs a distinct credential bound to the
lease ID with a non-reusable lease identity, its own verifier and target-capability grants, checked against
the live lease on every use. Compute its expiry as the earlier of the issuer
deadline and its parent lease deadline. The key must become invalid at the
lease deadline or terminal transition, including fencing. The capability service
must settle one-time secret delivery and recovery before issuing it.
A project key may manage leases through its grant and cannot serve as the
credential for an individual environment.

This package uses SQLite schema and state format 26 and Raft format 23.
Replication uses snapshot magic `CNVSNP18`, frame magic `CNVG` and TLS ALPN
`canaveral-store/16`.
Earlier prototype stores are refused before replay. The command envelope
stays at 2 and the outcome envelope at 1.
