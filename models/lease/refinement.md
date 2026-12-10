# Runtime refinement obligations

The table gives the evidence available to the process that acts. Immutable
wire certificates stand for authenticated messages sent by the named
process. The physical clock, watchdog and fence assumptions require native
tests. The tables describe obligations for a later implementation.

## Raft and host lease

| Model action | Local inputs | Required persistence and ordering |
| --- | --- | --- |
| `Heartbeat`, `HearHeartbeat` | Host monotonic send time and request identity. Receiving leader's term and authenticated request inbox. | Preserve original send time, epoch and incarnation through the log and reply. The model fixes epoch and incarnation in this layer. |
| `AppendGrant` | Local applied prefix and owner, received request, term, and next index. | Serialize with loss proposal. Append the request identity and send time. An append alone cannot emit an executable grant. |
| `AppendLoss` | Local installation anchor, applied grant cutoff, applied assignment and reservation table. | Serialize with signing promises and grant proposal. Wait before appending. Persist the loss and conflicting-promise exclusion pin together before using local storage as a vote. |
| `AppendBarrier` | Local log end and current term. | Append a current-term record without waiting for application of the inherited suffix. |
| `SendAppend` | Local predecessor index and term, suffix and commit index. | Send the payload from the local log. An acknowledgement must correspond to this exact prefix in the current term. |
| `StoreAppend` | Sender term, matching local predecessor, local commit prefix, newly written loss entries and local reservations. | Persist term, the matching log splice and any new pins before the success response. Enforce the reservation gate on the actual durable write, including bulk replication. An overwritten but unresolved index retains its pin. |
| `HearAppend`, `CommitPrefix` | Authenticated term/prefix match evidence already received and local voter configuration. | Advance the commit index through a current-term index with a quorum under Raft. Acks have one identity per voter. Commit advances over earlier entries without lease checks. |
| `Apply` | Next local committed entry. For a grant reply, the leader's current term and the acknowledgements it has received. | Apply effects and resolve that slot's pin before advancing application. Persist the grant/owner state and the safe grant cutoff before acknowledging or opening another lease-sensitive slot. Recover the cutoff conservatively if the local monotonic origin changes. Keep the grant's original host timestamp in the reply. Reply only for an entry in the leader's own term and only with fresh majority contact; an inherited grant records its cutoff and gets no reply. |
| `Campaign`, `Ballot` | Local term, durable vote and log freshness, candidate term and last-log evidence. | Persist term and one vote per term before responding; keep term and log across restart. |
| `HearBallot`, `Install` | Authenticated term-bound election replies for the active campaign. | Install from the local quorum certificate and take a new local wait anchor. Clear volatile leadership evidence on restart. The stored entries and pins survive. |
| `Challenge`, `Promise` | Host send stamp and running-authority status. Voter's current membership authority, local reservation clock and unresolved pins. | Bind signed promises to their originating challenge, incarnation, epoch and list. Persist the reservation, including its physical stop tail, before reply. Use the same durable exclusion as the AppendEntries store path. |
| `UseGrant`, `UsePromise` | Local monotonic clock, assignment and authenticated authority with original send stamp. | Extend only to the calculated send-time deadline. An exact replay is idempotent. Verify incarnation, epoch, current admission and revocations. Carry requires a blocking set under one eligible list and continuing live execution. A promise cannot create a new execution. |
| `Start` | An authenticated placement message emitted on applying the committed assignment. Current incarnation, revocation position and generation validation are required for later starts beyond the one modelled generation. | Persist enough admission state to reject obsolete authority across restart. Applying a matching committed assignment precedes emitting the placement message. |
| `Fault`, `Tick`, drop and flip | Native process state, monotonic clocks and directed communications. | Persist durable log, votes, applied assignments, the reservation table and pins under power loss. Clear leadership/election and queued volatile evidence on restart. A missing packet or reachable address supplies no authority. |

Native proof obligations include identifying an OpenRaft storage path that
allows the promise gate and pin to be serialized with the actual append,
and needs a safe (non-success) response while a conflicting reservation
exists. A wrapper that observes a successful append afterwards cannot
supply this contract. Verify leader self-append, batched follower append,
splice, snapshot import and compaction, crash before and after each
durable boundary, and delayed acknowledgement after a term change.
Snapshot installation must preserve unapplied pins and materialize the
applied authority state before advertising readiness. A committed grant
and a later loss must use the same applied prefix and conservative time
origin. Verify that with stored entries inherited from a crashed leader.

## Membership and timing boundary

- Map each actual storage vote to authenticated evidence for the same
  unresolved index, epoch, and list at storage. Derive historic quorums
  for that index from Raft entries and their effective configuration.
  A recovered node must reconstruct the same meaning after log trimming.
- A voter seals old promise authority durably before attesting to a
  membership cut. Raft activation must be conditioned on a sealing
  majority of that old list. Joint loss uses independent storage
  majorities of both lists. A host learning a view must verify the view
  and count only certifying voters in that view. Exercise disjoint
  sides, old and new list receipts arriving out of order, and a crash at
  the seal/cut boundary. The checker has no seal rollback path.
- `Tick`, `BeginStop` and `Pause` represent a physical elapsed clock
  and an independent supervisor. Enforce a bounded time from due or
  unannounced sleep to initiation and bounded initiation-to-termination
  time regardless of daemon responsiveness. Both the timer and durable
  meaning of the deadline survive suspend. Measure drift, forward
  discontinuities, lost elapsed intervals, wake while overdue, VM pause
  latency and last physical execution under I/O and process hangs.
- `WakeHost` preserves nonexecuting state. `Resume` uses current local
  epoch, incarnation, revocation position and an unexpired lease. Verify
  that the hypervisor cannot run a guest instruction between wake and
  validation. `HangOrRecover` only changes daemon responsiveness.
  `SleepController` and `WakeController` use a local sleep flag and
  cumulative error envelope. After an uncertain clock discontinuity,
  inhibit new loss authorization until a safe fresh anchor is known.
