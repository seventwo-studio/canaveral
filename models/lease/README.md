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
| [RecoveryProof](RecoveryProof.tla) | **Proven by finite induction** for fixed, genuinely fenced two- and four-voter rosters. Real time bounds old execution independently of recovery. Each candidate waits on its own elapsed clock before seeding. |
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

The largest unrestricted Raft step check here has one voter, two
hosts, three log entries, three terms, five ticks and seven actions.
It checks concrete safety, agreement, local pins, the state projection
and a kernel step-or-stutter relation over all reachable states at that
bound. It does not start from arbitrary Raft states. A three-voter
scripted counterexample (`OverwrittenMinority`) shows why the old
projection does not extend verbatim: a new quorum commits a barrier
over an old minority loss, and the projection switches from pending
to open. The kernel requires a committed abort transition. The old
voter's pin must remain until that voter applies the committed
conflict. This breaks the mapping, not `Guarantee`.

A complete refinement needs a per-epoch, per-index map of proposed,
stored, committed and locally applied evidence, with separate ghost
state for an overwritten index and its old target. First check
one arbitrary suffix splice, one commit-certificate step and one
local application in isolation, using current membership at the
actual log index. Then lift those steps across adjacent indexes and
batched replication. The membership log and fresh-grant cutoff must
be shared with this projection. A full cross-layer arbitrary-state
check remains pending.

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

Recovery requires a stable roster. `JointRecovery` is safe by refusal;
removing the gate lets an omitted new-list voter sustain old execution.
`FalseList` requires the deliberately false fence mutation and shows
the documented exception with both old and replacement workloads
running. It is not evidence that no other exception can exist outside
the model assumptions.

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

Host-side send-time deadlines, incarnation and epoch validation,
local revocation catch-up, and gating resume on current admission
can be built as local mechanisms with explicit authority inputs.
Native clock, pause and termination trials are still required.
Those components must not manufacture authority locally. Loss
commit, promise carrying, membership activation and recovery remain
gated on the cross-layer Raft and fencing refinements.

## Architecture changes

- The two-control-node table now conditions automatic failover on forming
  a majority. In a split, it names the target-pin exception, its deadline,
  and the majority return or approved recovery that can restore progress.
  The survivor still proposes recovery and waits for approval.
- The derived protocol replaces current-term rounds with immutable log
  entries. It binds a renewal to a previously received heartbeat, keeps
  the original send time and rejects the wrong incarnation or epoch.
  It applies inherited decisions with the committed prefix.
- The restored D31 bullet ties promises to missing fresh quorum evidence,
  counts half of one membership for one challenge, preserves continuing
  execution only, and records the reservation through the stop tail
  before reply. The reservation prevents same-target loss storage.
- The durable-pin bullet names the old host and stored index, explains
  release on committed application and persistence through overwrite,
  and describes both unrelated continuation and the target's stop.
- The replication bullet names the safety-preserving stall and its
  effects on later entries. Continuous fresh evidence drains the last
  reservation, a matching prefix probe can collect that evidence, and
  subsequent successful delivery and a stable leader are still needed.
- The membership sentence moves sealing before the new list acts alone.
  The loss-wait sentences move the wait before proposing and explain
  why committed inheritance does not rerun it. The status now identifies
  maintenance installation and revocation catch-up as pending, and
  describes the two checked timing envelopes and fixed-roster recovery
  separately from the remaining Raft and return refinements.
- Native case 7 preserves the ordinary split trial and adds a trial with
  a target pin. D31 records the 2026-12-06 amendment, retains the
  superseded sentence and records the reason for per-target pins.

## Run

