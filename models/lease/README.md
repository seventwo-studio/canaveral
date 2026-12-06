# Lease protocol model

[Lease.tla](Lease.tla) models one protected workload, per-controller volatile
state and durable votes, per-host clocks, a supervisor separate from the
daemon, a packet network, and a serialized commit service. The real-time
counter belongs to the environment. Processes use their own clocks and
received messages.

```tla
Physical == {h \in Hosts: supervisor[h].mode \in {"run","stopping"}}
Guarantee == Cardinality(Physical) <= 1 /\ Physical \subseteq {log.owner}
```

The invariant treats an in-progress forced stop as physical execution. It
requires the old workload to finish stopping before the log authorises a
replacement, even when the replacement has yet to start. The
[guard ledger](guards.md) identifies which mechanisms have counterexamples
and which remain unchecked or assumed.

## Status of the protocol

| Area | Model and evidence |
| --- | --- |
| Local authority | A leader constructs evidence from received round IDs, terms, epochs and voter scopes. It never uses another process's term as a local observation. The assumed consensus service performs the atomic committed-write decision. `ReceivedEvidence` checks the message association. `ServiceRefinement` checks that the projected journal advances as one serialized commit or one fresh group seed. This is a bounded refinement check to the service interface, not a proof of Raft. `DeposedCommit` fails if the service's current-term verification is removed. |
| Renewal and self-stop | The host's expiry is based on the original send timestamp and incarnation. The control cutoff is the opening of a round that captures the already received request. An exact replay does not extend the fixed send deadline. The sequence high-water still suppresses duplicate maintenance installation replies. The supervisor can fire while the daemon hangs. `HangReturn` permits daemon recovery. `SleepLoss` reaches a wake with a live replacement and falsifies the model if wake blindly resumes the paused workload. |
| Promises | The local timeout may be wrong. Authority comes from the durable reservation and the blocking-set intersection. One voter cannot promise in a singleton view. One of two is sufficient to continue an existing workload. One of three is insufficient. Every host can obtain promises, which count only for one challenge, incarnation, epoch and view. An expired or stale-incarnation reply can be stored, but cannot carry the workload. `OldPromiseExpiry` and `OldPromiseInc` test the use-time gates. |
| View change | Joint commits require both scoped majorities. Finalisation seals an old majority before the new list acts alone. The model also has an atomic direct transition using an old-scope quorum that seals durably before acknowledging. `DirectGuard` passes with sealing in its bounded schedule. Removing the seal allows an actual unsafe loss. This does not certify a library's direct transition, which must supply the same sealing and publication ordering. |
| Time | Per-tick clock rates are parameterised as integers with a rational ratio. `ReleaseBoundary` and `Realistic` check ratios 2/1 and 101/100, including a one-real-tick-short counterexample. `TimingBound.tla` checks the integer ceiling independently and fails the one-local-unit-short variant at each ratio. The clock and physical supervisor bounds still require native evidence. |
| Recovery | The approval service supplies a stable roster and lost-voter fences for that roster. Every remaining voter records irreversible surrender for exactly one candidate and lost list. The candidate waits from its latest new surrender reply or its own approval, whichever is later, for the longest possible grant/promise plus forced stop. Then it seeds epoch 2 as a new group at position zero from the highest returned committed snapshot. There is no global “first recovery wins” guard. `RecoveryCompete` detects double recovery if surrender can be repeated to a different candidate. Recovery during a membership change is outside the checked scope. |
| Return | An old-epoch host request is refused by the new group. A join advances the host incarnation and clears execution authority. The host applies the recovered revision, confirms cleanup and obtains a matching command and renewed lease. `RecoveryCommandReuse` actually delivers a same-epoch command after another reboot. Removing the incarnation check violates `CommandIdentity`. `RecoveryHighest` shows that a restarted surrenderer cannot vote in the old group and that a higher survivor snapshot is chosen. |

## Timing calculation

