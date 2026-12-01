import type { DatabaseSync } from "node:sqlite";
import {
  COLD_HEARTBEAT_BATCH, COLD_STORAGE_VERSION, coldStorageErrors, parseColdAbandonRequest,
  parseColdAbortRequest, parseColdActionRequest, parseColdMachineIdentity,
} from "../cold-storage/contracts.ts";
import type {
  ColdAction, ColdActionStatus, ColdArchivePin, ColdCapability, ColdParkedRecord,
  ColdWorkBinding, ColdWorkPhase, ColdWorkReport,
} from "../cold-storage/contracts.ts";
import { ServiceError } from "../errors.ts";
import { recordEvent } from "../events.ts";
import { assignmentFingerprint } from "../runtime-process.ts";
import { owns, requireAdmin, requireScope } from "./contracts.ts";
import type { ControlRequest, Principal } from "./contracts.ts";
import { coldMachine, coldIdentity, coldOperation, coldParked, coldTable } from "./cold-ledger.ts";
import type { ColdMachineRow, ColdOperationRow } from "./cold-ledger.ts";
import { deletion, hasPendingPowerOff, isDeleted, leaseOwned } from "./lifecycle.ts";
import { hostAdmissionClosed, requireHostAdmission } from "./maintenance.ts";
import { machineIdentifier, machineImageRuntime, visibleMachine } from "./machines.ts";
import type { MachineRow, MachineStore } from "./machines.ts";
import { legacyJson } from "../protocol/templates.ts";
import { poolDevice } from "./pool-ledger.ts";

const discovery = { protocolVersion: COLD_STORAGE_VERSION } as const;
const phases = {
  park: "park-upload", restore: "restore-publish", delete: "parked-delete",
  "park-abort": "park-abort", "restore-abort": "restore-abort", abandon: "abandon",
} as const;
const unsupported = () => new ServiceError("Cold storage is unsupported for this machine or host.", 409, { code: "capability_unsupported" });
const conflict = () => new ServiceError("Cold storage operation conflicts with current state.", 409);
const hostLimitReached = (db: DatabaseSync, host: string) => Number(db.prepare(
  "SELECT COUNT(*) AS n FROM cold_machines WHERE host=? AND phase IS NOT NULL AND state!='retired'",
).get(host)!.n) >= COLD_HEARTBEAT_BATCH;
const missing = () => new ServiceError("Unknown cold storage request.", 404);
function coldError(detail: string, error: typeof coldStorageErrors.unavailable | typeof coldStorageErrors.capacity | typeof coldStorageErrors.abortTooLate | typeof coldStorageErrors.assignment): never {
  throw new ServiceError(detail, error.status, error);
}
function capability(db: DatabaseSync, host: string): ColdCapability | null {
  const value = db.prepare("SELECT capability FROM cold_host_protocol WHERE host=?").get(host)?.capability;
  return value == null ? null : JSON.parse(String(value)) as ColdCapability;
}
function parkProvider(host: MachineRow, row: MachineRow): boolean {
  try {
    const offer = JSON.parse(String(host.offer)), template = JSON.parse(String(row.template));
    return template.os === "linux" && machineImageRuntime(offer, template) === "apple";
  } catch (error) {
    if (error instanceof ServiceError || error instanceof SyntaxError) return false;
    throw error;
  }
}
function liveHost(db: DatabaseSync, host: MachineRow | undefined, now: number, leaseSeconds: number): boolean {
  return !!host?.enabled && now - Number(host.seen) < leaseSeconds &&
    !(coldTable(db, "retired_runners") && db.prepare("SELECT 1 FROM retired_runners WHERE id=?").get(host.id!));
}
function parkBinding(store: MachineStore, db: DatabaseSync, row: MachineRow) {
  const assignment = store.machine(db, row, true, true);
  const { id, revision, arch } = assignment.template;
  try {
    return parseColdMachineIdentity({
      machineId: row.id, hostId: row.host, ownerId: row.owner, name: assignment.name,
      template: { id, revision, arch }, diskGiB: assignment.resources.diskGiB,
      assignmentSha256: assignmentFingerprint(assignment),
    });
  } catch (error) {
    if (error instanceof ServiceError && error.status === 400) throw unsupported();
    throw error;
  }
}
function parkEligibility(db: DatabaseSync, row: MachineRow, host: MachineRow | undefined): void {
  const id = String(row.id);
  if (!host || !parkProvider(host, row) || leaseOwned(db, id) || poolDevice(db, id)) throw unsupported();
  if (row.desired !== "stopped" || row.observed !== "stopped" || deletion(db, id) || hasPendingPowerOff(db, id)) throw conflict();
  for (const [table, states] of [
    ["image_tasks", "'queued','running','unknown'"],
    ["device_operations", "'queued','running'"],
    ["owner_display_sessions", "'pending','attaching','ready'"],
    ["owner_terminal_sessions", "'pending','attaching','ready','detached'"],
    ["mobile_video_sessions", "'pending','attaching','ready','detached','cleanup_pending'"],
  ] as const) {
    if (coldTable(db, table) && db.prepare(`SELECT 1 FROM ${table} WHERE machine=? AND state IN (${states})`).get(id)) throw conflict();
  }
}

