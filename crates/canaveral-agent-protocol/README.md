# canaveral-agent-protocol

Length-prefixed JSON over a private ordered byte stream. Create
`Session::new(side, binding)`, validate messages using `incoming` and
`outgoing`, and exchange frames with `receive` and `send`. The owner of the
transport supplies a deadline and drops the stream on a fault. After data is
processed, call `consumed` to release its charge against the connection.

See the [protocol contract](../../docs/core/capabilities.md#node-to-guest) and
the message examples under `tests/fixtures`.

Node callers use `NodeDriver` to negotiate both versions, correlate and
validate results, and enforce deadlines. Poll `next_with` with an outbound
message future when the driver must service writes and reads concurrently.
