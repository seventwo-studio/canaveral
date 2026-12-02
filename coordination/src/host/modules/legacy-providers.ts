import { lstatSync, statSync } from "node:fs";
import { join, resolve } from "node:path";
import { ServiceError, object } from "../../errors.ts";
import { run } from "../../host-runtimes/core.ts";
import type { BackendRecord, Environment } from "../../host-runtimes/core.ts";
import { modelRecords } from "../../host-runtimes/model.ts";
import { nativeRecord, readReceipt } from "../../host-runtimes/native.ts";
import type { CapabilityAdapters } from "../../protocol/capabilities/adapters.ts";
import type { Assignment, CapabilityName, HostModule, ModuleAdapters, ModuleCheck, ModuleClose, ModuleConfig, ModuleFactory, ModuleResources, ModuleSweep } from "../../protocol/host-module.ts";
import { loadHelper, AndroidProvider } from "../../providers/android.ts";
import { tunnelStorageProblem } from "../../providers/android-tunnels.ts";
import { createProvider } from "../../providers/index.ts";
import type { NativeProvider, ProviderRecord } from "../../providers/index.ts";
import { text } from "../../providers/mobile.ts";
import { assignmentFingerprint, readRecord } from "../../runtime-process.ts";

import type { GuestAccess } from "../../guest/access.ts";
import type { GuestHelperAccess } from "../../guest/helper-access.ts";
import { IosProvider } from "../../providers/ios.ts";
import { accessibilityAdapter } from "./adapters/accessibility/index.ts";
import { displayAdapter } from "./adapters/display/index.ts";
import type { DisplaySessions } from "./adapters/display/index.ts";
import { guestControl } from "./adapters/guest-control.ts";
import { mobileInput } from "./adapters/input/mobile.ts";
import { mobileControl } from "./adapters/operations.ts";
import { mobileApps } from "./adapters/apps/mobile.ts";
import type { AppArtifacts } from "./adapters/apps/mobile.ts";
import { androidNetwork } from "./adapters/network/android.ts";
import type { TunnelSessions } from "./adapters/network/android.ts";
import { androidCommands } from "./adapters/commands/android.ts";
import { androidTerminal } from "./adapters/terminal/android.ts";
import { guestTerminal } from "./adapters/terminal/guest.ts";
import { androidFiles } from "./adapters/files/android.ts";
import { iosFiles } from "./adapters/files/ios.ts";
import { linuxFiles } from "./adapters/files/linux.ts";
import { macosFiles } from "./adapters/files/macos.ts";
import { createRuntimeAdapters } from "./runtime-adapters.ts";
import { lifecycleAdapter } from "./adapters/lifecycle/index.ts";
import type { LifecycleAuthority } from "./adapters/lifecycle/index.ts";
import type { Runtime } from "./runtime.ts";

const providerKinds = ["apple", "hyperv", "libvirt", "android", "ios"] as const;
type ProviderKind = typeof providerKinds[number];
export type LegacyProviderFactory = (config: ProviderRecord, state: string) => NativeProvider | Promise<NativeProvider>;

type Provider = NativeProvider & {
  readonly state?: string;
  sweep?(active: Set<string>): void | Promise<void>;
  close?(): void | Promise<void>;
};

function unavailable(): ServiceError {
  return new ServiceError("Host module cannot execute assignments.", 409, { code: "capability_unsupported" });
}

/** Read-only part of AndroidProvider.check. The legacy check also starts ADB. */
function checkAndroid(provider: AndroidProvider): void {
  const { config } = provider;
  if (!["darwin", "linux"].includes(String(config.hostPlatform ?? process.platform))) throw new ServiceError("Android requires native macOS or Linux.");
  const images = provider.checkTemplates("android");
  for (const name of ["adb", "emulator", "avdmanager"] as const) {
    if (!statSync(provider.tool(name)).isFile()) throw new ServiceError("Install Android SDK tools before offering devices.");
  }
  for (const image of images) {
    const directory = join(String(config.androidSDK), ...String(object(image.device).systemImage).split(";"));
    if (!statSync(directory).isDirectory()) throw new ServiceError("Install every offered Android system image.");
    if (config.transferHelperManifest != null) loadHelper(config, image);
  }
  if (config.leaseTunnelProtocol !== undefined) {
    const problem = tunnelStorageProblem(text(config.storage, "storage"));
    if (problem) throw new ServiceError(problem, 400);
  }
}

