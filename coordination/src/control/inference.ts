import { hostAdmissionClosed, requireHostAdmission } from "./maintenance.ts";
import type { DatabaseSync } from "node:sqlite";
import { Accounts } from "../accounts.ts";
import { CapacityLedger } from "../capacity.ts";
import { identifier } from "../consumers.ts";
import { comparePlacementScore, placementScore } from '../placement.ts';
import type { PlacementScore } from '../placement.ts';
import type { Resources } from "../consumers.ts";
import { object, ServiceError } from "../errors.ts";
import type { ModelJobState } from "../model-job.ts";
import { resources } from "../resource-domains.ts";
import type { SqliteStore } from "../sqlite.ts";
import { requireAdmin } from "./contracts.ts";
import type { ControlModule, ControlOptions } from "./contracts.ts";
import { terminal, INFERENCE_LEASE_SECONDS, INFERENCE_HOST_PROVIDERS, fields, normalizeReport, inferenceOffer, inferenceRequest } from "../protocol/inference.ts";
import type { InferenceModel, InferenceRequest, InferenceJob, InferenceAssignment, NormalReport } from "../protocol/inference.ts";

const rank = (state: string): number => state === "queued" || state === "waitingForResources" ? 0 : state === "running" ? 1 : state === "unknown" ? 2 : 3;
const keys = ["cpu", "memoryMiB", "diskGiB"] as const;

interface JobRow {
  id: string; request: string; host: string; definition: string; desired: "running" | "cancelled";
  state: ModelJobState; detail: string; result: string | null; updated: number; created: number; seen?: number;
}
interface ReceiptRow { report: string; sequence: number }

function inTransaction(db: DatabaseSync): void {
  if (!db.isTransaction) throw new TypeError("Inference requires the caller's admission/heartbeat transaction.");
}

function released(report: NormalReport): boolean { return terminal(report.state) && report.stopped && report.cleanup === "complete"; }
function currentReceipt(db: DatabaseSync, row: JobRow, includeResult = true): { report: NormalReport; sequence: number } {
  const receipt = db.prepare(`SELECT ${includeResult ? "report" : "json_remove(report,'$.result') AS report"},sequence FROM inference_control_receipts WHERE job=?`).get(row.id) as unknown as ReceiptRow | undefined;
  return receipt ? { report: JSON.parse(receipt.report) as NormalReport, sequence: receipt.sequence } : {
    report: { state: row.state, detail: row.detail, stopped: false, cleanup: "pending", cancelRequested: false }, sequence: 0,
  };
}

/** Only owns inference tables. The legacy host/VM/image capacity tables belong to their controllers. */
function compatibleInferenceSchema(db: DatabaseSync): boolean {
  const columns = new Set(db.prepare("PRAGMA table_info(inference_jobs)").all().map(column => column.name));
  return ["id", "request", "host", "definition", "desired", "state", "detail", "result", "updated", "created"].every(column => columns.has(column));
}
function unavailableSchema(): never {
  throw new ServiceError("Legacy inference is unavailable for this opaque inference_jobs schema; its rows were not adopted.", 503, { retryable: false });
}

