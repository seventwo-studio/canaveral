import type { DatabaseSync } from "node:sqlite";
import { COLD_HEARTBEAT_BATCH, COLD_STORAGE_VERSION, coldStorageErrors, parseColdHostHeartbeat, parseColdWorkTask } from "../cold-storage/contracts.ts";
import type { ColdControllerHeartbeat, ColdParsedBatch, ColdWorkReport } from "../cold-storage/contracts.ts";
import { ServiceError } from "../errors.ts";
import { applyColdReport, blockRejectedColdReport, coldBindingMatches, coldWorkBinding } from "./cold-storage.ts";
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
  const rawReports = (raw as { reports: unknown[] }).reports;
  for (const item of extension.reports.rejected) {
    blockRejectedColdReport(db, host, rawReports[item.index]);
    reply.acknowledged.push({ reportIndex: item.index, status: "rejected", code: item.code });
  }
  const contradictory = conflictingAbortReports(db, host, extension.reports);
  for (const { index, value } of extension.reports.items) {
    if (!contradictory.has(value.machineId) && applyColdReport(db, host, value, now)) {
      reply.acknowledged.push({ reportIndex: index, status: "accepted" });
    } else {
      blockRejectedColdReport(db, host, value);
      reply.acknowledged.push({ reportIndex: index, status: "rejected", code: coldStorageErrors.staleReport.code });
    }
  }
  reply.acknowledged.sort((a, b) => a.reportIndex - b.reportIndex);
  const rows = db.prepare(`SELECT * FROM cold_machines WHERE host=? AND phase IS NOT NULL AND awaiting_release=0 AND state!='retired'
    AND (phase IN ('park-abort','restore-abort') OR abandon IS NOT NULL OR (?=1 AND store=?))
    ORDER BY machine<=?,machine LIMIT ?`).all(host, Number(enabled && !!cap?.ready), cap?.storeId ?? null, previous!.cursor!, COLD_HEARTBEAT_BATCH) as unknown as ColdMachineRow[];
  for (const row of enabled ? rows : []) {
    const phase = row.phase!, base = { ...coldWorkBinding(row), phase };
    const archive = coldParked(row)?.archive ?? null;
    const task = parseColdWorkTask(phase === "park-upload" ? { ...base, formatVersion: 1, machine: coldIdentity(row) }
      : phase === "park-abort" || phase === "restore-abort" ? { ...base, archive, abortId: row.abort }
        : { ...base, archive, ...(row.abandon ? { abandonId: row.abandon } : {}) });
    if (!row.issued) {
      db.prepare(`UPDATE cold_machines SET issued=1,upload_issued=MAX(upload_issued,?),
        remove_delivered=MAX(remove_delivered,?),publish_issued=MAX(publish_issued,?),
        cleanup_delivered=MAX(cleanup_delivered,?) WHERE machine=?`)
        .run(Number(phase === "park-upload"), Number(phase === "park-remove"), Number(phase === "restore-publish"),
          Number(phase === "restore-delete" && !row.abandon), row.machine);
    }
    reply.tasks.push(task);
  }
  if (reply.tasks.length) db.prepare("UPDATE cold_host_protocol SET cursor=? WHERE host=?").run(reply.tasks.at(-1)!.machineId, host);
  return reply;
}

/** Opposing proofs cannot both settle the current operation. */
function conflictingAbortReports(db: DatabaseSync, host: string, reports: ColdParsedBatch<ColdWorkReport>): Set<string> {
  const proofs = new Map<string, ColdWorkReport["phase"]>();
  const conflicts = new Set<string>();
  for (const { value } of reports.items) {
    if (value.hostId !== host || value.state !== "complete") continue;
    const row = coldMachine(db, value.machineId);
    if (!row?.issued || row.awaiting_release || !coldBindingMatches(row, value)) continue;
    const park = row.phase === "park-abort" && row.remove_delivered && (value.phase === "park-remove" || value.phase === "park-abort");
    const restore = row.phase === "restore-abort" && row.publish_issued && (value.phase === "restore-publish" || value.phase === "restore-abort");
    if ((!park && !restore) || ("manifestSha256" in value && value.manifestSha256 !== row.manifest_sha256)) continue;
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
