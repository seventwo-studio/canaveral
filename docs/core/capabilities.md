# Target capabilities

A target publishes `Advertisement { version, operations, limits }`. Guests,
driver adapters and standard-protocol fallbacks use the same contract (D15).
The initial agent advertises Files, Commands and Terminal. An unadvertised
operation returns `capability_unsupported` before dispatch.

Version 1 uses `Request { version, operation, mutation?, arguments }` and a
reply of `{"status":"ok","value":…}` or `{"status":"error","value":"error_code"}`.
Operations are named `capability.operation` in lower snake case. Known
version 1 argument, result and channel records reject unrecognized fields.
Add fields with changed semantics in a new contract version and offer both
versions during negotiation. Advertisement extensions can be ignored.
Unknown operation names and enum values decode as `Unknown`. Unknown reply
statuses and error codes are peer failures on the channel, including errors in
stream aborts.

| Capability | Operation signatures |
| --- | --- |
| Files | `list(List) -> Page<FileInfo>`, `stat(Path) -> FileInfo`, `read(Read) -> ByteRange`, `write(Write) -> Written`, `upload(Upload) -> TransferPosition \| Empty`, `download(Download) -> DownloadReady \| ByteRange \| Empty`, `delete(Path) -> Empty`, `mkdir(Mkdir) -> Empty` |
| Terminal | `open(TerminalOpen) -> TerminalId`, `attach(TerminalRead) -> TerminalOutput`, `resize(TerminalResize) -> Empty`, `write(TerminalWrite) -> Written`, `reconnect(TerminalRead) -> TerminalOutput`, `close(TerminalId) -> Empty` |
| Commands | `run(Process) -> CommandId`, `inspect(Inspect) -> CommandStatus`, `cancel(CommandId) -> Empty` |
| Display | `open(DisplayOpen) -> ViewId`, `frames(DisplayFrames) -> Empty`, `close(ViewId) -> Empty` |
| Input | `pointer(Pointer) -> Empty`, `keys(Keys) -> Empty`, `text(Text) -> Empty`, `gestures(Gestures) -> Empty` |
| Accessibility | `tree(AccessibilityTree) -> Page<AccessibilityNode>`, `query(AccessibilityQuery) -> Page<AccessibilityNode>`, `act(AccessibilityAct) -> Empty` |
| Apps | `install(AppInstall) -> AppId`, `launch(AppId) -> Empty`, `terminate(AppId) -> Empty`, `list(AppList) -> Page<AppId>` |
| Network | `tunnel(NetworkTunnel) -> Empty`, `forward(NetworkForward) -> Empty` |
| Lifecycle | `start(Empty) -> Empty`, `stop(Empty) -> Empty`, `restart(Empty) -> Empty`, `snapshot(Snapshot) -> SnapshotId`, `restore(SnapshotId) -> Empty` |

| Stable error | Meaning |
| --- | --- |
| `capability_unsupported` | Operation or transfer step unavailable |
| `invalid_request`, `invalid_path` | Bad arguments or a disallowed path |
| `not_found`, `permission_denied` | Resource absent or operation refused by identity or OS policy |
| `conflict` | Destination exists, state changed, or mutation ID conflicts |
| `limit_exceeded`, `deadline_exceeded` | Admission or time budget exhausted |
| `integrity_mismatch` | Transfer length or digest differs from its manifest |
| `cursor_expired` | Cursor outside retention or belonging to a different directory |
| `cancelled`, `io` | Operation cancelled before dispatch or execution failed at the I/O boundary |
| `unknown` | Fallback for an unrecognized enum value |

## Files and processes

Lists sort by UTF-8 bytes and cap entries and encoded size. A cursor names the
last entry and its directory. Pagination observes the live directory.
`Page.skipped` counts names that had no wire representation across the scan.
Symlinks, special files and multiply-linked regular files appear as `other`
and are denied for reads and mutations. Colons and backslashes are legal
segment characters on Unix. A Windows target rejects them. Relative paths
are resolved from pinned directories. The supervisor provides a workspace
filesystem boundary for untrusted workloads and excludes access to mounts
and device creation. Linux uses `openat2` and procfs for exact-inode reads.
macOS walks directory handles with no-follow opens and verifies the leaf
type and identity. Writes, upload begin and mkdir accept permission bits
up to octal 0777. Directory creation respects the process umask.

Uploads support begin, chunk, status, finish and abort. Finish verifies
the supplied length and SHA-256 from the staged descriptor after the last
chunk and publishes its inode via the pinned parent. Linux uses anonymous
`O_TMPFILE` staging and requires a workspace filesystem supporting it.
The Linux agent executable sets `PR_SET_DUMPABLE=0` before opening private
descriptors, including unlinked download snapshots. Embedders should call
`protect_process` themselves. macOS uses named upload staging with inode
checks and unlinks download staging before copying. A same-UID process on
macOS can access named upload staging or race changes around the final check
and publication. A Linux replacement briefly acquires a staging name during
rename, and both platforms expose published files to whatever their final
access rules allow. Separate workload identity or additional supervisor
confinement is required when the workload must have no access at all.
Consumers verify downloaded bytes against the manifest before committing them.

`Process { program, args, env, cwd, stdin, timeout_ms }` runs an absolute
guest program with literal arguments and environment entries. The working
directory is relative to the pinned workspace. Commands feed bounded stdin
then close it. Terminal uses `terminal.write` for input. The supervisor starts
the process under the configured unprivileged user and group and supplies
filesystem and process containment. Wrapping a shell explicitly is allowed.
Process groups for commands are cancelled on disconnect. A retained terminal
can reconnect at a byte cursor within its detach window. Cleanup failures
become `failed` command status with a typed `failure` and do not close the channel.

On Linux, terminal cleanup also walks session members and signals checked
members by pidfd. A process that creates a new session, or forks outside the
cleanup snapshot, can survive until the supervisor reaps the workload. On
macOS the leader's group and the terminal's foreground group are stopped.
A separate background job-control group can survive until supervisor cleanup.

## Node to guest

```text
node                         private ordered stream                    guest
 Hello {versions, contract_versions, binding} -------------------------->
                           <--------------- Ready {version, binding, offer}
 Request {id, request} ------------------------------------------------->
                           <-------------------------------- Reply {id, reply}
 Cancel {id} ----------------------------------------------------------->
 StreamOpen {id, binding} ---------------------------------------------->
                           <--------------------------------- StreamReady {id}
 consumer ---------------------- StreamCredit {id, bytes} -------> producer
 producer ----------------------- StreamData {id, offset, data} --> consumer
 agent ------------ StreamEvent {id, event, notification} ---------> node
 node ------------------ StreamEventReject {id, event} -----------> agent
 producer ----------------------- StreamEnd {id} -----------------> consumer
 agent ---------------------- StreamWriteDrained {id} -----------------> node
 either ------------------------- StreamAbort {id, error} -------> peer
 peer ------------------------- StreamAborted {id} ---------------> either
 node --------------------------- Ping {nonce} -------------------> agent
                           <------------------------------------- Pong {nonce}
```

