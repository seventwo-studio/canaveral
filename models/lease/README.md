# Lease proof layers

Phase 1 acceptance is pending. The old commit service read live peer
terms and rejected inherited entries at commit time. That service has
been removed. The current model separates the protocol obligations by
the evidence each participant can actually obtain.

| Layer | Evidence |
| --- | --- |
| [RaftLease](RaftLease.tla) | **Scripted witnesses.** A proposal is an immutable log entry. A replica durably stores an AppendEntries suffix after matching the predecessor. An elected successor appends a barrier in its own term and commits the prefix through that barrier using its locally received replication matches. Application walks that prefix unconditionally. |
| [ReservationKernel](ReservationKernel.tla) | **Proven by finite induction** for the three-to-two voter change and checked base and step for the stable two-voter case. The contract projects any authentic Raft loss certificate into scoped durable storage evidence for the same unresolved slot. It overapproximates the attainable quorums by allowing any quorum of that historical evidence to choose the loss. |
| [PinProof](PinProof.tla) and [LossPins](LossPins.tla) | **Proven by finite induction** for two target hosts, logs of length at most two and three term values. Local overwrite cannot release a pin. The exact merge, fresh-loss detection, and storage/application pin functions are used by the executable Raft layer. |
| [HostTiming](HostTiming.tla) | **Proven by finite induction** at both checked clock ratios, for one grant and the finite clock domains below. The composed controller, host, pause and watchdog check establishes a proposal-time stop permit. The continuous timing formula has a separate arithmetic check. |
| [PromiseTiming](PromiseTiming.tla) | **Proven by finite induction** for one challenge on the wide clock lattice. A voter starts its local hold when signing. For the upper bound, the host may use the promise deadline from the earlier challenge send. |
| [StoreRefinement](StoreRefinement.tla) | **Proven by finite one-step enumeration** for the shared follower-write primitive, starting in arbitrary pending kernel states. Concrete append/election and membership protocol composition remains open. |
| [RecoveryProof](RecoveryProof.tla) | **Proven by finite induction** for fixed, genuinely fenced two- and four-voter rosters, including one authenticated joint cut. Real time bounds old execution independently of recovery. Each candidate waits on its own elapsed clock before seeding. |
| [DecisionRefinement](DecisionRefinement.tla) | Arbitrary-state commit, conflict and local application for one immutable epoch/index key. |
| [JointTiming](JointTiming.tla) | Exhaustive fixed-rate endpoint check for three independent voter clocks and a single joint-membership carry. |
| [EpochAdmission](EpochAdmission.tla) | Exhaustive receiver-boundary replay check against `Guarantee` using versioned authenticated input classes. |
| [AdapterAdmission](AdapterAdmission.tla) | Exhaustive local enabledness and replay-fencing check for a two-target retryable adapter. |
| [RecoveryEpoch](RecoveryEpoch.tla) | **Scripted witnesses.** These exercise waiting, the race, snapshot selection, old-epoch refusal and the return to a recovered voter set. Promotion represents an authenticated committed membership update in the new group. No recovered-group Raft admission refinement is proved. |

These files contain no failover runtime code. The assumptions between layers
are part of the proof statement. Neither the inductive checks nor the
scripted Raft projection prove the entire runtime implementation. File
links in this README refer to the model sources beside it.

`Guarantee` counts physical execution through the stop tail. Only one
host may execute, and only the committed placement may retain physical
execution once replacement is authorised. In the fixed-slot kernel this
is equivalent to excluding old execution once the loss is chosen, even
before application. In recovery, competing seeded groups and their starts
must respect the old physical execution window and the one-survivor-set
authority contract.

## Raft boundary and inherited entries

A fresh lease-sensitive entry is appended only after the leader applies
its complete local prefix. A grant carries the original authenticated
host timestamp and its application records a local conservative cutoff.
A fresh loss waits at append time from the later of its installation
anchor and that applied grant cutoff. A successor may append a no-op
over an inherited suffix before applying it. It commits that current-term
index and inherits the preceding granted or loss entries. It does not
recompute a lease wait or look at another voter's term before committing
or applying the inherited entry.

A loss pin is durably attached to the logical index before the append
acknowledgement. Self-storage at the leader has the same promise gate
as follower storage. It is the authenticated, **committed application
at that index** that clears the pin. A local conflicting splice, a new
term, a round timeout and a crash do not. This permits an inherited
loss to be applied safely without assuming that Raft can veto it at
commit time. Losing future quorum after replicating it is irrelevant
to that application.

`EarlyMajority / legacy-gates` reproduces the old early-storage and
expiring-hold mechanism. A successor inherits the loss and overrides
a still-running workload. `InheritedMinority / timed-pin` is stronger.
An old controller has correctly waited before storing a minority
loss. The physical holder pivots between promises while the old
entry is unresolved. A successor commits the inherited loss after
the second voter is able to store it. The lost pin permits actual
overlap. With durable pins the second promise is rejected and the
inherited loss is still able to apply safely once the old execution
has stopped. `GrantRace` and `InheritedGrant` cover an applied grant
cutoff and a grant inherited under a barrier. Removing the applied
grant cutoff permits a loss while that grant remains physically live.

D31 now scopes a pin to the subject of the loss. One replica can
retain several `(index, subject)` pins across conflicting splices.
A reservation also belongs to one target host. It cannot block a
write solely because the reply concerned another host.
`TargetPin` witnesses unrelated continuation and expiry of the
target's own authority while the pin remains unresolved. The
`global-pin` variant prevents that unrelated continuation.
`ThreeBlocking` counts signed answers from distinct voters to one
challenge on the fixed membership. One answer with three voters
allows a replacement race in the mutant.

A voter signs only when it lacks a fresh authenticated quorum
observation. The modeled observation is a term-bound round-trip
certificate with the original send timestamp, not a read of
links or remote terms. It may expire despite physical connectivity.
A prefix-only probe can obtain fresh evidence even while the next
suffix is deferred. Its acknowledgement cannot acknowledge the
deferred suffix. `MajorityDrain` witnesses this path and the renewed
stall when a voter is allowed to ignore fresh evidence.
A voter that misses these observations can renew the target's
reservation repeatedly. If all usable replication quorums include
such a voter, that loss and later entries behind the conflicting
index can stall. An accepting quorum that bypasses it can advance
the log. With uninterrupted fresh observations at the needed
voters, no further promises are signed there. The gate can clear
by the scaled hold after the last signature, given regular retry
and successful replication. A target with a pin can lose its
lease and stay down until the slot resolves via a majority or
recovery. An unrelated host can still carry through an eligible
voter during a minority. The model checks these local eligibility
conditions and scheduled witnesses. It does not prove network
liveness.

