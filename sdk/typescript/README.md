# Canaveral TypeScript SDK

Use the same API as the CLI and dashboard. The SDK is strict ESM and has no
runtime dependencies. It uses standard Fetch, Web Crypto and WebSocket APIs.
Use Node.js 22.12 or later or a browser in a secure context (including loopback).

```ts
import { CanaveralClient, paginate } from "@canaveral/sdk";

// Browser: same-origin /api/v1 and the HttpOnly session cookie.
const browser = new CanaveralClient();

// Node: pass the installation URL, including /api/v1, and its credential.
const node = new CanaveralClient({
  baseUrl: "https://canaveral.example/api/v1",
  credentials: { kind: "bearer", token: sessionToken },
});

for await (const organisation of paginate(cursor => node.listOrganisations({ cursor }))) {
  // Process each visible organisation.
}
```

For scoped project keys, use `credentials: { kind: "projectKey", token }`.
To obtain a bearer session, call `signIn` with `delivery: "bearer"` on an
anonymous client, then create a credentialed client with the returned token.
In a browser use `delivery: "cookie"`.

## Mutations and errors

Each foundation operation (installation, nodes, join tokens, organisations,
members, setup, projects, grants, keys, the account, sessions and the watch)
has a method named after its OpenAPI operation ID. The generated schema and
routes cover the whole API, but later operations, such as workloads, volumes,
ephemeral requests and lease capabilities, have no method yet. Pass nested
path fields by name and JSON input under `body`. HTTP methods return
`{ data, version }`. A 204 has undefined data. When editing or deleting,
pass the numeric resource `version`. An organisation has no `version` field:
use the list item's `version` or the parsed ETag of an organisation response.
`ApiError` exposes the status, stable code and Retry-After.

Generated resource and operation IDs stay fixed across automatic retries.

### Uncertain mutations

The SDK keeps one invariant: once a mutation has been dispatched and no response
has established its outcome, the outcome stays unknown for that operation ID
until a response establishes it. A later refusal, an abort, a new error or the
end of the receipt window never turns an unknown outcome into a definite error.

A mutation whose outcome is unknown always rejects with
`UncertainMutationError`. The daemon may already have committed it. The error
carries the `operationId`, the `reason` from the most recent dispatch, the most
recent API problem for that operation as `apiError` (its `status` is also on the
error; a later abort or transport failure keeps it), the earliest replay time as
`retryAt` and the underlying failure as `cause`.

The daemon checks authentication, authorization and the cluster guards (such
as 409 `stale_incarnation`) before it looks up an operation's receipt. A refusal
of a same-ID retry from those checks says nothing about the earlier dispatch.
A code could establish an outcome only if the daemon returned it solely from
the receipt lookup or as a rejection it records in the receipt. The API does
not publish such a list yet, and the daemon can answer 409 `operation_conflict`
for a replay whose node changed after the earlier attempt committed. Until it
does, no refusal establishes an outcome: after an unknown outcome only a 2xx
settles it, and every refusal leaves it unknown:

| Response to a dispatch | No earlier dispatch is unknown | An earlier dispatch is unknown |
| --- | --- | --- |
| 2xx, a fresh commit or a replayed receipt | resolves | resolves |
| 409 `operation_conflict`, a recorded application rejection such as 409 `already_exists`, 412 `version_conflict`, 428 `precondition_required` or 409 `last_owner`, and 401, 403, 404, 400 `invalid_request`, 409 `stale_incarnation`, 413, 415, 422 budget and placement codes and every other code | `ApiError` | uncertain, `refused`, no automatic retry |
| 429 `rate_limited` or `receipt_quota_exceeded` | `ApiError` | uncertain, `refused`; `retryAt` honours `Retry-After` |
| 408, with or without a problem | uncertain, `timeout` | uncertain, `timeout` |
| 5xx from the daemon or a proxy, including 503 `unavailable` | uncertain, `server` | uncertain, `server` |
| Network failure after sending, a non-problem error response, or a cut or unreadable body | uncertain, `transport` | uncertain, `transport` |
| The caller's signal aborts during a dispatch or a retry delay | uncertain, `aborted` | uncertain, `aborted`; keeps `apiError` and `retryAt` |