Frames carry a 4-byte big-endian JSON length followed by UTF-8 JSON.
`Binding {target, generation, session}` names the target and process
incarnation and one connection. Hello offers frame and contract versions
independently. Ready chooses a frame version and carries its contract
selection in `advertisement.version`. The selection must have been offered.
A request's version must match that selection. The agent implements private
frame version 2 and capability contract version 1. Frame version 2 adds the
write completion acknowledgment for duplex streams. Call IDs and stream IDs
increase independently.

The node allocates every channel stream ID. For an outbound tunnel,
forwarded-port subscription or display subscription it puts its chosen ID
in the capability request. A successful reply approves the exact binding.
The node opens that ID with the originating request ID and port or view
parameters. A pending or approved-but-unopened reservation blocks every
higher stream ID. With defaults, an unanswered request can delay such an
open for up to 35 seconds, including cancellation grace. The node capability
API should open approved reservations promptly, cancel abandoned reservations
and bound concurrent reservations. It can leave unused lower IDs for urgent
opens while a higher reservation waits. An approved reservation stays held
until opened or cancelled. Files and Terminal streams
attach to capability transfer and terminal handles respectively. Those
handles and display frame sequences are separate from channel IDs.

| Operation | Typed stream use | Progress policy |
| --- | --- | --- |
| Files upload and download | Optional transfer binding identifies the scoped transfer and producer. RPC chunking also works. | Upload waits up to 10 seconds for send credit. Download waits up to 30 seconds for data when receive credit is outstanding. |
| Terminal attach and reconnect | Terminal binding names the scoped PTY session and byte cursor. | Output waits up to 30 seconds for data when receive credit is outstanding. |
| Network tunnel | Node-selected duplex stream binds to the request and its destination port. | Data in either direction refreshes a 15-minute idle timer. The 1-hour absolute lifetime stays fixed. Quiet credit windows and ordinary backpressure are permitted. |
| Network forward | Node-selected control stream binds to the request and its listening port. Each accepted guest connection produces one event. | The control stream can stay quiet for its lifetime. Each accepted duplex connection follows the same idle and absolute policy as a tunnel. |
| Display frames | Node-selected control stream binds to the request, view, and starting frame cursor. Each frame produces a metadata event with length and digest. | The control stream can stay quiet for its lifetime. Each accepted frame waits up to 30 seconds for data when receive credit is outstanding. |
| Commands, Input, Accessibility, Apps, Lifecycle | These operations use calls, results, or pages. Command output is read with inspect. | Stream timers do not apply. |

A control stream is a one-way lane for small, typed guest notifications.
Each event reserves 1 KiB of receiver credit and has a sequential ticket
number local to that control stream. The node accepts a ticket by opening a
fresh stream with its own ID and a binding to the control stream and ticket,
or releases it with `StreamEventReject`. Accepting a forwarded connection
opens a duplex stream. Accepting a display event opens a single-producer
stream checked against the event's manifest. The same ticket can be used
only once. The agent's notifications carry no channel ID for the new
stream, so frame sequences and guest values cannot advance the node's ID
allocator.

There can be at most 128 outstanding tickets per control stream and 1,024
per connection, shared with the receive credit for data streams. A peer
that sends an event beyond its granted credit violates the protocol and
the node closes the channel. The node refuses a local grant that exceeds
the available window.

Forwarded connections and their control streams share the default 16 live
stream slots with all other streams on the channel. This is the current
implementation limit, independent of the wire shape. This version has no
runtime setting for the slot count. Raising it requires raising
`MAX_STREAMS` on both endpoints and updating the Network advertisement
bounds, OpenAPI schema and hosted capacity conformance case. The byte and
ticket windows remain separate.

A duplex stream has independent credit, cursors, and half-closes for its two
directions. The connection reserves receive and send windows separately.
Credit stays charged until the application consumes or discards the bytes.
For a duplex Network stream, the agent sends `StreamWriteDrained` after
receiving the node’s `StreamEnd`, writing all its queued bytes into the local
TCP socket, and shutting down the socket’s write direction. The agent can
send its own `StreamEnd` before that acknowledgment. A write failure before
the acknowledgment aborts the stream with a typed error.
An abort closes both directions. The peer sends `StreamAborted` after
processing the abort. Data already in flight can use its existing credit
until that acknowledgement. The receiver discards it while aborting.

The node uses `NodeDriver` to validate peer frames and reply shapes and calls
`next` or `next_with` even during idle periods. A local refusal preserves
the connection, and `pending_capacity` reports available request slots.
An explicit Cancel during automatic cancellation grace is idempotent.
Request expiry sends Cancel. A reply is required by the end of cancellation
grace. Stream lifetime, credit starvation, and data starvation abort only
the affected stream and report a typed expiry to the caller. The agent
must confirm stream readiness or send an abort after an open, and must
acknowledge a received abort. Missing these required responses is a protocol
violation. Protocol violations and transport failures close the channel.

The node initiates Ping every 10 seconds, with one outstanding Ping at a
time. The agent replies with the matching Pong. After the handshake, either
side reports `Fault::Idle` after 30 seconds waiting for the first byte of
another frame. The node also reports `Fault::Idle` if a Pong is unanswered
for 30 seconds. Once the first byte arrives, the separate frame I/O deadline
applies. Heartbeats keep the channel alive without refreshing a duplex
stream's data-idle timer.

The agent reads and writes frames through separate bounded queues of 64
frames each. A full input queue that cannot accept the next frame within
one second closes the channel. The reader can observe EOF while the writer
is blocked. While an ordinary call is queued, the agent selects dispatch
after at most eight input frames. Under sustained input and ready ticks, a
request at the head of the queue dispatches within nine ticks, including
the tick before the agent reads the request.

Frames, advertised limits and file metadata are peer claims. A digest
proves consistency with a manifest. It cannot authenticate the contents of
the guest filesystem.

## Agent incarnation and defaults

The guest broker runs over an inherited private Unix socketpair endpoint.
The executable writes its fresh positive generation as eight big-endian
bytes, then accepts one connected Unix channel descriptor per byte `1`
sent with SCM_RIGHTS. The supervisor holds that endpoint until the agent
acknowledges adoption with byte `1`. The agent keeps ticking between channels and opens no
listener. Every private channel still binds its Hello to the selected target
and generation. The agent serializes channels and keeps transfer offsets,
terminal replay and bounded mutation receipts across connections. A new
broker process has a fresh generation and refuses a prior incarnation.
Stdio mode serves a single diagnostic connection. It sends its initial
incarnation on stdout before framed messages. In either mode, the node
discards the observed generation after process exit.

