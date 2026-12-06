# Lease guard coverage

A failing regression below means TLC found a counterexample to `Guarantee`
unless another invariant is named. Most of the configurations fix a short
fault schedule. “Free tail” means only the prefix is fixed. It is not a
full unrestricted search from the initial state.

| Action and independent guard or mechanism | Mutation and failing configuration | Status |
| --- | --- | --- |
| `Watch` must run before another protocol action at a due boundary | `no-watch`, `ReleaseBoundary` and `FreeSeed` | Checked, including a free tail. Native timer priority remains an obligation. |
| `RoundLive` requires a positive round ID and an unconsumed round | No mutation | Typed initial round and single-consumption rules, independently unchecked. |
| `RoundLive` requires local expiry in the future | `no-expiry`, `ExpiryGuard` | Checked in a scheduled regression. |
| `Open` requires a leader and excludes a concurrently live round | No mutation | Independently unchecked. |
| `Open` captures the already received request and `Commit` consumes that exact request | `pre-open`, `PreOpen` | Checked as one mechanism. The inbox type/target and exact-payload equality have no independent mutations. |
| `Request` requires a live endpoint and the correct, cleaned epoch | No mutation | Old request refusal witnessed in `RecoveryTwo`. Independently unchecked. |
| `Propose`, `Vote`, `Ack`, `Release` require a matching wire packet and route | No mutation | Authentication and endpoint routing are assumptions. Link nondelivery is tested; authentication bypass is outside the fault model. |
| `Vote` refuses an older term and the service rejects an obsolete certificate | `old-term`, `OldTerm` | Checked as a combined mechanism. The vote-side condition alone is unchecked for workload safety. |
| `ServiceVotes` checks the current durable term even for an earlier valid acknowledgement | `no-service-term`, `DeposedCommit` | Independently checked in a scheduled regression. |
| `Vote` grants a scope only to a voter in the applicable list | No mutation | Independently unchecked. Quorum operations also restrict to that list. |
| `Vote` must respect an outstanding reservation for that scope | `vote-over-promise`, `VoteUnderPromise` | Checked in a scheduled regression. |
| `Vote` accepts strictly increasing proposal IDs per leader | No mutation | Retained for availability. An old proposal must not overwrite the durable record of a newer accepted proposal. Service acceptance still matches the specific round. Independently unchecked for safety. |
| `Ack` matches round ID, term and epoch and counts each voter once | `no-ack-id` / `AckId`, `no-ack-epoch` / `AckEpoch` fail `ReceivedEvidence` | Round ID and epoch independently checked with delayed valid packets. Term equality alone remains unchecked. Set membership makes duplicate identity counting unrepresentable. |
| `Release` matches the held round ID | `no-release-key`, `ReleaseKey` | Checked. Epoch is checked by a separate conjunct without an independent mutation. |
| `Commit` requires a quorum of actual service votes, plus the leader's local evidence | `no-quorum`, `MinorityLoss` | Checked as one mechanism. The redundant local quorum precheck is not safety-critical given the service gate. |
| `Commit` requires both scoped majorities while joint | `old-only`, `JointLoss` | Checked. Continuing the trace reaches both hosts running. Joint entry and finalisation are not independently mutated. |
| `Commit` matches the current group epoch and membership phase | No mutation | Service compare-and-commit obligations. Independently unchecked. Removed the earlier whole-snapshot equality. Loss still compares the owner and revision. |
| `Commit` loss compares the expected owner and revision and requires another host | No mutation | Independently unchecked. These checks are part of the service's compare-and-commit contract.  |
| `ReadyToLose` waits from the new-leader anchor | `no-wait`, `WaitAfterElection` | Checked. |
| `ReadyToLose` waits from receipt cutoff plus drift and the forced-stop tail | `pre-open` / `PreOpen`, `no-drift` / `Margins`, `no-stop-tail` / `StopTail` | Checked. `short-wait` fails `ReleaseBoundary` and `Realistic`. |
| `ReadyToLose` preserves the maintenance hold across leaders | `forget-maintenance`, `MaintenanceHold` | Checked. |
| `Promise` excludes overlapping round holds | `release-ack`, `ReleaseAck` | Checked. |
| `Promise` retains its reservation through the forced-stop tail | `promise-no-tail`, `PromiseTail` | Checked. |
| `Promise` cannot be issued by a voter sealed for the old list | `unsealed`, `SealGuard` and `DirectGuard` | Checked with both change paths. |
| `Promise` requires a live, eligible voter and its local minority observation | No mutation | Issuer and singleton gates independently unchecked. Minority observation controls availability. The reservation, rather than detector accuracy, provides exclusion. |
| `Crash` preserves reservations | `volatile-lock`, `Volatile` | Checked. Clock-origin persistence is an assumption. |
| `ReceivePromise` filters for a promise reply; `Carry` checks freshness and identity on use | `expired-promise`, `OldPromiseExpiry`; `promise-inc`, `OldPromiseInc` | Checked on use. Removed the redundant freshness filtering at receipt. Challenge ID and timestamp equality and epoch have no independent mutations. |
| `Carry` scopes promises to the host's current view and requires half that view | `untagged`, `Untagged`; `one-promise`, `OnePromise` | Checked. |
| `Retry` preserves the original stamp, incarnation, epoch and challenge | No mutation | Constructed by copying the prior authenticated challenge. Counterfeit challenges are outside scope. |
| `Grant` uses the request's original send clock and current incarnation | `receipt-clock`, `Delayed`; `ignore-inc`, `OldIncarnation` | Checked. The epoch check and strict expiry comparison remain independently unchecked. |
| `Grant` does not extend its deadline on replay | Removed sequence admission gate | A fixed send deadline and maximum operation make an exact replay idempotent for execution. The sequence high-water still suppresses repeat maintenance acknowledgements and records replay traces. |
| `Start` requires the assigned owner and an unexpired lease | `no-assignment`, `NoAssignment` and `FreeSeed`; `late-start`, `SleepLoss` | Checked. Only the assignment mutation also has a free-tail counterexample. |
| `Start` checks revocation catch-up | `skip-revocations`, `Readmission` | Checked. |
| `Start` requires idle, awake, responsive supervisor path and an applicable cleanup/ticket | No mutation | Independently unchecked. These conditions are explicit in the composed model and require native enforcement. |
| `Wake` cannot automatically execute an expired, replaced workload | `unsafe-wake`, `SleepLoss` | Checked. The ordinary wake path can resume a still-authorised workload. |
| `Campaign`, `Ballot`, `HearBallot`, `Install` enforce vote term, candidate and quorum | `ReceivedEvidence` covers round acknowledgements, not ballot safety | Raft election correctness is assumed by the service interface. Individual ballot guards unchecked. |
| `FenceLost` requires input from a trusted stable fence, and `Approve` binds it to a candidate and exact list | No mutation | Outside fault model. A crash or missing heartbeat alone does not provide this evidence. |
| `Surrender` latches one candidate and list durably | `repeat-surrender`, `RecoveryCompete` | Fails `AtMostOneRecovery`. |
| `VoterIn` refuses old votes and promises after surrender and restart | `forget-surrender`, `RecoveryHighest` | An actual old vote fails `NoSurrenderedBallot`. Promise and other epoch guards independently unchecked. |
| `ReceiveSurrender` validates the request association and counts one response per survivor | No mutation | Duplicate identity counting is unrepresentable. The exact-list and completeness gates lack individual mutations. |
| `Recover` waits for the longest outstanding grant or promise plus stop | `no-recovery-wait`, `RecoveryTwo` | Checked with a still-valid old promise after ordinary expiry. |
| `Recover` seeds a fresh group from the highest returned log position | `NoAdvancedSnapshot` in `RecoveryHighest` | Reachability checked. Wrong snapshot selection lacks a safety counterexample for `Guarantee`; recovering the latest decision is a separate consistency obligation. |
| `Join`, `ConfirmCleanup`, `ReceiveCommand` validate epoch, incarnation and cleanup | `stale-command`, `RecoveryCommandReuse` | Same-epoch older-incarnation delivery fails `CommandIdentity`. Older-epoch refusal and cleanup are witnessed in `RecoveryTwo`. Individual conjunctions still unchecked. |

Finite domains, scheduler slots, clock rates and packet limits are test bounds.
They are separate from safety guards. The fast checks do not prove this
table's mechanisms for every combination of failures. In particular,
most mutations were not caught by an unrestricted search from the initial
state. The raw simulator coverage reports evaluated source expressions;
it does not establish both outcomes of every guard.
