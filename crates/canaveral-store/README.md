# Canaveral store

The daemon calls `SqliteStore::create(path, options)` to bootstrap the first
voter in epoch 1, `SqliteStore::open(path, marker)` to reopen any store, and
`SqliteStore::create_empty_member(path, marker)` to stage a joined node.
Creation needs a private, empty directory. An empty member holds its marker
until it receives replication. Reopen never initializes Raft. Reopen waits
for leadership only when the local node is the sole voter. The daemon uses the single-node startup path.

Persist the `StoreMarker` returned by `marker()` atomically and durably before serving.
It contains installation ID, node ID and epoch. Phase 0 markers without
an epoch decode as epoch 1. Phase 0 callers can still pass `OpenOptions`
to `open`, which expects epoch 1. An existing database with a missing marker
can recover its marker after a successful open. `open` returns
`BootstrapPending` if first-voter creation stopped after the identity commit
and before membership applied. Retry `create` with the original options to
resume the bootstrap and reuse the stored IDs. An empty database file left
before the identity commit still requires explicit recovery.

The store holds an OS lock on the empty `-lock` sidecar until its SQLite
connections close. Keep the database and sidecars on a local filesystem.
Drain callers before invoking `shutdown()`. The file is created with mode
0600 on Unix.

## Disk format

SQLite's application ID identifies Canaveral. The combined store uses SQLite
schema 24, state format 24 and Raft format 21. Open checks the database and
refuses newer schemas or incompatible formats before Raft starts. Scheduler,
enrolment, integration schemas 9 and 10, the schema 11 queue prototype,
schemas 12 through 23, and replication-only stores require a fresh
state directory. Open inspects checkpointed formats before SQLite can
recover their journals. A store with recovery sidecars and a missing
ownership lock is refused. Creating a fresh directory initializes the epoch and snapshot
tables in schema step 3 and the bootstrap flag in step 4, then stamps the
combined format. These steps do not migrate prototype data.
The current format combines protected execution admission and renewal with
loss-prefix holds, release entries and snapshot boundary identities.

The log and vote use the pinned Openraft serialization. A format change
requires a checked migration or an explicit refusal of earlier state.
Voter and learner data carry the node ID, incarnation, addresses and an
optional public CA. The Raft format also carries typed membership intents
and effects.

| Table | Contents |
| --- | --- |
| `identity` | Installation UUID, node UUID, epoch, Raft format and bootstrap flag |
| `raft_log` | Encoded Raft entries by log position |
| `loss_positions` | Exact append evidence, origin-local timing and local leader commit attribution for retained loss entries |
| `loss_pins` | Replica-local historical voter pins by index and entry digest |
| `renewal_confirmations` | Latest exact renewal confirmation by active execution ID |
| `raft_state` | Vote, applied log ID and membership, snapshot and purge metadata, committed control state, replicated `renewal_history`, local `renewal` cutoff and commit attribution, local loss anchor and committed frontier, and the replicated loss prefix hold |
| `snapshot_chunks` | Published logical snapshot file, split into bounded chunks |
| `records` | Typed domain rows, including receipts, tombstones, maintenance watermark and pruning state |
| `changes`, `change_bounds` | Retained change records, floor and latest cursor |

Exact record lookups and pruning use the complete encoded key. Collection
queries match the complete encoded scope and page over UUID bytes. Retained
changes page over integer cursors.

Pruning deletes the row inside the apply transaction. SQLite
`secure_delete=ON` scrubs deleted content from ordinary table pages.
Older WAL frames may retain prior page images until checkpoint and reuse.

## Snapshots and compaction

New snapshots start with `CNVSNP16`. Each JSON frame has an eight-byte
big-endian length. The header holds the Raft format, installation ID, epoch,
last applied log ID and entry digest, committed membership with its log ID, retained change
floor, latest cursor, record count, committed control state and retained
renewals. Records follow in encoded-key order and changes in cursor order.
The footer holds the total file length and the CRC-64/ECMA-182 of the preceding bytes as eight-byte big-endian integers.
The store checks the snapshot encoding and its Raft format before install.
Files are staged privately and copied in chunks of at most 64 KiB.

Local builds stream to disk without the receiver's size limits. Receivers
default to 512 MiB per file and 32 MiB per frame. `health()` reports the
latest published size, configured total install limit and whether the
published size has reached 80% of that limit. Before growing past either
ceiling, raise it with `set_snapshot_limits` on every receiving store and
provision the disk and memory needed to receive and decode the image.
Limits are held in memory. The daemon applies its configured
`snapshot_total_bytes` and `snapshot_frame_bytes` on every start.

A dedicated SQLite read transaction fixes the snapshot view while writes
continue. Publication stores the file and Raft metadata in the same writer
transaction. Install validates the header, checksum and whole body before
opening its write transaction. It then replaces domain state, its applied
position and the published snapshot atomically. The receiver's node ID,
epoch, vote and local files stay intact.
Restoring across epochs is a separate recovery operation.

