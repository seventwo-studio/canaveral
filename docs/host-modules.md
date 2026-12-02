# Host modules

Status: partly implemented (1 December 2026). This is the stage 3 contract of
the [component boundaries](component-boundaries.md) plan. Stage 3 built the
interface, the registry and the module wrappers; the lifecycle, configuration
and fail-closed rules below arrive with the stage 4 adapters. See
[implementation status](#implementation-status). The code each piece replaced
is named with its source file.
Wrapping a provider in a module changes no native behavior and does not change
its native acceptance status.

A **host module** serves one runtime on one host: it owns that runtime's native
resources, implements the [capability adapters](capability-contracts.md) the
runtime supports and reports its health. The host (`canaverald`) loads modules
from configuration, routes work to them by capability and relays everything to
and from the controller. A module never talks to the controller.

## Today

| Piece | Where | Limit |
| --- | --- | --- |
| Provider selection | `createProvider()` in `providers/index.ts`: a `switch` over `apple`, `hyperv`, `libvirt`, `android`, `ios` | Adding a runtime means editing the switch; unknown names fail with "Configure a supported native provider." |
| Shared interface | `NativeProvider` in `providers/index.ts`: `kind`, `check()`, `reconcile()` | Covers only health and reconciliation |
| Everything else | The `Runtime` interface in `host.ts` adds about 35 optional members (`operate`, `desktop`, `streamUpload`, `openTunnel`, `openVideo`, `saveBaseline`, `removeOwnedStorage`, `sweep`, `close` and others) | `host.ts` probes each member with `if (runtime.x)` and special-cases runtimes with `instanceof` (`AndroidProvider`, `AppleProvider`) |
| Multi-runtime hosts | `HOST_RUNTIMES` and `enabledRuntimes()` in `protocol/templates.ts` (`macos`: apple, android, ios; `linux`: libvirt, android; `windows`: hyperv) and `initializeProviders()` in `host.ts` | One provider instance per enabled runtime, keyed by name |
| Guest access | `createGuestAccess()` in `host.ts`, `guest/access.ts`, `GuestHelperAccess` (was in `control/sessions.ts`; since stage 2 in `guest/helper-access.ts`) | Attached separately from the provider |
| Model runtimes | `createInferenceExecutor()` (`inference-runtime.ts`), `InferenceRunner`; managed engines in `host-runtimes/` | Wired directly in `initializeProviders()` |
| Cold storage | `ColdHost` (`cold-storage/host.ts`), constructed in the `HostRunner` constructor | Requires `AppleProvider` by `instanceof` |
| containerd | `host-runtimes/native.ts`, `host-runtimes/core.ts` (`backendIds`) | Installer receipt and detection only; no lease execution |

## Implementation status

What stage 3 built, and where it still differs from the rest of this document:

| Topic | Stage 3 | Planned |
| --- | --- | --- |
| Interface | `protocol/host-module.ts`, including the `CapabilityName` union | As below |
| Registry | `host/modules/registry.ts`. `createProvider()` remains, as a lookup table instead of a `switch` | As below |
| Lifecycle | The registry builds modules only. The host still calls each provider's `check`, `reconcile`, `sweep` and `close` directly, in the old order, and never calls `start`. A runtime whose check fails stays in the offer with health `failed`, as before | The registry drives the lifecycle, and the offer is computed from started modules (stage 4) |
| Configuration | The legacy `provider` and `runtimes` keys only. There is no `modules` list, so the mutual-exclusion rule does not apply yet | A `modules` list |
| Duplicate kinds | Refused, even with distinct names | Allowed with distinct names and storage |
| Model jobs | Run through the legacy model-job path (`host/modules/model-jobs.ts`). The `model` and `containerd` modules are status-only and the host does not register them | A `model` module |
| Cold storage | Registered as a module (`host/modules/cold-storage.ts`). Its dependency on `apple` is not declared or checked at startup | A declared dependency |

The host also keeps the relay sessions (display, video, tunnel and terminal),
the cold-storage heartbeat, the runtime inventory and the macOS readiness
probe, because they share host-wide authorization, scheduling and receipts.

## Module interface

Proposed home: `coordination/src/protocol/host-module.ts` for the types (they
are shared with conformance tests), with implementations under
`coordination/src/providers/` or a module directory.

This file depends on no stage 4 type. It defines the capability name union,
which the [capability contracts](capability-contracts.md#shared-building-blocks)
of stage 4 import from here.

```ts
/** The nine capability names. Stage 4 reuses this union; it does not redefine it. */
export type CapabilityName =
  | 'files' | 'terminal' | 'commands' | 'display' | 'input'
  | 'accessibility' | 'apps' | 'network' | 'lifecycle';

export type ModuleKind =
  | 'apple' | 'libvirt' | 'hyperv' | 'android' | 'ios'
  | 'model' | 'cold-storage' | 'containerd';

export interface ModuleResources {
  /** Templates this module can run, already validated for this host. */
  templates: readonly Readonly<Record<string, unknown>>[];
  /** Capacity the module reserves for itself, outside assignments. */
  reserved?: { cpu: number; memoryMiB: number; diskGiB: number };
  /** Private directories the module owns; the host creates them 0700 and never shares them. */
  storage: readonly string[];
  /** Native helpers the module needs, with pinned digests where the helper is shipped. */
  helpers?: readonly { name: string; path: string; sha256?: string }[];
}

export interface ModuleCheck {
  state: 'ready' | 'degraded' | 'unavailable';
  /** Stable finding codes, as used by canaveral doctor. */
  findings: readonly { code: string; detail: string }[];
}

export interface Assignment {
  machine: Readonly<Record<string, unknown>>;
  image: Readonly<Record<string, unknown>>;
  folder: string;
  authorized(): boolean;
  signal: AbortSignal;
}

export interface HostModule {
  readonly kind: ModuleKind;
  /** Name from configuration; unique per host. Defaults to kind. */
  readonly name: string;
  readonly capabilities: readonly CapabilityName[];
  readonly resources: ModuleResources;

  /** Probe prerequisites without side effects. Used by --check, --inventory and startup. */
  check(): Promise<ModuleCheck>;
  /** Acquire long-lived native resources (helpers, servers, locks). Idempotent. */
  start(): Promise<void>;
  /** Drive one assignment toward its desired state and report observed state. */
  reconcile(assignment: Assignment): Promise<Record<string, unknown>>;
  /** Remove owned residue for assignments no longer active. Must prove ownership before removal. */
  sweep(active: ReadonlySet<string>): Promise<{ removed: string[]; retained: { id: string; reason: string }[] }>;
  /** Fence new work, release native resources, and report anything left uncertain. */
  close(): Promise<{ clean: boolean; pending: readonly string[] }>;

  /** One adapter per capability listed above. A listed capability without an adapter is a startup error.
   *  In stage 3 an entry is the module's existing Runtime members for that capability (opaque here);
   *  stage 4 narrows each entry to its adapter interface in protocol/adapters.ts. */
  adapters: Partial<Record<CapabilityName, object>>;
}

export interface ModuleFactory {
  readonly kind: ModuleKind;
  /** Validates the module's configuration section and returns an unstarted module. */
  create(config: Readonly<Record<string, unknown>>, state: string): HostModule | Promise<HostModule>;
}
```

### Lifecycle

| Phase | Called | Contract |
| --- | --- | --- |
| `check` | `canaverald --check`, `--inventory`, and before `start` | No side effects beyond reading. Same result twice in a row on an unchanged host |
| `start` | Once, after the state lock and before enrollment or the local API | Idempotent. Failure keeps the module out of the offer; other modules still start (see [fail closed](#fail-closed)) |
| `reconcile` | Each poll, per assignment the module owns | Today's `NativeProvider.reconcile()`. Never acts without the assignment's ownership receipt |
| `sweep` | After reconcile, with the set of active assignment IDs | Today's optional `Runtime.sweep()`. Removes only what it can prove it owns; unknown residue is retained and reported |
| `close` | Shutdown, update drain, or removing the module from configuration | Today's optional `Runtime.close()`. Fences first; reports uncertain cleanup instead of assuming success |

The host keeps the things that are not per-runtime: the state lock, lease
guard and execution deadlines (`LeaseGuard`), durable receipts, capture
journals, update drain, enrollment, the heartbeat and the
[standalone local API](standalone-host.md).

## Registration from configuration

The `switch` in `providers/index.ts` is replaced by a registry of factories
and a configuration list:

```ts
// host/modules/registry.ts
const FACTORIES: ReadonlyMap<ModuleKind, ModuleFactory> = new Map([
  ['apple', appleModule], ['libvirt', libvirtModule], ['hyperv', hypervModule],
  ['android', androidModule], ['ios', iosModule],
  ['model', modelModule], ['cold-storage', coldStorageModule], ['containerd', containerdModule],
]);
```

Host configuration names the modules it loads. Today's `provider` and
`runtimes` keys keep working and are translated into this list, so no existing
configuration file changes:

```json
{
  "modules": [
    { "kind": "apple" },
    { "kind": "android", "storage": "/var/lib/canaveral/android" },
    { "kind": "cold-storage", "configFile": "cold-storage.json" }
  ]
}
```

| Existing configuration | Translated to |
| --- | --- |
| `provider: "apple" \| "libvirt" \| "hyperv" \| "android" \| "ios"` | One module of that kind |
| `provider: "macos" \| "linux" \| "windows"` with `runtimes` | One module per enabled runtime, limited by `HOST_RUNTIMES` |
| `provider: "native"` | No machine module; model modules only |
| `inference` section | A `model` module |
| `coldStorage` or `coldStorageConfigFile` | A `cold-storage` module |

Rules:

- A kind that is not in the registry is a startup error with the existing
  `unsupported_host_provider` code. Modules are not loaded from arbitrary paths
  or packages; the registry is compiled in, so a configuration file cannot run
  new code.
- A `modules` list and the legacy `provider`/`runtimes` keys are mutually
  exclusive in one file.
- Two modules with the same `name` are refused. Two modules of the same kind
  need distinct names and distinct storage.
- The host's offer to the controller is computed from the started modules and
  their capabilities, replacing the per-runtime probing in
  `initializeProviders()` (`mobileDisplay`, `remoteTerminal`).

## Existing providers as modules

| Module | Wraps | Capabilities it will implement | Notes |
| --- | --- | --- | --- |
| `apple` | `AppleProvider` (`providers/apple.ts`, `apple-native.rs`, `apple-nat.ts`, `apple-binding.ts`), Linux guest access (`guest/access.ts`), macOS helper access (`GuestHelperAccess`, `guest/helper-access.ts`) | files, terminal, display, input, accessibility, lifecycle; commands for direct-boot Linux workspace leases only | Linux and macOS guests on Apple Virtualization; direct-boot Linux workspace leases run through the Rust satellite and its own ledger. The Linux guest service has no `shell` action, so guests declare no commands |
| `libvirt` | `LibvirtProvider` (`providers/libvirt*.ts`) | lifecycle; files, terminal, display, input, accessibility through Linux guest access where templates enable it | Lease execution binds the pinned native helper (`productionLibvirtAdapters`) |
| `hyperv` | `HypervProvider` (`providers/hyperv.ts`) and the Windows guest components (`guest/windows/`) | lifecycle only, until a provider binding exists for the Windows guest components | The Windows file, terminal, display, input and accessibility components have no production provider binding; they are not declared |
| `android` | `AndroidProvider` (`providers/android*.ts`, `mobile.ts`, `mobile-native.ts`) | files, terminal, commands, display, input, accessibility, apps, network, lifecycle | Network only on hosts declaring `leaseTunnelProtocol: 1`; durable upload only with the transfer helper manifest; baselines and warm pool stay host-level |
| `ios` | `IosProvider` (`providers/ios*.ts`, `simulator-display.ts`) | files (`container` paths), display, input, accessibility, apps, lifecycle | No shell: terminal and commands are not declared; `isolation: shared-host` |
| `model` | `createInferenceExecutor()`, `InferenceRunner`, managed engines (`host-runtimes/model.ts`) | None of the nine; serves model jobs through the existing model-job contract | Model jobs keep their own [wire contract](model-job-contract.md) |
| `cold-storage` | `ColdHost` (`cold-storage/host.ts`) | lifecycle (`park`, `restore` and related) for `apple` Linux machines | Depends on the `apple` module; replaces the `instanceof AppleProvider` checks in `host.ts` with a declared dependency |
| `containerd` | Detection and installer receipt (`host-runtimes/native.ts`) | None | Detection-only. `check()` reports installation state; `start()` and `reconcile()` refuse with `capability_unsupported`. It contributes no templates and no capabilities until lease execution exists |

Wrapping order for stage 3, simplest first: `containerd` (detection only),
`model`, `cold-storage`, `ios`, `hyperv`, `libvirt`, `android`, `apple`. Each
step moves the matching special cases out of `host.ts` and lands as its own
pull request with the boundary allowlist unchanged or smaller.

## Fail closed

A missing adapter never falls back to another path.

- A module that lists a capability without an adapter, or an adapter whose
  descriptor claims an operation it does not implement, fails at `start()`;
  the conformance suite also catches it in tests.
- A module whose `check()` returns `unavailable`, or whose `start()` fails, is
  left out of the offer. Its templates are not advertised and work for them is
  refused with `capability_unsupported`. Assignments it already owns are
  retained, fenced and reported as unknown, never adopted by another module.
  The host keeps running its other modules.
- Work routed to a capability the target's module does not implement is
  refused before any effect with `capability_unsupported` (409, not
  retryable), as `host.ts` does today for missing `control`, `streamUpload`,
  `desktop` and tunnel adapters.
- Removing a module from configuration while it owns assignments is refused at
  startup until those assignments are released and swept, so ownership is never
  orphaned silently.
- Cross-module dependencies (`cold-storage` on `apple`) are declared and
  checked at startup; a missing dependency disables the dependent module only.
