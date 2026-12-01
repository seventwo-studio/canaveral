import { requireNotCold } from "./cold-ledger.ts";
import { timingSafeEqual } from "node:crypto";
import type { DatabaseSync } from "node:sqlite";
import { CapacityLedger } from "../capacity.ts";
import { identifier } from "../consumers.ts";
import { object, ServiceError } from "../errors.ts";
import { hostAdmissionClosed, requireHostAdmission } from "./maintenance.ts";
import type { SqliteStore } from "../sqlite.ts";
import { owns, requireAdmin, requireScope } from "./contracts.ts";
import type { ControlModule, ControlOptions, ControlRequest } from "./contracts.ts";
import { legacyDigest, supportedStoredHostOffer } from "../protocol/templates.ts";
import { resources, same, fields, text, bytes, specification, catalogue, registryEntry, validateEntrySource, validateImage } from "../protocol/images.ts";
import type { Json } from "../protocol/images.ts";

const GiB = 1_073_741_824;

interface TaskRow { id: string; host: string; machine: string | null; request: string; state: string; result: string | null; created: number; updated: number; reserved_disk: number }
function taskView(row: TaskRow): Json {
  const r = object(JSON.parse(row.request));
  return { id: row.id, hostId: row.host, machineId: row.machine, state: row.state, kind: r.kind, name: r.name ?? object(r.metadata ?? {}).name ?? "Image", updatedAt: row.updated, result: row.result ? JSON.parse(row.result) : null };
}
function taskRow(db: DatabaseSync, id: unknown): TaskRow | undefined { return db.prepare("SELECT * FROM image_tasks WHERE id=?").get(identifier(id)) as unknown as TaskRow | undefined; }
function inTransaction(db: DatabaseSync): void { if (!db.isTransaction) throw new TypeError("Image helpers require the host transaction."); }
function registerImage(db: DatabaseSync, host: string, value: unknown): void {
  const v = validateImage(value), old = db.prepare("SELECT * FROM images WHERE id=?").get(v.id);
  if (old && (old.host !== host || !same(JSON.parse(String(old.metadata)), v))) throw new ServiceError("Image identity already has another owner or immutable artifact.");
  if (!old) db.prepare("INSERT INTO images VALUES (?,?,?)").run(v.id, host, JSON.stringify(v));
}
function validateImportResult(row: TaskRow, result: Json): void {
  const r = object(JSON.parse(row.request)), metadata = object(r.metadata);
  if (result.id !== row.id || result.bytes !== r.bytes || result.kind !== "base" || Object.entries(metadata).some(([k, v]) => !same(result[k], v))) throw new ServiceError("Imported artifact or metadata differs from its reservation.");
  if (r.kind === "registry") {
    const source = object(r.source);
    if (source.sha256 && result.sha256 !== source.sha256) throw new ServiceError("Registry checksum differs from the pinned publisher identity.");
    if (!same(result.registry, { id: r.registryId, version: source.version, url: source.url, publisherSha256: source.sha256 })) throw new ServiceError("Registry provenance differs from the resolved task.");
  }
}
/** Call inside the authenticated heartbeat transaction; no helper authenticates a raw report. */
export function reportImageTasks(db: DatabaseSync, hostId: string, value: unknown, now: number): void {
  inTransaction(db); const reports = object(value);
  if (Object.keys(reports).length > 1) throw new ServiceError("Report at most one image task per heartbeat.", 400);
  for (const [id, value] of Object.entries(reports)) {
    const row = taskRow(db, id), report = object(value);
    if (!row || row.host !== hostId) throw new ServiceError("Cannot report another host image task.", 403);
    if (!["running", "succeeded", "failed", "unknown"].includes(String(report.state))) throw new ServiceError("Invalid image build report.", 400);
    if (["succeeded", "failed", "unknown"].includes(row.state)) continue;
    const result = object(report.result ?? {});
    if (Buffer.byteLength(JSON.stringify(result)) > 20_000) throw new ServiceError("Image build metadata is too large.", 400);
    if (report.state === "succeeded") {
      if (result.id !== row.id || (result.sourceMachineId ?? null) !== row.machine) throw new ServiceError("Capture provenance does not match its task.");
      const request = object(JSON.parse(row.request));
      if (["import", "registry"].includes(String(request.kind))) validateImportResult(row, result);
      else if (result.kind !== "derived" || result.name !== request.name) throw new ServiceError("Capture must publish its requested derived image.");
      if (bytes(result.bytes) > row.reserved_disk * GiB) throw new ServiceError("Image exceeds its storage reservation.");
      registerImage(db, hostId, result);
    }
    db.prepare("UPDATE image_tasks SET state=?,result=?,updated=? WHERE id=?").run(String(report.state), JSON.stringify(result), now, row.id);
  }
}
export function assignedImageTasks(db: DatabaseSync, hostId: string, machineAssignment?: (row: Json) => unknown): Json[] {
  inTransaction(db);
  return (db.prepare("SELECT * FROM image_tasks WHERE host=? AND state IN ('queued','running') ORDER BY rowid LIMIT 8").all(hostId) as unknown as TaskRow[]).map(row => {
    const request = object(JSON.parse(row.request));
    if (request.kind !== "capture") return { id: row.id, ...request };
    const machine = db.prepare("SELECT * FROM machines WHERE id=? AND host=?").get(row.machine, hostId);
    if (!machine || !machineAssignment) throw new ServiceError("Capture assignment requires the host machine serializer.", 503);
    return { id: row.id, ...request, machine: machineAssignment(machine) };
  });
}
export function acknowledgedImages(db: DatabaseSync, hostId: string): Record<string, string> {
  inTransaction(db);
  return Object.fromEntries(db.prepare("SELECT id,metadata FROM images WHERE host=?").all(hostId).map(row => [String(row.id), String(object(JSON.parse(String(row.metadata))).sha256)]));
}
export function validateCatalogueOffer(db: DatabaseSync, hostId: string, proposed: unknown): void {
  inTransaction(db); const offer = object(proposed);
  if (!Array.isArray(offer.templates)) throw new ServiceError("Invalid host catalogue.", 400);
  for (const value of offer.templates) {
    const definition = object(value); if (definition.catalogueImageId == null) continue;
    const row = db.prepare("SELECT * FROM images WHERE id=? AND host=?").get(identifier(definition.catalogueImageId), hostId);
    if (!row) throw new ServiceError("Catalogue artifact has not been registered to this host.");
    const v = object(JSON.parse(String(row.metadata)));
    if (definition.artifactSha256 !== v.sha256 || ["id", "name", "os", "arch", "mode", "mediaType", "minimum"].some(k => !same(v[k], definition[k]))) throw new ServiceError("Offered image differs from its registered artifact.");
  }
}
export function assertNoPendingCapture(db: DatabaseSync, machineId: string): void {
  inTransaction(db);
  if (db.prepare("SELECT 1 FROM image_tasks WHERE machine=? AND state IN ('queued','running','unknown')").get(machineId)) throw new ServiceError("Resolve the pending image capture before restarting this machine.");
}