export class LegacyProviderModule implements HostModule {
  readonly capabilities: readonly CapabilityName[] = [];
  readonly adapters: ModuleAdapters = {};
  readonly resources: ModuleResources;
  private readonly working = new Set<{ id: string }>();
  private readonly state: string;
  private started = false;
  private starting?: Promise<void>;
  private closing?: Promise<ModuleClose>;

  constructor(readonly kind: ProviderKind, readonly name: string, config: ModuleConfig, state: string, readonly provider: Provider) {
    this.state = provider.state ?? state;
    const templates = config.templates === undefined ? [] : config.templates;
    if (!Array.isArray(templates)) throw new ServiceError("Invalid native templates.", 400);
    this.resources = {
      templates: templates.map(object),
      storage: typeof config.storage === "string" ? [config.storage] : [],
    };
  }

  async check(): Promise<ModuleCheck> {
    try {
      if (this.provider instanceof AndroidProvider) checkAndroid(this.provider);
      else {
        const result = await this.provider.check();
        if (result === false || (result && typeof result === "object" && (result as ProviderRecord).status === "failed")) {
          throw unavailable();
        }
      }
      return { state: "ready", findings: [] };
    } catch {
      return { state: "unavailable", findings: [{ code: "unavailable", detail: "Runtime diagnostics failed; inspect private configuration." }] };
    }
  }

  async start(): Promise<void> {
    if (this.closing) throw unavailable();
    await (this.starting ??= this.startProvider());
  }

  private async startProvider(): Promise<void> {
    try {
      if (this.provider instanceof AndroidProvider) await this.provider.check();
      this.started = true;
    } catch (error) {
      delete this.starting;
      throw error;
    }
  }

  async reconcile(assignment: Assignment): Promise<ProviderRecord> {
    if (!this.started || this.closing) throw unavailable();
    if (assignment.signal.aborted || !assignment.authorized()) throw new ServiceError("Assignment authorization ended.", 410);
    const { machine, image, folder } = assignment;
    const fingerprint = assignmentFingerprint(machine);
    if (resolve(folder) !== resolve(this.state, "machines", String(machine.id))) {
      throw new ServiceError("Assignment is outside this module's journal.");
    }
    const owner = readRecord(join(folder, "assignment.json"));
    if (owner.fingerprint !== fingerprint || (owner.leaseId ?? null) !== (machine.lease ? object(machine.lease).id : null) ||
        (owner.warmId ?? null) !== (machine.warm ? object(machine.warm).id : null)) {
      throw new ServiceError("Assignment ownership receipt differs.");
    }
    const execution = { id: String(machine.id) };
    this.working.add(execution);
    try { return await this.provider.reconcile(machine, image, folder); }
    finally { this.working.delete(execution); }
  }

  async sweep(active: ReadonlySet<string>): Promise<ModuleSweep> {
    // The existing hook sweeps connections only. Owned storage cleanup remains in the host.
    await this.provider.sweep?.(new Set(active));
    return { removed: [], retained: [] };
  }

  close(): Promise<ModuleClose> {
    return this.closing ??= this.closeProvider();
  }

  private async closeProvider(): Promise<ModuleClose> {
    try {
      await this.starting?.catch(() => undefined);
      await this.provider.close?.();
      const pending = [...new Set([...this.working].map(execution => execution.id))];
      return { clean: pending.length === 0, pending };
    } catch {
      return { clean: false, pending: [this.name] };
    }
  }
}

export interface CapabilityBindings {
  guest?: GuestAccess | GuestHelperAccess;
  ownerTerminal?: boolean;
  lifecycle?: LifecycleAuthority;
  display?: DisplaySessions;
  artifacts?: AppArtifacts;
  tunnels?: TunnelSessions;
}

/** The daemon adds its existing capability bindings to the portable provider wrapper. */
export class RuntimeModule extends LegacyProviderModule {
  override readonly adapters = createRuntimeAdapters(this.provider as Runtime, this.name);
  override readonly capabilities = Object.keys(this.adapters) as CapabilityName[];