`establishesOutcome(error)` applies this table to an `ApiError`. A 404 can hide
an inaccessible resource, so it never establishes the outcome of an earlier
dispatch. An abort before the first dispatch rejects with the signal's reason,
because nothing reached the daemon. Reads never report an uncertain outcome:
they retry a 408 `request_timeout` once without an operation ID, then reject
with `ApiError` or `TransportError`, and an abort rejects with the signal's
reason.

Replayable mutations retry `timeout`, `server` and `transport` outcomes
automatically. `mutationRetries` (default one) sets how many retries a
mutation gets before the error reaches the caller. Delays use capped
exponential backoff with jitter and honour `Retry-After`.

Check `error.canRetry` and call `await error.retry(signal)` with the original
authenticated account. The replay sends the full prepared request again,
including the operation ID, generated IDs, preconditions and serialized
input, which the error keeps in a private closure. It waits until `retryAt`,
also after an abort during a delay, and continues the backoff. After a
`refused` 401, sign in again first. A token client passes the new token of the
same account as `error.retry(signal, { token })`; receipts belong to the
account, not the session. The SDK replays only inside the 24-hour receipt
window. After it, `retry` rejects with an `UncertainMutationError` whose
`canRetry` is false. If the replay cannot be prepared, for example because a
cookie or anonymous client passes replacement credentials or the token cannot
be sent as a header, `retry` rejects with an `UncertainMutationError` for the
same operation, reason, `apiError` and `retryAt`, with the preparation error as
its `cause`. Nothing was sent, and that error can be retried in turn.

Sign-in, setup redemption and sign-out return or revoke a credential, so the
daemon keeps no replayable receipt: they are never retried and `canRetry` is
false. Re-read state to learn what happened. A new sign-in requires fresh IDs.
For setup of a new account, derive the login ID with `setupAccountId` and try
signing in. Check memberships after uncertain invitation acceptance and check
`getMe` after uncertain sign-out.

## First-owner invitations

Operators can read `ownerSetup` on an organisation and call `issueFirstOwnerSetup`
while it is pending. Pass the organisation ID, a fresh setup token and `ttlSeconds`.
The SDK generates the audit record ID unless you supply one. If the owner
already accepted, the call returns `first_owner_setup_complete`.

## Nodes and join tokens

Operators edit a node's name, roles, budgets and tenancy with `editNode`.
An invalid budget returns 422 with a JSON Pointer in `error.problem.field`.
`getNodeDefaults` and `setNodeDefaults` hold the roles and budgets a joining
node starts with. Call `createJoinToken` with `generateCredential("join")`
and an optional `ttlSeconds` between 60 and 86400 (default 900). The SDK generates the token ID unless
you supply one, and the token is never returned. `explainPlacement` previews a placement without reserving anything.
Pass `excludedNodes` as an array; the SDK sends it as one comma-separated
query value.

## Cluster administration

Operators can list, read, configure and remove nodes, rotate their public
identity material, read and change node defaults, manage join tokens and
preview placement. Use the resource version for node, default and token
mutations. Node changes use the installation watch. Join-token pages have
no watch cursor.

Use `getControlSet()` for the committed voter configuration, pending
membership intent, and the last confirmed configuration for enrolled hosts
still awaiting confirmation.

Use `getNodeUsage({ nodeId })` for configured, reserved and free capacity
from one ledger revision. Headroom is returned as a configured amount.

Read `getJoinMaterial()` before issuing a token. Generate the secret with
`generateCredential("join")` and pass it to `createJoinToken` and
`composeJoinString(material, token)`. The SDK and CLI share a golden for the
`cnv1` offer, which includes the secret. The create response and list contain
token metadata. Keep the token and offer only as long as needed for onboarding.

## Response compatibility

