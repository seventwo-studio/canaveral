# Lease proof layers

Phase 1 acceptance is pending. The old commit service read live peer
terms and rejected inherited entries at commit time. That service has
been removed. The current model separates the protocol obligations by
the evidence each participant can actually obtain.

| Layer | Evidence |
| --- | --- |
| [RaftLease](RaftLease.tla) | **Scripted witnesses.** A proposal is an immutable log entry. A replica durably stores an AppendEntries suffix after matching the predecessor. An elected successor appends a barrier in its own term and commits the prefix through that barrier using its locally received replication matches. Application walks that prefix unconditionally. |
| [ReservationKernel](ReservationKernel.tla) | **Proven by finite induction** for the three-to-two voter change and checked base and step for the stable two-voter case. The contract projects any authentic Raft loss certificate into scoped durable storage evidence for the same unresolved slot. It overapproximates the attainable quorums by allowing any quorum of that historical evidence to choose the loss. |
| [PinProof](PinProof.tla) and [LossPins](LossPins.tla) | **Proven by finite induction** for logs of length at most three with three term values. Local overwrite cannot release a pin. The exact merge, fresh-loss detection, and storage/application pin functions are used by the executable Raft layer. |
| [HostTiming](HostTiming.tla) | **Proven by finite induction** at both checked clock ratios, for one grant and the finite clock domains below. The composed controller, host, pause and watchdog check establishes a proposal-time stop permit. The continuous timing formula has a separate arithmetic check. |
| [RecoveryProof](RecoveryProof.tla) | **Proven by finite induction** for the fixed, genuinely fenced roster in the two- and four-voter configurations. The drain event is an assumed timing interface. It follows durable surrender evidence and covers physical execution until stop. |
| [RecoveryEpoch](RecoveryEpoch.tla) | **Scripted witnesses.** These exercise waiting, the race, snapshot selection, old-epoch refusal and the return to a recovered voter set. Promotion represents an authenticated committed membership update in the new group. No joint Raft recovery refinement is proved. |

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

There is an availability consequence for D31. If a durable minority
pin is unresolved and the host can only reach its signer, that voter
cannot promise even if it reports no majority. An existing lease or
promise can then expire and stop the host. The checked safety rules do
not justify unconditional continuation in that split. The owner needs
to decide whether to qualify D31 or require another mechanism for
resolving old authority.

The prefix projection in `RaftProjection`, `GrantRace` and
`InheritedGrant` checks the reservation invariant on each state of
those **bounded scheduled** executions. It is not a machine-checked
trace refinement for all Raft schedules. In particular it fixes one
workload generation and does not refine dynamic Raft membership or
multi-group recovery. [Refinement obligations](refinement.md) gives
the remaining boundary the Rust implementation must satisfy.

The missing refinement should be checked per unresolved index. Project
an authenticated successful store to a scoped pin for that index.
Project normal Raft commit to historical storage evidence, and project
only committed application to retirement of that evidence. Elections,
retries and message loss need not appear in the kernel. A complete
reduction still needs a proof that these omitted transitions preserve
the projection, notably during a majority change or snapshot install,
and that advancing the index preserves grant and revocation authority
for the next workload generation.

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
Snapshot choice uses the highest committed position in the replies;
the new group starts at a fresh epoch and its own index origin.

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

## Run

```sh
models/lease/check.sh fast
models/lease/check.sh full
models/lease/check.sh one KernelInduction ReservationKernel none pass
models/lease/check.sh one PinInduction PinProof forget-on-overwrite Retention
models/lease/check.sh one TimingReal4Induction HostTiming none pass
LEASE_TRACE=1 models/lease/check.sh one InheritedMinority RaftLease timed-pin Guarantee
```

The runner pins official TLA+ v1.8.0 with SHA-256
`05d7411488abe0abaa2a9f6c8cbb2a1cfa5003e25775b3b8e4c80999bb32f63e`.
The release JAR's `License.txt` identifies the TLA+ tools license as MIT.
Bundled dependencies include their own license files. The runner defaults
to two TLC workers and a 1 GiB Java heap. It accepts up to six workers
and 8 GiB. Fast and full run the same proof checks and regressions.