A later connection in the same generation can resume a transfer or terminal
by ID. The node capability API must enforce per-client ownership before
forwarding resource IDs or replay requests.

| Bound | Default |
| --- | --- |
| Frame, chunk, frame I/O deadline | 128 KiB, 32 KiB, 30 s |
| Offered versions per layer, pending calls, live streams | 8, 16, 16 |
| Credit per stream direction and per connection direction | 128 KiB, 1 MiB |
| Credit per control-stream notification | 1 KiB |
| Manifest-bearing stream, file, transfer | 64 MiB each |
| Request and cancellation grace | 30 s, 5 s |
| Stream readiness, abort acknowledgement and producer credit starvation | 10 s each |
| Data starvation with receive credit | 30 s |
| Ping interval and peer idle deadline | 10 s, 30 s |
| Transfer and display stream lifetime | 10 min each |
| Terminal and network stream lifetime | 1 h each |
| Duplex network inactivity | 15 min |
| List entries, bytes, examined names | 128, 32 KiB, 16,384 |
| Concurrent transfers, retained commands, terminals | 4 each |
| Command output per pipe, terminal replay | 128 KiB each |
| Command execution ceiling | 300 s |
| Transfer and terminal idle ceiling, absolute lifetime | 300 s, 1 h |
| Terminal detach, mutation receipts | 30 s, 128 |
| Paths, program and arguments | 4,096 path bytes, 255 per segment, 128 arguments, 16 KiB for program plus arguments |
| Process environment and stdin | 64 environment entries, 8 KiB total, 32 KiB stdin |

## Lease capability routes

The submitter can claim a lease key once admission assigns a lease ID. Use
the same account or project key that submitted the request. The key is a
random 32-byte secret encoded as unpadded base64url with the prefix
`cnv_lease_`. The state machine stores a SHA-256 verifier. The API returns
a freshly generated key in a `201` response and disables caching. A replay
after issuance returns `lease_key_already_issued`, including a replay of
the successful `Operation-Id`. A timed-out claim may have committed even
when the client closed its connection. The server cannot recover the raw
key from a committed claim.

Each handler pins the previous verifier digest at admission. It may make
up to three proposals while that digest stays the same. A changed digest
ends the handler with `lease_key_claim_raced` without another proposal.
On that error, wait for `Retry-After` and retry with the same ID. If this
returns `lease_key_already_issued` and you have no working key, the only
way to obtain one is to release the lease through the owner API and request
a new lease. A refusal recorded in a claim receipt keeps that outcome.
Fingerprint conflicts keep `operation_conflict`.

Set `Authorization: LeaseKey <key>` for every capability request and
WebSocket upgrade. Access starts when the environment is ready. The claim
binds the key to its organisation, project, request and lease ID. A new
lease always gets a new ID. The host also checks the assigned node
incarnation, fencing and tenant state. Release, expiry and the end of
preemption notice revoke access. Wrong scopes, wrong credentials and
ended leases return the same concealed `not_found` on new calls. If the
guest cannot find a file or handle, its contract `not_found` becomes
the HTTP problem `capability_not_found`. A call or socket that already
entered the host receives `capability_lease_ended` if its lease ends during
use. Project keys keep their existing management and inspection grants.

The prefix for these routes is
`/api/v1/organisations/{organisationId}/projects/{projectId}/ephemeral-requests/{requestId}/leases/{leaseId}`.

| Method and suffix | Use |
| --- | --- |
| `PUT /key` | Claim the key. Send an `Operation-Id` UUID. |
| `GET /capabilities` | Get `{ channel, advertisement }` and the selected `fileTransferRoute` when available. |
| `PUT /capabilities/{capabilityOperation}` | Invoke the named operation. Send `{ channel, request }` and receive the operation's JSON result or an RFC 9457 problem. Directory creation uses the `files.write` route and the `files.mkdir` request operation. |
| `GET /capability-stream` | Upgrade with the `canaveral.capability.v1` WebSocket subprotocol. |

Use the WebSocket for upload and download steps, command inspection, and
terminal attach, reconnect and write. Send one `{ channel, request }` text
frame at a time and wait for its result or problem frame. A result frame
has `type: result` and `value`. A refusal has `type: problem` and an
RFC 9457 `problem`. For uploads, resume at the offset returned by the
transfer status call. For downloads and terminal output, resume at the
last consumed byte. The channel stays open across API socket disconnects.
Terminal reconnect restores the replay cursor, and command output can be
inspected with independent stdout and stderr offsets. Only a text request
refreshes the socket idle deadline. The server observes disconnects while
calls are pending. A mutation dispatched before disconnect may still
complete and retain its reply in the agent.

| Close code | Client action after the problem frame |
| --- | --- |
| 4400 | Correct the invalid message or framing. |
| 4408 | Reconnect after socket inactivity. |
| 4410 | Stop using the ended or revoked credential. |
| 4412 | Rediscover the channel before sending new work. |
| 1013 | Retry with backoff after a clock or store failure. |

For a mutation, keep the same channel, ordered mutation number and request
arguments when retrying. On `capability_channel_lost`, obtain a fresh
advertisement before making new calls. The old channel's mutations may
have taken effect. The node refuses to forward retries from the old
channel to the new one. [OpenAPI route and schema definitions](../../api/openapi.yaml)

## Host sessions

The host opens one ordered connection lazily per lease generation via
`TargetConnector::connect(LeaseTarget)`. The connector reports the agent
incarnation along with the read and write halves. The host uses the
existing node driver for framing, liveness, request validation and
correlated replies. It closes the channel on lease revocation, daemon
shutdown, idle timeout or peer failure. Admission, dispatch and reply
delivery check live committed state. Sessions also follow committed change
notifications and check once per second for background state changes.
New and active sessions require observed progress of the committed clock
in the last five seconds. The observation bound covers time spent
suspended. A stalled driver fails closed. After a sampling gap, the clock
must advance between two fresh samples. A target assigned to the local node's
new incarnation returns `capability_unavailable` until the daemon uses
that incarnation. Capped requests receive `capability_busy` and
`Retry-After`.