export class ImagesController {
  readonly ledger: CapacityLedger;
  constructor(readonly store: SqliteStore, readonly leaseSeconds = 30) {
    store.transaction(db => db.exec("CREATE TABLE IF NOT EXISTS images (id TEXT PRIMARY KEY, host TEXT NOT NULL, metadata TEXT NOT NULL); CREATE TABLE IF NOT EXISTS image_tasks (id TEXT PRIMARY KEY, host TEXT NOT NULL, machine TEXT, request TEXT NOT NULL, state TEXT NOT NULL, result TEXT, created REAL NOT NULL, updated REAL NOT NULL, reserved_disk INTEGER NOT NULL)"));
    this.ledger = new CapacityLedger(store);
  }
  private online(db: DatabaseSync, hostId: string): Json {
    const host = db.prepare("SELECT * FROM hosts WHERE id=? AND id NOT IN (SELECT id FROM retired_runners)").get(hostId);
    if (!host || !supportedStoredHostOffer(host.offer) || this.store.clock() - Number(host.seen) >= this.leaseSeconds) throw new ServiceError("Image host must be online.");
    return host;
  }
  reserveImageImport(hostId: string, value: unknown, size: number): Json {
    return this.admitImageImport(hostId, value, size).task;
  }
  admitImageImport(hostId: string, value: unknown, size: number): { task: Json; replayOnly: boolean; created: boolean } {
    hostId = identifier(hostId); const metadata = specification(value), request = { kind: "import", metadata, bytes: bytes(size) };
    return this.store.transaction(db => {
      const old = taskRow(db, metadata.id);
      if (old) {
        if (old.host !== hostId || !same(JSON.parse(old.request), request)) throw new ServiceError("Image task ID belongs to another specification.");
        if (old.state === "failed") throw new ServiceError("This import failed. Create a new import ID after inspecting its result.");
        return { task: taskView(old), replayOnly: old.state !== "running" && hostAdmissionClosed(db, hostId).closed, created: false };
      }
      requireHostAdmission(db, hostId);
      this.online(db, hostId); const disk = Math.ceil(size / GiB);
      if (disk > this.ledger.remaining(db, hostId).diskGiB) throw new ServiceError("Image exceeds available host storage.");
      db.prepare("INSERT INTO image_tasks VALUES (?,?,NULL,?,'running',NULL,?,?,?)").run(metadata.id, hostId, JSON.stringify(request), this.store.clock(), this.store.clock(), disk);
      return { task: taskView(taskRow(db, metadata.id)!), replayOnly: false, created: true };
    });
  }
  finishImageImport(taskId: string, hostId: string, result?: unknown, failed = false): Json {
    return this.store.transaction(db => {
      const row = taskRow(db, taskId);
      if (!row || row.host !== hostId || object(JSON.parse(row.request)).kind !== "import") throw new ServiceError("Image import ownership mismatch.", 403);
      if (["succeeded", "failed", "unknown"].includes(row.state)) return taskView(row);
      reportImageTasks(db, hostId, { [row.id]: { state: failed ? "failed" : "succeeded", result: result ?? {} } }, this.store.clock());
      return taskView(taskRow(db, taskId)!);
    });
  }
  createCapture(value: unknown, request?: ControlRequest, adminOnly = false): Json {
    const v = object(value); fields(v, ["id", "machineId", "name"]);
    const id = identifier(v.id), machineId = identifier(v.machineId), intent = { kind: "capture", machineId, name: text(v.name, "image name") };
    return this.store.transaction(db => {
      const principal = request ? (adminOnly ? requireAdmin(request) : requireScope(request, "write")) : undefined;
      const old = taskRow(db, id);
      // Check the old receipt's owner before checking a replacement target.
      for (const mid of new Set([old?.machine, machineId])) {
        if (!mid) continue;
        const owner = db.prepare("SELECT owner FROM machines WHERE id=?").get(mid);
        if (!owner || (principal && !owns(principal, owner.owner))) throw new ServiceError("Unknown machine.", 404);
      }
      if (old) { if (!same(JSON.parse(old.request), intent)) throw new ServiceError("Capture ID belongs to another specification."); return taskView(old); }
      requireNotCold(db, machineId);
      const machine = db.prepare("SELECT * FROM machines WHERE id=?").get(machineId)!;
      requireHostAdmission(db, String(machine.host));
      this.online(db, String(machine.host));
      if (db.prepare("SELECT 1 FROM machine_deletions WHERE machine=?").get(machineId)) throw new ServiceError("A source with a deletion intent cannot be captured.");
      if (db.prepare("SELECT 1 FROM machine_power_offs WHERE machine=? AND state!='succeeded'").get(machineId)) throw new ServiceError("Resolve the source power-off intent before capture.");
      if (machine.desired !== "stopped" || machine.observed !== "stopped") throw new ServiceError("Stop the machine and wait for its online host to confirm shutdown before capture.");
      const template = object(JSON.parse(String(machine.template))), effective = object(JSON.parse(String(machine.request)));
      if (["android", "ios"].includes(String(template.os))) throw new ServiceError("Simulator image capture is unsupported.");
      if (template.guestAccess && !machine.prepared_at) throw new ServiceError("Finish guest-access preparation before capture.");
      assertNoPendingCapture(db, machineId);
      const disk = resources(effective.resources).diskGiB + 1;
      if (disk > this.ledger.remaining(db, String(machine.host)).diskGiB) throw new ServiceError("Capture exceeds available host storage.");
      db.prepare("INSERT INTO image_tasks VALUES (?,?,?,?,'queued',NULL,?,?,?)").run(id, String(machine.host), machineId, JSON.stringify(intent), this.store.clock(), this.store.clock(), disk);
      return taskView(taskRow(db, id)!);
    });
  }
  createRegistryImport(value: unknown, request?: ControlRequest): Json {
    const v = object(value); fields(v, ["id", "registryId", "hostId", "name", "guestAccess"], ["id", "registryId", "hostId"]);
    const id = identifier(v.id), hostId = identifier(v.hostId), entry = registryEntry(v.registryId);
    if (!entry.resolver) throw new ServiceError(entry.note);
    if (v.guestAccess !== undefined && typeof v.guestAccess !== "boolean") throw new ServiceError("Invalid guest access option.", 400);
    const metadata = specification({ id, name: v.name ?? entry.name, os: entry.os, arch: entry.arch, mode: entry.mode, mediaType: entry.mediaType, format: entry.format, minimum: entry.minimum, ...(v.guestAccess === undefined ? {} : { guestAccess: v.guestAccess }) });
    const intent = { kind: "registry", registryId: entry.id, metadata };
    return this.store.transaction(db => {
      if (request) requireAdmin(request);
      const old = taskRow(db, id);
      if (old) {
        const previous = object(JSON.parse(old.request)); delete previous.source; delete previous.bytes;
        if (old.host !== hostId || !same(previous, intent)) throw new ServiceError("Image task ID belongs to another request.");
        return taskView(old);
      }
      requireHostAdmission(db, hostId);
      const offer = object(JSON.parse(String(this.online(db, hostId).offer)));
      if (entry.os === "macos" && !["macos", "apple"].includes(String(offer.provider))) throw new ServiceError("macOS restore images require a Mac host.");
      db.prepare("INSERT INTO image_tasks VALUES (?,?,NULL,?,'queued',NULL,?,?,0)").run(id, hostId, JSON.stringify(intent), this.store.clock(), this.store.clock());
      return taskView(taskRow(db, id)!);
    });
  }
  resolveRegistryImport(hostId: string, credential: string, id: string, value: unknown): Json {
    hostId = identifier(hostId);
    return this.store.transaction(db => {
      const host = db.prepare("SELECT credential,offer FROM hosts WHERE id=? AND id NOT IN (SELECT id FROM retired_runners)").get(hostId);
      // Python stores SHA256(json.dumps(token)), including the JSON string quotes.
      const expected = host ? String(host.credential) : "", digest = legacyDigest(credential);
      if (!expected || expected.length !== digest.length || !timingSafeEqual(Buffer.from(expected), Buffer.from(digest))) throw new ServiceError("Host credential rejected.", 401);
      if (!supportedStoredHostOffer(host?.offer)) throw new ServiceError("Image host must be online.");
      const row = taskRow(db, id);
      if (!row || row.host !== hostId) throw new ServiceError("Unknown owned image task.", 404);
      const request = object(JSON.parse(row.request));
      if (request.kind !== "registry" || !["queued", "running"].includes(row.state)) throw new ServiceError("Registry task is not awaiting a source.");
      const source = validateEntrySource(registryEntry(request.registryId), value);
      if (request.source) { if (!same(request.source, source)) throw new ServiceError("Registry source was already pinned to another artifact."); }
      else {
        const cost = Math.ceil(source.bytes / GiB);
        if (cost > this.ledger.remaining(db, hostId).diskGiB) throw new ServiceError("Registry image exceeds available host storage.");
        request.source = source; request.bytes = source.bytes;
        db.prepare("UPDATE image_tasks SET request=?,reserved_disk=?,state='running',updated=? WHERE id=?").run(JSON.stringify(request), cost, this.store.clock(), row.id);
      }
      return { id: row.id, ...request };
    });
  }
}

