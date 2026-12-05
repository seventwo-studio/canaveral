# Node lease protocol

These are the phase 1 ordinary failover checks. The protocol is specified by
[Authority.tla](Authority.tla) and [Timing.tla](Timing.tla). Their interface is
a serialized, current-term commit and a conservative no-commit interval for
each blocking certificate. Loss transfers ownership. The old workload must
already be physically stopped at that point, even if the replacement has
yet to start.

## Rules

1. **Authority.** A control decision consumes a fresh, expiring,
   current-term majority round. For a renewal, open the round after receipt
   of the specific heartbeat. Count each voter once. Acknowledgements and
   their delivery are separate events. Elections fence older rounds at the
   commit boundary, even when the previous leader still receives heartbeats.
2. **Promises.** A controller observing no majority can promise on a
   host challenge. Before sending the reply it reserves itself against
   acknowledgements through the challenge's latest usable expiry **plus
   forced stop**. A controller that has acknowledged a round cannot promise
   while the round could still commit. Reservations and retirement survive
   controller restart. Locally releasing an acknowledgement requires
   expiry or durable evidence that the round has committed or been fenced.
   A host may carry an already running workload past its ordinary expiry
   only while one challenge has concurrent valid promises for at least half
   the voters of its list. One of two suffices, one of three does not. A
   singleton controller is its own majority and cannot promise. Loss of
   contact with every voter eventually exhausts every usable lease.
3. **Membership.** Require separate old and new majorities to enter joint
   membership, commit while joint, and finalise. Keep counting old promises
   while joint. The voters acknowledging finalisation durably seal their
   old promise authority before finalisation can commit. Sealing must obey
   any outstanding reservations. After finalisation an unsealed removed
   controller can still answer a stale host, but the unsealed voters cannot
   supply an old blocking set. A host never adds votes from different views
   or challenges together.
4. **Host deadline.** Bind the reply to its request, incarnation and
   original monotonic send time. An authenticated reply is single use and
   may extend the deadline only while its original send-time window is
   open. A late request may conservatively delay loss on the leader, even
   when its reply is useless to the host. A host never cancels a forced stop
   already in progress. A shutdown or sleep is a separate transition from
   expiry. A normal wake leaves the workload paused until admission passes.
5. **Control deadline.** The model uses integer real ticks. Host and
   control clocks independently advance one or two local units per tick,
   including while asleep. For a host duration `D` and forced-stop bound
   `S` ticks, a control clock waits at least `2 × (D + S)` local units
   from receipt. This covers the slowest host and fastest control clock.
   The same ordinary wait begins on election and at re-establishment
   after a detected loss of authority. A decision still needs a fresh
   quorum when a split is too brief to be detected. A voter can implement
   the promise hold conservatively using the same conversion from issue,
   since the host's challenge predates issue. Authority uses the resulting
   intervals in real ticks, with the shared challenge at tick zero.
6. **Maintenance.** First receive the request, then commit a durable hold,
   then send the extended lease. A planned shutdown waits for affected
   hosts to acknowledge installation. Loss checks the hold using the longer
   duration, with the same drift and stop conversion. A successor or
   leader that regains authority restarts the full wait for that hold.
   A crash before commit gives the host no extension. A crash after
   commit but before delivery preserves the hold, even if the old host
   stops on its prior deadline.
7. **Admission.** Promises cannot start a stopped workload. The host needs
   a usable ordinary or maintenance grant and must apply the missed
   revocation before readmission to execution and mesh forwarding. The
   return profile deliberately lets the old host act on stale assignment
   knowledge, so its local lease and revocation checks must suffice.
   Changing incarnation invalidates the prior local lease and its pending
   replies. A process that is hung cannot renew or admit, but the independent
   watchdog still completes its stop.