| Host bound | Default |
| --- | --- |
| Agent sessions and capability WebSockets per daemon | 32 each |
| Agent sessions and capability WebSockets per organisation on a daemon | 16 each |
| Capability WebSockets per lease | 4 |
| Concurrent capability advertisement requests per lease | 2 |
| In-flight requests and queued calls per lease | 1 and 8 |
| Queued Network opens and stream commands per lease | 4 and 8 |
| Host-to-agent terminal reconnect streams per lease | 1 at a time |
| Request body, WebSocket message, and private protocol frame | 128 KiB each |
| Buffered WebSocket writes | 256 KiB per socket |
| Agent connection and handshake combined | 5 s |
| Idle host channel and idle WebSocket receive | 5 min each |
| WebSocket send | 5 s |

Before lease authority is established, HTTP admission is shared. The
listener defaults to 512 connections across the daemon and 64 per source
prefix. Header, body and request deadlines default to 10, 5 and 15 seconds.
An organisation using multiple prefixes can still contend for the shared
slots before the per-organisation capability caps apply.

The HTTP write timeout still applies to HTTP requests. Stream operation
frames are paced by replies. An upload chunk reaches the guest only when
the prior step has completed, and a download chunk requires an explicit
read with its offset and byte limit. The current PTY reconnect handshake
uses a private stream without granting data credit. Terminal output uses
the existing bounded cursor operations. Session open, close and refusals
are logged with identifiers and error codes where available.

`CapabilityHop` is the control-to-host interface. The in-process hop
carries the exact lease scope, assigned node incarnation, verifier and
channel ID along with each bounded operation. The host checks lease
authority independently. A future mesh hop must authenticate the sending
control node before accepting that envelope. The hop needs a request
identity, deadline and explicit cancellation, including cancellation when
the upstream client disappears. The host must correlate the final
outcome with that identity even when cancellation races dispatch. The
hop must enforce one-request/one-reply pacing and carry stream IDs, credit
and consumption acknowledgements for sustained data lanes. The in-process hop
uses one serialized request and open lane plus a separate bounded stream lane.
Each hop endpoint needs independent buffer limits and must retire its streams
when the connection is lost. Losing the hop ends the call as
`capability_channel_lost`. Replay across a new channel requires a new
client decision. The in-process hop returns `capability_remote` for a
target assigned elsewhere when a usable lease clock is available. The
current multi-voter clock restriction can refuse admission earlier.

### Provider bindings

The node connector supplies an ordered list of operation bindings for each
lease target. A binding selects the guest agent or a `HostCapabilityProvider`.
The connector can remove an operation even when a provider supports it.
The daemon exposes the operations supported by their selected providers and
reports the lowest shared limits among them. TCP stream bindings use the
guest's Network offer. Lifecycle comes from the supervisor's separate
Lifecycle binding. Operations without a bound provider return
`capability_unsupported`.

Host adapters provide an advertisement and implement typed calls. They
run behind the same lease checks, request queue and response validation
as agent calls. A channel with host operations shares one bounded set of
ordered mutation receipts across its providers. A replay of the same
mutation returns its receipt. A changed request using that number returns
`conflict`. Adapters enforce the per-operation limits they advertise.

The daemon's default connector refuses with `capability_unavailable`.
Hosted fixtures exercise the guest and host routes with child processes.
The real VM transport, power and framebuffer bindings, native mesh binding, agent-side
display, gestures, Accessibility, Apps, RDP fallback, clipboard
and audio remain to be built. Native VM acceptance is tracked separately
from the hosted fixtures.

## Managed file transfer routing

`fileTransferRoute` reports `managed_agent` when the assigned host is active
and enrolled, the supervisor identifies a private agent attachment for the
managed execution, and the current guest session advertises managed
staging and a bound upload or download operation. It reports `ssh` when an SSH upload or download
binding is selected as the compatibility provider. The field is absent
when neither applies. Existing upload and download requests keep their
current bindings and limits. A remote discovery returns the route and
channel with an empty public operation list until the bulk transport is
available. Once both private listeners are configured, discovery lists
the usable upload and download operations. A remote target without a
managed route keeps the existing `capability_remote` response.

`canaveral-capability/1` is an internal TLS ALPN. Each daemon uses its enrolled
certificate and private key. The control client connects to the supervisor's
private endpoint for the exact host incarnation. It checks the host
certificate against the current cluster trust bundle, enrolled key and
installation-bound certificate URI. The receiving host requires mTLS and
checks the sender's active control role, enrolled identity and current CA
trust. It reads committed state to validate the organisation, project,
request, lease key verifier, assigned host incarnation, readiness,
fencing and current deadline, including an earlier preemption notice.
The lease ID is the execution identity. Preparation also requires the
discovered channel and its still-current private agent generation. No
tenant-visible diagnostic distinguishes a foreign lease from a missing one.

One control connection carries a length-prefixed JSON open of at most
4 KiB, then independently readable heartbeat or cancellation frames and a
terminal reply. Discovery responds with route metadata. Preparation
validates upload or download against that same negotiated guest binding.
Connection loss or cancellation drops pending preparation; any future
publication with a lost result must still preserve an uncertain outcome.
While dispatch is pending, the host rechecks trust and lease authority on
change notifications and every second. Version 1 exchanges no file data.
The data protocol must use a separate admission pool and transport lane so
a blocked data writer cannot delay the control connection.

The data listener negotiates `canaveral-capability-data/2` for reusable
lanes and `canaveral-capability-data/1` for one operation per connection.
A grant on an already authenticated transfer carries an eight-byte
big-endian offset and a four-byte big-endian byte count. One chunk may
answer it, using the same header and carrying exactly the stated number
of payload bytes. The chunk offset must match the grant and its size
must be nonzero and within credit. The receiver checks the header before
allocating or reading the payload. EOF, timeout, malformed frames and
cancellation retire the connection. The transfer's owner supplies the
confirmed offset for a new connection and issues credit only after
consuming the preceding chunk.

The default data pool admits 32 streams with a 32 KiB maximum chunk and
one chunk of credit per stream. The operator can reduce either setting
through `DataLimits`. The framing allocates at most 32 KiB of payload
buffer per receiving stream and 1 MiB across the node at the defaults.
TLS, socket buffers and application buffers are separate. A sender
borrows its existing chunk and the framing makes no copy. The pool
rejects an additional stream immediately and uses none of the control
connection slots. Keep the listener mesh-private. An unauthenticated
connection can occupy one of the 32 slots for up to five seconds during
the TLS handshake.

The daemon supervisor binds the data ALPN to a second private listener
and supplies its address to the enrolled client. A version 2 connection
is bound to the same lease, guest generation, channel, direction and
transfer ID for every operation. It processes one operation at a time
and negotiates the smaller configured chunk size. A new lane can resume
the transfer at its confirmed offset after a connection loss. The host
closes an idle lane after 30 seconds. The client retires cached lanes
before that, and can evict an idle lane to retry admission once when a
connection to the same host is refused. It verifies the cached host
certificate against current trust before reuse.

