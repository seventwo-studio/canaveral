# Session control contract

The packaged [session control schema](../canaveral/schemas/session-control.schema.json)
describes implemented `canaveral-session-v1` JSON text messages. Load a fresh
object without a controller connection or validator dependencies:

```ts
import { readFileSync } from "node:fs";

const contract = JSON.parse(readFileSync("canaveral/schemas/session-control.schema.json", "utf8"));
```

The root schema accepts known control shapes. Validate a specific capability and
direction using its `$defs` entry, such as `uploadConsumer` or `displayHost`.
`Ready` is a separate broker-generated message bound to the session UUID,
generation and capability. It is not a provider acknowledgement or guest-readiness
proof. Session admission and peer attachment retain their
[HTTP contract](consumer-api.md) and [authorization rules](access-transport.md).

## Directions and binary payloads

| Capability | Consumer controls | Host controls | Binary messages |
| --- | --- | --- | --- |
| PTY | Write text; resize | Truncation; exit; worker error | Host terminal output only |
| Upload | Begin with path/size; finish with count/digest | Durable finish; worker error | Consumer file bytes only |
| Download | Begin with path | Size; finish with count/digest; worker error | Host file bytes only |
| Accessibility | Empty begin | Snapshot schema/size; finish; worker error | Host snapshot bytes only |
| Display | Take/release input; discrete action; receipt lookup | Ownership; action result; worker error | RFB in both directions |
| Administrative video | Completion acknowledgement | MP4 metadata; verified finish; worker error | Host fragmented MP4 only |
| Live view | Renewal request, answered by the broker | Live metadata; segment headers; end; worker error | Host MP4 segments only |
| Lease tunnel | Stream open/accept/end/reset; credit | Mapping installed; the same stream controls; worker error | Stream data in both directions |

The `x-canaveral-streams` metadata records these bindings. Binary data is carried
as WebSocket bytes, not as base64 inside JSON. Display binary messages contain an
incremental RFB stream; a WebSocket boundary is not an RFB packet boundary. PTY
output can split a UTF-8 character across messages.

The existing transport bounds JSON controls to 16 KiB of serialized UTF-8 and
binary messages to 64 KiB. Each direction queues at most one assembled message.
The schema cannot enforce serialized byte length, fragment assembly, socket
backpressure or message sequence. The relay enforces object/size and binary
direction rules; it does not validate every capability-specific schema. Workers
and clients retain their own validators. This artifact introduces no runtime
dependency or new relay behavior.

## Owner terminals

