# Target capabilities

A target publishes `Advertisement { version, operations, limits }`. Guests,
driver adapters and standard-protocol fallbacks use the same contract (D15).
Version 1 defines 38 operations across nine capabilities: the operations the
[architecture](../architecture.md#reaching-into-a-target) names, plus
`files.mkdir`. The initial agent advertises the 17 Files, Commands and
Terminal operations on Linux and macOS and none on Windows. An unadvertised
operation returns `capability_unsupported` before dispatch.

Version 1 uses `Request { version, operation, mutation?, arguments }` and a
reply of `{"status":"ok","value":…}` or `{"status":"error","value":"error_code"}`.
Operations are named `capability.operation` in lower snake case. Known
version 1 argument, result and channel records reject unrecognized fields.
Add fields with changed semantics in a new contract version. Each end offers
and accepts only versions it implements (`ContractVersion::IMPLEMENTED`), and
argument and reply validation is selected by the negotiated version through
one exhaustive match, so a new version forces a decision at each rule.
Advertisement extensions can be ignored.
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
Symlinks, special files and multiply-linked regular files appear as `other`.
Reads refuse them. Delete and replacement refuse them when the call checks
the leaf; that check holds at the time of the call, as
[type checks on the leaf](#type-checks-on-the-leaf) states. Colons and backslashes are legal
segment characters on Unix. A Windows target rejects them. Paths never
contain `.` or `..` segments or names starting with `.canaveral-`, which
the agent reserves for staging. Writes, upload begin and mkdir accept
permission bits up to octal 0777. Directory creation respects the process
umask.

### Workspace boundary

The boundary rests on one precondition: the workspace root is the root of
its own mount, nothing else mounts anything inside the workspace, and no
other party reaches the workspace's directories through another mount,
such as the source directory of a bind mount. A rename cannot cross a
mount, so under the precondition no directory can be moved out of the
workspace.

The agent checks the first part at startup, and only a positive answer
from the kernel counts. Nothing is inferred from the root's `..` or its
device: a `chroot` directory on an ordinary mount has a `..` that resolves
to itself. `Agent::new` and the executable refuse a root the kernel reports
is not a mount root with `StartError::WorkspaceNotMountRoot`, and a root
the kernel gives no answer for with `StartError::WorkspaceMountUnverified`.
Either way they serve no capability.

| Platform | Startup check | Refused as unverified | Left to the supervisor |
| --- | --- | --- | --- |
| Linux | `statx` on the root descriptor reports `STATX_ATTR_MOUNT_ROOT` as supported in `stx_attributes_mask` and set in `stx_attributes`. This recognizes a bind mount of a directory on the same filesystem. | A kernel before 5.8 (the attribute is not in the mask), a sandbox that filters `statx`, and every `statx` error. | Nothing else mounts inside the workspace, and the same directories are not reachable by another party through another mount. |
| macOS | `fgetattrlist` on the root descriptor returns `ATTR_DIR_MOUNTSTATUS` (confirmed through `ATTR_CMN_RETURNED_ATTRS`) with `DIR_MNTSTATUS_MNTPOINT`, which the kernel sets when a file system is mounted on the directory. It is set for `/`, `/dev` and `/System/Volumes/Data`, and clear for a firmlink such as `/Users` and for an ordinary directory. | A status the kernel does not return, and every error. | Nothing else mounts inside the workspace (resolution also refuses to cross a device, below), and the volume is not reachable by another party through another path. |
| Windows | None. The agent advertises no Files operations. | Not applicable. | Not applicable. |

Tests of the agent crate serve temporary directories that are not mount
roots through `Agent::with_unverified_workspace`, and run a process through
the separate `canaveral-agent-unverified-test` binary built on it. Both
exist only with the `unverified-workspace` feature, which the crate enables
solely through its own dev-dependency, and the crate fails to compile with
that feature unless debug assertions are on. The helper is test-only and is
never installed or packaged. The shipped `canaveral-agent` binary has no
opt-out under any feature combination and reads no environment variable;
`shipped_binary_has_no_workspace_opt_out` checks its source and the built
artifact.

Every file operation (list, stat, read, write, upload begin and finish,
download open, mkdir, delete, and the working directory of a command or
terminal) resolves its path afresh from the workspace root descriptor. No
directory descriptor below the root survives the operation that resolved
it: upload and download staging live in the root, and finish resolves the
destination again.

| Platform | Resolution | Guaranteed under the precondition |
| --- | --- | --- |
| Linux 5.6 and later | `openat2` with `RESOLVE_BENEATH`, `RESOLVE_NO_XDEV` and `RESOLVE_NO_SYMLINKS` for every resolution. Reads open the leaf with `O_PATH`, check its type, and reopen that inode through `/proc/self/fd`. List, stat, delete and a write destination take metadata from the leaf opened `O_PATH \| O_NOFOLLOW` with the same flags, never from `fstatat`. | No symbolic link is followed at any component, resolution does not leave the root or cross a mount, including a mount point at the leaf, and a read opens the inode whose type was checked. Requires procfs. |
| Linux without `openat2` | When `openat2` returns `ENOSYS` or `EPERM` (an older kernel or a filtering sandbox), one `O_NOFOLLOW` open per component, each from the previous directory descriptor, with a device check per directory. Leaf metadata comes from `fstatat` without following links, with the same device check. | As above, except that a bind mount of the same device inside the workspace, at any component or the leaf, is not detected. |
| macOS | The same component walk. Reads check the leaf's type and identity before and after opening it. | No symbolic link is followed at any component and resolution stays on the root's device. |
| Windows | The agent advertises no Files operations. | Nothing. |

Also guaranteed under the precondition, under any concurrent change: every
mkdir, delete and publication acts on a directory inside the workspace.
Neither Linux nor macOS has a variant of `mkdirat`, `unlinkat`, `linkat` or
`renameat` that applies resolution flags, so each mutation acts on a
directory descriptor resolved earlier in the same operation, and only the
precondition keeps that directory inside the workspace until the call.
Without it, a concurrent rename can move the directory out in that window
and the one in-flight mutation lands there. A read that has opened a file
keeps reading it wherever it moves. The supervisor also confines untrusted
workloads and excludes access to other mounts and device creation. Whether
a leaf has the type it was checked to have is a time-of-call property,
described next.

### Type checks on the leaf

Held under the precondition, under any concurrent change: the agent never
follows a symbolic link and never leaves the root or crosses a mount, as
the tables above state for each platform.

Held only at the time of the call: the check that a leaf is a regular file
or a directory before a delete, or a regular file or absent before a write
or upload replaces it. `unlinkat`, `renameat` and `linkat` act on a name,
not on the inode that was checked, and no platform offers a variant that
acts on a checked inode. The check therefore holds only if no other party
changes that directory entry concurrently. The supervisor that exposes a
tree to several writers is responsible for excluding that.

The agent narrows the window as far as the platform allows. Immediately
before it removes or replaces a name, it looks the name up again with the
same lookup as the first check and verifies that it still refers to the
checked inode, or is still absent. Otherwise it refuses with `conflict`,
or with `invalid_path` when the name is now a mount point or on another
device, and leaves the entry alone. On Linux with `openat2` that lookup is
the `O_PATH` open with the resolution flags above, so a mount installed at
the leaf after the first check is refused rather than traversed, and the
comparison is with the inode the agent holds open with `O_PATH`, whose
number cannot be reused by another file meanwhile. Without `openat2`, and
on macOS, the lookup is `fstatat` without following links, and the
comparison uses the device and inode number from the earlier check. A
window of a few system calls remains between that re-verification and the
mutation. In it, an entry swapped for another type can be removed (delete)
or replaced (write or upload with replacement). For a symbolic link that is
the link itself, never its target. Publication without replacement never
removes an entry, because `linkat` refuses an existing name. Reads are not
affected: they open the checked inode itself.

### Transfers

Uploads support begin, chunk, status, finish and abort. Finish verifies
the supplied length and SHA-256 from the staged descriptor after the last
chunk and publishes its inode into the destination's parent, resolved again
at finish. Linux uses anonymous `O_TMPFILE` staging in the root and requires
a workspace filesystem supporting it. The Linux agent executable sets
`PR_SET_DUMPABLE=0` before opening private descriptors, including unlinked
download snapshots. Embedders should call `protect_process` themselves.
macOS uses named upload staging in the root with inode checks and unlinks
download staging before copying. A same-UID process on macOS can access
named upload staging or race changes around the final check and
publication. A Linux replacement briefly acquires a staging name in the
destination directory during rename, and both platforms expose published
files to whatever their final access rules allow. Separate workload
identity or additional supervisor confinement is required when the workload
must have no access at all. Consumers verify downloaded bytes against the
manifest before committing them.

This agent serves uploads and downloads as calls only. It answers a
transfer stream binding with `StreamAbort` and `capability_unsupported`.
Each upload chunk and download read carries at most 32 KiB, a file and a
transfer are each at most 64 MiB, and at most four transfers are open at
once.

### Processes

`Process { program, args, env, cwd, stdin, timeout_ms }` runs an absolute
guest program with literal arguments and environment entries. The agent
calls `execve(2)` itself after fork, never `execvp`, so no shell is tried:
a file the kernel cannot run directly (`ENOEXEC`) fails with
`invalid_request`. The kernel still honours a `#!` interpreter line.
Wrapping a shell explicitly is allowed. The working directory is resolved
from the workspace root like any other path. Commands feed bounded stdin
then close it. Terminal uses `terminal.write` for input. The supervisor
starts the process under the configured unprivileged user and group and
supplies filesystem and process containment. `CommandStatus` reports `code`
for a normal exit and `signal` for the signal that ended the process.
Process groups for commands are cancelled on disconnect. A retained
terminal can reconnect at a byte cursor within its detach window.

### Process cleanup

Three invariants hold for every command and terminal:

1. The agent never signals a process or group ID that could have been
   recycled. Every signal goes to a target it holds stable: its own
   unreaped leader, the group whose ID is that leader's process ID, or, on
   Linux, a member of the terminal's session through a pidfd the agent
   opened and then checked to be in the session. A session or group ID
   equal to the unreaped leader's process ID cannot be reused, and the
   leader is collected only after the last signal round. No group ID read
   from elsewhere, such as the terminal's foreground group, is signalled.
   Session membership on Linux is checked when the member is looked up and
   can change before the signal is delivered; the pidfd still targets the
   process that was checked, never a recycled ID.
2. No cleanup call blocks without bound. Stopping a process signals it and
   returns. The leader is collected with non-blocking waits on later ticks
   for up to 10 seconds. `Agent::shutdown`, and dropping the agent, signal
   every process and poll for all of them together for at most 100 ms.
3. Cleanup that cannot be completed is never dropped silently. A process is
   tracked from the moment it is spawned, so a setup step that fails after
   a successful spawn retires it like any other. A process that leaves the
   API (closed, expired while detached, evicted, or failed during setup)
   before its cleanup finishes stays tracked until it does. A signal round
   that fails does not skip the other steps and is retried on each later
   tick, up to eight rounds in all. When the rounds run out with a failure,
   the leader is still not collected after 10 seconds, or any wait on the
   leader fails unexpectedly, the cleanup is handed to the supervisor and
   recorded: the process reports `failed` with the failure
   (`deadline_exceeded` for a leader that did not exit, `io` for a failed
   wait), `commands.inspect` and terminal reads return that failure even
   after the resource has left the API, and `Agent::unresolved_cleanup`
   lists every record for the embedder. An incarnation with 64 unresolved
   records, or 64 processes still being cleaned up, refuses new commands
   and terminals with `limit_exceeded`.

The first invariant rests on exclusive reaping: only the agent collects its
children. A `waitid` with `WNOWAIT` leaves the leader waitable, but an
ignored `SIGCHLD`, the `SA_NOCLDWAIT` flag, or another reaper in the same
process (`waitpid(-1)`) releases the leader's ID behind the agent's back.
The executable resets `SIGCHLD` to its default disposition at startup and
verifies it (`establish_child_reaping`), and exits otherwise. An embedder of
the library must guarantee exclusive reaping of the agent's children
itself; `sigchld_leaves_children_waitable` checks the disposition, not
other reapers. Cleanup probes the leader with non-blocking waits at five
points: the liveness check of a running process, the start of each signal
round, after a refused group signal, after the group signal before the
leader is signalled itself, and the collecting wait. An unexpected error at
any of them, such as `ECHILD`, means the agent no longer holds the ID. The
cleanup is then lost: the agent sends no further signal by process or
group number for that process, never waits on that ID again (another of
its children may hold it by now), and records the cleanup as unresolved.
That record stays for the incarnation and is in every later
`Agent::shutdown` result, whatever happens to the process afterwards.

Before discarding an agent, the embedder calls `Agent::shutdown`. It stops
every command and terminal, collects within the bounded window and returns
every unresolved record, including those made earlier, while the registry
still exists. The executable prints those records and exits with failure
when there are any. `Drop` remains a bounded best effort: it signals and
polls, but what it hands over is recorded nowhere. For a dropped agent, the
supervisor's containment teardown is the required backstop.

Cleanup failures do not close the channel. What no stable target reaches
is the supervisor's: a process that creates a new session or forks outside
the Linux session snapshot, a job-control group other than the leader's,
which on macOS is never signalled because the agent has no checked handle
for it, and everything the agent handed over. The supervisor reaps the
workload with its own containment.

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
higher stream ID. A reservation is released when its request fails or is
cancelled. With defaults, an unanswered request can delay such an
open for up to 35 seconds, including cancellation grace. The node capability
API should open approved reservations promptly, cancel abandoned reservations
and bound concurrent reservations. It can leave unused lower IDs for urgent
opens while a higher reservation waits. An approved reservation stays held
until opened or cancelled. Files and Terminal streams
attach to capability transfer and terminal handles respectively. Those
handles and display frame sequences are separate from channel IDs.

| Operation | Typed stream use | Progress policy |
| --- | --- | --- |
| Files upload and download | Optional transfer binding identifies the scoped transfer and producer. RPC chunking also works. This agent implements calls only. | Upload waits up to 10 seconds for send credit. Download waits up to 30 seconds for data when receive credit is outstanding. |
| Terminal attach and reconnect | Terminal binding names the scoped PTY session and byte cursor. | Output waits up to 30 seconds for data when receive credit is outstanding. |
| Network tunnel | Node-selected duplex stream binds to the request and its destination port. | Data in either direction refreshes a 15-minute idle timer. The 1-hour absolute lifetime stays fixed. Quiet credit windows and ordinary backpressure are permitted. |
| Network forward | Node-selected control stream binds to the request and its listening port. Each accepted guest connection produces one event. | The control stream can stay quiet for its lifetime. Each accepted duplex connection follows the same idle and absolute policy as a tunnel. |
| Display frames | Node-selected control stream binds to the request, view, and starting frame cursor. Each frame produces a metadata event with length and digest. | The control stream can stay quiet for its lifetime. Each accepted frame waits up to 30 seconds for data when receive credit is outstanding. |
| Commands, Input, Accessibility, Apps, Lifecycle | These operations use calls, results, or pages. Command output is read with inspect. | Stream timers do not apply. |

The session and `NodeDriver` implement every binding in this table. The
agent serves only terminal bindings and answers any other open with
`StreamAbort`. Network and display bindings are exercised by the protocol
suites, not by an agent implementation.

A control stream is a one-way lane for small, typed guest notifications.
Each event reserves 1 KiB of receiver credit and has a sequential ticket
number local to that control stream. The node accepts a ticket by opening a
fresh stream with its own ID and a binding to the control stream and ticket,
or releases it with `StreamEventReject`. Accepting a forwarded connection
opens a duplex stream. Accepting a display event opens a single-producer
stream checked against the event's manifest. The same ticket can be used
only once. The node never accepts a ticket after its own abort of the
control stream. It can accept one before it sees the agent's abort, because
the agent keeps outstanding tickets until the node acknowledges that abort.
Such an open is valid, consumes the ticket and is an orphan: the agent
answers it with `StreamAbort` and `cancelled`, never `StreamReady`, and the
connection stays up. If the node has already processed the agent's abort,
the ticket is gone and its own session refuses the open locally. The agent's notifications carry no channel ID for the new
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

The node may skip stream IDs, for example to leave lower IDs for urgent
opens. Each end records which IDs were opened, and accepts late credit or a
late abort only for a stream that was opened and has since closed. Naming
an ID that was never opened is a protocol violation. One connection holds
at most 1,024 separate skipped ranges. The node's session refuses an open
that would add another, and the agent treats one as a violation; a node
that needs more reconnects.

A duplex stream has independent credit, cursors, and half-closes for its two
directions. The connection reserves receive and send windows separately.
Credit stays charged until the application consumes or discards the bytes.
An abort closes both directions. The peer sends `StreamAborted` after
processing the abort. Data already in flight can use its existing credit
until that acknowledgement. The receiver discards it while aborting.

### Stream admission

Invariant: both ends compute the admission count from wire-visible facts
only, in the same way, so an open or a reserving request that is valid for
the node is never refused by the agent for the limit. The count is the
admitted streams plus reservations (a pending reserving request, or an
approved one not yet opened or cancelled), at most 16. A stream is admitted
from its `StreamOpen` until both of its directions have ended on the wire,
each by its producer's `StreamEnd` or by either end's `StreamAbort`, and no
ticket on it is outstanding. An abort ends both directions and its tickets
for admission at once.

Each of those facts is a frame, so an end's count only falls as it sees
more frames. The agent opens nothing and issues a ticket only on a
direction that has not ended, so its own frames can only lower the count.
When the agent receives an open, it has seen every frame the node had sent
before it and every agent frame the node had seen, so its count is never
above the node's count at the time of the open. Whenever no frame is in
flight, the two counts are equal.

Abort-acknowledgement bookkeeping is separate and never holds or reclaims a
slot: an aborted stream stops counting when the abort is sent or received,
not when it is acknowledged. That bookkeeping has its own bound. An end has
at most 32 aborts awaiting acknowledgement and refuses to send another
(locally, `Fault::Limit`; the agent then closes the channel). A receiver
that would owe more than 32 acknowledgements treats it as a violation.

Unread bytes are separate too. A stream that is no longer admitted keeps
its unread bytes charged to that end's connection window until the
application consumes or discards them, and it can no longer be aborted.
An end refuses to grant credit while it holds unread bytes from 16 streams
that are no longer admitted. That is a credit-refusal threshold, not a
bound on such streams: streams admitted at the last grant can still close
with bytes, so an end holds unread bytes from at most 15 + 16 = 31 of them.

`crates/canaveral-agent-protocol/tests/admission.rs` drives two session ends
through seeded random interleavings of every stream event at full capacity,
with frames crossing in both directions, and checks that every frame one
end accepts to send is accepted by the other and that the counts agree
whenever nothing is in flight.

### Crossing messages

Messages that both ends send before seeing the other's cross on the wire.
Each crossing has one defined outcome on both ends. Tests in
`crates/canaveral-agent-protocol/tests/crossings.rs` run each one crossed
and in both sequential orders.

| Crossing pair | Defined outcome |
| --- | --- |
| Negotiation and anything | Nothing crosses Hello and Ready. The node sends nothing after Hello until Ready arrives, and its session refuses to. The agent sends nothing before Ready. Any other message before negotiation completes is a violation. |
| Reply and Cancel | The reply is valid and the Cancel is ignored by the agent. Cancel releases any reservation the reply approved, on both ends. |
| Open and abort of the same stream | The node may abort its own open before Ready arrives. A crossing Ready is accepted and the stream closes once both aborts are acknowledged. A crossing agent abort makes each end acknowledge the other's abort. |
| Ticket acceptance and the agent's abort of its control stream | The open is valid and orphaned. The agent aborts it with `cancelled`. Only that stream closes. The control stream stopped counting for admission at the agent's abort. |
| Ticket rejection and the agent's abort of its control stream | The rejection is valid. The control stream closes when the node acknowledges. |
| Ticket issue and the node's abort of its control stream | The node discards the event and releases its credit. The agent's outstanding tickets close with the stream. |
| Credit and StreamEnd | Credit for a lane that ended, or for a stream that was opened and closed, is discarded. |
| Credit and abort | The aborting end accepts the credit and releases it when the abort is acknowledged. |
| Data and abort | The consumer that aborted discards the data and releases its credit. The producer sends nothing after it processes the abort. |
| StreamEnd and StreamEnd | Each direction half-closes independently. The stream closes when both have. |
| StreamEnd and abort | An abort for a stream the receiver has already closed is acknowledged with `StreamAborted`. Otherwise the abort closes both directions. |
| Abort and abort | Each end acknowledges the other's abort. The stream closes when both acknowledgements arrive. |
| Ping or Pong and anything | Heartbeats do not interact with other messages. |

### Driver

The node uses `NodeDriver` to validate peer frames and reply shapes and calls
`next` or `next_with` even during idle periods. A local refusal preserves
the connection, and `pending_capacity` reports available request slots.
An explicit Cancel during automatic cancellation grace is idempotent.
Request expiry sends Cancel. A reply is required by the end of cancellation
grace. Stream lifetime, credit starvation, and data starvation abort only
the affected stream and report a typed expiry to the caller. The agent
must confirm stream readiness or send an abort after an open, and must
acknowledge a received abort. The node must acknowledge the agent's aborts in
turn. Missing these required responses is a protocol violation. Protocol
violations and transport failures close the channel.

Abort-acknowledgement contract. When the agent sends an abort that the
node does not acknowledge within 10 seconds, the agent guarantees:

1. Every individual write system call on the transport is immediately
   preceded by a deadline check, with nothing between the check and the
   call but the call itself: no await point, no lock and no allocation. A
   call interrupted by a signal (`EINTR`) is retried only after a fresh
   check. The agent makes no flush call, because no transport it accepts
   buffers. After the deadline the agent therefore begins at most one
   further write call per channel, namely one whose check passed before
   the deadline; that call is non-blocking and writes at most
   `MAX_WRITE_BYTES` (4096) bytes.
2. No new frame is started after the deadline, and a frame in progress is
   cut short.
3. The channel is closed with `PeerDeadline(AbortAck)` no later than 10
   seconds after the unacknowledged abort plus the scheduling delay of the
   agent process. The node must treat the channel as failed at its own
   deadline and must not rely on the agent's silence as the only signal.
   It can receive a frame that was cut short.
4. This holds on transports whose writes are cancel-safe and
   non-blocking. The type system carries that requirement: `serve` takes
   only a writer that implements the sealed `Transport` trait, which the
   crate implements for its own transports alone (the stdio
   `NonBlocking` descriptor, the write half of a Tokio Unix stream socket
   for broker channels, and Tokio's in-memory duplex stream). A writer
   whose writes run on a background thread, such as Tokio's own standard
   output, does not compile.

No user-space program can make a clock check atomic with a system call: a
thread descheduled between a passing check and its call still makes that
call after the deadline. That is the one bounded call in (1). The deadline
starts when the session accepts the abort. Neither Pings that keep the
channel alive nor a node that stops reading can stretch it to the
30-second frame timeout, and neither can a capability call that blocks:

- Every synchronous target call (an operation, a tick, terminal output and
  detach) runs on a blocking thread. The task that serves the channel only
  awaits its result.
- A watchdog, the first and biased branch of that task, sleeps until the
  earliest outstanding deadline. When it fires, it drops the request loop
  wherever it waits, including in a target call, whose result is then
  discarded. A mutation's reply stays in its receipt for a retry.
- Every frame is encoded first, then the earliest deadline is checked,
  then its bytes are written in calls of at most `MAX_WRITE_BYTES`, each
  through the transport's checked write: the transport waits until the
  reactor reports it writable, runs the check and, only if it passes,
  makes one `write(2)`. The whole write is also cut off at the deadline.
- Cutting a write off stops it because dropping the write leaves no
  system call running. A broker channel is a non-blocking socket driven by
  the reactor. In stdio mode the agent duplicates standard input and
  output, sets `O_NONBLOCK` and drives them from the reactor too, so every
  `write(2)` transfers bytes at once or fails with `EAGAIN`. A platform
  without such a transport serves no stdio mode: the Windows executable
  refuses to serve.
- The agent releases the transport before disconnect cleanup runs. That
  cleanup is itself a target call and waits for a call still running.
  Releasing a broker channel closes its socket. In stdio mode the agent
  stops writing at once, but standard output closes only when the process
  exits.

`at_most_one_bounded_write_after_the_abort_deadline_on_a_real_pipe` fills a
real pipe so a frame blocks, lets the deadline pass, drains the reader and
finds at most one bounded call after the filler. Unit tests check that a
failed check makes no write call, that an `EINTR` at or after the deadline
writes nothing more, and that no call is handed more than
`MAX_WRITE_BYTES`, on a real pipe, a real socket and the frame writer.

`O_NONBLOCK` belongs to the open file description, so every holder of
standard input or output sees it while the agent serves. The agent records
for each description whether the flag was already set and clears it again
only where it set it, after the channel has closed and before it writes
anything to standard error. That restore runs on return and on unwind, but
not when a fatal signal kills the agent (or it aborts): the description is
then left in non-blocking mode, and the agent installs no signal handler
to change that. Its children never inherit its standard input or output.
The supervisor gives stdio mode pipes, sockets or terminals that nothing
relying on blocking mode shares; a regular file is refused.

Work after close: a guard owns the transport for the whole of `serve` and
closes the channel on every exit, whether `serve` returns, fails, is
cancelled by dropping its future or panics. Closing sets the channel's
closed marker, then releases the transport, then schedules disconnect
cleanup on the blocking pool; a returning `serve` waits for it. Every
target call checks the marker after it has acquired the target and does
not start once it is set, so a call queued behind a running one never runs
after close. A call already running when the channel closes may complete;
a mutation's reply then stays in its receipt for a retry, and it is never
written to the closed channel. Disconnect cleanup runs exactly once per
`serve` call, also when the handshake fails, after any call that was
already running returns, and no call of that channel starts after it.
Outside a Tokio runtime the cleanup runs inline. When the runtime is
shutting down, its blocking pool drops the cleanup job unrun, and dropping
the job runs the cleanup on the dropping thread instead. It is skipped
only if the process exits before that thread gets there, for example
right after `Runtime::shutdown_background`; the executable then runs
`Agent::shutdown` itself. `queued_call_never_runs_after_close` and
`aborted_serve_never_runs_a_queued_call` check this.

A target call that panics is reported as a failed call: its channel closes
with `Fault::Io` and starts no further call. The target's lock stays
poisoned, so every later call through any channel fails the same way and
closes its channel, and the broker's own tick ends the broker. Disconnect
cleanup still runs, once for each channel that was open or opens later,
and the owner can still reach the target through `Shared::lock`, for
example for `Agent::shutdown`. Both see the target as the panic left it,
so a target must keep its cleanup state usable when a call stops part
way. `a_panicking_call_still_disconnects_once` checks this.

The serving task still runs session bookkeeping and the JSON encoding and
decoding of one frame of at most 128 KiB itself; neither makes a system
call or runs target code.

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
Stdio mode, on Unix only, serves a single diagnostic connection. It sends its initial
incarnation on stdout before framed messages. In either mode, the node
discards the observed generation after process exit.

A later connection in the same generation can resume a transfer or terminal
by ID. The node capability API must enforce per-client ownership before
forwarding resource IDs or replay requests.

| Bound | Default |
| --- | --- |
| Frame, chunk, frame I/O deadline | 128 KiB, 32 KiB, 30 s |
| Offered versions per layer, pending calls, live streams | 8, 16, 16 |
| Credit-refusal threshold for no-longer-admitted streams with unread bytes, and the bound on such streams, per end | 16, 31 |
| Aborts awaiting acknowledgement, per end | 32 |
| Skipped stream ID ranges per connection | 1,024 |
| Credit per stream direction and per connection direction | 128 KiB, 1 MiB |
| Credit per control-stream notification | 1 KiB |
| Manifest-bearing stream, file, transfer | 64 MiB each |
| Request and cancellation grace | 30 s, 5 s |
| Stream readiness, abort acknowledgement (on both ends) and producer credit starvation | 10 s each |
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