A lane carries at most 128 KiB of encoded request or reply assembled in
credit-controlled chunks. At the defaults, the encoded message and one
receive chunk require at most 160 KiB per lane, or 5 MiB across 32 lanes,
excluding decoded application and TLS buffers. Version 1 exchanges and
ordinary version 2 operations have a 15-second deadline. Version 2
allows 120 seconds of guest work for upload Finish and download Open,
with a 135-second relay reply budget. The guest continues to process
heartbeats and cancellation frames during that work. Long operations
need a guest agent with the blocking worker. During Finish or Open,
other guest calls on that lease wait on the ordered queue. A large
Finish against a version 1 peer can time out and return
`capability_publish_uncertain`. A matching retry returns the
publication receipt for the original channel when evidence is available.

The host checks trust and committed lease authority before dispatch,
then rechecks both and the guest generation before responding. An
independent check runs every second and on change notifications even
while a lane waits for credit or a guest reply. Each such check fails
closed after five seconds. The host stops sending transfer data within
11 seconds once revocation is visible to an authoritative read. That
allows five seconds for a check already in flight, one polling interval
and five seconds for the next check. Bytes already sent can still
arrive. A transient authority read failure closes the data lane and
preserves the guest session. Confirmed authority loss revokes the guest
session and retires its staging. Clients use the existing
`canaveral.capability.v1` WebSocket and the advertised channel for every
managed transfer step.

A Linux or macOS guest supervisor opts in by supplying
`managed-stage-parent:PATH` at agent launch. The parent must be outside
and inaccessible to the workload filesystem view, on the same filesystem
as the workspace, and exclusive to this execution. Its owner must be the
agent’s effective user and it must disallow group and other writes. The
agent opens the mode-0700 `.canaveral-transfer-staging` directory without
following symlinks and locks it before sweeping. The file path policy
reserves that name. It sweeps only the contents
of that pinned private directory at startup and when the channel ends.
The existing path policy refuses mounts and cross-filesystem destinations.
If the publish rename or link reports a cross-device error, the upload
returns an invalid-path refusal. Managed staging requires a filesystem
that can publish atomically from the private stage. A supervisor must withhold the
managed attachment when it cannot supply this confinement.

The default managed ceiling is 64 MiB. The supervisor can set
`managed-transfer-bytes:BYTES` at guest launch, and the receiving host
applies its own `StagingLimits`. Both sides must be configured explicitly
to allow more than 64 MiB, up to 2 GiB. The guest advertises its limit
only after opening the private stage. Ordinary file reads and writes
keep their existing limits, and SSH keeps its 1 GiB transfer limit.
The managed guest verifies and syncs staged uploads and copies download
snapshots on a blocking worker. The live request alone can commit the
verified upload by rename or link. Disconnect or cancellation prevents a
worker result from starting publication, and a worker checks for
cancellation between reads. Tests hold file work in the real agent past
the previous 15-second relay deadline and copy a 128 MiB snapshot.
The 64 MiB default remains the tested setting for ordinary deployments.
Larger configured transfers still need native storage measurements in
both directions.

The host refuses immediately with `job_limit`, `target_limit` or
`node_limit` after authority verification when the corresponding admission
limit is full. The defaults are 2 outstanding requests per lease, 4 per
tenant-scoped target request, and 32 per receiving node. The supervisor
can override these through `capability_channel::AdmissionLimits`, in
nondecreasing order with a maximum below the 64-connection control pool.
Cancellation, revocation and heartbeat use the already admitted control
connection. They take no additional job slot. Keep the listener
mesh-private. An unauthenticated connection can occupy one of the 64
slots for the five-second TLS handshake deadline.

The host also counts retained transfer sessions against the same numeric
per-lease, per-target and per-node limits, with separate staging byte
budgets. The default `StagingLimits` reserve up to 64 MiB per transfer,
128 MiB per target request and 256 MiB per receiving node. Operators
can configure budgets up to 2 GiB per transfer, 4 GiB per target request
and 8 GiB per receiving node. Upload admission charges the manifest
length. Download admission reserves the entire
guest-advertised transfer ceiling until the guest reports the size of
its pinned snapshot. Configure the guest ceiling within the host's
staging limits. The guest owns the stage and the host keeps an in-memory
reservation while the execution and channel remain live, including
between data connections. A successful close or publish releases the
reservation. Each retained session rechecks its authority and generation
every second. On transfer expiry the guest removes only that transfer’s
stage, and the host releases the corresponding reservation. Loss of lease
authority or a change of guest generation closes the channel and releases
all its reservations. The agent discards the channel’s staging when that
private connection closes.

Upload abort and download close use an additive control message over
the existing control listener and need no data queue slot. Cancel returns
`capability_busy` if a step is in flight on that transfer. A publication
refused before guest dispatch remains eligible for retry. Once dispatch
may have reached the guest, a lost result returns
`capability_publish_uncertain` as a problem frame and leaves the socket
open while the public lease is live. A matching retry returns recorded
evidence without sending the publish again. The host keeps up to 128
terminal receipts per live lease, keyed by channel and guest generation.
A receipt survives guest channel loss. If the receipt has aged out, the
host returns uncertainty. Lease authority and generation are checked
before a receipt is returned.

TLS verifies the current CA bundle,
enrolled public key and node incarnation. The certificate fingerprint and
issuer recorded at activation under D34 are historical and are not pinned.
Pinning current issuer or fingerprint would require a durable renewal
record and is deferred.

The daemon supervisor starts one `LocalCapabilityHop` and passes it to
both the control router and receiving host service. They share the guest
session registry and its admission limits. The fixture uses two loopback
endpoints and independent authority views. The default CLI on this branch requires a host supervisor
with a private mesh listener, enrolled node credentials and an
authoritative lease reader before it can enable remote discovery.
Native assembly needs both mesh-private addresses keyed by enrolled host
incarnation, current enrolled leaf/key custody on both daemons, a shared
`LocalCapabilityHop` with the supervisor's generation-pinned private guest
attachment, and host-side linearizable lease and trust reads with a
progressing committed ephemeral clock and change notifications. The
existing replicated SQLite clock gate remains in force. No cluster
records or state format changes are needed for the protocol.

## Lifecycle

Start, stop and restart use the ordinary capability PUT route with empty
arguments and an `Operation-Id` UUID. Omit the ordered mutation number.
The node records the intent on the supervisor's private disk before
dispatch. The same ID and operation recover the original result, even
after daemon restart. A changed operation with the same ID returns
`operation_conflict`. Rediscover the capability channel before retrying
on a new connection. Snapshot and restore are reserved operations. The
owner has yet to decide what a restore replaces and returns.

