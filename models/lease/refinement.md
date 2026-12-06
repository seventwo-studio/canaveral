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
