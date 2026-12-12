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

A leader signs only a grant entry in its own term. On `InheritedGrant`
the successor applies the inherited grant, records its cutoff and sends
nothing; `OwnTermGrant` holds, and the `sign-inherited` mutation sends
the inherited grant and violates it. `GrantRace`, `StaleGrant`,
`SameTickGrant`, `DelayedGrant` and `DeposedHeartbeat` also check
`OwnTermGrant`. These are scheduled checks; `OrdinaryRenewal` checks
the same rule exhaustively within its bounds.

Signing freshness is modelled as a guard on the wire action and checked
on two schedules. `CommitPrefix` counts the leader's recorded
replication matches, so commit alone says nothing about current contact.
`Apply` sends a grant only under `FreshMajority`: a majority, counting
the leader, has acknowledged a round the leader sent at its current
clock reading. In the checked schedules that round is sent after the
heartbeat arrived; no check distinguishes an acknowledgement of a round
sent before the heartbeat within the same reading.
Acknowledgements of rounds sent at an earlier reading never count.
Without that contact the entry still applies and records its cutoff,
but no grant is sent and the host must retry. The guard is defined at
the granularity of the leader's clock reading, and the leader observes
no link state, so a cut within the reading of the acknowledgements is
not distinguished.

- On `StaleGrant` the leader collects its acknowledgement, loses both
  directions to the other voter, waits two ticks and then commits and
  applies. `NoIsolatedGrant` holds; `stale-sign` removes the guard and
  violates it. `StaleGrant / stale-sign / pass` delivers that isolated
  grant and the configuration's invariants, `Guarantee` among them,
  still hold: the grant arrives after its send-time deadline and
  extends nothing.
- `SameTickGrant` is the zero-tick case with three voters. The leader
  is cut off from both other voters in the same reading as its
  acknowledgement, so the guard passes and the isolated leader signs
  (witness `NoIsolatedGrant`). The host uses the grant (witness
  `NoRenewal`), the other two voters elect a successor, which inherits
  the grant, waits from its cutoff and replaces the host (witness
  `NoReplaced`). `Guarantee` holds throughout, because the deadline runs
  from the heartbeat's send time.
- `GrantRace / NoRenewal` witnesses that a grant signed with fresh
  contact still extends the host's deadline.