A driver implements `LifecycleDriver` with a stable execution ID from the
lease supervisor, a power observation, an effect call and an observation
of a specified attempt. It must recheck the supplied `LifecycleAuthority`
at the effect boundary and prevent delayed work from starting an ended
lease. A definite observation carries the exact lease, execution and
operation ID. A definite refusal proves the attempt has no pending
effects. A missing or mismatched observation leaves the target on hold.
The node keeps observing a held attempt and never dispatches it again.
The effect deadline is 30 seconds.

The VM supervisor calls `LifecycleProvider::create` exactly once while
provisioning an execution, before exposing it for use. It calls
`LifecycleProvider::open` when reattaching to an existing execution.
Keep the version-2 ledger in the supervisor's private per-lease directory.
It holds up to 128 receipts in 128 KiB and can be removed after confirmed
lease destruction. The supervisor persists an independent sequence in the
execution record, reports it in `LifecycleStatus` and implements a durable
compare-and-set in `LifecycleDriver::record_sequence`. The daemon reserves
the next sequence there, writes the ledger, then confirms the sequence
before dispatch. Keep the sequence record separate from the ledger's
backup and restore lifecycle. Restoring both records to the same older,
matching checkpoint is undetectable by the daemon. The supervisor must
preserve the monotonic execution record across ledger restores.

A missing, invalid, rolled-back or partially checkpointed ledger places the
execution on hold. Lifecycle calls return `capability_unavailable` and
the node refuses guest admission. The provider reports a held checkpoint
through `LifecycleProvider::ledger_held` and logs the operator-visible
condition `lifecycle_ledger_held` when reattachment enters the hold. The
supervisor must retain that binding
even if the ledger or its directory becomes unreadable. Hold the execution
for recorded operator recovery, which requires independent proof of the
last power effect and restoration of the matching execution record and
ledger. This API has no operator recovery route.

The host drops the old agent channel before a new power effect. Pending
calls, attached terminal sockets and Network streams end with
`capability_channel_lost`. A successful restart presents a new positive
agent incarnation. The node only admits guest work after that agent
attests through the private handshake. An ended lease or a preemption
notice blocks new effects. Stop retains the lease and its capacity
reservation. The ordinary lease teardown still owns destruction and
releases capacity.

**Agent generation drift.** When the supervisor reports a different agent
generation for the same execution outside Lifecycle, the next guest call
on the old channel receives `capability_channel_lost`. On rediscovery the
guest operations are absent and calls to them return
`capability_unsupported`. A successful Lifecycle power operation establishes
a new observed baseline, and a running agent must attest before guest
operations return.

**Execution replacement.** A supervisor execution ID that differs from the
ledger also closes the old guest channel on its next guest call. Lifecycle
returns `capability_unavailable` for that lease. Release the lease and
request a new one to get a new execution, or hold the existing execution for
recorded operator recovery.

An unknown host-provider reply ends the capability channel and returns
`capability_channel_lost`. Rediscovery issues a fresh channel. Resolve the
uncertain effect before submitting a replacement mutation.

## Network

A lease holder uses `network.tunnel` to dial a TCP port in the guest and
`network.forward` to listen for guest TCP connections. Both operations pin
the endpoint to the literal IPv4 address `127.0.0.1`. The client supplies
only a nonzero port. Other loopback addresses, IPv6, hostnames, and
destination rewrites are outside the contract. The holder can reach any
TCP service listening on that guest address, and processes in the guest
can reach a forwarded listener there. Workload ingress, UDP, and the mesh
hop to another node are outside this implementation.

The guest advertises an IPv4 loopback endpoint, four listeners, and up to
16 streams per channel. A listener and each accepted connection occupy
separate slots in the shared channel stream limit. The node-to-agent
channel uses 32 KiB of credit per direction. Bytes replenish credit after
consumption, and a stalled TCP peer stops its own stream as its window
fills. The agent gives a dial up to five seconds to connect. Each listener
can hold one offered socket for up to ten seconds. Expiry closes the
pending socket and the node retires its ticket.
Duplex sockets expire after 15 minutes without byte activity,
and both listeners and sockets have an absolute one-hour lifetime.
Closing a listener invalidates its tickets immediately. The node waits for
the agent to close the listener and its pending and accepted sockets before
acknowledging a requested close.

The host checks for release, expiry, preemption, organisation disablement
and target incarnation change on committed notifications and polls once
per second. An authorization check has a five-second deadline. If a
check is already in flight and saw the prior state, that check can take
five seconds too, for a bound of 11 seconds from a committed change to
channel closure. A live lease fails the clock check once the last
observed progress is five seconds old. With no further clock advance,
the same detection bound starts when that observation becomes stale.

The host drops the channel as soon as a check fails. On transport EOF the
agent discards its TCP sockets on the next reader poll, independently of
outbound frame backpressure. If the input queue is also saturated, its
one-second enqueue deadline closes the channel. A silent transport failure
takes up to the existing 30-second peer-idle or frame-read deadline to
detect. These bounds assume the host and agent runtimes are scheduled.

Use the authenticated lease `capability-stream` route with WebSocket
subprotocol `canaveral.network.v1`. The first text frame specifies the
current channel and an operation with its port, or `accept` with an opaque
ticket received from a listener. Wait for the `open` event. A listener can
reject a ticket instead of accepting it. Each accepted connection uses its
own WebSocket and counts toward the four sockets per lease shared with
other capability streams. A ticket can be used once on its original lease
and channel. Write binary frames only within the send credit announced in
`credit` events. Send `half_close` to end the write direction and continue
reading until the peer ends its direction. A clean close sends a `close`
event after both directions finish and queued bytes have been written to
the local TCP and WebSocket connections. The peer application consumes
those bytes independently. A `close` command on a duplex data socket
cancels the stream. An abnormal end sends a typed problem followed by a
WebSocket close frame. Network uses neither Operation-Id nor replay. After channel loss,
rediscover the channel before explicitly opening a new stream.

## Display and Input

The supervisor binds an `RfbProvider` to an assigned lease target with a
usable `RfbEndpoint`. The bound operations are advertised alongside any
guest or other host providers. The Apple driver has no such endpoint and
does not advertise these operations. Gestures return
`capability_unsupported`.

`display.open` opens one view per target and accepts a maximum width and
height up to 1280 × 1024. The client calls `display.frames` on the lease's
`capability-stream` route with WebSocket subprotocol `canaveral.display.v1`.
Send the current channel, view ID, a nonzero control identity and the last
completed frame sequence as the cursor. Use zero for a fresh view. After
`open`, grant exactly 4,194,304 bytes with a `credit` control to receive at
most one frame. Each grant is spent on that frame. Wait for it to complete
before sending another grant.

