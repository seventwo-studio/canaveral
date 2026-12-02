# Application identities

The [packaged OpenAPI contract](consumer-api.md) describes implemented consumer
HTTP requests and responses, including credential roles and compatibility limits.

Implemented controller API. Application identities are
separate from the administrator account and runner identities. They authorize
only their pinned image catalogue and owned lease lifecycle endpoints. They do
not authorize host inventory, administrative machines, inference, enrollment,
image imports or other applications' leases.

An administrator creates an application with `POST /v1/consumers`:

```json
{
  "id": "9415f91b-569d-4d93-a09d-8f7f903a8463",
  "name": "Build agent",
  "templates": [{"id": "ubuntu-desktop", "revision": "4", "arch": "arm64"}],
  "limits": {
    "resources": {"cpu": 4, "memoryMiB": 8192, "diskGiB": 96},
    "activeLeases": 2,
    "defaultTTLSeconds": 1800,
    "maxTTLSeconds": 3600,
    "maxLifetimeSeconds": 86400,
    "provisioningTimeoutSeconds": 900
  }
}
```

The image revision must already exist in the controller catalogue. An empty
allowlist is valid and permits no acquisition. Repeated creation under an existing
application UUID returns conflict rather than another secret. Inspect the existing
record after an uncertain response, then rotate its credential if needed.

The creation response returns `credential` once. Only its hash is stored. Keep it
in the consuming application's secret store or a protected file; do not put it in
a URL, browser storage, command arguments or committed configuration. List responses
never contain credentials. No existing administrator account is replaced.
Application credentials currently remain valid until rotated or revoked; automatic
application-key expiry is not implemented. Lease deadlines independently bound
subordinate lease access.

Administrative paths are:

| Method and path | Behavior |
| --- | --- |
| `GET /v1/consumers` | List application policy and revocation state |
| `POST /v1/consumers` | Create a pinned policy and return its credential once |
| `POST /v1/consumers/{id}/credential` | Rotate credential; body `{}`; previous application credential stops working |
| `POST /v1/consumers/{id}/revoke` | Revoke identity; body `{}`; cannot reactivate by rotation |

