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
| `Apply` | Next local committed entry. | Apply effects and resolve that slot's pin before advancing application. Persist the grant/owner state and the safe grant cutoff before acknowledging or opening another lease-sensitive slot. Recover the cutoff conservatively if the local monotonic origin changes. Keep the grant's original host timestamp in the reply. |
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

This package operates in one established epoch with one pinned, applied
voter configuration. Its inputs are a verified existing placement,
current admission, and the supervisor's outstanding heartbeat. Refuse
promises, loss declarations, new placement or restart authority,
maintenance grants, and recovery. Each has a separate protocol.

1. The host durably records its outstanding request ID, clock origin and
   monotonic send stamp before sending. The heartbeat binds installation,
   epoch, roster revision, host, incarnation, workload and its existing
   placement generation to that request. Retries reuse the original
   identity and stamp. A request received out of order cannot retarget
   the workload or change its original stamp.
2. The leader checks the committed placement and admission/revocation
   position in the pinned roster and proposes the exact renewal record.
   The signed grant contains that record: installation and epoch,
   roster log ID, issuer and current term, exact committed renewal log
   ID, host/incarnation, workload/placement generation, required
   admission/revocation position, request ID, original send stamp and
   clock origin, and bounded duration. Authenticate the entire envelope.
3. Before signing, the issuer must have committed and applied a
   current-term leadership entry and this renewal in the same term and
   pinned configuration, using durable storage by that configuration's
   majority. Revalidate leadership and effective membership locally
   before emitting the reply. A cached leader flag, last-quorum-contact
   timestamp, elapsed timer, or inherited uncommitted record supplies
   no authority. The proof is of this exact commit. It makes no claim
   about how long leadership persists after signing.
4. The host verifies identity, request, origin, applied admission and
   placement independently of the signature. A matching grant lets the
   supervisor extend only the same still-authorised execution to the
   original send stamp plus duration. It does not authorise starting,
   resuming a fenced execution, or resetting a timer on receipt. Replays
   reproduce the same deadline. Expired, mismatched and rollback replies
   are discarded. During a failure the host retains only its already
   installed deadline and stops at that deadline if no valid grant arrives.
5. On election or term loss, stop issuing under the old term. The new
   leader establishes its current-term commit and commits any renewal it
   grants under that term. It can reuse a still-outstanding *request*
   with its original stamp, never turn an inherited reply into a new
   lease. An already committed grant retains exactly its original
   authority until expiry or a locally applied fence. Never extend it
   solely because the term changed. Reject lower-term replies once a
   higher-term authority floor is durably installed.
6. Refuse to grant if joint membership appears or the effective/applied
   roster differs from the pinned roster. Persist the refusal across
   restart. Keep this epoch disabled for renewals until the authority
   layer establishes a new epoch with verified fixed membership. This
   worker cannot change membership or establish that epoch. Hosts stop
   renewing under the old epoch and stop at their installed deadline,
   or fence earlier on learning a revocation. A new epoch requires
   authenticated admission and matching placement; no silent carry.
7. After controller restart, refuse until durable epoch, roster,
   membership restriction, term and applied authority have been
   recovered, and normal current-term leadership and fresh commitment
   have been established. A restarted follower cannot grant. Crash
   recovery never substitutes a controller clock for the host's origin.

Release the single-epoch/fixed-membership restriction only after an
unrestricted grant-cutoff and replay check across incarnations. Until
then the implementation may serve ordinary renewal within this contract.

## Store adapter contract

### Firm now

- The store interface at `444c74ad` supports four boundaries.
  `check` is the coarse pre-Raft screen for campaign, local proposal
  and authenticated inbound dispatch. Refuse loss, promise, membership
  activation and recovery operations from the initial lease integration.
  `authorize` is the decision on the exact `DurableChange`; use only
  that change and durable `GateState`. Inbound preflight runs it under
  the writer in a rollback transaction and persistence re-evaluates it.
  A local proposal is screened before Raft assigns an index; exact
  assigned-index handling belongs to durable authorization.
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
  A pre-dispatch deferral emits no Raft decision and changes no term.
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

- The interface needs demonstrated effective membership-at-index and
  matching committed-application evidence to retire lease pins. Exact
  suffix/vote authorization alone does not prove that the local domain
  apply and pin retirement commit together. The review must identify
  how snapshots carry authority and retain unresolved local pins.
  For index-sensitive local proposals, require an admission token or
  an equivalent proof that no conflicting durable update can intervene
  between `check` and the assigned-index write. The documented
  screen by itself gives no such token. Require independently
  progressing prefix probes and durable, authenticated epoch fences on
  repeated votes and covered-snapshot fast paths.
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
  This contract requires a demonstrated retryable seam and independent
  probe progress. `AdapterAdmission` checks bounded enabledness and
  bypass safety, not a stock OpenRaft integration. Unrelated requests
  can enter the adapter while a target is deferred. Once a loss is
  in the Raft log, later entries still obey prefix ordering.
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
