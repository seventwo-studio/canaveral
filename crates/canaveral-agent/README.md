# canaveral-agent

Linux and macOS guest adapter for Files, Commands and Terminal. Start the
binary under the configured unprivileged identity with a private stdin/stdout
channel.

```text
canaveral-agent ROOT UID GID TARGET
```

Read the fresh 8-byte big-endian generation from stdout before sending Hello.

The library accepts any driver-supplied async read and write halves through
`serve`. It can retain the same `Agent` across connections to a generation.
The driver owns runtime isolation and channel delivery.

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

File operations resolve every path afresh from the root and follow no
symbolic link. The boundary holds against other processes renaming
directories out of the root only when the workspace is its own mount, or
when nothing else in the guest does that; see the
[workspace boundary](../../docs/core/capabilities.md#workspace-boundary).
Uploads and downloads are calls; this agent refuses transfer streams.
Commands run with `execve` and never through an implicit shell.

On macOS, uploads use named staging. A same-UID workload can access that
staging or race the final integrity check and publication. Use a separate
workload identity or supervisor confinement where the workload must have no
access to staging.
