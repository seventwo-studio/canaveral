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

Organisation owners set their organisation's policy. Project owners set
their project's policy within the organisation's limits. Each policy sets
separate waiting and held quotas for count, CPU, memory, disk and GPU memory.
Both policies must allow size, lifetime, image source and network access.
The default count limits are 100,000 waiting and 1,024 held per scope, with
each resource dimension bounded by the largest exact JSON integer. The
maximum lifetime is 24 hours. An edit that would reduce a quota below current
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
| `destroyed` | The assigned node confirms a terminal lease is gone, or control confirms fencing | Returns quota and capacity once |

Refusal reasons are `ephemeral_quota`, `ephemeral_policy_denied` and
`ephemeral_unsatisfiable`. Submission checks current waiting usage and
whether the request could fit an empty held quota. Admission checks current
held usage. A request charges waiting quota until admission, cancellation
or expiry commits. An admitted request charges held quota until confirmed
destruction or fencing. Fencing clears reservations, assignment indexes and
held quota in the same commit, recording the terminal reason or `expired`
for a live lease. It also marks the lease as fenced.

The daemon or trusted controller stamps commands with server time in seconds.
Apply takes the maximum of that value and the replicated clock. The admission
commit sets the lease deadline from its duration. Renewal needs a strictly
later deadline, a still-live lease, and room under both the original and
current lifetime bounds measured from admission. Ready and renewal have no
grace period. Expiry compares the committed time with the current recorded
deadline. The domain has no timer. A later host supervisor must enforce
deadlines and reconcile destruction even when control is unavailable.

## Fair admission

Control reads `PlanEphemeralAdmission` and proposes `AdmitEphemeral` with
the returned project, request, node and ledger revision. Apply calculates
the candidate again and invokes the scheduler's assignment checks in the
same transaction as the quota changes. A different candidate or revision
returns `ephemeral_admission_changed`.

Among requests that are within policy and quota, admit the first one that
fits. Order by organisation work, organisation admissions and organisation
ID, then by project work, project admissions and project ID. Within that
project, higher effective priority is first, then the original submission
sequence. A request gains one priority level every eight admissions in its
project, up to 7. A priority-0 request reaches level 7 after 56 such
admissions and then precedes all newer submissions in its project. Skip
requests that cannot currently fit so a large request does not idle capacity.

Charge both the project and its organisation the sum of CPU rounded up to
100 millicores, memory and GPU memory each rounded up to 64 MiB, and disk
rounded up to 1 GiB. Every admitted request costs at least one unit. Splitting
the same resources cannot reduce the total charge. Organisation service is
charged once per admission regardless of how many projects it has. An empty
scope joining the queue starts at least at the parent's last recorded service
floor. For continuously eligible organisations of equal cost starting with
equal service, each gets a turn within N admissions for N organisations. If
its P projects likewise stay eligible and equal, each gets a turn within
N × P admissions. With unequal charges, equal starting service stays within
one maximum request charge among continuously eligible peers. Requests
that cannot fit, or continually lose eligibility, have no admission bound.

The waiting index is scanned in pages of 512, using one placement snapshot.
The regression fixture checks 100,000 requests across 1,000 projects against
an eight-second bound in the in-memory apply implementation.

## Preemption

Control can request notice for a higher-priority waiting request or for
permanent failover on a named node. A waiting request must still be within
policy and held quota before control starts notice. If the incoming workload
already fits or would fit after work already ending leaves, no new notice is
needed. For each eligible host, try live preemptible leases from lowest
priority to highest, then by lease ID. Higher-priority admission can only
take leases with strictly lower base priority. Restore each redundant
candidate and retain a set where restoring any chosen victim blocks
placement. Choose the fewest victims among these per-node sets, then the
lowest node ID. This is inclusion-minimal with deterministic priority
precedence. Notice lasts 15 seconds or until the lease deadline, whichever
comes first. Notice and completion leave the reservation in place. A later
admission still has to win the fair order and pass the placement checks.

The existing single scheduler function still owns the failover reserve
rule. Non-preemptible ephemeral workloads can use the reserve today.
Reclassifying borrowed reserve stays open. The failover package decides
when to invoke this entry point and must confirm fencing before retrying
an uncertain workload elsewhere.

## API and credentials

Under a project, `ephemeral-requests` supports list, submit, read, placement
explanation, cancel, renew and release. A new submission returns the resource
with HTTP 201 even when its state is refused. Project owners and members may
submit and act on leases. Viewers may list, read and see placement readiness.
A project key can independently carry `ephemeral:use` for these operations.
The existing watch grant is separate. Foreign projects and missing requests
are indistinguishable to a caller without access. Placement explanations
show fit or a coarse blockage. Tenant responses omit host identity, queue
position and other tenants' names, IDs, counts and policy. Operators can read
only the aggregate committed waiting count through `GET /ephemeral-queue`.
Organisation and project owners read and write their respective
`ephemeral-policy` resource.

A lease key remains deferred. It needs a distinct credential bound to the
lease ID with its own verifier and target-capability grants, checked against
the live lease on every use. The key must become invalid at the lease
deadline or terminal transition, including fencing. The capability service
must settle one-time secret delivery and recovery before issuing it.
A project key may manage leases through its grant and cannot serve as the
credential for an individual environment.

This package uses SQLite schema and state format 10 and Raft format 7.
Earlier prototype stores are refused before replay. The command envelope
stays at 2 and the outcome envelope at 1.
