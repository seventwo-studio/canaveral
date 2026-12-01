import { randomUUID } from "node:crypto";
import { join } from "node:path";
import { ServiceError } from "../../errors.ts";
import { uuid } from "../../protocol/transfers.ts";
import { present, readRecord, saveRecord, StateLock } from "../../runtime-process.ts";

export function standaloneOptions(
  enabled: unknown, explicitUrl: boolean, setupFile: unknown, enrollmentFile: unknown,
): { standalone: true } | Record<string, never> {
  if (!enabled) return {};
  if (explicitUrl || setupFile !== undefined || enrollmentFile !== undefined) {
    throw new ServiceError("Standalone mode refuses a controller URL, setup file or enrollment credential.", 400);
  }
  return { standalone: true };
}

export function localHostIdentity(state: string): string {
  const path = join(state, "local-api", "host.json");
  if (present(path)) return uuid(readRecord(path).id);
  const lock = new StateLock(join(state, "local-api", "host-identity.lock.sqlite"));
  try {
    if (present(path)) return uuid(readRecord(path).id);
    const id = randomUUID();
    saveRecord(path, { id });
    return id;
  } finally { lock.close(); }
}