- `AuthoriseLoss` uses a local wait threshold. `StartReplacement` uses
  delivered authorization. The one-grant timing model proves the elapsed
  portion of the append precondition. The same proof must apply to the
  actual cutoff maintained across repeated grant and membership changes.

## Recovery

| Model action | Local inputs | Required persistence and ordering |
| --- | --- | --- |
| `Fence`, `Approve` | Exact stable roster and external attestation that named machines are durably isolated. Recovery candidate's current epoch and own surrender journal. | Authenticate and bind the approval to epoch, candidate and lost/survivor lists. No process reads live peer or model fence state. Test loss of reachability without actual fencing and power-on of a fenced controller. |
| `Surrender`, `Receive` | Authenticated approval, old-group identity, local durable pledge and committed snapshot position. Candidate receives a reply from one survivor. | Persist an exclusive surrender before replying, disable old grants/votes/promises, and make retries idempotent for the same recovery identity. Journal replies before using them to seed. |
| `Promise`, `Fault` | Old epoch authority and local pledge/fence status. | A surviving voter cannot grant renewed old authority after surrender, even following restart. Previously delivered host authority may remain physically live until its original deadline and stop tail. |
| `Seed`, `Start` | Static survivor set, each authentic surrender, latest committed snapshot and local elapsed bound. | Persist a conservative timer anchor when the candidate durably surrenders at approval. Wait through that bound and collect all replies before booting a group. Journal the selected committed snapshot and new epoch durably before emitting placement authority. Snapshot integrity and fresh-group creation are implementation obligations. |
| `Join`, `Clean`, `Promote`, `OldCommand` | New group's committed admission, local incarnation and epoch, revocation and cleanup results. | Persist the new epoch and a higher incarnation before accepting new commands. Discard old vote/lease authority and complete revocation catch-up before new-group promotion. Reject old-epoch commands after reboot. Verify joint promotion and surviving old processes on real multi-controller runs. |

Recovery liveness and the producer of a certified joint roster are
outside these contracts. The timed recovery proof also covers one
joint cut when both lists have already been authenticated and enough
voters in each list are genuinely fenced. No process may substitute
one local view for that certificate.

## Heartbeats and ordinary lease renewal

Build ordinary renewal for an execution that already has verified placement
and admission in one established epoch with one pinned, applied roster.
The heartbeat worker exposes only heartbeat submission and ordinary grant
delivery. It has no API for promises, loss, placement, maintenance, or
recovery. The supervisor rejects every non-ordinary authority envelope.

### Host requests and deadlines

1. Use the host's monotonic clock that counts through suspend. Use
   `CLOCK_BOOTTIME` on Linux and `mach_continuous_time` on macOS.
   Persist its origin identity and bind every request and deadline to
   it. A machine reboot establishes a new origin. Reject grants tied
   to an old origin.
2. Before sending each heartbeat, durably record its unique request ID
   and local send stamp. The default heartbeat interval is five seconds.
   Bind the request to installation, epoch, roster,
   host, incarnation, workload, placement generation, and clock origin.
   Keep a persisted set of outstanding requests. A new request leaves
   earlier requests eligible until their individual send stamp plus
   `D` expires or the execution is fenced. Retry with the same ID and
   stamp. The controller rejects an ID reused with different contents.
   An exact duplicate shares the same renewal record in a term. A new
   term can commit a new record for the same request and original stamp.