```sh
models/lease/check.sh fast
models/lease/check.sh full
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
heap. The full command adds the seven-action unrestricted step check
and the known three-voter projection counterexample.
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
| Raft schedules | Two voters (three in `DeposedHeartbeat`, `ThreeBlocking`, `OverwrittenMinority`), three host identities, one fixed initial host, three log entries, terms 1–3, at most eight ticks and 35 scheduled transitions. Exact clocks, grant 2, promise 4, stop tail 1. |
| `RecoveryProof*`, `RecoveryPair*` | Four voters with two genuinely fenced, or two with one fenced. Three host identities, one old and one possible new generation, four real ticks, rates 1–2, ordinary duration 1, stop 1, latency 1, wake error 1, wait 7. |
| Recovery schedules | Three hosts, at most eight ticks, grant 2, promise 3, stop 1. Either two voters with one listed, four voters with two listed, or joint lists `{1,2}` to `{2,3}` with voter 2 listed. |

## Measured results

Fresh temporary home on an arm64 Mac, OpenJDK 21.0.13.1, two TLC workers
and a 1 GiB heap. Fast took **149.76 s** wall time and completed
43 exhaustive positive checks and 82 expected
violations or reachability witnesses. Full took **249.43 s**, with
44 exhaustive positive checks and 83 expected
violations or witnesses. No simulation was used. The full suite's
`OverwrittenMinority` result is a known refinement failure, not a
protocol acceptance check.

For a single table row run `models/lease/check.sh one CONFIG MODULE MUTATION EXPECTED`.
For a `No*` target append that invariant name again, including rows
with `EXPECTED=pass` whose check checks one of those targets. For
positive `TimingWide4` and `TimingReal4` rows append `TimingPermit`.
For `TargetPin/global-pin` append `NoUnrelatedCarry`. The two
positive majority diagnostics append `NoMajorityPromise` or
`NoRefreshedStall`, respectively. Set `LEASE_TRACE=1` to print
the complete counterexample. Module names for every configuration follow.

- `ReservationKernel` uses `KernelBase`, `KernelInduction`, `KernelRun`, `KernelPairBase`, `KernelPairInduction`, `KernelSafety`.
- `StoreRefinement` uses `StoreRefinement`.
- `PinProof` uses `PinBase`, `PinInduction`.
- `RecoveryProof` uses `RecoveryProofBase`, `RecoveryProofInduction`, `RecoveryProofRun`, `RecoveryPairBase`, `RecoveryPairInduction`, `RecoveryProofSafety`.
- `PromiseTiming` uses `PromiseTimingBase`, `PromiseTimingInduction`, `PromiseTimingRun`, `PromiseTimingSafety`.
- `HostTiming` uses `TimingWide4`, `TimingWide4Base`, `TimingWide4Induction`, `TimingReal4`, `TimingReal4Base`, `TimingReal4Induction`.
- `TimingBound` uses `BoundWide`, `BoundRealistic`.
- `RaftLease` uses `RaftProjection`, `GrantRace`, `InheritedGrant`, `RebootedMinority`, `LeaderStorage`, `FollowerStorage`, `MinorityCommit`, `DeposedHeartbeat`, `DelayedGrant`, `InheritedMinority`, `RaftSmallFree`, `TargetPin`, `ThreeBlocking`, `MajoritySilence`, `MajorityDrain`, `EarlyMajority`, `GrantRaceSafety`, `RaftProjectionFree`, `OverwrittenMinority`.
- `RecoveryEpoch` uses `ReturnVoter`, `RecoveryCrash`, `DelayedSurrender`, `TwoSplit`, `JointRecovery`, `FalseList`, `ExceptionTwo`.

Columns give fast / full. Trace lengths include the initial state.
TLC rounds its elapsed time, and worker ordering can change counts or
the first trace length in a failed run. An arithmetic mutant that
fails in the initial state has no final state-count summary.

| Configuration | Mutation | Expected | Generated | Distinct | TLC time | Trace states |
| --- | --- | --- | ---: | ---: | --- | ---: |
| `KernelBase` | `none` | `pass` | 2 / 2 | 1 / 1 | 00s / 00s | — / — |
| `KernelInduction` | `none` | `pass` | 221,233 / 221,233 | 56,967 / 56,967 | 01s / 00s | — / — |
| `KernelRun` | `none` | `pass` | 43,302 / 43,302 | 5,231 / 5,231 | 00s / 00s | — / — |
| `KernelPairBase` | `none` | `pass` | 2 / 2 | 1 / 1 | 00s / 00s | — / — |
| `KernelPairInduction` | `none` | `pass` | 30,624 / 30,624 | 8,698 / 8,698 | 00s / 00s | — / — |
| `KernelRun` | `none` | `NoPendingMembership` | 393 / 410 | 157 / 163 | 00s / 00s | 4 / 4 |
| `StoreRefinement` | `none` | `pass` | 2,034,484 / 2,034,484 | 881,740 / 881,740 | 26s / 25s | — / — |
| `KernelInduction` | `reserve-over-pin` | `Inv` | 39,545 / 39,545 | 30,635 / 30,635 | 00s / 00s | 2 / 2 |
| `KernelSafety` | `reserve-over-pin` | `Guarantee` | 56,688 / 61,142 | 7,066 / 7,439 | 00s / 00s | 11 / 11 |
| `KernelInduction` | `timed-pin` | `Inv` | 37,779 / 37,779 | 30,652 / 30,652 | 00s / 00s | 2 / 2 |
| `KernelSafety` | `timed-pin` | `Guarantee` | 104,099 / 104,281 | 15,630 / 15,651 | 00s / 00s | 12 / 12 |
| `KernelInduction` | `store-over-reserve` | `Inv` | 28,562 / 28,562 | 28,548 / 28,548 | 00s / 00s | 2 / 2 |
| `KernelSafety` | `store-over-reserve` | `Guarantee` | 9,211 / 9,174 | 1,777 / 1,771 | 00s / 00s | 8 / 8 |
| `KernelInduction` | `unsealed` | `Inv` | 28,877 / 28,877 | 28,656 / 28,656 | 00s / 00s | 2 / 2 |
| `KernelSafety` | `unsealed` | `Guarantee` | 74,156 / 83,846 | 9,059 / 9,891 | 00s / 00s | 11 / 11 |
| `KernelInduction` | `insufficient-blockers` | `Inv` | 28,554 / 28,554 | 28,547 / 28,547 | 00s / 00s | 2 / 2 |
| `KernelSafety` | `insufficient-blockers` | `Guarantee` | 7,505 / 5,997 | 1,485 / 1,282 | 00s / 00s | 7 / 6 |
| `KernelInduction` | `no-seal` | `Inv` | 28,527 / 28,527 | 28,527 / 28,527 | 00s / 00s | 2 / 2 |
| `KernelSafety` | `no-seal` | `Guarantee` | 23,064 / 23,629 | 3,790 / 3,825 | 00s / 00s | 9 / 9 |
| `KernelInduction` | `early-append` | `Inv` | 28,526 / 28,526 | 28,522 / 28,522 | 00s / 00s | 2 / 2 |
| `KernelSafety` | `early-append` | `Guarantee` | 295 / 234 | 143 / 128 | 00s / 00s | 4 / 4 |
| `KernelInduction` | `expire-support` | `Inv` | 28,626 / 28,626 | 28,581 / 28,581 | 00s / 00s | 2 / 2 |
| `KernelSafety` | `expire-support` | `Guarantee` | 17,049 / 22,755 | 3,073 / 3,943 | 00s / 00s | 9 / 9 |
| `KernelInduction` | `old-only` | `Inv` | 84,658 / 84,658 | 41,656 / 41,656 | 01s / 01s | 2 / 2 |
| `KernelSafety` | `old-only` | `Guarantee` | 18,236 / 18,181 | 3,095 / 3,086 | 00s / 00s | 8 / 9 |
| `KernelInduction` | `untagged` | `Inv` | 29,330 / 29,330 | 28,866 / 28,866 | 00s / 00s | 2 / 2 |
| `KernelSafety` | `untagged` | `Guarantee` | 52,568 / 51,237 | 7,367 / 7,194 | 00s / 00s | 10 / 10 |
| `KernelInduction` | `carry-starts` | `Inv` | 173,773 / 173,773 | 48,107 / 48,107 | 01s / 01s | 2 / 2 |
| `KernelSafety` | `carry-starts` | `Guarantee` | 19,411 / 19,403 | 3,013 / 3,011 | 00s / 00s | 8 / 8 |
| `PinBase` | `none` | `pass` | 2 / 2 | 1 / 1 | 00s / 00s | — / — |
| `PinInduction` | `none` | `pass` | 432,677 / 432,677 | 16,406 / 16,406 | 02s / 02s | — / — |
| `PinInduction` | `volatile-pin` | `Retention` | 8,849 / 8,849 | 8,764 / 8,764 | 00s / 00s | 2 / 2 |
| `PinInduction` | `forget-on-overwrite` | `Retention` | 8,599 / 8,599 | 8,585 / 8,585 | 00s / 00s | 2 / 2 |
| `PinInduction` | `reserve-over-pin` | `Inv` | 8,851 / 8,851 | 8,766 / 8,766 | 00s / 00s | 2 / 2 |
| `PinInduction` | `store-over-reserve` | `Inv` | 8,528 / 8,528 | 8,365 / 8,365 | 00s / 00s | 2 / 2 |
| `RecoveryProofBase` | `none` | `pass` | 2 / 2 | 1 / 1 | 00s / 00s | — / — |
| `RecoveryProofInduction` | `none` | `pass` | 169,592 / 169,592 | 50,248 / 50,248 | 01s / 00s | — / — |
| `RecoveryProofRun` | `none` | `pass` | 112,679 / 112,679 | 19,464 / 19,464 | 00s / 00s | — / — |
| `RecoveryPairBase` | `none` | `pass` | 2 / 2 | 1 / 1 | 00s / 00s | — / — |
| `RecoveryPairInduction` | `none` | `pass` | 2,188 / 2,188 | 1,092 / 1,092 | 00s / 00s | — / — |
| `RecoveryProofSafety` | `repeat-surrender` | `Guarantee` | 2,229,463 / 2,226,578 | 319,826 / 319,493 | 02s / 02s | 19 / 19 |
| `RecoveryProofSafety` | `forget-surrender` | `Guarantee` | 1,867,984 / 1,867,988 | 318,148 / 318,148 | 02s / 02s | 23 / 23 |
| `RecoveryProofSafety` | `missing-reply` | `Guarantee` | 85,077 / 85,106 | 18,674 / 18,673 | 00s / 00s | 11 / 11 |
| `RecoveryProofSafety` | `skip-recovery-wait` | `Guarantee` | 1,015 / 1,030 | 389 / 399 | 00s / 00s | 6 / 6 |
| `RecoveryProofSafety` | `joint-recovery` | `Guarantee` | 196,439 / 198,643 | 35,908 / 36,162 | 00s / 00s | 12 / 12 |
| `RecoveryProofSafety` | `false-list` | `Guarantee` | 59,724 / 59,762 | 12,690 / 12,692 | 00s / 00s | 11 / 11 |
| `PromiseTimingBase` | `none` | `pass` | 6 / 6 | 3 / 3 | 00s / 00s | — / — |
| `PromiseTimingInduction` | `none` | `pass` | 7,608,774 / 7,608,774 | 2,590,008 / 2,590,008 | 17s / 16s | — / — |
| `PromiseTimingRun` | `none` | `pass` | 2,871,567 / 2,871,567 | 556,980 / 556,980 | 05s / 04s | — / — |
| `PromiseTimingSafety` | `unscaled-promise` | `Guarantee` | 1,152 / 1,169 | 728 / 738 | 00s / 00s | 5 / 5 |
| `PromiseTimingRun` | `none` | `NoRelease` | 86,442 / 91,961 | 31,304 / 33,284 | 00s / 00s | 8 / 8 |
| `TimingWide4` | `none` | `pass` | 483,837 / 483,837 | 95,040 / 95,040 | 00s / 00s | — / — |
| `TimingWide4Base` | `none` | `pass` | 6 / 6 | 3 / 3 | 00s / 00s | — / — |
| `TimingWide4Induction` | `none` | `pass` | 771,306 / 771,306 | 247,824 / 247,824 | 02s / 01s | — / — |
| `TimingWide4` | `short-wait` | `Guarantee` | 23,483 / 23,122 | 7,703 / 7,611 | 00s / 00s | 7 / 7 |
| `TimingWide4` | `no-latency` | `Guarantee` | 24,016 / 23,453 | 7,854 / 7,694 | 00s / 00s | 7 / 7 |
| `TimingWide4` | `late-watch` | `Guarantee` | 28,932 / 29,756 | 9,664 / 9,862 | 00s / 00s | 7 / 7 |
| `TimingWide4` | `unsafe-wake` | `Guarantee` | 109,751 / 107,609 | 28,210 / 27,638 | 00s / 00s | 9 / 9 |
| `TimingReal4` | `none` | `pass` | 307,059 / 307,059 | 66,384 / 66,384 | 00s / 00s | — / — |
| `TimingReal4Base` | `none` | `pass` | 6 / 6 | 3 / 3 | 00s / 00s | — / — |
| `TimingReal4Induction` | `none` | `pass` | 2,034,036 / 2,034,036 | 542,400 / 542,400 | 18s / 17s | — / — |
| `TimingReal4` | `short-wait` | `Guarantee` | 16,946 / 17,411 | 5,551 / 5,652 | 00s / 00s | 7 / 7 |
| `TimingReal4` | `no-latency` | `Guarantee` | 17,433 / 17,284 | 5,661 / 5,637 | 00s / 00s | 7 / 7 |
| `TimingReal4` | `late-watch` | `Guarantee` | 8,716 / 9,766 | 3,073 / 3,390 | 00s / 00s | 7 / 7 |
| `TimingReal4` | `unsafe-wake` | `Guarantee` | 44,634 / 44,962 | 12,883 / 12,974 | 00s / 00s | 9 / 9 |
| `TimingWide4` | `no-step` | `Guarantee` | 23,414 / 22,129 | 7,682 / 7,278 | 00s / 00s | 7 / 7 |
| `TimingWide4` | `sleep-stalls-watch` | `Guarantee` | 73,797 / 70,114 | 21,250 / 20,318 | 00s / 00s | 8 / 8 |
| `TimingWide4` | `resume-expired` | `Guarantee` | 181,987 / 188,600 | 43,935 / 45,345 | 00s / 00s | 10 / 10 |
| `TimingWide4Induction` | `short-wait` | `Inv` | 223,642 / 223,642 | 157,736 / 157,736 | 01s / 01s | 2 / 2 |
| `TimingWide4Induction` | `no-latency` | `Inv` | 223,642 / 223,642 | 157,736 / 157,736 | 01s / 01s | 2 / 2 |
| `TimingWide4Induction` | `late-watch` | `Inv` | 125,315 / 125,315 | 124,779 / 124,779 | 01s / 01s | 2 / 2 |
| `TimingWide4Induction` | `unsafe-wake` | `Inv` | 129,830 / 129,830 | 126,754 / 126,754 | 01s / 01s | 2 / 2 |
| `TimingWide4Induction` | `no-step` | `Inv` | 223,642 / 223,642 | 157,736 / 157,736 | 01s / 01s | 2 / 2 |
| `TimingWide4Induction` | `sleep-stalls-watch` | `Inv` | 123,994 / 123,994 | 123,994 / 123,994 | 01s / 01s | 2 / 2 |
| `TimingWide4Induction` | `resume-expired` | `Inv` | 129,718 / 129,718 | 126,684 / 126,684 | 01s / 01s | 2 / 2 |
| `BoundWide` | `none` | `pass` | 36,524 / 36,524 | 18,262 / 18,262 | 00s / 00s | — / — |
| `BoundWide` | `one-unit-short` | `SafeRelease` | — / — | — / — | 00s / 00s | 1 / 1 |
| `BoundRealistic` | `none` | `pass` | 18,458 / 18,458 | 9,229 / 9,229 | 00s / 00s | — / — |
| `BoundRealistic` | `one-unit-short` | `SafeRelease` | — / — | — / — | 00s / 00s | 1 / 1 |
| `RaftProjection` | `none` | `pass` | 104 / 104 | 49 / 49 | 00s / 00s | — / — |
| `GrantRace` | `none` | `pass` | 270 / 270 | 136 / 136 | 00s / 00s | — / — |
| `InheritedGrant` | `none` | `pass` | 80 / 80 | 45 / 45 | 00s / 00s | — / — |
| `RebootedMinority` | `none` | `pass` | 108 / 108 | 51 / 51 | 00s / 00s | — / — |
| `LeaderStorage` | `none` | `pass` | 79 / 79 | 25 / 25 | 00s / 00s | — / — |
| `FollowerStorage` | `none` | `pass` | 88 / 88 | 29 / 29 | 00s / 00s | — / — |
| `MinorityCommit` | `none` | `pass` | 36 / 36 | 13 / 13 | 00s / 00s | — / — |
| `DeposedHeartbeat` | `none` | `pass` | 134 / 134 | 52 / 52 | 00s / 00s | — / — |
| `DelayedGrant` | `none` | `pass` | 63 / 63 | 34 / 34 | 00s / 00s | — / — |
| `InheritedMinority` | `none` | `NoInherited` | 98 / 98 | 47 / 47 | 00s / 00s | 25 / 25 |
| `InheritedGrant` | `none` | `NoReplaced` | 74 / 74 | 43 / 43 | 00s / 00s | 28 / 28 |
| `DeposedHeartbeat` | `none` | `NoDeposedAttempt` | 52 / 52 | 30 / 30 | 00s / 00s | 20 / 20 |
| `RaftSmallFree` | `none` | `pass` | 19,299 / 19,299 | 6,264 / 6,264 | 00s / 00s | — / — |
| `TargetPin` | `none` | `NoUnrelatedCarry` | 79 / 79 | 32 / 32 | 00s / 00s | 18 / 18 |
| `TargetPin` | `global-pin` | `pass` | 83 / 83 | 30 / 30 | 00s / 00s | — / — |
| `TargetPin` | `none` | `NoTargetStopped` | 105 / 105 | 40 / 40 | 00s / 00s | 20 / 20 |
| `ThreeBlocking` | `none` | `pass` | 40 / 40 | 23 / 23 | 00s / 00s | — / — |
| `ThreeBlocking` | `single-promise` | `Guarantee` | 30 / 30 | 19 / 19 | 00s / 00s | 12 / 12 |
| `MajoritySilence` | `none` | `pass` | 19 / 19 | 10 / 10 | 00s / 00s | — / — |
| `MajoritySilence` | `promise-with-majority` | `NoMajorityPromise` | 20 / 20 | 11 / 11 | 00s / 00s | 9 / 9 |
| `MajorityDrain` | `none` | `NoReplaced` | 552 / 594 | 263 / 278 | 00s / 00s | 36 / 36 |
| `MajorityDrain` | `none` | `pass` | 1,026 / 1,026 | 399 / 399 | 00s / 00s | — / — |
| `MajorityDrain` | `promise-with-majority` | `NoRefreshedStall` | 487 / 497 | 331 / 341 | 00s / 00s | 31 / 31 |
| `InheritedMinority` | `timed-pin` | `Guarantee` | 198 / 194 | 103 / 101 | 00s / 00s | 23 / 23 |
| `EarlyMajority` | `legacy-gates` | `Guarantee` | 55 / 55 | 39 / 39 | 00s / 00s | 17 / 17 |
| `RebootedMinority` | `volatile-pin` | `Guarantee` | 204 / 206 | 106 / 107 | 00s / 00s | 25 / 25 |
| `LeaderStorage` | `leader-over-promise` | `Guarantee` | 189 / 193 | 61 / 62 | 00s / 00s | 12 / 12 |
| `FollowerStorage` | `follower-over-promise` | `Guarantee` | 110 / 110 | 39 / 39 | 00s / 00s | 12 / 12 |
| `MinorityCommit` | `commit-minority` | `Guarantee` | 34 / 34 | 14 / 14 | 00s / 00s | 9 / 9 |
| `GrantRaceSafety` | `ignore-grant-cutoff` | `Guarantee` | 228 / 228 | 76 / 76 | 00s / 00s | 18 / 18 |
| `DeposedHeartbeat` | `stale-append` | `Guarantee` | 226 / 226 | 81 / 81 | 00s / 00s | 25 / 25 |
| `DelayedGrant` | `receipt-clock` | `Guarantee` | 61 / 61 | 34 / 34 | 00s / 00s | 21 / 21 |
| `ReturnVoter` | `none` | `pass` | 34 / 34 | 14 / 14 | 00s / 00s | — / — |
| `RecoveryCrash` | `none` | `pass` | 194 / 194 | 57 / 57 | 00s / 00s | — / — |
| `DelayedSurrender` | `none` | `pass` | 28 / 28 | 12 / 12 | 00s / 00s | — / — |
| `TwoSplit` | `none` | `pass` | 39 / 39 | 12 / 12 | 00s / 00s | — / — |
| `JointRecovery` | `none` | `pass` | 39 / 39 | 12 / 12 | 00s / 00s | — / — |
| `ReturnVoter` | `none` | `NoReturnedVoter` | 34 / 34 | 14 / 14 | 00s / 00s | 14 / 14 |
| `RecoveryCrash` | `none` | `NoRecoveredSnapshot` | 176 / 176 | 52 / 52 | 00s / 00s | 14 / 14 |
| `DelayedSurrender` | `none` | `NoRecoveredSnapshot` | 26 / 26 | 11 / 11 | 00s / 00s | 11 / 11 |
| `TwoSplit` | `none` | `NoContinuedSplit` | 36 / 36 | 12 / 12 | 00s / 00s | 12 / 12 |
| `RecoveryCrash` | `missing-reply` | `Guarantee` | 281 / 281 | 86 / 86 | 00s / 00s | 17 / 17 |
| `FalseList` | `false-list` | `Guarantee` | 24 / 24 | 9 / 9 | 00s / 00s | 9 / 9 |
| `ExceptionTwo` | `false-list` | `NoDuplicatePhysical` | 26 / 26 | 10 / 10 | 00s / 00s | 10 / 10 |
| `JointRecovery` | `joint-recovery` | `Guarantee` | 68 / 68 | 21 / 21 | 00s / 00s | 11 / 11 |
| `TimingWide4` | `none` | `NoAwakeReplacement` | 250,318 / 250,379 | 57,330 / 57,359 | 00s / 00s | 11 / 11 |
| `RaftProjectionFree` | `none` | `pass` | — / 3,961,037 | — / 903,582 | — / 01min 42s | — / — |
| `OverwrittenMinority` | `none` | `ProjectionStep` | — / 43 | — / 26 | — / 00s | — / 14 |