The stored snapshot can roughly double the database size because it copies
the domain state. Each `get_current_snapshot` call reconstructs a private
file from SQLite chunks and rechecks its checksum. Reusing an open file
descriptor would share its seek position across transfers. Serving without
the copy would need a way to give each transfer an independent reader and
keep the corresponding published image alive.

The log backend checks the durable snapshot covers the requested purge
position. Its transaction records the purge boundary and deletes the covered
prefix. Openraft selects the prefix and
can keep covered entries for catch-up. `StartupOptions` configures the
triggers and retention. Defaults are 16,384 applied entries or 64 MiB of
applied log since the last snapshot, retaining up to 1,024 covered entries.
As usual, SQLite can reuse freed pages without shrinking the database file.
The byte monitor uses a read connection and retries after a failed probe.
Optional snapshot builds run outside Openraft's worker. After an I/O failure
they retry with exponential backoff from 5 seconds to 2 minutes. Store health
reports consecutive build failures and the last durable snapshot index. Both
are available via the daemon's local status. Shutdown signals the builder to
stop at frame or copy-chunk boundaries. Openraft's forced startup builder
still reports I/O errors to Raft.

SQLite uses WAL and keeps votes, appends, membership apply, snapshots and
purges at `synchronous=FULL` with full fsync enabled. Replicated batches of
domain commands use `NORMAL` after the writer checks that the durable log
covers the batch. The writer lock covers the mode change and restoration to
`FULL`. Before apply commits, none of the effects can be acknowledged. If
power loss drops a completed apply transaction, records, changes, receipts
and the applied position roll back together. The next leader commits an
entry in its term and replays the missing prefix from the fully durable log.
A receipt that survived its transaction already has the matching applied
position. An older applied position cannot outlive purging its replay log
because snapshot publication and purge use `FULL`. A replica with lost
history is excluded from voting under its old incarnation. Linearizable
reads require ReadIndex and a local applied boundary. The single-node
path keeps `FULL` for apply.

Concurrent local and forwarded proposals enter a bounded 64-slot queue.
A one-millisecond interval collects up to 32 proposals for one Raft log
append. Replies remain per command and depend on that command being
committed and applied. A lost reply can be retried with its original
operation ID.

## Replication

Use `create_replicated` to bootstrap the first voter, `create_replicated_learner`
for a provisioned member with an empty database, and `open_replicated` to
reopen. An empty learner needs an explicit seed peer list and can neither
campaign nor grant a vote. The leader sends initial log or snapshot state to
an empty peer only while that incarnation is a configured learner. A peer
without durable history refuses voter replication with
`replication peer lost durable history`. Openraft's log-reversion
allowance remains disabled. Remove a wiped voter, issue a new incarnation,
add it as a learner and promote it after catch-up. Promotion requires the
learner to have applied the enrollment revision and to be within 64 entries
of the leader's log. Otherwise it returns `LearnerBehind`. Membership
changes use the effective membership log ID as their compare-and-set revision.
A voter change commits the joint voter sets before appending the final set.
After an interruption, supply the committed joint revision and the same final
set to resume. Removed voters are removed from the peer list.

The daemon can pass an already-bound Tokio TCP listener to
`TlsTransport::from_enrolled_listener`. The transport takes ownership
and uses the socket's existing address with the enrolled TLS checks.

Each TLS connection uses TLS 1.3, client and server certificate validation,
and ALPN `canaveral-store/14`. Its single leaf needs the URI SAN
`urn:canaveral:store:<installation>:<node>:<incarnation>:<epoch>` and the
server DNS SAN `node-<uuid>.canaveral.invalid`. The client checks the
expected full identity. The receiver checks the peer's identity, the frame's
destination, and the peer's current membership before Raft dispatch.
Only current voters can send election and replication requests, with an
explicit seed serving as the authority for an empty learner.
Either side can open the shared channel. When both dial concurrently, the
connection initiated by the lower node ID takes precedence. An empty learner
dials its seeds, and a follower dials its known leader. A peer can therefore
join with no advertised address if it can reach the other voters. Each node
allows 16 concurrent incoming handshakes and caps them at two per source IP.
`TlsTransport::replace_trust_roots` replaces the whole trust bundle while the
listener runs. A replacement closes existing channels and authenticates
reconnects against the new anchors.