[Clients and the API](../../docs/architecture.md#clients-and-the-api) defines
OpenAPI as the SDK contract. The SDK's response policy is to discard additive
object fields, expose only known fields, and reject malformed known values.
`ApiResponse.hasUnknownFields` records when projection occurred. When editing,
send only the fields the user changed. If a route requires a replacement built
from a read, refuse the write when that response projected unknown fields. An
invalid HTTP payload reports `InvalidResponseError`. For a mutation that
may have committed, `UncertainMutationError.validationError` carries the
validation failure and the usual safe-replay path applies.

## Grant candidates

Call `listGrantCandidates({ organisationId, projectId, cursor })` to list
eligible organisation memberships by display name. The organisation ID is a
required query parameter even though the project ID is in the path. Pass this
method to `paginate` to read all candidates. Candidate pages have no watch
checkpoint. Use the list item’s `version` for organisation updates without
an extra GET.

## Watches

Use `collectPages` for the first page's watch checkpoint plus all list items.
Pass the checkpoint, a scoped `relist` callback and an `onChange` callback to
`watchResources`. The latter returns a function that closes the connection
and cancels pending reconnects. Compare resource versions if applying events
directly to cached rows; a frame can arrive again after a reconnect.
The SDK delivers frames one at a time and keeps one invariant. At most one
callback (`onChange`, `onCheckpoint` or `relist`) runs at a time. A reconnect or
relist never starts while a callback from an earlier connection is in flight:
recovery waits for that callback to settle. Nothing from an earlier connection
touches the view after recovery starts, and memory stays bounded.

If `onChange` or `onCheckpoint` returns a promise, later frames wait until it
settles, and the resume cursor advances only after a callback completes, to
the cursor the SDK received in that frame. `onChange` receives a frozen copy of
the frame, so a callback cannot move the resume point. A callback that never
settles holds the stream and its recovery, by design, because skipping it would
break the one-at-a-time order. Pass `onStall` to be told when a callback
(`onChange`, `onCheckpoint` or `relist`) is still pending after `stallAfterMs`
(default 30 seconds); it reports once per callback and changes nothing. If a
callback throws or rejects, also after its socket closed, the SDK reports the
error to `onError`, closes the stream without advancing the cursor past that
frame and relists before accepting another frame. When a stream closes, the SDK
drops the frames it queued; the next connection resumes from the cursor and
receives them again. A connection queues at most `maxPendingFrames` frames
(default 1024) behind a pending callback; on overflow the SDK closes it and
resumes from the cursor. The SDK calls `relist` at first start when no
snapshot cursor was supplied, after close code 4409 and after a failed
callback. Close code 4401 surfaces `signed-out` and 4403 surfaces
`access-lost`; both end the subscription. Store unavailability and failed
handshakes reconnect with a jittered delay and resume the existing cursor.
Browsers hide the failed upgrade status and its `Retry-After` header.

Cookie watches use the browser's WebSocket automatically. In Node, bearer and
project key watches require a `socket(url, protocol, headers)` factory capable
of adding the supplied Authorization header to the upgrade. The native
browser-style constructor does not support custom headers. Pass credentials
in the header, never in the URL or subprotocol.

## Build and contract

Use Node.js 24.11.0 to match the `foundation-web` CI job. Run these checks
from `sdk/typescript`:

```sh
npm ci --ignore-scripts --no-audit --no-fund
npm run check:generated
npm run typecheck
npm test
npm run build
npm run docs:api
```

Run `npm run generate` after changing the root OpenAPI file. Types are generated
with openapi-typescript 7.10.1 (MIT). Generate the local HTML reference in
`build/api/` with `npm run docs:api`. It uses Swagger UI Dist 5.31.0
(Apache-2.0) and includes its licence and notice.
Serve that directory to read the reference. Build output goes to `dist/`.
The generator audits every OpenAPI schema and emits runtime routes and response
rules for the client's bound HTTP methods and watch frames. Identical inline
schemas and error response tables share their generated definitions. Unwrapped
operations remain available in the complete generated public types.
