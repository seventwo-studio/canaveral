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
pass the numeric resource `version` (use the response's parsed ETag for
organisations). `ApiError` exposes the status, stable code and Retry-After.

Generated resource and operation IDs stay fixed across automatic retries.
On `UncertainMutationError`, check `error.canRetry` and call
`await error.retry(signal)` with the original authenticated account. The
error keeps the full prepared request, including generated IDs, preconditions
and serialized input, in a private closure. The SDK protects the 24-hour
receipt window and delays retries with capped exponential backoff and jitter.
On 5xx it also honours `Retry-After` (seconds or an HTTP date). The original
API problem is available as `error.apiError` when supplied. A 408
`request_timeout` replays the same prepared mutation. Reads retry a timeout
once without adding an operation ID.

Sign-in, setup redemption and sign-out have different recovery rules. A new
sign-in requires fresh IDs. For setup of a new account, derive the login ID
with `setupAccountId` and try signing in. Check memberships after uncertain
invitation acceptance and check `getMe` after uncertain sign-out.

## First-owner invitations

Operators can read `ownerSetup` on an organisation and call `issueFirstOwnerSetup`
while it is pending. Pass the organisation ID, a fresh setup token and an expiry.
The SDK generates the audit record ID unless you supply one. If the owner
already accepted, the call returns `first_owner_setup_complete`.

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
directly to cached rows. The SDK calls `relist` at first start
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
