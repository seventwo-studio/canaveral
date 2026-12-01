# Standalone host

Status: proposed (1 December 2026). This is the stage 5 contract of the
[component boundaries](component-boundaries.md) plan. Nothing here is
implemented yet. It adds a wire surface (the host-local API) and one additive
heartbeat field; both are listed under [wire changes](#wire-changes).

A standalone host is `canaverald` running with no controller: it serves a local
API for its own inventory, module status and the
[capability routes](capability-contracts.md) of machines created locally. The
same host can later enroll with a controller and keep its local API, or never
enroll at all.

This is not `canaveral local`. That command (`local.ts`) starts a full
controller, dashboard and optional host on loopback with private state. A
standalone host runs no controller code.

## What does not change

- **An enrolled host starts exactly as today.** `canaverald --config FILE
  --state DIR` and `canaverald --setup-file FILE --state DIR` (`cli.ts`) keep
  their behavior, flags, outputs and state layout. With no local API
  configuration, no socket, port or credential file is created and no new code
  path runs at startup.
- Enrollment, the host identity credential, heartbeats, assignment handling,
  lost-host rules, update drain and lease deadlines are unchanged.
- `--check` and `--inventory` keep running without enrollment, as today.

## Selecting standalone mode

Standalone mode and the local API are always selected explicitly. Nothing
infers them from a missing URL, a missing enrollment credential or a failed
enrollment.

| How the host starts | Controller link | Local API |
| --- | --- | --- |
| `canaverald --config FILE --state DIR` (with `--url` and enrollment as today) | Yes | Only if the configuration has a `localApi` section |
| `canaverald --standalone --config FILE --state DIR` | No; `--url`, `--setup-file`, `--enrollment-token-file` and `CANAVERAL_ENROLLMENT_TOKEN_FILE` are refused with `--standalone` | Yes; `--standalone` without a `localApi` section uses the defaults below |

Today a new host without an enrollment credential stops with "A new host needs
an enrollment credential." (`HostRunner.connect()` in `host.ts`). That stays
true without `--standalone`.

```json
{
  "localApi": {
    "listen": { "socket": "local-api/api.sock" },
    "credentialStore": "local-api/credentials.json"
  }
}
```

Paths are relative to the state directory unless absolute.

## Listening

**Default: a Unix domain socket with owner-only permissions**, at
`<state>/local-api/api.sock`. The host creates `<state>/local-api` with mode
0700 and the socket with mode 0600, owned by the host's user, and refuses to
start if either already exists with wider permissions or another owner, or if
the path is a symbolic link.

Why a socket rather than loopback TCP, from what the codebase already does:

- A loopback TCP port is reachable by every local user and process. The
  [lease port tunnel boundary](mobile-control.md#boundary) records exactly this
  problem for adb's unauthenticated `127.0.0.1:5037` and chose a Unix socket
  inside a 0700 directory instead.
- Private state already follows this pattern: `canaveral local` creates its
  state with mode 0700 and its lock and credentials 0600 (`local.ts`), and
  `privateOutput()` (`account-cli.ts`) creates secrets exclusively with 0600
  and no link following.
- The bearer credential still applies on the socket. File permissions are the
  first gate, the credential the second.

A socket path is at most 103 bytes on macOS and 107 on Linux; the host refuses
a longer path at startup with the resolved path in the message, as the tunnel
configuration does today.

**Optional: loopback TCP**, only when configured as
`"listen": { "host": "127.0.0.1", "port": 8877 }` (or `::1`). Any other address
is refused: like the controller, which allows plain HTTP only on loopback
(`main.ts`), the local API has no TLS in this stage. Remote use goes through a
controller. Windows hosts (Hyper-V) use this option because the socket
permission model above is not available there; that path has no native
acceptance and is marked as such in `--check` output.

The local API never shares a listener, port or socket with anything else, and
it never accepts browser requests: requests with an `Origin` header are
refused, as on the controller.

## Host-local credential

The local API accepts only host-local credentials.

| Property | Rule |
| --- | --- |
| Format | 32 random bytes as base64url (43 characters), matching the existing token pattern `^[A-Za-z0-9_-]{43,128}$` |
| Creation | `canaverald local-api credential create --state DIR --name NAME --scope SCOPE... --output FILE`. The secret is written once to `FILE` with `privateOutput()` semantics: exclusive create, mode 0600, no link following, never overwriting. It is never printed, never accepted or emitted in argv or environment variables, and never logged |
| Storage | The host stores only `{id, name, scopes, createdAt, revokedAt, hash}` in the credential store (mode 0600). `hash` is SHA-256 over `"canaveral-host-local:" + secret`, domain-separated like the Linux lease key hash (`"linux-lease:"`, `control/sessions.ts`), so a host-local secret can never match another credential's stored hash |
| Scopes | `host:read` (inventory, modules, machine list, descriptors), `host:access` (capability operations and sessions on local machines), `host:write` (create, change and delete local machines). Scopes never grant anything outside this host's local API |
| Rotation | Create a new credential, move clients to it, then revoke the old one. There is no in-place rotation, so a lost response cannot leave a client without a working secret |
| Revocation | `canaverald local-api credential revoke ID --state DIR`, or `list` to see metadata. The host re-reads the store on every request, so revocation takes effect for the next request and ends open sessions at their next authorization check, as owner display and terminal sessions are rechecked today |
| Use | `Authorization: Bearer <secret>` on every request; comparison by hash with a timing-safe compare |

Credential commands work on the state directory directly, so whoever can run
them already has the host operator's filesystem authority; they need no
running host.

**Separate authority.** A host-local credential is refused by the controller,
and the local API refuses every other credential: operator and admin tokens,
account sessions and personal tokens, application and lease keys, enrollment
and setup tokens, the host identity credential, runner credentials and guest
credentials. None of those grants local API access, and a host-local
credential grants nothing at the controller or inside a guest. This is rule 7
of the [component boundaries](component-boundaries.md#rules).

## Routes

All routes use the controller's request and error conventions: exact JSON
bodies, a 1 MiB ordinary body limit, no query strings unless stated, no
caching, and the error envelope `{error, message, code, requestId, retryable}`
from the [error catalogue](error-codes.md).

| Route | Scope | Result |
| --- | --- | --- |
| `GET /v1/host` | `host:read` | `{id, version, mode: "standalone" \| "enrolled", modules: [{name, kind, state}]}`; `id` is the host's local identity, not a controller ID |
| `GET /v1/host/inventory` | `host:read` | The same document `canaverald --inventory` prints: hardware, configured offers and runtime checks |
| `GET /v1/host/modules` | `host:read` | Each [module](host-modules.md)'s `check()` result and declared capabilities |
| `GET /v1/machines`, `GET /v1/machines/{id}` | `host:read` | Local machines only, with `origin: "local"` |
| `POST /v1/machines` | `host:write` | Create a local machine from an installed template; the body is today's machine request (`validateMachineRequest()` in `control/machines.ts`) with a caller UUID; 201 new, 200 identical replay, 409 `request_conflict` |
| `GET /v1/targets/{target}/capabilities` | `host:read` | [Descriptor](capability-contracts.md#descriptors) for a local machine |
| `/v1/targets/{target}/...` capability routes | `host:access`, `host:write` for lifecycle | As in [capability contracts](capability-contracts.md), for `machine:` targets that are local machines |

Only `machine:` targets exist locally. `lease:` targets, accounts,
applications, leases, requests, events, usage, enrollment, host and runner
routes are controller concepts and return 404 `not_found` on the local API.

A controller-assigned machine is not a local target. On an enrolled host its
ID returns 404 on the local API; it is controlled through the controller only.

## Local and controller work on one host

| Concern | Rule |
| --- | --- |
| Ownership | Every machine on the host has exactly one origin, `local` or `controller`, recorded in host state when it is created or assigned and never changed. Local machines live in their own store (`<state>/local-machines.sqlite`) |
| Identity | A controller assignment whose machine ID equals a local machine's ID is refused, and so is the reverse. Neither side adopts the other's machine, storage or receipts |
| Capacity | The host keeps one capacity ledger for both. Each new local machine and each new assignment is admitted against the host's remaining capacity (`capacity` in the host configuration). A controller assignment that no longer fits is refused through the existing failed-assignment report, never overcommitted |
| Controller view | The heartbeat gains an additive `localReservation: {cpu, memoryMiB, diskGiB}` field so placement can account for local work. A controller that ignores the field still cannot overcommit the host, because the host refuses at admission; it can only place work the host then refuses |
| Duplication | The controller never sees local machines as its machines and never creates, moves or duplicates them. Lost-host rules stay as they are |
| Enrolling later | A standalone host with local machines may enroll. Local machines stay local; there is no transfer of a local machine into controller ownership in this stage |
| Updates and drain | Local machines and open local sessions count as busy for update idle checks and drain, the same as assignments |

## Turning the local API off

- Remove `--standalone` and the `localApi` section, then restart. The host
  creates no listener, and it removes its own socket file at startup if the
  file is still there and is a socket it owns.
- Revoke credentials that should not work if the API is turned on again
  (`credential revoke`); the credential store is otherwise left in place.
- Local machines are not deleted or stopped by turning the API off. They keep
  their desired state and are still reconciled and swept by their modules.
  `canaverald --check` reports local machines that no API can reach, so the
  operator can turn the API back on and delete them.
- Starting without `--standalone` and without enrollment fails as today; it
  never falls back to standalone mode.

## Wire changes

| Change | Kind | Release |
| --- | --- | --- |
| Host-local API (routes above), served by `canaverald` | New surface | 0.10.0 at the earliest, behind explicit selection |
| `canaverald --standalone` and `canaverald local-api credential ...` | New CLI | Same |
| Heartbeat `localReservation` | Additive field; older controllers ignore it | Same |

The local API reuses the [capability contracts](capability-contracts.md); it
introduces no second shape for any capability. New error codes, if any are
needed, are added to the error catalogue in the implementing pull request.

## Acceptance limits

Portable fixtures can show that the local API authorizes correctly, refuses
foreign credentials, keeps origins apart and enforces capacity. They do not
show that a standalone host runs real machines. Standalone mode is
**fixture-verified only** until it passes native acceptance on at least one
Apple host and one Linux host, each creating, controlling and deleting a local
machine and then enrolling with local work present. Until then it is not
called supported. Windows loopback-only operation needs its own native
acceptance and stays unsupported until it has one. Each module keeps its
existing native acceptance status.
