# Standalone host

Status: fixture-verified (1 December 2026); native acceptance is pending. The
[Apple trial](#native-trial-apple) passed on one Mac on 2 December 2026; Linux
and the enroll step are pending. This
is the stage 5 contract of the [component boundaries](component-boundaries.md)
plan. It adds a wire surface (the host-local API) and one additive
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
  When Apple is configured, the `apple-native-helper` check fails if the
  installed storage helper is missing or non-executable. Until the helper is
  available, the standalone API refuses Apple machine creation and omits
  deletion from Apple machine capabilities. See [Apple host setup](running.md).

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

Every ancestor of the socket directory must be trusted: owned by root or the daemon user, and not group- or world-writable. Under a sticky directory such as `/tmp`, only a subdirectory owned by the daemon user is accepted. The socket is published in stages (bind a temporary name, `chmod`, write the marker, then rename it into place), so a crash leaves no half-published endpoint. Cleanup of a remembered socket never blocks startup while the API is off.

Missing directories are created one component at a time: the existing chain is validated first, and each new component is checked for ownership, mode `0700` and not being a symlink as soon as it is created.

## Host-local credential

The local API accepts only host-local credentials.

| Property | Rule |
| --- | --- |
| Format | 32 random bytes as base64url (43 characters), matching the existing token pattern `^[A-Za-z0-9_-]{43,128}$` |
| Creation | `canaverald local-api credential create --state DIR --owner OWNER --name NAME --scope SCOPE... --output FILE`. The secret is written once to `FILE` with `privateOutput()` semantics: exclusive create, mode 0600, no link following, never overwriting. It is never printed, never accepted or emitted in argv or environment variables, and never logged |
| Storage | The host stores only `{id, owner, name, scopes, createdAt, revokedAt, hash}` in the credential store (mode 0600). `hash` is SHA-256 over `"canaveral-host-local:" + secret`, domain-separated like the Linux lease key hash (`"linux-lease:"`, `control/sessions.ts`), so a host-local secret can never match another credential's stored hash |
| Scopes | `host:read` (inventory, modules, and the owner's machines and descriptors), `host:access` (capability operations and sessions on the owner's machines), `host:write` (create, change and delete the owner's machines). Every scope is bound to the credential's owner (see [local owners](#local-owners)). Scopes never grant anything outside this host's local API |
| Rotation | Create a new credential, move clients to it, then revoke the old one. There is no in-place rotation, so a lost response cannot leave a client without a working secret |
| Revocation | `canaverald local-api credential revoke ID --state DIR`, or `list` to see metadata. The host checks the credential against the current store on every request and every relayed session message, and at least every 250 ms for each open session even when no message flows. This is a stronger guarantee than today's: the controller's session monitors schedule a 250 ms pass but skip a pass while the previous one is still running (`control/sessions.ts`), so the local API must run the recheck independently of other session work. A revoked credential's sessions end within that interval |
| Updates | `create` and `revoke` are serialized by an exclusive lock file in the state directory. Each writes the whole store to a new private file, synchronizes it, renames it over the old one and synchronizes the directory, so a reader sees either the old or the new store, never a partial one. A command that cannot confirm the rename reports failure and changes nothing it cannot prove; `revoke` is safe to repeat |
| Use | `Authorization: Bearer <secret>` on every request; comparison by hash with a timing-safe compare |

Credential commands work on the state directory directly, so whoever can run
them already has the host operator's filesystem authority; they need no
running host.

### Local owners

An **owner** is a local name for whoever holds a set of credentials (for
example one per user or per CI job), chosen at creation and matching
`^[a-z0-9][a-z0-9-]{0,62}$`. Several credentials can share an owner; rotating
a credential keeps the owner. Ownership follows the controller's
`owns()` rule (`control/contracts.ts`), applied locally:

- Each local machine records the owner of the credential that created it,
  and never changes owner.
- Every effect checks that the credential's owner equals the machine's owner:
  at admission, again immediately before native dispatch, and on every
  relayed session message. A machine of another owner is 404 `not_found`,
  as a foreign machine is on the controller.
- Listing returns only the caller's machines. Inventory and module status are
  host-wide and need only `host:read`.
- There is no local administrator scope in this stage; an operator acts on
  another owner's machine by creating a credential for that owner.

**Separate authority.** A host-local credential is refused by the controller,
and the local API refuses every other credential: operator and admin tokens,
account sessions and personal tokens, application and lease keys, enrollment
and setup tokens, the host identity credential, runner credentials and guest
credentials. None of those grants local API access, and a host-local
credential grants nothing at the controller or inside a guest. This is rule 7
of the [component boundaries](component-boundaries.md#rules).

Each credential store is bound to one host ID and locked inside the store directory, so two daemon states can never share a store or race its writers. Lookups use a digest-keyed index with precomputed buffers. Besides the per-message checks, a 100 ms monitor rechecks each HTTP request while it runs and aborts it on revocation. This covers commands, file steps and artifact uploads.

Public machine UUIDs are scoped by owner. Each new machine gets its own native UUID, so one owner's create request cannot reveal whether another owner or the controller already uses an ID. The revocation monitor's timer is cleared when a request aborts, even if the adapter never settles.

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
| `GET /v1/machines`, `GET /v1/machines/{id}` | `host:read` | The caller owner's local machines only, with `origin: "local"` |
| `POST /v1/machines` | `host:write` | Create a local machine from an installed template; the body is today's machine request (`validateMachineRequest()` in `control/machines.ts`) with a caller UUID; 201 new, 200 identical replay, 409 `conflict` for a changed intent |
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
| Origin | Every machine on the host has exactly one origin, `local` or `controller`, recorded in host state when it is created or assigned and never changed. Local machines live in their own tables in the host's state database, so origin, local owner and capacity reservation commit in one transaction |
| Identity | A controller assignment whose machine ID equals a local machine's ID is refused, and so is the reverse. This matters because providers derive owned storage from the machine ID (for example `leaseStorage()` in `providers/ios.ts`). Neither side adopts the other's machine, storage or receipts |
| Admission | Local creation and controller assignment share one admission path. Before any native dispatch, one write transaction checks the ID against both origins, records origin and owner, and reserves capacity against the host's remaining `capacity` (host configuration). Nothing reaches a module until that transaction commits. A controller assignment that no longer fits is refused through the existing failed-assignment report, never overcommitted |
| Uncertain allocations | A reservation is released only when the module proves cleanup: confirmed stop and removal of owned storage, as providers already require today (`confirmExecutionStopped()`, `removeOwnedStorage()` in the `Runtime` interface of `host.ts`). An uncertain create, stop or delete keeps its reservation and its machine ID, is reported as unknown, and is never reused or adopted |
| Controller view | The heartbeat gains an additive `localReservation: {cpu, memoryMiB, diskGiB}` field so placement can account for local work. A controller that ignores the field still cannot overcommit the host, because the host refuses at admission; it can only place work the host then refuses |
| Duplication | The controller never sees local machines as its machines and never creates, moves or duplicates them. Lost-host rules stay as they are |
| Enrolling later | A standalone host with local machines may enroll. Local machines stay local; there is no transfer of a local machine into controller ownership in this stage |
| Updates and drain | Local machines and open local sessions count as busy for update idle checks and drain, the same as assignments |

Transitional states (`starting`, `stopping`) are persisted. The host learns their outcome by observing native state, never by replaying a launch. Controller inference and image jobs hold capacity exclusively in the same ledger, so local admission cannot overcommit against them. Controller reservation rows are released only with proof of native absence, and `canaverald local-api reservation list` and `release` let an operator act on retained rows. Today both the automatic and the operator absence checks require libvirt evidence; other runtimes keep their reservations until cleanup is proven by hand.

An interrupted image upload releases its hold only after scratch cleanup is durable. Offline recovery refuses to release while partial files or unbound artifacts remain. Releasing a reservation requires filesystem authority over the host state. Proving that libvirt has no such machine requires a privileged direct `qemu:///system` connection with an unfiltered domain inventory; an empty listing without that authority is treated as uncertain.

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
| Heartbeat offer `capabilityAdapters` and device-job `capabilityDispatch` | Additive internal host transport for opted-in dispatch and descriptor narrowing, detailed in [capability contracts](capability-contracts.md#wire-changes) | Same |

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

The portable fixtures cover:

- the owner-only socket (`0600` socket in an owned `0700` directory) and explicit loopback TCP;
- owner and scope checks before dispatch and on every session message;
- revocation of an idle session within 250 ms while an adapter is blocked;
- atomic admission of origin, owner and capacity, refusing collisions and over-capacity work;
- retained reservations for uncertain native work;
- a mixed host with local and controller work, counted through `localReservation`.

Current limits: local creation refuses templates that need controller
preparation, terminal reconnect is not advertised, and interrupted transfer or
artifact handles stay fenced across a restart.

### Native trial (Apple)

On 2 December 2026 a standalone `canaverald` with no controller ran on one Apple
silicon Mac with a headless Ubuntu arm64 template. It served inventory and
module status over the owner-only socket and created, started, stopped and
deleted local Apple VMs for two owners. Each owner got 404 on the other's
machine, and deletion released capacity and storage. The first delete failed
closed because the Rust `apple-native-helper` was not built in the source
checkout. `--check` did not report the missing helper. A retry after building it
completed the deletion. See the
[trial record](../coordination/native-acceptance/standalone-apple-host.md).
Status: Apple trial passed on one Mac; Linux pending. The enroll step with local
work present did not run, and capability routes other than lifecycle need a
guest-access template, which local creation does not yet accept.