| Configuration family | Bounds |
| --- | --- |
| `KernelBase`, `KernelInduction`, `KernelRun`, `KernelSafety` | One unresolved decision slot, old voters `{1,2,3}`, new voters `{2,3}`. Reservation clocks and stop tails are represented by live authority envelopes. Pair variants use `{1,2}` for both lists. |
| `PinBase`, `PinInduction` | One replica, log positions 1–3, terms 1–3, symbolic held reservation. |
| `TimingWide4*`, `TimingReal4*` | Three host identities including arbitrary original and destination, one controller, one grant, five real ticks. Wide parameters `(D,S,a,b,E,L)=(2,1,1,2,2,1)`, realistic ratio `(200,100,100,101,1,1)`. The short grants keep the time lattice tractable. |
| `BoundWide`, `BoundRealistic` | Arithmetic rate limits respectively 1–2 and 100–101. Lease and stop are 9,000 and 100 centiseconds, with 25 centiseconds of latency at the slow rate and 10 centiseconds of wake error in controller units. |
| Raft schedules | Two voters (three in `DeposedHeartbeat`), three host identities, one fixed initial host, three log entries, terms 1–3, at most eight ticks and 35 scheduled transitions. Exact clocks, grant 2, promise 4, stop tail 1. |
| `RecoveryProof*`, `RecoveryPair*` | Four voters with two genuinely fenced, or two with one fenced. Three host identities, one old and one possible new generation, symbolic drain, no time horizon. |
| Recovery schedules | Three hosts, at most eight ticks, grant 2, promise 3, stop 1. Either two voters with one listed, four voters with two listed, or joint lists `{1,2}` to `{2,3}` with voter 2 listed. |

## Measured results

On the local arm64 Mac with OpenJDK 21.0.13.1 and TLC v1.8.0, fast took
179.36 s wall time and full took 155.90 s. Each completed
109 checks. All 34 positive checks exhausted their configured
graphs. The other 75 runs found the expected invariant or action-property
violation. No simulation was used.

Run any table entry as `models/lease/check.sh one CONFIG MODULE MUTATION EXPECTED`.
For a `No*` reachability target, repeat the target after
`EXPECTED` so it is added as an invariant. To reproduce the main suite's
one-grant `TimingPermit` checks, append `TimingPermit` to the positive
`TimingWide4` and `TimingReal4` commands. Set `LEASE_TRACE=1` to print
the complete trace. Configuration names map to modules as follows.

- `ReservationKernel` uses `KernelBase`, `KernelInduction`, `KernelRun`, `KernelPairBase`, `KernelPairInduction`, `KernelSafety`.
- `PinProof` uses `PinBase`, `PinInduction`.
- `RecoveryProof` uses `RecoveryProofBase`, `RecoveryProofInduction`, `RecoveryProofRun`, `RecoveryPairBase`, `RecoveryPairInduction`, `RecoveryProofSafety`.
- `HostTiming` uses `TimingWide4`, `TimingWide4Base`, `TimingWide4Induction`, `TimingReal4`, `TimingReal4Base`, `TimingReal4Induction`.
- `TimingBound` uses `BoundWide`, `BoundRealistic`.
- `RaftLease` uses `RaftProjection`, `GrantRace`, `InheritedGrant`, `RebootedMinority`, `LeaderStorage`, `FollowerStorage`, `MinorityCommit`, `DeposedHeartbeat`, `DelayedGrant`, `InheritedMinority`, `EarlyMajority`, `GrantRaceSafety`.
- `RecoveryEpoch` uses `ReturnVoter`, `RecoveryCrash`, `DelayedSurrender`, `TwoSplit`, `JointRecovery`, `FalseList`, `ExceptionTwo`.

State counts and elapsed TLC time are fast / full. TLC rounds its own
timer to seconds. Counterexample counts are the explored prefix of the
search and can vary with worker scheduling. Trace lengths include the
initial state.