Let the slowest local clock run at rate `a` and the fastest at `b`, in local
units per real second. A grant of `D` host clock units plus a stop bound of
`S` host clock units can take `(D + S) / a` real seconds. At that instant the
fastest controller can have advanced by `(b/a)(D + S)`. Wait at least that
many control clock units from the conservative cutoff, rounded up to the
timer resolution. If the forced-stop bound is given in real seconds
`S_real`, use `b(D/a + S_real)` instead. Round holds and promise
reservations apply the same conversion. The host's clock must count
through sleep.

The heartbeat interval `H` is separate from the exclusion margin.
Relative to the last successful heartbeat, a failure can occur up to
`H/a` later. A loss decision checked on a periodic timer of that cadence
can add up to `H/a` after eligibility. Receipt, election, commit, fencing
and process startup can add time beyond that. A fresh leader starts a
new full wait from installation. The same leader retains its cutoff
through a partition and still needs a fresh quorum for loss.

For the architecture's `D = 90 s` and `H = 5 s`, using a normalized slow
clock of 1 and **illustrative** `S = 1 s`, the minimum local control waits
are 91.91 s for 101/100 and 182 s for 2/1. With an otherwise instantaneous
path and 5 s polling, the slow-controller ceilings from the cutoff are
96.91 s and 187 s respectively, before fencing and startup. A 105 s local
loss threshold allows `S <= 105 / 1.01 - 90 ≈ 13.96 s` at 101/100 and
cannot cover 2/1 even with zero stop time. A measured `S`, deployed timer
resolution and a bound on the other delays are required before promising
a time to replacement.

## Reproduce

From the repository root, with Java 21 and POSIX shell:

```sh
models/lease/check.sh fast
models/lease/check.sh full
models/lease/check.sh one FreeAdversary Lease none pass
models/lease/check.sh one FreeSeed Lease none NoFreeElection NoFreeElection
models/lease/check.sh one FreePlacement Lease none NoFreeSecond NoFreeSecond
models/lease/check.sh one BoundRealistic TimingBound one-unit-short SafeRelease
LEASE_TRACE=1 models/lease/check.sh one ExpiryGuard Lease no-expiry Guarantee
LEASE_TRACE=1 LEASE_CONTINUE=1 models/lease/check.sh one JointLoss Lease old-only Guarantee
models/lease/check.sh simulate AdversarySimulation 500 150 457
models/lease/check.sh simulate SeededSimulation 20 150 918
models/lease/check.sh coverage AdversarySimulation 60 120 457
models/lease/check.sh coverage SeededSimulation 20 150 918
```

For each successful configuration use `one NAME Lease none pass`, or
`TimingBound` for arithmetic checks. For each mutation in the guard
ledger use `one NAME Lease MUTATION INVARIANT`. A witness uses
`one NAME Lease none WITNESS WITNESS`. The two-worker default can be
changed with `LEASE_WORKERS=1..6` and `LEASE_HEAP_GB=1..8`.
The runner pins and verifies the official v1.8.0 JAR and removes its
state directories. A mutation must produce the named counterexample.
Set `LEASE_TRACE=1` to print its trace.

## Bounds and coverage

- **From initial state.** `FreeAdversary` uses three voters, two hosts,
  all actions, four process steps, four real ticks and a four-packet
  budget. Follower permutation preserves all roles, routes and guards.
  Its safety fingerprint omits only `reached`, which is written by
  observations and read by witness predicates, never by a protocol
  guard or checked invariant in this configuration. For any states
  with the same projection, the same protocol successors project to the
  same set. The packet budget is a separate test bound and has no such
  equivalence claim. Depth four remains too short to finish a loss or
  an election from the initial state.
- **Free tails.** `FreeSeed` reaches a state with two renewals, a pending
  loss certificate and an unfinished election. All actions are then
  available for three steps, with a five-packet budget and independent
  drift in the tail. `FreePlacement` additionally reaches the committed
  loss and delivers its assignment, then leaves two actions to the free
  scheduler. These prefixes are reachable protocol histories. They do
  not exhaust all histories leading to the same race. The original
  four-step tail was stopped after TLC reported 3,108,540 distinct
  states and 2,968,978 queued. This is a smaller bound, not an equivalent search of
  that fourth step.