export function canPark(store: MachineStore, db: DatabaseSync, row: MachineRow): boolean {
  if (coldMachine(db, String(row.id))?.state != null || row.desired !== "stopped" || row.observed !== "stopped") return false;
  const host = db.prepare("SELECT * FROM hosts WHERE id=?").get(row.host!);
  if (!liveHost(db, host, store.store.clock(), store.leaseSeconds) || !capability(db, String(row.host))?.ready ||
      hostAdmissionClosed(db, String(row.host)).closed || hostLimitReached(db, String(row.host))) return false;
  try {
    parkEligibility(db, row, host);
    parkBinding(store, db, row);
    return true;
  } catch (error) {
    if (error instanceof ServiceError && error.status === 409) return false;
    throw error;
  }
}

function status(row: ColdOperationRow): ColdActionStatus {
  const { id, machine, action, phase, state } = row;
  return { id, machineId: machine, action, phase, state, code: row.code } as ColdActionStatus;
}

function emit(db: DatabaseSync, op: ColdOperationRow, data: Record<string, unknown> = {}): void {
  recordEvent(db, "machine.cold_storage", {
    request: op.id, machine: op.machine, host: op.host, subject: op.machine,
    data: { actorKind: op.actor_kind, actorId: op.actor_id, action: op.action, phase: op.phase,
      state: op.state, ...(op.code ? { code: op.code } : {}), ...data },
  });
}

function updateOperation(db: DatabaseSync, id: string, phase: ColdActionStatus["phase"], state: ColdActionStatus["state"],
  code: ColdActionStatus["code"] = null, data?: Record<string, unknown>): void {
  const row = coldOperation(db, id)!;
  if (row.phase === phase && row.state === state && row.code === code) return;
  db.prepare("UPDATE cold_operations SET phase=?,state=?,code=? WHERE id=?").run(phase, state, code, id);
  emit(db, coldOperation(db, id)!, data);
}

function leak(db: DatabaseSync, row: ColdMachineRow, id: string, possibleLocalStorage: boolean, loss: "host" | "store" | null = null) {
  const erased = row.phase === "restore-delete" && Boolean(row.awaiting_release);
  const namespaceUsed = row.upload_issued || row.request !== row.archive;
  const possibleObjectPrefix = namespaceUsed && !erased
    ? `canaveral-cold/v1/hosts/${row.host}/machines/${row.machine}/archives/${row.archive}/` : null;
  db.prepare("INSERT INTO cold_leaks VALUES (?,?,?,?,?,?,?,?,?)").run(
    id, row.machine, row.host, row.archive, row.store, row.manifest_sha256,
    possibleObjectPrefix, Number(possibleLocalStorage), loss,
  );
  return { possibleObjectPrefix, storeId: row.store, archiveId: row.archive };
}

export function requireUnusedColdRequest(db: DatabaseSync, principal: Principal, id: string): void {
  const op = coldOperation(db, id);
  if (!op) return;
  const owner = db.prepare("SELECT owner FROM machines WHERE id=?").get(op.machine);
  if (!owner || !owns(principal, owner.owner)) throw missing();
  throw conflict();
}