  /** Bind the new surface only to services owned by the current target's host. */
  capabilityAdapters(bindings: CapabilityBindings): Partial<CapabilityAdapters> {
    const { guest, ownerTerminal = false, lifecycle, display, artifacts, tunnels } = bindings;
    const adapters: Partial<CapabilityAdapters> = {};
    if (lifecycle) adapters.lifecycle = lifecycleAdapter(this.kind, lifecycle);
    const provider = this.provider;
    if (provider instanceof AndroidProvider || provider instanceof IosProvider) {
      const control = mobileControl(provider);
      adapters.display = displayAdapter(provider.kind, control, display);
      adapters.input = mobileInput(provider.kind, control);
      adapters.accessibility = accessibilityAdapter(provider.kind, control);
      adapters.apps = mobileApps(provider.kind, control, artifacts);
      if (provider instanceof AndroidProvider) {
        adapters.files = androidFiles(provider);
        adapters.commands = androidCommands(provider);
        adapters.terminal = androidTerminal(provider, ownerTerminal);
        if (tunnels) adapters.network = androidNetwork(provider, tunnels);
      } else {
        adapters.files = iosFiles(provider);
      }
    } else if (guest) {
      const control = guestControl(guest);
      if ("inspect" in guest && this.kind === "apple") {
        adapters.files = macosFiles(guest);
        adapters.terminal = guestTerminal("macos", guest, ownerTerminal);
        adapters.display = displayAdapter("macos", control, display);
        adapters.accessibility = accessibilityAdapter("macos", control);
      } else if (!("inspect" in guest) && (this.kind === "apple" || this.kind === "libvirt")) {
        adapters.files = linuxFiles(guest);
        adapters.terminal = guestTerminal("linux", guest, ownerTerminal);
        adapters.display = displayAdapter("linux", control, display);
        adapters.accessibility = accessibilityAdapter("linux", control);
      }
    }
    return adapters;
  }
}

function statusCheck(backends: readonly BackendRecord[]): ModuleCheck {
  const verified = backends.filter(backend => backend.state === "verified" && !backend.blocker).length;
  return {
    state: verified ? (backends.some(backend => backend.supported && backend.blocker) ? "degraded" : "ready") : "unavailable",
    findings: backends.flatMap(backend => backend.blocker ? [{ code: backend.blocker.code, detail: backend.blocker.detail }] : []),
  };
}

function statusFactory(kind: "model" | "containerd", env: Environment): ModuleFactory {
  return {
    kind,
    create(config, _state, name = kind) {
      return {
        kind, name, capabilities: [], adapters: {}, resources: { templates: [], storage: [] },
        async check() {
          const backends = kind === "model" ? (await modelRecords(config, env, { operation: "status" })).backends
            : [await nativeRecord("containerd", config, env)];
          return statusCheck(backends);
        },
        async start() { throw unavailable(); },
        async reconcile() { throw unavailable(); },
        async sweep() { return { removed: [], retained: [] }; },
        async close() { return { clean: true, pending: [] }; },
      };
    },
  };
}

export function legacyModuleFactories(providerFactory: LegacyProviderFactory = createProvider, overrides: Partial<Environment> = {},
  options: { injectedProvider?: boolean; bindCapabilities?: boolean } = {}): ModuleFactory[] {
  const env = { platform: process.platform, arch: process.arch, run, lstat: lstatSync, receipt: readReceipt, ...overrides };
  const providers: ModuleFactory[] = providerKinds.map(kind => ({
    kind,
    async create(config, state, name = kind) {
      if (config.provider !== undefined && config.provider !== kind) throw unavailable();
      const provider = await providerFactory(config.provider === kind ? config : { ...config, provider: kind }, state);
      if (provider.kind !== kind && !options.injectedProvider) throw unavailable();
      const Module = options.bindCapabilities ? RuntimeModule : LegacyProviderModule;
      return new Module(kind, name, config, state, provider);
    },
  }));
  return [...providers, statusFactory("containerd", env), statusFactory("model", env)];
}