On TLS, a four-byte network-order length prefixes each wire v14 `CNVE` frame. The
frame header contains a request, reply, snapshot-chunk or keepalive discriminator, a
64-bit correlation ID and the sender and destination identities. Control
bodies use JSON. Snapshot chunks carry the byte offset and raw file bytes.
Each connection has up to eight in-flight calls in each direction and bounded
queues. Up to eight incoming requests run concurrently. Snapshot payloads
remain ordered within their transfer. Frames are capped at 8 MiB, appends at 64 entries and 4 MiB, and
proposals at 1 MiB. A store supports up to 32 members with up to four addresses
each. A receive stream holds one private file per connection and enforces the
configured snapshot size before and during transfer. The private file lives beside the SQLite store. Startup removes stale
receive files under the store lock. If the connection breaks, the receiver
discards the incomplete file and the next transfer starts at zero.

The receiver calls the crate-private `snapshot::validate` before
`install_full_snapshot`, compares the header with the RPC metadata, and checks
the current vote and committed position again before dispatch. The
validated file carries its checked header into storage. The sender
reauthorizes the responder after receiving the install reply. Successful
install acknowledges the SQLite commit containing the replacement state,
membership, applied position and snapshot. An append reply follows SQLite's
durable vote and log flush. A granted vote follows durable persistence of that
vote. Pre-vote probes do not write a vote. Client replies follow committed,
durably applied commands and receipts. A follower forwards writes with the
original operation ID and forwards read authorization to the leader. It waits
for the leader's ReadIndex boundary to apply locally before reading SQLite.
Transport failures and missing leaders surface as retryable unavailability.

The gate runs its admission hooks synchronously.

- `requires_durable_admission(&self) -> bool` defaults to true. A gate
  that returns false must have no durable policy, writes, or observations.
  The built-in allow-all gate returns false. The store skips the SQLite
  admission transaction and all persistence hooks for that gate. A lease
  gate must return true.
- `check(&self, GateRequest<'_>) -> GateDecision` screens campaigns,
  local writes, and authenticated inbound requests. Local proposals and
  campaigns use this screen before Raft assigns an index or term. Inbound
  append screens receive only the suffix that would be written, using
  the same SQLite splice calculation as durable admission. A batch that
  only probes or repeats an existing prefix passes an empty entries slice.
  An already applied membership entry can be repeated without triggering
  the renewal fence or a membership policy. A mismatch in retained applied
  entry identity or contents returns a Raft conflict before any write.
  Compaction leaves an exact boundary log ID. When a batch ends before
  that anchor, the reply includes it as a conflict hint. The sender
  compares it with its own log and uses it to direct another probe.
  Only a successful Raft reply can advance the match.
- `authorize(&self, &DurableChange<'_>, &mut GateState<'_>) -> io::Result<GateDecision>`
  checks the exact vote, append suffix, truncation, purge, snapshot or
  append acknowledgement. A vote includes the candidate's last position
  when known. An append supplies assigned entry positions and the durable
  predecessor. Before inbound dispatch or local command submission, the adapter evaluates this policy
  under the SQLite writer in a rollback transaction. This also covers
  duplicate votes, already-covered snapshots and matching-prefix replies.
  At persistence it re-evaluates the policy in the write transaction. Local
  command admission is conditional on the same leader term and exact log
  predecessor at append time. A refused batch returns retryable store
  unavailability. No command in the batch reaches the engine.
- `persisted(&self, &DurableChange<'_>)` runs once after each guarded commit
  and before the writer is released. Rollback checks and repeats without
  a commit emit no observation. A process crash can skip an observation
  after commit, so recovery reads the durable ledger.

Put durable holds in `GateState` during an admitted change or through
`SqliteStore::update_gate_state`. The latter shares the admission guard.
Inbound admission holds that guard through the Raft reply and commit checks
even if the session times out. Local command admission holds it through
the durable append or engine rejection.

For a fixed change and explicit holds, advancing the applied index, purging
an admitted prefix, or persisting an autonomous vote or leader blank entry
must preserve an earlier `Allow`. Applied progress may release a hold.
It may never create or extend one. Autonomous votes, blank entries and
purges must leave the set of permitted changes unchanged. Use the campaign
screen to defer an election. Derive durable eligibility from the supplied
change and the transactional ledger. Wall time, callback counts, metrics
and transient process state cannot affect that decision. Keep authoritative
effects inside the transaction. `persisted` is an observation hook.

A persistence-time refusal aborts the transaction and stops local Raft.
`SqliteStore::gate_faulted()` distinguishes this result from an I/O failure.
It is a process-local diagnostic. Resolve the cause before restarting. The
durable ledger and acknowledged prefix survive the restart.