function admit(store: MachineStore, db: DatabaseSync, req: ControlRequest, machineId: string, action: ColdAction): ColdActionStatus {
  const principal = requireScope(req, "write");
  const abort = action === "park-abort" || action === "restore-abort" ? parseColdAbortRequest(req.body) : undefined;
  const abandon = action === "abandon" ? parseColdAbandonRequest(req.body, machineId) : undefined;
  const input = abort ?? abandon ?? parseColdActionRequest(req.body);
  const machine = visibleMachine(db, req, machineId);
  if (action === "abandon") requireAdmin(req);
  const intent = legacyJson(input);
  const existing = coldOperation(db, input.id);
  if (existing) {
    const target = db.prepare("SELECT owner FROM machines WHERE id=?").get(existing.machine);
    if (!target || !owns(principal, target.owner)) throw missing();
    if (existing.machine !== machineId || existing.action !== action || existing.intent !== intent) throw conflict();
    return status(existing);
  }
  const creation = db.prepare("SELECT owner FROM machines WHERE id=?").get(input.id);
  if (creation) { if (!owns(principal, creation.owner)) throw missing(); throw conflict(); }
  for (const table of ["machine_power_offs", "machine_deletions", "lease_cleanup_members"]) {
    const existing = db.prepare(`SELECT m.owner FROM ${table} o JOIN machines m ON m.id=o.machine WHERE o.id=?`).get(input.id);
    if (existing) { if (!owns(principal, existing.owner)) throw missing(); throw conflict(); }
  }
  if (isDeleted(db, machineId)) throw missing();
  const hostId = String(machine.host), phase = phases[action], cold = coldMachine(db, machineId);
  if (cold?.awaiting_release && abandon?.loss !== "host") throw conflict();
  const currentPin = cold && coldParked(cold);
  const original = abort && coldOperation(db, abort.operationId);
  if (abort) {
    if (!original) throw missing();
    const target = db.prepare("SELECT owner FROM machines WHERE id=?").get(original.machine);
    if (!target || !owns(principal, target.owner)) throw missing();
    if (original.machine !== machineId || original.action !== (action === "park-abort" ? "park" : "restore")) throw conflict();
  }

  if (abandon) {
    if (!cold?.state) throw conflict();
    if (abandon.loss === "host") {
      const host = db.prepare("SELECT seen FROM hosts WHERE id=?").get(hostId);
      if (host && store.store.clock() - Number(host.seen) < store.leaseSeconds) throw conflict();
    }
    if (abandon.loss === "store") {
      if (cold.abandon) throw conflict();
      if (cold.phase === "restore-delete" && cold.state === "stopped" && currentPin) {
        db.prepare("UPDATE cold_machines SET abandon=?,issued=0 WHERE machine=?").run(input.id, machineId);
        insertOperation("pending");
        return status(coldOperation(db, input.id)!);
      }
      if (!(cold.state === "parked" && cold.phase === null && currentPin?.localRemoval === "complete") && cold.state !== "deleting") throw conflict();
    }
    const possibleLocalStorage = cold.state !== "deleting" && (cold.state !== "parked" || currentPin?.localRemoval !== "complete");
    const details = leak(db, cold, input.id, possibleLocalStorage, abandon.loss);
    const active = db.prepare("SELECT id,phase FROM cold_operations WHERE machine=? AND state IN ('pending','retrying','blocked')").all(machineId);
    for (const op of active) updateOperation(db, String(op.id), op.phase as ColdWorkPhase, "abandoned");
    db.prepare("UPDATE cold_machines SET state='retired',phase=NULL,awaiting_release=0,parked=NULL WHERE machine=?").run(machineId);
    recordPermanentDeletion(db, input.id, machineId, store.store.clock());
    insertOperation("complete", { ...details, loss: abandon.loss, hostReceipt: false, possibleLocalStorage });
  } else if (abort) {
    const cutoff = action === "park-abort" ? original?.phase === "park-remove" && original.state === "complete" : original?.phase === "restore-delete";
    if (cutoff || db.prepare("SELECT 1 FROM cold_receipts WHERE request=? AND phase=? AND state='blocked'").get(abort.operationId, action))
      coldError("The original cold storage operation has passed its abort cutoff.", coldStorageErrors.abortTooLate);
    if (!cold || cold.request !== abort.operationId) throw conflict();
    if (cold.abort !== null || !cold.phase ||
        (action === "park-abort" ? !["park-upload", "park-remove"].includes(cold.phase) : cold.phase !== "restore-publish")) throw conflict();
    db.prepare("UPDATE cold_machines SET abort=?,phase=?,issued=0 WHERE machine=?").run(input.id, phase, machineId);
    insertOperation("pending");
  } else {
    if (action === "park" ? cold?.state != null : cold?.state !== "parked" || cold.phase !== null || currentPin?.localRemoval !== "complete") throw conflict();
    const host = db.prepare("SELECT * FROM hosts WHERE id=?").get(hostId);
    if (action === "park") parkEligibility(db, machine, host);
    if (action !== "delete") requireHostAdmission(db, hostId);
    const cap = capability(db, hostId);
    if (!db.prepare("SELECT negotiated FROM cold_host_protocol WHERE host=?").get(hostId)?.negotiated) throw unsupported();
    if (!liveHost(db, host, store.store.clock(), store.leaseSeconds) || !cap?.ready || (cold?.state === "parked" && cold.store !== cap.storeId))
      coldError("The pinned cold storage host or store is unavailable.", coldStorageErrors.unavailable);
    if (hostLimitReached(db, hostId)) coldError("The host has reached its active cold storage operation limit.", coldStorageErrors.unavailable);
    const identity = action === "park" ? parkBinding(store, db, machine) : coldIdentity(cold!);
    if (action === "restore" && identity.assignmentSha256 !== assignmentFingerprint(store.machine(db, machine, true, true)))
      coldError("The current assignment differs from the archived assignment.", coldStorageErrors.assignment);
    if (action === "restore" && identity.diskGiB > store.remainingCapacity(db, hostId, machineId).diskGiB)
      coldError("The assigned host has insufficient unreserved disk for restore.", coldStorageErrors.capacity);
    db.prepare(`INSERT INTO cold_machines (machine,host,generation,state,request,phase,identity,archive,store,parked,manifest_sha256)
      VALUES (?,?,?,?,?,?,?,?,?,?,?) ON CONFLICT(machine) DO UPDATE SET host=excluded.host,generation=excluded.generation,
      state=excluded.state,request=excluded.request,abort=NULL,abandon=NULL,phase=excluded.phase,identity=excluded.identity,
      archive=excluded.archive,store=excluded.store,parked=excluded.parked,manifest_sha256=excluded.manifest_sha256,issued=0,upload_issued=0,remove_delivered=0,publish_issued=0,cleanup_delivered=0,awaiting_release=0`)
      .run(machineId, hostId, (cold?.generation ?? 0) + 1, action === "park" ? "parking" : action === "restore" ? "restoring" : "deleting",
        input.id, phase, JSON.stringify(identity), action === "park" ? input.id : cold!.archive, cap!.storeId,
        action === "park" ? null : cold!.parked, action === "park" ? null : cold!.manifest_sha256);
    insertOperation("pending");
  }
  return status(coldOperation(db, input.id)!);

  function insertOperation(state: "pending" | "complete", details?: Record<string, unknown>): void {
    db.prepare("INSERT INTO cold_operations VALUES (?,?,?,?,?,?,NULL,?,?,?)").run(
      input.id, machineId, hostId, action, phase, state,
      principal.kind === "operator" || principal.user?.role === "admin" && principal.scopes.includes("admin") ? "admin" : "account",
      principal.user?.id ?? null, intent,
    );
    emit(db, coldOperation(db, input.id)!, details);
  }
}

