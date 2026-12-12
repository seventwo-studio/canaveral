# Component boundaries

Superseded on 5 December 2026 by the [architecture](architecture.md), which replaces
the controller, host and SDK split with one program and two roles. This
document still describes the layout of the 0.9 TypeScript code.

Status: proposed (1 December 2026). This document sets the target boundaries
between Canaveral's parts and a staged route to them. Stage 1 and its import
check have landed (see [migration](#migration)); everything else is proposed.
The [current state](#current-state) section records where the code stands
today. Stages 3, 4 and 5 have their own contracts:
[host modules](host-modules.md), [capability contracts](capability-contracts.md)
and [standalone host](standalone-host.md).

Canaveral has four boundaries:

| # | Boundary | Owns | Depends on |
| --- | --- | --- | --- |
| 1 | Host | One machine's local resources: inventory, module lifecycle, guest channels, local state, self-update | Shared protocol only |
| 2 | Host modules | One runtime each (Apple VM, libvirt, Hyper-V, Android, iOS simulator, containers, model runtimes, cold storage) | The host module interface |
| 3 | Controller | Fleet intent: accounts, leasing, requests, placement, capacity, warm pools, events, usage | Shared protocol only |
| 4 | SDK | One package with modular entry points for connecting to a controller, a host or both | Shared protocol only |

```text
          ┌──────────────────────────── SDK (4) ────────────────────────────┐
          │ core · terminal · visual · accessibility · browser · video ·    │
          │ tunnel · transfer          CLI, MCP and dashboard build on it   │
          └───────────────┬───────────────────────────────┬─────────────────┘
                          │ controller API                │ host API (direct)
                          ▼                               ▼
                 ┌─────────────────┐   outbound    ┌─────────────────┐
                 │ Controller (3)  │ ◀──────────── │    Host (1)     │
                 │ lease · herd    │   host API    │ runs standalone │
                 └─────────────────┘               └────────┬────────┘
                                                            │ module interface
                                                   ┌────────┴────────┐
                                                   │ Host modules (2)│
                                                   └─────────────────┘
          Shared protocol: wire types, errors, receipts, framing (imported by all four)
```

## Rules

1. **Imports point at the shared protocol, never across.** The host, its
   modules, the controller and the SDK may import the shared protocol package.
   None imports another boundary's implementation. A type both sides need moves
   into the shared protocol; it is not imported from the side that defined it
   first.
2. **The host runs without a controller.** A host started with no enrollment
   serves its own local API: inventory, module status and the lease operations
   its modules support, authorized by a host-local credential. Enrollment adds
   the outbound controller link; it does not change what the host can do
   locally. Lost-host rules stay as they are: a controller treats a host it
   cannot reach as unknown and never duplicates its machines.
3. **Modules plug in through one interface.** The host discovers modules from
   configuration, not from a hard-wired list. A module declares its runtime
   kind, the [capabilities](#capability-contracts) it implements and its
   resource needs. The host routes work by capability. A module never talks to
   the controller; the host relays for it.
4. **One contract per capability, whatever the runtime.** File browsing on an
   iOS simulator and on a Linux VM use the same contract, the same consumer
   route shape and the same SDK call. Runtimes differ in what they support,
   which they declare, not in how they are addressed.
5. **The controller does not execute.** It decides who gets which machine,
   where and for how long, and records it. Execution, native helpers and guest
   access stay on hosts. The controller reaches hosts only through the host API
   over the host's outbound connection.
6. **One SDK, modular imports.** A single package exposes a core client and
   optional entry points per capability, so a consumer pulls in only what it
   uses. The same client types address either a controller or a host directly;
   the difference is the endpoint and credential, not the API shape. The CLI,
   MCP server and dashboard use the SDK instead of their own HTTP clients.
7. **Authority does not leak across boundaries.** Account, lease, enrollment,
   host-local, runner and guest credentials keep separate scopes. A credential
   valid at one boundary grants nothing at another unless the contract for that
   route says so.

The existing safety contracts carry over unchanged: callers persist mutation
UUIDs before dispatch, unknown outcomes require inspection or identical replay,
ownership checks sit at the effect boundary, and missing adapters fail closed.

## Capability contracts

A capability is something a consumer does with a target, whatever runs
underneath. A target is a leased machine, a device or a lease; a runtime is
the module that serves it (Apple VM, libvirt, Hyper-V, Android emulator, iOS
simulator, container). Each capability has exactly one contract, defined once
in the shared protocol:

| Part | What it holds |
| --- | --- |
| Descriptor | Capability name and version, the operations the target supports, and its limits (entry caps, chunk size, path roots, frame rates). A target advertises one descriptor per capability it offers. |
| Operations | Request and response types for each operation, the same for every runtime. |
| Errors | Stable codes from the [error catalogue](error-codes.md). A runtime that lacks an operation returns the existing `capability_unsupported` code (409, not retryable, nothing ran) and never invents its own. |
| Receipts | Mutation identity, intent comparison, unknown-outcome rules and replay, written once for the capability. |
| Extensions | Runtime-specific additions under a namespaced key (for example `ios.appContainer`), declared in the descriptor. The core operations never depend on them. |

The full stage 4 contract, with target addressing, descriptors, every
operation, limit and error, and the old-to-new route map, is
[capability contracts](capability-contracts.md).

One contract gives three things for free:

- **One route shape.** `/v1/targets/{target}/files/...` serves every runtime.
  The controller and the standalone host expose the same shape.
- **One SDK call.** `files.list(target, path)` works on any target whose
  descriptor offers it.
- **One adapter per runtime.** A host module implements the capability's
  adapter interface, and the host does the routing, authorization, receipts
  and relaying.

### Catalogue

The first set of capabilities, with the code that implements each one today.
They are separate implementations with separate routes and types, which is the
duplication this section removes.

| Capability | Core operations | Today |
| --- | --- | --- |
| Files | list, stat, read, upload, download, delete | macOS `CanaveralGuest` `/v1/files/<operation>`; Windows `guest/windows/files.ts` and `downloads.ts`; Linux `guest/chunk-files.ts` and lease transfers (`/v1/leases/{id}/transfers`); Android `android_transfer.c`; simulator and emulator files through the `mobile-native` crate. Consumers reach these through the `list-files`, `push` and `pull` operations (`/v1/machines/{id}/operations`, `/v1/leases/{id}/operations`), lease `upload` and `download` sessions, or `/v1/leases/{id}/transfers`, depending on the runtime. There is no `/v1/machines/{id}/files` route. |
| Terminal | open, attach, resize, write, reconnect, close | macOS guest shells, Windows `guest/windows/terminal.ts`, `guest/remote-terminals.ts`, the `mobile-native` PTY adapter, and `terminal-sdk.ts` |
| Commands | run, inspect, cancel | Linux command operations (`/v1/leases/{id}/operations`), mobile device commands |
| Display | open view, frames, close | macOS display input, Windows guest display, `simulator-display.ts`, Android and iOS video, live views |
| Input | pointer, keys, text, gestures | macOS display input, Windows `input.ts`, simulator input |
| Accessibility | tree, query, act | macOS guest accessibility, Windows `accessibility.ts`, scoped accessibility |
| Apps | install, launch, terminate, list | iOS apps and artifacts, Android apps, app artifacts |
| Network | tunnel, forward | lease tunnels, Android tunnels, `tunnel-sdk.ts` |
| Lifecycle | start, stop, snapshot, park, restore | providers, warm pool, cold storage |

### Shared building blocks

Most capabilities are built from a few structures that are written once and
reused:

- **Chunked transfer.** Begin with a UUID and declared size, send ordered
  chunks, finish with a digest, return a durable receipt. Used by files, app
  installs, image import and cold storage.
- **Stream session.** Open, attach, detach, reconnect within a window and
  close, with backpressure and an idle timeout. Used by terminals, display,
  video and live views.
- **Bounded listing.** Sorted entries, a hard cap and explicit truncation.
  Used by file listing, accessibility trees, app lists and inventory.
- **Pinned path policy.** Paths resolved under a declared root, with no
  following of symbolic links out of it. Used by every file-touching adapter.
- **Operation receipt.** Intent storage, comparison, unknown-outcome state
  and replay. Used by every mutation.

### Conformance

Each capability ships a conformance suite that runs against every adapter
through its fixture. An adapter is "implemented" for a capability only when it
passes that suite for the operations its descriptor claims. The suite checks
the contract, not native behaviour, so native acceptance remains a separate
record per runtime.

## Current state

Unified macOS file listing sorts the entries returned by the existing guest
helper bytewise. For directories over 2,000 entries, the helper truncates
before sorting and the adapter preserves its truncation flag.

Measured on main at `30462e9` by scanning imports in `coordination/src`.

| Boundary | Where it is today | Gap |
| --- | --- | --- |
| Host | `host.ts` (2,768 lines) and `canaverald.ts` | `host.ts` imports from 9 controller modules under `control/`. 13 files in `providers/` and `guest/` also import from `control/`. Startup expects an enrollment setup file; there is no standalone mode. |
| Host modules | `providers/`, `host-runtimes/`, `cold-storage/`, Rust crates and Swift helpers | Providers are chosen by a `switch` in `providers/index.ts`. The shared `NativeProvider` interface covers only `check` and `reconcile`, so mobile, inference, capture, terminals and cold storage are special-cased in `host.ts`. containerd has installer and detection support but no lease execution. |
| Controller | `control/` modules behind `createModule` | Close to target. One reverse import: `control/templates.ts` imports `host-deployment.ts`. |
| SDK | Nine entry files beside server code (`sdk.ts`, `consumer-client.ts`, `terminal-sdk.ts`, `visual-sdk.ts`, `accessibility-sdk.ts`, `browser-sdk.ts`, `video-sdk.ts`, `tunnel-sdk.ts`, `linux-transfer-sdk.ts`) | Controller-only. Published from the server package's exports. The dashboard has its own client in `dashboard/src/lib`. |

Most host-side imports from `control/` are shared contracts or utilities rather
than controller logic:

- wire and framing types: `session-protocol.ts` (`SessionChannel`,
  `GuestHelperBinding`, `WORKER_MESSAGES`), `devices.ts` (`OperationRequest`);
- transfer helpers: `transfers.ts` (`ByteReader`, `VerifiedDownload`,
  `PinnedDirectory`, `jsonBytes`, `uuid`, `guestPath`);
- template and config parsing: `templates.ts` (`loadHostConfig`,
  `HOST_RUNTIMES`, `runtimeFor`, baseline names);
- capability constants: `terminal-capability.ts`, `inference.ts`
  (`INFERENCE_HOST_PROVIDERS`).

A smaller set is host behaviour that lives in controller files and should move
to the host: `RunnerSessions` and `SqliteSessionReceipts` (`sessions.ts`),
`ImageLibrary` and `prepareImage` (`images.ts`), `InferenceRunner`
(`inference.ts`), `ProcessUsageCollector` (`infrastructure.ts`) and
`sshPreparation` and `userData` (`preparation.ts`).

## Migration

Each stage ships as one or more stacked pull requests (stage 4, for example,
as five). Every pull request keeps every portable check green and changes no
wire format unless its stage says so. A stage depends only on earlier stages:
stage 3 defines the capability name union in `protocol/host-module.ts`, and
stage 4 reuses it rather than stage 3 importing stage 4 types.

Progress: stage 1 moved `session-protocol.ts`, `transfers.ts`,
`terminal-capability.ts`, `templates.ts` and `host-deployment.ts` into
`protocol/`, and split the device operation contract into
`protocol/device-operations.ts`. That removed the `templates.ts` →
`host-deployment.ts` reverse import, and no provider or guest file imports
`control/` any more. `npm run check:boundaries` enforces the rules against
`script/boundary-allowlist.json`, which lists the 16 crossings left: five from
`host.ts` into controller behaviour, ten from `control/` into host code, and
one from a provider into the SDK. Top-level modules outside the four
boundaries (`errors.ts`, `consumers.ts`, `sqlite.ts` and the like) are not
classified yet.

1. **Shared protocol.** Move the shared contracts and utilities listed above
   into `coordination/src/protocol/`. Re-export from the old location only
   where it is a public package export. Add an import check to `npm run check`
   that fails when the host, modules, controller or SDK import across a
   boundary, with an allowlist that starts with today's exceptions and only
   shrinks.
2. **Host-owned behaviour and remaining contracts.** Move the host behaviour
   listed above out of `control/` into the host. Move the remaining shared
   contracts the check found into `protocol/` (`cold-storage/contracts.ts`,
   `updates/protocol.ts`, `updates/components.ts`, `updates/drain.ts`). Take
   the guest relays out of `control/sessions.ts`, and stop
   `providers/mobile.ts` importing the accessibility SDK. The allowlist reaches
   zero.
3. **Module interface.** Define the host module interface (kind, capabilities,
   resources, lifecycle, reconcile, sweep, close). Wrap existing providers and
   runtimes in it one at a time, starting with the simplest, and replace the
   `switch` with configuration-driven registration. Move the special cases out
   of `host.ts` as each module takes them over. Contract:
   [host modules](host-modules.md).
4. **Capability contracts.** Write the shared building blocks, then move all
   nine capabilities onto one contract each, in five stacked pull requests
   (lifecycle; files; terminal and commands; display, input and
   accessibility; apps and network). For each one: define the descriptor,
   types and errors; write the conformance suite; move the adapters onto it;
   add the unified route and SDK call. The old routes become aliases until at
   least 0.12.0. Contract: [capability contracts](capability-contracts.md).
5. **Standalone host.** Give the host a local API and host-local credential so
   it serves inventory and its modules' operations with no enrollment.
   Enrollment then adds the outbound controller link. This stage adds a wire
   surface. Contract: [standalone host](standalone-host.md).
6. **SDK.** Keep one published package, `canaveral-machines`, with no rename.
   Move the SDK source into `coordination/src/sdk/` with one core client and
   one module per capability contract, published as modular subpath exports.
   Make the client address a controller or a host. Move the CLI, MCP server
   and dashboard onto it. New subpath exports may be added; every current
   subpath export stays as an identical re-export until at least 0.12.0 (see
   [SDK package](#sdk-package)).

## SDK package

Decision: **one published package**, `canaveral-machines`, with no rename and
no second package. The SDK source moves out of the top level of
`coordination/src` into `coordination/src/sdk/`, one module per capability
contract plus a core client. The package keeps publishing modular subpath
exports, so a consumer imports only what it uses.

Every subpath in the root `package.json` `exports` at 0.9.0 stays available as
an identical re-export (same names, same types, same behavior) until at least
0.12.0:

| Subpath (0.9.0) | Source today | After stage 6 |
| --- | --- | --- |
| `.` and `./consumer-client` | `consumer-client.ts` | Re-export from `sdk/` |
| `./sdk` | `sdk.ts` | Re-export from `sdk/` |
| `./terminal-sdk`, `./visual-sdk`, `./accessibility-sdk`, `./video-sdk`, `./tunnel-sdk`, `./browser-sdk` | The matching `*-sdk.ts` file | Re-export from `sdk/` |
| `./app-artifacts` | `app-artifact-client.ts` | Re-export from `sdk/` |
| `./contracts` | `contracts.ts` (packaged schema reader) | Re-export from `sdk/` |
| `./browser-runtime` | `browser-runtime.ts` (a browser process service, not a client) | Stays where it is; it is not SDK code |

Adding exports is allowed and expected: new capability entry points are added
beside the existing ones (for example `canaveral-machines/sdk/files`), and
each addition is listed in its pull request. Existing subpaths are preserved,
not renamed or narrowed. The import check classifies `coordination/src/sdk/`
as the SDK zone once it exists.

## Where new code goes

| You are adding | Put it in | Notes |
| --- | --- | --- |
| A type, constant, validator or framing used by more than one boundary | `coordination/src/protocol/` | Wire types, error vocabulary, receipts, limits. No I/O, no SQLite, no native calls |
| Host behaviour: assignment handling, receipts on the host, guest channels, local state, the standalone API | `host.ts`, `canaverald.ts` and the host directories (`guest/`, `host-runtimes/`, `updates/`, `cold-storage/`) | Never imports `control/` or SDK files |
| Support for a runtime, or a capability adapter for one | `coordination/src/providers/` or the module's own directory | Implements the [host module](host-modules.md) interface; never talks to the controller |
| Controller logic: accounts, leasing, placement, capacity, routes | `coordination/src/control/` behind `createModule` | Never imports host or SDK code; reaches hosts only over the host API |
| A client for consumers, the CLI, MCP or the dashboard | The SDK files (later `coordination/src/sdk/`) | Imports only `protocol/`; one call per capability operation |
| A new capability or operation | First its contract in [capability contracts](capability-contracts.md), then `protocol/` types, then the conformance suite, then adapters | A runtime without it declares nothing and returns `capability_unsupported` |

### Reading `check:boundaries` failures

`npm run check:boundaries` (`script/check_boundaries.mjs`) prints one line per
problem and exits non-zero:

- `New boundary crossing: A -> B` means file `A` now imports file `B` across a
  forbidden boundary. Move the shared part of `B` into `protocol/` and import
  it from there in both places. Do not add the edge to the allowlist.
- `Resolved crossing still allowlisted; remove it: A -> B` means a listed
  crossing no longer exists. Delete that line from
  `script/boundary-allowlist.json` in the same pull request.

The allowlist only shrinks. To regenerate it after removing crossings, run
`node script/check_boundaries.mjs --write` and check that the diff only
deletes lines; a regeneration that adds a line is a new crossing and must be
fixed instead.

## Compatibility and versioning

- Canaveral is pre-1.0 and follows 0.x semantic versioning: a minor release
  (0.10.0, 0.11.0) may add and deprecate surfaces; a patch release does not
  change wire formats or exports.
- A replaced route stays as an alias that returns a byte-identical body, with
  `Deprecation` and `Link: <successor>; rel="successor-version"` headers, and
  is removed no earlier than 0.12.0 ([compatibility](capability-contracts.md#compatibility)).
- A moved SDK module stays importable from every 0.9.0 subpath as an identical
  re-export until at least 0.12.0. New exports are additive and may arrive in
  any minor release.
- Removal happens only in a minor release whose notes list each removed route
  and export.
- Every stage pull request lists its wire changes (routes, fields, headers,
  codes) and package export changes in its description, or states that it has
  none.

## Acceptance limits

The import check and portable tests can show that boundaries hold in the source
tree. They do not show that a standalone host, a newly wrapped module or a
direct host connection works on real hardware. Each provider wrapped in stage 3 or moved onto a capability contract in stage 4
keeps its existing native acceptance status, and stage 5 needs native acceptance
on at least one Apple and one Linux host before it is called supported.

## Core daemon and API clients

The Rust boundary check allows the API client to use only `canaveral-domain`
among workspace dependencies. Name future client crates with a `cli`,
`client`, `mcp`, or `dashboard` component separated by hyphens or
underscores, or set `package.metadata.canaveral.component = "client"` in
their manifest. The daemon cannot depend on workspace crates so marked.

The HTTP-client check examines direct non-development dependency declarations,
including explicit Hyper client features. Cargo metadata unifies resolved
dependencies and features across workspace roots and development targets.
The check therefore does not determine which transitive HTTP libraries or
additive features are active in a daemon-only build, or whether a transitive
library makes requests to the public API. The container engine legitimately
uses HTTP for OCI registry requests.

The daemon uses Hyper for ACME certificate issuance. The boundary check
limits the client adapter to the ACME transport and its tests.