/** Returns false for opaque legacy tables without reading, altering or adopting their rows. */
export function initializeInference(db: DatabaseSync): boolean {
  inTransaction(db);
  db.exec("CREATE TABLE IF NOT EXISTS inference_jobs (id TEXT PRIMARY KEY, request TEXT NOT NULL, host TEXT NOT NULL, definition TEXT NOT NULL, desired TEXT NOT NULL, state TEXT NOT NULL, detail TEXT NOT NULL, result TEXT, updated REAL NOT NULL, created REAL NOT NULL)");
  if (!compatibleInferenceSchema(db)) return false;
  db.exec(`CREATE INDEX IF NOT EXISTS inference_jobs_host_state ON inference_jobs(host,state);
    CREATE TABLE IF NOT EXISTS inference_control_receipts (job TEXT PRIMARY KEY, report TEXT NOT NULL, sequence INTEGER NOT NULL);
    UPDATE inference_jobs SET state='unknown',result=NULL,detail='Legacy terminal outcome has no explicit stop/cleanup receipt; operator reconciliation is required.'
      WHERE state IN ('succeeded','failed','cancelled') AND id NOT IN (SELECT job FROM inference_control_receipts);`);
  return true;
}
export function jobView(db: DatabaseSync, row: JobRow, now: number, assignment = false, includeResult = true): InferenceJob | InferenceAssignment {
  const { report, sequence } = currentReceipt(db, row, includeResult && !assignment), held = !released(report);
  const result: InferenceJob = { id: row.id, hostId: row.host, model: (JSON.parse(row.request) as InferenceRequest).model,
    definition: inferenceOffer({ runtime: "ollama", models: [JSON.parse(row.definition)] }).models[0]!, desired: row.desired,
    state: !assignment && held && !terminal(report.state) && (row.seen === undefined || now - row.seen >= INFERENCE_LEASE_SECONDS) ? "unknown" : report.state,
    detail: report.detail, updatedAt: row.updated, stopped: report.stopped, cleanup: report.cleanup, reservationHeld: held, sequence,
    ...(includeResult && !assignment && report.state === "succeeded" && report.result ? { result: report.result } : {}) };
  return assignment ? { ...result, request: JSON.parse(row.request) as InferenceRequest } : result;
}

/** Caller must authenticate the current host credential in this SAME transaction first. FIFO is row insertion order. */
export function assignedInferenceJobs(db: DatabaseSync, hostId: string, now: number): InferenceAssignment[] {
  inTransaction(db);
  // Opaque rows belong to another slice and are never emitted as executable assignments.
  if (!compatibleInferenceSchema(db)) return [];
  return (db.prepare("SELECT * FROM inference_jobs WHERE host=? AND state NOT IN ('succeeded','failed','cancelled') ORDER BY rowid").all(identifier(hostId)) as unknown as JobRow[])
    .map(row => jobView(db, row, now, true) as InferenceAssignment);
}

/** Heartbeat hook. Authenticate the current host in this transaction before calling.
 * Throwing rolls back the caller's VM/host updates too; never catch and commit this error.
 */
export function reportInferenceJobs(db: DatabaseSync, hostId: string, value: unknown, now: number): void {
  inTransaction(db);
  const host = identifier(hostId), reports = object(value);
  if (Object.keys(reports).length > 32) throw new ServiceError("At most 32 inference reports are allowed.", 400);
  if (!compatibleInferenceSchema(db)) {
    if (Object.keys(reports).length) unavailableSchema();
    return;
  }
  for (const [id, input] of Object.entries(reports)) {
    const row = db.prepare("SELECT * FROM inference_jobs WHERE id=?").get(identifier(id)) as unknown as JobRow | undefined;
    if (!row || row.host !== host) throw new ServiceError("Cannot report inference assigned to another host.", 403);
    const next = normalizeReport(input, row), previous = currentReceipt(db, row);
    const suppliedSequence = object(input).sequence;
    if (suppliedSequence !== undefined && (typeof suppliedSequence !== "number" || !Number.isSafeInteger(suppliedSequence) || suppliedSequence < 1)) throw new ServiceError("Invalid inference report sequence.", 400);
    const same = JSON.stringify(next) === JSON.stringify(previous.report);
    if (same && (suppliedSequence === undefined || suppliedSequence === previous.sequence)) continue;
    if ((suppliedSequence !== undefined && suppliedSequence !== previous.sequence + 1) || released(previous.report)) throw new ServiceError("Conflicting, stale or closed inference receipt.", 409);
    if (terminal(previous.report.state)) {
      if (next.state !== previous.report.state || JSON.stringify(next.result) !== JSON.stringify(previous.report.result) ||
          (previous.report.stopped && !next.stopped) || (previous.report.cleanup === "complete" && next.cleanup !== "complete")) {
        throw new ServiceError("Terminal inference outcomes can only add stop and cleanup evidence.", 409);
      }
    } else if (rank(next.state) < rank(previous.report.state)) throw new ServiceError("Inference receipts cannot regress or replay unknown work.", 409);
    if (["running", "succeeded"].includes(next.state) && !terminal(previous.report.state) &&
        db.prepare("SELECT 1 FROM inference_jobs WHERE host=? AND rowid<(SELECT rowid FROM inference_jobs WHERE id=?) AND state NOT IN ('succeeded','failed','cancelled') LIMIT 1").get(host, row.id)) {
      throw new ServiceError("Inference execution must preserve assignment FIFO.", 409);
    }
    const sequence = suppliedSequence === undefined ? previous.sequence + 1 : suppliedSequence as number;
    db.prepare("INSERT INTO inference_control_receipts VALUES (?,?,?) ON CONFLICT(job) DO UPDATE SET report=excluded.report,sequence=excluded.sequence").run(row.id, JSON.stringify(next), sequence);
    // CapacityLedger reads this exact legacy table. Keep partial terminal evidence charged as unknown.
    db.prepare("UPDATE inference_jobs SET state=?,detail=?,result=?,updated=? WHERE id=?")
      .run(terminal(next.state) && !released(next) ? "unknown" : next.state, next.detail, next.result ? JSON.stringify(next.result) : null, now, row.id);
  }
}

