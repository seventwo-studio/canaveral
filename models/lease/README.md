# Node lease protocol

[Lease.tla](Lease.tla) checks one composed system. Controllers, hosts and
supervisors take separate steps. Each controller has volatile process state,
durable votes and reservations, and its own monotonic clock. Hosts have
incarnation-local clocks. A reboot changes the origin of the host clock.
No protocol step reads the model's real-time counter. The network stores
packets, permits out-of-order delivery, loss and one additional copy per
packet, and applies separate sender-to-receiver cuts when packets arrive.

## Protocol

- **Authority.** An election requires durable ballots in its term. A leader
  opens a numbered, expiring round and sends proposals. Voters durably
  accept before replying. Commit checks the quorum of delivered acknowledgements
  against durable voter acceptances and their current terms. An old process
  can still hear requests and send proposals. Its older ballots cannot
  supply a current quorum. The abstract log serializes a decision once and
  gives an installed leader its committed snapshot. A leader uses its local
  snapshot when opening proposals and serving assignment information.
- **Renewal and loss.** A renewal round captures the specific heartbeat
  already received. The host checks incarnation and sequence and uses
  the original send timestamp to calculate expiry. The leader records the
  round opening as its conservative cutoff for that host. For duration
  `D` and forced-stop bound `S`, loss requires `2 × (D + S)` local units
  after the later of that cutoff and installation as leader. Every loss
  consumes a fresh round. No inference about instantaneous majority
  connectivity or a host's current promises enters that timer. The model
  keeps the receipt cutoff through a same-term partition. It does not need
  a timer reset for an unobserved gap.
- **Promises.** A local timeout can make a voter suspect a missing
  majority. The timeout can be wrong and does not grant authority. The
  voter can send a signed promise tagged with the membership list,
  challenge, host and incarnation.
  It writes its local reservation before sending. The reservation excludes
  votes for that list until the challenge could have expired and forced
  stop could have completed. Ack reservations exclude new promises until
  expiry or a committed release for that exact round. Per-voter clocks
  implement both bounds. A host holding concurrent promises from at least
  half of one applicable list and challenge can continue an existing
  workload. One voter suffices in a two-voter view. One voter cannot
  carry a three-voter view. A singleton controller cannot promise. A
  promise cannot start or resume a stopped workload.
- **Membership.** While joint, votes are scoped separately and loss needs
  a majority of each list. A voter can vote in one list while reserved
  against the other. The host never counts a promise tagged with another
  list. Joint entry and finalisation also require both majorities. An
  old-scope vote for finalisation durably seals that voter's old promise
  authority. A removed voter that did not seal can still answer a stale
  host, but no old blocking set remains. The growth case adds a voter
  using the same view-scoping rules.
- **Maintenance.** The log persists a maintenance hold before the grant
  enters the network, and a planned shutdown waits for the host's
  installation acknowledgement. The longer duration uses the same
  drift and forced-stop calculation. A successor checks the durable hold
  after its own installation. The slot stays conservatively held for the
  bounded run. An undelivered grant does not change the host deadline.
- **Supervisor and readmission.** The watchdog runs independently of the
  daemon. It initiates forced stop on expiry, and the stop tail still
  counts as physical execution. Normal sleep pauses execution and wake
  leaves it idle. A grant carries the minimum revocation revision the
  host must apply before admission. Assignment synchronization is a
  separate delivery. A committed loss changes ownership and permits the
  other host to obtain its own grant and start.

## Invariant and assumptions

```tla
Physical == {h \in Hosts: supervisor[h].mode \in {"run","stopping"}}
Guarantee == Cardinality(Physical) <= 1 /\ Physical \subseteq {log.owner}
```

All mutations are judged against `Guarantee`. Witness checks add the
negation of a state predicate and require TLC to reach it. Observation
fields record actual packet, crash and election steps. They never enable
a protocol action. No temporal liveness or fairness property is checked.

A blocking set of half the voters, rounded up, intersects any majority
of that list. A live promise reserves that voter beyond the host's
latest forced-stop completion. Finalisation therefore drains old
blocking sets before the new list acts alone. For an ordinary grant,
the original send precedes the round cutoff, and a previous term's
successful rounds precede the new leader's installation. Those orderings
give the two local wait anchors. Once ownership changes, accepted grants
carry the new revision. Old assignment knowledge alone cannot restart
the workload.

The model assumes authenticated packets and a serialized, recoverable
Raft log. It implements the relevant term and quorum gates with durable
per-voter state, but it does not implement vote log replication,
authentication or disk I/O. It abstracts the new leader's application of
the committed snapshot as part of installation. Losing a reply represents
a crash between its durable write and publication. A physical supervisor
must meet the stated local stop bound. In the discrete model due
watchdog steps run before other actions at the same tick, including
while the daemon hangs. Real clocks must satisfy the rate bound across
control process restart. A controller reboot that loses its clock origin
needs a policy for conservatively rebuilding reservations before voting.
Storage exclusion and mesh enforcement are
external to the model. The host admission check represents the revision
gate, not packet forwarding by a native mesh.