| Configuration | Mutation | Expected | Generated | Distinct | TLC time | Trace states |
| --- | --- | --- | ---: | ---: | --- | ---: |
| `KernelBase` | `none` | `pass` | 2 / 2 | 1 / 1 | 00s / 00s | — |
| `KernelInduction` | `none` | `pass` | 95,431 / 95,431 | 23,533 / 23,533 | 01s / 00s | — |
| `KernelRun` | `none` | `pass` | 32,424 / 32,424 | 4,350 / 4,350 | 00s / 00s | — |
| `KernelPairBase` | `none` | `pass` | 2 / 2 | 1 / 1 | 00s / 00s | — |
| `KernelPairInduction` | `none` | `pass` | 17,311 / 17,311 | 4,571 / 4,571 | 00s / 00s | — |
| `KernelInduction` | `reserve-over-pin` | `Inv` | 22,158 / 22,158 | 13,112 / 13,112 | 00s / 00s | 2 |
| `KernelSafety` | `reserve-over-pin` | `Guarantee` | 49,517 / 49,840 | 6,356 / 6,393 | 00s / 00s | 12 |
| `KernelInduction` | `timed-pin` | `Inv` | 20,384 / 20,384 | 13,122 / 13,122 | 00s / 00s | 2 |
| `KernelSafety` | `timed-pin` | `Guarantee` | 80,474 / 80,168 | 13,008 / 12,964 | 00s / 00s | 13 |
| `KernelInduction` | `store-over-reserve` | `Inv` | 20,534 / 20,534 | 13,160 / 13,160 | 00s / 00s | 2 |
| `KernelSafety` | `store-over-reserve` | `Guarantee` | 10,837 / 10,770 | 2,124 / 2,114 | 00s / 00s | 9 |
| `KernelInduction` | `unsealed` | `Inv` | 12,293 / 12,293 | 11,929 / 11,929 | 00s / 00s | 2 |
| `KernelSafety` | `unsealed` | `Guarantee` | 76,834 / 75,699 | 9,179 / 9,062 | 00s / 00s | 12 |
| `KernelInduction` | `insufficient-blockers` | `Inv` | 11,980 / 11,980 | 11,830 / 11,830 | 00s / 00s | 2 |
| `KernelSafety` | `insufficient-blockers` | `Guarantee` | 14,195 / 13,903 | 2,241 / 2,205 | 00s / 00s | 7 |
| `KernelInduction` | `no-seal` | `Inv` | 11,955 / 11,955 | 11,812 / 11,812 | 00s / 00s | 2 |
| `KernelSafety` | `no-seal` | `Guarantee` | 22,586 / 22,537 | 3,626 / 3,621 | 00s / 00s | 10 |
| `KernelInduction` | `early-append` | `Inv` | 11,965 / 11,965 | 11,820 / 11,820 | 00s / 00s | 2 |
| `KernelSafety` | `early-append` | `Guarantee` | 2,089 / 2,123 | 634 / 637 | 00s / 00s | 6 |
| `KernelInduction` | `expire-support` | `Inv` | 12,048 / 12,048 | 11,860 / 11,860 | 00s / 00s | 2 |
| `KernelSafety` | `expire-support` | `Guarantee` | 22,941 / 22,839 | 3,907 / 3,900 | 00s / 00s | 10 |
| `KernelInduction` | `old-only` | `Inv` | 22,978 / 22,978 | 13,793 / 13,793 | 00s / 00s | 2 |
| `KernelSafety` | `old-only` | `Guarantee` | 17,907 / 17,962 | 3,177 / 3,179 | 00s / 00s | 9 / 10 |
| `KernelInduction` | `untagged` | `Inv` | 12,694 / 12,694 | 12,087 / 12,087 | 00s / 00s | 2 |
| `KernelSafety` | `untagged` | `Guarantee` | 49,898 / 51,334 | 7,175 / 7,295 | 00s / 00s | 11 |
| `KernelInduction` | `carry-starts` | `Inv` | 98,040 / 98,040 | 22,723 / 22,723 | 00s / 00s | 2 |
| `KernelSafety` | `carry-starts` | `Guarantee` | 20,382 / 20,762 | 3,030 / 3,056 | 00s / 00s | 10 |
| `PinBase` | `none` | `pass` | 2 / 2 | 1 / 1 | 00s / 00s | — |
| `PinInduction` | `none` | `pass` | 7,616,386 / 7,616,386 | 57,612 / 57,612 | 43s / 47s | — |
| `PinInduction` | `volatile-pin` | `Retention` | 32,308 / 32,308 | 30,982 / 30,982 | 00s / 01s | 2 |
| `PinInduction` | `forget-on-overwrite` | `Retention` | 30,150 / 30,150 | 29,885 / 29,885 | 00s / 01s | 2 |
| `PinInduction` | `reserve-over-pin` | `Inv` | 32,309 / 32,309 | 30,984 / 30,984 | 00s / 01s | 2 |
| `PinInduction` | `store-over-reserve` | `Inv` | 30,710 / 30,710 | 29,628 / 29,628 | 00s / 01s | 2 |
| `RecoveryProofBase` | `none` | `pass` | 2 / 2 | 1 / 1 | 00s / 00s | — |
| `RecoveryProofInduction` | `none` | `pass` | 11,104 / 11,104 | 3,456 / 3,456 | 00s / 00s | — |
| `RecoveryProofRun` | `none` | `pass` | 5,281 / 5,281 | 960 / 960 | 00s / 00s | — |
| `RecoveryPairBase` | `none` | `pass` | 2 / 2 | 1 / 1 | 00s / 00s | — |
| `RecoveryPairInduction` | `none` | `pass` | 258 / 258 | 128 / 128 | 00s / 00s | — |
| `RecoveryProofInduction` | `repeat-surrender` | `Inv` | 2,247 / 2,247 | 1,912 / 1,912 | 00s / 00s | 2 |
| `RecoveryProofSafety` | `repeat-surrender` | `Guarantee` | 31,060 / 30,931 | 4,735 / 4,733 | 00s / 00s | 15 |
| `RecoveryProofInduction` | `forget-surrender` | `Inv` | 2,195 / 2,195 | 1,912 / 1,912 | 00s / 00s | 2 |
| `RecoveryProofSafety` | `forget-surrender` | `Guarantee` | 27,428 / 27,950 | 4,965 / 5,035 | 00s / 00s | 19 |
| `RecoveryProofInduction` | `missing-reply` | `Inv` | 2,877 / 2,877 | 2,074 / 2,074 | 00s / 00s | 2 |
| `RecoveryProofSafety` | `missing-reply` | `Guarantee` | 5,132 / 5,090 | 1,241 / 1,241 | 00s / 00s | 8 |
| `RecoveryProofInduction` | `skip-recovery-wait` | `Inv` | 4,305 / 4,305 | 2,411 / 2,411 | 00s / 00s | 2 |
| `RecoveryProofSafety` | `skip-recovery-wait` | `Guarantee` | 1,273 / 1,560 | 410 / 469 | 00s / 00s | 6 |
| `TimingWide4` | `none` | `pass` | 483,837 / 483,837 | 95,040 / 95,040 | 00s / 04s | — |
| `TimingWide4Base` | `none` | `pass` | 6 / 6 | 3 / 3 | 00s / 00s | — |
| `TimingWide4Induction` | `none` | `pass` | 771,306 / 771,306 | 247,824 / 247,824 | 01s / 10s | — |
| `TimingWide4` | `short-wait` | `Guarantee` | 22,296 / 23,430 | 7,343 / 7,688 | 00s / 00s | 7 |
| `TimingWide4` | `no-latency` | `Guarantee` | 22,562 / 23,377 | 7,428 / 7,674 | 00s / 00s | 7 |
| `TimingWide4` | `late-watch` | `Guarantee` | 28,756 / 29,027 | 9,630 / 9,678 | 00s / 00s | 7 |
| `TimingWide4` | `unsafe-wake` | `Guarantee` | 97,619 / 106,764 | 25,535 / 27,489 | 00s / 01s | 9 |
| `TimingReal4` | `none` | `pass` | 307,059 / 307,059 | 66,384 / 66,384 | 00s / 01s | — |
| `TimingReal4Base` | `none` | `pass` | 6 / 6 | 3 / 3 | 00s / 00s | — |
| `TimingReal4Induction` | `none` | `pass` | 2,034,036 / 2,034,036 | 542,400 / 542,400 | 25s / 20s | — |
| `TimingReal4` | `short-wait` | `Guarantee` | 17,206 / 16,115 | 5,617 / 5,323 | 00s / 00s | 7 |
| `TimingReal4` | `no-latency` | `Guarantee` | 17,360 / 13,509 | 5,644 / 4,471 | 00s / 00s | 7 |
| `TimingReal4` | `late-watch` | `Guarantee` | 8,867 / 10,807 | 3,122 / 3,652 | 00s / 00s | 7 |
| `TimingReal4` | `unsafe-wake` | `Guarantee` | 44,955 / 46,133 | 12,974 / 13,274 | 00s / 00s | 9 |
| `TimingWide4` | `no-step` | `Guarantee` | 23,384 / 19,670 | 7,676 / 6,571 | 00s / 00s | 7 |
| `TimingWide4` | `sleep-stalls-watch` | `Guarantee` | 73,769 / 73,800 | 21,246 / 21,250 | 01s / 00s | 8 |
| `TimingWide4` | `resume-expired` | `Guarantee` | 181,990 / 182,682 | 43,935 / 44,121 | 02s / 00s | 10 |
| `TimingWide4Induction` | `short-wait` | `Inv` | 223,642 / 223,642 | 157,736 / 157,736 | 09s / 01s | 2 |
| `TimingWide4Induction` | `no-latency` | `Inv` | 223,642 / 223,642 | 157,736 / 157,736 | 08s / 01s | 2 |
| `TimingWide4Induction` | `late-watch` | `Inv` | 125,315 / 125,315 | 124,779 / 124,779 | 06s / 01s | 2 |
| `TimingWide4Induction` | `unsafe-wake` | `Inv` | 129,830 / 129,830 | 126,754 / 126,754 | 07s / 01s | 2 |
| `TimingWide4Induction` | `no-step` | `Inv` | 223,642 / 223,642 | 157,736 / 157,736 | 07s / 01s | 2 |
| `TimingWide4Induction` | `sleep-stalls-watch` | `Inv` | 123,994 / 123,994 | 123,994 / 123,994 | 03s / 01s | 2 |
| `TimingWide4Induction` | `resume-expired` | `Inv` | 129,718 / 129,718 | 126,684 / 126,684 | 03s / 01s | 2 |
| `BoundWide` | `none` | `pass` | 36,524 / 36,524 | 18,262 / 18,262 | 00s / 00s | — |
| `BoundWide` | `one-unit-short` | `SafeRelease` | — / — | — / — | 00s / 00s | 1 |
| `BoundRealistic` | `none` | `pass` | 18,458 / 18,458 | 9,229 / 9,229 | 00s / 00s | — |
| `BoundRealistic` | `one-unit-short` | `SafeRelease` | — / — | — / — | 00s / 00s | 1 |
| `RaftProjection` | `none` | `pass` | 109 / 109 | 49 / 49 | 00s / 00s | — |
| `GrantRace` | `none` | `pass` | 275 / 275 | 128 / 128 | 00s / 00s | — |
| `InheritedGrant` | `none` | `pass` | 83 / 83 | 45 / 45 | 00s / 00s | — |
| `RebootedMinority` | `none` | `pass` | 113 / 113 | 51 / 51 | 00s / 00s | — |
| `LeaderStorage` | `none` | `pass` | 75 / 75 | 22 / 22 | 00s / 00s | — |
| `FollowerStorage` | `none` | `pass` | 91 / 91 | 29 / 29 | 00s / 00s | — |
| `MinorityCommit` | `none` | `pass` | 39 / 39 | 13 / 13 | 00s / 00s | — |
| `DeposedHeartbeat` | `none` | `pass` | 134 / 134 | 52 / 52 | 00s / 00s | — |
| `DelayedGrant` | `none` | `pass` | 64 / 64 | 34 / 34 | 00s / 00s | — |
| `InheritedMinority` | `none` | `NoInherited` | 103 / 103 | 47 / 47 | 00s / 00s | 25 |
| `InheritedGrant` | `none` | `NoReplaced` | 77 / 77 | 43 / 43 | 00s / 00s | 28 |
| `DeposedHeartbeat` | `none` | `NoDeposedAttempt` | 52 / 52 | 30 / 30 | 00s / 00s | 20 |
| `InheritedMinority` | `timed-pin` | `Guarantee` | 203 / 201 | 101 / 100 | 00s / 00s | 23 |
| `EarlyMajority` | `legacy-gates` | `Guarantee` | 65 / 65 | 39 / 39 | 00s / 00s | 17 |
| `RebootedMinority` | `volatile-pin` | `Guarantee` | 211 / 211 | 105 / 105 | 00s / 00s | 25 |
| `LeaderStorage` | `leader-over-promise` | `Guarantee` | 209 / 189 | 64 / 59 | 00s / 00s | 12 |
| `FollowerStorage` | `follower-over-promise` | `Guarantee` | 105 / 109 | 37 / 38 | 00s / 00s | 12 |
| `MinorityCommit` | `commit-minority` | `Guarantee` | 37 / 37 | 14 / 14 | 00s / 00s | 9 |
| `GrantRaceSafety` | `ignore-grant-cutoff` | `Guarantee` | 235 / 235 | 77 / 77 | 00s / 00s | 18 |
| `DeposedHeartbeat` | `stale-append` | `Guarantee` | 232 / 232 | 82 / 82 | 00s / 00s | 25 |
| `DelayedGrant` | `receipt-clock` | `Guarantee` | 62 / 62 | 34 / 34 | 00s / 00s | 21 |
| `ReturnVoter` | `none` | `pass` | 34 / 34 | 14 / 14 | 00s / 00s | — |
| `RecoveryCrash` | `none` | `pass` | 194 / 194 | 57 / 57 | 00s / 00s | — |
| `DelayedSurrender` | `none` | `pass` | 28 / 28 | 12 / 12 | 00s / 00s | — |
| `TwoSplit` | `none` | `pass` | 39 / 39 | 12 / 12 | 00s / 00s | — |
| `JointRecovery` | `none` | `pass` | 39 / 39 | 12 / 12 | 00s / 00s | — |
| `ReturnVoter` | `none` | `NoReturnedVoter` | 34 / 34 | 14 / 14 | 00s / 00s | 14 |
| `RecoveryCrash` | `none` | `NoRecoveredSnapshot` | 176 / 176 | 52 / 52 | 00s / 00s | 14 |
| `DelayedSurrender` | `none` | `NoRecoveredSnapshot` | 26 / 26 | 11 / 11 | 00s / 00s | 11 |
| `TwoSplit` | `none` | `NoContinuedSplit` | 36 / 36 | 12 / 12 | 00s / 00s | 12 |
| `RecoveryCrash` | `missing-reply` | `Guarantee` | 281 / 281 | 86 / 86 | 00s / 00s | 17 |
| `FalseList` | `false-list` | `Guarantee` | 24 / 24 | 9 / 9 | 00s / 00s | 9 |
| `ExceptionTwo` | `false-list` | `NoDuplicatePhysical` | 26 / 26 | 10 / 10 | 00s / 00s | 10 |
| `JointRecovery` | `joint-recovery` | `Guarantee` | 68 / 68 | 21 / 21 | 00s / 00s | 11 |
| `TimingWide4` | `none` | `NoAwakeReplacement` | 242,216 / 250,318 | 55,710 / 57,330 | 00s / 00s | 11 |