export function handleColdStorage(store: MachineStore, req: ControlRequest, transaction: <T>(run: (db: DatabaseSync) => T) => T) {
  const { method, parts, path } = req;
  if (method === "GET" && path === "/v1/cold-storage") return { body: transaction(() => { req.principal(); return discovery; }) };
  if (parts[0] !== "v1" || parts[1] !== "machines" || parts[3] !== "cold-storage") return undefined;
  const machineId = machineIdentifier(parts[2]);
  if (method === "POST" && parts.length === 5 && Object.hasOwn(phases, parts[4]!))
    return { body: transaction(db => admit(store, db, req, machineId, parts[4] as ColdAction)) };
  if (method === "GET" && parts.length === 6 && parts[4] === "requests") return { body: transaction(db => {
    requireScope(req, "read");
    visibleMachine(db, req, machineId);
    const op = coldOperation(db, parseColdActionRequest({ id: parts[5] }).id);
    if (!op || op.machine !== machineId) throw missing();
    return status(op);
  }) };
  return undefined;
}

export function coldWorkBinding(row: ColdMachineRow): ColdWorkBinding {
  return { machineId: row.machine, hostId: row.host, requestId: row.request, generation: row.generation,
    archiveId: row.archive, storeId: row.store, assignmentSha256: coldIdentity(row).assignmentSha256 };
}