3. Authenticate the whole reply. Verify installation, epoch, host,
   incarnation, workload, placement generation, roster, required
   admission/revocation position, issuer, term, committed renewal log
   ID, request ID, clock origin, echoed send stamp, and duration. Reject
   any term below the durable authority floor. Reject any duration other
   than the installation's fixed `D`, defined in the
   [architecture](../../docs/architecture.md#leases-and-timing) and
   covered by the future loss wait [`W`](README.md#timing).
4. Read the send stamp from the host's persisted record for that request
   ID. Reject a reply with a different stamp or at or after the stamp
   plus `D`. For the same still-authorised execution, set the deadline
   to the maximum of the installed deadline and that request's send
   stamp plus `D`. Duplicate or reordered replies cannot move it backward
   or extend it from the receipt time.
5. The supervisor fences the execution during a supervisor restart.
   Even if its previous deadline is still in the future, that fenced
   execution is ineligible for in-flight renewal. A grant cannot start
   or resume it. Expiry and stop initiation are also irreversible for
   this execution. On wake, verify the existing deadline before allowing
   any instruction. A workload left down by expiry reports the named
   condition `ProtectedLeaseExpired` in the API and dashboard.
6. Every other placement or restart path, including reconciliation,
   ordinary driver start, and automatic driver restart, refuses
   lease-protected workloads. Ordinary renewal can only extend an
   execution through the supervisor that already controls it.

### Commit and signing

1. Verify the committed placement and applied admission/revocation
   position. Propose the exact request with its original send stamp.
   Before signing, require a current-term leadership entry and that
   renewal entry committed and locally applied in the same term and
   pinned configuration, with durable storage by that configuration's
   majority. Include the issuer, term, exact committed renewal log ID,
   pinned roster log ID, required admission/revocation position, and
   fixed `D` in the signed reply. Carry the original request fields
   through commit and reply.
2. Every replica that applies a grant persists its own local elapsed
   clock cut-off atomically with the applied authority and index. Use
   its own suspend-counting clock with the same platform clock choices
   as the host. Persist the cut-off's clock-origin identity. On reboot
   or uncertain elapsed time, keep
   loss disabled until a fresh origin and cut-off are durable. Treat any
   previously applied grant as if applied at that fresh cut-off, so a
   future loss must wait a full `W` from it. Neither side uses OpenRaft's
   Tokio clock for execution or loss cut-offs. The store documents that
   it stops during suspend on the target platforms.
3. Revalidate local leadership, term, and effective configuration when
   signing. A cached leadership flag, a quorum-contact time, or an
   inherited uncommitted record confers no signing authority. After
   election, commit and apply the new term's leadership entry and an
   exact renewal in that term before replying to a retried request.
   Never re-sign the inherited entry. The wire model checks this on the
   `InheritedGrant` schedule: the successor applies the inherited grant
   and sends nothing, and the `sign-inherited` mutation sends it and
   violates `OwnTermGrant`. `OrdinaryRenewal` checks the same rule
   exhaustively within its bounds (`sign-inherited` fails `Certified`).
   An earlier grant already installed
   on the host retains its deadline until expiry or a locally applied
   fence. After controller restart, refuse until durable epoch, roster,
   restriction state, term, and applied authority have been recovered
   and the signing requirements are satisfied. A restarted follower
   cannot grant.
4. Compare the consensus library's effective configuration, including a
   possibly uncommitted last membership entry, with the pinned
   configuration by exact equality. Include the membership log ID,
   voter sets, all peer metadata and learners, and the membership
   metadata from any installed snapshot. Require the applied roster to
   agree too. Any observed difference, including adding a learner,
   durably disables signing for this epoch before further replies.
   Recover that refusal across restart, including after overwrite of
   the changed entry. If the effective or snapshot configuration cannot
   be verified on restart, refuse signing. Report
   `RenewalMembershipChanged` on refusal for a configuration change.
   Already installed deadlines still apply. The test for equality
   suffices here because every difference disables renewal. This
   package needs no membership-at-index rule for a changing roster.
5. In `check`, refuse entries with voter sets for both local proposals
   and authenticated inbound dispatch. The authenticated request
   wrapper supplies the envelope and store epochs to the gate policy
   because `GateRequest` does not expose them both. The pre-dispatch
   screen and its durable admission path refuse any epoch other than the
   pinned one. If an external membership path or inherited state
   introduces a different effective configuration, apply the durable
   refusal even for a request already in flight. Only the later
   membership and admission packages may establish a new epoch with
   authenticated admission and matching placement.
6. **Freshness at signing (required by the architecture).** A leader
   that has lost its majority signs no renewal. Immediately before
   signing, require round-trip acknowledgements from a majority of the
   pinned configuration, counting the leader, for a round the leader
   started after the renewal's heartbeat arrived and within the
   freshness bound of signing, measured on the leader's local elapsed
   clock. Acknowledgements for the round that stored the renewal count
   only while they are that fresh. Once the leader observes a loss of
   contact with a voter, such as a transport error or a timed-out
   round, that voter's earlier acknowledgements no longer count. A cut
   the leader has not observed cannot be told apart from contact, so
   the freshness bound, not observation, limits how long an isolated
   leader can still sign; the host deadline still runs from the
   heartbeat's send time. The concrete bound belongs to the timing
   decision D30. Without fresh contact, keep the applied entry and its
   cut-off, send no reply, and let the host retry with a new heartbeat.
   This condition is necessary, not sufficient: item 3 still applies,
   and a quorum-contact time alone confers no signing authority.

   **What the model checks.** The wire model's `FreshMajority` guard is
   defined at the granularity of the leader's clock reading: a majority
   must have acknowledged a round sent at the reading at which the
   leader signs. It is checked on two schedules. On `StaleGrant` the
   leader loses both directions to the other voter and its clock
   advances before it applies, and it sends no grant
   (`NoIsolatedGrant`); `stale-sign` removes the guard and sends one.
   On `SameTickGrant` the cut falls within the reading of the
   acknowledgements; the guard cannot see it, the isolated leader signs
   (witness `NoIsolatedGrant`), the host uses the grant (witness
   `NoRenewal`), and `Guarantee` still holds through the replacement.
   The model does not check the freshness bound, the observed-loss
   rule, any schedule beyond these two, or the guard inside
   `OrdinaryRenewal`, so the tests below carry those obligations for
   package (c).

### Required implementation tests

| Scenario | Required observation |
| --- | --- |
| Stale contact at signing | Commit a renewal with a majority, then cut the leader off in both directions before it signs, separately for each direction and with a delayed acknowledgement that arrives after the freshness bound. Hold signing until the bound has passed, and separately until the transport reports the loss. No signature is sent and the host stops at its existing deadline. Restore contact and show that a new heartbeat is signed. Remove the freshness check, and separately the observed-loss rule, and the test fails. |
| Unobserved cut inside the freshness bound | Cut the leader off after the acknowledgements and let it sign within the bound before any loss is observed. The host may use that grant, and a successor's replacement still waits until the host has stopped at the deadline from the heartbeat's send time. |
| Deposed leader | A host reaching only the old leader sends a heartbeat after the election and gets no signature for it. It stops at the deadline from the last valid send stamp. |
| Delayed, duplicated, and reordered grants | The deadline is the maximum of valid send stamps plus `D`. Reject a reply that reaches the host at or after its own stamp plus `D`. A deadline based on receipt time fails the test. |
| Controller crashes between commit and reply | The new leader grants in its own term for the retried ID and original send stamp. It never signs the old entry again. |
| Inherited uncommitted renewal | No reply before the new leader's barrier commits and applies. Only a fresh renewal committed and applied in its own term can be signed. |
| Membership in flight | Inject a joint entry and, separately, a learner-only entry behind the request via the Raft test seam. Refuse the reply even before that entry commits. Refusal survives restart. The host stops at its installed deadline and the API and dashboard report the conditions above. Separately test that the normal gate rejects each proposal. |
| Controller restart and cut-off | Refuse before recovering term, roster, refusal state, and applied authority. A restarted follower never signs. Interrupt grant application across the durable write on each replica. Show that the applied authority and cut-off recover together and that an uncertain origin requires a fresh full wait. |
| Mismatched replies | Independently change epoch, incarnation, generation, roster, request ID, origin, stamp, or duration, or supply a term below the authority floor. The installed deadline stays the same. |
| Supervisor restart, reboot, and suspend | A pending grant cannot resume an execution fenced by supervisor restart. Reject an old-origin grant after reboot. Sleep past expiry and verify no guest instruction executes on wake. |
| Alternate start and envelope paths | Exercise each reconciler or driver path that can start a workload and each unsupported envelope kind. Protected workloads stay down and the supervisor consumes only ordinary grants. |

### Store evidence for grant signing

The planned leader-proven internal command serves (c) if its proof binds
the exact immutable command and log position, installation and epoch,
effective voter configuration, originating leader and term, and the
leader and term that actually established commitment. It must say
whether commitment was established by a current-term quorum for the
originating leader or inherited through a later-term barrier. It must
be available only after durable commitment and local application.
The issuer still revalidates its own local term, leadership, and exact
pinned roster at signing and checks the durable apply cut-off. A
proof that an entry with this index was applied, or a proof supplied
only by the proposer, lacks the required commit provenance.

The store leader-command implementation uses an inert intent followed by
a same-origin, same-term confirmation. The origin waits for the intent's
commit and apply response before it submits the confirmation. The apply
hook verifies the pending intent's exact position, request and roster
in the domain transaction. A later leader cannot create a matching
confirmation for an inherited intent. A confirmation already appended
by the origin can itself be inherited. The apply comparison and
`LeaderCommandReceipt` identify the entries' originating term. They
carry no separate term for the commitment that advanced the prefix.
By this design the origin has observed its intent before it confirms.
It does not on its own supply (c)'s direct-commit provenance for signing
the confirmation. Keep that signing path disabled until the store
supplies the provenance required above.

At store revision `4d1ff783`, `leader_barrier()` returns an applied
ReadIndex boundary and the leader identity and API address.
`committed_trust_evidence(position)` returns evidence for an exact
applied membership entry. These interfaces serve discovery and trust.
Use the planned command proof for the commit provenance of the exact
renewal entry. Progress and contact reported by the store are diagnostics.

## Committed clock

The committed clock ages queue leases, sessions, join tokens, setup
credentials and receipts. Its ticks carry no authority for failover,
promises, supervisor deadlines, or physical stop. Those paths use their
own elapsed clocks and bounds.

1. Use the same suspend-counting clock as the supervisor:
   `CLOCK_BOOTTIME` on Linux and `mach_continuous_time` on macOS.
   The driver needs a conservative bound on how fast it can advance
   relative to physical time, including suspend. Reject an interval
   with an uncertain origin or discontinuity and take a fresh
   baseline. Deduct a conservative bound on cumulative forward error
   over the interval before rate discount and rounding. Disable ticking
   until a trustworthy baseline and error bound are available. Model
   rates 1 and 2 are illustrative.
2. Obtain the local leader authority and wait for application of a
   fresh current-term barrier in that exact epoch and configuration.
   The barrier includes every inherited committed confirmation in its
   preceding prefix. Discard elapsed samples from before acquiring
   the term. Take a fresh baseline after the local barrier applies as
   defence in depth and wait for a complete new interval. On reset,
   restart, term loss, or a changing authority revision, discard old
   baselines. Recheck authority before submitting and before returning
   a successful leader receipt.
3. Keep at most one outstanding tick that can advance the clock.
   Resolve an earlier term's pending confirmation by committed apply
   or overwrite before submitting a fresh tick. An inherited inert
   intent cannot advance the clock. Charge the integer floor of
   elapsed time divided by the maximum fast-clock rate, after
   applying the installation's scale with checked arithmetic. Reject
   a scale above 1 because it can overcharge elapsed time. Wait until
   the discounted interval contains a whole second. Cap the increment
   at five seconds.
   Consume the entire sampled interval before handing off the
   proposal, including its rounding and cap remainder. Consume it
   even after timeout, a lost response or a receipt that turns into
   an error at the final leadership recheck. Retry the immutable command
   under its exact original authority if the store supports that
   retry. A fresh `expected_at` requires a fresh interval from the
   advanced cursor.
4. Classify `AdvanceClock` as requiring leader proof on every replica.
   Route replicated ticks through the dedicated internal intent and
   confirmation path with exact authority, predecessor, configuration
   and durable quorum checks. Refuse bare and forwarded ticks. Keep
   the inert intent free of clock effects. Apply the matching confirmed
   command atomically with the clock and its effects only when its
   `expected_at` equals the applied clock and its delta is in 1–5.
   A duplicate or stale command is inert. Preserve the clock and its
   applied prefix across snapshots and recovery.
5. Apply an authentic inherited confirmation in committed prefix order.
   The origin must have appended its matching confirmation while it
   had the original term's authority. The term that later commits the
   prefix can differ from that originating term. A replica need not
   reject the inherited confirmation or know the later committing term.
   The term-acquisition reset, consumed sample cursor and exact applied
   `expected_at` prevent double charging. The fresh applied barrier
   also ensures the proposer knows its applied prefix. A mismatched or
   unconfirmed intent supplies no tick.
6. When issuing any expiry based on the committed clock, use
   `committed_now + duration + 2 * cap` with checked arithmetic. Read
   `committed_now` at issuance from the applied state that sets the
   expiry. With the five-second cap, add ten seconds to the expiry
   threshold. Keep the requested duration as the physical lower bound
   measured from issuance. Apply this rule to every resource listed
   above that uses the committed clock.

The bounded fixed-roster model checks never ahead, monotonicity and
at most one application per expected clock value with two or three
voters, horizons of 2–6 s and at most three terms. Its interval check
bounds committed-clock advance after an arbitrary issuance by physical
elapsed time since issuance plus two caps, exhaustively only with a
two-second cap. At the five-second cap a single-term witness without
failures shows the full ten seconds of slack is reachable; that the
ten seconds suffice in general is the serialization argument in the
[README](README.md#committed-logical-clock), which also assumes the
measured clock bounds in step 1. Commit notification and reply
may be delayed or lost. Real-clock time, Raft election and log safety,
and exact matching prefix evidence are inputs. It does not check a
liveness or finite lag bound. Leaderless periods, an
unconfirmed or rejected tick, a discarded discontinuity interval,
the delay before apply, the fast-rate discount, integer rounding
and discarding excess over five seconds all contribute to lag.
Even regular successful ticks can accumulate lag from the discount
and rounding.

### Required committed-clock implementation tests

| Scenario | Required observation |
| --- | --- |
| Replicated clock with stable two- and three-voter rosters | Commit and apply proven ticks. Read clock and expiration decisions through replicated reads. A minority supplies no applied increment. |
| Joint quorum | Commit with both required majorities. Block when either list lacks its majority. Reject a stale authority revision, including a learner-only membership change. |
| Inherited confirmation | Elect a successor with an already appended matching confirmation. Apply that tick before the successor takes its new baseline. Check that the successor's first tick covers only new time. An inherited intent alone has no effect. |
| Failed receipt and restart | Lose an applied reply and separately turn it into an error at the leadership recheck. Verify both leave the interval consumed. Replay the original command and restart the driver with unresolved work. A new baseline follows a barrier. |
| Invalid authority or payload | Refuse a follower, stale leader, noninternal actor, bare path and forwarded path. Reject stale `expected_at`, mismatched proof entries and deltas outside 1–5. Verify the standalone local path remains isolated. |
| Fast clock, suspend and discontinuity | Inject a bounded fast rate and measure against independent elapsed time. Exercise a long suspend, deduction of bounded forward error, a reboot, a subsecond discounted interval and an interval over the cap. Reject a scale above 1. |
| Issuance during pending apply | Issue while one capped increment is pending and the next interval already contains a cap of elapsed time. Check every committed-clock expiry path adds ten seconds to the threshold. No resource expires before issuance plus its requested duration in physical time. |

## Loss declaration and revocation

### Restricted authority

**Not cleared.** The [acceptance table](README.md#acceptance-table)
keeps package (d) open: the timed drain, the prefix checks and the
single-pin application check are separate abstractions, and no check
composes them with the exact Raft boundary or with several independent
pins on one replica. This section is the contract that a cleared build
would follow.

**Intended scope once cleared.** Record an inert loss for a host-only
incarnation in a fixed roster and epoch. Refuse a target that holds a
control vote or is acquiring one, including a learner being promoted.
Commit and apply the record using the timing rules below. Recheck
target eligibility at apply. A refusal advances the applied index
without a loss record. Treat the committed record as a decision
record with its own status. A record supplies no observation of a
physical stop. Unprotected workloads may continue to run.

**Gated beyond that scope.** The record has no consumer. It changes no mesh or storage
permissions, leaves ordinary renewal policy in force, and supplies no
start, reattachment or readmission
authority. Package (g) owns later enforcement of committed mesh and
storage revocations. Before enforcement, require (h) readmission or
an explicit operator restoration path and a rule that keeps Raft
transport reachable or durably removes the vote first. Targeting a
voter or a node acquiring a vote and packages (e)–(h) remain gated.

### Admission, timing and application

`LossDrain` assumes exact commit and apply and, within that
assumption, depends on four obligations; removing each one makes
`Guarantee` fail. A host cannot extend expired execution. Its original
local send stamp anchors the deadline (`host-stamp`). Only the leader
signs and only after its own local application resets its cut-off
(`follower-sign`, `ignore-grant-cutoff`). Each leader waits from
installation (`skip-install-wait`). In that model the exact applied
predecessor and the current-term barrier are not needed
(`late-predecessor`, `propose-before-apply` and `no-barrier` pass);
they remain required interface checks for the real store, which the
model does not represent. The prefix checks are separate abstractions,
and no check composes them with the timed model.

1. Authenticate the installation, epoch, target node and incarnation.
   Bind the operation to the exact applied placement/authority and
   revocation positions. A retry of the same committed loss has the
   same result. A conflicting identity requires a fresh decision.
2. Obtain and apply a current-term leadership barrier and recover the
   committed predecessor prefix. Propose a fresh loss only at the
   next position after the applied prefix. Serialize grant, loss, and
   membership admission. Bind the timed authorization to the exact
   leader, term, predecessor, subject, and pinned configuration that
   were checked, including the durable controller clock origin and
   cut-off revision. Invalidate admission if elapsed time becomes
   uncertain between sampling and append, even when term and
   predecessor still agree. If any input changes, repeat
   authorization. `admit_local` binds the predecessor and leader it
   preflights. The caller must connect that predecessor to the timed
   check. A timestamp sampled from an older read supplies no admission.
3. Measure on the controller's suspend-counting clock, with a durable
   origin identifier. For the target, take the later of the leader's
   installation sample and that replica's latest applied ordinary grant
   cut-off. A node-wide record uses the maximum conservative bound
   for every protected execution on that incarnation, with its own
   last applied grant and applicable stop parameters. Refuse if
   coverage of any protected execution is uncertain. Refuse until at
   least `W = ceil((b/a)(D+S) + bL + E)`
   local units have elapsed, including any clock-loss and quantization
   allowances. A clock-origin change or an uncertain elapsed interval
   requires a fresh durable anchor and a full wait. Use the host
   send stamp only for the host's own lease deadline. A clock that
   stops in suspend, a contact age, an uncommitted roster and a
   cross-machine timestamp comparison cannot authorize loss.
4. Admission couples the historical pin and append in the same durable
   write on each voter. A pin identifies epoch, index, and target
   incarnation, and the historical entry/configuration under which
   that voter accepted it. Deferral emits no storage match. Keep the
   pin through crash and suffix overwrite. A local application
   transaction releases pins at its exact resolved position, including
   committed conflicts. Later retries take a fresh position and do
   not inherit evidence from the original slot.
5. Commit through Raft using durable exact-prefix majority evidence for
   the configuration effective at the decision index. Local apply
   couples the inert loss record and pin retirement. An
   inherited loss applies as part of the exact committed prefix using
   its original admission. Its new leader does not rerun the fresh
   loss timer on application. A locally stored or overwritten suffix
   authorizes nothing. Keep independent prefix probes available while
   a suffix is deferred.

### Store requirements for the loss induction

- Return effective configuration at the exact position for both the
  intent and confirmation. Bind it to epoch, predecessor, entry
  identity, membership revision, and all constituent voter lists.
  At snapshots or compaction recover the same identity or refuse. In
  (d) any disagreement with the pinned stable roster is a refusal.
- Accept only durable authenticated matches from distinct voters for
  the exact prefix in the committing leader's term. Never substitute
  the current roster for a historical one or reuse a match at a
  later index. An origin-term loss confirmation may be inherited if
  it already passed fresh timed admission. Keep the separately
  identified committing term for (c)'s signing check.
- Bind the timed authorization to assigned-index admission and the
  predecessor the leader used. The loss intent is inert. Refuse an
  authoritative confirmation if the exact intent or protected target
  state changed. Serialize renewal and loss through both phases.
  Persist cutoff and identity with applied authority and floor on
  every replica.
- In the durable write of an authoritative loss confirmation, add
  the historical pin for the exact position and subject before any
  leader or follower storage credit. Keep pins across overwrite and
  crash. Retire only pins at the actual position reaching committed
  local application, including a committed conflict. Resolve those
  pins and apply the domain outcome and index in the same writer
  transaction. The conflict path needs this hook even when no
  `apply_leader_command` callback runs.

### Required loss tests

| Scenario | Required observation |
| --- | --- |
| Two or more successive renewals, including delayed replies | Fresh loss waits through the last applied grant's cut-off and physical tail. Apply a follower grant later than on the leader and verify its local cut-off if it takes leadership. |
| Two successive elections with a directed partition | The final leader drains from its own installation and applicable cut-off. A fresh request sent only to a deposed leader cannot get a new grant. Captured legitimate replies keep their original deadlines. |
| Grant/cut-off durability and clock change | Crash across grant application, leader install and loss admission. Apply state and its cut-off recover together. Reboot or inject uncertain elapsed time and require a full fresh wait. |
| Matching-prefix race | Delay a follower success, overwrite an uncommitted loss, commit a conflict at that index, and retry loss at a later index. An earlier match never authorizes or retires the retry. Add an inherited committed loss case with a current-term barrier and no second timer. |
| Clock admission race | Pause between sampling and append. Change the clock origin, inject uncertain elapsed time, and separately advance only the cut-off revision with term and predecessor constant. In each case reject the sampled authorization and require a durable fresh wait. |
| Node-wide coverage | Run two protected executions on one incarnation with different latest grant cut-offs or stop bounds and one unprotected execution. Admit only after the later protected bound. Omit a protected execution from the known inventory and require refusal. The inert record changes none of their physical states. |
| Voter target refusal | Reject a voter and a promoting learner at both proposal and committed apply before any loss record or consumer effect. Partition a dual-role host while Raft is healthy and verify mesh and Raft access remain. |
| Configuration and authority refusal | Change effective membership, including an uncommitted entry or a learner. Reject local and inbound loss in the restricted mode. Exercise a stale epoch, incarnation and placement generation, and loss retries with changed bytes. |
| Pin and revocation boundaries | Crash before and after the durable append, match, apply and snapshot; keep only the correct historical pins and record loss only on committed apply. No mesh or storage changes and no replacement follow. |
| Native clock and stop bound | Measure controller elapsed time and the host's last instruction under drift, suspend, daemon hang and process kill. Model ticks and configured limits are inputs to this test. |

## Maintenance installation

The acknowledgement boundary in this section is the models'
interpretation of [phase 1 proof item 10](../../docs/architecture.md#what-phase-1-must-prove),
which awaits the owner's confirmation; see
[the README](README.md#maintenance-acknowledgement-the-models-reading-of-item-10).
Item 10 requires that a crash before the maintenance lease is
committed, or before a host has acknowledged it, leaves every lease as
it was. The models read that, for an offer covering several hosts, as
every named host acknowledging preparation before activation.

Under that reading the contract is as follows. A committed offer is
inert; activation is separate authority. Each named supervisor durably
prepares the prospective deadline and acknowledges the same
authenticated offer. The controller commits activation only after
collecting every named acknowledgement. Each supervisor installs an
activation only while its ordinary execution is still live. The
proposed deadline uses the original request time. A second
confirmation from each supervisor reports that it installed the
activation before the planned shutdown. A missing installation
confirmation blocks the planned shutdown. Check each confirmation
against the exact installation while the host still has a conservative
usable interval covering the planned outage. Charge time since the
confirmation's local freshness sample, delivery delay, and clock
uncertainty. A cached confirmation whose usable interval has expired
cannot authorize shutdown. The controller retains the conservative
hold through the maintenance deadline and stop tail if a confirmation
is lost. An acknowledgement for an overwritten offer cannot count for
its successor even when the target roster is the same. An incoming
leader restores its own applied activation cut-off or charges a fresh
full maintenance wait on its local clock. An inherited activation can
apply only with exact committed-prefix evidence for the original offer
and the matching acknowledgement set.

What the models check of this, within their bounds:

- `MaintenanceInstall` (one controller, two hosts, one offer, unit
  clocks, nine ticks) checks `LeaseUnchanged`: both ordinary deadlines
  are unchanged until both preparation acknowledgements are held. That
  covers a crash before the offer commits and a crash after one of the
  two acknowledgements. `commit-arms` and `partial-ack` fail it. After
  both acknowledgements the model permits activation, one host
  installing while the other has not, and a crash before either
  installation confirmation; there only `Guarantee` (no loss before
  every deadline plus the tail) and `SafePlannedShutdown` constrain the
  state.
- `MaintenanceRaftTiming` (two hosts, rates 1–2, two offers, one
  activation) checks `ExactInstallation`: once a host has armed, every
  host has prepared the current offer. It constrains only states after
  arming. Preparations of a replaced offer are kept in a stale pool;
  `replay-ack` lets one count for the successor and fails
  `ExactInstallation`. No delivered acknowledgement message is replayed
  in the model. `forget-inherited-hold` and `unscaled-maintenance` fail
  `Guarantee`. Commit and apply of offer and activation are atomic
  inputs.
- Both models check `SafePlannedShutdown`; `missing-shutdown-ack` and
  `expired-shutdown-ack` fail it.

Actual wire production of the activation and acknowledgements,
acknowledgement replay on the wire, repeated activation across real
Raft terms, the owner's choice of boundary and the native outage
remain open for (e). The mixed check below includes ordinary renewals
and promises during active maintenance.

The combined loss gate must retain the maintenance hold alongside
the latest ordinary cut-off and each voter reservation. A short
renewal must leave a longer maintenance hold in force. Resolving a
promise-sensitive loss slot cannot retire or activate unrelated
maintenance authority. Keep these records separate even when their
physical deadlines happen to coincide. `MixedAuthority` checks
`Guarantee` with the three in the same execution for two voters at
fixed rate extremes, taking activation and loss commitment at the
exact prefix as single actions.
A fresh loss and a maintenance activation serialize at the applied
prefix. An unresolved loss blocks new activation. A subsequently
applied committed conflict releases the loss slot, so a new activation
can bind a later prefix. Do not retroactively revoke a valid activation
already in that committed prefix.

## Fresh majority contact and retry

1. A voter seeking fresh contact records a unique nonce and its own
   suspend-counting send sample. Bind both to its clock origin,
   identity, incarnation, installation, epoch, current term, and
   eligible voter list. Keep one current probe identity. A restart
   or authority change invalidates volatile contact evidence.
2. The leader opens a new matching-prefix round after receiving this
   exact request. It returns authenticated evidence for that round's
   exact prefix and distinct voter matches in the bound term and
   configuration. Verify the initiating nonce and the exact proof.
   The voter expires contact from its original local send sample.
   Receipt, retry, and replay cannot move that boundary. The model
   uses a fixed two-voter quorum, so both identities are necessary.
3. Keep prefix probes independent of deferred lease-sensitive
   suffixes. A prefix response only credits the prefix whose matches
   were verified. A voter deferring a suffix supplies no match or
   conflict for it. A known fresh quorum suppresses new promises.
   Existing durable holds drain on their original voter clock,
   including their forced-stop bound.
4. Retry a queued suffix before Raft consumes it, against its exact
   current request, term, roster, predecessor and destination. Recheck
   the reservation at actual durable admission. Drop an obsolete
   candidate, including one overwritten by a committed conflict.
   A retry can emit a match only after its own durable write.
5. Progress requires a stable matching quorum, a clock that advances,
   bounded local dispatch and two-way delivery, plus fair retry and
   acknowledgement. Start renewal early enough that another complete
   proof fits before the previous proof expires. Under those conditions
   the outstanding holds drain and the suffix can commit. A long
   partition, asymmetric delivery, or late probes can keep a suffix
   deferred. Preserve promise eligibility without fresh contact
   unless that voter has a durable pin for the target.

The progress claim begins with an eligible suffix outside Raft. It
has already passed the ordinary and maintenance waits. Renewed
workload authority can keep a new loss ineligible indefinitely. That
is different from a durable reservation delaying admission of an
already eligible suffix.

The actual follower-solicited proof is a store and transport interface
obligation. A generic last-contact metric or a prefix acknowledgement
unbound to the request cannot serve it. Exercise one-way loss of each
hop, a stale valid proof after election or reboot, held suffixes
with prefix progress, and retries across overwrite. In a bounded
two-way test, verify that the final reservation drains and that the
exact blocked suffix commits without reissuing a promise.

## First dependency for lease-aware membership

Establish the producer and consumer of a durable old-list seal at the
exact configuration cut. Derive the old and new lists at that Raft
position, with their full identities, and authorize new-only operation
only after an old-list majority has durably stopped issuing old-scope
promises. A voter can seal only after its old-scope reservations have
drained through their physical stop tails. Bind seals and joint quorum
evidence to the exact transition and preserve their meaning through
overwrite, restart, and snapshot installation. Gate admission of the
final configuration entry before Raft can make its new-only list
effective. Store trust evidence supplies membership identity. It
does not itself stop old promise authority.

Start the model from the fixed-roster prefix and timed authority
checks. Prove that activation without both historical evidence and
the seal cannot succeed, and witness stale old replies, blocked
minority storage, inherited joint entries and final activation. When
a seal survives an abandoned transition, safety requires retaining
it. Progress needs a specified resumption path before membership can
be enabled. Joint recovery remains refused.

## Store adapter contract

### Firm now

- The store interface at `3907d144` supports four boundaries. The lease
  gate must return true from `requires_durable_admission()`. Returning
  false skips durable admission and the persistence hooks.
  `check` is the coarse pre-Raft screen for campaign, local proposal
  and authenticated inbound dispatch. Refuse loss, promise, membership
  activation and recovery operations from the initial lease integration.
  `authorize` is the decision on the exact `DurableChange`; use only
  that change and durable `GateState`. Inbound preflight runs it under
  the writer in a rollback transaction and persistence re-evaluates it.
  For local command batches, `admit_local` preflights the exact proposed
  indexes under the shared authority lock. The Raft submission binds
  the expected leader and last log ID. The lock is held through the
  durable append or engine rejection. Storage rechecks the admitted
  change and fails stop on refusal. At `4d1ff783` the store also has
  assigned-index preflight for learner, joint, and final membership
  entries with leader, predecessor, and membership revision
  preconditions. Lease-aware sealing is a separate obligation.
- Both evaluations must return the same decision for the same change
  and guarded state. Do not read a live clock, network status, queues or
  other mutable state inside `authorize`. Represent any eligibility
  transition explicitly in `GateState` using `update_gate_state` under
  the shared admission guard. Until a future measured timer release is
  durably recorded, treat the hold as active. Do not use a routine
  storage-time refusal as a retry signal; the storage error is fatal.
- Put vote/append effects and future pins in the writer transaction.
  `persisted` is a post-commit observation only. It may be lost in a
  crash, and it does not run on the rollback evaluation or on a benign
  repeat without a commit. Restore authority from durable state. An
  append deferral yields no match or conflict, and a vote deferral
  yields no grant.
- Serialize suffix admission, promise reservation, term/vote writes and
  local committed application at the replica. The gate takes the verified
  group/epoch, effective list or lists at the index, sender term, local
  durable term and vote, predecessor, applied index and suffix. Extract
  the **old host being declared lost** from each newly written loss.
- While a same-host reservation is live, defer the write. Revalidate
  the request against the live term, log and reservation at retry.
  Pre-dispatch deferral changes no local term. It emits no append
  success, conflict reply, or vote grant. For an authenticated stale
  candidate, the held node may send a denial containing its existing
  durable vote.
  Once Raft handles the higher term, persist it before a response
  that attests to the new term, including a rejected vote. A future
  path that must learn a higher term despite a deferred suffix needs
  independently admitted term-only handling.
  Persist the suffix and its `(epoch, index, subject)` pins before
  any append success or leader self-storage vote. Accepted and submitted
  notifications do not certify durable storage.
- Preserve all historical pins if a suffix is overwritten. Local
  application of that committed index, including a committed conflicting
  entry, releases the pins there. Persist the applied prefix and cutoff
  with the authority state. Recover an uncertain clock origin by
  re-anchoring conservatively before any new loss proposal.
- Persist a granted vote before replying. Repeated votes can reuse the
  same durable vote only if current term, epoch, effective membership
  and surrender/fence permission still agree. A host-specific loss pin
  restricts promises and same-host storage. It does not prevent an
  otherwise eligible vote.
- Before a success for an already-covered snapshot, verify the current
  epoch, term, and admission/fence state and the exact durable coverage
  of the claimed applied position. A covered-snapshot fast path cannot
  bypass the gate or discard unapplied pins. A snapshot that advances
  local application must persist the resulting authority and the pin
  journal together, before acknowledging coverage.

### Depends on open parts

- `GateEntry.voter_sets` is populated only for membership entries.
  Neither `DurableChange` nor `GateState` supplies the effective
  configuration at an arbitrary index at `4d1ff783`. Lease-sensitive
  writes need membership-at-index evidence in addition to the
  existing assigned-index admission.
- Retiring a pin when the applied index reaches it could share the local
  domain apply transaction. At `3907d144`, apply never calls the gate
  and no test demonstrates atomic retirement. Verify the release on a
  committed conflict too. Snapshot installation must carry applied
  authority and retain all unresolved local pins. Require durable,
  authenticated epoch fences on repeated votes and covered-snapshot
  fast paths.
- Put retryable admission **before Raft consumes the suffix**. Keep
  pending writes keyed by target and ordering dependencies, and recheck
  them immediately before durable admission. Prefix-only probes and
  vote control must progress independently of deferred suffixes. A
  successful probe proves only the matched prefix. Track a voter-local
  nonce and freshness anchor for authenticated same-term majority
  evidence. The wire checker uses exact shared clock origins.
- OpenRaft 0.10.2 `RaftLogStorage::append` requires readable entries
  on return and uses `IOFlushed` for durability. The core awaits that
  storage call and treats errors as storage failures. Returning the
  store gate's refusal there currently stops local Raft. Blocking that
  call while the same core must service probes can also stall progress.
  At `3907d144`, store tests exercise pre-dispatch suffix deferral and
  independent matching-prefix replies with a held command. Exercise
  the same paths end to end with the actual lease policy and a held
  loss before enabling loss decisions. `AdapterAdmission` checks
  bounded enabledness and bypass safety. Once a loss is in the Raft
  log, later entries still obey prefix ordering.
- Membership-at-index certificates and old-list seals, full commit /
  abort / application refinement, repeated-clock composition, and
  cross-epoch admission remain separate obligations. Exercise leader
  self-storage, follower batches, deferred retry after a higher term,
  overwritten pins, repeated votes, covered-snapshot success, restart
  before and after each persistence boundary, and concurrent prefix
  probes with a deliberately held loss.

## Supervisor contract for the independent work

1. **Bind authority to a local request.** Before sending, persist the
   outstanding challenge, original send stamp and clock origin. Reject
   expired, foreign-origin and nonmatching replies. Replays use the same
   deadline. Verify committed placement and current admission separately
   from authentication. Bind workload, host, group epoch, incarnation,
   placement generation, admission/revocation position and duration.
2. **Prevent rollback.** Persist epoch, incarnation, generation and
   admission floors across supervisor restart. Fence existing execution
   while the supervisor restarts. A machine reboot invalidates every grant
   tied to the old clock origin. A process restart or stale on-disk grant
   cannot reopen execution.
3. **Fence physical execution.** No guest instructions may execute once
   fenced. The independent watchdog initiates stop within latency `L`
   of expiry and driver power-off completes within `S` host units.
   Disable hypervisor auto-resume and driver auto-restart outside the
   validated entry point. Test each supported driver. The README
   records the static review of QEMU and Apple entry points.
   Protected-path and physical-resume validation remain open.
4. **Fence across sleep.** Pause before planned suspend. Measure and
   enforce the unannounced pause bound `L`. Wake preserves physical
   non-execution through validation. Expiry and stop initiation are
   irreversible for that execution even if a renewal later arrives.
   Uncertain elapsed time calls for a conservative bound or refusal.
5. **Arm only protected workloads.** Ordinary workloads continue
   during disconnection. Mesh ingress/relay expiry and revocation
   enforcement belong to mesh.
6. **Report physical state.** Include identities, authority origin,
   deadline, running inventory, pause/stop initiation, last physical
   execution, completion and failures. Give unsafe uncertainty a named
   report condition. The return package confirms current assignments
   and detaches obsolete volumes before readmission.
7. **Measure timing inputs.** Native trials measure `a`, `b`, `L`,
   `S` and aggregate forward controller error `E`. Published example
   values are illustrative. Charge quantization and bounded lost host
   elapsed time. The controller's proposal and reservation formulas are
   interface obligations outside the supervisor package.
8. **Limit authority.** Promise counting or extension, membership
   activation, recovery and maintenance grants remain outside this
   contract. Build the ordinary send-time stop and resume path first.

Required tests cover delayed, duplicate and reordered grants retaining
their deadlines, restart and reboot rejecting stale grants, hung and
killed daemons with physical stop, planned and unannounced suspend with
overdue wake, stale epoch/incarnation/generation and missing revocation
inputs, and protected-only stop with no late resurrection.

### Controller timing interface

For a promise duration `P` in host units, reserve for at least
`ceil((b/a)(P+S) + bL + E)` in voter units from signing. Host authority
uses the earlier challenge send time. With duration `D` the same bound
applies to the ordinary-loss proposal wait. Charge `(b/a)Ehost` for
a bounded host clock loss or fence until the origin is re-established.
Charge clock and timer quantization where native resolution differs
from the checked lattice.
