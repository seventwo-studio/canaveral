import type { DatabaseSync } from "node:sqlite";
import { COLD_HEARTBEAT_BATCH, COLD_STORAGE_VERSION, coldStorageErrors, parseColdHostHeartbeat, parseColdWorkTask } from "../cold-storage/contracts.ts";
import type { ColdControllerHeartbeat, ColdParsedBatch, ColdWorkReport } from "../cold-storage/contracts.ts";
import { ServiceError } from "../errors.ts";
import { applyColdReport, coldBindingMatches, coldWorkBinding, recordColdRemovalIssuance } from "./cold-storage.ts";
import { coldMachine, coldIdentity, coldParked } from "./cold-ledger.ts";
import type { ColdMachineRow } from "./cold-ledger.ts";

export function coldHeartbeat(db: DatabaseSync, host: string, enabled: boolean, raw: unknown, now: number): ColdControllerHeartbeat | undefined {
  const reply: ColdControllerHeartbeat = { protocolVersion: COLD_STORAGE_VERSION, tasks: [], acknowledged: [] };
  const previous = db.prepare("SELECT cursor FROM cold_host_protocol WHERE host=?").get(host);
  let extension;
  let refused = false;
  if (previous && raw !== undefined) {
    try { extension = parseColdHostHeartbeat(raw); }
    catch (error) {
      if (!(error instanceof ServiceError)) throw error;
      refused = true;
    }
  }
  const offered = extension?.capability;
  const cap = offered ? { protocolVersion: COLD_STORAGE_VERSION, storeId: offered.storeId, ready: offered.ready } : null;
  db.prepare(`INSERT INTO cold_host_protocol (host,capability,negotiated) VALUES (?,?,?)
    ON CONFLICT(host) DO UPDATE SET capability=excluded.capability,negotiated=excluded.negotiated`)
    .run(host, cap && JSON.stringify(cap), Number(!!extension));
  // Removing the extension revokes cold authority immediately when the envelope cannot be used.
  if (!extension) return refused ? undefined : reply;
  for (const item of extension.reports.rejected)
    reply.acknowledged.push({ reportIndex: item.index, status: "rejected", code: item.code });
  const contradictory = conflictingRestoreReports(db, host, extension.reports);
  for (const { index, value } of extension.reports.items)
    reply.acknowledged.push(!contradictory.has(value.machineId) && applyColdReport(db, host, value, now) ? { reportIndex: index, status: "accepted" }
      : { reportIndex: index, status: "rejected", code: coldStorageErrors.staleReport.code });
  reply.acknowledged.sort((a, b) => a.reportIndex - b.reportIndex);
  const rows = db.prepare(`SELECT * FROM cold_machines WHERE host=? AND phase IS NOT NULL AND awaiting_release=0 AND state!='retired'
    AND (phase IN ('park-abort','restore-abort') OR (?=1 AND store=?))
    ORDER BY machine<=?,machine LIMIT ?`).all(host, Number(enabled && !!cap?.ready), cap?.storeId ?? null, previous!.cursor!, COLD_HEARTBEAT_BATCH) as unknown as ColdMachineRow[];
  for (const row of enabled ? rows : []) {
    const phase = row.phase!, base = { ...coldWorkBinding(row), phase };
    const archive = coldParked(row)?.archive ?? null;
    const task = parseColdWorkTask(phase === "park-upload" ? { ...base, machine: coldIdentity(row) }
      : phase === "park-abort" || phase === "restore-abort" ? { ...base, archive, abortId: row.abort } : { ...base, archive });
    if (!row.issued) {
      db.prepare(`UPDATE cold_machines SET issued=1,upload_issued=MAX(upload_issued,?),
        removal_issued=MAX(removal_issued,?),publish_issued=MAX(publish_issued,?) WHERE machine=?`)
        .run(Number(phase === "park-upload"), Number(phase === "park-remove"), Number(phase === "restore-publish"), row.machine);
      if (phase === "park-remove") recordColdRemovalIssuance(db, row.request);
    }
    reply.tasks.push(task);
  }
  if (reply.tasks.length) db.prepare("UPDATE cold_host_protocol SET cursor=? WHERE host=?").run(reply.tasks.at(-1)!.machineId, host);
  return reply;
}

/** A publication and an absence proof cannot both settle the current restore. */
function conflictingRestoreReports(db: DatabaseSync, host: string, reports: ColdParsedBatch<ColdWorkReport>): Set<string> {
  const proofs = new Map<string, "restore-publish" | "restore-abort">();
  const conflicts = new Set<string>();
  for (const { value } of reports.items) {
    if (value.hostId !== host || value.state !== "complete" || (value.phase !== "restore-publish" && value.phase !== "restore-abort")) continue;
    const row = coldMachine(db, value.machineId);
    if (!row || row.phase !== "restore-abort" || !row.issued || !row.publish_issued || row.awaiting_release ||
        !coldBindingMatches(row, value) || value.manifestSha256 !== row.manifest_sha256) continue;
    const prior = proofs.get(value.machineId);
    if (prior && prior !== value.phase) conflicts.add(value.machineId);
    proofs.set(value.machineId, value.phase);
  }
  return conflicts;
}

export function coldAssignment(db: DatabaseSync, host: string, id: string): { generation: number } | null | undefined {
  const row = coldMachine(db, id);
  if (!row?.state) return undefined;
  if (row.state === "deleting" || row.state === "retired" || row.state === "parked" && coldParked(row)?.localRemoval === "complete" ||
      !db.prepare("SELECT negotiated FROM cold_host_protocol WHERE host=?").get(host)?.negotiated) return null;
  return { generation: row.generation };
}