The prefix projection in `RaftProjection`, `GrantRace` and
`InheritedGrant` checks the reservation invariant on each state of
those **bounded scheduled** executions. It is not a machine-checked
trace refinement for all Raft schedules. In particular it fixes one
workload generation and does not refine dynamic Raft membership or
multi-group recovery. [Refinement obligations](refinement.md) gives
the remaining boundary the Rust implementation must satisfy.

The checked write projection maps a selected replica's pin bit and
historical store into one scope of the kernel while preserving all
other voters and the unrelated host's authority. It uses the same
merge, write gate and durable-pin functions as follower storage.
An unrelated store stutters. A fresh same-target store corresponds
to one kernel store. A leader's single atomic append and self-store
now corresponds to one kernel action as well.

The wire projection keeps the first attempted loss index stable through
an overwrite. It maps an uncommitted attempt to pending, a committed
conflict to aborted, a committed loss to chosen, and local application
of that loss to applied. Logical abort retires the abstract storage
certificate. Every replica keeps its physical pin until local
application resolves the committed position. `OverwrittenMinority`
now passes the action refinement on the original three-voter schedule.

`DecisionRefinement` checks commit, conflict and application from
arbitrary well-typed kernel states and local evidence for one
selected epoch/index. It uses the wire layer's shared stage and quorum
functions. A matched loss certificate must supply the required scoped
majorities. A conflicting certificate moves the stage to abort.
A replica's local apply removes only its pin at the selected key.
The check takes authenticated, exact-entry replication matches as
inputs. It does not derive those matches from elections or a wire log.

The largest unrestricted wire check has one voter, two hosts, three
entries and terms, five ticks and seven actions. It checks safety, log
agreement and step simulation of reachable states. `JointAbort`
exercises a joint entry committing over an earlier minority loss.
`JointBlocking` exercises both lists for commit and a new-list
blocking certificate. Removing the new-list quorum violates
`Guarantee`. The wire does not model final activation under seals.

The minimum missing composition is a matching-prefix induction per
entry. Useful steps are connect a wire ACK to an immutable
(epoch, index, entry, list), connect overlapping prefixes across
epochs and elections, then lift that evidence over adjacent indexes
and commit/apply batches. This would connect the arbitrary one-slot
and follower-write checks without increasing scheduled search depth.
The whole-wire arbitrary-state refinement remains open.

## Induction

TLC checks a base configuration with only stuttering after Init.
Each induction configuration instead initializes an arbitrary member
of its finite invariant domain, enables precisely one unrestricted
protocol step, then stutters. It checks `Inv` and `Guarantee` across
that edge. The generator is written with dependent domains rather than
filtering an enormous Cartesian product. The domains are the same
conjuncts as `Inv`, with one field chosen at a time. The projection
contracts are explicit:

- **Reservation.** A promise reservation includes the physical tail.
  Pins never intersect such reservations in the same scope. Historical
  stored votes are backed by pins while their slot is unresolved. A
  live carry has a tagged blocking set of reserved voters. An old
  majority seals before the new view acts alone. An ordinary grant
  cannot still be physically live when a loss is appended behind its
  applied prefix, and ordinary authority cannot be renewed in that
  unresolved slot. A chosen loss has scoped quorums of stored votes.
  Application is unconditional. A conflicting committed entry may
  resolve the slot instead.
- **Replica pins.** Every locally stored, unapplied loss has its pin.
  No pin overlaps an active promise. A local splice need not retain the
  loss contents to retain its pin. The action property permits pin
  removal only as the covered local applied index advances.
- **Host and controller time.** The host clock is monotonic. Its first
  due instant is bounded by the slow rate, and the controller stays
  inside its rate and cumulative wake-error envelope. A running
  workload cannot remain untriggered past the latency budget. A stop
  records the host-clock origin and real initiation point, then
  completes by its host-clock target. Sleep may remain physically
  active until pause completes. Loss authority at the controller
  threshold implies the old workload is physically stopped. Owner
  and destination placement are chosen nondeterministically.
- **Recovery.** Each authenticated reply is backed by the voter's
  durable pledge to one candidate on a fixed, correctly fenced roster.
  A candidate may drain only after the complete roster has surrendered
  and its outer timing bound has elapsed. A seeded epoch is backed by
  that drain. The nonempty survivor set cannot pledge in full to two
  candidates. A lost voter cannot seed or start a replacement. An old
  workload cannot still run when a seeded epoch authorises replacement.

[guards.md](guards.md) maps mutations to both the inductive step and the
actual `Guarantee` counterexamples where available. Not every
implementation guard has an independent workload-safety mutation. The
clock and recovery proofs do not establish native timer liveness,
packet delivery, Raft safety, or a full composition theorem crossing
concurrent renewal, joint membership, and recovery.

## Timing

For slow and fast rates `a` and `b`, a lease `D` and stop `S` in host
clock units, real supervisor initiation latency `L`, and cumulative
wake error `E` already expressed in controller-clock units:

```text
W = ceil((b/a)(D + S) + bL + E)
```

This treats the host clock as counting through sleep without losing
elapsed time. If the host can lose a bounded `Ehost` local units across
wake, include `(b/a)Ehost` in `E` as well. The model tests a forward
controller wake error and includes host sleep and a pause delayed up
to the latency budget. It does not model a lost host clock interval.
Physical initiation and stop completion have explicit deadlines,
without giving every watchdog step priority over other actions.

A voter uses the same scaled bound with the promise duration in place of
`D`. It starts the hold when signing; the host starts the deadline from
challenge send. `PromiseTiming` checks the one-challenge envelope and
rejects an unscaled duration. It does not check simultaneous drifting
voters and repeated carry on the Raft wire.

The checked clock-lattice durations are multiples of `a`; other
resolutions need to charge each quantisation boundary. The one-real-tick
shorter threshold fails against the executable clocks. The separate
centisecond arithmetic query tests one control-clock unit below the
computed ceiling. It supplements the composed `TimingPermit` check,
rather than being presented as a proof of the composed protocol.

For `D=90 s`, `S=1 s`, `a/b=100/101`, and **illustrative native-trial
budgets** of `E=100 ms` and `L=250 ms`, the result is 92.263 s rounded
up to a millisecond (92.27 s at centisecond resolution). Up to 5 s
of polling gives about 97.263 s before fencing and startup. At
ratio 2/1 with the same illustrative budgets the corresponding
figures are 182.60 s and 187.60 s. The owner has not adopted the
illustrative budgets; native trials must measure both.

## Recovery and return

