import { join } from "node:path";
import { ColdHost, coldConfigFromFile } from "../../cold-storage/host.ts";
import type { ColdHostOptions } from "../../cold-storage/host.ts";
import { object, ServiceError } from "../../errors.ts";
import { parseColdStoreConfig } from "../../protocol/cold-storage.ts";
import type { Assignment, HostModule, ModuleCheck } from "../../protocol/host-module.ts";
import { AppleProvider } from "../../providers/apple.ts";
import type { RecordValue } from "../../runtime-process.ts";
import type { Runtime } from "./runtime.ts";

const unsupported = () => new ServiceError("Cold storage requires Apple Linux.", 409, { code: "capability_unsupported" });

interface ColdStorageOptions extends Omit<ColdHostOptions, "config" | "storage" | "target"> {
  config: RecordValue & { coldStorageConfigFile?: string };
  runtimes: ReadonlyMap<string, Runtime>;
  context(machine: RecordValue): { runtime: Runtime; image: RecordValue; folder: string };
}

export class ColdStorageModule implements HostModule {
  readonly kind = "cold-storage";
  readonly name = this.kind;
  readonly capabilities = ["lifecycle"] as const;
  readonly adapters = {
    lifecycle: { descriptor: ({ machine }: Assignment) => ({
      operations: object(machine.template ?? {}).os === "linux" && this.options.runtimes.get("apple") instanceof AppleProvider
        ? ["park", "restore", "parked-delete"] : [],
    }) },
  };
  readonly work: ColdHost;
  readonly resources;

  constructor(private readonly options: ColdStorageOptions) {
    const { config, now } = options;
    if (config.coldStorage !== undefined) config.coldStorage = parseColdStoreConfig(config.coldStorage);
    this.resources = { templates: [], storage: [join(options.state, "cold-storage")] };
    this.work = new ColdHost({
      ...options,
      config: config.coldStorageConfigFile ? coldConfigFromFile(config.coldStorageConfigFile, now) : () => config.coldStorage,
      storage: () => {
        const apple = options.runtimes.get("apple");
        return apple instanceof AppleProvider && typeof apple.config.storage === "string" ? apple.config.storage : undefined;
      },
      target: (id, machine, task) => {
        if (!machine || machine.id !== id) throw new ServiceError("Cold assignment is unavailable.", 409, { code: "cold_assignment_mismatch" });
        if (object(machine.template).os !== "linux") throw unsupported();
        if (task.phase === "parked-delete") {
          const provider = options.runtimes.get("apple");
          if (!(provider instanceof AppleProvider)) throw unsupported();
          return { provider, machine, image: object(machine.template), paths: provider.coldPaths(id, join(provider.state, "machines", id)) };
        }
        const { runtime, image, folder } = options.context(machine);
        if (!(runtime instanceof AppleProvider)) throw unsupported();
        const guest = object(config.guestAccess ?? runtime.config.guestAccess ?? {});
        return { provider: runtime, machine, image: { ...image, _coldPreparation: { identityFile: guest.identityFile } }, paths: runtime.coldPaths(id, folder) };
      },
    });
  }

  async check(): Promise<ModuleCheck> {
    return this.options.runtimes.get("apple") instanceof AppleProvider ? { state: "ready", findings: [] }
      : { state: "unavailable", findings: [{ code: "capability_unsupported", detail: unsupported().message }] };
  }

  async start(): Promise<void> {
    if ((await this.check()).state !== "ready") throw unsupported();
  }

  // Custody transitions use the existing cold-storage work and receipt protocol.
  async reconcile(): Promise<RecordValue> { throw unsupported(); }

  async sweep() { return { removed: [], retained: [] }; }

  async close() {
    await this.work.close();
    return { clean: true, pending: [] };
  }
}