- **Regression and recovery schedules.** A passing scheduled
  configuration exhausts only its stated order and choices. The two
  recovery memberships are one survivor of two and two survivors of
  four. The four-voter path deliberately puts the higher snapshot on
  the surrendering survivor and restarts it. The model tracks one
  representative protected workload at a time, so it does not verify
  the concurrent liveness of two different workloads in a partition.
- **Simulation.** The unseeded run starts at the initial state. The seeded
  run uses the same reachable prefix as `FreeSeed` and then runs free.
  Simulation reports TLC coverage by source expression plus the
  actual trace count. It does not prove safety or ensure every branch
  is taken. `coverage.mjs` can instrument standalone guard clauses
  without changing their Boolean results, and report true/false
  evaluation frequencies and action state-write evaluation counts.
  Multiline and inner predicates still require the raw TLC report.

The instrumented coverage commands print a row for each of the 39 action
names and each of the 109 standalone clauses, including zero counts.
The action number is the maximum evaluation count at any state-write
expression in that action. It counts generated candidates as well as
chosen simulation steps. The clause numbers are the two evaluation
counts of a semantically equivalent conditional. Zero coverage is
reported rather than inferred to be unreachable.

| Probe | Traces | States checked | TLC time | Action writes seen | Both clause outcomes | True only | False only | Neither |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| AdversarySimulation | 120 | 1,356,209 | 07s | 28 | 56 | 24 | 2 | 27 |
| SeededSimulation | 40 | 189,650 | 01min 00s | 29 | 57 | 27 | 3 | 22 |
| RecoveryTwo | 4 | 201 | 02s | 26 | 18 | 60 | 8 | 23 |
| RecoveryHighest | 4 | 153 | 02s | 18 | 13 | 42 | 14 | 40 |
| Planned | 4 | 69 | <1 s | 11 | 6 | 27 | 13 | 63 |
| Stagger | 4 | 89 | <1 s | 12 | 8 | 30 | 10 | 61 |

Use the same coverage command with the last four configuration names,
2 traces per worker, depth 100 and seed 311. Those scheduled probes
complement the two random searches. Together they reached writes for 38 of
the 39 action names. Both outcomes occurred for 70 of the 109
clauses, with neither outcome observed for 0. The excluded drain is a scripted packet
reduction and is deliberately disabled in free tails. Independent
true/false coverage of all nested guard branches is still pending.

## Measured TLC checks

Fast completed in 2 min 06 s wall time while other checks ran. Free and
free-tail runs were launched separately. Distinct counts on failed checks
are search prefixes. The successful counts represent exhausted queues.
Witness rows have no mutation and a named impossibility invariant deliberately
added by the runner. Every configuration specifies its bound in its cfg
file and its schedule, if any, in [LeaseSchedules.tla](LeaseSchedules.tla).

