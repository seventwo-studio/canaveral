import { join } from "node:path";
import { object, ServiceError } from "../../errors.ts";
import { resources } from "../../protocol/templates.ts";
import { noLinks, present, readRecord, saveRecord, StateLock, type RecordValue } from "../../runtime-process.ts";
import { configuredModules, configuredRuntimeName } from "../modules/configuration.ts";
import { LegacyProviderModule, legacyModuleFactories, type LegacyProviderFactory } from "../modules/legacy-providers.ts";
import { HostModuleRegistry } from "../modules/registry.ts";
import type { Runtime } from "../modules/runtime.ts";
import { LocalAdmission } from "./admission.ts";
import { ImageLibrary } from "../images.ts";
import { uuid } from "../../protocol/transfers.ts";

/** Operator recovery never starts modules or contacts the controller. */
export async function releaseControllerReservation(state: string, config: RecordValue, id: string, factory?: LegacyProviderFactory): Promise<void> {
  const unknown = () => new ServiceError("Native absence cannot be verified; the reservation remains held.", 409, { outcome: "unknown" });
  if (!LocalAdmission.exists(state)) throw new ServiceError("No host-local admission database exists.", 404);
  const lock = new StateLock(join(state, "host-runner.sqlite"));
  try {
    const admission = new LocalAdmission(state, resources(config.capacity));
    try {
      if (id.startsWith("upload:") || id.startsWith("images:")) {
        const [kind, rawId] = id.split(":");
        const suffix = uuid(rawId);
        if (id !== kind + ":" + suffix || !admission.hasControllerWork(id)) {
          throw new ServiceError("No matching image reservation is held.", 404);
        }
        // The old upload key was shared with image jobs. A durable job
        // journal means its outcome needs the job's own proof instead.
        const work = join(state, "work", "images", suffix + ".json");
        noLinks(work);
        if ((kind === "images" && present(work)) || !present(join(state, "image-library")) ||
            !new ImageLibrary(state).proveUploadCleanup(suffix)) throw unknown();
        admission.releaseControllerWork(id);
        return;
      }
      if (!admission.missingControllerIds().includes(id)) throw new ServiceError("No missing controller reservation matches that ID.", 404);
      const path = join(state, "update-assignments.json");
      const stored = readRecord(path).machines;
      if (!Array.isArray(stored)) throw unknown();
      const machines = stored.map(object), machine = machines.find(entry => entry.id === id);
      if (!machine || machine.lease || machine.coldStorageFence) throw unknown();
      const name = configuredRuntimeName(config, object(machine.template));
      const registration = configuredModules(config, state).registrations.find(entry => entry.config.provider === name);
      if (!registration) throw unknown();
      const registry = await HostModuleRegistry.create([registration], legacyModuleFactories(factory));
      try {
        const module = registry.get(name);
        if (!(module instanceof LegacyProviderModule)) throw unknown();
        const runtime = module.provider as Runtime;
        if (await runtime.assignmentGone?.(id, machine, join(runtime.state ?? registration.state, "machines", id)) !== true) throw unknown();
        if (!admission.releaseMissingController(id)) throw unknown();
        saveRecord(path, { machines: machines.filter(entry => entry.id !== id) });
      } finally { await registry.close(); }
    } finally { admission.close(); }
  } finally { lock.close(); }
}