The stream sends a `frame` descriptor followed by binary chunks of at most
32 KiB and a `frame_end` event with the same sequence. A descriptor names
`image/png`, the current dimensions, and the length and SHA-256 digest of
one complete lossless RGB24 PNG. Verify the manifest and wait for
`frame_end` before presenting the image. A `resize` precedes the first
frame with changed dimensions. A reconnect on the same view receives the
latest frame newer than its cursor. Skipped sequences are normal. Send
`close` to detach, or invoke `display.close` to release the view.

The node sends up to four frames a second, each up to 4 MiB. It waits for
a grant before requesting and encoding a new frame. The first request
and the request after a resize ask for the full surface. Later requests
are incremental. A desktop that stays unchanged can leave a grant pending
without expiring the view. With no grant, there is no new framebuffer
read or encode work. Input-only sessions make no framebuffer requests.
The adapter keeps a decoded surface, the newest image, a snapshot held
by the viewer, and at most one image under construction. A WebSocket
waiting for its next grant closes after five minutes.

Lease revocation interrupts frame delivery and prevents an incomplete
image from being committed. A Lifecycle restart ends the old view with
`capability_channel_lost`. Rediscover the channel and open a view on the
replacement execution. A resize beyond the negotiated dimensions ends the
view with `display_size_exceeded`. A malformed update or stalled rectangle
ends it with `capability_channel_lost`. After a display endpoint failure,
open a fresh view. The next Display or Input call reconnects the endpoint.

Input uses the ordinary lease capability PUT route and ordered mutation
numbers. Pointer positions are framebuffer pixels. Button bits 0–2 are
left, middle and right. Bits 3–6 request up, down, left and right scroll
pulses. Each pulse sends a press and release while preserving held buttons.
Keys use DOM physical code identifiers for letters, digits, punctuation,
modifiers, navigation and F1–F12. Unmapped codes are refused. Each call
allows up to 32 key codes. Text accepts up to 64 printable ASCII characters
(U+0020 through U+007E) on a US keyboard layout with Caps Lock off. It
synthesizes Shift for upper case and shifted punctuation, releases modifiers
that would change the text and restores their prior held state. A lease
target allows 128 RFB input events per one-second window, including scroll
pulses and modifier changes. The node rechecks live lease access for every
call. It holds no detached input queue. Viewer detach, view close, endpoint
failure, lease revocation and Lifecycle restart release the keys and buttons
held by the connection. The release attempt has a 500 ms deadline. A peer
that has already closed its socket cannot accept that cleanup.

The adapter speaks RFB 3.8, chooses SecurityType None and selects 32-bit
little-endian pixels with 24-bit RGB color and shifts 16, 8 and 0. It
decodes Raw and CopyRect plus the DesktopSize pseudo-encoding. Frame and
rectangle dimensions, source and destination geometry, pixel layout,
encoding, name length and rectangle count are checked before using them.
The parser caps the desktop name at 4 KiB, an update at 256 rectangles
and the combined rectangle area at one surface. The adapter discards Bell and
ServerCutText and allows up to 64 notification messages and 64 KiB per
clipboard message while waiting for an update. The handshake and writes
have three-second deadlines. Once an update or clipboard body starts it
must finish within three seconds.
SecurityType None is allowed on the supervisor's private Unix socket.
The adapter treats the RFB server as hostile even over that socket.

For QEMU the VM supervisor creates a mode-0700 directory owned by the node
user, with a fresh socket name for each execution. Launch QEMU with
`-vnc unix:/absolute/private/path` and no TCP VNC listener. The supervisor
sets the socket to mode 0600 before passing it to `RfbSocket::connect`.
The constructor checks the parent, socket type, owner, mode and connected
peer UID. The supervisor retains the same per-lease provider across
channel rediscovery and supplies the replacement execution's path after
Lifecycle restart. Remove the old path only after the old execution has
ended. The SDK and dashboard must adopt the authenticated subprotocol,
frame credit and manifest check, and input mappings above.

## SSH fallback

A supervisor can bind the node's SSH adapter to a lease execution running a
standard SSH service. The API continues to use the ordinary lease capability
routes and ordered mutation numbers. The client receives neither an SSH
credential nor an address it can dial. An SSH binding can coexist with
Display and Input over RFB and with the Lifecycle provider.

| Capability | Operations supplied |
| --- | --- |
| Commands | Run, inspect stdout and stderr by byte cursor, cancel by requesting KILL and waiting for an exit report |
| Terminal | Open an SSH PTY, read or write it, request a resize, reconnect to the same live PTY, and close |
| Files | List, stat, read, write, upload, download, and delete over SFTP v3 when the supervisor supplies a confined workspace |
| Other operations | Return `capability_unsupported`, including Files mkdir and all forwarding |

The supervisor binds an `SshBinding` and implements `SshEndpoint::connect`
on the lease's private attachment. The endpoint must fence the binding's
execution ID before returning a stream. The binding supplies the destination,
account and credential reference. Supply a new binding and execution ID
after a restart that replaces the SSH endpoint.

Credentials are Ed25519 keys. For injection the node creates an `SshKey`
and retains its private half in memory. The supervisor receives the public
half for first boot. For a supplied key the supervisor binds an
`SshProjectSecret`, and the node checks that its project matches the lease
before invoking `SshSecretResolver`. The resolver reads and decodes the
secret from the project store. Credential material is excluded from capability
receipts, events, problems and logs. Actual secret storage and first-boot
injection belong to their respective packages.

The driver can supply the expected Ed25519 host key from a trusted image
manifest or supervisor observation. That key is checked during key exchange,
before user authentication. Otherwise the first authenticated connection
establishes a trust-on-first-use pin. Before that connection the node knows
the lease attachment and execution identity, and has no independent proof of
the server's host key. Later connections compare the host key to the
execution-scoped SHA-256 pin in the supervisor's private directory. A change
returns `ssh_host_key_changed` before authentication. Keep the pin with the
execution record through daemon restarts.