/** Shared accounting hook for hosts that do not use CapacityLedger directly. */
export function inferenceUsed(db: DatabaseSync, hostId: string): Resources {
  inTransaction(db);
  if (!compatibleInferenceSchema(db)) unavailableSchema();
  const used = { cpu: 0, memoryMiB: 0, diskGiB: 0 };
  for (const row of db.prepare("SELECT definition FROM inference_jobs WHERE host=? AND state NOT IN ('succeeded','failed','cancelled')").all(identifier(hostId))) {
    const amount = resources(object(JSON.parse(String(row.definition))).resources);
    for (const key of keys) {
      used[key] += amount[key];
      if (!Number.isSafeInteger(used[key])) throw new ServiceError("Invalid inference capacity ledger.", 503);
    }
  }
  return used;
}

export function createModule(store: SqliteStore, _options: ControlOptions): ControlModule {
  const ledger = new CapacityLedger(store);
  const accounts = new Accounts(store);
  const available = store.transaction(initializeInference);
  return { handle(request) {
    const { method, path, parts } = request;
    const models = path === "/v1/models" && method === "GET";
    const collection = path === "/v1/jobs" && ["GET", "POST"].includes(method);
    const inspect = parts.length === 3 && parts[0] === "v1" && parts[1] === "jobs" && method === "GET";
    const cancel = parts.length === 4 && parts[0] === "v1" && parts[1] === "jobs" && parts[3] === "cancel" && method === "POST";
    if (!models && !collection && !inspect && !cancel) return undefined;
    const authenticated = requireAdmin(request);
    return store.transaction(db => {
      // principal() may open its own transaction. Human authority is checked again
      // on THIS connection so committed revocation/demotion wins without nesting.
      requireAdmin({ ...request, principal: () => authenticated.kind === "operator" ? authenticated : accounts.principalDb(db, request.token) });
      if (!available) unavailableSchema();
      try {
        if (models) {
          const inventory = db.prepare("SELECT * FROM hosts WHERE id NOT IN (SELECT id FROM retired_runners) ORDER BY id").all() as unknown as Array<{ id: string; offer: string; seen: number; enabled: number }>;
          return { body: { models: inventory.flatMap(host => {
            const offer = object(JSON.parse(host.offer));
            return offer.inference === undefined ? [] : inferenceOffer(offer.inference).models.map(model => ({ ...model, hostId: host.id, online: store.clock() - host.seen < INFERENCE_LEASE_SECONDS, accepting: !hostAdmissionClosed(db, host.id).closed }));
          }) } };
        }
        if (collection && method === "POST") {
          const input = inferenceRequest(request.body);
          const old = db.prepare("SELECT j.*,h.seen FROM inference_jobs j LEFT JOIN hosts h ON h.id=j.host WHERE j.id=?").get(input.id) as unknown as JobRow | undefined;
          if (old) {
            if (JSON.stringify(inferenceRequest(JSON.parse(old.request))) !== JSON.stringify(input)) throw new ServiceError("Request identity is already used for another inference specification.", 409);
            return { body: jobView(db, old, store.clock()) };
          }
          if (input.hostId) requireHostAdmission(db, input.hostId);
          const candidates: Array<{ score: PlacementScore; host: string; model: InferenceModel }> = [];
          const hosts = db.prepare("SELECT * FROM hosts WHERE enabled=1 AND id NOT IN (SELECT id FROM retired_runners) ORDER BY id").all() as unknown as Array<{ id: string; offer: string; seen: number }>;
          for (const host of hosts) {
            if (hostAdmissionClosed(db, host.id).closed) continue;
            if (store.clock() - host.seen >= INFERENCE_LEASE_SECONDS || (input.hostId !== undefined && input.hostId !== host.id)) continue;
            const offer = object(JSON.parse(host.offer));
            if (offer.inference === undefined) continue;
            if (!INFERENCE_HOST_PROVIDERS.includes(String(offer.provider))) throw new ServiceError("Embedded inference requires a native Mac or Linux host offer.", 409);
            if (Number(db.prepare("SELECT count(*) AS n FROM inference_jobs WHERE host=? AND state NOT IN ('succeeded','failed','cancelled')").get(host.id)!.n) >= 32) continue;
            const remaining = ledger.remaining(db, host.id), used = ledger.used(db, host.id), physical = resources(offer.capacity), limits = ledger.hostLimits(db, host.id);
            const capacity = Object.fromEntries(keys.map(key => [key, Math.min(physical[key], limits[key])])) as unknown as Resources;
            for (const model of inferenceOffer(offer.inference).models) {
              if (model.id === input.model && (input.digest === undefined || input.digest === model.digest) && keys.every(key => model.resources[key] <= remaining[key])) {
                candidates.push({ score: placementScore(capacity, used, model.resources), host: host.id, model });
              }
            }
          }
          if (!candidates.length) throw new ServiceError("No online accepting host offers this model and enough unreserved capacity.", 409);
          if (input.digest === undefined && new Set(candidates.map(candidate => candidate.model.digest)).size > 1) throw new ServiceError("Multiple model digests are available; choose digest explicitly.", 409);
          candidates.sort((a, b) => comparePlacementScore(a.score, b.score) || (a.host < b.host ? -1 : a.host > b.host ? 1 : 0));
          const chosen = candidates[0]!, now = store.clock();
          db.prepare("INSERT INTO inference_jobs VALUES (?,?,?,?,'running','queued','',NULL,?,?)").run(input.id, JSON.stringify(input), chosen.host, JSON.stringify(chosen.model), now, now);
          const row = db.prepare("SELECT j.*,h.seen FROM inference_jobs j JOIN hosts h ON h.id=j.host WHERE j.id=?").get(input.id) as unknown as JobRow;
          return { body: jobView(db, row, now) };
        }
        if (cancel) {
          fields(request.body, []);
          const id = identifier(parts[2]);
          if (!db.prepare("SELECT 1 FROM inference_jobs WHERE id=?").get(id)) throw new ServiceError("Unknown inference job.", 404);
          db.prepare("UPDATE inference_jobs SET desired='cancelled',updated=? WHERE id=? AND state NOT IN ('succeeded','failed','cancelled')").run(store.clock(), id);
        }
        if (inspect || cancel) {
          const row = db.prepare("SELECT j.*,h.seen FROM inference_jobs j LEFT JOIN hosts h ON h.id=j.host WHERE j.id=?").get(identifier(parts[2])) as unknown as JobRow | undefined;
          if (!row) throw new ServiceError("Unknown inference job.", 404);
          return { body: jobView(db, row, store.clock()) };
        }
        const rows = db.prepare("SELECT j.id,j.host,j.request,j.definition,j.desired,j.state,j.detail,NULL AS result,j.updated,j.created,h.seen FROM inference_jobs j LEFT JOIN hosts h ON h.id=j.host ORDER BY j.rowid DESC LIMIT 100").all() as unknown as JobRow[];
        return { body: { jobs: rows.map(row => jobView(db, row, store.clock(), false, false)) } };
      } catch (error) {
        if (error instanceof Error && /no such (table|column)/.test(error.message)) throw new ServiceError("Inference requires the integrated host, VM, image and capacity ledgers.", 503, { retryable: false });
        throw error;
      }
    });
  } };
}