export function createModule(store: SqliteStore, _options: ControlOptions): ControlModule {
  const controller = new ImagesController(store);
  return { handle(req) {
    const parts = req.parts[0] === "v1" ? req.parts.slice(1) : req.parts;
    if (req.method === "POST" && parts.length === 5 && parts[0] === "hosts" && parts[2] === "image-tasks" && parts[4] === "resolve") return { body: controller.resolveRegistryImport(parts[1]!, req.token, parts[3]!, req.body) };
    if (req.method === "POST" && parts.join("/") === "images/captures") {
      requireAdmin(req); return { body: controller.createCapture(req.body, req, true) };
    }
    if (req.method === "POST" && parts.join("/") === "image-registry/imports") {
      requireAdmin(req); return { body: controller.createRegistryImport(req.body, req) };
    }
    if (req.method !== "GET" || !((parts.length === 1 && ["images", "image-library", "image-tasks", "image-registry"].includes(parts[0]!)) || (parts.length === 2 && parts[0] === "image-tasks"))) return undefined;
    return store.transaction(db => {
      if (parts[0] === "image-library") {
        requireScope(req, "read");
        return { body: { images: db.prepare("SELECT * FROM images ORDER BY rowid DESC").all().map(row => ({ hostId: String(row.host), ...validateImage(JSON.parse(String(row.metadata))) })).filter(image => image.kind === "base") } };
      }
      requireAdmin(req);
      if (parts[0] === "image-registry") return { body: { entries: catalogue() } };
      if (parts[0] === "images") return { body: { images: db.prepare("SELECT * FROM images ORDER BY rowid DESC").all().map(row => ({ hostId: row.host, ...validateImage(JSON.parse(String(row.metadata))) })) } };
      if (parts.length === 1) return { body: { tasks: (db.prepare("SELECT * FROM image_tasks ORDER BY rowid DESC LIMIT 100").all() as unknown as TaskRow[]).map(taskView) } };
      const row = taskRow(db, parts[1]); if (!row) throw new ServiceError("Unknown image task.", 404);
      return { body: taskView(row) };
    });
  } };
}