| Batch | Configuration | Mutation | Expected | Distinct | TLC time | Trace states |
| --- | --- | --- | --- | ---: | ---: | ---: |
| Fast | Free | — | pass | 17,754 | 01s | — |
| Fast | Core | — | pass | 625,789 | 39s | — |
| Fast | Margins | — | pass | 7 | <1 s | — |
| Fast | StopTail | — | pass | 9 | <1 s | — |
| Fast | WaitAfterElection | — | pass | 29 | <1 s | — |
| Fast | OldTerm | — | pass | 13 | <1 s | — |
| Fast | PreOpen | — | pass | 20 | <1 s | — |
| Fast | ReleaseAck | — | pass | 19 | <1 s | — |
| Fast | PromiseTail | — | pass | 24 | <1 s | — |
| Fast | Volatile | — | pass | 19 | <1 s | — |
| Fast | OnePromise | — | pass | 19 | <1 s | — |
| Fast | JointLoss | — | pass | 33 | <1 s | — |
| Fast | Untagged | — | pass | 34 | <1 s | — |
| Fast | Removed | — | pass | 25 | <1 s | — |
| Fast | Delayed | — | pass | 23 | <1 s | — |
| Fast | OldIncarnation | — | pass | 24 | <1 s | — |
| Fast | Readmission | — | pass | 23 | <1 s | — |
| Fast | MaintenanceHold | — | pass | 31 | <1 s | — |
| Fast | MaintenanceCrash | — | pass | 20 | <1 s | — |
| Fast | Planned | — | pass | 18 | <1 s | — |
| Fast | Stagger | — | pass | 23 | <1 s | — |
| Fast | Expired | — | pass | 10 | <1 s | — |
| Fast | Replay | — | pass | 33 | <1 s | — |
| Fast | Repeat | — | pass | 55 | 01s | — |
| Fast | RepeatedCarry | — | pass | 26 | <1 s | — |
| Fast | Reordered | — | pass | 31 | <1 s | — |
| Fast | Placement | — | pass | 45 | <1 s | — |
| Fast | SleepLoss | — | pass | 24 | <1 s | — |
| Fast | Skew | — | pass | 2,315 | 01s | — |
| Fast | Expand | — | pass | 42 | <1 s | — |
| Fast | ExpiryGuard | — | pass | 31 | <1 s | — |
| Fast | SealGuard | — | pass | 43 | <1 s | — |
| Fast | DirectGuard | — | pass | 15 | <1 s | — |
| Fast | VoteUnderPromise | — | pass | 17 | <1 s | — |
| Fast | ReleaseKey | — | pass | 32 | <1 s | — |
| Fast | MinorityLoss | — | pass | 14 | <1 s | — |
| Fast | NoAssignment | — | pass | 10 | <1 s | — |
| Fast | ReleaseBoundary | — | pass | 14 | <1 s | — |
| Fast | AckId | — | pass | 19 | <1 s | — |
| Fast | AckEpoch | — | pass | 61 | <1 s | — |
| Fast | Realistic | — | pass | 14 | <1 s | — |
| Fast | DeposedCommit | — | pass | 33 | <1 s | — |
| Fast | OldPromiseExpiry | — | pass | 21 | <1 s | — |
| Fast | OldPromiseInc | — | pass | 36 | <1 s | — |
| Fast | HangReturn | — | pass | 18 | <1 s | — |
| Fast | RecoveryTwo | — | pass | 48 | <1 s | — |
| Fast | RecoveryHighest | — | pass | 36 | <1 s | — |
| Fast | RecoveryCompete | — | pass | 22 | <1 s | — |
| Fast | RecoveryCommandReuse | — | pass | 37 | <1 s | — |
| Fast | ReleaseAck | release-ack | Guarantee | 30 | <1 s | 17 |
| Fast | PromiseTail | promise-no-tail | Guarantee | 34 | <1 s | 19 |
| Fast | Volatile | volatile-lock | Guarantee | 25 | <1 s | 19 |
| Fast | OldTerm | old-term | Guarantee | 30 | 01s | 30 |
| Fast | WaitAfterElection | no-wait | Guarantee | 30 | 01s | 30 |
| Fast | Margins | no-drift | Guarantee | 8 | <1 s | 8 |
| Fast | StopTail | no-stop-tail | Guarantee | 10 | <1 s | 10 |
| Fast | Delayed | receipt-clock | Guarantee | 24 | <1 s | 23 |
| Fast | OldIncarnation | ignore-inc | Guarantee | 25 | <1 s | 24 |
| Fast | PreOpen | pre-open | Guarantee | 110 | <1 s | 19 |
| Fast | JointLoss | old-only | Guarantee | 34 | <1 s | 29 |
| Fast | Untagged | untagged | Guarantee | 32 | <1 s | 32 |
| Fast | MaintenanceHold | forget-maintenance | Guarantee | 32 | <1 s | 32 |
| Fast | Readmission | skip-revocations | Guarantee | 24 | <1 s | 21 |
| Fast | OnePromise | one-promise | Guarantee | 17 | 01s | 17 |
| Fast | ExpiryGuard | no-expiry | Guarantee | 32 | <1 s | 31 |
| Fast | SealGuard | unsealed | Guarantee | 68 | <1 s | 41 |
| Fast | DirectGuard | unsealed | Guarantee | 58 | <1 s | 31 |
| Fast | VoteUnderPromise | vote-over-promise | Guarantee | 23 | <1 s | 17 |
| Fast | ReleaseKey | no-release-key | Guarantee | 45 | <1 s | 29 |
| Fast | MinorityLoss | no-quorum | Guarantee | 15 | <1 s | 14 |
| Fast | NoAssignment | no-assignment | Guarantee | 11 | <1 s | 10 |
| Fast | SleepLoss | late-start | Guarantee | 25 | <1 s | 24 |
| Fast | SleepLoss | unsafe-wake | Guarantee | 23 | <1 s | 23 |
| Fast | ReleaseBoundary | short-wait | Guarantee | 15 | <1 s | 10 |
| Fast | Realistic | short-wait | Guarantee | 15 | <1 s | 10 |
| Fast | ReleaseBoundary | no-watch | Guarantee | 12 | <1 s | 11 |
| Fast | DeposedCommit | no-service-term | Guarantee | 34 | 01s | 33 |
| Fast | OldPromiseExpiry | expired-promise | Guarantee | 19 | <1 s | 19 |
| Fast | OldPromiseInc | promise-inc | Guarantee | 35 | <1 s | 35 |
| Fast | RecoveryTwo | no-recovery-wait | Guarantee | 38 | <1 s | 15 |
| Fast | AckId | no-ack-id | ReceivedEvidence | 20 | <1 s | 13 |
| Fast | AckEpoch | no-ack-epoch | ReceivedEvidence | 62 | <1 s | 34 |
| Fast | RecoveryHighest | forget-surrender | NoSurrenderedBallot | 37 | 01s | 26 |
| Fast | RecoveryCompete | repeat-surrender | AtMostOneRecovery | 136 | <1 s | 22 |
| Fast | RecoveryCommandReuse | stale-command | CommandIdentity | 37 | <1 s | 34 |
| Fast | BoundWide | — | pass | 18,202 | <1 s | — |
| Fast | BoundWide | one-unit-short | SafeRelease | initial-state failure | <1 s | 1 |
| Fast | BoundRealistic | — | pass | 9,193 | <1 s | — |
| Fast | BoundRealistic | one-unit-short | SafeRelease | initial-state failure | <1 s | 1 |
| Fast | Stagger | — | NoStagger | 22 | <1 s | 22 |
| Fast | Skew | — | NoSlowStop | 89 | <1 s | 13 |
| Fast | JointLoss | — | NoJoint | 28 | <1 s | 28 |
| Fast | Removed | — | NoRemoved | 24 | <1 s | 24 |
| Fast | Replay | — | NoRenewalReplay | 33 | <1 s | 26 |
| Fast | OldTerm | — | NoDeposed | 11 | <1 s | 11 |
| Fast | MaintenanceCrash | — | NoMaintenanceCrash | 18 | <1 s | 18 |
| Fast | Planned | — | NoPlannedStop | 18 | <1 s | 18 |
| Fast | Readmission | — | NoMissed | 20 | <1 s | 20 |
| Fast | Expired | — | NoExpired | 9 | <1 s | 9 |
| Fast | Repeat | — | NoOneWay | 4 | <1 s | 4 |
| Fast | Repeat | — | NoRepeated | 54 | 01s | 54 |
| Fast | RepeatedCarry | — | NoCarriedAgain | 20 | <1 s | 20 |
| Fast | Reordered | — | NoReordered | 31 | <1 s | 20 |
| Fast | Placement | — | NoPlacement | 45 | <1 s | 45 |
| Fast | SleepLoss | — | NoSafeWake | 23 | <1 s | 23 |
| Fast | Expand | — | NoGrowth | 42 | 01s | 42 |
| Fast | RecoveryTwo | — | NoRecoveredPlacement | 48 | 01s | 48 |
| Fast | RecoveryHighest | — | NoAdvancedSnapshot | 36 | 01s | 36 |
| Free | FreeAdversary | — | pass | 5,034,836 | 03min 14s | — |
| Free tails | FreeSeed | — | pass | 214,101 | 26s | — |
| Free tails | FreePlacement | — | pass | 6,201 | 01s | — |
| Free tails | FreeSeed | — | NoFreeLoss | 121 | 03s | 44 |
| Free tails | FreeSeed | — | NoFreeElection | 106,648 | 14s | 46 |
| Free tails | FreeSeed | — | NoFreeRenewLoss | 121 | 03s | 44 |
| Free tails | FreePlacement | — | NoFreeSecond | 212 | 01s | 47 |
| Free tails | FreeSeed | no-assignment | Guarantee | 197 | 03s | 44 |
| Free tails | FreeSeed | no-watch | Guarantee | 119 | 03s | 42 |

