# canaveral-agent

Linux and macOS guest adapter for Files, Commands and Terminal. Start the
binary under the configured unprivileged identity with a private stdin/stdout
channel.

```text
canaveral-agent ROOT UID GID TARGET
```

Read the fresh 8-byte big-endian generation from stdout before sending Hello.
Standard input and output must be pipes, sockets or terminals: the agent
sets `O_NONBLOCK` on their open file descriptions while it serves, so that
its writes are non-blocking and stop at the abort-acknowledgement
deadline, and clears it again where it set it when the channel closes. If
a fatal signal kills the agent, the flag stays set. Do not share those
descriptions with anything that relies on blocking mode. Stdio mode exists
only on Unix.

After an abort the node does not acknowledge within 10 s, the agent checks
the deadline immediately before every write system call, so it begins at
most one further write call per channel, of at most `MAX_WRITE_BYTES`
(4096) bytes, starts no new frame and cuts a frame in progress short. It
closes the channel no later than 10 s after the abort plus its own
scheduling delay. The node must treat the channel as failed at its own
deadline rather than rely on the agent's silence. See the
[capability contract](../../docs/core/capabilities.md#driver).

The library accepts a driver-supplied async reader and a writer that
implements the sealed `Transport` trait through `serve`: the stdio
`NonBlocking` descriptor, the write half of a Tokio Unix stream socket, or
Tokio's in-memory duplex stream. Those are the transports whose writes are
non-blocking and cancel-safe, on which the deadline contract holds. The
agent is wrapped in `Shared`, which runs every synchronous capability call
on a blocking thread so that no call can hold the channel past its
deadlines. Every exit of `serve`, including dropping its future, closes
the channel and runs `disconnected` once. The driver can retain the same
`Shared` agent across connections to a generation. The driver owns runtime isolation and channel
delivery. Before discarding the agent, call `Agent::shutdown`, which
returns every process cleanup left to the supervisor; an embedder must also
leave the agent's children to the agent alone to reap.

See the [capability contract](../../docs/core/capabilities.md) for identity,
lifetime and reconnect requirements.

On Windows the library agent advertises no operations and responds with
`capability_unsupported` over the same protocol. The Windows executable
serves no transport: it has no cancellable stdio write and no broker.

For a retained Unix agent, the supervisor passes one private socketpair end.

```text
canaveral-agent ROOT UID GID TARGET broker:FD
```

The broker announces a fresh generation before accepting connected stream
descriptors from the supervisor. Retain the sending endpoint until the broker
acknowledges adoption with byte `1`. Continue to route all requests over the
private channel.

A later connection in the same generation can resume a transfer or terminal
by ID. The node capability API must check per-client ownership before
forwarding resource IDs or replay requests.

The workspace root must be the root of its own mount. The agent asks the
kernel at startup and refuses any other root with
`StartError::WorkspaceNotMountRoot`, and any root the kernel cannot verify
(no positive answer) with `StartError::WorkspaceMountUnverified`. The
shipped binary has no opt-out; the `canaveral-agent-unverified-test`
binary exists only for this crate's tests and is never installed or
packaged. File operations resolve every
path afresh from the root and follow no symbolic link; see the
[workspace boundary](../../docs/core/capabilities.md#workspace-boundary)
for what the supervisor provides beyond the check.
Uploads and downloads are calls; this agent refuses transfer streams.
Commands run with `execve` and never through an implicit shell.

On macOS, uploads use named staging. A same-UID workload can access that
staging or race the final integrity check and publication. Use a separate
workload identity or supervisor confinement where the workload must have no
access to staging.
