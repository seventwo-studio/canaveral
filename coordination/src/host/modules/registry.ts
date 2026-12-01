import { ServiceError } from "../../errors.ts";
import { moduleKind, validateModuleAdapters } from "../../protocol/host-module.ts";
import type { Assignment, HostModule, ModuleCheck, ModuleClose, ModuleConfig, ModuleFactory, ModuleKind, ModuleSweep } from "../../protocol/host-module.ts";
import { legacyModuleFactories } from "./legacy-providers.ts";

export interface ModuleRegistration {
  /** Legacy entries supply config.provider. Explicit entries supply kind. */
  kind?: unknown;
  name?: string;
  config: ModuleConfig;
  state: string;
}

const unavailable = (): ServiceError => new ServiceError("Host module is unavailable for this assignment.", 409, { code: "capability_unsupported" });

/**
 * Construction, checks, startup, sweeps and shutdown run serially in configuration
 * order. HostRunner already iterates its insertion-ordered runtime map for check,
 * sweep and close. Reconcile addresses one module and leaves scheduling to the host,
 * including its pre-reconcile access sweep and round-robin assignment ordering.
 */
export class HostModuleRegistry {
  private readonly started = new Set<string>();
  private startup?: Promise<ReadonlyMap<string, ModuleCheck>>;
  private shutdown?: Promise<ReadonlyMap<string, PromiseSettledResult<ModuleClose>>>;

  private constructor(private readonly modules: ReadonlyMap<string, HostModule>) {}

  static async create(registrations: readonly ModuleRegistration[], factories: readonly ModuleFactory[] = legacyModuleFactories(),
    onRegistered?: (module: HostModule) => void): Promise<HostModuleRegistry> {
    const byKind = new Map<ModuleKind, ModuleFactory>();
    for (const factory of factories) {
      const kind = moduleKind(factory.kind);
      if (byKind.has(kind)) throw new ServiceError("Duplicate host module factory.", 400);
      byKind.set(kind, factory);
    }
    const names = new Set<string>(), kinds = new Set<ModuleKind>();
    const planned = registrations.map(({ kind: requested, name: supplied, config, state }) => {
      const kind = moduleKind(requested === undefined ? config.provider : requested);
      const factory = byKind.get(kind);
      if (!factory) throw new ServiceError("Configure a supported native provider.", 400, { code: "unsupported_host_provider" });
      const name = supplied === undefined ? kind : supplied;
      if (typeof name !== "string" || !name.trim()) throw new ServiceError("Invalid host module name.", 400);
      if (names.has(name) || kinds.has(kind)) throw new ServiceError("Duplicate host module name or kind.", 400);
      names.add(name);
      kinds.add(kind);
      return { kind, name, factory, config, state };
    });

    const modules = new Map<string, HostModule>();
    for (const { kind, name, factory, config, state } of planned) {
      const module = await factory.create(config, state, name);
      if (module.name !== name || module.kind !== kind) throw new ServiceError("Host module identity differs from configuration.", 400);
      modules.set(name, module);
      // The daemon must retain each finished provider for shutdown if a later factory fails.
      onRegistered?.(module);
    }
    return new HostModuleRegistry(modules);
  }

  get(name: string): HostModule | undefined {
    return this.modules.get(name);
  }

  async check(): Promise<ReadonlyMap<string, ModuleCheck>> {
    const checks = new Map<string, ModuleCheck>();
    for (const [name, module] of this.modules) {
      try { checks.set(name, await module.check()); }
      catch { checks.set(name, { state: "unavailable", findings: [{ code: "unavailable", detail: "Host module check failed." }] }); }
    }
    return checks;
  }

  async start(): Promise<ReadonlyMap<string, ModuleCheck>> {
    if (this.shutdown) throw unavailable();
    return this.startup ??= this.startModules();
  }

  private async startModules(): Promise<ReadonlyMap<string, ModuleCheck>> {
    const checks = new Map(await this.check());
    for (const [name, module] of this.modules) {
      if (this.shutdown) break;
      const check = checks.get(name);
      if (check?.state !== "ready" && check?.state !== "degraded") continue;
      try {
        validateModuleAdapters(module);
        await module.start();
        this.started.add(name);
      } catch {
        checks.set(name, { state: "unavailable", findings: [{ code: "capability_unsupported", detail: "Host module startup failed." }] });
      }
    }
    if (this.shutdown) throw unavailable();
    return checks;
  }

  async reconcile(name: string, assignment: Assignment): Promise<Record<string, unknown>> {
    const module = this.modules.get(name);
    if (!module || !this.started.has(name) || this.shutdown) throw unavailable();
    return module.reconcile(assignment);
  }

  async sweep(active: ReadonlySet<string>): Promise<ReadonlyMap<string, PromiseSettledResult<ModuleSweep>>> {
    const results = new Map<string, PromiseSettledResult<ModuleSweep>>();
    for (const [name, module] of this.modules) {
      if (this.shutdown) break;
      if (!this.started.has(name)) continue;
      try { results.set(name, { status: "fulfilled", value: await module.sweep(active) }); }
      catch (reason) { results.set(name, { status: "rejected", reason }); }
    }
    return results;
  }

  close(): Promise<ReadonlyMap<string, PromiseSettledResult<ModuleClose>>> {
    return this.shutdown ??= this.closeModules();
  }

  private async closeModules(): Promise<ReadonlyMap<string, PromiseSettledResult<ModuleClose>>> {
    await this.startup?.catch(() => undefined);
    const results = new Map<string, PromiseSettledResult<ModuleClose>>();
    for (const [name, module] of this.modules) {
      try { results.set(name, { status: "fulfilled", value: await module.close() }); }
      catch (reason) { results.set(name, { status: "rejected", reason }); }
    }
    return results;
  }
}
