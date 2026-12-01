import { timingSafeEqual } from "node:crypto";
import type { DatabaseSync } from "node:sqlite";
import { identifier } from "../consumers.ts";
import { object, secret, ServiceError } from "../errors.ts";
import type { SqliteStore } from "../sqlite.ts";
import type { ControlModule, ControlOptions } from "./contracts.ts";
import { legacyDigest } from "../protocol/templates.ts";

export function recordPreparation(db: DatabaseSync, machineId: string, hostId: string, value: unknown, now: number): void {
  if (!db.isTransaction) throw new TypeError("Preparation reports require the caller's heartbeat transaction.");
  const v = object(value);
  if (!["pending", "ready", "failed"].includes(String(v.state)) || typeof v.tokenHash !== "string" || !/^[a-f0-9]{64}$/.test(v.tokenHash)) throw new ServiceError("Invalid preparation report.", 400);
  const row = db.prepare("SELECT host,preparation_hash,prepared_at,preparation_state FROM machines WHERE id=?").get(identifier(machineId));
  if (!row || row.host !== identifier(hostId)) throw new ServiceError("Cannot report preparation for another host's machine.", 403);
  if (row.preparation_hash && row.preparation_hash !== v.tokenHash) throw new ServiceError("Preparation credential changed; inspect the host identity/state.", 409);
  const state = row.prepared_at || v.state === "ready" ? "ready" : row.preparation_state === "failed" ? "failed" : String(v.state);
  db.prepare("UPDATE machines SET preparation_hash=?,preparation_state=?,prepared_at=? WHERE id=?").run(v.tokenHash, state, Number(row.prepared_at) || (state === "ready" ? now : 0), identifier(machineId));
}
export function preparationReadiness(row: Record<string, unknown>, image: Record<string, unknown>): { preparation: { state: string; completedAt: number | null }; ready: boolean } {
  const required = ![undefined, "none"].includes(image.preparationDriver as "none" | undefined);
  return { preparation: { state: required ? String(row.preparation_state) : "notRequired", completedAt: Number(row.prepared_at) || null }, ready: row.observed === "running" && (!required || !!row.prepared_at) };
}
export function createModule(store: SqliteStore, _options: ControlOptions): ControlModule {
  return { handle(req) {
    if (req.method !== "POST" || !/^\/v1\/machines\/[^/]+\/prepared$/.test(req.path)) return undefined;
    if (req.body.state !== "ready" || Object.keys(req.body).length !== 1) throw new ServiceError("Expected a ready preparation receipt.", 400);
    const id = identifier(req.parts[2]), hash = legacyDigest(secret(req.token));
    return store.transaction(db => {
      const row = db.prepare("SELECT preparation_hash,prepared_at FROM machines WHERE id=?").get(id);
      if (!row || typeof row.preparation_hash !== "string" || row.preparation_hash.length !== hash.length || !timingSafeEqual(Buffer.from(row.preparation_hash), Buffer.from(hash))) throw new ServiceError("Preparation credential rejected.", 401);
      db.prepare("UPDATE machines SET preparation_state='ready',prepared_at=? WHERE id=?").run(Number(row.prepared_at) || store.clock(), id);
      return { body: { prepared: true } };
    });
  } };
}