## Reproduce

From the repository root, with Java 21 and a POSIX shell:

```sh
models/lease/check.sh fast
models/lease/check.sh full
models/lease/check.sh one Core Lease none pass
LEASE_TRACE=1 models/lease/check.sh one JointLoss Lease old-only Guarantee
LEASE_TRACE=1 models/lease/check.sh one JointLoss Lease none NoJoint NoJoint
LEASE_TRACE=1 LEASE_CONTINUE=1 models/lease/check.sh one JointLoss Lease old-only Guarantee
```

The runner pins and verifies the official v1.8.0 JAR and uses TLC
breadth-first, two workers and a 1 GiB Java heap. It removes its state
directories. Each fast/full success must exhaust its queue. For an
individual success use `one NAME Lease none pass`. For a mutation use
`one NAME Lease MUTATION Guarantee`. For a witness use
`one NAME Lease none WITNESS WITNESS`. Continuation is diagnostic only.
It keeps exploring after the first counterexample so the joint mutation
can be followed from unsafe authorization through both actual starts.
In the measured joint trace both supervisors report running at state 43.

## Bounds

The ordinary and promise windows are three local units, maintenance six,
acknowledgement rounds five and forced stop one. Watched clocks choose one
or two units independently per real tick in the drift configurations.
Other configurations use controller rate two and host rate one. There
are at most three terms, two host incarnations, four requests per host
incarnation and six round numbers per controller. The watchdog does not
use an environment schedule slot. The initial state represents an
already-valid ordinary grant on the original host.

[LeaseSchedules.tla](LeaseSchedules.tla) specifies the environment bounds.
The free smoke check allows any action for three slots and two ticks.
`Core` explores every ordering of its renewal, loss, clock, sleep and
admission alphabet for 12 slots and four ticks. Full adds `FreeThree`, with three controllers, interchangeable follower
identities and a six-packet state constraint. It also adds `CoreWide12`,
a one-host, independently drifting version with 12 slots, and
`PromiseWindow`, with seven unordered network, promise, crash and clock
slots after two ticks, followed by a loss round. Its idle destination
host has a fixed clock rate. No enabled action in this schedule reads
that clock or starts that host, so variants of that clock alone are
equivalent for the checked invariant. The controller and source host
clocks still drift independently. At the loss suffix the window drains
undelivered promise packets and the voter-to-host cut. The suffix uses
neither packet kind nor that link, so keeping those dead histories adds
states without adding a suffix behaviour. The first run without this
drain was stopped after about 1.2 million distinct states with roughly
477,000 queued. The original timing-wide run still scheduled loss rounds
even though it had no replacement host. It was stopped above 15 million
distinct states. The one-host timing alphabet now omits those rounds.
They cannot authorise replacement in that topology, and their effect
on the remaining actions is a delay already expressible by scheduling.
The reduced 14-slot trial was also stopped, at 21.9 million distinct
states with 11.1 million queued. The 12-slot timing window is a tighter
bound. The longer multi-host renewal, leadership and placement histories
remain in the targeted configurations. The other configurations
use finite targeted schedules, including optional guarded actions and
contending releases or duplicate delivery where applicable. These are
exhaustive searches **within the listed alphabets and schedules**. The
fixed prefixes and suffixes are deliberate reductions. They do not prove
safety for the unrestricted product of all failure schedules.

Targeted runs use a horizon of ten ticks and at most 110 slots, with the
actual schedule lengths providing tighter bounds. Configurations use one,
two or three controllers. Targeted placement cases use two hosts,
and `CoreWide12` isolates timing with one host. The scheduled histories
include expired rounds, repeated challenges and renewal, a controller
restart, two elections, two cut/heal cycles, and two workload moves.

Apple Silicon, Java 21. TLC rounds its duration down to whole seconds.
The fast suite took 1 min 12 s wall time, including the
counterexamples and witness searches.

| Configuration | Generated | Distinct | TLC time |
| --- | ---: | ---: | ---: |
| Free | 33,719 | 14,271 | <1 s |
| Core | 2,149,537 | 627,446 | 33 s |
| Margins | 13 | 7 | <1 s |
| StopTail | 18 | 9 | <1 s |
| WaitAfterElection | 45 | 29 | <1 s |
| OldTerm | 22 | 13 | <1 s |
| PreOpen | 53 | 20 | <1 s |
| ReleaseAck | 39 | 19 | <1 s |
| PromiseTail | 53 | 24 | <1 s |
| Volatile | 43 | 19 | <1 s |
| OnePromise | 33 | 19 | <1 s |
| JointLoss | 53 | 33 | <1 s |
| Untagged | 50 | 34 | <1 s |
| Removed | 30 | 25 | <1 s |
| Delayed | 49 | 23 | <1 s |
| OldIncarnation | 51 | 24 | <1 s |
| Readmission | 42 | 23 | <1 s |
| MaintenanceHold | 53 | 31 | <1 s |
| MaintenanceCrash | 30 | 20 | <1 s |
| Planned | 42 | 18 | <1 s |
| Stagger | 38 | 23 | <1 s |
| Expired | 22 | 10 | <1 s |
| Replay | 67 | 33 | <1 s |
| Repeat | 72 | 55 | <1 s |
| RepeatedCarry | 54 | 26 | <1 s |
| Reordered | 49 | 31 | <1 s |
| Placement | 79 | 45 | <1 s |
| SleepLoss | 45 | 24 | <1 s |
| Skew | 14,012 | 2,315 | 1 s |
| Expand | 59 | 42 | <1 s |
| FreeThree (full) | 321,836 | 118,509 | 4 s |
| PromiseWindow (full) | 10,231,696 | 1,639,134 | 13 min 59 s |
| CoreWide12 (full) | 47,326,468 | 9,618,903 | 6 min 33 s |