export function coldBindingMatches(row: ColdMachineRow, report: ColdWorkReport): boolean {
  const binding = coldWorkBinding(row);
  const abort = report.phase === "park-abort" || report.phase === "restore-abort";
  return (Object.keys(binding) as (keyof ColdWorkBinding)[]).every(key => (abort && key === "assignmentSha256") || binding[key] === report[key]) &&
    (!abort || row.abort === report.abortId);
}

function knownArchive(pin: ColdArchivePin): ColdArchivePin {
  return { formatVersion: pin.formatVersion, manifestSha256: pin.manifestSha256, manifestBytes: pin.manifestBytes,
    logicalBytes: pin.logicalBytes, archiveBytes: pin.archiveBytes };
}

function knownProof(report: ColdWorkReport): string {
  return JSON.stringify([
    report.machineId, report.hostId, report.requestId, report.generation, report.archiveId, report.storeId,
    report.phase === "park-abort" || report.phase === "restore-abort" ? report.abortId : report.assignmentSha256,
    report.state === "complete" && report.phase === "restore-delete" ? report.archiveTombstoned ?? false : null,
    report.state === "complete" && report.phase === "park-upload" ? knownArchive(report.archive) : null,
    report.state === "complete" && report.phase !== "park-upload" && report.phase !== "park-abort" ? report.manifestSha256 : null,
    report.state === "complete" && report.phase === "park-abort" ? report.uploadDisposition : null,
    report.state === "blocked" || report.state === "retrying" ? report.code : null,
  ]);
}

/** Older controllers recognize only the ordinary permanent deletion tombstone. */
function recordPermanentDeletion(db: DatabaseSync, id: string, machine: string, now: number): void {
  db.prepare("INSERT INTO machine_deletions (id,machine,state,created) VALUES (?,?,'complete',?)").run(id, machine, now);
}