## Simulation results

Both raw simulations completed without an invariant violation. The
trace count is per worker in the command, and the reported candidate
counts include successor evaluation.

| Config | Seed | Depth cap | Actual traces | Candidate states checked | TLC time |
| --- | ---: | ---: | ---: | ---: | ---: |
| AdversarySimulation | 457 | 150 | 1,000 | 11,528,944 | 43 s |
| SeededSimulation | 918 | 150 | 40 | 189,555 | 2 min |

The full set was run in batches, with about 9 min 07 s of measured
wall time summed across those batches. Timing arithmetic uses
centiseconds. The passing minimums are 18,200 (2/1) and 9,191
(101/100). TLC finds initial-state counterexamples at 18,199 and
9,190 for the respective one-unit-short waits.

## Refinement obligations for implementation

1. **Raft service.** Publish an authenticated commit certificate for the
   exact group, term and journal entry, with the scope, command and
   request immutable once voted. Linearise an update before installing
   a successor that can make a conflicting update, or reject it.
   A delayed callback can only disclose the original committed entry.
   Match the intended group and phase, and compare the expected
   predecessor assignment and revision on loss. The real service must
   prove election and log inheritance, stable vote/release evidence
   across crashes, and snapshot catch-up before authority. An isolated
   leader cannot read other voters' live stores to make this decision.
