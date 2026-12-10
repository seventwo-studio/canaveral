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
  change and fails stop on refusal. Membership proposals still pass
  through the coarse `check` path without assigned-index preflight.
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
  configuration at an arbitrary index. Membership proposals still
  need a demonstrated assigned-index admission path and the
  membership-at-index evidence used by lease-sensitive writes.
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