The full set was run in batches. The measured wall times sum to about
21 min 50 s. The individual timing run exhausted its queue. Its
launching shell returned an error after TLC finished because the runner
file was edited while that shell was still reading it.

## Seven architecture witnesses

| Case | Configuration and reaching behaviour |
| --- | --- |
| 1 | `Stagger / NoStagger`. Two voters promise on one challenge at different ticks. The leader receives its first acknowledgement while both reservations are held and its second after one expires. |
| 2 | `Skew / NoSlowStop`. The control clock has advanced past the unpadded duration while the hung host's supervisor is still in forced stop. |
| 3 | `JointLoss / NoJoint`. A host uses the new list and holds a new-list promise while an old-only majority is present. `Removed / NoRemoved` delivers an old-list promise after finalisation from the removed voter. |
| 4 | `Replay / NoRenewalReplay`. A delayed reply arrives after its deadline and an incarnation change. A duplicate of a fresh reply also arrives. `Reordered / NoReordered` delivers an older duplicate after a newer grant. |
| 5 | `OldTerm / NoDeposed`. A deposed process receives a heartbeat after a new leader has installed. |
| 6 | `MaintenanceCrash / NoMaintenanceCrash`. Crash discards a pending maintenance request and later occurs with a committed grant still in flight. `Planned / NoPlannedStop` reaches the extended forced-stop tail after planned shutdown. |
| 7 | `Readmission / NoMissed`. The expired host installs a fresh grant requiring a revocation revision it has yet to apply. |

`Expired`, `Repeat`, `RepeatedCarry`, `Placement` and `Expand` also
witness expiry with a late acknowledgement, one-way traffic and
repeated partition/election, continued execution with a second
certificate across a restart and election, two moves, and voter growth.
`SleepLoss / NoSafeWake` reaches a wake after an expired assignment
while the replacement is executing.

## Mutations

| Configuration | Switch | Trace states | Why the composed invariant fails |
| --- | --- | ---: | --- |
| ReleaseAck | `release-ack` | 17 | A voter votes, then helps carry the workload before its round commits loss. |
| PromiseTail | `promise-no-tail` | 19 | A voter returns to the quorum while the workload is still in forced stop. |
| Volatile | `volatile-lock` | 19 | The promised voter restarts and votes before its promise expires. |
| OldTerm | `old-term` | 30 | The deposed process commits a later renewal that the successor's wait cannot cover. |
| WaitAfterElection | `no-wait` | 30 | A successor authorises loss while the previous term's grant is still valid. |
| Margins | `no-drift` | 8 | The fast clock permits loss before the slow host expires. |
| StopTail | `no-stop-tail` | 10 | Loss overlaps the forced-stop interval. |
| Delayed | `receipt-clock` | 23 | An expired reply creates a receive-time lease on the replaced host. |
| OldIncarnation | `ignore-inc` | 24 | An earlier clock origin's reply restarts the replaced workload after reboot. |
| PreOpen | `pre-open` | 19 | The leader binds a later heartbeat to an older cutoff, then authorises loss too early. |
| JointLoss | `old-only` | 29 | An old majority commits loss while a new-list promise keeps the old workload running. The continuation starts both workloads. |
| Untagged | `untagged` | 32 | An old-list promise is counted against a smaller new list while its new-scope quorum remains able to vote. |
| MaintenanceHold | `forget-maintenance` | 32 | The successor uses the ordinary wait while the maintenance grant still permits execution. |
| Readmission | `skip-revocations` | 21 | A new node lease authorises resuming a stale assignment. |
| OnePromise | `one-promise` | 17 | One of three voters carries the old host while the other two commit loss. |

## Follow-up

Recovery by approval, survivor surrender, concurrent recovery attempts,
the recovery epoch and cross-epoch rejoin need a model extension before
phase 1 acceptance. Same-epoch incarnation fencing is included.
The operator listing a live node as down, an unannounced frozen host and
effects sent directly to the internet remain the documented exceptions.
This model also leaves volume reconciliation, unsupported single-machine
arming, arbitrarily many changes, native watchdog timing, and validation
of the deployment's D30 timing figures outside its checked bounds.