Correct-list safety assumes a stable, authenticated physical fence
covering every listed control node, including restart until new
enrolment. Every survivor freezes its old authority before sending
its durable response. An old promise already delivered to a remote
host remains valid until its own elapsed bound; surrender cannot
retroactively recall it. The new group requires every reply and waits out
the maximum grant, promise and physical stop window. The wait starts
when approval durably surrenders the candidate's old authority. With a
fixed roster of size `n` and at least `ceil(n/2)` genuinely fenced voters,
the remaining unpledged survivors number less than `ceil(n/2)` after that
surrender. They cannot sign a new blocking set or commit a new grant
behind a fresh heartbeat. Authorities signed earlier have a send-time
deadline bounded by the wait. Under these assumptions the last-reply
time adds no safety margin. `DelayedSurrender` checks the case where the
last reply arrives at the end of the drain and seeding can proceed.
The timed induction bounds old physical execution from the first
self-surrender of a viable candidate. Other candidates use their own
elapsed clock and can start later. The eligibility condition is fewer
than a blocking set of possible signers after that self-surrender; the
model no longer uses a half-listed approval predicate. Snapshot rank
is a separate data-consistency obligation. The scheduled wire model
chooses the highest committed reply position and starts a fresh epoch
with its own index origin.

`RecoveryCrash` includes competing approvals, a durable surrender
followed by crash and restart, and a successful recovery from the
higher survivor snapshot on the noncompeting branch. A timed mutation
allowing a missing reply boots competing groups and reaches a
`Guarantee` violation. `ReturnVoter` raises the incarnation, rejects
a command for the old epoch, requires cleanup, and records the
new-group promotion. That promotion is not itself a model of
Raft membership commit. `TwoSplit` shows a representative protected
workload carrying on with no recovery authorised. It does not prove
availability of every workload in a real split.

When the roster is unknown, `JointRecovery` refuses approval. Removing
that guard lets an omitted new-list voter sustain old execution.
`RecoveryJointInduction` checks the candidate protocol when both lists
are durably authenticated and candidate self-surrender leaves fewer
than a blocking set in each list. Every unfenced voter in their union
must surrender. This is a proposed recovery rule. The wire protocol
still needs to obtain and fence the exact joint roster, and accept
that approval and new-group admission in one coherent execution.
`FalseList` requires the deliberately false fence mutation and shows
the documented exception with both old and replacement workloads
running. It is not evidence that no other exception can exist outside
the model assumptions.

The recovery violations in the mutation suite are deliberate:
`repeat-surrender` drops exclusivity, `forget-surrender` drops
durability, `missing-reply` drops the complete survivor certificate,
`skip-recovery-wait` drops the elapsed drain, `joint-recovery`
allows approval without a certified union, and `false-list`
supplies a false physical fence. The last is the documented operator
exception. Neither unmutated stable recovery nor the authenticated
joint cut violated `Guarantee` in the checked layers.

## Architecture cases

| Case in Leases and timing | Evidence and scope |
| --- | --- |
| 1. Staggered acknowledgements and promises | The arbitrary kernel states include historical partial storage and concurrent reservations on other voters. `InheritedMinority` witnesses the pivot while an old loss is unresolved. |
| 2. Clock skew and forced stop | Both `HostTiming` clock ratios include a physical stop tail. The fast clock and wake/latency mutations reach `Guarantee`. |
| 3. Old, joint and removed voter lists | The kernel inducts over all three phases. Removing the seal, list tags, or one scoped majority reaches `Guarantee` in the unrestricted kernel. Raft membership refinement is pending. |
| 4. Delayed or replayed renewal | `DelayedGrant` delivers an old grant after replacement. Using receipt time fails `Guarantee`. `InheritedGrant` covers the original send stamp under inheritance. Cross-incarnation renewal and message replay in the executable Raft layer remain pending. |
| 5. Deposed leader still receives heartbeats | `DeposedHeartbeat` elects a successor through a third voter. The former leader opens a renewal using a heartbeat it still receives. Accepting its stale-term append fails `Guarantee`. |
| 6. Maintenance request, installation and stop | Pending. The clock proof starts with an ordinary grant. |
| 7. Expiry, missed revocation and readmission | `ReturnVoter` witnesses clean admission in a new recovery epoch. Ordinary renewal after expiry with a missed revocation remains pending. |

## Safe to build now