The node uses `russh` with the workspace's `ring` backend and `russh-sftp`.
The client requires strict key exchange and offers Curve25519, Ed25519,
AES-GCM, and no compression. The library exposes the server key only during
the initial exchange, so any key re-exchange retires the transport. The node
never rekeys on elapsed time. It keeps the AES-GCM limit of 1 GiB in each
direction, and reaching it retires the transport as a server-initiated
rekey does. SSH is the compatibility route and keeps this limit. Only the
job on that transport is affected; the next job opens a fresh transport
that authenticates against the existing pin. A command or terminal running
when its transport retires has no exit report and becomes unknown, and a
command's pending record holds new commands for the rest of that
execution. A file call in flight fails with `capability_channel_lost`, and
the next file call opens a new transport. Each such retirement logs the
operator warning `ssh_transport_retired_at_rekey` with the lease and
execution IDs. A job that moves more than 1 GiB in one direction should
expect it. Larger transfers need a separate transport route without this
rekey limit, which is not built yet. SSH messages
advertise a 32 KiB maximum channel packet and window, with a four-message
channel queue. The library bounds identification lines at 255 bytes and
accepts at most 20 preceding lines. It rejects transport packet lengths above
256 KiB plus 33 bytes of framing and padding before allocation. SFTP permits
one outstanding request, 64 KiB packets and handles up to 256 bytes.

The node never requests agent forwarding, X11, port forwarding or a remote
listener. It refuses every channel the server opens toward it, whether
session, agent, X11, direct or forwarded TCP/IP, or direct or forwarded Unix
socket, as administratively prohibited before a channel exists. The library
refuses unknown channel types. A refusal leaves the transport and its
running commands intact.

Each command, terminal and file session opens its own SSH transport. The
node attaches through the endpoint, checks the host key against the pin,
resolves the credential and authenticates for every job, and closes the
transport when the job ends: on exit, an acknowledged cancel, its deadline,
eviction, the end of its capability channel, or a failure of the task that
reads it. A command whose output nobody reads pauses only its own transport,
so other jobs on the same target keep running. The cost is one attachment,
key exchange and authentication per job, and a project secret is resolved
for each one. Handshakes on one target run one at a time, so a slow
handshake delays other calls on that target but not on others. A failed
handshake fails only the job that needed it. A target holds at most five
transports: two commands, two terminals and one file session. A node holds
at most 64 across all targets, or the bound it passes to every provider in
`SshTransports::new`. A job over either bound is refused at once with
`limit_exceeded` and the operator warning `ssh_transport_limit_reached`,
which names the bound, `target` or `node`, with the lease and execution
IDs. Nothing queues. A closed file session transport is replaced on the
next file call.

Secret resolution, attachment, identification and key exchange, authentication,
channel and session requests, and each SFTP request have five-second phase
deadlines. The node probes each SSH transport with one ping at a time: ten seconds
after the last answer it sends a ping, and when no answer arrives within
twenty seconds it closes the transport, so probes never queue behind a
server that keeps sending but never answers. The inactivity timeout is five
minutes. The node rechecks
the lease before dispatch and drops every transport on lease end,
revocation or Lifecycle transition. The SSH service and the supervisor remain responsible
for reaping remote processes that survive a channel close.

Commands and Terminal require a POSIX login shell and pass literal arguments.
The adapter quotes the arguments and supplies only `TERM`, `LANG`, `LC_ALL`,
and `LC_CTYPE` from the caller's environment. There are two command and two
PTY slots. Stdout, stderr and PTY replay are bounded to 128 KiB each.
A full command buffer pauses reads on that command's own transport until
inspect advances its cursor.
Finished jobs retain their slot until both output cursors acknowledge their
bytes. Cancellation preserves buffered output and can discard further
remote output to read a pending exit report. Its reply requires an SSH exit
status or signal. An already received report survives a missing close
packet. A close or deadline without an exit report yields an unknown outcome.
A cancel acknowledged by a termination signal reports `cancelled` at once,
discards output that arrives later and closes the command's channel and
transport. A cancel that finds an exit status
returns at once, but the command stays running until its channel closes,
because SSH can deliver output after the exit status. Evicting or dropping
a command closes its channel and transport.

The SSH adapter runs the shared contract checks the agent runs for
unsupported operations, processes, files, output backpressure and process
timeouts, against the scripted server and, where the runner has OpenSSH,
the processes checks against a real `sshd`. Its exceptions are protocol
limits. A command that reaches its timeout reports `unknown` rather than
`timed_out`, because the server gives no proof the process ended. Files
mkdir returns `capability_unsupported`. Commands and terminals do not
survive a daemon restart, so the agent's restart reattachment checks do not
apply. The hard-link and special-file checks do not apply because SFTP v3
cannot prove a link count; Files requires a confined workspace instead.

Both terminal read operations require the same live capability channel and
expire after 30 seconds without cursor progress. Repeating an acknowledged
cursor, including on another socket, does not extend the deadline.
Commands use scoped mutation receipts. Before exec the node records a
durable execution-scoped pending attempt. An explicit exec rejection or an
exit report clears that attempt. Lost evidence, daemon restart or a
cancelled operation leaves the pending record and holds new commands on that
execution. A supervisor must preserve the state directory for the lifetime
of the execution and confirm exclusion before assigning a new execution ID.
Each provider holds a shared lock on its execution's state. At execution
end, after fencing, the execution supervisor reads the unresolved command
mutations and publication records with `SshProvider::unresolved_execution`,
which changes nothing, and surfaces each as a named condition. Once those
outcomes are recorded durably, it calls `SshProvider::remove_execution`.
Removal takes the lock exclusively, refuses with `WouldBlock` while a
provider is still bound, and deletes the pin, pending records and lock.
Removal lifts the execution's holds, so its ID is never bound again.
Leaving removal uncalled is safe: the records stay and keep holding that
execution.

The node validates relative SFTP paths, checks every component with `lstat`,
and rejects visible symlinks and special files for reads and mutations. SFTP
v3 cannot pin remote directory handles across path requests or prove a file
has one hard link. Bind Files only for a supervisor-confined workspace
whose account and filesystem prevent those alias and race escapes.
Listing scans at most 1,024 entries. Two transfers can hold up to 4 MiB each.
Uploads are staged and verified in the node, written to an exclusive sibling in
the target, checked over the remote handle, and renamed into place. Replacement
requires `posix-rename@openssh.com`. Atomic publication and confirmed
completion are separate. Before rename the node records the destination,
staging name, manifest and mutation in private execution state. An
unconfirmed reply holds new file mutations on that execution, including
after provider reattachment. The supervisor must reconcile that record at
the execution boundary. Abandoning a provider call retires its transport so
a cancelled SFTP request cannot leave active handles on a reused connection.
Downloads advertise a manifest for the
bounded copy held by the node. Applications that edit the remote file in place
must coordinate with the reader if they require a point-in-time copy. Staged
remote names left by a severed connection belong to supervisor cleanup of that
workspace.

The SDK and dashboard use the existing capability advertisements, WebSocket
requests and cursor handling. They must handle an SSH host-key refusal and
rediscover capabilities after channel loss. The fixtures cover POSIX
behavior. Windows OpenSSH path and process behavior is outside this adapter's
verified scope.