`terminal-sessions` is the owner PTY route family. It uses the existing
`pty` capability and directions. A browser attaches through the same-origin
dashboard and the runner attaches outbound. Each side claims the generation
once. After a disconnect, the same creator can request a new generation while
the logical PTY remains live. The runner retains the PTY and starts reading
its output at offset zero, so a reconnect can report truncation. Input is
never replayed. Lease PTYs retain their own admission and lifetimes.
[Remote terminal relay](guest-access.md#remote-terminal-relay)

## Completion and input semantics

A file transfer starts with begin metadata and ends with the exact byte count and
SHA-256 digest. A schema-valid digest can still be wrong for the transferred
bytes. Upload finish must arrive before the worker publishes the final bytes;
only a positively durable provider result produces the host's `durable: true`
finish. Download finish follows source identity verification. Missing finish,
digest mismatch, early EOF or lost authorization means incomplete delivery.
Large files use repeated bounded chunks rather than full-file buffering.

Accessibility uses a separate [snapshot contract](scoped-accessibility.md), with
its existing 6 MiB, 2,000-node and depth limits. Inspection envelope limits are not
drive limits. The worker returns complete verified JSON or an error, not a
silently truncated transport payload.

Display actions carry a caller-owned UUID and exact argument fields. The schema
covers the currently accepted input actions, including semantic accessibility
actions; provider capabilities and current input ownership still decide whether
an action can execute. `unknown` is not permission to replay. It blocks ownership
handover until recovery; receipt lookup is read-only. Raw RFB input has dispatch
semantics rather than a durable action receipt. See the [visual SDK contract](visual-sdk.md).

Worker errors intentionally report `outcome: unknown`. They do not establish
rollback, positive shell termination, clean guest state or file publication.
Their known codes are `capability_unsupported`, `session_incomplete` and
`upload_publication_uncertain`. The SDK preserves these reasons and correlation
identities using fixed diagnostic messages; see [failure recovery](client-recovery.md#session-worker-failures).
Expiry, key rotation, host loss and controller restart remain independent stream
termination conditions. Reconnection never replays a command or input.

## Verification

Tests validate the schema metaschema and compare emitted worker messages against
direction-specific definitions. Disposable atomic uploads/downloads check the
actual content and finish digest; a shape-valid wrong digest cannot publish.
Synthetic accessibility trees cross binary message boundaries. PTY and display
fixtures check resize/output/exit, all accepted discrete action shapes, unknown
outcomes and receipt lookup without native input. A real temporary broker fixture
checks both ready messages, allowed PTY traffic and rejected consumer binary input.
Negative cases cover wrong directions, added ownership fields, NUL paths,
unsupported commands and invalid digests. A multibyte control demonstrates why
shape validation cannot replace the transport's UTF-8 byte budget.

These are isolated fixture proofs. Actual native adapters, separate-network TLS,
RFB interoperability, live client examples, recovery and portable release remain
acceptance gates. No live runner gains consumer execution support from loading
this schema.

A lease `tunnel` is another separate relay capability, with its own controller module
and attach paths ([lease port tunnels](mobile-control.md#relay-and-limits)). Validate
`tunnelConsumer` and `tunnelHost`. Unlike the other capabilities the relay does check
these controls: a tunnel control carries a stream number and never a host, port or
path, only the host may send the `tunnel` and `error` controls, and only the listening
side may send `open`. A binary message is a four-byte big-endian stream number followed
by 1 to 65,532 payload bytes. Flow control is per stream: `credit` returns at most
262,144 bytes, the fixed window. The worker error codes `tunnel_mapping_failed`,
`tunnel_mapping_lost` and `tunnel_open_rate` belong to this capability.

A tunnel pair is also the one family the broker does not authorize per message. It
checks the pair's authority on an interval, relays nothing unless a check succeeded
within the last 250 ms, and forwards at most 2 MiB, 256 messages and 32 stream opens per
direction between two checks. A revocation can leave the last successful check's remaining
interval and budget in flight. A busy controller pauses the relay. Every other capability
keeps its per-message check
([lifetime and teardown](mobile-control.md#lifetime-and-teardown)).

Fixtures cover the relay rules, the interval check and the multiplexer. One
[native trial](../coordination/native-acceptance/mobile-parity.md#android-port-tunnels)
carried a single request each way through a real adb.

Administrative `video` is a separate relay capability from consumer lease access.
Its session identities, finite capture limits, credential revalidation and cleanup
reservations follow [remote mobile control](mobile-control.md#native-video-sessions).
Validate `videoConsumer` and `videoHost` for its controls.

`live` is the relay capability of a [live view](mobile-control.md#live-screen), for
a lease key on its own emulator or an owner on an account-owned device. Validate
`liveHost` for the host's controls and `liveConsumer` for the viewer's only
message, `{type:"renew"}`. The broker answers that message itself with
`liveBroker` (`{type:"renewal", renewed, authorizationDeadline}`) and never relays
it; like `ready`, the reply originates in the broker and may arrive between any two
host messages. Each `init` or `segment` control announces exactly `bytes` binary
bytes that follow in order. The relay checks each control's shape and bounds and
the binary direction. It does not count the announced bytes or parse the MP4; the
SDK checks byte counts, segment order and box framing, and nothing decodes video. Binary MP4 fragments are
opaque to the relay; the SDK verifies the byte count, digest and bounded MP4 box
envelope. A valid box envelope does not prove video decoding or a measured frame
rate. Display input ownership and consumer lease eligibility remain independent.
