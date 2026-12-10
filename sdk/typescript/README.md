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

Each operation has a method named after its OpenAPI operation ID. Pass nested
path fields by name and JSON input under `body`. HTTP methods return
`{ data, version }`. A 204 has undefined data. When editing or deleting,
pass the numeric resource `version`. An organisation has no `version` field:
use the list item's `version` or the parsed ETag of an organisation response.
`ApiError` exposes the status, stable code and Retry-After.

Generated resource and operation IDs stay fixed across automatic retries.

### Uncertain mutations

A mutation whose outcome is unknown always rejects with
`UncertainMutationError`. The daemon may already have committed it. The error
carries the `operationId`, a `reason`, the original API problem as `apiError`
when one arrived (its `status` is also on the error) and the underlying failure
as `cause`. Definite refusals, such as 4xx problems other than 408, stay
`ApiError`.

| Cause | `reason` | `apiError` | Automatic retry |
| --- | --- | --- | --- |
| 408 response, with or without a problem | `timeout` | the 408 problem, when present | replayable operations |
| 5xx response, from the daemon or a proxy | `server` | the problem, when present | replayable operations, honouring `Retry-After` |
| Network failure after sending, a non-problem error response or a cut or unreadable response body | `transport` | none | replayable operations |
| The caller's signal aborts after the request was sent, including during a retry delay | `aborted` | none | never |

An abort before the first request is sent rejects with the signal's reason,
because nothing reached the daemon. Reads never report an uncertain outcome:
they retry a 408 `request_timeout` once without an operation ID, then reject
with `ApiError` or `TransportError`, and an abort rejects with the signal's
reason.

Check `error.canRetry` and call `await error.retry(signal)` with the original
authenticated account. The replay sends the full prepared request again,
including the operation ID, generated IDs, preconditions and serialized
input, which the error keeps in a private closure. The SDK protects the
24-hour receipt window and delays retries with capped exponential backoff and
jitter. `mutationRetries` (default one) sets how many automatic retries a
replayable mutation gets before the error reaches the caller.

Sign-in, setup redemption and sign-out return or revoke a credential, so the
daemon keeps no replayable receipt: they are never retried and `canRetry` is
false. Re-read state to learn what happened. A new sign-in requires fresh IDs.
For setup of a new account, derive the login ID with `setupAccountId` and try
signing in. Check memberships after uncertain invitation acceptance and check
`getMe` after uncertain sign-out.

## First-owner invitations

Operators can read `ownerSetup` on an organisation and call `issueFirstOwnerSetup`
while it is pending. Pass the organisation ID, a fresh setup token and an expiry.
The SDK generates the audit record ID unless you supply one. If the owner
already accepted, the call returns `first_owner_setup_complete`.

## Nodes and join tokens

Operators edit a node's name, roles, budgets and tenancy with `editNode`.
An invalid budget returns 422 with a JSON Pointer in `error.problem.field`.
`getNodeDefaults` and `setNodeDefaults` hold the roles and budgets a joining
node starts with. Call `createJoinToken` with `generateCredential("join")`
and a `ttlSeconds` between 60 and 86400. The generated type requires it
because the contract gives it a default. The SDK generates the token ID unless
you supply one, and the token is never returned. `explainPlacement` previews a placement without reserving anything.
Pass `excludedNodes` as an array; the SDK sends it as one comma-separated
query value.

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
The SDK delivers frames one at a time. If `onChange` or `onCheckpoint`
returns a promise, later frames wait until it settles, and the resume cursor
advances only after a callback completes. If a callback throws or rejects, the
SDK reports the error to `onError`, closes the stream without advancing the
cursor past that frame and relists before accepting another frame. The SDK calls `relist` at first start
when no snapshot cursor was supplied and after close code 4409. Close code
4401 surfaces `signed-out` and 4403 surfaces `access-lost`; both end the
subscription. Store unavailability and failed handshakes reconnect with a
jittered delay and resume the existing cursor. Browsers hide the failed
upgrade status and its `Retry-After` header.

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
