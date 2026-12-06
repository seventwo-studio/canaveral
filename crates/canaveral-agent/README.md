# canaveral-agent

Linux and macOS guest adapter for Files, Commands and Terminal. Start the
binary under the configured unprivileged identity with a private stdin/stdout
channel.

```text
canaveral-agent ROOT UID GID TARGET GENERATION SESSION
```

The library accepts any driver-supplied async read and write halves through
`serve`. It can retain the same `Agent` across connections to a generation.
The driver owns runtime isolation and channel delivery.

See the [capability contract](../../docs/core/capabilities.md) for identity,
lifetime and reconnect requirements.

On Windows the agent advertises no operations and responds with
`capability_unsupported` over the same protocol.
