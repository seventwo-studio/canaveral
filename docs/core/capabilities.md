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
A request's version must match that selection. The initial agent implements
v1. Call IDs and stream IDs increase independently.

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
`MAX_STREAMS` on both endpoints and updating the hosted capacity conformance
case. The byte and ticket windows remain separate.

A duplex stream has independent credit, cursors, and half-closes for its two
directions. The connection reserves receive and send windows separately.
Credit stays charged until the application consumes or discards the bytes.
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

The hosted suites exercise hostile byte streams and ordinary subprocesses.
Hardware acceptance remains a separate trial. API forwarding through the
node, lease-key authorization, the remaining six capability implementations,
host-side adapters, SSH and VNC/RDP fallbacks are outside this package.
