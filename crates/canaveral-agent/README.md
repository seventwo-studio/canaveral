# canaveral-agent

Linux and macOS guest adapter for Files, Commands and Terminal. Start the
binary under the configured unprivileged identity with a private stdin/stdout
channel.

```text
canaveral-agent ROOT UID GID TARGET
```

Read the fresh 8-byte big-endian generation from stdout before sending Hello.

The library accepts any driver-supplied async read and write halves through
`serve`, with the agent wrapped in `Shared`, which runs every synchronous
capability call on a blocking thread so that no call can hold the channel
past its deadlines. It can retain the same `Shared` agent across
connections to a generation. The driver owns runtime isolation and channel
delivery. Before discarding the agent, call `Agent::shutdown`, which
returns every process cleanup left to the supervisor; an embedder must also
leave the agent's children to the agent alone to reap.

See the [capability contract](../../docs/core/capabilities.md) for identity,
lifetime and reconnect requirements.

On Windows the agent advertises no operations and responds with
`capability_unsupported` over the same protocol.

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

The workspace root must be the root of its own mount. The agent checks
that at startup and refuses any other root. File operations resolve every
path afresh from the root and follow no symbolic link; see the
[workspace boundary](../../docs/core/capabilities.md#workspace-boundary)
for what the supervisor provides beyond the check.
Uploads and downloads are calls; this agent refuses transfer streams.
Commands run with `execve` and never through an implicit shell.

On macOS, uploads use named staging. A same-UID workload can access that
staging or race the final integrity check and publication. Use a separate
workload identity or supervisor confinement where the workload must have no
access to staging.