Limits: these are scheduled checks, not an unrestricted proof. The free
configurations either have one voter, where the guard is vacuous, or
stop before a two-voter grant. `OrdinaryRenewal` still takes commit and
apply as trusted inputs. The freshness bound (D30) and discarding
acknowledgements after an observed loss of contact are implementation
requirements in the [signing contract](refinement.md#commit-and-signing),
not model checks. `Guarantee` is shown not to rest on the guard in two
cases only: `StaleGrant` with the guard removed (`stale-sign`), and
`SameTickGrant`, where the guard passes despite isolation.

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

The wire now projects every log index in the bounded single epoch.
It derives the slot's old or joint phase from the committed prefix
strictly before that slot, and keeps scope-tagged historical stores
and promise reservations. A committed conflicting entry aborts the
slot. Local application still retires that replica's physical pin,
including a historical pin at an earlier aborted index. A joint
store can update both scopes atomically. Clock expiry can retire a
certificate and several reservations in one step. The corresponding
kernel batch is monotone and can be decomposed by ending the
expired certificate first, then releasing unsupported reservations.

`RetryLaterIndex` follows a minority loss at index 2, its committed
abort, a new grant, and the replacement at index 4 while the minority
pin remains. `JointLeaderLoss` commits a joint prefix, elects a new
leader and projects a committed loss at the following index.
`UnsealedFinal` reaches a stale host carried by old-list promises
and stores a later loss on a new-list majority. The finalisation
request is refused because the old-majority seal certificate is
absent, and the new-list majority alone cannot commit in joint mode.
The wire still has no seal-certificate producer or final activation.

`DecisionRefinement` normalizes one selected epoch/index to remove
duplicate enumeration. It exercises application attempts at other
keys. Removing the matching-key guard violates retention. It still
takes exact-entry replication matches as inputs. The bounded free
checks enumerate the actual Raft wire actions for one and two voters
with per-index step simulation.

The missing cross-layer lemma is that each accepted replication
match for an entry at a given epoch, term and index comes from a
matching persisted prefix at the effective membership for that
index. Establish that lemma over append, acknowledgement, election,
and commit/replay, then lift the slot relation across prefixes and
seal-backed final activation. The longer scripts exercise that lift
on selected executions. No arbitrary-state proof of the whole wire
or repeated clocks follows from those scripts.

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

The promise bounds are sufficient on the checked lattices. The exact
one-unit-short variants also pass both promise models. These coarse
integer clocks cannot distinguish that last unit at the critical edge.
The prescribed conservative bound can delay progress; retain it pending
a finer lattice or hardware evidence. The unscaled variants are
unsafe. That statement is separate from the arithmetic check.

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
The timed induction records the last old renewal. A renewal can
extend old execution only while one eligible list still has a blocking
set of unpledged, physically unfenced signers, and existing execution
is still usable. The candidate must demonstrate the cut when it
self-surrenders. Induction then ensures no later old renewal. Other candidates use their own
elapsed clock and can start later. The eligibility condition is fewer
than a blocking set of possible signers after that self-surrender; the
model no longer uses a half-listed approval predicate. Snapshot rank
is a separate data-consistency obligation. The scheduled wire model
chooses the highest committed reply position and starts a fresh epoch
with its own index origin.

Both recovery layers check `SingleRecovery`: at most one candidate
boots a new group. `Guarantee` alone cannot say this, because its
physical set holds host IDs, so two groups that have not started, or
two starts on one host, count once. `RecoveryCrash` includes competing
approvals, a durable surrender followed by crash and restart, and a
successful recovery from the higher survivor snapshot on the
noncompeting branch. A timed mutation allowing a missing reply boots
competing groups and fails `SingleRecovery` directly in both
`RecoveryCrash` and `RecoverySingle`. `RecoveryCrashSafety` is the same
schedule checking `Guarantee` alone, so the same mutation still reaches
the later duplicate execution as a separate run. `ReturnVoter` raises the incarnation, rejects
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
durability, `missing-reply` drops the complete survivor certificate
(these three also fail `RecoverySingle/SingleRecovery`),
`skip-recovery-wait` drops the elapsed drain, `joint-recovery`
allows approval without a certified union, and `false-list`
supplies a false physical fence. The last is the documented operator
exception. The `ignore-cut` mutant uses a roster with too many
remaining old signers, allowing a real post-cut renewal. Neither unmutated stable recovery nor the authenticated
joint cut violated `Guarantee` in the checked layers.

## Architecture cases

| Case in Leases and timing | Evidence and scope |
| --- | --- |
| 1. Staggered acknowledgements and promises | The arbitrary kernel states include historical partial storage and concurrent reservations on other voters. `InheritedMinority` witnesses the pivot while an old loss is unresolved. |
| 2. Clock skew and forced stop | Both `HostTiming` clock ratios include a physical stop tail. The fast clock and wake/latency mutations reach `Guarantee`. |
| 3. Old, joint and removed voter lists | The kernel inducts over all three phases. Removing the seal, list tags, or one scoped majority reaches `Guarantee` in the unrestricted kernel. Raft membership refinement is pending. |
| 4. Delayed or replayed renewal | `DelayedGrant` delivers an old grant after replacement. Using receipt time fails `Guarantee`. `InheritedGrant` covers the cutoff of a grant inherited under a barrier, which the successor applies but never signs (`sign-inherited` violates `OwnTermGrant`). `StaleGrant` checks that a leader whose acknowledgements predate its current clock reading sends no grant; `stale-sign` sends one. `SameTickGrant` witnesses that a cut within the reading of the acknowledgements is not distinguished and checks `Guarantee` through delivery of that isolated grant. These checks are scheduled, not unrestricted. Cross-incarnation renewal and message replay in the executable Raft layer remain pending. |
| 5. Deposed leader still receives heartbeats | `DeposedHeartbeat` elects a successor through a third voter. The former leader opens a renewal using a heartbeat it still receives. Accepting its stale-term append fails `Guarantee`. |
| 6. Maintenance request, installation and stop | **Open.** `MaintenanceInstall` and `MaintenanceRaftTiming` check the crash windows, exact-offer arming and the stop bound within their bounds, under the models' reading of item 10 that awaits the owner (P10a). Composition with the wire is pending. |
| 7. Expiry, missed revocation and readmission | `ReturnVoter` witnesses clean admission in a new recovery epoch. Ordinary renewal after expiry with a missed revocation remains pending. |

## Safe to build now

The acceptance table clears (a) the ordinary-grant supervisor, (b) the
restricted store gate, and (c) fixed-roster heartbeat renewal to build
within their runtime contracts. The table names each package's tests
before enablement and the evidence still needed to lift its restrictions.
Package (d), declaring loss, is not cleared; see
[Fixed-roster loss is not cleared](#fixed-roster-loss-is-not-cleared).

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
- **Recovery by approval.** Use a checked recovery cut and bind the
  drain to the latest actual old authority. Approval during a joint
  roster is a separate owner decision below.
- **Fencing and A node returns.** Adopt the reviewed supervisor
  contract for physical pause/stop, local authority and clock origin,
  and durable admission floors. Do not equate receiver replay tests
  with native cleanup or committed Raft re-enrollment.
- **Leases and timing, replication can wait.** Use a retryable admission
  point before suffix consumption, with independent prefix probes.
  Duplicate votes and covered snapshots still consult current
  authority, and success requires durable evidence.

### Owner question: recovery during joint membership

| Option | Model work | Operator experience |
| --- | --- | --- |
| Refuse joint recovery | Keep the unknown-roster refusal and prove return for the stable case first. | Wait for a majority or repair the joint configuration before recovering. A permanent split can leave workloads down. |
| Accept a certified joint cut | Produce and verify both effective lists from authenticated durable prefix evidence, prove the cut bounds signers in each, and compose the drain and new-group voting. | Recover during a stuck transition when the exact certificate and genuine fences are available. Missing evidence yields an explicit refusal. |
| Use the operator-listed union | Prove completeness or state it as an operator assumption, require every unfenced listed voter to surrender, and wait from the final verified restriction of authority. Model omitted voters and false fences. | Recovery may be possible without a roster certificate, but the operator must reconstruct the union and risk omitting a voter that can still grant authority. |

Recommendation for the owner's decision: retain refusal while the
authenticated roster producer and signer-bound proof are open.
Certified cuts could relax that restriction once wired to durable
prefix evidence. The checked cut is evidence for that proposal.
An operator-provided list by itself cannot certify roster completeness.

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

On a cache miss the runner downloads the [source archive](https://codeload.github.com/tlaplus/tlaplus/tar.gz/6926ea7990abf2fbc3f549680b6d9e42c4b1426d)
for [TLA+ commit `6926ea7990abf2fbc3f549680b6d9e42c4b1426d`](https://github.com/tlaplus/tlaplus/commit/6926ea7990abf2fbc3f549680b6d9e42c4b1426d).
It verifies SHA-256
`e4dfb8e3fdb7b1a967d71081b9cb5478eb15835bcc4dc1a95be25afd82ffa9b1`
before extracting the source. Upstream's Ant `compile compile-test dist`
sequence builds `tla2tools.jar` offline using dependencies from the archive. The
runner caches the JAR by commit. The JAR's `License.txt` identifies the
TLA+ tools license as MIT, and bundled dependencies carry their own licenses.

To repin, download the source archive for the new full commit SHA,
compute its SHA-256, update both values in `check.sh` and here, and run
all four CI suites from an empty cache.

```sh
lease_cache=$(mktemp -d)
trap 'rm -rf "$lease_cache"' EXIT
LEASE_CACHE_DIR="$lease_cache" models/lease/check.sh fast
LEASE_CACHE_DIR="$lease_cache" models/lease/check.sh full
```

Use Java 21 and have curl, tar and Apache Ant available for a cold cache.
The runner defaults to two workers and a 1 GiB
heap. Full runs `proofs` and then `projection`: unmutated configurations
expected to pass, including the unrestricted one- and two-voter step
checks. Mutations check intentionally broken guards; a few diagnostic
mutations are expected to pass.
Witnesses check reachability by negating the target predicate. Fast runs the routine proofs, mutations and witnesses and omits the
largest step-limited Raft projections.

The four required lease jobs run `proofs`, `projection`, `mutations` and
`witnesses` in parallel on Linux with Java 21, two workers and a 2 GiB
heap per job. The runner verifies the artifact checksum
on both cache hits and downloads. `check.sh inventory` lists the
exact check IDs without Java or a download. Every listed configuration
must declare exactly the specification, invariants and properties
pinned for it in `check.sh`; dropping one fails `inventory` and every
suite before TLC starts. Constants and bounds are not pinned; the
measured state counts below are the record for those. In the
[coverage map](../../script/core/coverage.yaml), bounded model
evidence is grouped by capability and outstanding runtime proof
obligations are listed separately.
The optional `HigherTermOnly` check reached the higher term without
recording a vote in four states (six generated, four distinct, <1 s).
The two-voter free configuration also reaches a second leader with
`check.sh one RaftProjectionPair RaftLease none NoSecondLeader NoSecondLeader`
(40,106 distinct, 03s, five trace states). The review's exact
single-fence roster has no eligible candidate under
`check.sh one RecoverySingleFence RecoveryProof none pass`
(one distinct state, 00s). The `RecoveryWeakCut` mutation separately
demonstrates the unsafe renewal that the cut veto excludes.

Run the bounded ordinary renewal check with
`models/lease/check.sh one OrdinaryRenewal OrdinaryRenewal none pass`.
It took 0.46 s wall locally. The mutation checks remove send-time
deadlines, ignore the effective-configuration refusal, or allow signing
entries without a current-term applied barrier and renewal. The
reachability checks queue an expired grant while a newer lease is live,
leave an older reply queued behind a newer one (`NoReorder`; the witness
does not require its later delivery), inherit an uncommitted entry, retain an
applied entry during a crash before reply, and issue one request in two
terms. Other witnesses reach joint or learner changes with an applied
grant entry or a restored configuration, including restart and the
return to a matching view after overwrite; none requires a grant reply
to be in flight during the change. The model assumes authentication, fixed request
identities, and Raft election and commit/apply notifications. It leaves
wire integration, host reboot and sleep, and per-replica time-origin
persistence to the named implementation tests.

The largest unrestricted two-voter instance now runs in `full`
and its follower-storage trace runs in `witnesses`. To run them
individually:

```sh
models/lease/check.sh one RaftProjectionPairSix RaftLease none pass
models/lease/check.sh one RaftProjectionPairSix RaftLease none NoFollowerLossStore NoFollowerLossStore
```

Six steps at three clock ticks check **1,049,038 distinct states**
(4,676,726 generated, 91.30 s wall). A follower durably stores a
loss in a seven-state witness (56,499 distinct states explored,
4.27 s wall). The next full path to loss commitment needs the
acknowledgement and commit beyond this bound. The distinct graph
grew sixfold from five to six actions. The matching-prefix
induction is the smaller sound next check for longer interleavings.

| Configuration family | Bounds |
| --- | --- |
| `KernelBase`, `KernelInduction`, `KernelRun`, `KernelSafety` | One unresolved decision slot, old voters `{1,2,3}`, new voters `{2,3}`. Reservation clocks and stop tails are represented by live authority envelopes. Pair variants use `{1,2}` for both lists. |
| `PinBase`, `PinInduction` | One replica, two log positions, three terms, two hosts with independent symbolic holds. |
| `StoreRefinement` | Old list 1/2/3, new list 2/3, arbitrary pending kernel states, one concrete write to index 1, two entry terms and two hosts. |
| `PromiseTiming*` | Wide timing lattice, five ticks, one challenge, one arbitrary voter signing instant. |
| `RaftSmallFree`, `RaftProjectionFree`, `RaftProjectionPair` | Two hosts, three terms and positions. One voter at horizons 3/5 and steps 4/7. Two voters at horizon 3 and steps 5. No prescribed actions. |
| `TimingWide4*`, `TimingReal4*` | Three host identities including arbitrary original and destination, one controller, one grant, five real ticks. Wide parameters `(D,S,a,b,E,L)=(2,1,1,2,2,1)`, realistic ratio `(200,100,100,101,1,1)`. The short grants keep the time lattice tractable. |
| `BoundWide`, `BoundRealistic` | Arithmetic rate limits respectively 1–2 and 100–101. Lease and stop are 9,000 and 100 centiseconds, with 25 centiseconds of latency at the slow rate and 10 centiseconds of wake error in controller units. |
| Raft schedules | Two voters (three in `DeposedHeartbeat`, `ThreeBlocking`, `OverwrittenMinority`), three host identities, one fixed initial host, three log entries, terms 1–3, at most eight ticks and 42 scheduled transitions. Exact clocks, grant 2, promise 4, stop tail 1. |
| `RecoveryProof*`, `RecoveryPair*` | Four voters with two genuinely fenced, or two with one fenced. Three host identities, one old and one possible new generation, four real ticks, rates 1–2, ordinary duration 2, stop 1, latency 1, wake error 1, wait 9. |
| `DecisionRefinement` | Arbitrary kernel states, old {1,2}, new {2,3}, one normalized tracked epoch/index, with wrong-key positions in 1–2 each. |
| `JointTiming` | Old {1,2,3}, new {2,3}, independent constant rate endpoints 1 and 2, one jump each and four ticks. |
| `RecoveryJoint*` | Old {1,2,3}, new {2,3,4}, voters 3 and 4 fenced, same clock bound as RecoveryProof. |
| `OrdinaryRenewal` | One existing execution in a fixed epoch, two requests, one leader change, four unit ticks, a three-tick lease, and one observed membership change. Election and durable commit/apply are trusted inputs. |
| `EpochAdmission`, `AdapterAdmission` | Two hosts, finite authenticated replay or retry inputs, no network clocks. |
| Recovery schedules | Three hosts, at most eight ticks, grant 2, promise 3, stop 1. Either two voters with one listed, four voters with two listed, or joint lists `{1,2}` to `{2,3}` with voter 2 listed. |

## Loss drain, prefix and maintenance checks

These modules were added for packages (d) and (e). Each is a bounded
TLC check of a small abstraction. None is a proof of the Raft
implementation, the modules do not compose with each other inside one
check, and a passing safety invariant says nothing about progress
unless a temporal property is named. A mutation row means TLC reported
a violation of the named invariant or property with the mutation
applied, within the same bounds.

| Module and configurations | Bounds | What TLC checks | What it does not establish |
| --- | --- | --- | --- |
| `PrefixMatch`: `PrefixMatchBase`, `PrefixMatchInduction`, `PrefixMatchRun` | One sender with one outstanding receipt and one credit slot. Terms 1–2, two checkpoint identities, durable logs of length at most 2 over three entry values. | `Inv`: a receipt names the checkpoint, the term and a prefix of the durable bytes that existed when it was sent; a credit names the same checkpoint and term and a prefix of that receipt; the term floor equals the stored term. Base, one step from every state of the finite `Inv` domain, and a run from the initial state. `stale-match`, `unbound-checkpoint`, `index-match`, `send-undurable` and `stale-store` each fail `Inv` in `PrefixMatchRun`. | The credit is compared with an identity that the action supplies, not one derived from a Raft log. No quorum or distinct-voter counting, no election, one receipt at a time, no per-voter suffixes. |
| `AdjacentApply`: `AdjacentApplyBase`, `AdjacentApplyInduction`, `AdjacentApplyRun` (two positions) and `AdjacentApplyThree*` (three positions) | One replica and one watched loss position, so at most one pin. Logs of at most two or three positions over two loss entries and one conflict, two checkpoint identities. | `Inv`: the committed prefix is a prefix of the local log and bounds the applied index; the learned checkpoint matches; the pin exists exactly while the watched entry has been stored and its position is unapplied; the loss is recorded only when that exact entry is applied from the committed prefix. Base, one step and run. `forget-overwrite`, `index-commit`, `release-neighbor`, `revoke-conflict` and `unbound-learn` each fail `Inv` in `AdjacentApplyRun`. | The committed prefix is an input; nothing checks that Raft produced it. One pin per replica, so simultaneous independent pins on one replica are not checked. One replica, no snapshot or compaction. |
| `LossDrain`: `LossDrain`, `LossDrainWake` (leader counter saturating at 2), `LossDrainTurnover`, `LossDrainTurnoverWake` (saturating at 3) | One target workload, one pending grant, one in-flight packet slot in which a newer deadline replaces an older one, and one unresolved loss. Host and controller rates of 1 or 2 per tick chosen independently, `D=3`, `S=1`, `L=1`, `E=2`, so `W=12`. Ages saturate at `W` and the renewal counter at 2. Elections, clock-origin changes, renewals and ticks are otherwise unbounded. The wake variants allow one forward error at each installation and cut-off anchor instead of one per origin. | `Guarantee`: once a loss is committed or a replacement has started, the target has no remaining deadline and no stop tail. `ignore-grant-cutoff`, `skip-install-wait`, `equal-rates`, `omit-stop-tail`, `omit-wake-error`, `reuse-clock-origin`, `stale-sign`, `host-stamp` and `follower-sign` each fail `Guarantee` in `LossDrain`. | A grant's commit is a separate step from its application on the leader and on the follower (`pendingApply`); only loss resolution collapses commit and apply into one action. The exact commit position is an input in both cases: the model does not check that Raft produced it. No voters, suffixes, match packets or Raft terms. The leader is a saturating counter, not an identity, and packets are not independently reordered. A request that reaches only a deposed issuer produces no grant by construction; signer eligibility is not checked. No controller restart with an unresolved loss, no host clock that loses elapsed time, no liveness. |
| `MaintenanceInstall` | One controller, two hosts, one offer, unit clocks, nine ticks. Ordinary deadline at tick 3, maintenance duration 5, stop tail 2, planned outage 2. | `LeaseUnchanged`: until both preparation acknowledgements are held, both hosts keep the ordinary deadline. `Guarantee`: a loss is declared only after every host's deadline plus the tail. `SafePlannedShutdown`: a planned shutdown needs both installation confirmations and deadlines beyond the outage. `commit-arms` and `partial-ack` fail `LeaseUnchanged`; `ignore-tail` fails `Guarantee`; `missing-shutdown-ack` and `expired-shutdown-ack` fail `SafePlannedShutdown`. | After both preparation acknowledgements the model permits activation, one host installing while the other has not, and a crash before either installation confirmation; only `Guarantee` and `SafePlannedShutdown` constrain those states. Commitment is atomic. No Raft, promises or drifting clocks. |
| `MaintenanceRaftTiming` | Two hosts, host and controller rates of 1 or 2 per tick, one forward wake error of 2 per installation interval, at most two offers and one activation. `D=3`, `M=5`, `S=1`, `L=1`, outage 1. Offer and activation commit and apply are atomic actions. | `ExactInstallation`: whenever a host has armed the maintenance deadline, every host has prepared the current offer. `Guarantee`: after loss no host has a deadline or tail. `SafePlannedShutdown`. `forget-inherited-hold` and `unscaled-maintenance` fail `Guarantee`; `replay-ack`, which lets a preparation of a replaced offer count as an acknowledgement of its successor, fails `ExactInstallation`; the two shutdown mutations fail `SafePlannedShutdown`. | `ExactInstallation` constrains only states after arming. The stale pool holds preparations of replaced offers; no delivered acknowledgement message is replayed. No acknowledgement transport, repeated activation across real Raft terms, or native outage. |
| `RepeatedCarry`: `RepeatedCarry` (required), `RepeatedCarrySoak` (scheduled) | Two voters, both needed for the loss, one target, one loss slot, repeated challenges. `D=3`, promise 4, `S=1`, `L=1`, one forward correction of 2 per clock. `RepeatedCarry` fixes the host at rate 1 and the leader and both voters at rate 2; the soak chooses each rate from 1–2 per tick. | `Guarantee`: a committed loss implies the target is not live. `unscaled`, `pin-on-commit`, `commit-unmatched` and `volatile-reservation` fail `Guarantee`. | The fixed-rate reduction in the required run is an argument; only the soak searches independent rates. No probe freshness, progress, three-voter or joint composition. |
| `MixedAuthority` (`RepeatedCarry` with maintenance) | As `RepeatedCarry` at the fixed rates, with ordinary duration 2, promise 3, maintenance 4. | `Guarantee` with a maintenance hold, an ordinary cut-off and both voter reservations in one execution. `renew-clears-maintenance`, `omit-maintenance-check` and `activation-crosses-loss` fail `Guarantee`. | Activation is a single action at the exact prefix; the host takes the full maintenance duration from activation, an upper bound argued from `MaintenanceRaftTiming`'s earlier preparation stamp. No joint membership, real activation interface or native timings. |
| `FreshContact`: `FreshContactSafety`, `FreshContactProgress` | One fixed two-voter group, one follower probing, two suffix identities, ages up to 12, refresh at 6, hold 8. | `FreshContactSafety`: `FreshBound` (recorded contact never exceeds the age that a delivered round proof justifies from the original request) and `ExactMatch` (a stored suffix and any match name the current pending suffix); `receipt-clock`, `replay-contact`, `reuse-round` fail `FreshBound`, `probe-acks-loss` and `stale-retry` fail `ExactMatch`. `FreshContactProgress`: `Progress` (stable delivery leads to commit) from the states defined by `StableInit`, which vary in receive phase, timers and pending suffix identity and all start with no stored suffix and no match, under weak fairness of tick, probe work, retry, acknowledgement and commit; `serialize-probe` and `ignore-fresh` fail it. | Progress from stabilization states outside `StableInit`, including states with an already stored or matched suffix, before stabilization, or under unbounded delay. Real nonces, signatures and the follower-solicited proof API. |

### Fixed-roster loss is not cleared

Package (d) needs one composed argument: a loss is admitted only after
the timed drain, is committed through an exact Raft prefix and is
applied with its pin retired at that exact position. The three checks
above each take a different part of that as given. `LossDrain` takes
the exact commit position as given, and collapses commit and apply only
for the loss resolution. `PrefixMatch` checks one
receipt against an identity it is handed. `AdjacentApply` tracks one
pin on one replica. Together they do not supply the exact Raft boundary
that `LossDrain` assumes, and none checks several independent pins
held at once. The interface argument below is how the parts are meant
to fit; it is not checked. The acceptance table therefore keeps (d)
open, and the [coverage map](../../script/core/coverage.yaml) keeps
`feature:lease-declare-loss` in its uncovered list.

For a real durable log, project an absolute interval after an
authenticated checkpoint to local indexes 1 through its length.
Represent each entry by its immutable identity and project the
applied frontier by clipping the absolute applied index to the
interval. A historical pin stays keyed to its absolute epoch, index,
entry and target even when projecting a conflicting suffix. Overlap
uses the same absolute identity and frontier. On a batched write,
apply the projection to each newly stored historical pin alongside
the exact post-splice prefix. The writer must preserve pins outside
the batch. Apply advances only over an exact committed prefix. A
snapshot jump must recover the same checkpoint and applied authority,
prove which absolute positions have been resolved, and retain every
unresolved local pin. Without that evidence it cannot retire a pin.

The store must count distinct authenticated voters for the exact
immutable prefix under the historical configuration at that index.
Learner state, configuration provenance, snapshots, compaction,
per-voter suffix composition and intent then confirmation remain
store obligations. Do not infer quorum commitment, applied authority
or elapsed time from the receipt check.

### Timed loss admission

In `LossDrain` the host's lease uses the remaining duration from the
original send time. The physical tail uses the slowest stop and the
maximum initiation latency. The model reaches replacement, so
`Guarantee` is evaluated at that boundary too. On every fresh loss,
the real admission check must correspond to the locally applied
predecessor and its cut-off.

The mutations remove the rules the timed result depends on:
send-based host deadlines (`host-stamp` treats an offset host clock
origin as a controller anchor), signing only after the leader's own
apply advances its cut-off (`follower-sign` lets a follower's apply
release the grant), the installation wait (`skip-install-wait`), the
applied grant cut-off (`ignore-grant-cutoff`), rate scaling
(`equal-rates`), the stop tail (`omit-stop-tail`), the wake allowance
(`omit-wake-error`) and a fresh anchor after a clock-origin change
(`reuse-clock-origin`). The wake configurations charge each anchor's
forward allowance at most once.

| Removed defence | Result and scope |
| --- | --- |
| `late-predecessor` | Passes `Guarantee`. An adjacent grant committed after the loss proposal cannot revive execution after the drain in this model. The implementation must still bind the exact predecessor. |
| `propose-before-apply` | Passes. An unapplied grant has supplied no authority and cannot extend expired execution. The store still applies the predecessor before proposing. |
| `no-barrier` | Passes. The fresh proposal skips its barrier while the installation wait remains. The consensus barrier is still required. |

`NoImmediateInheritedLoss` is reachable in `LossDrainTurnover`: a new
leader applies an inherited loss before its own installation wait has
elapsed, and `Guarantee` still holds. The `rewait-inherited`
diagnostic delays only that inherited committed result until both
waits have elapsed; retiring the loss through a conflicting entry
stays immediate. It runs as a passing check with
`NoImmediateInheritedLoss` added as an invariant.

**Deposed issuers.** The model represents a request that reaches only a
deposed issuer (`DeposedRequest`) as producing no grant. `stale-sign`
makes that issuer reply with a grant for the request's remaining original
duration,
and `Guarantee` fails. This shows that the timed guarantee depends on a
deposed issuer producing no usable grant. It does not check that an
issuer is eligible to sign: the model has no signer identity, and no
unmutated run generates a deposed issuer's signed reply. Signer
eligibility is open: no check here establishes it. Two neighbouring
obligations are checked separately and do not add up to it.
`OrdinaryRenewal` (`sign-inherited` and `ignore-effective` fail
`Certified`) and the `InheritedGrant` schedule (`sign-inherited` fails
`OwnTermGrant`) compare an entry with the modelled leader's own local
term, so they say nothing about a deposed issuer that still acts in its
old term. `DeposedHeartbeat` checks one three-voter schedule in which
accepting the deposed leader's stale-term append (`stale-append`) fails
`Guarantee`.

`NoTurnoverRace` is reachable in `LossDrainTurnover`: two leader
changes, a request that reached only the deposed issuer, two renewals
that extended the deadline, and a replacement. The counts saturate,
and the two leaders are not distinct identities.

### Repeated promises and maintenance

`RepeatedCarry` composes the ordinary applied cut-off and the exact
loss slot with two voters, one target, repeated challenges and
independent reservation ageing. Each voter stores the loss only after
its reservation expires and refuses new promises once pinned. Both
voters must store before commitment. A committed conflict retires the
historical state at that position and allows a retry. The model uses
the same physical tail and scaled wait as `LossDrain`, counts no
fresh-contact shortcut and allows extra signatures when reachability
is uncertain.

The required configuration fixes the host at the slow rate and the
leader and both voters at the fast rate. Under the same action order,
the slower host's authority expires no sooner, and each faster
controller can take the same action when its real counterpart becomes
eligible. That is an argument for why the fixed rates overapproximate
physical overlap, not a checked reduction. The scheduled soak searches
all independent per-tick rates of 1 or 2 directly. Both include one
forward correction of two local units per clock.

`MaintenanceRaftTiming` uses the exact-prefix interface for the offer
and the later activation. Replacing an unactivated offer moves its
preparations to a stale pool, and they do not count for the successor.
A new leader either applies an inherited activation or conservatively
reanchors the hold for one already applied. The model uses a
host-local preparation stamp as the latest possible bound for an
earlier request stamp. `NoReplayedOffer` reaches a second offer with
both hosts' stale preparations present and both hosts armed;
`NoInheritedActivation` reaches an inherited activation, both hosts
armed and a stop tail after turnover.

### Maintenance acknowledgement: the model's reading of item 10

Phase 1 item 10 requires that "a crash before the maintenance lease is
committed, or before a host has acknowledged it, leaves every lease as
it was". The architecture does not say which acknowledgement is the
boundary when one offer covers several hosts. Both maintenance models
assume that every named host durably prepares the prospective deadline
and acknowledges the offer before activation, so activation follows
the last preparation acknowledgement. This is an interpretation
awaiting the owner's confirmation, not an architecture decision. If
the owner chooses another boundary, the models and the
[maintenance contract](refinement.md#maintenance-installation) change
with it.

Under that assumption, `MaintenanceInstall` checks `LeaseUnchanged`
through both crash windows (`NoCrashBeforeCommit` and
`NoCrashBeforeAck` are reachable). It says nothing about leases after
both acknowledgements beyond `Guarantee` and `SafePlannedShutdown`.

Both maintenance models distinguish an unplanned crash from the
planned shutdown. An installation reply is issued only while the
installed grant is live. A planned shutdown requires every named
host's installation confirmation and a conservative interval covering
the intended outage. The drifting-clock model takes a lower bound on
usable time at confirmation and ages it on the controller clock. It
uses an exact confirmation input; delivery latency and provenance
remain implementation obligations. `missing-shutdown-ack` and
`expired-shutdown-ack` fail `SafePlannedShutdown`, a planning and
availability property. Renewal during maintenance is in
`MixedAuthority`.

### Mixed authority and conditional retry progress

`MixedAuthority` keeps a separate maintenance hold, an ordinary
applied cut-off and both voter-local promise reservations in one
execution. The same host can renew and carry while maintenance is
active. Fresh loss admission requires both grant waits to expire, and
each voter stores only after its own target reservation expires. A
pending loss blocks another activation. A committed conflict releases
the loss slot and permits a later retry. Like the required carry
check, it uses the slow host and fast controls and allows indefinitely
many renewals.

`FreshContactSafety` starts with a held suffix and explores arbitrary
directed link changes, nonce expiry, authority changes, matching
prefix hops, and suffix replacement and retry. A voter sends a request
before the leader opens the prefix round. The two-voter round receives
the follower's match and the leader's own match. A reply derives its
expiry from the voter's original outstanding send. An old nonce and
term are represented by a cached stale message. A probe cannot credit
the queued suffix.

`FreshContactProgress` starts at stabilization from arbitrary
remaining hold, freshness and probe ages, and any in-flight phase of an
unadmitted request. After stabilization both directions work,
authority stops changing, and an enabled hop or renewal dispatch waits
at most one voter tick. Four hops plus dispatch fit inside the refresh
window. Under those conditions and the stated fairness, `Progress`
holds: the already-eligible suffix eventually commits. Nothing is
checked about progress under unbounded delay or while active
maintenance still forbids a new loss. Temporal mutants must report a
violation of `Progress`.

### Measurements

Measured on a local arm64 Mac with TLC build `2026.12.06.053005`, Java 21,
two workers and a 2 GiB heap, running each suite as the
hosted job does. The suites took 229 s for `proofs` (84 checks), 197 s
for `projection` (3), 183 s for `mutations` (153) and 75 s for
`witnesses` (61); the scheduled `soak` took 109 s. TLC reports time in
whole seconds. A mutation or witness count is the prefix explored
before the counterexample and can vary with search order. Rows for
this section's modules follow. A single check runs as
`models/lease/check.sh one CONFIG MODULE MUTATION EXPECTED [INVARIANT]`.

| Suite | Configuration | Mutation or target | Distinct states | TLC time | Trace states |
| --- | --- | --- | ---: | ---: | ---: |
| `proofs` | `AdjacentApplyThreeBase` | `pass` | 52 | 00s | — |
| `proofs` | `AdjacentApplyThreeInduction` | `pass` | 67,000 | 04s | — |
| `proofs` | `AdjacentApplyThreeRun` | `pass` | 33,448 | 03s | — |
| `proofs` | `LossDrainWake` | `pass` | 1,168,146 | 13s | — |
| `proofs` | `LossDrainTurnoverWake` | `pass` | 2,057,214 | 22s | — |
| `proofs` | `MixedAuthority` | `pass` | 378,969 | 02s | — |
| `proofs` | `FreshContactSafety` | `pass` | 177,624 | 01s | — |
| `proofs` | `FreshContactProgress` | `pass` | 36,794 | 01s | — |
| `proofs` | `AdjacentApplyBase` | `pass` | 16 | 00s | — |
| `proofs` | `PrefixMatchBase` | `pass` | 2 | 00s | — |
| `proofs` | `AdjacentApplyInduction` | `pass` | 3,784 | 00s | — |
| `proofs` | `PrefixMatchInduction` | `pass` | 21,320 | 00s | — |
| `proofs` | `AdjacentApplyRun` | `pass` | 1,876 | 00s | — |
| `proofs` | `PrefixMatchRun` | `pass` | 4,030 | 00s | — |
| `proofs` | `RepeatedCarry` | `pass` | 318,012 | 02s | — |
| `proofs` | `MaintenanceRaftTiming` | `pass` | 547,432 | 10s | — |
| `proofs` | `LossDrain` | `pass` | 1,046,184 | 10s | — |
| `proofs` | `LossDrainTurnover` | `pass` | 1,851,990 | 20s | — |
| `proofs` | `MaintenanceInstall` | `pass` | 2,440 | 00s | — |
| `mutations` | `PrefixMatchRun` | `send-undurable → Inv` | 54 | 00s | 2 |
| `mutations` | `PrefixMatchRun` | `stale-store → Inv` | 88 | 00s | 3 |
| `mutations` | `AdjacentApplyRun` | `unbound-learn → Inv` | 227 | 00s | 3 |
| `mutations` | `LossDrain` | `host-stamp → Guarantee` | 411,177 | 03s | 14 |
| `mutations` | `LossDrain` | `follower-sign → Guarantee` | 141,057 | 01s | 14 |
| `mutations` | `LossDrain` | `late-predecessor → pass` | 1,046,184 | 10s | — |
| `mutations` | `LossDrain` | `propose-before-apply → pass` | 1,218,876 | 12s | — |
| `mutations` | `LossDrain` | `no-barrier → pass` | 1,046,256 | 10s | — |
| `mutations` | `LossDrainTurnover` | `rewait-inherited → pass` | 1,847,310 | 19s | — |
| `mutations` | `MaintenanceInstall` | `missing-shutdown-ack → SafePlannedShutdown` | 291 | 00s | 9 |
| `mutations` | `MaintenanceInstall` | `expired-shutdown-ack → SafePlannedShutdown` | 1,433 | 00s | 16 |
| `mutations` | `MaintenanceRaftTiming` | `missing-shutdown-ack → SafePlannedShutdown` | 20,266 | 00s | 10 |
| `mutations` | `MaintenanceRaftTiming` | `expired-shutdown-ack → SafePlannedShutdown` | 223,491 | 03s | 16 |
| `mutations` | `MixedAuthority` | `renew-clears-maintenance → Guarantee` | 93,117 | 00s | 13 |
| `mutations` | `MixedAuthority` | `omit-maintenance-check → Guarantee` | 27,697 | 00s | 11 |
| `mutations` | `MixedAuthority` | `activation-crosses-loss → Guarantee` | 379,867 | 02s | 21 |
| `mutations` | `FreshContactSafety` | `receipt-clock → FreshBound` | 1,242 | 00s | 7 |
| `mutations` | `FreshContactSafety` | `replay-contact → FreshBound` | 2,085 | 00s | 8 |
| `mutations` | `FreshContactSafety` | `reuse-round → FreshBound` | 5,772 | 00s | 10 |
| `mutations` | `FreshContactSafety` | `probe-acks-loss → ExactMatch` | 650 | 00s | 6 |
| `mutations` | `FreshContactSafety` | `stale-retry → ExactMatch` | 8,083 | 00s | 12 |
| `mutations` | `FreshContactProgress` | `serialize-probe → Progress` | 36,434 | 01s | 16 |
| `mutations` | `FreshContactProgress` | `ignore-fresh → Progress` | 38,136 | 01s | 13 |
| `mutations` | `AdjacentApplyRun` | `forget-overwrite → Inv` | 210 | 00s | 3 |
| `mutations` | `AdjacentApplyRun` | `index-commit → Inv` | 228 | 00s | 3 |
| `mutations` | `AdjacentApplyRun` | `release-neighbor → Inv` | 862 | 00s | 4 |
| `mutations` | `AdjacentApplyRun` | `revoke-conflict → Inv` | 1,318 | 00s | 5 |
| `mutations` | `PrefixMatchRun` | `stale-match → Inv` | 190 | 00s | 4 |
| `mutations` | `PrefixMatchRun` | `unbound-checkpoint → Inv` | 190 | 00s | 4 |
| `mutations` | `PrefixMatchRun` | `index-match → Inv` | 163 | 00s | 4 |
| `mutations` | `RepeatedCarry` | `unscaled → Guarantee` | 26,434 | 00s | 14 |
| `mutations` | `RepeatedCarry` | `pin-on-commit → Guarantee` | 245,266 | 01s | 21 |
| `mutations` | `RepeatedCarry` | `commit-unmatched → Guarantee` | 20,327 | 00s | 12 |
| `mutations` | `RepeatedCarry` | `volatile-reservation → Guarantee` | 87,615 | 00s | 15 |
| `mutations` | `MaintenanceRaftTiming` | `forget-inherited-hold → Guarantee` | 403,706 | 05s | 18 |
| `mutations` | `MaintenanceRaftTiming` | `unscaled-maintenance → Guarantee` | 254,198 | 03s | 18 |
| `mutations` | `MaintenanceRaftTiming` | `replay-ack → ExactInstallation` | 56,739 | 00s | 12 |
| `mutations` | `LossDrain` | `ignore-grant-cutoff → Guarantee` | 203,282 | 01s | 15 |
| `mutations` | `LossDrain` | `skip-install-wait → Guarantee` | 1,662 | 00s | 5 |
| `mutations` | `LossDrain` | `equal-rates → Guarantee` | 2,780 | 00s | 7 |
| `mutations` | `LossDrain` | `omit-stop-tail → Guarantee` | 12,751 | 00s | 8 |
| `mutations` | `LossDrain` | `omit-wake-error → Guarantee` | 12,745 | 00s | 8 |
| `mutations` | `LossDrain` | `reuse-clock-origin → Guarantee` | 107,855 | 00s | 11 |
| `mutations` | `LossDrain` | `stale-sign → Guarantee` | 525,049 | 04s | 16 |
| `mutations` | `MaintenanceInstall` | `commit-arms → LeaseUnchanged` | 10 | 00s | 3 |
| `mutations` | `MaintenanceInstall` | `partial-ack → LeaseUnchanged` | 108 | 00s | 7 |
| `mutations` | `MaintenanceInstall` | `ignore-tail → Guarantee` | 1,240 | 00s | 15 |
| `witnesses` | `LossDrainTurnover` | `NoImmediateInheritedLoss` | 92,336 | 00s | 12 |
| `witnesses` | `MaintenanceRaftTiming` | `NoPlannedShutdown` | 120,196 | 01s | 14 |
| `witnesses` | `MixedAuthority` | `NoMixedAuthority` | 347 | 00s | 5 |
| `witnesses` | `MixedAuthority` | `NoMixedLoss` | 303,259 | 01s | 16 |
| `witnesses` | `FreshContactSafety` | `NoPrefixWhileDeferred` | 1,267 | 00s | 7 |
| `witnesses` | `FreshContactSafety` | `NoContactExpires` | 44,933 | 00s | 19 |
| `witnesses` | `FreshContactSafety` | `NoHealedRetry` | 13,674 | 00s | 14 |
| `witnesses` | `AdjacentApplyRun` | `NoRetainedOverwrite` | 332 | 00s | 3 |
| `witnesses` | `AdjacentApplyRun` | `NoConflictApplied` | 1,320 | 00s | 5 |
| `witnesses` | `AdjacentApplyRun` | `NoAdjacentRetry` | 1,751 | 00s | 6 |
| `witnesses` | `PrefixMatchRun` | `NoDelayedMatch` | 164 | 00s | 4 |
| `witnesses` | `RepeatedCarry` | `NoRepeatedCarryLoss` | 272,054 | 01s | 23 |
| `witnesses` | `MaintenanceRaftTiming` | `NoInheritedActivation` | 156,512 | 02s | 15 |
| `witnesses` | `MaintenanceRaftTiming` | `NoReplayedOffer` | 168,951 | 02s | 15 |
| `witnesses` | `LossDrainTurnover` | `NoTurnoverRace` | 1,748,076 | 17s | 29 |
| `witnesses` | `LossDrainTurnover` | `NoInheritedLoss` | 98,994 | 00s | 12 |
| `witnesses` | `LossDrain` | `NoRenewalTail` | 242,073 | 02s | 15 |
| `witnesses` | `LossDrain` | `NoGrantAfterCutoff` | 22,322 | 00s | 10 |
| `witnesses` | `MaintenanceInstall` | `NoCrashBeforeCommit` | 40 | 00s | 4 |
| `witnesses` | `MaintenanceInstall` | `NoCrashBeforeAck` | 111 | 00s | 7 |
| `witnesses` | `MaintenanceInstall` | `NoMaintenanceOutage` | 1,304 | 00s | 16 |
| `witnesses` | `MaintenanceInstall` | `NoMaintenanceTail` | 839 | 00s | 14 |
| `soak` | `RepeatedCarrySoak` | `pass` | 2,518,745 | 01min | — |

## Committed logical clock

`NeverAhead` bounds committed time by physical time since initialization.
`PerInterval` records the applied clock and physical time at an arbitrary
issuance and checks
`clock - issuedClock <= elapsedSinceIssuance + 2 * cap`.

What is checked and what is argued differ by cap. TLC checks
`PerInterval` exhaustively only in `CommittedClockInterval`: two voters,
a cap of two seconds, a four-second horizon and at most two terms, with
failed receipts and elections. `one-cap-margin` fails it there. At the
production cap of five seconds, `CommittedClockCapFive` is a
reachability witness only. Its next-state relation fixes one term, the
fastest clock rate and a live two-voter quorum, and omits failed
receipts and elections. TLC stops at the `NoTightMargin` state, which
uses the full ten seconds of slack, so the run shows that a margin of
one cap would be too small at cap five. It does not check `PerInterval`
at cap five.

The ten-second margin for the five-second cap in general rests on an
argument. Serialization leaves at most one consumed sample awaiting
application at issuance and one interval already accumulating. Each
contributes at most one cap of pre-issuance time, and every later
chargeable interval is disjoint and discounted to at most its physical
duration. The argument also assumes that the real clock rate and
forward error stay within the bounds the driver discounts, which native
measurements must confirm.

Under that argument, set every committed-clock expiry to
`committed_now + duration + 2 * cap`, using the applied clock as of
issuance and checked arithmetic. The five-second cap adds ten seconds to
the threshold, and an expiry then falls no earlier than issuance plus
the requested duration in physical time. The clock can lag without a
finite bound.

The driver waits for a whole discounted second, floors the result and
caps it. It consumes the entire sample before submitting, even if the
receipt is lost or the final leadership recheck returns an error.
`AtMostOnce` compares the number of actual advances to the number of
distinct applied `expected_at` values. Application advances the clock
only for a confirmation whose `expected_at` equals the applied clock;
`skip-expected` removes that condition for a replayed confirmation and
fails `AtMostOnce`. `Monotonic` holds on every step.

The incoming driver discards pre-election elapsed time on term
acquisition. Exact applied-prefix inheritance and serialization leave
at most one unresolved confirmation that can advance the clock. The
model keeps one such slot and the current driver's elapsed counter.
It assumes exact durable Raft matches and election safety. The protocol
also requires a fresh leader-local applied barrier before sampling as
defence in depth. `no-barrier`, `barrier-before-inherited` and `straddle`
pass in this abstraction. In `straddle`, the interval starts at the
election and can include post-election time before the barrier. In
`early-baseline`, it includes pre-election time the predecessor may
have charged and violates `NeverAhead`. The model omits concurrently
sampling deposed drivers and follower-only barrier application.

Clock rate is 1 or 2 counts per real tick. The fractional configuration
uses half-second ticks; rounding a partial second up (`round-up`) fails
`NeverAhead` there.
The model uses scale 1. The driver must reject scale above 1 and
deduct measurable forward error or discard an uncertain interval.
`charge-wake` charges the jump and fails `NeverAhead`. `undiscounted`
fails `NeverAhead` in `CommittedClockTwo`; it is not run against
`PerInterval`.

| Configuration | Voters | Physical horizon | Max term | Cap | Bounds and purpose |
| --- | ---: | ---: | ---: | ---: | --- |
| `CommittedClockTwo` | 2 | 4 s | 3 | 5 s | Whole-second time, `NeverAhead` and `AtMostOnce` with failed receipts |
| `CommittedClockThree` | 3 | 6 s | 2 | 5 s | Whole-second time, inheritance, cap and barrier diagnostics |
| `CommittedClockInterval` | 2 | 4 s | 2 | 2 s | Whole-second time, arbitrary issuance, exhaustive two-cap `PerInterval` check and one-cap mutation |
| `CommittedClockFractional` | 2 | 2 s | 2 | 5 s | Half-second time, `NeverAhead` and rounding mutation |
| `CommittedClockCapFive` | 2 | 10 s | 1 | 5 s | Whole-second time, one term, fastest rate, fixed live quorum, no failures. Reachability witness only; `PerInterval` is not checked exhaustively at this cap. |

`NoTightMargin` produces a trace that samples after five seconds, issues
at physical time ten with the first sample pending, then applies
two five-second increments without advancing physical time. The remaining
joint quorum and native clock obligations are in the
[implementation contract](refinement.md#committed-clock).

Hosted `proofs`, `mutations` and `witnesses` runs assert these outcomes.
To reproduce the issuance witness with its trace, run
`LEASE_TRACE=1 models/lease/check.sh one CommittedClockCapFive CommittedClock none NoTightMargin NoTightMargin`.
The measurements come from the same run as the
[measurements](#measurements) above. TLC reports durations to whole
seconds and parallel search can vary trace counts.

| Suite | Configuration | Mutation or target | Distinct states | TLC time | Trace states |
| --- | --- | --- | ---: | ---: | ---: |
| `proofs` | `CommittedClockTwo` | `pass` | 12,594 | 00s | — |
| `proofs` | `CommittedClockThree` | `pass` | 141,884 | 00s | — |
| `proofs` | `CommittedClockInterval` | `pass` | 47,165 | 00s | — |
| `proofs` | `CommittedClockFractional` | `pass` | 924 | 00s | — |
| `mutations` | `CommittedClockTwo` | `reuse-baseline → NeverAhead` | 7,088 | 00s | 21 |
| `mutations` | `CommittedClockTwo` | `early-baseline → NeverAhead` | 9,964 | 00s | 22 |
| `mutations` | `CommittedClockTwo` | `undiscounted → NeverAhead` | 1,694 | 00s | 11 |
| `mutations` | `CommittedClockTwo` | `bare-applies → NeverAhead` | 24 | 00s | 2 |
| `mutations` | `CommittedClockTwo` | `charge-wake → NeverAhead` | 6,088 | 00s | 11 |
| `mutations` | `CommittedClockTwo` | `skip-expected → AtMostOnce` | 1,477 | 00s | 12 |
| `mutations` | `CommittedClockInterval` | `one-cap-margin → PerInterval` | 21,638 | 00s | 24 |
| `mutations` | `CommittedClockFractional` | `round-up → NeverAhead` | 1,054 | 00s | 11 |
| `mutations` | `CommittedClockThree` | `no-barrier → pass` | 161,274 | 00s | — |
| `mutations` | `CommittedClockThree` | `barrier-before-inherited → pass` | 188,186 | 00s | — |
| `mutations` | `CommittedClockThree` | `straddle → pass` | 141,884 | 00s | — |
| `witnesses` | `CommittedClockThree` | `NoInheritedThenFresh` | 35,482 | 00s | 24 |
| `witnesses` | `CommittedClockTwo` | `NoLostThenFresh` | 5,829 | 00s | 22 |
| `witnesses` | `CommittedClockThree` | `NoCap` | 12,095 | 00s | 16 |
| `witnesses` | `CommittedClockCapFive` | `NoTightMargin` | 36,120 | 00s | 31 |

## Acceptance table

The package rows govern permission to build. Each lists the evidence for
that decision and what still has to pass before enablement or broader
authority. The criterion rows record remaining work. State counts are
distinct TLC states unless the entry is marked native or contract-only.

| Package | Restricted work and status | Evidence and tests before enablement | Broader authority |
| --- | --- | --- | --- |
| (a) Ordinary-grant supervisor | **Cleared to build.** Verify authority for an existing placement and enforce send-time deadlines, physical start and resume gating, and the restart fence. | `HostTiming` checks deadline, pause and stop within its physical bounds. Supervisor rows 1–8 and the [required supervisor tests](refinement.md#supervisor-contract-for-the-independent-work) govern enablement. P2, P3 and P10b still require native clock, wake and physical stop evidence for the applicable paths. | **Open.** Promise and maintenance authority, mesh and returning-node readmission are gated by (e), P10a, (g) and (h). |
| (b) Restricted store gate | **Cleared to build.** Opt into durable admission for the pinned epoch and refuse loss, promises, membership activation and recovery. | Store inspection at `3907d144` verifies assigned-index preflight for local command batches and durable stale-vote denial. `AdapterAdmission` checks enabledness and reply fencing at 60 distinct states. Test the initial gate against actual command batches, deterministic re-evaluation, persistence failure, restart and the P4 stale-term path before integration. See the [store contract](refinement.md#store-adapter-contract). | **Open.** Membership-at-index and seals, atomic application/pin retirement, retryable loss admission with independent probes, native durable fast paths, and cross-epoch admission gate (d), (e), (f) and (h). |
| (c) Ordinary heartbeat renewal | **Cleared to build.** Renew only already-authorised execution in one epoch and exact pinned configuration. Refuse every change and every other form of authority. | `OrdinaryRenewal` exhausts 34,680 states and reaches a delayed grant, an older reply left queued behind a newer one (its later delivery is not required), inherited and retried requests, joint and learner changes with an applied grant entry or a restored configuration, and restart. It takes commit and apply as inputs and does not model majority contact at signing. The wire layer checks that guard at clock-reading granularity only on the `StaleGrant` and `SameTickGrant` schedules, so the [signing freshness rule](refinement.md#commit-and-signing), its bound and the observed-loss rule are implementation obligations with their own tests. `DeposedHeartbeat` covers the old leader in a schedule. The [renewal contract's tests](refinement.md#required-implementation-tests) still govern enablement, including P4, the restart part of P10b, and conservative per-replica cut-off recovery. | **Open.** Renewal with a changing roster, across epochs or after readmission needs the unrestricted grant cut-off, repeated-clock composition, authenticated roster and cross-incarnation replay proofs. Those also gate (d), (f) and (h). The current store confirmation receipt alone cannot enable direct-commit signing. |

| Criterion | Module / configuration and bounds | Result and measured evidence | Broader work still gated |
| --- | --- | --- | --- |
| Phase 1 gate | Layer checks below | **Open.** Whole-wire refinement and native criteria remain open. | failover, recovery, return |
| Committed logical clock | CommittedClockTwo, CommittedClockThree, CommittedClockInterval, CommittedClockFractional; witness CommittedClockCapFive | `NeverAhead`, `AtMostOnce` and `Monotonic` pass on fixed rosters of two or three voters, horizons of 2–6 s and at most three terms. `PerInterval`, the two-cap issuance bound, passes exhaustively only at cap 2 s. At the 5 s cap `NoTightMargin` is a reachability witness under one term, the fastest rate and no failures, showing that ten seconds of slack are reachable; the general ten-second margin is argued, not checked, and relies on measured clock bounds. See [measurements](#measurements). Issuer margin, native clock rates, replicated store integration and joint quorums still need the required implementation tests. | Enabling multivoter ephemeral expiry |
| P1. Three controllers, powered-off host, time to replacement | RaftLease / ThreeBlocking; three voters, eight ticks, exact clocks | Safety schedule 23 distinct / 00s. **Open** for native power-off and measured time to replacement. | failover |
| P2. Cut-off host, delayed stop, stalled or killed daemon | HostTiming / TimingWide4Induction; five ticks, two rate endpoints | Induction 247,824 distinct / 08s. **Open** for native cut-off and physical stop with killed daemon. | failover execution (g) |
| P3. Expired sleep, overdue wake, mesh closed | HostTiming / TimingWide4; one grant, five ticks | Timing 95,040 distinct / 03s. **Open** for driver wake and mesh native tests. | failover execution and return (g, h) |
| P4. Deposed leader still receives heartbeats | RaftLease / DeposedHeartbeat; three voters, eight ticks. LossDrain / `stale-sign`; PrefixMatchRun / `stale-match` | Schedule 52 distinct / 00s passes, and accepting the deposed leader's stale-term append (`stale-append`) fails `Guarantee`. `LossDrain` gives a deposed issuer's reply no grant by construction; `stale-sign` shows `Guarantee` depends on that but does not check signer eligibility. `stale-match` shows a single receipt credited at another term fails `PrefixMatchRun/Inv`. **Open** for unrestricted term composition and the native run. | unrestricted store and renewal, declaring loss (d) |
| P5. Repeated leader turnover and one-way split | LossDrain / LossDrainTurnover; one workload, leader count saturating after two changes; RaftLease / RaftProjectionPairSix | **Open.** `LossDrainTurnover` passes `Guarantee` with unbounded elections, renewals and directed cuts that leave a host reaching only the deposed issuer, and `NoTurnoverRace` reaches two changes, a deposed request, two renewals and replacement. Leaders are a counter, not identities; commit and apply are atomic inputs; packets are not reordered independently. The bounded wire projection covers follower storage at 1,049,038 distinct / 91s. Native directed cuts and physical replacement remain open. | unrestricted renewal and failover (d, g) |
| P6. Leader change and membership inside one lease | RaftLease / JointAbort, JointLeaderLoss; three voters, three entries | **Open.** Scripts 35 distinct / 00s and 42 distinct / 00s use exact clocks. They do not model timed composition or final activation under seals. | membership, failover |
| P7. Two-voter split, pin isolation, recovery and return | RecoveryEpoch / TwoSplit, ReturnVoter; RaftLease / TargetPin; eight ticks | Schedules 12 distinct / 00s, 14 distinct / 00s, and witness 32 distinct / 00s. **Open** for composed admission and native trials. | failover, recovery, return |
| P8. Two survivors compete, restart and old incarnation | RecoveryProof / RecoveryProofInduction and RecoveryWeakCut; EpochAdmission / EpochAdmission | **Open.** Stable induction 85,488 distinct / 04s includes `SingleRecovery`, cut mutant 38,759 distinct / 00s, and receiver check 49 distinct / 00s. No composed new-group voting, durable re-enrolment or native return. | recovery, return |
| P9. Relay or ingress expires, then applies missed revocation | EpochAdmission / EpochAdmission; two-host receiver | Workload replay 49 distinct / 00s. **Open** for actual mesh forwarding and revocation enforcement. | return, failover |
| P10a. Planned maintenance and crashes before commit or installation | MaintenanceInstall; one controller, two hosts, unit clocks. MaintenanceRaftTiming; two hosts, rates 1–2 | **Open.** Under the models' assumption that activation follows every named host's preparation acknowledgement (an interpretation of item 10 awaiting the owner), `LeaseUnchanged` holds through a crash before commit and a crash after one of two acknowledgements, and `commit-arms` and `partial-ack` fail it. A planned shutdown needs every installation confirmation and enough outage coverage; `missing-shutdown-ack` and `expired-shutdown-ack` fail `SafePlannedShutdown`. Acknowledgement transport, the owner's boundary and a native planned outage remain open. | maintenance (e), failover (g) |
| P10b. Single controller stopped without warning longer than the lease, then restarted | HostTiming / TimingWide4; one grant; RaftLease / RaftSmallFree; one voter, four actions | **Open.** Stop timing has evidence 95,040 distinct / 03s. Restart, current-term reauthorization, and safe start of the expired workload are uncomposed and need the native run. | automatic restart and return (g, h) |
| P11. Native network soak with no false failover | — | **Open.** Mac and Linux trials and real defaults required. | failover |
| Phase 4 writer exclusion | — | **Open.** Model assumes an independent durable storage fence. | failover |
| Ledger: independent clocks and repeated-clock composition | LossDrain, RepeatedCarry, RepeatedCarrySoak, MaintenanceRaftTiming, MixedAuthority | **Open.** Each model checks `Guarantee` for its own fixed roster with clock rates 1–2 and one forward correction per anchor or clock; `RepeatedCarry` and `MixedAuthority` fix the rates at the extremes and only the scheduled soak searches independent rates for repeated carry. The models do not compose with each other or with the Raft wire. Actual clock and transport integration and joint membership remain open. | promises and maintenance (e), membership (f) |
| Ledger: repeated delivery, election, challenge and directional flap | RaftLease / RaftProjectionPairSix; two voters, two hosts, six actions | **Open** beyond the bounded projection 1,049,038 distinct / 91s. Multi-round network and incarnation traces are absent. | multi-round failover and readmission (d–h) |
| Ledger: unified timing and wire refinement; unrestricted core race | PrefixMatch, AdjacentApply, LossDrain, MixedAuthority, FreshContact | **Open.** The timed models assume exact commit and apply; the prefix models check one receipt and one pin against supplied identities. No check composes them. The transport must implement the nonce-bound quorum proof and the durable exact retry path. | declaring loss (d), promises, membership, failover (e–g) |
| Ledger: commit/abort/application projection on overwritten minority | PrefixMatch and AdjacentApply; RaftLease / OverwrittenMinority, RetryLaterIndex | **Open.** Local two- and three-position base and step checks preserve receipt identity, checkpoint and the retirement of one pin. Configuration at index, learners, snapshots, compaction, intent plus confirmation, several pins on one replica, per-voter suffix composition and distinct-voter quorum calculation are store obligations. | declaring loss (d), integrated store, membership (f) |
| Ledger: configuration-at-index certificates, joint quorum and old-list seals | RaftLease / JointBlockingProjection, JointLeaderLoss, UnsealedFinal; ReservationKernel / KernelInduction | **Open.** Per-index projection now derives old/joint and scoped stores. The joint proof trace 42 distinct / 00s and unsealed refusal 48 distinct / 00s leave seal production and new-only final activation open. | loss-sensitive store and membership (d, f) |
| Ledger: stale terms, durable rejection, delayed higher terms | RaftLease / HigherTermOnly, DeposedHeartbeat; three transition trace and three-voter schedule | Higher-term witness 4 distinct / 00s (individual command). Native vote-store and AppendEntries reject paths open. | loss-sensitive and cross-epoch storage (d, h) |
| Ledger: epoch and incarnation replays, receipt freshness, issued identities | EpochAdmission / EpochAdmission; two hosts, four cached inputs | Receiver safety 49 distinct / 00s. Composition with authentic issuers, new epoch membership and retries open. | unrestricted renewal and return (h) |
| Ledger: missed revocation, actual cleanup, automatic return | EpochAdmission / EpochAdmission; RecoveryEpoch / ReturnVoter | Bounded receiver and return trace 14 distinct / 00s. Authenticated cleanup, mesh and new-group voting not established. | return |
| Ledger: maintenance grant and install acknowledgment | MaintenanceInstall, MaintenanceRaftTiming | **Open.** Phases distinguish offer preparation, acknowledgement and active authority. `replay-ack` (a replaced offer's preparation counted for its successor) fails `ExactInstallation`, which constrains states after arming only; no delivered acknowledgement is replayed. `forget-inherited-hold` fails `Guarantee` after an election. The acknowledgement boundary is the models' interpretation of item 10. Integration with the actual wire and mixed authority remains open. | maintenance (e), failover (g) |
| Ledger: timed stable and joint recovery plus cross-group transfer | RecoveryProof / RecoveryJointInduction and RecoveryWeakCut; old/new lists, two genuine fences, four ticks | **Open.** Induction 170,736 distinct / 08s now uses actual possible signers and last renewal. The cut mutant fails 38,759 distinct / 00s. Wire roster discovery and new-group voting remain open. | recovery, membership, return |
| Ledger: highest committed recovery snapshot payload | RecoveryEpoch / RecoveryCrash; four voters, one higher reply | Witness 52 distinct / 00s. Native proof of highest committed payload versus longer uncommitted suffix open. | recovery |
| Ledger: majority contact when a grant is sent | RaftLease / StaleGrant, SameTickGrant and GrantRace; two and three voters, eight ticks | **Open beyond the schedules.** `FreshMajority` guards the grant at clock-reading granularity; `StaleGrant` passes `NoIsolatedGrant` at 15 distinct / 00s, `stale-sign` violates it, and `GrantRace / NoRenewal` shows a fresh grant still renews. `SameTickGrant` witnesses that a cut within one reading is not distinguished and passes `Guarantee` through delivery and replacement at 52 distinct / 00s. No unrestricted two-voter grant check, no freshness bound, no composition with `OrdinaryRenewal`, no native evidence. | unrestricted renewal and failover (d, g) |
| Ledger: network availability, pinned target and fresh contact | FreshContactSafety and FreshContactProgress; AdapterAdmission | **Open.** For one fixed two-voter group, `FreshBound` and `ExactMatch` pass, and `Progress` holds from stabilization under weak fairness and bounded stable delivery. Directional cuts can expire contact without guaranteeing a retry. The follower-solicited proof is an integration obligation. | promises (e) |
| Ledger: retryable pre-consumption admission, repeat-vote and covered snapshots | FreshContact, AdapterAdmission | **Open.** The exact retry and independent prefix probe pass in the two-voter abstraction (`stale-retry` and `probe-acks-loss` fail `ExactMatch`). Real durability, snapshot fast paths and authenticated Raft dispatch still need integration. | loss enablement (d), promises (e), recovery (h) |
| Ledger: durable write, pin, snapshot and clock persistence | PinProof / PinInduction; two positions, three terms, two hosts | Local induction 16,406 distinct / 02s. Native crash/store transactions, compaction, snapshot coverage, and time-origin persistence open. | loss-sensitive writes and renewal cut-offs (d) |
| Ledger: frozen machine or direct egress | — | **Open boundary.** Outside timing and mesh assumptions; native validation required for applicable protections. | failover |
| Supervisor 1. Outstanding local request and original clock origin | — | **Contract only.** Test delayed, duplicated, reordered, foreign-origin and nonmatching replies. | readmission (h) |
| Supervisor 2. Durable floors, restart fence and reboot invalidation | — | **Contract only.** Restart and power-cycle with stale on-disk grants. | readmission (h) |
| Supervisor 3. Physical control, driver bypass and independent termination | HostTiming / TimingReal4Induction; 100–101 rate lattice | Model 542,400 distinct / 18s. Protected driver routing and physical stop pending on Mac/Linux. | failover |
| Supervisor 4. Sleep pause and nonexecuting wake | HostTiming / TimingWide4Induction; adversarial pause and wake | Model 247,824 distinct / 01s. Native startup/wake instruction trace and no late resurrection pending. | return (h) |
| Supervisor 5. Protected-only arming and separate mesh | — | **Contract only.** Mixed inventory and mesh tests pending. | mesh and failover execution (g) |
| Supervisor 6. Reports, uncertainty, and later cleanup | — | **Contract only.** Report chronology and cleanup tests pending. | return |
| Supervisor 7. Measured rate, latency, stop and wake budgets | TimingBound / BoundRealistic; 90s lease example | Arithmetic 9,229 distinct / 00s. Parameters illustrative until measured. | physical failover acceptance (g) |
| Supervisor 8. Refusal of promise, membership, recovery and maintenance grants | — | **Contract only.** Unsupported native input tests pending. | promises, membership and recovery (e, f, h) |
| Timing sufficiency versus tightness | PromiseTiming / PromiseTimingSafety and JointTiming / JointTiming; coarse integer lattices | **Sufficient, tightness open.** One unit short also passes 617,076 distinct / 03s and 6,848 distinct / 00s. The retained conservative margin can delay release. | loss and promises (d, e) |
| Package (d) declaring loss | PrefixMatch, AdjacentApply and LossDrain | **Not cleared.** The checks take exact commit and apply (LossDrain), one receipt against a supplied identity (PrefixMatch) and one pin (AdjacentApply) as given; no check supplies the exact Raft boundary LossDrain assumes or several independent pins at once. Clearance needs that composition. The intended scope is an inert committed and applied loss record for a host-only target in a fixed roster and epoch. | **Gated:** recording loss at all, then mesh or storage enforcement, voter targets, starts, readmission, and (e)–(h). Enforcement belongs to (g) and needs (h) readmission or an explicit operator restoration path, and reachable Raft transport or durable vote removal first. |
| Package (e) promises and maintenance | RepeatedCarry, MaintenanceRaftTiming, MixedAuthority, FreshContact | **Open.** `Guarantee` passes for fixed two-voter mixed authority at fixed rate extremes, and `Progress` holds for bounded stable retry. The maintenance acknowledgement boundary is an interpretation awaiting the owner. Implement the authenticated follower-solicited proof and exact durable retry. Three-voter and joint wire evidence and native enablement remain open. | promises and maintenance |
| Package (f) control membership | RaftLease / UnsealedFinal | **Open.** Produce and project actual old-majority seals and the new-only phase, with final activation and stale-view traffic. | membership |
| Package (g) failover execution | Derived from loss, timing, fencing and resume gates | **Open.** Compose the controller proof with physical stop, placement, mesh and native storage fencing. | failover |
| Package (h) recovery and return | RecoveryProof / RecoveryJointInduction; EpochAdmission / EpochAdmission | **Open.** Cut evidence is abstract. Prove the authentic roster and actual new-group voting and return in the same execution. | recovery, return |

### Order for clearing the remaining packages

The model and interface work for (e) can proceed alongside the
composed proof for (d). Once both are available, fixed-roster failover
can be checked alongside membership. Joint recovery remains refused.

| Package and dependency | Model proof still needed | Store or runtime seam | Hosted build clearance and native enablement |
| --- | --- | --- | --- |
| (d) Loss first | Compose the timed drain with the exact Raft boundary and several independent pins on one replica. The current checks cover the parts separately. | Validate the host-only target and refuse a voter or promoting learner at proposal and apply. | Inert records only once cleared. Enforcement, starts and readmission stay gated. |
| (e) Promises and maintenance after (d) | Fixed two-voter mixed authority and bounded transport progress pass at the model level. Refine both to actual Raft and three-voter transport, and settle the maintenance acknowledgement boundary with the owner. | Supply authenticated follower-solicited quorum proof, exact deferred retries, and durable maintenance hold application. | Enable only after store integration and measured drift, contact and a native outage. |
| (f) Membership after (d) and (e) | First produce the exact old-list seal and prove final activation rejects missing or stale seals. Then compose with joint quorum and repeated authority. | Membership prepare/apply/withdraw and trust evidence exist. The store must consume the old-list seal at the exact cut before activating the new-only list. Supervisors and mesh must learn the authenticated view. | Hosted checks can clear a build. Exercise a real directed partition and membership change during live authority before enabling. |
| (g) Failover after (d) and (e), plus (f) if enabled | Compose loss, physical stop, replacement and fencing across the `RaftLease` and `HostTiming` boundary. | Consume durable loss and revocation. Require mesh session exclusion and storage writer exclusion before scheduler admission. Protected start and resume use the independent supervisor. | Hosted checks can clear a restricted orchestrator build. Enable after Mac/Linux physical-stop and mesh trials, with separate writer-exclusion evidence for each storage engine. |
| (h) Recovery and return after (g)'s fence and (f)'s promotion path | Refine `RecoveryProof`, `RecoveryEpoch`, and `EpochAdmission` through authentic stable-roster cuts, new-group voting, revocation catch-up and new incarnation. | Supply durable exclusive surrender, committed snapshot selection, fresh-group boot and enrollment hooks. Require cleanup and mesh catch-up before promotion. | Hosted checks can clear implementation behind a disabled entry point. Prove isolation, competing recovery, stale-incarnation refusal and return on real machines before enabling. |

## Measured results

Iteration 9 baseline on a local arm64 Mac with the then-pinned TLC, Java 21,
two workers and a 1 GiB heap. The hosted inventory also includes the
six-step pair check and the focused cases documented above.
Its wall times were `full` 64 checks in 281 s, `mutations` 95 checks in 81 s, `witnesses` 35 checks in 29 s; the current suite totals are under [measurements](#measurements). Full contains passing
configurations only. Negative counts are the explored prefix of the
mutation or witness search. TLC rounds elapsed time to seconds.
The shorter timing variants are diagnostics and passed as noted above.

For an individual row use `check.sh one CONFIG MODULE MUTATION EXPECTED`.
For a `No*` witness repeat the target after EXPECTED. Positive timing
rows add `TimingPermit`, `TargetPin/global-pin` adds
`NoUnrelatedCarry`, and the positive majority checks add
`NoMajorityPromise` or `NoRefreshedStall`, and the positive `StaleGrant`
check adds `NoIsolatedGrant`. `StaleGrant / stale-sign / pass` runs the
configuration's own invariants without `NoIsolatedGrant`. The standing runner includes
those invariants. Set `LEASE_TRACE=1` to print the complete trace.

| Configuration | Module | Mutation | Expected | Generated | Distinct | TLC time | Trace states |
| --- | --- | --- | --- | ---: | ---: | --- | ---: |
| `OrdinaryRenewal` | `OrdinaryRenewal` | `none` | `pass` | 140,702 | 34,680 | 00s | — |
| `OrdinaryRenewal` | `OrdinaryRenewal` | `receipt-clock` | `Deadline` | 1,481 | 628 | 00s | 6 |
| `OrdinaryRenewal` | `OrdinaryRenewal` | `ignore-effective` | `Certified` | 540 | 253 | 00s | 5 |
| `OrdinaryRenewal` | `OrdinaryRenewal` | `sign-inherited` | `Certified` | 70 | 47 | 00s | 4 |
| `OrdinaryRenewal` | `OrdinaryRenewal` | `none` | `NoDelayed` | 21,635 | 7,527 | 00s | 12 |
| `OrdinaryRenewal` | `OrdinaryRenewal` | `none` | `NoReorder` | 11,541 | 4,196 | 00s | 10 |
| `OrdinaryRenewal` | `OrdinaryRenewal` | `none` | `NoInherited` | 173 | 92 | 00s | 3 |
| `OrdinaryRenewal` | `OrdinaryRenewal` | `none` | `NoTermRetry` | 8,155 | 3,050 | 00s | 9 |
| `OrdinaryRenewal` | `OrdinaryRenewal` | `none` | `NoCommittedBeforeReplyCrash` | 275 | 142 | 00s | 4 |
| `OrdinaryRenewal` | `OrdinaryRenewal` | `none` | `NoJointInFlight` | 305 | 153 | 00s | 4 |
| `OrdinaryRenewal` | `OrdinaryRenewal` | `none` | `NoLearnerAfterRestart` | 1,402 | 605 | 00s | 6 |
| `OrdinaryRenewal` | `OrdinaryRenewal` | `none` | `NoOverwrittenAfterRestart` | 312 | 155 | 00s | 5 |
| `KernelBase` | `ReservationKernel` | `none` | `pass` | 2 | 1 | 00s | — |
| `KernelInduction` | `ReservationKernel` | `none` | `pass` | 234,451 | 56,967 | 01s | — |
| `KernelRun` | `ReservationKernel` | `none` | `pass` | 45,642 | 5,231 | 00s | — |
| `KernelPairBase` | `ReservationKernel` | `none` | `pass` | 2 | 1 | 00s | — |
| `KernelPairInduction` | `ReservationKernel` | `none` | `pass` | 31,916 | 8,698 | 00s | — |
| `StoreRefinement` | `StoreRefinement` | `none` | `pass` | 2,034,484 | 881,740 | 32s | — |
| `DecisionRefinement` | `DecisionRefinement` | `none` | `pass` | 621,426 | 475,746 | 11s | — |
| `AdapterAdmission` | `AdapterAdmission` | `none` | `pass` | 285 | 60 | 00s | — |
| `EpochAdmission` | `EpochAdmission` | `none` | `pass` | 130 | 49 | 00s | — |
| `JointTiming` | `JointTiming` | `none` | `pass` | 16,703 | 6,198 | 00s | — |
| `PinBase` | `PinProof` | `none` | `pass` | 2 | 1 | 00s | — |
| `PinInduction` | `PinProof` | `none` | `pass` | 432,677 | 16,406 | 03s | — |
| `RecoveryProofBase` | `RecoveryProof` | `none` | `pass` | 2 | 1 | 00s | — |
| `RecoveryProofInduction` | `RecoveryProof` | `none` | `pass` | 280,596 | 85,488 | 04s | — |
| `RecoveryProofRun` | `RecoveryProof` | `none` | `pass` | 186,949 | 33,336 | 00s | — |
| `RecoveryPairBase` | `RecoveryProof` | `none` | `pass` | 2 | 1 | 00s | — |
| `RecoveryPairInduction` | `RecoveryProof` | `none` | `pass` | 3,611 | 1,816 | 00s | — |
| `RecoveryJointBase` | `RecoveryProof` | `none` | `pass` | 2 | 1 | 00s | — |
| `RecoveryJointInduction` | `RecoveryProof` | `none` | `pass` | 564,676 | 170,736 | 08s | — |
| `RecoveryJointRun` | `RecoveryProof` | `none` | `pass` | 186,577 | 33,276 | 01s | — |
| `RecoveryWeakCut` | `RecoveryProof` | `none` | `pass` | 21,694 | 3,916 | 00s | — |
| `PromiseTimingBase` | `PromiseTiming` | `none` | `pass` | 6 | 3 | 00s | — |
| `PromiseTimingInduction` | `PromiseTiming` | `none` | `pass` | 7,608,774 | 2,590,008 | 44s | — |
| `PromiseTimingRun` | `PromiseTiming` | `none` | `pass` | 2,871,567 | 556,980 | 22s | — |
| `TimingWide4` | `HostTiming` | `none` | `pass` | 483,837 | 95,040 | 03s | — |
| `TimingWide4Base` | `HostTiming` | `none` | `pass` | 6 | 3 | 00s | — |
| `TimingWide4Induction` | `HostTiming` | `none` | `pass` | 771,306 | 247,824 | 08s | — |
| `TimingReal4` | `HostTiming` | `none` | `pass` | 307,059 | 66,384 | 02s | — |
| `TimingReal4Base` | `HostTiming` | `none` | `pass` | 6 | 3 | 00s | — |
| `TimingReal4Induction` | `HostTiming` | `none` | `pass` | 2,034,036 | 542,400 | 19s | — |
| `BoundWide` | `TimingBound` | `none` | `pass` | 36,524 | 18,262 | 00s | — |
| `BoundRealistic` | `TimingBound` | `none` | `pass` | 18,458 | 9,229 | 00s | — |
| `RaftProjection` | `RaftLease` | `none` | `pass` | 112 | 49 | 00s | — |
| `GrantRace` | `RaftLease` | `none` | `pass` | 292 | 136 | 01s | — |
| `InheritedGrant` | `RaftLease` | `none` | `pass` | 86 | 44 | 00s | — |
| `RebootedMinority` | `RaftLease` | `none` | `pass` | 116 | 51 | 00s | — |
| `LeaderStorage` | `RaftLease` | `none` | `pass` | 79 | 25 | 00s | — |
| `FollowerStorage` | `RaftLease` | `none` | `pass` | 88 | 29 | 00s | — |
| `MinorityCommit` | `RaftLease` | `none` | `pass` | 36 | 13 | 00s | — |
| `DeposedHeartbeat` | `RaftLease` | `none` | `pass` | 140 | 52 | 00s | — |
| `DelayedGrant` | `RaftLease` | `none` | `pass` | 69 | 34 | 00s | — |
| `SameTickGrant` | `RaftLease` | `none` | `pass` | 98 | 52 | 00s | — |
| `StaleGrant` | `RaftLease` | `none` | `pass` | 31 | 15 | 00s | — |
| `RaftSmallFree` | `RaftLease` | `none` | `pass` | 22,453 | 6,264 | 01s | — |
| `OverwrittenMinority` | `RaftLease` | `none` | `pass` | 53 | 26 | 00s | — |
| `JointAbort` | `RaftLease` | `none` | `pass` | 62 | 35 | 00s | — |
| `JointBlocking` | `RaftLease` | `none` | `pass` | 79 | 43 | 00s | — |
| `JointBlockingProjection` | `RaftLease` | `none` | `pass` | 79 | 43 | 00s | — |
| `RetryLaterIndex` | `RaftLease` | `none` | `pass` | 246 | 130 | 01s | — |
| `UnsealedFinal` | `RaftLease` | `none` | `pass` | 79 | 48 | 00s | — |
| `JointLeaderLoss` | `RaftLease` | `none` | `pass` | 68 | 42 | 00s | — |
| `ThreeBlocking` | `RaftLease` | `none` | `pass` | 44 | 23 | 00s | — |
| `MajoritySilence` | `RaftLease` | `none` | `pass` | 20 | 10 | 00s | — |
| `MajorityDrain` | `RaftLease` | `none` | `pass` | 1,086 | 399 | 00s | — |
| `ReturnVoter` | `RecoveryEpoch` | `none` | `pass` | 34 | 14 | 00s | — |
| `RecoveryCrash` | `RecoveryEpoch` | `none` | `pass` | 194 | 57 | 00s | — |
| `DelayedSurrender` | `RecoveryEpoch` | `none` | `pass` | 28 | 12 | 00s | — |
| `TwoSplit` | `RecoveryEpoch` | `none` | `pass` | 39 | 12 | 00s | — |
| `JointRecovery` | `RecoveryEpoch` | `none` | `pass` | 39 | 12 | 00s | — |
| `RaftProjectionFree` | `RaftLease` | `none` | `pass` | 4,708,809 | 903,582 | 01min 21s | — |
| `RaftProjectionPair` | `RaftLease` | `none` | `pass` | 696,620 | 174,205 | 14s | — |
| `DecisionRefinement` | `DecisionRefinement` | `wrong-key-apply` | `Persistence` | 262,890 | 262,826 | 04s | 2 |
| `AdapterAdmission` | `AdapterAdmission` | `serialize-probe` | `IndependentProgress` | — | — | 00s | 1 |
| `AdapterAdmission` | `AdapterAdmission` | `write-held` | `Exclusion` | 11 | 10 | 00s | 3 |
| `AdapterAdmission` | `AdapterAdmission` | `vote` | `FenceReplies` | 17 | 14 | 00s | 3 |
| `AdapterAdmission` | `AdapterAdmission` | `covered-snapshot` | `FenceReplies` | 17 | 14 | 00s | 3 |
| `EpochAdmission` | `EpochAdmission` | `ignore-epoch` | `Guarantee` | 67 | 39 | 00s | 5 |
| `EpochAdmission` | `EpochAdmission` | `ignore-incarnation` | `Guarantee` | 47 | 30 | 00s | 5 |
| `EpochAdmission` | `EpochAdmission` | `ignore-generation` | `Guarantee` | 49 | 31 | 00s | 5 |
| `EpochAdmission` | `EpochAdmission` | `skip-revocations` | `Guarantee` | 24 | 22 | 00s | 3 |
| `JointTiming` | `JointTiming` | `unscaled` | `Guarantee` | 12,841 | 5,280 | 00s | 8 |
| `JointTiming` | `JointTiming` | `only-old` | `Guarantee` | 10,595 | 4,657 | 00s | 8 |
| `JointTiming` | `JointTiming` | `one-short` | `pass` | 20,064 | 6,848 | 00s | — |
| `KernelInduction` | `ReservationKernel` | `reserve-over-pin` | `Inv` | 39,831 | 30,751 | 00s | 2 |
| `KernelSafety` | `ReservationKernel` | `reserve-over-pin` | `Guarantee` | 66,233 | 7,739 | 00s | 11 |
| `KernelInduction` | `ReservationKernel` | `timed-pin` | `Inv` | 38,065 | 30,768 | 00s | 2 |
| `KernelSafety` | `ReservationKernel` | `timed-pin` | `Guarantee` | 132,442 | 18,495 | 00s | 12 |
| `KernelInduction` | `ReservationKernel` | `store-over-reserve` | `Inv` | 28,562 | 28,548 | 00s | 2 |
| `KernelSafety` | `ReservationKernel` | `store-over-reserve` | `Guarantee` | 11,834 | 2,019 | 00s | 8 |
| `KernelInduction` | `ReservationKernel` | `unsealed` | `Inv` | 28,877 | 28,656 | 00s | 2 |
| `KernelSafety` | `ReservationKernel` | `unsealed` | `Guarantee` | 74,119 | 8,755 | 00s | 11 |
| `KernelInduction` | `ReservationKernel` | `insufficient-blockers` | `Inv` | 28,554 | 28,547 | 00s | 2 |
| `KernelSafety` | `ReservationKernel` | `insufficient-blockers` | `Guarantee` | 7,354 | 1,505 | 00s | 6 |
| `KernelInduction` | `ReservationKernel` | `no-seal` | `Inv` | 28,527 | 28,527 | 00s | 2 |
| `KernelSafety` | `ReservationKernel` | `no-seal` | `Guarantee` | 24,897 | 3,937 | 00s | 9 |
| `KernelInduction` | `ReservationKernel` | `early-append` | `Inv` | 28,526 | 28,522 | 00s | 2 |
| `KernelSafety` | `ReservationKernel` | `early-append` | `Guarantee` | 300 | 147 | 00s | 4 |
| `KernelInduction` | `ReservationKernel` | `expire-support` | `Inv` | 28,626 | 28,581 | 00s | 2 |
| `KernelSafety` | `ReservationKernel` | `expire-support` | `Guarantee` | 19,710 | 3,356 | 00s | 9 |
| `KernelInduction` | `ReservationKernel` | `old-only` | `Inv` | 86,115 | 41,727 | 00s | 2 |
| `KernelSafety` | `ReservationKernel` | `old-only` | `Guarantee` | 20,626 | 3,260 | 00s | 9 |
| `KernelInduction` | `ReservationKernel` | `untagged` | `Inv` | 29,330 | 28,866 | 00s | 2 |
| `KernelSafety` | `ReservationKernel` | `untagged` | `Guarantee` | 39,462 | 5,816 | 00s | 9 |
| `KernelInduction` | `ReservationKernel` | `carry-starts` | `Inv` | 186,991 | 48,107 | 01s | 2 |
| `KernelSafety` | `ReservationKernel` | `carry-starts` | `Guarantee` | 21,488 | 3,119 | 00s | 9 |
| `PinInduction` | `PinProof` | `volatile-pin` | `Retention` | 8,849 | 8,764 | 00s | 2 |
| `PinInduction` | `PinProof` | `forget-on-overwrite` | `Retention` | 8,599 | 8,585 | 00s | 2 |
| `PinInduction` | `PinProof` | `reserve-over-pin` | `Inv` | 8,851 | 8,766 | 00s | 2 |
| `PinInduction` | `PinProof` | `store-over-reserve` | `Inv` | 8,528 | 8,365 | 00s | 2 |
| `RecoveryWeakCut` | `RecoveryProof` | `ignore-cut` | `Guarantee` | 197,924 | 38,759 | 00s | 13 |
| `RecoveryProofSafety` | `RecoveryProof` | `repeat-surrender` | `Guarantee` | 3,415,337 | 452,466 | 03s | 21 |
| `RecoveryProofSafety` | `RecoveryProof` | `forget-surrender` | `Guarantee` | 1,177,457 | 244,945 | 01s | 15 |
| `RecoveryProofSafety` | `RecoveryProof` | `missing-reply` | `Guarantee` | 149,642 | 29,469 | 00s | 13 |
| `RecoveryProofSafety` | `RecoveryProof` | `skip-recovery-wait` | `Guarantee` | 1,062 | 396 | 00s | 6 |
| `RecoveryProofSafety` | `RecoveryProof` | `joint-recovery` | `Guarantee` | 527,717 | 98,396 | 00s | 14 |
| `RecoveryProofSafety` | `RecoveryProof` | `false-list` | `Guarantee` | 227,892 | 45,926 | 00s | 13 |
| `RecoverySingle` | `RecoveryProof` | `missing-reply` | `SingleRecovery` | 82,669 | 17,789 | 00s | 11 |
| `RecoverySingle` | `RecoveryProof` | `repeat-surrender` | `SingleRecovery` | 3,369,688 | 448,645 | 03s | 19 |
| `RecoverySingle` | `RecoveryProof` | `forget-surrender` | `SingleRecovery` | 6,312,363 | 1,057,667 | 06s | 23 |
| `PromiseTimingSafety` | `PromiseTiming` | `unscaled-promise` | `Guarantee` | 1,245 | 787 | 00s | 5 |
| `PromiseTimingSafety` | `PromiseTiming` | `one-short` | `pass` | 3,162,327 | 617,076 | 03s | — |
| `TimingWide4` | `HostTiming` | `short-wait` | `Guarantee` | 22,905 | 7,546 | 00s | 7 |
| `TimingWide4` | `HostTiming` | `no-latency` | `Guarantee` | 23,696 | 7,745 | 00s | 7 |
| `TimingWide4` | `HostTiming` | `late-watch` | `Guarantee` | 28,256 | 9,503 | 00s | 7 |
| `TimingWide4` | `HostTiming` | `unsafe-wake` | `Guarantee` | 106,524 | 27,450 | 00s | 9 |
| `TimingReal4` | `HostTiming` | `short-wait` | `Guarantee` | 17,411 | 5,652 | 00s | 7 |
| `TimingReal4` | `HostTiming` | `no-latency` | `Guarantee` | 17,172 | 5,605 | 00s | 7 |
| `TimingReal4` | `HostTiming` | `late-watch` | `Guarantee` | 8,992 | 3,171 | 00s | 7 |
| `TimingReal4` | `HostTiming` | `unsafe-wake` | `Guarantee` | 44,962 | 12,974 | 00s | 9 |
| `TimingWide4` | `HostTiming` | `no-step` | `Guarantee` | 23,832 | 7,785 | 00s | 7 |
| `TimingWide4` | `HostTiming` | `sleep-stalls-watch` | `Guarantee` | 73,812 | 21,250 | 00s | 8 |
| `TimingWide4` | `HostTiming` | `resume-expired` | `Guarantee` | 187,823 | 45,202 | 00s | 10 |
| `TimingWide4Induction` | `HostTiming` | `short-wait` | `Inv` | 223,642 | 157,736 | 01s | 2 |
| `TimingWide4Induction` | `HostTiming` | `no-latency` | `Inv` | 223,642 | 157,736 | 01s | 2 |
| `TimingWide4Induction` | `HostTiming` | `late-watch` | `Inv` | 125,315 | 124,779 | 01s | 2 |
| `TimingWide4Induction` | `HostTiming` | `unsafe-wake` | `Inv` | 129,830 | 126,754 | 01s | 2 |
| `TimingWide4Induction` | `HostTiming` | `no-step` | `Inv` | 223,642 | 157,736 | 01s | 2 |
| `TimingWide4Induction` | `HostTiming` | `sleep-stalls-watch` | `Inv` | 123,994 | 123,994 | 01s | 2 |
| `TimingWide4Induction` | `HostTiming` | `resume-expired` | `Inv` | 129,718 | 126,684 | 01s | 2 |
| `BoundWide` | `TimingBound` | `one-unit-short` | `SafeRelease` | — | — | 00s | 1 |
| `BoundRealistic` | `TimingBound` | `one-unit-short` | `SafeRelease` | — | — | 00s | 1 |
| `JointBlocking` | `RaftLease` | `joint-old-only` | `Guarantee` | 71 | 42 | 00s | 27 |
| `TargetPin` | `RaftLease` | `global-pin` | `pass` | 83 | 30 | 00s | — |
| `ThreeBlocking` | `RaftLease` | `single-promise` | `Guarantee` | 30 | 19 | 00s | 12 |
| `MajoritySilence` | `RaftLease` | `promise-with-majority` | `NoMajorityPromise` | 21 | 11 | 00s | 9 |
| `MajorityDrain` | `RaftLease` | `promise-with-majority` | `NoRefreshedStall` | 533 | 321 | 00s | 31 |
| `InheritedMinority` | `RaftLease` | `timed-pin` | `Guarantee` | 216 | 102 | 00s | 23 |
| `EarlyMajority` | `RaftLease` | `legacy-gates` | `Guarantee` | 59 | 39 | 00s | 17 |
| `RebootedMinority` | `RaftLease` | `volatile-pin` | `Guarantee` | 224 | 106 | 00s | 25 |
| `LeaderStorage` | `RaftLease` | `leader-over-promise` | `Guarantee` | 193 | 62 | 00s | 12 |
| `FollowerStorage` | `RaftLease` | `follower-over-promise` | `Guarantee` | 110 | 39 | 00s | 12 |
| `MinorityCommit` | `RaftLease` | `commit-minority` | `Guarantee` | 34 | 14 | 00s | 9 |
| `GrantRaceSafety` | `RaftLease` | `ignore-grant-cutoff` | `Guarantee` | 238 | 78 | 00s | 18 |
| `DeposedHeartbeat` | `RaftLease` | `stale-append` | `Guarantee` | 232 | 80 | 00s | 25 |
| `DelayedGrant` | `RaftLease` | `receipt-clock` | `Guarantee` | 67 | 34 | 00s | 21 |
| `StaleGrant` | `RaftLease` | `stale-sign` | `NoIsolatedGrant` | 30 | 15 | 00s | 14 |
| `StaleGrant` | `RaftLease` | `stale-sign` | `pass` | 33 | 16 | 00s | — |
| `InheritedGrant` | `RaftLease` | `sign-inherited` | `OwnTermGrant` | 35 | 20 | 00s | 17 |
| `RecoveryCrashSafety` | `RecoveryEpoch` | `missing-reply` | `Guarantee` | 281 | 86 | 00s | 17 |
| `RecoveryCrash` | `RecoveryEpoch` | `missing-reply` | `SingleRecovery` | 265 | 80 | 00s | 15 |
| `FalseList` | `RecoveryEpoch` | `false-list` | `Guarantee` | 24 | 9 | 00s | 9 |
| `ExceptionTwo` | `RecoveryEpoch` | `false-list` | `NoDuplicatePhysical` | 26 | 10 | 00s | 10 |
| `JointRecovery` | `RecoveryEpoch` | `joint-recovery` | `Guarantee` | 68 | 21 | 00s | 11 |
| `KernelRun` | `ReservationKernel` | `none` | `NoPendingMembership` | 393 | 157 | 00s | 4 |
| `AdapterAdmission` | `AdapterAdmission` | `none` | `NoOtherProgress` | 27 | 20 | 00s | 3 |
| `EpochAdmission` | `EpochAdmission` | `none` | `NoPromoted` | 25 | 19 | 00s | 4 |
| `RecoveryJointRun` | `RecoveryProof` | `none` | `NoJointStart` | 144,227 | 27,989 | 00s | 13 |
| `PromiseTimingRun` | `PromiseTiming` | `none` | `NoRelease` | 90,200 | 32,688 | 00s | 8 |
| `InheritedMinority` | `RaftLease` | `none` | `NoInherited` | 106 | 47 | 00s | 25 |
| `InheritedGrant` | `RaftLease` | `none` | `NoReplaced` | 80 | 42 | 00s | 27 |
| `GrantRace` | `RaftLease` | `none` | `NoRenewal` | 22 | 12 | 00s | 11 |
| `SameTickGrant` | `RaftLease` | `none` | `NoIsolatedGrant` | 24 | 15 | 00s | 14 |
| `SameTickGrant` | `RaftLease` | `none` | `NoRenewal` | 26 | 16 | 00s | 15 |
| `SameTickGrant` | `RaftLease` | `none` | `NoReplaced` | 92 | 50 | 01s | 35 |
| `DeposedHeartbeat` | `RaftLease` | `none` | `NoDeposedAttempt` | 58 | 30 | 00s | 20 |
| `JointAbort` | `RaftLease` | `none` | `NoJointAbort` | 61 | 35 | 00s | 19 |
| `RetryLaterIndex` | `RaftLease` | `none` | `NoRetryAfterAbort` | 240 | 128 | 02s | 57 |
| `UnsealedFinal` | `RaftLease` | `none` | `NoUnsealedFinalAttempt` | 74 | 46 | 01s | 41 |
| `JointLeaderLoss` | `RaftLease` | `none` | `NoReplaced` | 62 | 40 | 01s | 27 |
| `TargetPin` | `RaftLease` | `none` | `NoUnrelatedCarry` | 79 | 32 | 00s | 18 |
| `TargetPin` | `RaftLease` | `none` | `NoTargetStopped` | 105 | 40 | 00s | 20 |
| `MajorityDrain` | `RaftLease` | `none` | `NoReplaced` | 638 | 279 | 00s | 36 |
| `ReturnVoter` | `RecoveryEpoch` | `none` | `NoReturnedVoter` | 34 | 14 | 00s | 14 |
| `RecoveryCrash` | `RecoveryEpoch` | `none` | `NoRecoveredSnapshot` | 176 | 52 | 00s | 14 |
| `DelayedSurrender` | `RecoveryEpoch` | `none` | `NoRecoveredSnapshot` | 26 | 11 | 00s | 11 |
| `TwoSplit` | `RecoveryEpoch` | `none` | `NoContinuedSplit` | 36 | 12 | 00s | 12 |
| `TimingWide4` | `HostTiming` | `none` | `NoAwakeReplacement` | 246,259 | 56,515 | 00s | 11 |