The two projections separate quorum ordering from clock combinations.
`QuorumExclusion` shows that a blocking set intersects every eligible quorum,
and that interval reservations keep an intersecting voter from acknowledging
a usable round. A finalisation quorum also intersects every old blocking set,
so after finalisation an old view cannot renew its certificate. This covers
the `Timing` assumption that loss cannot commit before a carried workload's
certificate deadline plus its stop tail. Without a certificate, clock bounds
and the ordinary or maintenance hold cover the latest possible local stop.
`NoReplacedRunner` counts both running and forced-stop-in-progress as running.
`SingleRunner` checks that the replacement and old workload never overlap.
`CarryStaysRunning` checks that a valid blocking certificate keeps the workload
running in the promise profile.
`FreshReply`, `CurrentRevocations`, `RetiredView` and `TermFence` check the
admission, membership and term conditions. These are safety checks. There are
no fairness assumptions or liveness properties.

## Run the checks

Use Java 21 and POSIX shell. The script downloads the official TLA+ v1.8.0
tools JAR to `.cache/` and verifies the pinned SHA-256 on every run. TLC runs
breadth-first, with two workers and a 1 GiB Java heap. It checks stuttering
specifications, with deadlock detection disabled because the horizon
deliberately ends time progress. The script removes its temporary state
directories. Run from the repository root.

```sh
models/lease/check.sh fast
models/lease/check.sh full
models/lease/check.sh one Joint Authority none pass
models/lease/check.sh one Timing Timing none pass
LEASE_TRACE=1 models/lease/check.sh one Three Authority release-ack QuorumExclusion
LEASE_TRACE=1 models/lease/check.sh one Joint Authority none NoJoint NoJoint
```

For each individual success use `one NAME MODULE none pass`. For each mutation
use `one NAME MODULE MUTATION INVARIANT`. For a reachability witness use
`one NAME MODULE none INVARIANT INVARIANT`, appending the named impossibility
predicate to the otherwise passing configuration. A negative check only
succeeds when TLC produces an invariant counterexample with the specified
name. `LEASE_TRACE=1` prints its trace. Witnesses and mutations stop at their
first matching violation.

### Bounds and measurements

Authority configurations have three elapsed ticks, one host challenge, one
election and at most one round in each term and membership phase. The challenge
expires at tick two and the reservation at tick three. A round has four ticks.
The stable memberships are `{1}`, `{1,2}` and `{1,2,3}`. Joint changes
`{1,2,3}` to `{2,3}`. Packet loss is omission, delivery is independently
scheduled and idempotent, and the outbound-only state blocks ack delivery
until healed. These abstractions permit arbitrary directed delay and drop
orders within the bound. A silent or restarted voter makes no exception to
its durable reservation.

Timing configurations have one old host, one possible replacement,
one renewal, and one stop tick. Ordinary and maintenance durations are two
and three local units respectively. `Timing` varies term, reachability,
host crash, daemon hang and sleep. Its request can first be sent at tick
zero, one or two, and can complete later. `Maintenance` varies control
failure before and after commit and permits an acknowledged planned outage.
`Return` permits one incarnation change and one missed revocation.
`Promise` lets an existing workload use one abstract blocking certificate.
The wide cases increase the tick horizon of the corresponding fast case.

Measured on Apple Silicon with Java 21. Every passing configuration
exhausted its queue. TLC reports whole seconds.

| Configuration | Tick horizon | Generated | Distinct | TLC time |
| --- | ---: | ---: | ---: | ---: |
| One | 3 | 4,639 | 1,778 | <1 s |
| Two | 3 | 164,007 | 62,602 | <1 s |
| Three | 3 | 5,032,113 | 1,577,660 | 5 s |
| Joint | 3 | 13,440,921 | 4,248,524 | 15 s |
| Timing | 4 | 6,243,395 | 1,518,580 | 7 s |
| Maintenance | 5 | 4,268,446 | 1,111,918 | 5 s |
| Return | 5 | 1,516,488 | 469,764 | 2 s |
| Promise | 5 | 236,029 | 106,630 | <1 s |
| TimingWide | 6 | 60,550,175 | 13,320,964 | 66 s |
| MaintenanceWide | 7 | 32,020,878 | 7,649,262 | 37 s |

The fast portion of the full invocation took approximately 54 seconds
wall time, including all 10 mutations and 20 reachability witnesses.
The full invocation took 2 min 38 s wall time.