A template can pin a [device baseline](warm-pool-and-baselines.md#an-explicit-operator-choice):
a prepared device state that carries whatever its preparer installed or signed in to.
Allowlisting such a template is the only way an application reaches that state, and its
catalogue entry shows the `baseline` name, revision and digest.

The application credential authorizes `GET /v1/environments/templates` and the
[implemented lease lifecycle subset](leases.md). Catalogue entries include pinned
capabilities and availability; availability requires an online, healthy host that
explicitly advertises lease execution protocol 1. Ordinary administrative runners
remain unavailable for consumer placement until deadline enforcement and owned
cleanup are implemented. A catalogue capability is a template contract, not proof
that a particular machine is ready or that an unimplemented platform adapter works.

An entry with `isolation: "shared-host"` is an iOS simulator template. A lease of it runs as
ordinary processes of the Mac host's user and is not isolated from that host; allowlist it
only for applications that run trusted code. See
[iOS simulator leases](mobile-control.md#ios-simulator-leases).

Revocation invalidates application and subordinate lease authorization. Active
leases transition to released with cleanup pending on the controller's next
transaction. Host reservations remain until positive reclamation. Credential
rotation changes only the application credential; rotate a lease credential at
`POST /v1/leases/{id}/credential` to invalidate its previous scoped key.

`limits.tunnelsPerLease` is an optional integer from 0 to 8: the number of
[port tunnels](mobile-control.md#lease-port-tunnels) one lease may hold at once. It
defaults to 0, so a policy without it, including every policy stored before
21 November 2026, permits no tunnels. Administrator and catalogue responses return it
normalized. A tunnel also needs a host that declares `leaseTunnelProtocol`
([lease eligibility](lease-eligibility.md#lease-tunnel-declaration)). Tunnels reserve no
capacity and do not count against `resources`. The limit is part of the immutable policy:
to allow tunnels for an existing application, create a replacement application.

Current policy is immutable. To change an allowlist or limits, create a new
application and revoke the old identity under an explicit migration plan. An
in-place policy editor and application dashboard are not implemented yet.

## TypeScript lifecycle and access SDK

The [consumer SDK](consumer-sdk.md) loads private application or lease credentials,
discovers the catalogue and manages leases with caller-owned mutation UUIDs.
`coordination/src/sdk/index.ts` adds scoped sessions, terminals, display, accessibility
and streaming files to the HTTP client in `sdk/consumer-client.ts`. No SDK method
silently retries input, renews a lease or substitutes operator credentials.

`ConsumerClient.fromCredentialFile({baseUrl, credentialFile, caFile?})` loads an
application key. `LeaseClient.fromCredentialFile({baseUrl, leaseId, credentialFile,
caFile?})` loads an existing lease key without rotation. The explicit
`scopedLease(leaseId)` exchange rotates the scoped key; losing its response can
revoke the previous key without returning a usable replacement. Inspect with the
application key before deliberately exchanging again. Never log key responses.

`createSession({id, member, capability})`, `session(id)`, `closeSession(id)` and
`connectSession(metadata)` retain exact lease/member/generation bindings. Sessions
use `canaveral-session-v1`, controls bounded to 16 KiB and binary messages bounded
to 64 KiB. Reconnection uses a new session ID and never replays unconfirmed input.
Closing a stream does not release its lease.

[Terminals](terminal-sdk.md) have independent input/output and resizing.
[Display](visual-sdk.md) keeps view-only capture separate from exclusive input and
durable action receipts. [Accessibility](scoped-accessibility.md) returns a complete,
integrity-checked native snapshot without taking input ownership. Streaming uploads
require a durable finish; downloads require count/digest and source verification.
`downloadToFile` adds private staging and explicit replacement policy; see
[recovery](client-recovery.md) for publication uncertainty.

All these methods require a supported controller route and a bound, eligible
provider. Portable SDK fixtures do not enable consumer placement on ordinary native
runners, qualify detached-command cancellation or establish live platform parity.

<a id="st-535-application-egress-grant-unimplemented-contract"></a>

## ST-535 application egress grant (controller implementation)

Controller status: implemented in TypeScript, with additive legacy-compatible
storage and portable tests. Runtime and native acceptance remain separate gates.

Add optional administrator creation field
`linuxEgress:{enabled:false}`; if supplied, this object has exactly the one
boolean field. Absence normalizes to false. Administrative list/get returns the
normalized object. It applies to Linux workspace-v2 leases across this
application's image grants; image grant routes do not get an independent egress
switch. Consumers cannot supply or override it on acquisition, waiting requests,
operations, sessions or transfers. Reject such unexpected fields with 400.
Policy `public-https-v1` is enforced by the satellite and is not a consumer choice.

Persist the normalized grant in the existing application specification JSON;
read older stored specifications lacking it as false. Existing application
creation replay/conflict rules remain. Snapshot into each new lease/assignment
atomically at admission, not when the runner eventually claims it. Old active
leases remain unchanged and cannot gain network access by renewal. The current
immutable-policy model remains: to change egress, create a replacement application
and revoke the old one under an explicit migration plan. Do not add an in-place
toggle in this tranche. Revocation ends subordinate authority and closes existing
flows when observed by the satellite; loss of controller contact is bounded by
local lease expiry, not instantaneous remote revocation. Admin enablement never
relaxes [destination denials](linux-egress-policy.md).

### Linux workspace box concurrency

A box is a queued `linux-lease` request for an approved workspace image; it is not a new request kind. Administrator application `limits.maxConcurrentBoxes` is an optional positive safe integer, defaulting to `activeLeases` and normalized in administrator responses. Existing stored policies remain valid. It counts Linux workspace leases from admission until their held reservation is released, including released, expired or failed leases awaiting positive cleanup (`workspaceRemoved` and `dataPlaneClosed`). Direct acquisition and queued admission enforce it under the same write lock. Over-limit requests wait without a reservation; direct acquisition returns 429. `activeLeases` keeps its existing meaning.