2. **Membership.** Before activation, durable scoped acknowledgements
   must exclude conflicting promises for the affected list and seal
   an old majority. If a direct transition cannot provide that
   evidence before exposing the new view, use a joint transition
   that does. The model does not certify OpenRaft's integration.
3. **Recovery and return.** Authenticate an externally stable fence for
   each listed voter, covering restart until enrolment in the new
   group. An unreachable voter is insufficient evidence of this
   fence. Persist survivor surrender before sending its response.
   Instantiate a fresh Raft group from the highest committed
   snapshot, preserving separate epoch and incarnation checks. The
   model refuses the old controller's authority after restart. It
   does not model promoting a returning controller into the new voter
   set, native storage reconciliation, or the real approval UI.
4. **Native clocks and fencing.** Bound timer rate and completion
   through sleep, hang and process kill. Preserve elapsed-time origin
   across controller restart, or rebuild conservative holds before
   voting. Pause before sleep and gate every native resume on the
   supervisor's current admission. Enforce authenticated command and
   packet epoch fences, mesh revocations and storage writer exclusion.
   The unannounced frozen host and the falsely declared lost machine
   remain external exceptions rather than ordinary model schedules.
5. **Liveness and coverage.** Packet delivery, elections and recovery
   progress have no fairness guarantee. There is no unbounded proof or
   exhaustive exploration here of the unrestricted combination of two
   elections, reconfiguration, maintenance, failover and return in one
   three-voter execution. Most of the mutation matrix is supported by
   scheduled regressions. Independent mutation checks for the pending
   guard conjuncts and native acceptance still stand before failover
   implementation.
