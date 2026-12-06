# Lease guard coverage

Finite induction checks all successors of arbitrary invariant states in
the configured domains. A second unrestricted run from the protocol's
initial state checks the primary workload guarantee. Scripted witnesses
check only their scheduled steps. [Results and bounds](README.md#run)
give the reproducible check names and counterexample lengths.

| Mechanism | Mutation and expected result | Evidence |
| --- | --- | --- |
| Pin excludes a new promised reservation | `reserve-over-pin` fails `KernelInduction/Inv`, `KernelSafety/Guarantee` and `PinInduction/Inv` | Proven by finite induction in the reservation and local pin layers. |
| Storage excludes a live promised reservation | `store-over-reserve` fails both kernel checks and `PinInduction/Inv`. `leader-over-promise` and `follower-over-promise` fail the Raft storage regressions. | Proven by finite induction for abstract and local reservation exclusion. Leader and follower wiring is witnessed. |
| Pins last through unresolved commitment | `timed-pin` fails both kernel checks and `InheritedMinority/Guarantee`. `legacy-gates` fails `EarlyMajority/Guarantee`. | Proven by finite induction in the reservation layer. Inheritance is witnessed. |
| Durable pin retention through crash and overwrite | `volatile-pin`, `forget-on-overwrite` fail `PinInduction/Retention`; `volatile-pin` fails `RebootedMinority/Guarantee`. | Proven by finite induction for bounded local logs. Only crash has a Raft workload witness. |
| Live carry requires tail-length reservations | `expire-support` fails both kernel checks | Proven by finite induction. |
| Only a live workload can carry, with half the current list | `insufficient-blockers` and `carry-starts` fail both kernel checks | Proven by finite induction. |
| Old-list signatures remain scoped | `untagged` fails both kernel checks | Proven by finite induction. |
| Scope seal precedes new-only authority, and sealed voters do not issue old promises | `no-seal` and `unsealed` fail both kernel checks | Proven by finite induction. Actual Raft membership cut projection is assumed. |
| Joint choice requires independent majorities | `old-only` fails both kernel checks | Proven by finite induction. |
| A fresh loss follows the ordinary execution window | `early-append` fails both kernel checks | Proven by finite induction at the elapsed-time interface. |
| Fresh loss waits from the local applied grant cutoff | `ignore-grant-cutoff` fails `GrantRaceSafety/Guarantee` | Scripted witness. No unrestricted repeated-grant check. |
| Grant deadline uses its send timestamp | `receipt-clock` fails `DelayedGrant/Guarantee` | Scripted witness. Cross-incarnation receipt and replay remain pending. |
| Voters refuse stale-term AppendEntries | `stale-append` fails `DeposedHeartbeat/Guarantee` | Scripted witness with two leaders locally active and a renewal opened by the deposed leader. |
| Current-term prefix commit needs a majority | `commit-minority` fails `MinorityCommit/Guarantee` | Scripted witness. Up-to-date elections, log matching, one durable vote per term and current-term commit are assumed Raft guarantees supplying the kernel projection. |
| Rate, wake error and supervisor latency are charged | `short-wait`, `no-step`, `no-latency` fail `HostTiming/Guarantee` runs. `one-unit-short` fails `TimingBound/SafeRelease`. | Proven by finite induction for the configured lattice, then exercised with unrestricted timing search. Native rate/error bounds assumed. |
| Watchdog and pause have outer deadlines | `late-watch`, `sleep-stalls-watch` fail `HostTiming/Guarantee` runs | Common-clock safety proven by finite induction given bounded physical progress. Native completion bounds assumed. |
| Resume is gated and cannot execute on expired authority | `unsafe-wake`, `resume-expired` fail `HostTiming/Guarantee` runs | Proven by finite induction for one fixed grant. Epoch and revocation behavior on ordinary host readmission remains pending. |
| Voter surrenders durably to exactly one candidate | `repeat-surrender` and `forget-surrender` fail `RecoveryProofInduction/Inv` and `RecoveryProofSafety/Guarantee` | Proven by finite induction for the fixed four-voter roster. Stable pair base and step also pass. |
| Recovery requires every survivor's surrender and timed drain | `missing-reply` and `skip-recovery-wait` fail both recovery proof checks | Proven by finite induction at the drain interface. Under the fixed roster and genuine fences, candidate surrender already cuts the remaining promise quorum. No separate last-reply timer is necessary. `DelayedSurrender` witnesses that behavior. |
| Recovery during joint membership is refused | `joint-recovery` fails `JointRecovery/Guarantee` | Scripted witness. Ordinary joint Raft recovery remains pending. |
| An intentionally false fence can leave the old workload running | `false-list` fails `FalseList/Guarantee` and `ExceptionTwo/NoDuplicatePhysical` | Scripted witness of the documented exception. Authentic physical fencing is assumed for correct-list safety. |
| Recovery snapshot uses highest committed reply position and return raises incarnation, cleans and promotes | `NoRecoveredSnapshot`, `NoReturnedVoter` are reachability targets | Scripted witnesses. The rank rule is a state consistency obligation with no independent workload-safety mutation. Committed admission is an assumed boundary. |

The old accepted-ID and commit-time term, phase, revision and expiry
checks disappeared with the commit oracle. Raft term and prefix identity
replace a second lease-level vote identity. Replay of a fixed send-time
deadline does not change it, so a sequence high-water rule is unnecessary
for that isolated property. The current model does not check all uses of
a request sequence, a readmission epoch, receipt of a promise for an old
incarnation, or replay across workload generations.

A fixed, authenticated fenced roster is an input to the recovery proof.
The half-listed rule is the architecture's eligibility rule and remains
independently unchecked. Choosing the highest committed recovery snapshot
and authenticating epoch and incarnation are still obligations. The
proof checks do not establish an independent workload counterexample
for every predicate of the runtime protocol.