The ordinary-grant supervisor can build send-time deadlines, rollback
resistance and physical start/resume gating according to the
[reviewed contract](refinement.md#supervisor-contract-for-the-independent-work).
It consumes a verified revocation position. Returning-node cleanup and
mesh enforcement belong to their packages.
Native clock, pause and termination trials are still required.
Those components must not manufacture authority locally. Loss
commit, promise carrying, membership activation and recovery remain
gated on the cross-layer Raft and fencing refinements.

For protected runs on QEMU, use paused startup and the driver's armed
deadline check before QMP resume. The driver also exposes ordinary
start, which can run the guest without that supervision and must stay
outside the protected routing path. Apple exposes both running and
paused start and a helper-mediated resume. The protected path must
use paused start and validated resume, with native coverage of the
helper, sleep and stale-arm cases. Driver source was inspected on the
implementation branches; the native no-instruction-on-wake property
remains open.

## Changes for architecture review

No architecture decision changed in this iteration. These changes
refer to the existing passages as follows.

- **Leases and timing, durable pins.** Distinguish the logical abort at
  conflicting commitment from physical retirement at local application.
  The latter includes application of a committed conflict at the pin's
  index. A higher term or local suffix replacement alone does not clear
  that pin.
- **Leases and timing, joint decisions.** Count historical storage of
  the matching entry and effective configuration at its log index.
  The wire regressions check entry into joint mode and both lists.
  They do not establish the final seal and new-only transition.
- **Recovery by approval.** Consider permitting a certified joint cut
  when both lists are authenticated and each loses its blocking set
  after candidate self-surrender. Require durable surrender of the
  whole unfenced union. Refusal remains the runtime requirement when
  that evidence is absent. This expansion needs the owner's decision.
- **Fencing and A node returns.** Adopt the reviewed supervisor
  contract for physical pause/stop, local authority and clock origin,
  and durable admission floors. Do not equate receiver replay tests
  with native cleanup or committed Raft re-enrollment.
- **Leases and timing, replication can wait.** Use a retryable admission
  point before suffix consumption, with independent prefix probes.
  Duplicate votes and covered snapshots still consult current
  authority, and success requires durable evidence.

## Run

```sh
models/lease/check.sh fast
models/lease/check.sh full
models/lease/check.sh mutations
models/lease/check.sh witnesses
models/lease/check.sh one KernelInduction ReservationKernel none pass
models/lease/check.sh one PinInduction PinProof forget-on-overwrite Retention
models/lease/check.sh one TimingReal4Induction HostTiming none pass
LEASE_TRACE=1 models/lease/check.sh one InheritedMinority RaftLease timed-pin Guarantee
models/lease/check.sh one HigherTermOnly RaftLease none NoTermRiseWithoutVote NoTermRiseWithoutVote
```

The runner fetches the official GitHub release asset
[839645666](https://api.github.com/repos/tlaplus/tlaplus/releases/assets/839645666)
by binary asset ID, with its published SHA-256
`28db9aefb82351b746c3d87cfab58a9c82ae704ebcc9ee7544b79e68462d6f1b`.
The actual build reports TLC `2026.12.06.053005`, revision
`ee917f66ce5cd75fe18845f5fdd9aa0dbdf41e9c`. The mutable nightly
tag is not used. Re-uploading a binary creates a different asset ID.
If the original asset is deleted, bootstrap fails closed. The JAR's
`License.txt` identifies the TLA+ tools license as MIT, and bundled
dependencies carry their own licenses. CI uses a job-local temporary
cache and verifies the digest before installing or opening a JAR.

```sh
lease_home=$(mktemp -d)
trap 'rm -rf "$lease_home"' EXIT
HOME="$lease_home" LEASE_CACHE_DIR="$lease_home/cache" models/lease/check.sh fast
HOME="$lease_home" LEASE_CACHE_DIR="$lease_home/cache" models/lease/check.sh full
```

Use Java 21 and curl. The runner defaults to two workers and a 1 GiB
heap. Full runs passing configurations only, including the seven-action
unrestricted step check. Mutations check intentionally broken guards.
Witnesses check reachability by negating the target predicate. Fast
runs the CI proof, mutation, and witness groups explicitly.
The optional `HigherTermOnly` check reached the higher term without
recording a vote in four states (six generated, four distinct, <1 s).

| Configuration family | Bounds |
| --- | --- |
| `KernelBase`, `KernelInduction`, `KernelRun`, `KernelSafety` | One unresolved decision slot, old voters `{1,2,3}`, new voters `{2,3}`. Reservation clocks and stop tails are represented by live authority envelopes. Pair variants use `{1,2}` for both lists. |
| `PinBase`, `PinInduction` | One replica, two log positions, three terms, two hosts with independent symbolic holds. |
| `StoreRefinement` | Old list 1/2/3, new list 2/3, arbitrary pending kernel states, one concrete write to index 1, two entry terms and two hosts. |
| `PromiseTiming*` | Wide timing lattice, five ticks, one challenge, one arbitrary voter signing instant. |
| `RaftSmallFree`, `RaftProjectionFree` | One voter and two hosts, three terms, three positions, horizons 3/5 and steps 4/7. No prescribed actions. |
| `TimingWide4*`, `TimingReal4*` | Three host identities including arbitrary original and destination, one controller, one grant, five real ticks. Wide parameters `(D,S,a,b,E,L)=(2,1,1,2,2,1)`, realistic ratio `(200,100,100,101,1,1)`. The short grants keep the time lattice tractable. |
| `BoundWide`, `BoundRealistic` | Arithmetic rate limits respectively 1–2 and 100–101. Lease and stop are 9,000 and 100 centiseconds, with 25 centiseconds of latency at the slow rate and 10 centiseconds of wake error in controller units. |
| Raft schedules | Two voters (three in `DeposedHeartbeat`, `ThreeBlocking`, `OverwrittenMinority`), three host identities, one fixed initial host, three log entries, terms 1–3, at most eight ticks and 42 scheduled transitions. Exact clocks, grant 2, promise 4, stop tail 1. |
| `RecoveryProof*`, `RecoveryPair*` | Four voters with two genuinely fenced, or two with one fenced. Three host identities, one old and one possible new generation, four real ticks, rates 1–2, ordinary duration 1, stop 1, latency 1, wake error 1, wait 7. |
| `DecisionRefinement` | Arbitrary kernel states, old {1,2}, new {2,3}, one epoch/index selected from 1–2 each. |
| `JointTiming` | Old {1,2,3}, new {2,3}, independent constant rate endpoints 1 and 2, one jump each and four ticks. |
| `RecoveryJoint*` | Old {1,2,3}, new {2,3,4}, voters 3 and 4 fenced, same clock bound as RecoveryProof. |
| `EpochAdmission`, `AdapterAdmission` | Two hosts, finite authenticated replay or retry inputs, no network clocks. |
| Recovery schedules | Three hosts, at most eight ticks, grant 2, promise 3, stop 1. Either two voters with one listed, four voters with two listed, or joint lists `{1,2}` to `{2,3}` with voter 2 listed. |

## Acceptance table

Every open item retains its build dependency. State counts are distinct
TLC states unless the entry is marked native or contract-only. Passing
local checks do not replace the required Mac and Linux trials.

| Criterion | Module / configuration and bounds | Result and measured evidence | Package still gated |
| --- | --- | --- | --- |
| Phase 1 gate | Layer checks below | **Open.** Whole-wire refinement and native criteria remain open. | failover, recovery, return |
| P1. Three controllers, powered-off host, time to replacement | RaftLease / ThreeBlocking; three voters, eight ticks, exact clocks | Safety schedule 23 distinct / 00s. Native power-off and time-to-replacement pending. | failover |
| P2. Cut-off host, delayed stop, stalled or killed daemon | HostTiming / TimingWide4Induction; five ticks, two rate endpoints | Induction 247,824 distinct / 01s. Native cut-off and physical stop with killed daemon pending. | lease rounds, failover |
| P3. Expired sleep, overdue wake, mesh closed | HostTiming / TimingWide4; one grant, five ticks | Timing 95,040 distinct / 00s. Driver wake and mesh are native tests. | lease rounds, return |
| P4. Deposed leader still receives heartbeats | RaftLease / DeposedHeartbeat; three voters, eight ticks | Schedule 52 distinct / 00s. Native run and unrestricted term composition pending. | store gate, lease rounds, failover |
| P5. Repeated leader turnover and one-way split | RaftLease / DeposedHeartbeat, RaftProjectionFree | One directional schedule and one-voter free check. 903,582 distinct / 01min 06s. Repeated leader turnover with loss is open. | lease rounds, failover |
| P6. Leader change and membership inside one lease | RaftLease / JointAbort, JointBlocking; three voters, three entries | Schedules 35 distinct / 00s and 43 distinct / 01s. Membership finalization and native timed composition open. | membership, failover |
| P7. Two-voter split, pin isolation, recovery and return | RecoveryEpoch / TwoSplit, ReturnVoter; RaftLease / TargetPin; eight ticks | Schedules 12 distinct / 00s, 14 distinct / 00s, 32 distinct / 00s. Native and end-to-end admission open. | failover, recovery, return |
| P8. Two survivors compete, restart and old incarnation | RecoveryProof / RecoveryProofInduction; four voters, four ticks; EpochAdmission / EpochAdmission | Induction 50,248 distinct / 00s and receiver 49 distinct / 00s. New-group voting and native return open. | recovery, return |
| P9. Relay or ingress expires, then applies missed revocation | EpochAdmission / EpochAdmission; two-host receiver | Workload replay test 49 distinct / 00s. Real mesh forwarding and revocation enforcement absent. | return, failover |
| P10. Planned maintenance and crashes before commit/installation | — | **Open.** The current clock checks exercise ordinary grants. Need maintenance install-ack and crash traces. | lease rounds, failover |
| P11. Native network soak with no false failover | — | **Open.** Mac and Linux trials and real defaults required. | failover |
| Phase 4 writer exclusion | — | **Open.** Model assumes an independent durable storage fence. | failover |
| Ledger: independent clocks and repeated-clock composition | JointTiming / JointTiming; three fixed rate endpoints and one wake jump each | Fixed challenge 6,198 distinct / 00s. Repeated signatures and live-bounded clocks in actual Raft open. | lease rounds, failover |
| Ledger: repeated delivery, election, challenge and directional flap | RaftLease / RaftProjectionFree; 1 voter, 2 hosts, 7 actions | Bounded 903,582 distinct / 01min 06s. No election contest or repeated challenge guarantee at this bound. | store gate, lease rounds, failover |
| Ledger: unified timing and wire refinement; unrestricted core race | StoreRefinement / StoreRefinement; DecisionRefinement / DecisionRefinement | Arbitrary kernel write 881,740 distinct / 25s and one-key decisions 1,902,984 distinct / 25s. Authenticated wire matching/cutoff and multi-slot composition open. | store gate, membership, lease rounds, failover |
| Ledger: commit/abort/application projection on overwritten minority | RaftLease / OverwrittenMinority; three-voter schedule; DecisionRefinement / DecisionRefinement | Original trace passes 26 distinct / 00s. Arbitrary local certificates pass 1,902,984 distinct / 25s. Whole-wire step relation open. | store gate, membership, failover |
| Ledger: configuration-at-index certificates, joint quorum and old-list seals | RaftLease / JointBlocking, JointAbort; ReservationKernel / KernelInduction | Joint schedules and induction 56,967 distinct / 00s. Seals and effective final activation in concrete Raft open. | membership, store gate, failover |
| Ledger: stale terms, durable rejection, delayed higher terms | RaftLease / HigherTermOnly, DeposedHeartbeat; three transition trace and three-voter schedule | Higher-term witness 4 distinct / 00s (individual command). Native vote-store and AppendEntries reject paths open. | store gate |
| Ledger: epoch and incarnation replays, receipt freshness, issued identities | EpochAdmission / EpochAdmission; two hosts, four cached inputs | Receiver safety 49 distinct / 00s. Composition with authentic issuers, new epoch membership and retries open. | lease rounds, return |
| Ledger: missed revocation, actual cleanup, automatic return | EpochAdmission / EpochAdmission; RecoveryEpoch / ReturnVoter | Bounded receiver and return trace 14 distinct / 00s. Authenticated cleanup, mesh and new-group voting not established. | return |
| Ledger: maintenance grant and install acknowledgement | — | **Open.** No maintenance envelope or pending installation state. | lease rounds, failover |
| Ledger: timed stable and joint recovery plus cross-group transfer | RecoveryProof / RecoveryJointInduction; old 1/2/3, new 2/3/4, two genuinely fenced, four ticks | Induction 100,416 distinct / 01s. Wire discovery and authenticity of both lists and fresh-group membership open. | recovery, membership, return |
| Ledger: highest committed recovery snapshot payload | RecoveryEpoch / RecoveryCrash; four voters, one higher reply | Witness 52 distinct / 00s. Native proof of highest committed payload versus longer uncommitted suffix open. | recovery |
| Ledger: network availability, pinned target and fresh contact | RaftLease / MajorityDrain; AdapterAdmission / AdapterAdmission | Drain witness 279 distinct / 00s and adapter 60 distinct / 00s. Real arbitration, retry delivery and fairness open. | store gate, lease rounds |
| Ledger: retryable pre-consumption admission, repeat-vote and covered snapshots | AdapterAdmission / AdapterAdmission; two hosts, symmetric retry inputs | Adapter abstraction 60 distinct / 00s. Stock OpenRaft integration and durable fast-path evidence open. | store gate, recovery |
| Ledger: durable write, pin, snapshot and clock persistence | PinProof / PinInduction; two positions, three terms, two hosts | Local induction 16,406 distinct / 02s. Native crash/store transactions, compaction, snapshot coverage, and time-origin persistence open. | store gate, lease rounds |
| Ledger: frozen machine or direct egress | — | **Open boundary.** Outside timing and mesh assumptions; native validation required for applicable protections. | failover |
| Supervisor 1. Outstanding local request and original clock origin | — | **Contract only.** Test delayed, duplicated, reordered, foreign-origin and nonmatching replies. | lease rounds, return |
| Supervisor 2. Durable floors, restart fence and reboot invalidation | — | **Contract only.** Restart and power-cycle with stale on-disk grants. | lease rounds, return |
| Supervisor 3. Physical control, driver bypass and independent termination | HostTiming / TimingReal4Induction; 100–101 rate lattice | Model 542,400 distinct / 18s. Protected driver routing and physical stop pending on Mac/Linux. | failover |
| Supervisor 4. Sleep pause and nonexecuting wake | HostTiming / TimingWide4Induction; adversarial pause and wake | Model 247,824 distinct / 01s. Native startup/wake instruction trace and no late resurrection pending. | lease rounds, return |
| Supervisor 5. Protected-only arming and separate mesh | — | **Contract only.** Mixed inventory and mesh tests pending. | lease rounds, failover |
| Supervisor 6. Reports, uncertainty, and later cleanup | — | **Contract only.** Report chronology and cleanup tests pending. | return |
| Supervisor 7. Measured rate, latency, stop and wake budgets | TimingBound / BoundRealistic; 90s lease example | Arithmetic 9,229 distinct / 00s. Parameters illustrative until measured. | lease rounds, failover |
| Supervisor 8. Refusal of promise, membership, recovery and maintenance grants | — | **Contract only.** Unsupported native input tests pending. | lease rounds, membership, recovery |


## Measured results

Pinned TLC, Java 21, two workers, 1 GiB heap, local arm64 Mac.
Full took **190.71 s**, mutations **52.92 s**, and
witnesses **8.63 s** wall time. Full had no expected
invariant failures. The table gives exhaustive counts for the positive
checks and the explored prefix for negative checks and witnesses.
TLC reports time rounded to seconds. Counterexample lengths include
the initial state.

To rerun one row use `check.sh one CONFIG MODULE MUTATION EXPECTED`.
Supply the target again for `No*` witnesses. Positive timing rows add
`TimingPermit`, `TargetPin/global-pin` adds `NoUnrelatedCarry`,
and the positive majority checks add `NoMajorityPromise` or
`NoRefreshedStall`. The standing runner includes those extra
invariants. Set `LEASE_TRACE=1` to print the full trace.

| Configuration | Module | Mutation | Expected | Generated | Distinct | TLC time | Trace states |
| --- | --- | --- | --- | ---: | ---: | --- | ---: |
| `KernelBase` | `ReservationKernel` | `none` | `pass` | 2 | 1 | 00s | — |
| `KernelInduction` | `ReservationKernel` | `none` | `pass` | 221,233 | 56,967 | 00s | — |
| `KernelRun` | `ReservationKernel` | `none` | `pass` | 43,302 | 5,231 | 00s | — |
| `KernelPairBase` | `ReservationKernel` | `none` | `pass` | 2 | 1 | 00s | — |
| `KernelPairInduction` | `ReservationKernel` | `none` | `pass` | 30,624 | 8,698 | 00s | — |
| `StoreRefinement` | `StoreRefinement` | `none` | `pass` | 2,034,484 | 881,740 | 25s | — |
| `DecisionRefinement` | `DecisionRefinement` | `none` | `pass` | 2,485,704 | 1,902,984 | 25s | — |
| `AdapterAdmission` | `AdapterAdmission` | `none` | `pass` | 285 | 60 | 00s | — |
| `EpochAdmission` | `EpochAdmission` | `none` | `pass` | 130 | 49 | 00s | — |
| `JointTiming` | `JointTiming` | `none` | `pass` | 16,703 | 6,198 | 00s | — |
| `PinBase` | `PinProof` | `none` | `pass` | 2 | 1 | 00s | — |
| `PinInduction` | `PinProof` | `none` | `pass` | 432,677 | 16,406 | 02s | — |
| `RecoveryProofBase` | `RecoveryProof` | `none` | `pass` | 2 | 1 | 00s | — |
| `RecoveryProofInduction` | `RecoveryProof` | `none` | `pass` | 169,592 | 50,248 | 00s | — |
| `RecoveryProofRun` | `RecoveryProof` | `none` | `pass` | 112,679 | 19,464 | 00s | — |
| `RecoveryPairBase` | `RecoveryProof` | `none` | `pass` | 2 | 1 | 00s | — |
| `RecoveryPairInduction` | `RecoveryProof` | `none` | `pass` | 2,188 | 1,092 | 00s | — |
| `RecoveryJointBase` | `RecoveryProof` | `none` | `pass` | 2 | 1 | 00s | — |
| `RecoveryJointInduction` | `RecoveryProof` | `none` | `pass` | 340,652 | 100,416 | 01s | — |
| `RecoveryJointRun` | `RecoveryProof` | `none` | `pass` | 112,555 | 19,444 | 00s | — |
| `PromiseTimingBase` | `PromiseTiming` | `none` | `pass` | 6 | 3 | 00s | — |
| `PromiseTimingInduction` | `PromiseTiming` | `none` | `pass` | 7,608,774 | 2,590,008 | 16s | — |
| `PromiseTimingRun` | `PromiseTiming` | `none` | `pass` | 2,871,567 | 556,980 | 04s | — |
| `TimingWide4` | `HostTiming` | `none` | `pass` | 483,837 | 95,040 | 00s | — |
| `TimingWide4Base` | `HostTiming` | `none` | `pass` | 6 | 3 | 00s | — |
| `TimingWide4Induction` | `HostTiming` | `none` | `pass` | 771,306 | 247,824 | 01s | — |
| `TimingReal4` | `HostTiming` | `none` | `pass` | 307,059 | 66,384 | 00s | — |
| `TimingReal4Base` | `HostTiming` | `none` | `pass` | 6 | 3 | 00s | — |
| `TimingReal4Induction` | `HostTiming` | `none` | `pass` | 2,034,036 | 542,400 | 18s | — |
| `BoundWide` | `TimingBound` | `none` | `pass` | 36,524 | 18,262 | 00s | — |
| `BoundRealistic` | `TimingBound` | `none` | `pass` | 18,458 | 9,229 | 00s | — |
| `RaftProjection` | `RaftLease` | `none` | `pass` | 112 | 49 | 00s | — |
| `GrantRace` | `RaftLease` | `none` | `pass` | 292 | 136 | 01s | — |
| `InheritedGrant` | `RaftLease` | `none` | `pass` | 88 | 45 | 00s | — |
| `RebootedMinority` | `RaftLease` | `none` | `pass` | 116 | 51 | 00s | — |
| `LeaderStorage` | `RaftLease` | `none` | `pass` | 79 | 25 | 00s | — |
| `FollowerStorage` | `RaftLease` | `none` | `pass` | 88 | 29 | 00s | — |
| `MinorityCommit` | `RaftLease` | `none` | `pass` | 36 | 13 | 00s | — |
| `DeposedHeartbeat` | `RaftLease` | `none` | `pass` | 140 | 52 | 00s | — |
| `DelayedGrant` | `RaftLease` | `none` | `pass` | 69 | 34 | 00s | — |
| `RaftSmallFree` | `RaftLease` | `none` | `pass` | 22,453 | 6,264 | 01s | — |
| `OverwrittenMinority` | `RaftLease` | `none` | `pass` | 53 | 26 | 00s | — |
| `JointAbort` | `RaftLease` | `none` | `pass` | 62 | 35 | 00s | — |
| `JointBlocking` | `RaftLease` | `none` | `pass` | 79 | 43 | 01s | — |
| `ThreeBlocking` | `RaftLease` | `none` | `pass` | 44 | 23 | 00s | — |
| `MajoritySilence` | `RaftLease` | `none` | `pass` | 20 | 10 | 00s | — |
| `MajorityDrain` | `RaftLease` | `none` | `pass` | 1,086 | 399 | 00s | — |
| `ReturnVoter` | `RecoveryEpoch` | `none` | `pass` | 34 | 14 | 00s | — |
| `RecoveryCrash` | `RecoveryEpoch` | `none` | `pass` | 194 | 57 | 00s | — |
| `DelayedSurrender` | `RecoveryEpoch` | `none` | `pass` | 28 | 12 | 00s | — |
| `TwoSplit` | `RecoveryEpoch` | `none` | `pass` | 39 | 12 | 00s | — |
| `JointRecovery` | `RecoveryEpoch` | `none` | `pass` | 39 | 12 | 00s | — |
| `RaftProjectionFree` | `RaftLease` | `none` | `pass` | 4,708,809 | 903,582 | 01min 06s | — |
| `AdapterAdmission` | `AdapterAdmission` | `serialize-probe` | `IndependentProgress` | — | — | 00s | 1 |
| `AdapterAdmission` | `AdapterAdmission` | `write-held` | `Exclusion` | 11 | 10 | 00s | 2 |
| `AdapterAdmission` | `AdapterAdmission` | `vote` | `FenceReplies` | 17 | 14 | 00s | 3 |
| `AdapterAdmission` | `AdapterAdmission` | `covered-snapshot` | `FenceReplies` | 17 | 14 | 00s | 3 |
| `EpochAdmission` | `EpochAdmission` | `ignore-epoch` | `Guarantee` | 67 | 39 | 00s | 5 |
| `EpochAdmission` | `EpochAdmission` | `ignore-incarnation` | `Guarantee` | 47 | 30 | 00s | 5 |
| `EpochAdmission` | `EpochAdmission` | `ignore-generation` | `Guarantee` | 49 | 31 | 00s | 5 |
| `EpochAdmission` | `EpochAdmission` | `skip-revocations` | `Guarantee` | 24 | 22 | 00s | 3 |
| `JointTiming` | `JointTiming` | `unscaled` | `Guarantee` | 12,923 | 5,307 | 00s | 8 |
| `JointTiming` | `JointTiming` | `only-old` | `Guarantee` | 10,595 | 4,657 | 00s | 8 |
| `KernelInduction` | `ReservationKernel` | `reserve-over-pin` | `Inv` | 39,545 | 30,635 | 00s | 2 |
| `KernelSafety` | `ReservationKernel` | `reserve-over-pin` | `Guarantee` | 56,666 | 7,063 | 00s | 11 |
| `KernelInduction` | `ReservationKernel` | `timed-pin` | `Inv` | 37,779 | 30,652 | 00s | 2 |
| `KernelSafety` | `ReservationKernel` | `timed-pin` | `Guarantee` | 104,196 | 15,650 | 00s | 12 |
| `KernelInduction` | `ReservationKernel` | `store-over-reserve` | `Inv` | 28,562 | 28,548 | 00s | 2 |
| `KernelSafety` | `ReservationKernel` | `store-over-reserve` | `Guarantee` | 9,165 | 1,772 | 00s | 8 |
| `KernelInduction` | `ReservationKernel` | `unsealed` | `Inv` | 28,877 | 28,656 | 00s | 2 |
| `KernelSafety` | `ReservationKernel` | `unsealed` | `Guarantee` | 74,909 | 9,208 | 00s | 11 |
| `KernelInduction` | `ReservationKernel` | `insufficient-blockers` | `Inv` | 28,554 | 28,547 | 00s | 2 |
| `KernelSafety` | `ReservationKernel` | `insufficient-blockers` | `Guarantee` | 7,189 | 1,440 | 00s | 6 |
| `KernelInduction` | `ReservationKernel` | `no-seal` | `Inv` | 28,527 | 28,527 | 00s | 2 |
| `KernelSafety` | `ReservationKernel` | `no-seal` | `Guarantee` | 23,226 | 3,810 | 00s | 9 |
| `KernelInduction` | `ReservationKernel` | `early-append` | `Inv` | 28,526 | 28,522 | 00s | 2 |
| `KernelSafety` | `ReservationKernel` | `early-append` | `Guarantee` | 295 | 143 | 00s | 4 |
| `KernelInduction` | `ReservationKernel` | `expire-support` | `Inv` | 28,626 | 28,581 | 00s | 2 |
| `KernelSafety` | `ReservationKernel` | `expire-support` | `Guarantee` | 17,083 | 3,083 | 00s | 9 |
| `KernelInduction` | `ReservationKernel` | `old-only` | `Inv` | 84,658 | 41,656 | 00s | 2 |
| `KernelSafety` | `ReservationKernel` | `old-only` | `Guarantee` | 18,236 | 3,095 | 00s | 8 |
| `KernelInduction` | `ReservationKernel` | `untagged` | `Inv` | 29,330 | 28,866 | 00s | 2 |
| `KernelSafety` | `ReservationKernel` | `untagged` | `Guarantee` | 51,071 | 7,174 | 00s | 10 |
| `KernelInduction` | `ReservationKernel` | `carry-starts` | `Inv` | 173,773 | 48,107 | 01s | 2 |
| `KernelSafety` | `ReservationKernel` | `carry-starts` | `Guarantee` | 19,411 | 3,013 | 00s | 8 |
| `PinInduction` | `PinProof` | `volatile-pin` | `Retention` | 8,849 | 8,764 | 00s | 2 |
| `PinInduction` | `PinProof` | `forget-on-overwrite` | `Retention` | 8,599 | 8,585 | 00s | 2 |
| `PinInduction` | `PinProof` | `reserve-over-pin` | `Inv` | 8,851 | 8,766 | 00s | 2 |
| `PinInduction` | `PinProof` | `store-over-reserve` | `Inv` | 8,528 | 8,365 | 00s | 2 |
| `RecoveryProofSafety` | `RecoveryProof` | `repeat-surrender` | `Guarantee` | 2,228,233 | 319,722 | 02s | 19 |
| `RecoveryProofSafety` | `RecoveryProof` | `forget-surrender` | `Guarantee` | 1,888,870 | 320,922 | 02s | 23 |
| `RecoveryProofSafety` | `RecoveryProof` | `missing-reply` | `Guarantee` | 85,106 | 18,673 | 00s | 11 |
| `RecoveryProofSafety` | `RecoveryProof` | `skip-recovery-wait` | `Guarantee` | 1,198 | 446 | 00s | 6 |
| `RecoveryProofSafety` | `RecoveryProof` | `joint-recovery` | `Guarantee` | 198,643 | 36,162 | 00s | 12 |
| `RecoveryProofSafety` | `RecoveryProof` | `false-list` | `Guarantee` | 59,704 | 12,687 | 00s | 11 |
| `PromiseTimingSafety` | `PromiseTiming` | `unscaled-promise` | `Guarantee` | 1,144 | 727 | 00s | 5 |
| `TimingWide4` | `HostTiming` | `short-wait` | `Guarantee` | 24,447 | 7,970 | 00s | 7 |
| `TimingWide4` | `HostTiming` | `no-latency` | `Guarantee` | 23,525 | 7,710 | 00s | 7 |
| `TimingWide4` | `HostTiming` | `late-watch` | `Guarantee` | 28,611 | 9,593 | 00s | 7 |
| `TimingWide4` | `HostTiming` | `unsafe-wake` | `Guarantee` | 106,531 | 27,450 | 00s | 9 |
| `TimingReal4` | `HostTiming` | `short-wait` | `Guarantee` | 16,912 | 5,547 | 00s | 7 |
| `TimingReal4` | `HostTiming` | `no-latency` | `Guarantee` | 17,367 | 5,644 | 00s | 7 |
| `TimingReal4` | `HostTiming` | `late-watch` | `Guarantee` | 8,569 | 3,010 | 00s | 7 |
| `TimingReal4` | `HostTiming` | `unsafe-wake` | `Guarantee` | 48,659 | 13,896 | 00s | 9 |
| `TimingWide4` | `HostTiming` | `no-step` | `Guarantee` | 22,120 | 7,275 | 00s | 7 |
| `TimingWide4` | `HostTiming` | `sleep-stalls-watch` | `Guarantee` | 74,402 | 21,418 | 00s | 8 |
| `TimingWide4` | `HostTiming` | `resume-expired` | `Guarantee` | 188,600 | 45,345 | 00s | 10 |
| `TimingWide4Induction` | `HostTiming` | `short-wait` | `Inv` | 223,642 | 157,736 | 01s | 2 |
| `TimingWide4Induction` | `HostTiming` | `no-latency` | `Inv` | 223,642 | 157,736 | 03s | 2 |
| `TimingWide4Induction` | `HostTiming` | `late-watch` | `Inv` | 125,315 | 124,779 | 01s | 2 |
| `TimingWide4Induction` | `HostTiming` | `unsafe-wake` | `Inv` | 129,830 | 126,754 | 01s | 2 |
| `TimingWide4Induction` | `HostTiming` | `no-step` | `Inv` | 223,642 | 157,736 | 01s | 2 |
| `TimingWide4Induction` | `HostTiming` | `sleep-stalls-watch` | `Inv` | 123,994 | 123,994 | 01s | 2 |
| `TimingWide4Induction` | `HostTiming` | `resume-expired` | `Inv` | 129,718 | 126,684 | 01s | 2 |
| `BoundWide` | `TimingBound` | `one-unit-short` | `SafeRelease` | — | — | 00s | 1 |
| `BoundRealistic` | `TimingBound` | `one-unit-short` | `SafeRelease` | — | — | 00s | 1 |
| `JointBlocking` | `RaftLease` | `joint-old-only` | `Guarantee` | 67 | 41 | 00s | 27 |
| `TargetPin` | `RaftLease` | `global-pin` | `pass` | 83 | 30 | 00s | — |
| `ThreeBlocking` | `RaftLease` | `single-promise` | `Guarantee` | 30 | 19 | 00s | 12 |
| `MajoritySilence` | `RaftLease` | `promise-with-majority` | `NoMajorityPromise` | 21 | 11 | 00s | 9 |
| `MajorityDrain` | `RaftLease` | `promise-with-majority` | `NoRefreshedStall` | 525 | 317 | 00s | 31 |
| `InheritedMinority` | `RaftLease` | `timed-pin` | `Guarantee` | 214 | 101 | 00s | 23 |
| `EarlyMajority` | `RaftLease` | `legacy-gates` | `Guarantee` | 59 | 39 | 00s | 17 |
| `RebootedMinority` | `RaftLease` | `volatile-pin` | `Guarantee` | 226 | 107 | 00s | 25 |
| `LeaderStorage` | `RaftLease` | `leader-over-promise` | `Guarantee` | 193 | 62 | 00s | 12 |
| `FollowerStorage` | `RaftLease` | `follower-over-promise` | `Guarantee` | 110 | 39 | 00s | 12 |
| `MinorityCommit` | `RaftLease` | `commit-minority` | `Guarantee` | 34 | 14 | 00s | 9 |
| `GrantRaceSafety` | `RaftLease` | `ignore-grant-cutoff` | `Guarantee` | 238 | 78 | 00s | 18 |
| `DeposedHeartbeat` | `RaftLease` | `stale-append` | `Guarantee` | 240 | 82 | 00s | 25 |
| `DelayedGrant` | `RaftLease` | `receipt-clock` | `Guarantee` | 67 | 34 | 00s | 21 |
| `RecoveryCrash` | `RecoveryEpoch` | `missing-reply` | `Guarantee` | 281 | 86 | 00s | 17 |
| `FalseList` | `RecoveryEpoch` | `false-list` | `Guarantee` | 24 | 9 | 00s | 9 |
| `ExceptionTwo` | `RecoveryEpoch` | `false-list` | `NoDuplicatePhysical` | 26 | 10 | 00s | 10 |
| `JointRecovery` | `RecoveryEpoch` | `joint-recovery` | `Guarantee` | 68 | 21 | 00s | 11 |
| `KernelRun` | `ReservationKernel` | `none` | `NoPendingMembership` | 402 | 161 | 00s | 4 |
| `AdapterAdmission` | `AdapterAdmission` | `none` | `NoOtherProgress` | 21 | 17 | 00s | 3 |
| `EpochAdmission` | `EpochAdmission` | `none` | `NoPromoted` | 25 | 19 | 00s | 4 |
| `RecoveryJointRun` | `RecoveryProof` | `none` | `NoJointStart` | 85,217 | 16,504 | 00s | 12 |
| `PromiseTimingRun` | `PromiseTiming` | `none` | `NoRelease` | 94,557 | 34,089 | 00s | 8 |
| `InheritedMinority` | `RaftLease` | `none` | `NoInherited` | 106 | 47 | 00s | 25 |
| `InheritedGrant` | `RaftLease` | `none` | `NoReplaced` | 82 | 43 | 00s | 28 |
| `DeposedHeartbeat` | `RaftLease` | `none` | `NoDeposedAttempt` | 58 | 30 | 00s | 20 |
| `JointAbort` | `RaftLease` | `none` | `NoJointAbort` | 61 | 35 | 00s | 19 |
| `TargetPin` | `RaftLease` | `none` | `NoUnrelatedCarry` | 79 | 32 | 00s | 18 |
| `TargetPin` | `RaftLease` | `none` | `NoTargetStopped` | 105 | 40 | 00s | 20 |
| `MajorityDrain` | `RaftLease` | `none` | `NoReplaced` | 638 | 279 | 00s | 36 |
| `ReturnVoter` | `RecoveryEpoch` | `none` | `NoReturnedVoter` | 34 | 14 | 00s | 14 |
| `RecoveryCrash` | `RecoveryEpoch` | `none` | `NoRecoveredSnapshot` | 176 | 52 | 00s | 14 |
| `DelayedSurrender` | `RecoveryEpoch` | `none` | `NoRecoveredSnapshot` | 26 | 11 | 00s | 11 |
| `TwoSplit` | `RecoveryEpoch` | `none` | `NoContinuedSplit` | 36 | 12 | 00s | 12 |
| `TimingWide4` | `HostTiming` | `none` | `NoAwakeReplacement` | 245,303 | 56,346 | 00s | 11 |