export function applyColdReport(db: DatabaseSync, host: string, report: ColdWorkReport, now: number): boolean {
  if (report.hostId !== host) return false;
  const proof = knownProof(report);
  const retained = db.prepare("SELECT proof FROM cold_receipts WHERE request=? AND phase=? AND state=?")
    .get(report.requestId, report.phase, report.state);
  if (retained) return retained.proof === proof;

  const row = coldMachine(db, report.machineId);
  if (!row || !coldBindingMatches(row, report)) return false;
  const operation = row.abort ?? row.request;
  if (report.state === "released") {
    if (!row.awaiting_release || row.phase !== report.phase) return false;
    saveProof();
    const op = coldOperation(db, row.abandon ?? operation)!;
    emit(db, op, { state: "released" });
    db.prepare(`UPDATE cold_machines SET phase=NULL,awaiting_release=0,state=CASE WHEN state='stopped' THEN NULL ELSE state END WHERE machine=?`).run(row.machine);
    return true;
  }
  if (!row.phase || row.awaiting_release) return false;
  const raced = report.state === "complete" && (
    row.phase === "park-abort" && report.phase === "park-remove" && row.remove_delivered ||
    row.phase === "restore-abort" && report.phase === "restore-publish" && row.publish_issued
  );
  const cleanupReissue = row.abandon && row.cleanup_delivered && report.phase === "restore-delete" &&
    row.phase === report.phase && !row.issued;
  if (cleanupReissue && (report.state === "retrying" || report.state === "blocked")) return true;
  const cleanupRace = cleanupReissue && report.state === "complete" && report.archiveDeleted === true;
  if (!raced && (row.phase !== report.phase || (!row.issued && !cleanupRace))) return false;
  if (report.state !== "complete") {
    if ((report.phase === "park-abort" || report.phase === "restore-abort") && report.code === coldStorageErrors.abortTooLate.code) {
      if (report.phase === "park-abort" ? !row.remove_delivered : !row.publish_issued) return false;
      saveProof();
      refuseAbort(report.phase);
      const resume = report.phase === "park-abort" ? "park-remove" : "restore-publish";
      db.prepare("UPDATE cold_machines SET phase=?,issued=?,abort=NULL WHERE machine=?")
        .run(resume, report.phase === "park-abort" ? row.remove_delivered : row.publish_issued, row.machine);
      updateOperation(db, row.request, resume, "pending");
    } else if (report.state !== "retrying" || coldOperation(db, operation)?.state !== "blocked") {
      updateOperation(db, operation, report.phase, report.state, report.code);
    }
    return true;
  }
  const parked = coldParked(row);
  if (report.phase === "restore-delete" && (report.archiveTombstoned ? !row.abandon : !row.cleanup_delivered)) return false;
  if (report.phase !== "park-upload" && report.phase !== "park-abort" && report.manifestSha256 !== parked?.archive.manifestSha256) return false;
  saveProof();
  switch (report.phase) {
    case "park-upload": {
      const pin: ColdParkedRecord = { machine: coldIdentity(row), archiveId: row.archive, storeId: row.store,
        archive: knownArchive(report.archive), parkedAt: new Date(now * 1000).toISOString(), localRemoval: "pending" };
      advance("parked", "park-remove", pin);
      db.prepare("UPDATE cold_machines SET manifest_sha256=? WHERE machine=?").run(pin.archive.manifestSha256, row.machine);
      updateOperation(db, operation, "park-remove", "pending");
      break;
    }
    case "park-remove":
      if (raced) refuseAbort("park-abort");
      advance("parked", null, { ...parked!, localRemoval: "complete" }, false, null);
      updateOperation(db, row.request, report.phase, "complete");
      break;
    case "park-abort": {
      const details = report.uploadDisposition === "tombstoned" ? leak(db, row, operation, true) : {};
      advance("stopped", report.phase, null, true);
      updateOperation(db, row.request, coldOperation(db, row.request)!.phase, "aborted");
      updateOperation(db, operation, report.phase, "complete", null, details);
      break;
    }
    case "restore-publish":
      if (raced) refuseAbort("restore-abort");
      advance("stopped", "restore-delete", parked, false, null);
      updateOperation(db, row.request, "restore-delete", "pending");
      break;
    case "restore-abort":
      advance("parked", report.phase, parked, true);
      updateOperation(db, row.request, "restore-publish", "aborted");
      updateOperation(db, operation, report.phase, "complete");
      break;
    case "restore-delete":
      if (row.abandon) {
        const details = report.archiveTombstoned ? leak(db, row, row.abandon, false, "store")
          : { possibleObjectPrefix: null, storeId: row.store, archiveId: row.archive };
        updateOperation(db, row.abandon, "abandon", "complete", null,
          { ...details, loss: "store", hostReceipt: true, possibleLocalStorage: false });
      }
      advance("stopped", report.phase, null, true);
      updateOperation(db, row.request, report.phase, "complete");
      break;
    case "parked-delete":
      recordPermanentDeletion(db, row.request, row.machine, now);
      advance("retired", report.phase, null, true);
      updateOperation(db, operation, report.phase, "complete");
      break;
  }
  return true;

  function refuseAbort(phase: "park-abort" | "restore-abort"): void {
    updateOperation(db, operation, phase, "refused", coldStorageErrors.abortTooLate.code);
  }
  function saveProof(): void {
    db.prepare("INSERT INTO cold_receipts VALUES (?,?,?,?)").run(report.requestId, report.phase, report.state, proof);
  }
  function advance(state: ColdMachineRow["state"], phase: ColdWorkPhase | null, pin: ColdParkedRecord | null,
    release = false, abort = row!.abort): void {
    db.prepare("UPDATE cold_machines SET state=?,phase=?,parked=?,awaiting_release=?,issued=0,abort=? WHERE machine=?")
      .run(state, phase, pin ? JSON.stringify(pin) : null, Number(release), abort, report.machineId);
  }
}

/** A rejected item can identify current work without establishing any of its claimed effects. */
export function blockRejectedColdReport(db: DatabaseSync, host: string, raw: unknown): void {
  if (!raw || typeof raw !== "object" || !("machineId" in raw) || typeof raw.machineId !== "string") return;
  const report = raw as Record<string, unknown>, row = coldMachine(db, raw.machineId);
  if (!row?.phase || row.awaiting_release || row.host !== host ||
      report.requestId !== row.request || report.generation !== row.generation || report.phase !== row.phase) return;
  updateOperation(db, row.abort ?? row.request, row.phase, "blocked", coldStorageErrors.uncertain.code);
}
