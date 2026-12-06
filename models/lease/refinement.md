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

Recovery liveness and joint recovery are outside these contracts. The
model requires stable configuration at approval, and supplies no automatic
way to resolve uncertainty about the last effective roster.

## Store adapter contract

- The append gate receives the authenticated group/epoch, effective list
  or joint lists, sender and durable local term, predecessor, applied
  index, and the complete suffix. For each newly written loss, extract
  its index and the **old host being declared lost**. The replacement
  destination is a different field. Serialize the gate with promise
  reservation writes and local application on the same replica.
- Refuse or defer a write while a reservation for any newly written
  target is still live. The reservation is keyed by host and covers
  all eligible scopes on that replica, so a change of list cannot
  bypass the hold. A deferred write must be revalidated against local
  term, log and reservations when retried. A higher-term message can
  advance durable term even when its vote or suffix is rejected.
  Verify that a deferral can be represented as a retryable failure.
  A permanent replica failure would preserve exclusion but does not
  supply the drain-and-retry progress expected here.
- In the inspected OpenRaft 0.10.2 source, `RaftLogStorage::append`
  requires entries to be readable on return and uses `IOFlushed` for
  durability. The core publishes accepted/submitted progress separately
  from flushed progress. Those earlier notifications cannot attest to
  a pin. `run_append_entries` awaits the storage method and treats its
  error as a storage error. This interface does not expose a distinct
  lease-deferral result. Awaiting a reservation in this method also
  requires evidence that prefix probes and vote handling continue while
  that core command is blocked. A worker alone does not establish that
  property. The adapter needs a retryable admission point before Raft
  consumes the suffix, or an independently progressing probe path plus
  a demonstrated bounded storage queue.
- Store the log change and every new `(index, subject)` pin before
  reporting append success or counting leader self-storage. A
  post-persist notification may attach a success response to the
  durable write. A notification after an independent success path
  cannot establish the ordering. An overwrite retains every pin at the
  index, including pins for more than one historical target. Only
  application of the matching committed position may release them.
- Obtain fresh majority-contact evidence independently of a deferred
  suffix. A matching prefix-only probe can succeed and acknowledge
  exactly that prefix. Require authenticated same-term, same-round
  distinct voters. The wire checker uses exact shared clock origins.
  In a deployment, bind the proof to a voter nonce issued on the
  voter's local elapsed clock, with the leader collecting its quorum
  after receiving that nonce. Check the reply within the local
  freshness window and charge drift. Test recovery of progress while
  a follower is still deliberately rejecting the loss suffix.
- Vote-save receives the epoch, term, candidate, authenticated
  last-log evidence and local durable vote/surrender state. Persist
  term and vote before a granted response. Reject older epochs and
  candidates that fail Raft membership/log rules. Reject a vote that
  would revive a surrendered epoch. A host-specific pin restricts
  promises and same-host loss storage, not general election voting.
- Test leader and follower storage, deferred retry after a term rise,
  batch with one conflicting and one unrelated target, conflicting
  splices, dirty restart, snapshot install and compaction. Test crash
  before and after the vote-save and log-append persistence points.
  Verify that no success can escape before all corresponding records
  have reached the same durable boundary.

## Supervisor contract for the independent work

The supervisor takes a verified authority envelope containing workload
and host identities, group epoch, node incarnation, protected placement
generation, applied revocation position, original host send time, and
authority duration. The control client authenticates that envelope.
The supervisor owns the monotonic deadline and keeps the guest fenced
on startup, on stale or unknown state, and from the first instruction
after wake until epoch, incarnation, revocation catch-up and remaining
time have been checked. An exact replay computes the same deadline. A
promise can extend current execution after the verified threshold and
cannot start a stopped guest.

A watchdog independent of daemon progress must initiate stop by the
local deadline plus real latency `L` and finish physical stop within
`S` host clock units after initiation. The host clock must include
suspend or expose a conservative bound on missed elapsed time. Require
authenticated applied placement and revocation input before re-start.
Report deadline origin, pause, last physical execution and stop
completion with monotonic timestamps. Native trials measure `a,b`
(rate envelope), `E` (aggregate forward controller error over the
relevant hold), `L` (wake/pause/watchdog initiation), and `S` (physical
stop). Include hung daemon, unannounced suspend, a stale grant across
reboot and revocation catch-up before resume.

For a promise duration `P` in host units, persist the reservation at
least `ceil((b/a)(P+S) + bL + E)` in voter units from signing. A promise
uses the earlier challenge send time at the host. A delayed issuance
cannot shorten that bound. Use the same formula with `D` for the
ordinary-loss proposal wait. If the host can lose `Ehost` local units
of elapsed time across sleep, add `(b/a)Ehost` or fence until the clock
origin is re-established. Charge clock and timer quantization where
the native resolution differs from the checked lattice.