### Reachability

TLC finds the following traces with the unmodified rules. The names are
intentionally false impossibility predicates used to request the traces.

| Architecture case | Configuration and witness |
| --- | --- |
| 1. Staggered acknowledgements and promises | `Three / NoStagger`: distinct voters issue promises at different ticks, and acknowledgements arrive across ticks before a commit. |
| 2. Clock skew and forced stop | `Timing / NoSlowStop`: a slow host is still stopping while the fast control clock has reached the unpadded lease threshold. |
| 3. Membership and stale host list | `Joint / NoJoint`: an old majority is reachable in the joint phase without a new majority. `Joint / NoRemovedPromise`: a removed voter can answer a stale challenge after finalisation. |
| 4. Delayed renewal, replay and incarnation | `Return / NoLateReply`, `NoDuplicate`, `NoReincarnatedReply`: a round opens after receive, a delayed grant can expire, a consumed reply can replay without effect, and a pending reply survives an incarnation change. |
| 5. Deposed leader | `Three / NoDeposedHeartbeat`: the old endpoint has cached votes and receives a heartbeat after election. |
| 6. Maintenance overtaken by control failure | `Maintenance / NoUncommittedCrash`, `NoUnseenCommit`, `NoMaintenanceStop`, `NoPlannedDown`: interruption before commit, committed reply still in flight, extended deadline reaching forced stop, and acknowledged planned outage. |
| 7. Revocation missed while expired | `Return / NoMissedRevocation`: a fresh grant is installed while the host is still idle with an unapplied revocation. |
| Other required cases | `Two / NoTwoNodePromise`, `Promise / NoPromiseCarry`, `Three / NoFlap`, `Timing / NoReplacement`, `NoWakeAfterDeadline`, `NoHungStop`, `NoHostCrash`. |

### Negative checks

| Configuration | Mutation | Violated invariant and reason |
| --- | --- | --- |
| Three | `release-ack` | `QuorumExclusion`. An acknowledged voter promises before the round commits. |
| Joint | `unsealed` | `RetiredView`. A stale view assembles blocking promises after finalisation. |
| Three | `deposed` | `TermFence`. Cached votes let the old endpoint decide after election. |
| Timing | `no-leader-wait` | `NoReplacedRunner`. A successor marks the host lost before its prior grant is exhausted. |
| Timing | `no-margin` | `NoReplacedRunner`. An unpadded fast control clock marks the host lost too early. |
| Timing | `no-stop-tail` | `NoReplacedRunner`. Drift compensation alone leaves an overlapping forced stop. |
| Maintenance | `forget-maintenance` | `NoReplacedRunner`. The ordinary wait can end while the extended grant is still active. |
| Return | `receipt-clock` | `FreshReply`. A reply past its original deadline installs a fresh receive-time window. |
| Return | `ignore-incarnation` | `FreshReply`. The old incarnation's reply extends a new incarnation's lease. |
| Return | `skip-revocations` | `CurrentRevocations`. A host resumes before applying the revocation it missed. |

## Limits and follow-up

The checks are exhaustive for these finite projections, with TLC's normal
state fingerprinting. They are not an unbounded proof or an executable Raft
implementation. Authentication, term election, the atomic quorum commit,
durability, assignment reconciliation, and verified storage and mesh
exclusion are interfaces to implement and test. Network delivery and
watchdog completion are abstract events, with no Byzantine failures,
multiple concurrent host challenges, or native scheduling or sleep tests.
A node wholly frozen outside the supervisor's control and direct internet
effects are outside the model. The checked topology has a possible
replacement on another machine. It does not model arming on a single
machine or enforce real-time D30 defaults.

**Recovery-epoch follow-up.** Model recovery by approval, concurrent recovery
attempts, durable survivor surrender, epoch fencing and cross-epoch rejoin
before phase 1 acceptance. An operator declaring a live machine down
remains the explicit exception to ordinary failover safety. This model
covers same-epoch incarnation fencing. It does not model recovery approval,
recovering the cluster state from backup, or reconciliation of old volume
copies.
