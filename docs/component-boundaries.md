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
   kind, the capabilities it offers (machines, devices, terminals, display,
   files, inference, capture, storage) and its resource needs. The host routes
   work by capability. A module never talks to the controller; the host relays
   for it.
4. **The controller does not execute.** It decides who gets which machine,
   where and for how long, and records it. Execution, native helpers and guest
   access stay on hosts. The controller reaches hosts only through the host API
   over the host's outbound connection.
5. **One SDK, modular imports.** A single package exposes a core client and
   optional entry points per capability, so a consumer pulls in only what it
   uses. The same client types address either a controller or a host directly;
   the difference is the endpoint and credential, not the API shape. The CLI,
   MCP server and dashboard use the SDK instead of their own HTTP clients.
6. **Authority does not leak across boundaries.** Account, lease, enrollment,
   host-local, runner and guest credentials keep separate scopes. A credential
   valid at one boundary grants nothing at another unless the contract for that
   route says so.

The existing safety contracts carry over unchanged: callers persist mutation
UUIDs before dispatch, unknown outcomes require inspection or identical replay,
ownership checks sit at the effect boundary, and missing adapters fail closed.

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

1. **Shared protocol.** Move the shared contracts and utilities listed above
   into a neutral directory (for example `coordination/src/protocol/`). Leave
   re-exports in the old locations for one release. Add an import check to
   `npm run check` that fails when the host, modules, controller or SDK import
   across a boundary, with an allowlist that starts with today's exceptions and
   only shrinks.
2. **Host-owned behaviour.** Move the host behaviour listed above out of
   `control/` into the host. Remove the `control/templates.ts` →
   `host-deployment.ts` import. The allowlist reaches zero for the host and the
   controller.
3. **Module interface.** Define the host module interface (kind, capabilities,
   resources, lifecycle, reconcile, sweep, close). Wrap existing providers and
   runtimes in it one at a time, starting with the simplest, and replace the
   `switch` with configuration-driven registration. Move the special cases out
   of `host.ts` as each module takes them over.
4. **Standalone host.** Give the host a local API and host-local credential so
   it serves inventory and its modules' operations with no enrollment.
   Enrollment then adds the outbound controller link. This stage adds a wire
   surface and needs its own contract document.
5. **SDK package.** Move the SDK entry files into their own package with one
   core client and per-capability entry points. Make the client address a
   controller or a host. Move the CLI, MCP server and dashboard onto it. Keep
   the current package exports as re-exports for one release.

## Acceptance limits

The import check and portable tests can show that boundaries hold in the source
tree. They do not show that a standalone host, a newly wrapped module or a
direct host connection works on real hardware. Each provider wrapped in stage 3
keeps its existing native acceptance status, and stage 4 needs native acceptance
on at least one Apple and one Linux host before it is called supported.
