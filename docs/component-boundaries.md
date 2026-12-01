# Component boundaries

Status: proposed (1 December 2026). This document sets the target boundaries
between Canaveral's parts and a staged route to them. Nothing here is
implemented yet; the [current state](#current-state) section records where the
code stands today.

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
| Errors | Stable codes from the [error catalogue](error-codes.md). A runtime that lacks an operation returns one shared unsupported-capability code (new; today `unsupported` exists only for upkeep receipts) and never invents its own. |
| Receipts | Mutation identity, intent comparison, unknown-outcome rules and replay, written once for the capability. |
| Extensions | Runtime-specific additions under a namespaced key (for example `ios.appContainer`), declared in the descriptor. The core operations never depend on them. |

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
| Files | list, stat, read, upload, download, delete | macOS `CanaveralGuest` `/v1/files/<operation>`; Windows `guest/windows/files.ts` and `downloads.ts`; Linux `guest/chunk-files.ts` and lease transfers (`/v1/leases/{id}/transfers`); Android `android_transfer.c`; simulator and emulator files through the `mobile-native` crate. Consumers reach these through `/v1/machines/{id}/files/...` or `/v1/leases/{id}/transfers`, depending on the runtime. |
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

Each stage lands as its own pull request, keeps every portable check green and
changes no wire format unless the stage says so.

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
   of `host.ts` as each module takes them over.
4. **Capability contracts.** Write the shared building blocks, then the
   capability contracts one at a time, starting with files (five separate
   implementations today), then terminals and display. For each one: define
   the descriptor, types and errors; write the conformance suite; move the
   adapters onto it; add the unified route and SDK call. The old routes become
   aliases for one release.
5. **Standalone host.** Give the host a local API and host-local credential so
   it serves inventory and its modules' operations with no enrollment.
   Enrollment then adds the outbound controller link. This stage adds a wire
   surface and needs its own contract document.
6. **SDK package.** Move the SDK entry files into their own package with one
   core client and one entry point per capability contract. Make the client address a
   controller or a host. Move the CLI, MCP server and dashboard onto it. Keep
   the current package exports as re-exports for one release.

## Acceptance limits

The import check and portable tests can show that boundaries hold in the source
tree. They do not show that a standalone host, a newly wrapped module or a
direct host connection works on real hardware. Each provider wrapped in stage 3 or moved onto a capability contract in stage 4
keeps its existing native acceptance status, and stage 5 needs native acceptance
on at least one Apple and one Linux host before it is called supported.
