import { ServiceError } from "../errors.ts";

const moduleKinds = ["apple", "libvirt", "hyperv", "android", "ios", "model", "cold-storage", "containerd"] as const;
const capabilityNames = ["files", "terminal", "commands", "display", "input", "accessibility", "apps", "network", "lifecycle"] as const;
export type ModuleKind = typeof moduleKinds[number];
export type CapabilityName = typeof capabilityNames[number];
export type ModuleConfig = Readonly<Record<string, unknown>>;

export interface ModuleResources {
  /** Host-validated templates and private storage roots. The host owns directory setup. */
  templates: readonly Readonly<Record<string, unknown>>[];
  reserved?: { cpu: number; memoryMiB: number; diskGiB: number };
  storage: readonly string[];
  helpers?: readonly { name: string; path: string; sha256?: string }[];
}

export interface ModuleCheck {
  state: "ready" | "degraded" | "unavailable";
  findings: readonly { code: string; detail: string }[];
}

export interface Assignment {
  machine: Readonly<Record<string, unknown>>;
  image: Readonly<Record<string, unknown>>;
  folder: string;
  authorized(): boolean;
  signal: AbortSignal;
}

export interface ModuleSweep {
  removed: string[];
  retained: { id: string; reason: string }[];
}

export interface ModuleClose {
  clean: boolean;
  pending: readonly string[];
}

/** Stage 4 will refine these descriptors and supply the per-capability operation types. */
export type ModuleAdapters = Readonly<Partial<Record<CapabilityName, {
  descriptor(assignment: Assignment): { operations: readonly string[] };
}>>>;

export interface HostModule {
  readonly kind: ModuleKind;
  /** Unique name from configuration. Defaults to kind. */
  readonly name: string;
  readonly capabilities: readonly CapabilityName[];
  readonly resources: ModuleResources;
  readonly adapters: ModuleAdapters;

  /** Probe prerequisites without acquiring resources. */
  check(): Promise<ModuleCheck>;
  /** Acquire long-lived resources idempotently. */
  start(): Promise<void>;
  /** Reconcile only the supplied assignment's owned resources, while authorized. */
  reconcile(assignment: Assignment): Promise<Record<string, unknown>>;
  /** Retain and report residue whose ownership cannot be proven. */
  sweep(active: ReadonlySet<string>): Promise<ModuleSweep>;
  /** Fence new work and report any cleanup still uncertain. */
  close(): Promise<ModuleClose>;
}

export interface ModuleFactory {
  readonly kind: ModuleKind;
  /** Name is supplied separately because legacy provider config contains the host's name. */
  create(config: ModuleConfig, state: string, name?: string): HostModule | Promise<HostModule>;
}

export function moduleKind(value: unknown): ModuleKind {
  const match = moduleKinds.find(kind => kind === value);
  if (!match) throw new ServiceError("Configure a supported native provider.", 400, { code: "unsupported_host_provider" });
  return match;
}

/** Validate adapter declarations before startup. Target-specific operation conformance is checked separately. */
export function validateModuleAdapters(module: HostModule): void {
  const declared = new Set(module.capabilities);
  if (declared.size !== module.capabilities.length ||
      [...declared].some(name => !capabilityNames.includes(name) || !Object.hasOwn(module.adapters, name) ||
        typeof module.adapters[name]?.descriptor !== "function") ||
      Object.keys(module.adapters).some(name => !declared.has(name as CapabilityName))) {
    throw new ServiceError("Host module capability declarations must match its adapters.", 400);
  }
}