Keep loss proposal generation disabled until the daemon supplies the
record-only domain command, exact inventory checks and validated clock and
supervisor bounds. The store exposes the pinned configuration at each
eligible intent and confirmation and retires pins atomically with committed
apply. See [Assigned loss positions and historical pins](#assigned-loss-positions-and-historical-pins).

Assigned-index admission for local membership proposals is implemented.
It applies independently to learner, joint and final entries, with leader,
last log and membership revision preconditions.

Lease failover integration remains unverified.

A routine inbound refusal produces a retryable deferral before Raft sees the
request. When the gate holds an authenticated stale candidate's request,
the node returns its higher durable vote as a denial, with no grant or log
position and no change to the local term. Other vote deferrals supply no
grant.
A suffix deferral supplies no match or conflict. Each call sends at most
one suffix. The peer's cooldown survives calls and grows through 20, 40,
80 and 160 ms. An append reply without a deferral clears the cooldown. Empty
matching-prefix heartbeats run independently and still need authorization for
the position they acknowledge. Snapshot transfers check admission before
upload and again after validating the received image. A deferred finish
discards the staged file. The sender waits 160 ms before asking Raft to retry.

### Replicated control operations

Supply `ReplicationOptions::bootstrap_ca` and `bootstrap_control_endpoints`
when creating the first managed voter. Control service endpoints are separate
from the replication addresses in `Peer`. Keep the same bootstrap inputs
when resuming a creation interrupted before the first membership commit.
An installation without a bootstrap CA can use the plain membership API.

Authorize the operator at the daemon before calling
`prepare_membership(MembershipIntent { operation_id, expected_revision, change })`.
This commits one outstanding intent and returns its log position. Call
`apply_membership(operation_id, expected_revision)` to stage a learner,
remove a learner, or transition the voter set. For an interrupted voter
transition, find the intent and committed joint revision in `view().pending`
and retry with that revision. Only the exact intent
can finish that joint configuration. The final applied membership, public
CA removal, control endpoints, receipt and applied position commit together
at full durability. Use the same operation ID on retries. The store retains
the latest 128 completed membership receipts. Before joint membership, an authorized caller can withdraw an unfinished
intent with `withdraw_membership(operation_id, intent_position)`. The store
commits a withdrawal receipt and frees the slot. After joint membership,
retry with its revision. The joint step authorizes finalization, so the
membership-policy hook cannot veto it.

A transition names the disposition of every departing voter. A retained
learner can keep its CA or remain in the roster without TLS authority.
Promotion checks the learner's applied position against the same tail
used for admission. Retained voters and an old-set majority must have applied the learner's
admission before promotion. An unavailable departing voter can be skipped
when the informed old majority is already present. If promotion cannot
assemble it, remove unpromoted learners, shrink the voter set with an
old-set quorum, then add and promote the learners again. Before removing voters, resolve any retained
learners by promoting or removing them. The store reports `StaleLearner`
rather than rotating away their known leaders. A single transition cannot
both promote new voters and retain a departing voter as a trusted learner.

Provision the same versioned `MembershipDomainEffect` on each daemon. Its
`eligible_learner` predicate receives the exact node row, peer, CA and
proposed leaf SPKI. It must decide deterministically from those inputs.
The store checks it while applying the intent and before submitting the
membership entry to Raft. Promotions check the newly added voters.
Ordinary commands execute in a savepoint. They cannot invalidate the
eligibility of a pending admission or remove the role or CA of a voter
or trusted learner. Every Raft member keeps its domain incarnation and
cannot be marked removed while it remains in the configuration. This
includes learners whose control role and CA have already been revoked.
These membership conflicts return `control_membership_required`. A write
that invalidates a pending candidate still returns `forbidden`.
Rejected commands roll back domain writes, receipts and
change records together on refusal. Membership removal can project the loss
of authority directly in the same transaction. The daemon supplies active
node, incarnation, role, CA and key checks, plus this projection.
The apply transaction invokes it when control authority leaves the bundle.
It receives the exact peer identity, log position and transactional domain
rows. Implement it as a deterministic projection with no network, clock
or authorization checks. Snapshot install restores its resulting rows.
An absent or mismatched implementation fails application of an entry that
requires it.

Managed control CAs use ECDSA P-256 for checkpoint signatures.
The final joint step reports `CheckpointRequired(position)` until the
current cluster holds a verified archive for every retained predecessor edge
through the joint checkpoint. The daemon obtains signatures with the
checkpoint’s required signer set and calls
`archive_trust_checkpoint(TrustCheckpointArchive { position, signatures })`.
The store verifies the signer identities and bytes against exact evidence,
then replicates the archive before finalization. Reads of
`committed_trust_evidence` return the archived signatures with the evidence.
The daemon’s membership Archive action collects signatures and submits
the archive. Current replicas serve archived signatures from committed
evidence after an anchor’s signing voters have left. In a first sole-voter expansion, the
sole voter signs all missing stable edges and the joint checkpoint. Resume
the final step at the joint revision after archiving each blocker.

Use `MembershipChange::UpdateEndpoints` to commit replication, enrolment
and HTTP API addresses separately. An endpoint intent that changes the leaf
SPKI first admits the prospective key alongside the current key. Applying
that update makes the new pin primary only after every trusted replica
reports application of the overlap intent. A lagging member can still
authenticate the old certificate to catch up. The rotating daemon must
durably provision the new local key before switching. Enrolled TLS accepts
local replacement with the committed primary key, and peer verification
continues to accept the retiring key until `RetireLeafPin` commits. This
operation names the activating revision and checks that the target
transport serves the new key. Inactive keys report `LeafKeyInactive`. If a
replica will not return to apply the overlap, withdraw the staged update,
resolve that member through the membership policy, and prepare the key
change again. Provision each first leaf pin at bootstrap or learner admission.
An existing unpinned member cannot gain its first pin through an endpoint
update. The daemon submits `RetireLeafPin` after the overlap
requirements hold. The store applies the update as control metadata without changing
Openraft's immutable member data. `leader_barrier()` returns the quorum
boundary, producing leader and optional committed HTTP address. A local
leader can repair its endpoint while its address is absent. A forwarding
daemon needs a remote leader's address and handles its absence separately
from failure to establish a quorum.

Set `ReplicationOptions::membership_policy` to screen bootstrap, intent
preparation, withdrawal, and the initial local configuration proposal. It
runs on the proposing leader and also screens first-voter bootstrap. Inbound
appends, snapshot install and empty learner startup do not run the hook.
The default allows. The store also runs assigned-index gate admission before Raft accepts
each membership payload. A detached admission guard survives caller timeout
until durable append or engine rejection. Separate operation serialization
lets inbound traffic proceed during the wait for commitment.

`committed_trust_evidence(position)` returns evidence for an exact, locally
applied membership position. It includes the predecessor and resulting
configurations with voter sets and authenticated member identities, the
resulting public CA bundle, and the control endpoints. Keep `snapshot_frame_bytes` at 32 MiB for a
managed cluster. Its certificate and receipt history occupies one header
frame. Checkpoint signing bytes are the ASCII context
`canaveral/committed-control-checkpoint/1` and a NUL byte, followed by compact
UTF-8 JSON. Fields appear as `installationId`, `epoch`, `position` (index,
term, leader), `predecessor`, `voterSets`, `authorities`, `endpoints` and
`peers`, followed by `leafPins` when present and `finalDisposition` on
the joint step. UUID maps and voter sets use ascending order. The predecessor digest
is SHA-256 over those bytes with that predecessor set to JSON null. Use the predecessor
revision to link to an already trusted configuration. A verifier must check
distinct signers from the pinned authorities and the majority of each
constituent set in the anchor. A final step is the exception: the verified
joint step already authorized the exact target set. A target majority can
attest that projection. The final cannot introduce peers, keys or endpoint
changes, and only departing voters may lose their peer, CA or endpoints.
Beyond the retained chain, an operator needs to enrol from a separately
authenticated pin. The store does not sign
or distribute attestations. It retains the latest 16 membership evidence
records and the oldest record’s immediate predecessor material across
compaction and snapshot install. The window advances even if the oldest
checkpoint has no archived signatures. The bounded snapshot header also
retains the latest 128 receipts. A member whose anchor falls outside the
retained chain needs a separately authenticated pin. Missing or conflicting
positions return `EvidenceUnavailable`.

`view().progress` and `health().peer_progress` expose diagnostic matched and
applied positions, last authenticated contact age and promotion blockers.
Remote applied positions come from authenticated responses. Unobserved values
remain unknown. Promotion always queries the learner again.


### Enrolment contract

- Issue one key per node and incarnation. Never reissue an old incarnation.
- Assign a new incarnation on every wipe and enroll it as a learner.
- Issue short-lived, directly signed leaf certificates with both required
  identities. Membership and trust-bundle removal replace a revocation list.
- Keep each control node's CA private key on that node. Replicate the public
  CA certificates as a trust bundle.
- Remove a departed control node's CA in the same membership commit.
  Local certificate renewal uses the applied trust bundle.

Plain `TlsTransport::bind` is for unmanaged transport. It checks the
TLS trust chain and peer identity without binding each peer to its own CA.
Use `bind_enrolled` for managed membership. The store reconciles enrolled
transports on reopen, membership apply and snapshot install. Each authenticated leaf must chain to its own issuer and
match its enrolled public key. An admitted pending learner's CA permits
the TLS handshake and leaves Raft role checks in force. Observe the applied
bundle through `applied_trust()`. Provision an empty learner using
`pin_seed_issuers` with the admission configuration and CA bundle after the daemon has
verified the checkpoint chain. The voter pins are then bound to that
admission rather than inferred from the learner's empty domain state.

The lane uses a 100 ms heartbeat and checks for election after 500–849 ms
without contact. Dial attempts have a 750 ms timeout and reconnect backoff
of 60–960 ms plus up to 79 ms of seeded jitter. The normal call deadline is
5 seconds, further limited by Openraft for vote and append calls. A partial frame
has a 15-second deadline. Idle sessions send a keepalive every five seconds.
Snapshots have a 180-second deadline.

### Leader-proven internal commands

Enable durable admission and implement `ConsensusGate::requires_leader_proof`
with the same classification on every replica. Classified commands are
refused through ordinary local proposals and follower forwarding. Submit an
internal command only through `propose_leader_command`. Sample the expected
local identity, term and membership revision through `leader_command_authority`.
A queue driver must reset its monotonic baseline when this authority changes.
The sample alone conveys no quorum authority.

The adapter commits and applies an inert intent before submitting a
confirmation. OpenRaft compares the expected leader and exact durable log
tail at each append. The durable gate can inspect both phases. Every replica
matches confirmation to the exact pending intent, command bytes by decoded
equality, originating leader and term, and applied roster. Applying an intent
inherited from a deposed leader has no domain effect. A valid same-term
confirmation can itself be inherited. It witnesses that its originating leader
already observed the intent committed and applied. It gives the successor
no signing authority for the old term. The store admits up to eight local
leader commands, including the one running. Waiting calls take turns and
leave the queue if their caller is dropped. A full queue returns
`Unavailable`. Once running, the writer keeps the operation guard through
both phases even if its caller is dropped. A live caller awaits the
writer's completion, and each phase has its own commit response deadline.
A dropped call or timed-out commit may leave an intent or a committed result,
so retry with the consumer's original operation identity. The returning leader
rechecks its committed vote, term and effective revision after the confirmation
applies. A committed roster change or a new-term entry discards an outstanding intent. One bounded
pending intent survives compaction and snapshot transfer.

`ConsensusGate::apply_leader_command` runs on every replica applying a valid
confirmation. Its local gate writes share the FULL SQLite transaction with
the domain outcome and applied index. An error rolls back apply and stops
local Raft. The hook sees the domain outcome,
including a rejection or an exact replay, and the precise confirmation position.
Gate data is replica-local. Snapshot install does not replay this hook.
The renewal path persists its cutoff and verifies signing authority separately.

A confirmation rejected for a proof mismatch leaves the staged intent in
place for an exact retry in the same term and configuration. It returns
the generic domain `InvalidRequest` rejection. This receipt alone conveys
no signing authority.

Register clock ticks through `ConsensusGate::requires_single_voter`. This
class requires proof and one stable effective and committed voter
configuration. Submit with the permit's exact membership revision in
`LeaderCommandAuthority`. Both entries compare the engine tail associated
with that view against the durable tail and use it as an append
precondition. A new membership entry invalidates the permit.

A forwarded node actor must match the authenticated peer's UUID and
incarnation. Only a committed voter may relay for another node, with
explicit `allow_node_relay` authorization for that sender, actor and exact
command. Other forwarded actors require a committed voter. A session
verifier is replicated state, so it cannot establish that the sending
voter received a request from the client. A stronger scheme would need
leader-side proof of client possession that a replica cannot manufacture,
bound to the actual request. That belongs to the authentication layer.

### Assigned loss positions and historical pins

A durable gate can classify an internal command with `loss_subject`. For
each stamped intent and confirmation, `authorize_loss_append` receives
the exact entry and predecessor identities with the locally pinned
configuration, including learners. It runs in preflight and again in
the SQLite append transaction. Admission refuses a stale revision,
a changed roster, missing predecessor identity, pending membership, and
targets present in the Raft roster. Keep the same classification on every
replica, including when proposal generation is disabled. Before proposing
loss, pin the same stable revision on every replica, including learners.
An unpinned replica defers every loss entry.

Use `propose_leader_command` with local authority and a non-nil operation ID.
It establishes a locally applied current-term ReadIndex in the pinned roster.
Loss holds the operation
guards shared with renewal and membership through both phases. Each phase
uses the next index after the exact applied predecessor. The confirmation's
predecessor must be its applied intent. A verified snapshot boundary retains
the exact digest if the predecessor itself has been compacted. An origin-local durable authorization
binds both entry identities and advances the sampled clock watermark before
Raft dispatch. The append transaction checks those identities, clock origin
and cutoff revision again. A refusal before dispatch leaves the suffix
untouched. If the check changes after Raft accepts the append and before
SQLite flushes it, Openraft 0.10.2 treats the storage refusal as fatal. Restart
the replica and obtain a fresh barrier and full local wait.

Supply `authorize_timed_loss` to validate the full protected inventory and
wait from the later applicable local installation and grant anchors. Use a
suspend-counting clock that reports uncertainty and changes origin whenever
elapsed continuity is lost. Each replica persists its own cutoff and revision
with newly applied renewal authority. Startup, a failed quorum barrier or
observed clock uncertainty clears the local loss anchor. Snapshot install
charges a new cutoff from the receiver's clock. Supply deterministic
`validate_loss_target` for the
transactional host-only, placement and authority checks at append and apply.
The store applies the classified domain command through the usual transaction.

Openraft counts matches from distinct voters in the active replication
session. The transport binds a successful response to the authenticated
request's exact prefix. Deferral credits none of the refused suffix, and
independent empty probes can deliver the matching prefix's commit position.
A retry must pass the same admission and durable append. The store saves
Openraft's committed frontier before applying a loss confirmation.
`loss_commit_evidence` reports local leader attribution for an exact retained
confirmation, including a successor's committing term. An inherited
confirmation applies without rerunning the origin timer. If the committed
frontier contradicts the durable fixed roster recorded at admission, the
store stops Raft with a corrupt-storage error. Raft already committed the
entry, and a replica-local refusal at that point could diverge from peers.
`lookup_loss_outcome` uses a linearizable domain view and the daemon's
`ConsensusGate::lookup_loss_outcome` to reconcile an ambiguous receipt.
The domain must retain the immutable operation ID and payload with the
decision across snapshots. Proposal generation and record-only effects
belong to the daemon package.

`assigned_configuration` reads local evidence by exact entry identity.
Overwrites and compaction remove that evidence. Snapshot-only positions
have no local append evidence. The lookup supplies neither a commit
receipt nor a quorum proof.

Each voter stores a confirmation pin with the log before reporting
durable storage. `historical_loss_pins` reads unresolved local pins for an
index, including pins left by overwritten suffixes. A FULL SQLite apply
transaction resolves the actual committed slot, including conflicts.
A snapshot ending before every unresolved pin can install and preserves
the pins. A snapshot crossing a pin is refused until the slot can be
resolved by log apply or a future exact snapshot resolution proof is
available. Pins have no elapsed expiry.

Applying a loss intent holds compaction before the intent on every replica.
A leader can append a release only after verifying a durable match and
durable application through the last possible confirmation slot for every
voter in that pinned roster. Applies use FULL while the hold is active,
including on voters without a local pin. The leader reads per-voter matches
from its Raft replication session and separately requests each peer's durable
applied position over the authenticated transport. Progress replies carry
no term. The store binds release admission to the leader's term and
membership revision and checks both positions through the same retained
slot. Each replica applies the release before publishing an image that
crosses the hold. A newer intent outside the proven range keeps the hold in
place. If a replacement wins the slot, its committed apply resolves the old
pin. A successor can verify release again using its own term.

The current implementation uses a 256 MiB held log budget and warns at
192 MiB. Configure these through `ReplicationOptions::loss_retention` at
startup, with a positive warning threshold below the maximum. Health
reports the oldest retained slot, last resolving slot, entry count, encoded
log bytes, thresholds and voters whose durable progress lacks proof. A
follower can report only its own proof. Snapshot deferral emits a rate-limited
log message. Once the projected held span exceeds the budget, the leader
returns `StoreError::LossRetentionFull` before appending. The same refusal
reaches forwarded writers. Releases, the entry that can resolve the current
slot and Raft's own progress entries can still append. The limit covers
serialized log bytes, so leave disk headroom for SQLite pages, WAL and these
recovery entries. Fresh loss intents also stop at the 4,096-entry watermark.

Use `oldest_retained_loss_slot`, `oldest_historical_loss_pin` and
`historical_loss_pins(index)` to identify a blocked prefix or local pin.
A returning voter needs its original identity, database and durable history.
Restore connectivity and let the quorum replicate and apply through the
resolving slot. An operator restore needs an intact copy of that voter's
database and vote, log and local pin history consistent with the durable
matches already reported. A wiped voter or an older restore cannot claim
its previous progress. The hold has no timer. If every reachable copy of
the resolving log is lost, preserve the databases and escalate for epoch
replacement. Rebuilding as a learner requires a fresh identity and safe
retirement of the old voter authority. Epoch replacement and learner rebuild
inside a pinned epoch are outside this store interface. A future model could
allow snapshot-based pin retirement with proof of the committed result at
the exact position and digest.

The optional `ConsensusGate::apply_loss_command` callback runs before ordinary
domain apply in the FULL transaction for a new accepted confirmation. It
receives the original command, a domain transaction and `LossApplyEvidence`.
The evidence binds the operation, host incarnation, installation and epoch,
checked roster revision and exact intent and confirmation identities.
Application-specific observations such as the window belong to the unchanged
command. The callback can record the decision and return its outcome. Return
`None` with no writes to use ordinary domain apply. A callback rejection or
storage error rolls back its writes. Replay uses the existing outcome and
does not run the callback again. Store durable callback results in domain
rows to carry them through snapshots.

The required foundation job covers these loss mutations:
`probe-acks-loss`, `stale-retry`, `serialize-probe`, `ignore-grant-cutoff`,
`reuse-clock-origin`, `ignore-cutoff-revision`, and `follower-sign`.

### Signing renewals in a fixed epoch

Pin the same stable revision on every replica with `pin_renewal_roster`.
The first pin requires stable, equal effective and committed Raft membership,
the exact durably applied roster and no pending membership intent. A learner
that installed a snapshot before promotion can pin a later revision after
applying it. Snapshot rosters observed after the pin must agree with it.
The store preserves the full Raft membership and applied trust metadata.
Learners count towards roster equality. Local and authenticated inbound
membership entries are refused while pinned. A catch-up batch may repeat
an already-applied membership entry in its committed prefix. If a changed
effective suffix is nevertheless stored, the append transaction durably records
`RenewalMembershipChanged`. Truncation, restart and snapshot install
preserve the local refusal. The pin has no reset within its epoch.

Classify renewal commands in `ConsensusGate::is_renewal` and use the durable,
local-only leader-command path. Return the admission ledger's immutable
execution generation UUID from `renewal_execution_key`. Return that UUID
from `retired_renewal_execution_key` for the domain's retirement command.
Keep both classifications identical across replicas, including when
signing is disabled. The domain validates active admission on renewal.
`validate_renewal_signing` rechecks the applied request through the domain
reader before signing.

The store keeps one successful confirmation per active execution across
restart and snapshot install. A later successful renewal for that execution
replaces its prior confirmation. Successful retirement removes the receipt
and its local quorum attribution in the same apply transaction as the
domain changes. Other executions leave it intact. The store supports up to
`MAX_ACTIVE_RENEWAL_CONFIRMATIONS` (512) such records per epoch, at 16 KiB
per encoded record. At capacity a new key returns `ReceiptQuotaExceeded`
before the domain writes its grant. Unkeyed renewal commands use a separate
64-entry window.

`lookup_renewal_confirmation(term, command)` requires the full original
envelope and heartbeat stamp. A same-term retry reuses the exact retained
confirmation and outcome. Missing, superseded or retired confirmations are
refused. After a term change, submit a fresh proposal with the original
heartbeat stamp.

Before apply, OpenRaft 0.10.2 supplies the committed frontier. The originating
leader durably records its same-term quorum attribution for the exact
confirmation. Applied receipts travel in snapshots. Local attribution stays
on the originating replica and survives reopening and snapshot install for
retained positions. `sign_renewal` requires both the exact retained receipt
and its local attribution, obtains a fresh ReadIndex, and rechecks leadership,
roster, applied boundary and clock before calling the local signer with the
original command. The sample immediately before signing must advance past
both the sample before ReadIndex and the durable cutoff in the same origin.
An equal sample refuses signing and preserves the cutoff. Recovery accepts
nondecreasing samples. An inherited confirmation may apply and be found in
history. Signing requires a confirmation committed in the current term.

Supply a suspend-counting `renewal_clock` with a local origin identity.
The successful apply transaction persists the grant, its position and its
local cutoff together. Snapshot install conservatively charges a fresh
wait from the receiver's clock. A new boot origin needs a durably written
cutoff and a full wait in that origin. An absent sample or a same-boot sample
below the durable cutoff makes `renewal_cutoff` unavailable. A restart
preserves that cutoff until the clock catches up. The caller must enforce
the model's full wait from the returned cutoff.

`sign_renewal_with_check` gives the daemon a bounded local check after the
quorum read and confirmation validation. The store rechecks leadership,
membership, the committed frontier and clock continuity before calling the
synchronous signer.

The lane clock drives these timings and compaction retries. Openraft's
leader lease, last-quorum-acknowledged time and metrics use Tokio's monotonic
clock, which stops during suspend on the target platforms. They carry no
authority. Lease reads are forbidden. Leadership and membership decisions
use Raft state and reads use ReadIndex. The clock can be paused in tests. Raft startup and transfers never
acknowledge a log flush or apply before commit because startup log-hole
recovery can otherwise ask to purge beyond the durable snapshot.

The ignored release-mode test `measure_snapshot_storage` reproduces the
snapshot size, timings, concurrent write latency and compaction measurements.


## Hosted regression tests

The required Foundation job in `core.yaml` runs the store suite on
Ubuntu and macOS. It covers bounded seeded faults, history-loss recovery,
gates, membership, TLS processes, trust replacement, crash tests and the
authority lint. The same job runs the single-node daemon tests. The
scheduled `core-soak.yaml` workflow runs the long seeded schedule on Ubuntu
and macOS. The memory schedule counts only noise-driven faults and also
restarts seeded nodes. Two seeds in the required TLS suite kill a voter
at a parked append boundary and verify the receipt after recovery.
Windows is outside the Foundation
platform set and lacks the Unix process fixtures. The enrolled TLS tests
cover key overlap and retirement on live channels. Restart during rotation
with real enrolled TLS remains an acceptance gap. Hosted tests cover SIGKILL
and simulated loss of an apply checkpoint. Physical power cuts, hardware
fsync verification and stable disk-throughput measurements require a
controlled machine.
