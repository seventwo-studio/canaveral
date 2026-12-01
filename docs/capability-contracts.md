# Capability contracts

Status: proposed (1 December 2026). This is the stage 4 contract of the
[component boundaries](component-boundaries.md) plan. Nothing in this document is
implemented yet. Every existing route, limit and error code it cites is
implemented today and is named with its source file; everything else
(`/v1/targets/...`, descriptors, the adapter interfaces, the conformance suites
and the deprecation headers) is proposed. Fixture coverage of a new adapter
does not change a runtime's native acceptance status.

A **target** is something a consumer acts on: an account-owned machine or one
member of a lease. A **capability** is one kind of work on a target: files,
terminal, commands, display, input, accessibility, apps, network or lifecycle.
A **runtime** is what serves the target (Apple VM with the macOS or Linux guest
service, direct-boot Linux workspace, Hyper-V Windows guest, Android emulator,
iOS simulator). An **adapter** is the host-side code that implements one
capability for one runtime.

The rule this contract enforces: one route shape, one request and response
schema, one error vocabulary and one receipt model per capability, whatever the
runtime. Runtimes differ only in what their descriptor declares.

## Contents

- [Target addressing](#target-addressing)
- [Descriptors](#descriptors)
- [Common rules](#common-rules) (operations, receipts, sessions, errors)
- Capabilities: [files](#files), [terminal](#terminal), [commands](#commands),
  [display](#display), [input](#input), [accessibility](#accessibility),
  [apps](#apps), [network](#network), [lifecycle](#lifecycle)
- [Shared building blocks](#shared-building-blocks)
- [Conformance suites](#conformance-suites)
- [Adapter migration order](#adapter-migration-order)
- [Compatibility](#compatibility) and the [old → new route map](#old--new-route-map)
- [Open decisions](#open-decisions)

## Target addressing

### Grammar

Unified routes have the form `/v1/targets/{target}/{capability}/...`. The
`{target}` path segment is a typed identifier:

```text
target   = machine / lease
machine  = "machine:" uuid
lease    = "lease:" uuid ":" member
member   = %x61-7A *62( %x61-7A / DIGIT / "-" )   ; lowercase, 1..63 characters
uuid     = canonical lowercase UUID, as accepted by uuid() in protocol/transfers.ts
```

Examples: `machine:307cd365-a75d-43a8-aefb-1f23b22b8aa2`,
`lease:5c1e0a52-3a9d-4f43-9b8e-0f2d1f6a7c10:primary`.

Why this form, from the code:

- **Machine and lease IDs are both UUIDs and are routed by lookup, not by
  shape.** `control/leases.ts` decides whether `/v1/leases/{id}` belongs to the
  generic or the Linux ledger by looking the ID up in each table. A bare UUID
  under `/v1/targets/` would need the same lookup across machines and leases, and
  a lease member also has its own machine UUID (`memberId()` in
  `control/leases.ts`). The kind prefix makes the authority explicit before any
  lookup, so a lease key is never tested against a machine row or the reverse.
- **There is no separate device namespace.** Android emulators and iOS
  simulators are machines with `template.mode: "device"`; every device route
  today is `/v1/machines/{id}/...` (`control/devices.ts`,
  `control/display-sessions.ts`, `control/live-views.ts`). A `device:` prefix
  would be a second name for the same row with the same authority. It is
  reserved and refused with 400 `invalid_request` so it can be given a meaning
  later without ambiguity.
- **Capabilities are per lease member, not per lease.** Lease capabilities are
  computed for each member (`capabilities()` in `control/leases.ts`) and every
  lease route that reaches a member already requires an explicit `member`
  (`leaseScopedMember()`, `control/consumer-operations.ts`,
  `control/sessions.ts`). Putting the member in the target keeps that explicit
  choice and gives each descriptor exactly one subject. Lease-wide actions
  (inspect, renew, release, key rotation) stay on `/v1/leases/{id}`.
- **The member grammar is narrower than today's field** (any trimmed string up
  to 100 characters). Acquisition creates only `primary` today
  ([consumer API](consumer-api.md#covered-endpoints)), so narrowing it rejects
  nothing that exists. A future member name outside the grammar cannot be
  addressed through `/v1/targets/` and must be rejected at acquisition first.
- **The colon is allowed in a path segment** by RFC 3986. The canonical form,
  used in every response, is the literal colon.

### Parsing

`control/http.ts` validates a decoded copy of the request target (rejecting
dot segments, control characters, `%2F`, `%5C` and `%00`) but routes the
**raw** path: route handlers see `%3A` as three characters, not as `:`. The
upgrade dispatcher in `main.ts` matches on the raw `req.url` as well. The
target segment is therefore parsed by one function, `parseTarget()` in
`protocol/targets.ts`, called by both the HTTP router and the WebSocket
upgrade dispatch, with these rules:

1. Take the raw path segment after `/v1/targets/`.
2. Decode it **exactly once** with `decodeURIComponent`. A decoding error is
   400 `invalid_request`. The decoded value is never decoded again, and the
   segment is never matched before decoding.
3. Match the decoded value against the grammar above. Lowercase is enforced by
   the grammar itself, not by `uuid()`: `uuid()` in `protocol/transfers.ts`
   accepts uppercase hex and returns it lowercased, so it must not be used to
   validate a target. An uppercase UUID, an unknown kind or a member outside
   the grammar is 400 `invalid_request`.
4. Pass the parsed `TargetRef`, never the raw segment, to the handler.

Old routes keep their own parsing, including their acceptance of uppercase
UUIDs.

### Denials

A new route denies in the same order and with the same status and code as the
old handler it reuses. Denial rules are per route, not per target kind: two
capabilities on the same lease can deny differently because their old handlers
do. In particular:

| Target | Old handler behaviour that the new route keeps |
| --- | --- |
| `machine:` | Scope first (`requireScope()`: 403 `forbidden`), then visibility (`visibleMachine()` or `target()`: 404 for an absent or foreign machine) |
| `lease:` on the generic ledger | `legacySessionLease()` returns 401 `unauthenticated` both for an absent lease and for a wrong key, so an unknown lease is not distinguished from a bad credential |
| `lease:` on the Linux ledger, sessions | `AccessSessions.authenticate()`: 403 `lease_credential_required` for the owning application's key, 401 otherwise, including for an absent lease |
| `lease:` on the Linux ledger, commands | `LinuxLeases` operations: 401 for any key that is not the current lease key, the owning application's key included |
| `lease:` on the Linux ledger, transfers | `LinuxLeases` transfers (`linux-leases.ts`, `identity-worker.ts`): 403 `credential_role` for an application, operator, account or runner credential; 404 for another lease's key |
| `lease:` on the Linux ledger, `display/screenshot` and `display/sessions` (no legacy route) | An owning application key receives 403 `lease_credential_required` |
| `lease:` on the Linux ledger, `display/live` and `display/recordings` (no legacy route) | An owning application key receives 401 `unauthenticated` |
| `lease:` on the Linux ledger, `commands/run` (no legacy route for this key) | An owning application key receives 401 `unauthenticated` |
| Either | A lease ID that neither ledger knows falls through to 404 only where the old route did (`/v1/leases/{id}` returns `undefined` from both modules) |

The conformance harness records each old route's denial sequence and checks
that the new route returns the same status and `code` for the same inputs.

### Authorization

Each unified route authorizes exactly as the old route it replaces. The table
states the rule; the [route map](#old--new-route-map) gives the old route for
each operation.

| Target | Operation family | Credential and check (unchanged from today) | Source |
| --- | --- | --- | --- |
| `machine:` | Descriptor | `machines:read` (or operator, or admin with `admin` scope) and machine ownership | `requireScope(req, "read")`, `visibleMachine()` in `control/machines.ts` |
| `machine:` | Queued operations (files, input, accessibility, apps, device shell) | `machines:access` and ownership; machine running on a host seen within 30 s; not cold, not in the warm pool, no pending baseline save; host admission open | `control/devices.ts` |
| `machine:` | Display sessions, live views, video | `machines:access` and ownership; machine not lease-owned | `control/display-sessions.ts`, `control/live-views.ts`, `control/mobile-video-sessions.ts` |
| `machine:` | Terminal sessions | As display, and a personal token must carry `machines:access` explicitly even when it also has `admin` | `OwnerDisplaySessions.handle()` with `terminal = true` |
| `machine:` | App artifact uploads | `machines:access` and ownership | `control/app-artifacts.ts` |
| `machine:` | Lifecycle (desired state, power-off, delete, cold storage) | `machines:write` and ownership; lease-owned and pooled machines refused; cold-storage `abandon` needs admin | `control/machines.ts`, `control/lifecycle.ts`, `control/cold-storage.ts` |
| `lease:` | Descriptor | The owning application key or the lease's current key, as `GET /v1/leases/{id}` | `legacyLeaseAccess()` in `control/leases.ts`; `LinuxLeases` |
| `lease:` | Everything else | The lease's **current key** only. Application, account, operator and runner credentials are refused; on the Linux ledger an owning application key gets 403 `lease_credential_required`, others 401 | `legacySessionLease()`, `AccessSessions.authenticate()` in `control/sessions.ts`, `control/consumer-operations.ts`, `linux-transfers.ts`, `control/lease-tunnels.ts` |

Session bearer binding is unchanged: a display or terminal session is bound to
the credential that created it, and another credential of the same owner gets
404 (`control/display-sessions.ts`). Authority is still rechecked on every
relayed message and immediately before each effect at the host.

## Descriptors

`GET /v1/targets/{target}/capabilities` returns one descriptor per target. A
standalone host serves the same route for its local targets
([standalone host](standalone-host.md)).

```json
{
  "target": "lease:5c1e0a52-3a9d-4f43-9b8e-0f2d1f6a7c10:primary",
  "kind": "lease",
  "platform": { "os": "android", "mode": "device", "arch": "arm64" },
  "isolation": "shared-host",
  "state": "ready",
  "capabilities": {
    "files": {
      "version": 1,
      "ready": true,
      "operations": ["list", "read", "write"],
      "limits": { "listEntries": 2000, "readBytes": 4194304, "writeBytes": 524288 },
      "paths": "absolute",
      "extensions": {}
    },
    "terminal": { "version": 1, "ready": true, "operations": ["open"], "limits": { "textCharacters": 16000, "binaryMessageBytes": 65536, "dimensionMax": 500 } }
  }
}
```

| Field | Meaning |
| --- | --- |
| `target` | Canonical target string |
| `kind` | `machine` or `lease` |
| `platform` | `os`, `mode` and `arch` of the template; no host identity |
| `isolation` | Present only when weaker than the runtime's normal isolation; today only `shared-host` for iOS simulators (`SHARED_HOST_ISOLATION`, `control/machines.ts`). Treat an unknown value as weaker |
| `state` | `ready`, `starting`, `stopped`, `unknown` or `ended`; a coarse view of readiness |
| `capabilities` | Map from capability name to its descriptor. An absent key means the target does not offer the capability |
| `capabilities.*.version` | Contract version of that capability; starts at 1 |
| `capabilities.*.ready` | Whether new work can be admitted now. `false` with the capability present means "supported, not ready": retry later (today's `member_not_ready`, `files_not_ready`) |
| `capabilities.*.operations` | The operations this target supports. Only these may be called |
| `capabilities.*.limits` | Numeric limits that apply to this target, named per capability below |
| `capabilities.*.extensions` | Runtime-specific additions under a namespaced key such as `ios.appContainer`. Core operations never depend on them |

The descriptor is derived from data the controller already holds: the template
(`capabilities()` in `control/leases.ts`), the host offer (`remoteTerminal`,
`mobileDisplay`, `leaseTunnelProtocol`), the Linux ledger's latest `ready`
report, and per-host declarations such as tunnels. It is advisory and can go
stale between read and use; admission still checks everything. A descriptor
never contains credentials, host IDs, private paths or argv.

## Common rules

### Queued operations

Every non-streaming operation except lifecycle `start` and `stop` uses the shape
of today's device operations (`control/devices.ts`,
`protocol/device-operations.ts`), generalized. Lifecycle `start` and `stop` are
exempt from the caller UUID and replay rules in this section in version 1: they
reuse `/desired` unchanged, which stores state without a request identity (see
[lifecycle](#lifecycle)).

```http
POST /v1/targets/{target}/{capability}/{operation}
{"id":"<caller UUID>", ...exact operation fields}
```

In contract version 1 a new route is a new path over the **same handler and
ledger** as the old route, so its replies are the old handler's replies. The
statuses and conflict codes are not unified yet:

| Ledger behind the target | New intent | Identical replay | Same UUID, changed intent | Source |
| --- | --- | --- | --- | --- |
| Machine device operations | 200 | 200 | 409 `conflict` | `control/devices.ts` (no explicit status; default `ServiceError` code) |
| Generic lease operations | 201 | 200 | 409 `conflict` | `control/consumer-operations.ts` |
| Linux workspace operations | 201 | 200 | 409 `conflict` | `LinuxLeases.createOperation()` in `linux-leases.ts` |
| Linux workspace transfers | 201 | 200 | 409 `idempotency_conflict` | `linux-transfers.ts`; [consumer API](consumer-api.md#st-535-linux-file-routes-controller-implementation) |
| Machine lifecycle intents | 200 | 200 | 409 `conflict` | `control/lifecycle.ts` |

In every ledger a UUID that belongs to another principal's target is hidden
with 404. Clients must treat 200 and 201 alike and branch on the receipt
state. Making these uniform (201 for new intent, one conflict code) is a
contract version 2 change, listed under [open decisions](#open-decisions).

```http
GET /v1/targets/{target}/operations/{id}
```

```json
{
  "id": "dc2934dd-dbab-494f-a709-8b97b5754717",
  "target": "machine:307cd365-a75d-43a8-aefb-1f23b22b8aa2",
  "capability": "files",
  "operation": "list",
  "state": "succeeded",
  "updatedAt": "2026-12-01T10:00:00.000Z",
  "result": { "path": "/tmp", "entries": [], "truncated": false }
}
```

States are `queued`, `succeeded`, `failed` and `unknown`, as in
`protocol/device-operations.ts`. `result` is present only on a terminal state.
A failed or unknown receipt carries `result.code` from the
[error catalogue](error-codes.md) and an optional `result.detail`. Receipts
never contain host or runner identity, credentials, private paths or argv.

Delivery limits are those of the device queue today, and apply per host: 32
queued operations (429 `limit_exceeded` beyond), expiry 120 seconds after
submission if not started (30 minutes for `apps/install-uploaded`), result
bodies of at most 6 MiB (`MAX_RESULT`), ordinary POST bodies of 1 MiB. The
Linux workspace ledger keeps its own lane rule: one queued, dispatched or
unknown operation per assignment, 429 otherwise
([Linux command operations](linux-command-operations.md)). A standalone host
may answer a queued operation synchronously with a terminal receipt; clients
must accept a terminal state on the first reply.

Each operation is marked **read** or **mutation** below. A read operation has
no effect, so a caller may retry it under a new UUID after `unknown`. A
mutation that ends `unknown` must not be repeated under a new UUID: inspect
the target, or replay the identical request with the same UUID. This is the
rule already stated in [error codes](error-codes.md) and
[client recovery](client-recovery.md).

### Stream sessions

Interactive capabilities use the session building block already shared by
lease sessions, owner display and terminal sessions, live views, video and
tunnels (`control/sessions.ts`, `control/display-sessions.ts`):

| Step | Route | Body or result |
| --- | --- | --- |
| Create or replay | `POST /v1/targets/{target}/{capability}/sessions` | `{"id": "<UUID>", ...}`; 201 new, 200 replay; session view |
| Read | `GET /v1/targets/{target}/{capability}/sessions/{id}` | Session view |
| Close | `POST /v1/targets/{target}/{capability}/sessions/{id}/close` | `{}` |
| Attach (WebSocket) | `/v1/targets/{target}/{capability}/sessions/{id}/{generation}` | Bearer credential header; subprotocol `canaveral-session-v1` |

The session view is `{id, target, capability, generation, protocol, state,
createdAt, attachBefore, authorizationDeadline}` plus capability fields. Live
states are `pending`, `attaching` and `ready`; terminal states are `closed`,
`expired`, `revoked` and `disconnected`. Both peers must attach within 30
seconds (`DISPLAY_ATTACH_SECONDS`, `ATTACH_SECONDS`). JSON controls are at most
16 KiB and binary messages at most 64 KiB (`MAX_CONTROL_BYTES`,
`MAX_BINARY_BYTES` in `protocol/session-protocol.ts`). Each direction queues at
most one assembled message. The message directions per capability are those of
the [session control schema](session-protocol.md); this contract does not
change them.

### Errors

| Situation | Code | Status | Retry |
| --- | --- | --- | --- |
| Target malformed, field unknown or out of range | `invalid_request` | 400 | No. Correct the request |
| Target absent or not visible | As the old handler: 404 `not_found` for machines; 401 `unauthenticated` for an absent generic lease (see [denials](#denials)) | 404, 401 | No |
| Capability or operation not offered by this target; nothing ran | `capability_unsupported` | 409 | No. Read the descriptor and choose another target or operation |
| Capability offered, target not ready | `member_not_ready` (lease), `files_not_ready` (Linux workspace), 409 `conflict` (machine) | 409 | Yes, once the descriptor shows `ready: true` |
| Same UUID, different intent | The old handler's code: `conflict` or `idempotency_conflict` (see [queued operations](#queued-operations)) | 409 | No. Replay the identical request or use a new UUID for new intent |
| Credential wrong for the target kind | `unauthenticated`, `forbidden`, `lease_credential_required` | 401, 403 | No |
| Lease or its key ended | `lease_ended` | 410 | No |
| Queue or per-target limit reached | `limit_exceeded` or the capability's own 429 code | 429 | After `Retry-After` |

**The unsupported-capability code is the existing `capability_unsupported`.**
It is already in the [error catalogue](error-codes.md) as "409, receipt: the
image, runtime, runner or controller lacks the requested capability or
operation; nothing ran", and it is raised in over a hundred places in source today, from
`control/consumer-operations.ts` and `control/sessions.ts` to the providers, the
guest services and the SDK. No new code is introduced. The contract tightens
its use:

- It is returned before any effect, either at admission (HTTP 409) or in a
  failed receipt (`result.code`), never with `outcome: "unknown"`.
- `retryable` is `false`. Repeating the same request against the same target
  cannot succeed; a descriptor change (for example a host gaining an adapter)
  is a new decision for the caller, made after reading the descriptor again.
- It is distinct from "supported but not ready" (`member_not_ready`,
  `files_not_ready`), which is retryable, and from an unknown capability or
  operation name in the path, which is 404 `not_found` because the route does
  not exist.
- Upkeep's `unsupported` receipt code and the narrow `upkeep_unsupported`,
  `baseline_source_unsupported` and `cold_archive_version_unsupported` codes stay
  as they are; they are not capability refusals on a target.

## Files

Version 1. Browse, read and write files inside a target.

### Operations

| Operation | Kind | Request (after `id`) | Result |
| --- | --- | --- | --- |
| `list` | read | `{path, app?}` | `{path, entries, truncated}`; each entry `{name, kind, size?, modifiedAt?}`, `kind` one of `file`, `directory`, `symlink`, `other` |
| `read` | read | `{path, app?}` | `{data, mediaType, bytes, sha256}`; `data` is padded base64 of the whole file |
| `write` | mutation | `{path, app?, data}` | `{bytes, sha256, durable: true}`; replaces one file whose parent exists |
| `transfer` | read or mutation | `{direction: "upload", path, bytes, sha256, replace}` or `{direction: "download", path}` | A transfer resource; see [transfers](#transfers) |
| `stat` | read | `{path, app?}` | Descriptor-optional. No runtime implements it today |
| `delete` | mutation | `{path, app?}` | Descriptor-optional. No runtime implements it today; the Linux workspace contract explicitly excludes deletion ([consumer API](consumer-api.md#st-535-linux-file-routes-controller-implementation)) |

`app` is accepted only when the descriptor declares the
`ios.appContainer` extension; elsewhere it is 400 `invalid_request`, as today
(`GuestHelperAccess.app()` in `control/sessions.ts`, the Android provider).

### Paths

The descriptor's `paths` field names one of three namespaces, each enforced by
the existing pinned-path code:

| `paths` | Meaning | Runtimes | Source |
| --- | --- | --- | --- |
| `absolute` | Absolute guest path | macOS guest, Linux guest service, Windows guest (relative components under an approved root), Android | `guestPath(value, "absolute")` in `protocol/transfers.ts`; `WindowsRoot.pin()` |
| `container` | Path relative to an iOS app's data container, `.` for the root; requires `app` | iOS simulator | `containerParts()` and `confined()` in `providers/ios.ts` |
| `workspace` | Normalized relative path inside the lease workspace | Linux workspace lease | `linux-transfers.ts`; [guest wire](guest-wire.md#st-535-data-protocol-contract-unimplemented) |

**The new routes require pinned resolution.** Every `files` operation served
through `/v1/targets/` opens each path component through a pinned parent
with no following of links out of the namespace root, and reports a link as
`symlink` without reading its target. An adapter that cannot do this does not
offer the operation in its descriptor.

**The old routes keep their behaviour exactly.** The Android provider resolves
paths through the guest's own filesystem: `list-files` runs `cd` and `[ -d ]`
in an adb shell, which follow links; `pull` runs `cat`; `push` publishes
with `adb push` from a private host staging file (`providers/android.ts`).
None of that is pinned, sorted or durable, and none of it changes: the
`list-files`, `push` and `pull` operations keep their admission, results and
ordering. Android therefore offers `files` on the new routes only once a
pinned Android adapter passes the [conformance suite](#conformance-suites);
the `android_transfer.c` helper already covers pinned, durable upload
publication, but not listing or reads. iOS (`confined()`), the macOS helper,
the Linux guest service (`atomicUpload()` through a pinned parent) and
`WindowsRoot` already pin.

### Limits

| Limit key | Value today | Source |
| --- | --- | --- |
| `listEntries` | 2,000 entries, then `truncated: true` | `GuestChunkFiles.list()` (`protocol/transfers.ts`), `WindowsRoot.list()`, `providers/android.ts`, `providers/ios.ts` |
| `listBytes` | 6 MiB of encoded listing metadata (Windows also stops at a work deadline) | `GuestChunkFiles.call()`, `guest/windows/files.ts` |
| `readBytes` | 4 MiB (`MAX_OUTPUT`); larger files use a download transfer | `providers/mobile.ts`, `providers/ios.ts`, `guest/server.ts` |
| `writeBytes` | 512 KiB decoded (`GUEST_CHUNK`) | `decodeData()` in `protocol/transfers.ts` |
| `transferChunkBytes` | 64 KiB per stream message or step (`MAX_BINARY_BYTES`, `WIRE_CHUNK`) | `protocol/session-protocol.ts`, `linux-transfers.ts` |
| `transferBytes` | No product cap; any safe integer, subject to storage | `transferSize()`, `transferLength()` |

On the new routes entries are sorted by name (bytewise). For directories over
2,000 entries, macOS truncates before sorting until the Swift helper is updated.
The adapter sorts the returned entries and preserves the helper's truncation
flag. Other bound adapters sort before the cap. Old routes keep their current
order, including Android's shell glob order.

### Transfers

Large uploads and downloads use one creation route and the transfer mode the
descriptor declares in `limits.transferModes`:

```http
POST /v1/targets/{target}/files/transfers
{"id":"<UUID>","direction":"upload","path":"build/app.bin","bytes":1048576,"sha256":"<64 hex>","replace":true}
```

| Mode | Data path | Today | Runtimes |
| --- | --- | --- | --- |
| `steps` | `POST /v1/targets/{target}/files/transfers/{id}/steps` with `{step, request}`; `GET .../steps/{step}`; `GET .../transfers/{id}` | The Linux workspace transfer routes, unchanged in semantics: begin, write/read up to 65,536 bytes per step, finish with size and SHA-256, durable step receipts, `chunk_evicted` for an old read | Linux workspace lease |
| `stream` | The transfer resource carries a session; attach `/v1/targets/{target}/files/transfers/{id}/{generation}` and run the `upload` or `download` session directions | Lease sessions with capability `upload` or `download` (`RunnerSession.upload()` and `download()` in `protocol/session-protocol.ts`) | macOS guest, Linux guest service, Android (with the transfer helper), iOS simulator, through leases today |

The transfer resource is `{id, target, direction, mode, state, offset, bytes,
sha256, durable, updatedAt, error}` with the Linux transfer states (`created`,
`writing`, `reading`, `committed`, `verified`, `aborted`, `failed`, `unknown`);
stream transfers add `{generation, attachBefore}`. An upload succeeds only with
`committed` and `durable: true` and the expected size and digest; a download
only after the client verifies bytes and digest and receives `verified`. A lost
upload finish is `upload_publication_uncertain` (stream) or a step receipt with
`publication_unknown` (steps, [consumer API](consumer-api.md#st-535-linux-file-routes-controller-implementation));
neither is ever repeated under a new UUID.

### Mapping

| Existing surface | Runtime | New operation | What the adapter normalizes |
| --- | --- | --- | --- |
| `POST /v1/machines/{id}/operations` `list-files` | iOS, Linux guest, macOS guest; Android once a pinned adapter exists | `files/list` | macOS returns bounded names and kinds, including symlinks. The legacy macOS reply retains its metadata and the legacy Android reply retains its unpinned ordering |
| `POST /v1/leases/{id}/operations` `list-files` | Same, generic lease ledger | `files/list` on `lease:` | Member moves from the body into the target |
| `push` (machine or lease operation) | iOS, Linux guest; Android once a pinned adapter exists | `files/write` | New result is `{bytes, sha256, durable}`; the old operation keeps its result (Linux guest `{written, durable}`, iOS and Android `output` text) and Android's `adb push` publication |
| `pull` (machine or lease operation) | iOS, Linux guest; Android once a pinned adapter exists | `files/read` | New result gains `bytes` and `sha256`; the old operation keeps `{data, mediaType}` |
| `POST /v1/leases/{id}/sessions` with capability `upload` / `download` | Generic lease ledger runtimes | `files/transfers` (mode `stream`) | Session is created by the transfer, not separately |
| `POST /v1/leases/{id}/transfers` and its steps | Linux workspace lease | `files/transfers` (mode `steps`) | `member` moves into the target; bodies otherwise identical |
| macOS helper `POST /v1/files/<operation>` (guest-internal) | macOS guest | Adapter transport behind `list`, `read`, transfers | Not a consumer route; unchanged |
| `WindowsDownloads` list and download routes | Windows guest | Adapter transport behind `list`, download transfers | No provider binding or upload exists; the Windows descriptor will offer `list` only once a provider binds it |
| Android `android_transfer.c` helper | Android | Upload transfer and `write` publication | Only with a configured helper manifest; otherwise `write` and upload transfers are absent from the descriptor (`requireDurableUpload()`) |

## Terminal

Version 1. An interactive PTY on the target.

### Operations

Terminal is a stream capability with one operation, `open`, carried as a
session ([stream sessions](#stream-sessions)).

| Step | Request | Result |
| --- | --- | --- |
| Open | `POST /v1/targets/{target}/terminal/sessions` `{id, cols?, rows?}` | Session view plus `reconnect: false` |
| Write | Consumer control `{"action": "shell-write", "arguments": {"text": "..."}}` | None; dispatch only |
| Resize | Consumer control `{"action": "shell-resize", "arguments": {"cols": 120, "rows": 40}}` | None |
| Output | Host binary messages; host controls `{"type": "truncated"}` and `{"type": "exited", "exitCode": 0}` | Raw bytes |
| Reconnect | `POST .../terminal/sessions/{id}/reconnect` `{}` | Same session, new generation; output restarts at offset 0 with truncation reported |
| Close | `POST .../terminal/sessions/{id}/close` `{}` | Session view |

`reconnect` is offered only where the descriptor lists it in
`limits.reconnectSeconds` (owner terminals today). Lease terminals have no
reconnect; a disconnect ends them.

### Limits

| Limit key | Value | Source |
| --- | --- | --- |
| `textCharacters` | 16,000 characters per write, no NUL, within a 16 KiB control | `RunnerSession.pty()`, `protocol/device-operations.ts` |
| `dimensionMax` | Columns and rows 1–500 | Same |
| `binaryMessageBytes` | 64 KiB per output message | `MAX_BINARY_BYTES` |
| `idleSeconds`, `lifetimeSeconds`, `reconnectSeconds` | 300, 3,600, 30 (owner terminals) | `protocol/terminal-capability.ts` |
| `sessionsPerTarget`, `sessionsPerHost`, `sessionsPerCredential`, `sessionsPerOwnerHost` | Owner terminals: 4, 16, 8 and 8, plus 64 retained rows per machine over 300 s; 8 Android device shells | `OwnerDisplaySessions` with `terminal = true` (`control/display-sessions.ts`); [devices](devices.md#device-control) |

### Receipts and errors

PTY writes have no durable per-input receipt and are never replayed, including
after a write error or reconnect ([terminal SDK](terminal-sdk.md)). Session
creation is idempotent by UUID. Worker errors arrive as
`{"type": "error", "code": ..., "outcome": "unknown"}` controls; close requests
owned-shell cleanup but is not proof of process termination.

### Mapping

| Existing surface | Runtime | New operation | What the adapter normalizes |
| --- | --- | --- | --- |
| `/v1/machines/{id}/terminal-sessions` (create, read, close, reconnect, attach) | Android, Linux guest, macOS guest (host offer `remoteTerminal`) | `terminal/sessions` on `machine:` | None; identical semantics |
| `POST /v1/leases/{id}/sessions` with capability `pty` | Generic lease ledger, Linux workspace | `terminal/sessions` on `lease:` | Member moves into the target; no reconnect |
| `shell-open`, `shell-read`, `shell-write`, `shell-resize`, `shell-close` operations (machine and lease) | Android, Linux guest, macOS guest | Adapter interface behind `terminal`; the public operations become deprecated aliases | The polled offset/base64 model stays host-internal (`GuestChunkShells`, `RunnerSession.pty()`) |
| macOS helper `/v1/shell/*` (guest-internal) | macOS guest | Adapter transport | None |
| `guest/windows/terminal.ts` ConPTY component | Windows guest | Adapter, once a provider binds it | No provider binding today; absent from descriptors |
| iOS simulator | — | Not offered | iOS has no shell (`capabilities()` sets `pty: false`) |

## Commands

Version 1. Run one bounded command and collect its result. There is no input
stream; use [terminal](#terminal) for interactive work.

### Operations

| Operation | Kind | Request (after `id`) | Result |
| --- | --- | --- | --- |
| `run` | mutation | `{argv, timeoutMs?}` | `{exitCode, signal, timedOut, durationMs, stdoutBase64, stderrBase64, stdoutBytes, stderrBytes, truncated, terminationConfirmed}` |
| `cancel` | mutation | `{operation}` | Descriptor-optional. No public cancel exists; the Linux ledger cancels internally on authorization loss (`cancelRequested`) |

The result shape is the Linux workspace receipt
([Linux command operations](linux-command-operations.md)), which is the only
one that reports exit status, signal and termination evidence. Fields an
adapter cannot observe are `null`, and the descriptor declares it with
`limits.reportsExitStatus: 0`. Success requires exit code 0, no signal, no
timeout and confirmed termination; a definite pre-exec failure is `failed`
without a result; anything uncertain is `unknown`.

### Limits

| Limit key | Linux workspace | Android device shell | Source |
| --- | --- | --- | --- |
| `argvBytes` | 65,536 bytes of JSON | 100 items of at most 4,096 characters | `linux-operations.ts`; `operationRequest()` |
| `captureBytes` | 262,144 bytes combined | 4 MiB output (`MAX_OUTPUT`), 6 MiB encoded result | Linux runner report; `providers/mobile.ts` |
| `timeoutMs` | Optional, 1–1,800,000, default 30,000; accepted only on workspace version 1 leases, refused with 400 on legacy Linux leases | Not accepted | `LinuxLeases.createOperation()` in `linux-leases.ts`; `operationRequest()` |
| `startBeforeSeconds` | 120 after submission, never extended | 120 queue expiry | [Linux command operations](linux-command-operations.md); [devices](devices.md#delivery-and-recovery) |
| `lane` | 1 queued, dispatched or unknown per assignment (429) | 32 queued per host (429) | Same |

### Mapping

| Existing surface | Runtime | New operation | What the adapter normalizes |
| --- | --- | --- | --- |
| `POST /v1/leases/{id}/operations` `{action: "shell", arguments: {argv}}` (Linux ledger) | Linux workspace | `commands/run` on `lease:` | None; receipt fields already match |
| `POST /v1/machines/{id}/operations` and `/v1/leases/{id}/operations` `shell` | Android | `commands/run` | `output` text becomes `stdoutBase64`; exit status is reported only where adb proves it, else `null` with `reportsExitStatus: 0` |
| `shell` operation on a Linux guest (generic lease ledger or owned machine) | Linux guest | Not offered yet | `capabilities()` in `control/leases.ts` marks `command: true` for every `guestAccess` image, so the operation is admitted, but the guest service has no `shell` action and refuses it with `capability_unsupported` (`guest/server.ts`). The descriptor will not offer `commands/run` here until a guest adapter exists |
| iOS, macOS guest, Windows guest | — | Not offered | `shell` is "unavailable on iOS"; no macOS or Windows command adapter exists |

## Display

Version 1. See the screen: single frames, interactive remote framebuffer
views, live video and recordings.

### Operations

| Operation | Kind | Shape | Result or stream |
| --- | --- | --- | --- |
| `screenshot` | read | Queued, `{}` | `{data, mediaType: "image/png", width?, height?}` |
| `view` | session | `POST .../display/sessions` `{id}` | RFB 3.8 in both directions; input ownership controls (see [input](#input)) |
| `live` | session | `POST .../display/live` `{id, ttlSeconds?}` | Fragmented MP4 segments (`init`, `media`); no finish receipt |
| `record` | session | `POST .../display/recordings` `{id, fps, durationSeconds, bitRate}` | Fragmented MP4 with a verified finish receipt |

`view`, `live` and `record` are separate session families today with their own
tables and brokers, so they keep their own sub-resources rather than sharing
`/sessions`. Their quotas are not all separate: live captures and recordings
share four capture slots per host (`control/mobile-video-sessions.ts`, 429 when
all four are in use), while live-view rows and display sessions have their own
limits. The new routes keep that sharing. Watching and recording the same device are mutually exclusive:
409 `device_live_view_active` or `device_recording_active`.

### Limits

| Limit key | Value | Source |
| --- | --- | --- |
| `view` quotas | 4 per machine, 16 per host, 8 per credential, 8 per owner per host, 64 retained rows per machine over 300 s; 429 | `OwnerDisplaySessions` (`control/display-sessions.ts`) |
| `live` quotas | 4 per machine, 16 per host, 8 per credential, 64 retained rows per machine over 300 s; no per-owner limit; 429 `live_view_limit` | `limits()` in `control/live-views.ts` |
| `record` quotas | 4 capture slots per host; 429 | `control/mobile-video-sessions.ts` |
| `liveTtlSeconds` | 10–120 | `control/live-views.ts` |
| `liveEpochSeconds` | 180 per capture epoch | [visual SDK](visual-sdk.md#live-screen-views) |
| `recordSeconds` | 1–180 at exactly 30 fps, `avc1` | `control/mobile-video-sessions.ts`, `protocol/session-protocol.ts` |
| `frameBytes` | Client decode budget, 64 MiB RGBA default | `visual-sdk.ts` |
| `encodings` | `raw`, `desktopSize`; `tightPng` only with a caller decoder | [visual SDK](visual-sdk.md) |

### Mapping

| Existing surface | Runtime | New operation | What the adapter normalizes |
| --- | --- | --- | --- |
| `screenshot` operation (machine or lease) | Android, iOS, Linux guest (graphical) | `display/screenshot` | None. The macOS helper adapter refuses it as a queued operation (`GuestHelperAccess.control()` in `control/sessions.ts`); macOS frames come from a display session until a screenshot adapter exists |
| `/v1/machines/{id}/display-sessions` | Desktop guests; Android and iOS on hosts offering `mobileDisplay` | `display/sessions` on `machine:` | None |
| `POST /v1/leases/{id}/sessions` capability `display` | Generic lease ledger, non-headless | `display/sessions` on `lease:` | Member moves into the target |
| `/v1/machines/{id}/live-views`, `/v1/leases/{id}/live-views` | Owned Android and iOS; leased Android | `display/live` | Lease live views refuse non-Android (`control/live-views.ts`) |
| `/v1/machines/{id}/video-sessions`, `/v1/leases/{id}/video-sessions` | Owned Android and iOS; leased Android | `display/recordings` | iOS lease recording is refused today |
| `guest/display.ts`, `providers/simulator-display.ts`, `guest/windows/desktop.ts` | Linux and macOS guests, simulators, Windows | Adapter transports | Windows has no provider binding; absent from descriptors |
| Linux workspace lease | — | Not offered | Headless; only `command`, `pty` and `files` (`linux-leases.ts`) |

## Input

Version 1. Send pointer, key, text and device inputs.

### Operations

| Operation | Kind | Request (after `id`) | Notes |
| --- | --- | --- | --- |
| `tap` | mutation | `{x, y}` | Integers 0–32,768; Android pixels, iOS points |
| `swipe` | mutation | `{x, y, toX, toY, durationMs}` | `durationMs` 1–10,000 |
| `text` | mutation | `{text}` | At most 16,000 characters, no NUL; Android single-line ASCII |
| `key` | mutation | `{key}` | Android key name or code; iOS HID code or button name |
| `rotate` | mutation | `{orientation}` | `PORTRAIT`, `PORTRAIT_UPSIDE_DOWN`, `LANDSCAPE_LEFT`, `LANDSCAPE_RIGHT`; devices only |
| `location` | mutation | `{latitude, longitude}` | Finite, within ±90 and ±180; devices only |

All six are queued operations with receipts, validated by
`operationRequest()` in `protocol/device-operations.ts`. Inside a display
`view` session, input uses the existing ownership protocol instead: take
control, receive an ownership state (`owned`, `busy`, `view-only`,
`reset-uncertain`, `stale`, `not-ready`), send discrete actions with
caller-owned UUIDs, read their receipts, release control. Raw RFB key and
pointer events acknowledge dispatch only and are never replayed
([visual SDK](visual-sdk.md#input-and-recovery)).

Errors: `input_busy`, `input_stale`, `input_reset_uncertain` and
`input_rejected` (all 409) keep their meanings; a lost reset acknowledgement
blocks ownership handover until positive recovery.

### Mapping

| Existing surface | Runtime | New operation | What the adapter normalizes |
| --- | --- | --- | --- |
| `tap`, `swipe`, `text`, `key` operations | Android, iOS | `input/*` | Coordinate space is declared in the descriptor (`limits.coordinateSpace`) instead of documented per platform |
| Same operations on a graphical Linux or macOS guest | Linux guest, macOS guest | Display-session actions only | The guest services refuse these as queued operations (`guest/server.ts`); inside a display session the semantic actions `tap`, `text`, `key` and `accessibility-action` are accepted (`guest/display.ts`), `swipe` is not. The descriptor lists queued input operations only for Android and iOS |
| `rotate`, `location` operations | Android, iOS | `input/rotate`, `input/location` | Refused elsewhere (`DEVICE_ONLY` in `control/consumer-operations.ts`) |
| Display session input controls | Desktop guests, simulators | `display/sessions` input controls | None |
| `guest/windows/input.ts`, macOS held input ([macOS display input](macos-display-input.md)) | Windows, macOS guests | Adapters | Windows has no provider binding |

## Accessibility

Version 1. Read the native accessibility tree and act on one node.

### Operations

| Operation | Kind | Request (after `id`) | Result |
| --- | --- | --- | --- |
| `tree` | read | `{}` | A `canaveral-accessibility-v1` snapshot: `snapshotId`, `capturedAt`, `source`, `coordinateSpace`, `nodes`, `truncated`, `coverage` |
| `raw` | read | `{}` | Descriptor extension `native.hierarchy`: Android UI Automator XML or iOS accessibility JSON, unnormalized |
| `act` | mutation | `{snapshotId, nodeId, nativeAction}` | Action receipt; the provider revalidates identity, freshness and bounds before input |

`tree` results fit the 6 MiB receipt limit, so `tree` is a queued operation;
the stream session with capability `accessibility` remains as the transport
for lease snapshots until its alias is removed.

### Limits

| Limit key | Value | Source |
| --- | --- | --- |
| `snapshotBytes` | 6 MiB | `MAX_INSPECTION_BYTES`, `MAX_SNAPSHOT_BYTES` |
| `nodes` | 2,000 | `MAX_INSPECTION_NODES` |
| `depth` | 30 | [scoped accessibility](scoped-accessibility.md) |

### Mapping

| Existing surface | Runtime | New operation | What the adapter normalizes |
| --- | --- | --- | --- |
| `accessibility` operation (machine or lease) | Android, iOS, Linux guest (AT-SPI), macOS guest | `accessibility/tree` | None; snapshots already share the schema |
| `hierarchy` operation | Android, iOS | `accessibility/raw` | Declared as an extension, not core |
| `accessibility-action` operation and display-session action | Android, iOS, Linux guest (queued or in a session); macOS guest (in a session only) | `accessibility/act` | Requires input ownership inside a display session; as a queued operation it is admitted with capability `hierarchy` as today |
| `POST /v1/leases/{id}/sessions` capability `accessibility` | Generic lease ledger | `accessibility/tree` on `lease:` | Snapshot moves from stream to receipt |
| `guest/windows/accessibility.ts` | Windows guest | Adapter | No provider binding |
| Headless guests, Linux workspace | — | Not offered | `capability_unsupported` today (`accessibility-sdk.ts`) |

## Apps

Version 1. Install, launch and manage applications on device targets.

### Operations

| Operation | Kind | Request (after `id`) | Notes |
| --- | --- | --- | --- |
| `list` | read | `{}` | Installed app inventory |
| `upload` | mutation | Artifact upload resource: `{format, bytes, sha256}`, then chunks and complete | 512 KiB chunks at sequential offsets; `apk` or simulator `.app.tar` |
| `install` | mutation | `{artifact}` | `artifact` is an uploaded artifact UUID (`install-uploaded`) or a host-configured artifact name (`install`, `machine:` only) |
| `inspect-install` | read | `{operation, artifact}` | Evidence for an uncertain install |
| `launch` | mutation | `{app}` | Android `package/activity`; iOS bundle ID |
| `terminate`, `uninstall` | mutation | `{app}` | |
| `open-url` | mutation | `{url}` | |
| `permission` | mutation | `{app, permission, state}` | `grant`, `revoke`, and `reset` on iOS machines. On leases it stays gated by the `command` capability (`control/consumer-operations.ts`), so iOS lease members, which have no `command`, cannot use it; Android lease members can grant or revoke, and `reset` is refused |
| `logs` | read | `{}` | Android last 200 logcat lines; iOS last minute |

The upload resource keeps the existing app-artifact contract
([mobile control](mobile-control.md)): receipts `{id, target, format, bytes,
sha256, received, state, chunkBytes}`, states `uploading`, `ready`, `deleted`,
resumable by reading `received`. An uncertain `install-uploaded` must be
inspected and resolved (`POST /v1/operations/{install}/resolve`) before the
artifact or machine is deleted.

### Limits

| Limit key | Value | Source |
| --- | --- | --- |
| `chunkBytes` | 512 KiB | [mobile control](mobile-control.md#current-implementation) |
| `controllerArtifactBytes`, `controllerArtifacts` | 8 GiB and 128 live artifacts across the whole controller, not per host | `STORAGE_BYTES` and the count check in `reserveArtifact()` (`control/app-artifacts.ts`) |
| `applicationArtifactBytes` | 2 GiB (a quarter of the controller total) per application for lease uploads | `APPLICATION_UPLOAD_SHARE` (`control/lease-app-artifacts.ts`) |
| `leaseArtifacts` | 4 per lease | `LEASE_ARTIFACTS` |
| `installExpirySeconds` | 1,800 | `control/consumer-operations.ts` |

### Mapping

| Existing surface | Runtime | New operation | What the adapter normalizes |
| --- | --- | --- | --- |
| `apps`, `launch`, `terminate`, `uninstall`, `open-url`, `logs` operations | Android (capability `command`), iOS (capability `files`) | `apps/*` | Admission capability differs per platform today (`iosAppActions`); the descriptor reports the result |
| `permission` operation | Android; iOS machines only | `apps/permission` | Lease admission stays `command`-gated, so an iOS lease descriptor does not offer it |
| `install`, `install-uploaded`, `inspect-install` operations | Android, iOS | `apps/install`, `apps/inspect-install` | `install` and `install-uploaded` merge; the artifact form selects the source |
| `/v1/machines/{id}/app-artifacts`, `/v1/app-artifacts/{id}/...` | Owned Android and iOS | `apps/upload` on `machine:` | Artifact routes nest under the target |
| `/v1/leases/{id}/app-artifacts/...` | Leased Android (`apk`) and iOS (`ios-app-tar`) | `apps/upload` on `lease:` | Member moves into the target. The format follows the member's template; there is no Android-only gate at creation (`reserveArtifact()` in `control/app-artifacts.ts`), although [mobile control](mobile-control.md#lease-recording-and-large-installs) documents `apk` only |
| Desktop guests, Linux workspace, Windows | — | Not offered | No app adapter exists |

## Network

Version 1. Port tunnels between a target and the caller.

### Operations

| Operation | Kind | Shape | Notes |
| --- | --- | --- | --- |
| `tunnel` | session | `POST .../network/tunnels` `{id, direction, devicePort, idleSeconds?}` | `reverse` or `forward`; the target never chooses a destination |
| `list` | read | `GET .../network/tunnels` | Tunnels of this target visible to the caller |

The tunnel receipt and relay protocol are those of
[lease port tunnels](mobile-control.md#lease-port-tunnels), including
`mappingRemoved` and the stream credit protocol. Port forwarding into a desktop
guest's network is not offered and must not be added through this capability
without a new isolation design, per the accepted tunnels-only decision.

### Limits

| Limit key | Value | Source |
| --- | --- | --- |
| `devicePort` | 1,024–65,535 for `reverse`, 1–65,535 for `forward`; 5555 refused | [mobile control](mobile-control.md#routes) |
| `idleSeconds` | 10–3,600, default 600 | Same |
| `tunnelsPerTarget` | Application policy `limits.tunnelsPerLease`, 0–8 | [applications](applications.md) |

Errors keep their codes: `tunnels_not_permitted`, `tunnel_limit`,
`tunnel_host_limit`, `tunnel_identity_limit`, `tunnel_residue_limit`,
`tunnel_port_busy`, `tunnel_mapping_failed`, `tunnel_mapping_lost`.

### Mapping

| Existing surface | Runtime | New operation | What the adapter normalizes |
| --- | --- | --- | --- |
| `/v1/leases/{id}/tunnels` (open, list, read, close, attach) | Leased Android emulator on a host declaring `leaseTunnelProtocol: 1` | `network/tunnels` on `lease:` | Member moves into the target |
| `providers/android-tunnels.ts` (`openTunnel`) | Android | Adapter | None |
| `machine:` targets, other runtimes | — | Not offered | Account-owned devices are excluded from tunnel hosts by design |

## Lifecycle

Version 1. Start, stop, park and remove a target's runtime.

### Operations

| Operation | Kind | Request (after `id`) | Today |
| --- | --- | --- | --- |
| `start`, `stop` | mutation | `{}` (no request UUID) | `POST /v1/machines/{id}/desired` with `{state: "running" | "stopped"}`. `desired()` in `control/machines.ts` stores only the state, with no request identity, so these two operations keep that behaviour: no receipt, idempotent by state. UUID receipts are deferred; they need a new durable ledger and are a later schema change |
| `power-off` | mutation | `{}` | `POST /v1/machines/{id}/power-off`; Apple VMs (Linux, macOS) only |
| `delete` | mutation | `{}` | `POST /v1/machines/{id}/delete`; Apple VMs and Android or iOS devices on a matching runtime host; requires confirmed stop |
| `park`, `restore`, `park-abort`, `restore-abort`, `delete-parked`, `abandon` | mutation | As today's cold-storage bodies | `/v1/machines/{id}/cold-storage/*`; persistent Apple Linux machines only ([cold storage](cold-storage.md)) |
| `snapshot` | mutation | — | Descriptor-optional. Not implemented on any runtime |

Lease targets offer no lifecycle operations: lease-owned machines are refused
with 409 (`control/lifecycle.ts`, `control/machines.ts`) and use lease renew,
release and cleanup on `/v1/leases/{id}`. Warm-pool membership and device
baselines are host-level administrator actions
(`/v1/hosts/{id}/warm-pool`, `control/baselines.ts`), not target operations.

Receipts are the existing lifecycle intents (`machine_power_offs`,
`machine_deletions`) and cold-storage requests; a request UUID belongs to one
operation forever, and reuse for another is 409 `conflict`, as today.

### Mapping

| Existing surface | Runtime | New operation | What the adapter normalizes |
| --- | --- | --- | --- |
| `POST /v1/machines/{id}/desired` | All owned machines | `lifecycle/start`, `lifecycle/stop` | None; same handler, no receipt |
| `POST /v1/machines/{id}/power-off`, `/delete` | See operations table | `lifecycle/power-off`, `lifecycle/delete` | Runtime gate moves from `requestIntent()` into the descriptor |
| `/v1/machines/{id}/cold-storage/*` | Persistent Apple Linux | `lifecycle/park` and related | `delete` becomes `delete-parked` to avoid clashing with machine deletion |
| Providers' `reconcile`, `stopForCleanup`, `removeOwnedStorage` | All | Host module lifecycle, not consumer routes | See [host modules](host-modules.md) |

## Shared building blocks

These interfaces are sketches of what will live in `coordination/src/protocol/`.
Each reuses an implemented type where one exists; the names in comments are the
current homes.

```ts
// protocol/targets.ts
export type TargetKind = 'machine' | 'lease';
export type TargetRef =
  | { kind: 'machine'; machineId: string }
  | { kind: 'lease'; leaseId: string; member: string };
export function parseTarget(segment: string): TargetRef;   // 400 invalid_request on any deviation
export function formatTarget(target: TargetRef): string;   // canonical lowercase form

// protocol/capabilities.ts
// CapabilityName is defined by stage 3 in protocol/host-module.ts and reused here,
// so stage 3 does not depend on stage 4 types.
import type { CapabilityName } from './host-module.ts';
export interface CapabilityDescriptor<Operation extends string = string> {
  version: 1;
  ready: boolean;
  operations: readonly Operation[];
  limits: Readonly<Record<string, number | readonly string[]>>;
  paths?: 'absolute' | 'container' | 'workspace';
  extensions?: Readonly<Record<`${string}.${string}`, unknown>>;
}
export interface TargetDescriptor {
  target: string;
  kind: TargetKind;
  platform: { os: string; mode: string; arch: string };
  isolation?: string;
  state: 'ready' | 'starting' | 'stopped' | 'unknown' | 'ended';
  capabilities: Partial<Record<CapabilityName, CapabilityDescriptor>>;
}

// protocol/receipts.ts  (generalizes OperationRequest/OperationReceipt in protocol/device-operations.ts)
export type ReceiptState = 'queued' | 'succeeded' | 'failed' | 'unknown';
export interface OperationIntent { id: string; target: string; capability: CapabilityName; operation: string; body: unknown }
export interface OperationReceipt<Result = unknown> {
  id: string; target: string; capability: CapabilityName; operation: string;
  state: ReceiptState; updatedAt: string; result?: Result;
}
export interface ReceiptStore {
  /** Stores intent before dispatch. Identical replay returns the stored receipt; changed intent throws the ledger's conflict code. */
  admit(intent: OperationIntent): { created: boolean; receipt: OperationReceipt };
  /** First terminal state wins; later reports return the stored receipt. */
  settle(id: string, state: Exclude<ReceiptState, 'queued'>, result: unknown): OperationReceipt;
  read(id: string): OperationReceipt | undefined;
}

// protocol/chunked-transfer.ts  (reuses ByteReader, ByteWriter, VerifiedDownload, copyUpload,
// copyDownload, transferSize from protocol/transfers.ts and UploadReader from protocol/session-protocol.ts)
export interface TransferIntent { id: string; direction: 'upload' | 'download'; path: string; bytes?: number; sha256?: string; replace?: boolean }
export interface ChunkedUpload {
  begin(intent: TransferIntent): Promise<void>;
  write(offset: number, data: Uint8Array): Promise<number>;            // returns the next offset
  finish(bytes: number, sha256: string): Promise<{ durable: true }>;  // unknown outcome is thrown, never retried
  abort(): Promise<'removed' | 'unknown'>;
}
export interface ChunkedDownload extends VerifiedDownload {}

// protocol/stream-session.ts  (reuses SessionChannel, SessionSide, encodeControl, validateRelayMessage)
export interface StreamSessionView {
  id: string; target: string; capability: string; generation: string; protocol: 'canaveral-session-v1';
  state: 'pending' | 'attaching' | 'ready' | 'detached' | 'closed' | 'expired' | 'revoked' | 'disconnected';
  createdAt: string; attachBefore: string; authorizationDeadline: string;
}
export interface StreamSessionPolicy {
  attachSeconds: number;              // 30 today
  perTarget: number; perHost: number; perCredential: number;
  reconnectSeconds?: number;          // terminal only
  authorized(view: StreamSessionView): boolean;  // re-checked on every relayed message
}

// protocol/bounded-list.ts
export interface BoundedList<T> { entries: T[]; truncated: boolean }
export function boundedList<T>(items: Iterable<T>, cap: number, compare: (a: T, b: T) => number, maxBytes?: number): BoundedList<T>;

// protocol/pinned-path.ts  (reuses guestPath, PinnedDirectory, PinnedStage from protocol/transfers.ts)
export type PathNamespace = 'absolute' | 'container' | 'workspace';
export interface PathPolicy {
  namespace: PathNamespace;
  /** Opens every component through a pinned parent with no following of links out of the root. */
  open(path: string, app?: string): Promise<PinnedDirectory & { name: string }>;
}

// protocol/adapters.ts  -- what a host module implements per capability
export interface AdapterContext {
  machine: Readonly<Record<string, unknown>>;
  image: Readonly<Record<string, unknown>>;
  folder: string;
  authorized(): boolean;   // assignment-bound; re-checked before every effect
  signal: AbortSignal;
}
export interface FilesAdapter {
  descriptor(ctx: AdapterContext): CapabilityDescriptor<'list' | 'read' | 'write' | 'transfer' | 'stat' | 'delete'>;
  list?(ctx: AdapterContext, path: string, app?: string): Promise<BoundedList<FileEntry>>;
  read?(ctx: AdapterContext, path: string, app?: string): Promise<{ data: Uint8Array; mediaType: string }>;
  write?(ctx: AdapterContext, path: string, data: Uint8Array, app?: string): Promise<{ bytes: number; sha256: string; durable: true }>;
  upload?(ctx: AdapterContext, path: string, reader: ByteReader, size: number, replace: boolean, app?: string): Promise<{ uploaded: number; durable: true }>;
  download?(ctx: AdapterContext, path: string, app?: string): Promise<VerifiedDownload>;
}
export interface FileEntry { name: string; kind: 'file' | 'directory' | 'symlink' | 'other'; size?: number; modifiedAt?: string }
// TerminalAdapter, CommandsAdapter, DisplayAdapter, InputAdapter, AccessibilityAdapter,
// AppsAdapter, NetworkAdapter and LifecycleAdapter follow the same pattern: a descriptor()
// and one optional method per operation. Their methods wrap today's Runtime members in
// host.ts (control, operate, desktop, openVideo, openTunnel, installArtifact, removeOwnedStorage).
```

## Conformance suites

Each capability ships one suite, proposed at
`coordination/test/conformance/<capability>.ts`, that runs against every
adapter through a fixture. An adapter is "implemented" for a capability only
when it passes the suite for every operation its descriptor claims.

An adapter fixture must expose:

| Member | Purpose |
| --- | --- |
| `adapter` | The adapter under test, constructed with fixture transports only |
| `context()` | A fresh `AdapterContext` with a controllable `authorized()` and `signal` |
| `revoke()` | Makes `authorized()` false, to test fencing between steps |
| `seed(state)` | Places files, apps, processes or screen content the suite reads back |
| `observe()` | Reports what actually happened in the fixture (files written, inputs dispatched, processes started), so the suite can check that a refused call had no effect |
| `failAt(point)` | Injects a failure or a lost acknowledgement at a named point (before dispatch, after dispatch, before publication, after publication) |
| `limits` | The limits the fixture's descriptor declares, so the suite can test the boundary and one past it |

The suite checks, for every claimed operation:

1. The descriptor validates against the schema and claims only operations the
   adapter implements; an unclaimed operation returns `capability_unsupported`
   and `observe()` shows no effect.
2. Requests at each declared limit pass; one past the limit is refused before
   any effect.
3. Path escapes, link escapes and the wrong namespace are refused (files, apps).
4. `revoke()` before dispatch prevents the effect; `revoke()` during a
   multi-step operation fences it with no further effect.
5. A failure injected after dispatch of a mutation yields `unknown`, never
   `failed`, and nothing replays it.
6. Identical replay returns the stored receipt without a second effect;
   changed intent under the same UUID returns the old handler's status and code.
7. Stream capabilities: attach window, per-message reauthorization, message
   size limits and close semantics.

The suite checks the contract, not native behavior. Native acceptance stays a
separate record per runtime, as today.

## Adapter migration order

All nine capabilities migrate in stage 4. The order follows two rules: build
each shared block with the first capability that needs it, and move the
capabilities with the most duplicated implementations first. Five stacked pull
requests:

| PR | Scope | Why here |
| --- | --- | --- |
| 1 | Target grammar, descriptor route, `capability_unsupported` rules, receipt store, conformance harness; **lifecycle** | Lifecycle needs only receipts and touches no guest transport, so it proves the target routes, authorization table and alias headers on the simplest surface |
| 2 | Bounded listing, pinned path, chunked transfer; **files** | Files has the most separate implementations (macOS helper, Windows root, Linux guest service, Linux workspace, Android, iOS) and builds the blocks apps reuses |
| 3 | Stream session block; **terminal** and **commands** | Terminal is the first stream capability; commands shares its adapters (`shell-*`, `shell`) and the Linux ledger |
| 4 | **display**, **input** and **accessibility** | They share the display session, input ownership and snapshot revalidation, so they move together |
| 5 | **apps** and **network** | Device-only today; apps reuses the chunked transfer from PR 2, network reuses the stream session from PR 3 |

Each PR adds the unified routes and SDK calls for its capabilities, turns the
old routes into aliases with deprecation headers, and lists its wire and
export changes in its description.

## Wire changes

The host heartbeat offer can carry `capabilityAdapters`, a bounded array
keyed by installed template ID, revision and architecture. Each entry describes
the machine surface and can separately describe an explicitly offered lease
template. Claims do not convey target identity, permission or readiness.
The controller intersects host-side operations with its own template and
admission rules. Android pinned listing requires a positive helper binding.

Heartbeat device jobs may carry `capabilityDispatch` containing
`provenance: "unified"` and, for lease jobs, the admitted member. Absent or
legacy provenance keeps legacy execution. Admission stores the unified marker
in the existing free-form result column while the operation is queued. Public
queued receipts omit that metadata. Settled pinned file operations retain
provenance alongside the stored result so an identical unified replay can be
distinguished from legacy work. Drain these jobs before rolling back the controller binary. Older controllers ignore
unknown offer fields and older hosts omit the offer, preserving legacy
descriptors and dispatch.

## Compatibility

- The unified routes, descriptor route and SDK calls are added in **0.10.0**.
- Every old route keeps working as an **alias**: same method, path, request
  validation, status codes and a **byte-identical response body** to 0.9.0.
  An alias keeps its current handler and ledger. Where the new route reuses
  that handler, the alias only translates the request and formats the old
  body. Where the new route needs a stricter adapter than the old one (pinned
  file access on Android, for example), the old route keeps its old
  implementation unchanged rather than being moved onto the new adapter.
- From 0.10.0 every aliased response adds two headers:
  `Deprecation: @<unix seconds of the 0.10.0 release>` (RFC 9745) and
  `Link: </v1/targets/{target}/...>; rel="successor-version"` naming the
  concrete successor URL. No `Sunset` header is sent until a removal date is
  fixed. Headers are additive; no body changes.
- Old routes are removed **no earlier than 0.12.0**, and only in a release
  whose notes list each removed route.
- WebSocket attach paths for the new session routes must be added to the
  attach-path check in `control/sessions.ts` and the upgrade
  dispatcher in `main.ts`; the old attach paths stay.
- The packaged [OpenAPI document](consumer-api.md) gains the new routes in
  0.10.0 and marks the aliases `deprecated: true`.

### Old → new route map

| Old route (0.9.0) | New route |
| --- | --- |
| `POST /v1/machines/{m}/operations` `list-files` / `push` / `pull` | `POST /v1/targets/machine:{m}/files/list` / `write` / `read` |
| `POST /v1/leases/{l}/operations` `list-files` / `push` / `pull` (member `p`) | `POST /v1/targets/lease:{l}:{p}/files/list` / `write` / `read` |
| `POST /v1/leases/{l}/transfers`, `GET .../{id}`, `POST .../{id}/steps`, `GET .../steps/{n}` | `POST /v1/targets/lease:{l}:primary/files/transfers`, `GET .../transfers/{id}`, `POST .../transfers/{id}/steps`, `GET .../steps/{n}` |
| `POST /v1/leases/{l}/sessions` capability `upload` / `download` | `POST /v1/targets/lease:{l}:{p}/files/transfers` (mode `stream`) |
| `/v1/machines/{m}/terminal-sessions[/{s}[/close|/reconnect]]` and attach | `/v1/targets/machine:{m}/terminal/sessions[/{s}[/close|/reconnect]]` and attach |
| `POST /v1/leases/{l}/sessions` capability `pty` | `POST /v1/targets/lease:{l}:{p}/terminal/sessions` |
| `shell-open` / `shell-read` / `shell-write` / `shell-resize` / `shell-close` operations | `terminal/sessions` (stream); no per-call successor |
| `POST /v1/leases/{l}/operations` `shell` (Linux ledger) | `POST /v1/targets/lease:{l}:primary/commands/run` |
| `shell` operation (machine or generic lease) | `POST /v1/targets/{t}/commands/run` |
| `screenshot` operation | `POST /v1/targets/{t}/display/screenshot` |
| `/v1/machines/{m}/display-sessions[...]` and attach | `/v1/targets/machine:{m}/display/sessions[...]` and attach |
| `POST /v1/leases/{l}/sessions` capability `display` | `POST /v1/targets/lease:{l}:{p}/display/sessions` |
| `/v1/machines/{m}/live-views[...]`, `/v1/leases/{l}/live-views[...]` | `/v1/targets/{t}/display/live[...]` |
| `/v1/machines/{m}/video-sessions[...]`, `/v1/leases/{l}/video-sessions[...]` | `/v1/targets/{t}/display/recordings[...]` |
| `tap` / `swipe` / `text` / `key` / `rotate` / `location` operations | `POST /v1/targets/{t}/input/tap` (and so on) |
| `accessibility` / `hierarchy` / `accessibility-action` operations | `POST /v1/targets/{t}/accessibility/tree` / `raw` / `act` |
| `POST /v1/leases/{l}/sessions` capability `accessibility` | `POST /v1/targets/lease:{l}:{p}/accessibility/tree` |
| `apps` / `launch` / `terminate` / `uninstall` / `open-url` / `permission` / `logs` operations | `POST /v1/targets/{t}/apps/list` / `launch` / `terminate` / `uninstall` / `open-url` / `permission` / `logs` |
| `install` / `install-uploaded` / `inspect-install` operations | `POST /v1/targets/{t}/apps/install` / `inspect-install` |
| `/v1/machines/{m}/app-artifacts`, `/v1/app-artifacts/{a}[/chunks|/complete|/delete]` | `/v1/targets/machine:{m}/apps/artifacts[/{a}[/chunks|/complete|/delete]]` |
| `/v1/leases/{l}/app-artifacts[/{a}[...]]` | `/v1/targets/lease:{l}:{p}/apps/artifacts[/{a}[...]]` |
| `/v1/leases/{l}/tunnels[/{t}[/close]]` and attach | `/v1/targets/lease:{l}:{p}/network/tunnels[/{t}[/close]]` and attach |
| `POST /v1/machines/{m}/desired` | `POST /v1/targets/machine:{m}/lifecycle/start` or `stop` |
| `POST /v1/machines/{m}/power-off` / `delete` | `POST /v1/targets/machine:{m}/lifecycle/power-off` / `delete` |
| `POST /v1/machines/{m}/cold-storage/{park,restore,delete,park-abort,restore-abort,abandon}` | `POST /v1/targets/machine:{m}/lifecycle/{park,restore,delete-parked,park-abort,restore-abort,abandon}` |
| `GET /v1/operations/{id}`, `GET /v1/leases/{l}/operations/{id}`, `GET /v1/machines/{m}/cold-storage/requests/{id}` | `GET /v1/targets/{t}/operations/{id}` |

Routes that stay as they are: `/v1/leases` and `/v1/leases/{id}` (acquire,
list, inspect, renew, release, credential), `/v1/requests`,
`/v1/operations/{install}/resolve`, `/v1/machines` and `GET /v1/machines/{id}`,
every `/v1/hosts/...` and `/v1/runners/...` route, and the dashboard's
same-origin gateway.

## Open decisions

These are recorded for the owner; the contract above takes the recommended
option.

1. **Transfer modes.** Keep both `steps` (Linux workspace) and `stream` (lease
   sessions) behind one creation route (recommended), or converge every
   runtime on `steps`. Converging removes a mode but adds per-step host
   latency to runtimes that stream today.
2. **Lifecycle `start`/`stop` receipts.** Deferred (decided): version 1
   reuses `/desired` unchanged. Adding UUID receipts needs a new durable
   ledger and is a separate schema change.
3. **Accessibility `tree` transport.** Move lease snapshots from a stream
   session to a queued receipt (recommended; the 6 MiB limit already fits), or
   keep the stream as the only lease path.
4. **Uniform replies.** Version 1 keeps each ledger's statuses and conflict
   codes (200 or 201; `conflict` or `idempotency_conflict`). A version 2
   could return 201 for every new intent and one conflict code; that changes
   observable behaviour and needs its own deprecation cycle.
