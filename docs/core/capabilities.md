# Target capabilities

A target publishes `Advertisement { version, operations, limits }`. Clients use
the same contract for a guest agent, driver adapter or standard-protocol
fallback. Capability names and operations follow D15. The initial agent
advertises Files, Commands and Terminal. An unadvertised operation answers
`capability_unsupported` before dispatch.

The version 1 JSON request is `Request { version, operation, mutation?, arguments }`.
An operation is named as `capability.operation` in lower snake case. The reply
is `{"status":"ok","value":…}` or `{"status":"error","value":"error_code"}`.
Known argument records and channel messages reject extra fields. An unknown
operation or enum value decodes as `Unknown`. Unknown advertisement fields can
be ignored by clients. Version negotiation precedes handling any request.

| Capability | Operation signatures |
| --- | --- |
| Files | `list(List) -> Page<FileInfo>`, `stat(Path) -> FileInfo`, `read(Read) -> ByteRange`, `write(Write) -> Written`, `upload(Upload) -> TransferPosition \| Empty`, `download(Download) -> DownloadReady \| ByteRange \| Empty`, `delete(Path) -> Empty` |
| Terminal | `open(TerminalOpen) -> TerminalId`, `attach(TerminalRead) -> TerminalOutput`, `resize(TerminalResize) -> Empty`, `write(TerminalWrite) -> Written`, `reconnect(TerminalRead) -> TerminalOutput`, `close(TerminalId) -> Empty` |
| Commands | `run(Process) -> CommandId`, `inspect(Inspect) -> CommandStatus`, `cancel(CommandId) -> Empty` |
| Display | `open(DisplayOpen) -> ViewId`, `frames(DisplayFrames) -> DisplayFrame`, `close(ViewId) -> Empty` |
| Input | `pointer(Pointer) -> Empty`, `keys(Keys) -> Empty`, `text(Text) -> Empty`, `gestures(Gestures) -> Empty` |
| Accessibility | `tree(AccessibilityTree) -> Page<AccessibilityNode>`, `query(AccessibilityQuery) -> Page<AccessibilityNode>`, `act(AccessibilityAct) -> Empty` |
| Apps | `install(AppInstall) -> AppId`, `launch(AppId) -> Empty`, `terminate(AppId) -> Empty`, `list(AppList) -> Page<AppId>` |
| Network | `tunnel(NetworkPort) -> StreamId`, `forward(NetworkPort) -> StreamId` |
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
| `unknown` | Unrecognized peer error, with no implied retry policy |

Lists sort by UTF-8 bytes and cap both entries and encoded size. A cursor
identifies the last name and its directory. Pagination observes the live
directory. Transfers carry a declared byte count and lowercase SHA-256 digest.
Upload steps are begin, chunk, status, finish and abort. Chunks advance one
offset at a time, and status supplies the next offset after interruption.
Finish checks the actual bytes and publishes atomically using the pinned
parent. Download opens a bounded snapshot and returns its manifest. Clients
seek by byte offset and verify the whole snapshot before committing it.
Active transfers live in agent memory for one generation. Receipts replay
bounded mutations in the same agent instance. An evicted or conflicting ID
cannot dispatch again in that instance. After a restart the node must fence
the old generation and reconcile uncertain mutations before permitting a retry.

The files adapter pins directory descriptors and rejects absolute paths,
traversal, symbolic links, hard links to regular files, cross-device resolution
and non-file types. Linux uses `openat2` and procfs for regular-file reopening.
macOS walks individual directory handles with no-follow opens, checks the
leaf type and verifies the opened inode. Run the agent on a supervisor-owned
workspace boundary. Keep device creation and mounts outside its authority.
A dedicated workspace filesystem prevents a tenant from renaming a pinned
subdirectory into a sibling namespace on the same filesystem.

Commands and terminals execute an absolute guest program with literal
arguments and the pinned workspace as their starting directory. The process
already runs under the configured, unprivileged user and group. The guest
supervisor owns filesystem, network and process containment. Process group
cleanup kills the command group and, for a PTY, its foreground group before
reaping the leader. A guest supervisor must reap workloads that deliberately
leave these groups. Keep inherited private channel descriptors close-on-exec.

## Node to guest

```text
node                         private ordered stream                    guest
 Hello {versions, binding} ---------------------------------------------->
                           <--------------- Ready {version, binding, offer}
 Request {id, request} ------------------------------------------------->
                           <-------------------------------- Reply {id, reply}
 Cancel {id} ----------------------------------------------------------->
 StreamOpen {id, source, manifest?, terminal?} -------------------------->
                           <--------------------------------- StreamReady {id}
 consumer ---------------------- StreamCredit {id, bytes} -------> producer
 producer ----------------------- StreamData {id, offset, data} --> consumer
 producer ----------------------- StreamEnd {id} -----------------> consumer
 either ------------------------- StreamAbort {id, error} -------> peer
 either ------------------------- Ping {nonce} -------------------> peer
                           <------------------------------------- Pong {nonce}
```

Frames carry a 4-byte big-endian JSON length followed by UTF-8 JSON.
`Binding {target, generation, session}` comes from the driver. Target and
session are nonzero UUIDs, and generation is a positive integer. Version 1
selects 1 from the offered set or refuses the connection. Correlation IDs and
stream IDs increase independently, starting at 1. Cancellation can race with
a committed reply. A caller that needs to stop a running command uses
`commands.cancel`.

The node trusts the driver to deliver the private channel to the selected
generation. The guest is untrusted. Oversize, wrong direction, unsolicited
replies, incorrect offsets, credit floods and wrong stream length or digest
fail with a typed channel fault. Release received credit only when the
consumer has finished with the bytes. A stream digest detects inconsistency
with the supplied manifest. It does not authenticate what the guest says is
on disk. Use node-owned caps for admission and treat the advertised limits
and returned content as peer claims. Close a channel after a framing,
deadline or session fault. The node can send a Ping during idle periods,
before the frame-read deadline.

Terminal attaches by byte cursor. An in-process agent can retain a detached
PTY across driver connections to the same generation. Reconnect starts a
new protocol session and replays from a retained cursor. A cursor before the
oldest retained byte yields `cursor_expired`. A terminal output stream uses
the same cursor and stays within the granted credit. Terminal input uses
`terminal.write` with a reported byte count for partial writes. The stdio
binary exits on EOF. A reconnecting driver must keep the agent instance
alive and continue ticking its resource deadlines between connections.

| Bound | Default |
| --- | --- |
| Frame, chunk, frame I/O deadline | 128 KiB, 32 KiB, 30 s |
| Versions, pending calls, live streams | 8, 16, 16 |
| Credit per stream and connection | 128 KiB, 1 MiB |
| Manifest-bearing stream, file, transfer | 64 MiB each |
| List entries, bytes, examined names | 128, 32 KiB, 16,384 |
| Concurrent transfers, retained commands, terminals | 4 each |
| Command output per pipe, terminal replay | 128 KiB each |
| Command, terminal and transfer lifetime ceiling | 300 s |
| Detached terminal replay window, mutation receipts | 30 s, 128 |
| Paths and arguments | 4,096 path bytes, 255 bytes per segment, 128 arguments and 16 KiB for program plus arguments |

The hosted suites exercise the byte stream and ordinary subprocesses.
Hardware acceptance remains a separate trial. API forwarding through the
node, lease-key authorization, the six remaining capability implementations,
host-side adapters, SSH and VNC/RDP fallbacks are outside this package.
