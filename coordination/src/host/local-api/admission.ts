import { DatabaseSync, type SQLOutputValue } from "node:sqlite";
import { randomUUID } from "node:crypto";
import { closeSync, constants, lstatSync, openSync } from "node:fs";
import { join } from "node:path";
import { isDeepStrictEqual } from "node:util";
import { ServiceError } from "../../errors.ts";
import { emptyResources, resourceKeys, type ResourceVector } from "../../protocol/local-api-resources.ts";
import { resources } from "../../protocol/templates.ts";
import { jsonBytes, uuid } from "../../protocol/transfers.ts";
import { MAX_RESULT } from "../../protocol/device-operations.ts";
import type { OperationIntent, OperationReceipt } from "../../protocol/capabilities/receipts.ts";
import { noLinks, present, syncDirectory, type RecordValue } from "../../runtime-process.ts";
import { trustedPrivateDirectory } from "./private-path.ts";

type LocalState = "pending" | "starting" | "stopping" | "running" | "stopped" | "unknown" | "deleted";
export interface LocalMachine {
  id: string;
  publicId: string;
  owner: string;
  intent: RecordValue;
  machine: RecordValue;
  observed: LocalState;
}

const conflict = () => new ServiceError("Machine ID belongs to another intent or origin.", 409);

export class LocalAdmission {
  static path(state: string): string { return join(state, "local-api", "admission.sqlite"); }
  static exists(state: string): boolean { return present(this.path(state)); }
  static heldMachineCount(state: string): number {
    const path = this.path(state);
    if (!present(path)) return 0;
    noLinks(path);
    const db = new DatabaseSync(path, { readOnly: true, timeout: 0 });
    try { return Number(db.prepare("SELECT COUNT(*) AS count FROM admissions WHERE origin='local' AND held=1").get()!.count); }
    finally { db.close(); }
  }
  static listMissing(state: string): string[] {
    const path = this.path(state);
    if (!present(path)) return [];
    noLinks(path);
    const db = new DatabaseSync(path, { readOnly: true, timeout: 0 });
    try {
      if (!db.prepare("SELECT 1 FROM sqlite_schema WHERE name='missing_controller_assignments'").get()) return [];
      return db.prepare(`SELECT id FROM missing_controller_assignments UNION ALL
        SELECT id FROM controller_work WHERE id LIKE 'upload:%' OR id LIKE 'images:%' ORDER BY id`).all().map(row => String(row.id));
    } finally { db.close(); }
  }
  private readonly db: DatabaseSync;

  constructor(state: string, private readonly capacity: ResourceVector) {
    const path = LocalAdmission.path(state);
    const root = join(state, "local-api");
    trustedPrivateDirectory(root);
    noLinks(path);
    if (!present(path)) {
      closeSync(openSync(path, constants.O_WRONLY | constants.O_CREAT | constants.O_EXCL | constants.O_NOFOLLOW, 0o600));
      syncDirectory(root);
    }
    const info = lstatSync(path);
    if (!info.isFile() || info.nlink !== 1 || (process.getuid && (info.uid !== process.getuid() || (info.mode & 0o077)))) {
      throw new ServiceError("The host-local admission database must be a private owned regular file.", 409);
    }
    this.db = new DatabaseSync(path, { timeout: 0 });
    try {
      this.db.exec(`PRAGMA journal_mode=DELETE; PRAGMA synchronous=FULL;
        CREATE TABLE IF NOT EXISTS admissions (
          id TEXT PRIMARY KEY, origin TEXT NOT NULL CHECK(origin IN ('local', 'controller')),
          owner TEXT, intent TEXT, machine TEXT, observed TEXT,
          cpu INTEGER NOT NULL, memoryMiB INTEGER NOT NULL, diskGiB INTEGER NOT NULL,
          held INTEGER NOT NULL CHECK(held IN (0, 1)),
          CHECK((origin = 'local') = (owner IS NOT NULL AND intent IS NOT NULL AND machine IS NOT NULL AND observed IS NOT NULL))
        );
        CREATE TABLE IF NOT EXISTS operations (
          id TEXT PRIMARY KEY, owner TEXT NOT NULL, target TEXT NOT NULL, context TEXT NOT NULL, receipt TEXT NOT NULL
        );
        CREATE TABLE IF NOT EXISTS sessions (
          id TEXT PRIMARY KEY, owner TEXT NOT NULL, target TEXT NOT NULL, family TEXT NOT NULL, intent TEXT NOT NULL, view TEXT NOT NULL
        );
        CREATE TABLE IF NOT EXISTS local_scratch (
          id TEXT PRIMARY KEY, diskGiB INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS controller_work (id TEXT PRIMARY KEY);
        CREATE TABLE IF NOT EXISTS missing_controller_assignments (id TEXT PRIMARY KEY);
        CREATE TABLE IF NOT EXISTS local_transfer_steps (
          id TEXT NOT NULL, step INTEGER NOT NULL, fingerprint TEXT NOT NULL, view TEXT NOT NULL,
          evicted INTEGER NOT NULL DEFAULT 0, PRIMARY KEY(id,step)
        );`);
      // Older local machines keep their public UUID, stored receipts and native ownership.
      this.transaction(() => {
        if (!this.db.prepare("PRAGMA table_info(admissions)").all().some(column => column.name === "public_id")) {
          this.db.exec("ALTER TABLE admissions ADD COLUMN public_id TEXT; UPDATE admissions SET public_id=id WHERE origin='local';");
        }
        this.db.exec("CREATE UNIQUE INDEX IF NOT EXISTS local_public_identity ON admissions(owner,public_id) WHERE origin='local'");
      });
      this.db.prepare("UPDATE operations SET receipt=json_set(receipt,'$.state','unknown','$.result',json(?)) WHERE json_extract(receipt,'$.state')='queued'")
        .run(JSON.stringify({ code: "helper_cancellation_uncertain", detail: "Host restarted before the operation outcome was recorded." }));
      this.db.exec(`UPDATE sessions SET view=json_set(view,'$.state','unknown','$.error','controller_restarted')
        WHERE family='files/transfers' AND json_extract(view,'$.state') IN ('created','writing','reading');
        UPDATE local_transfer_steps SET view=json_set(view,'$.state','unknown','$.receipt',json('{"state":"unknown","code":"controller_restarted"}'))
        WHERE json_extract(view,'$.state')='queued';`);
    } catch (error) { this.db.close(); throw error; }
  }

  close(): void { this.db.close(); }

  private transaction<T>(work: () => T): T {
    this.db.exec("BEGIN IMMEDIATE");
    try {
      const result = work();
      this.db.exec("COMMIT");
      return result;
    } catch (error) { this.db.exec("ROLLBACK"); throw error; }
  }

  private row(id: string) { return this.db.prepare("SELECT * FROM admissions WHERE id=?").get(id); }

  controllerOwns(id: string): boolean {
    const row = this.row(id);
    return row?.origin === "controller" && row.held === 1;
  }

  localOwns(id: string): boolean { return this.row(id)?.origin === "local"; }

  retiredLocal(id: string): LocalMachine | undefined {
    const row = this.row(id);
    return row?.origin === "local" && row.held === 0 && row.observed === "deleted" ? this.local(row) : undefined;
  }

  private local(row: Record<string, SQLOutputValue>): LocalMachine {
    return { id: String(row.id), publicId: String(row.public_id), owner: String(row.owner), intent: JSON.parse(String(row.intent)) as RecordValue,
      machine: JSON.parse(String(row.machine)) as RecordValue, observed: row.observed as LocalState };
  }

  private sum(origin?: "local" | "controller"): ResourceVector {
    const totals = this.db.prepare(`SELECT COALESCE(SUM(cpu), 0) AS cpu, COALESCE(SUM(memoryMiB), 0) AS memoryMiB,
      COALESCE(SUM(diskGiB), 0) AS diskGiB FROM admissions WHERE held=1 AND (? IS NULL OR origin=?)`).get(origin ?? null, origin ?? null)!;
    const result = emptyResources();
    for (const key of resourceKeys) result[key] = Number(totals[key]);
    if (origin !== "controller") {
      result.diskGiB += Number(this.db.prepare("SELECT COALESCE(SUM(diskGiB),0) AS reserved FROM local_scratch").get()!.reserved);
    }
    return result;
  }

  localReservation(): ResourceVector { return this.sum("local"); }
  busy(): boolean {
    return !!this.db.prepare("SELECT 1 FROM admissions WHERE origin='local' AND held=1 UNION ALL SELECT 1 FROM local_scratch LIMIT 1").get();
  }

  /** Legacy jobs lack one common capacity vector. Keep them exclusive with local reservations. */
  holdControllerWork(id: string, newOnly = false): boolean {
    return this.transaction(() => {
      if (this.busy()) return false;
      const { changes } = this.db.prepare("INSERT OR IGNORE INTO controller_work VALUES (?)").run(id);
      return !newOnly || changes === 1;
    });
  }

  releaseControllerWork(id: string): void {
    this.db.prepare("DELETE FROM controller_work WHERE id=?").run(id);
  }

  hasControllerWork(id: string): boolean {
    return this.db.prepare("SELECT 1 FROM controller_work WHERE id=?").get(id) !== undefined;
  }

  missingControllerIds(): string[] {
    return this.db.prepare("SELECT id FROM missing_controller_assignments ORDER BY id").all().map(row => String(row.id));
  }

  releaseMissingController(id: string): boolean {
    return this.transaction(() => {
      const released = this.db.prepare(`UPDATE admissions SET held=0 WHERE id=? AND origin='controller' AND held=1
        AND EXISTS(SELECT 1 FROM missing_controller_assignments WHERE id=?)`).run(id, id).changes === 1;
      if (released) this.db.prepare("DELETE FROM missing_controller_assignments WHERE id=?").run(id);
      return released;
    });
  }

  hasScratch(target: string, owner: string): boolean {
    return !!this.db.prepare("SELECT 1 FROM local_scratch JOIN sessions USING(id) WHERE target=? AND owner=? LIMIT 1").get(target, owner);
  }

  hasOpenTransfer(target: string, owner: string): boolean {
    return !!this.db.prepare(`SELECT 1 FROM sessions WHERE target=? AND owner=? AND family='files/transfers'
      AND json_extract(view,'$.state') IN ('created','writing','reading','unknown') LIMIT 1`).get(target, owner);
  }

  hasUncertainInstall(target: string, id: string, owner: string): boolean {
    return !!this.db.prepare(`SELECT 1 FROM operations WHERE target=? AND owner=? AND json_extract(context,'$.capability')='apps'
      AND json_extract(context,'$.operation')='install' AND lower(json_extract(context,'$.body.artifact'))=?
      AND json_extract(receipt,'$.state') IN ('queued','unknown','failed') LIMIT 1`).get(target, owner, id);
  }

  hasUncertainOperation(owner: string, intent: OperationIntent): boolean {
    const body = { ...(intent.body as RecordValue) };
    delete body.id;
    return this.db.prepare(`SELECT context FROM operations WHERE target=? AND owner=?
      AND json_extract(context,'$.capability')=? AND json_extract(context,'$.operation')=?
      AND json_extract(receipt,'$.state')='unknown'`).all(intent.target, owner, intent.capability, intent.operation).some(row => {
      const previous = JSON.parse(String(row.context)) as OperationIntent;
      const priorBody = { ...(previous.body as RecordValue) };
      delete priorBody.id;
      return isDeepStrictEqual(priorBody, body);
    });
  }

  private fits(size: ResourceVector, current: ResourceVector = emptyResources()): boolean {
    const used = this.sum();
    return resourceKeys.every(key => used[key] - current[key] + size[key] <= this.capacity[key]);
  }

  /** Seed the known controller origins before exposing the local API after an upgrade. */
  recoverController(machines: Iterable<RecordValue>): void {
    this.transaction(() => {
      for (const machine of machines) {
        const id = uuid(machine.id), previous = this.row(id), size = resources(machine.resources);
        if (previous?.origin === "local") throw conflict();
        if (!previous) this.insertController(id, machine, size);
      }
    });
  }

  private insertController(id: string, machine: RecordValue, size: ResourceVector): void {
    this.db.prepare("INSERT INTO admissions(id,origin,owner,cpu,memoryMiB,diskGiB,held) VALUES (?,'controller',?,?,?,?,1)")
      .run(id, typeof machine.ownerId === "string" ? machine.ownerId : null, size.cpu, size.memoryMiB, size.diskGiB);
  }

  /** Controller acknowledgement proves the previous cleanup report was accepted. */
  admitController<T extends RecordValue>(machines: T[], retired: ReadonlySet<string>): { accepted: T[]; refused: T[] } {
    return this.transaction(() => {
      for (const id of retired) this.db.prepare("UPDATE admissions SET held=0 WHERE id=? AND origin='controller'").run(id);
      this.db.exec(`DELETE FROM missing_controller_assignments;
        INSERT INTO missing_controller_assignments SELECT id FROM admissions WHERE origin='controller' AND held=1;`);
      const accepted: T[] = [], refused: T[] = [];
      for (const machine of machines) {
        const id = uuid(machine.id), row = this.row(id), size = resources(machine.resources);
        this.db.prepare("DELETE FROM missing_controller_assignments WHERE id=?").run(id);
        const current = row?.origin === "controller" && row.held === 1 ?
          { cpu: Number(row.cpu), memoryMiB: Number(row.memoryMiB), diskGiB: Number(row.diskGiB) } : emptyResources();
        // Never shrink an old reservation without a cleanup receipt.
        const held = { cpu: Math.max(size.cpu, current.cpu), memoryMiB: Math.max(size.memoryMiB, current.memoryMiB),
          diskGiB: Math.max(size.diskGiB, current.diskGiB) };
        if (row?.origin === "local" || (!isDeepStrictEqual(held, current) && !this.fits(held, current))) {
          refused.push(machine);
          continue;
        }
        if (!row) this.insertController(id, machine, held);
        else this.db.prepare("UPDATE admissions SET owner=?,cpu=?,memoryMiB=?,diskGiB=?,held=1 WHERE id=?")
          .run(typeof machine.ownerId === "string" ? machine.ownerId : null, held.cpu, held.memoryMiB, held.diskGiB, id);
        accepted.push(machine);
      }
      return { accepted, refused };
    });
  }

  private publicRow(publicId: string, owner: string) {
    return this.db.prepare("SELECT * FROM admissions WHERE origin='local' AND owner=? AND public_id=?").get(owner, publicId);
  }

  create(publicId: string, owner: string, intent: RecordValue, prepare: (nativeId: string) => RecordValue, authorized: () => void): { entry: LocalMachine; created: boolean } {
    publicId = uuid(publicId);
    return this.transaction(() => {
      authorized();
      const row = this.publicRow(publicId, owner);
      if (row) {
        const entry = this.local(row);
        if (!isDeepStrictEqual(entry.intent, intent)) throw conflict();
        return { entry, created: false };
      }
      if (this.db.prepare("SELECT 1 FROM controller_work LIMIT 1").get()) {
        throw new ServiceError("Controller work holds shared host capacity.", 409);
      }
      let id = randomUUID();
      while (this.row(id)) id = randomUUID();
      const machine: RecordValue = { ...prepare(id), id };
      const size = resources(machine.resources);
      if (!this.fits(size)) throw new ServiceError("Host has insufficient unreserved capacity.", 409);
      this.db.prepare(`INSERT INTO admissions(id,origin,owner,intent,machine,observed,cpu,memoryMiB,diskGiB,held,public_id)
        VALUES (?,'local',?,?,?,'pending',?,?,?,1,?)`).run(id, owner, JSON.stringify(intent), JSON.stringify(machine), size.cpu, size.memoryMiB, size.diskGiB, publicId);
      return { entry: { id, publicId, owner, intent, machine, observed: "pending" }, created: true };
    });
  }

  read(id: string, owner: string): LocalMachine | undefined {
    const row = this.publicRow(id, owner);
    return row?.held === 1 ? this.local(row) : undefined;
  }

  list(owner?: string): LocalMachine[] {
    return this.db.prepare("SELECT * FROM admissions WHERE origin='local' AND held=1 AND (? IS NULL OR owner=?) ORDER BY id")
      .all(owner ?? null, owner ?? null).map(row => this.local(row));
  }

  localIds(): string[] {
    return this.db.prepare("SELECT id FROM admissions WHERE origin='local' AND held=1").all().map(row => String(row.id));
  }

  operation(id: string, owner: string, target: string): OperationReceipt | undefined {
    const row = this.db.prepare("SELECT receipt FROM operations WHERE id=? AND owner=? AND target=?").get(id, owner, target);
    return row && JSON.parse(String(row.receipt)) as OperationReceipt;
  }

  admitOperation(owner: string, intent: OperationIntent): { created: boolean; receipt: OperationReceipt } {
    return this.transaction(() => {
      const row = this.db.prepare("SELECT * FROM operations WHERE id=?").get(intent.id);
      if (row) {
        if (row.owner !== owner || row.target !== intent.target) throw new ServiceError("Unknown host-local operation.", 404);
        if (!isDeepStrictEqual(JSON.parse(String(row.context)), intent)) throw conflict();
        return { created: false, receipt: JSON.parse(String(row.receipt)) as OperationReceipt };
      }
      const receipt: OperationReceipt = { id: intent.id, target: intent.target, capability: intent.capability,
        operation: intent.operation, state: "queued", updatedAt: new Date().toISOString() };
      this.db.prepare("INSERT INTO operations VALUES (?,?,?,?,?)").run(intent.id, owner, intent.target, JSON.stringify(intent), JSON.stringify(receipt));
      return { created: true, receipt };
    });
  }

  settleOperation(receipt: OperationReceipt, state: "succeeded" | "failed" | "unknown", result: unknown): OperationReceipt {
    const body = JSON.parse(jsonBytes(result ?? {}, MAX_RESULT).toString()) as unknown;
    const updated = { ...receipt, state, result: body, updatedAt: new Date().toISOString() };
    this.db.prepare("UPDATE operations SET receipt=? WHERE id=? AND target=?").run(JSON.stringify(updated), receipt.id, receipt.target);
    return updated;
  }

  session(id: string, target: string, owner: string, family: string): { intent: unknown; view: RecordValue } | undefined {
    const row = this.db.prepare("SELECT * FROM sessions WHERE id=?").get(id);
    if (!row) return undefined;
    if (row.owner !== owner || row.target !== target) throw new ServiceError("Unknown host-local session.", 404);
    if (row.family !== family) throw conflict();
    return { intent: JSON.parse(String(row.intent)) as unknown, view: JSON.parse(String(row.view)) as RecordValue };
  }

  saveSession(id: string, target: string, owner: string, family: string, intent: unknown, view: unknown): void {
    this.db.prepare("INSERT INTO sessions VALUES (?,?,?,?,?,?)").run(id, owner, target, family, JSON.stringify(intent), JSON.stringify(view));
  }

  finishSession(id: string, view: unknown): void {
    this.db.prepare("UPDATE sessions SET view=? WHERE id=?").run(JSON.stringify(view), id);
  }

  transferStep(id: string, step: number): { fingerprint: string; view: RecordValue } | undefined {
    const stored = this.db.prepare("SELECT fingerprint,view,evicted FROM local_transfer_steps WHERE id=? AND step=?").get(id, step);
    if (stored?.evicted === 1) throw new ServiceError("The previous read chunk was evicted.", 410, { code: "chunk_evicted" });
    return stored && { fingerprint: String(stored.fingerprint), view: JSON.parse(String(stored.view)) as RecordValue };
  }

  admitTransferStep(id: string, step: number, fingerprint: string, view: RecordValue): void {
    this.transaction(() => {
      const last = Number(this.db.prepare("SELECT COALESCE(MAX(step),0) AS step FROM local_transfer_steps WHERE id=?").get(id)!.step);
      if (step !== last + 1) throw new ServiceError("Invalid transfer step cursor.", 400, { code: "invalid_cursor" });
      this.db.prepare(`UPDATE local_transfer_steps SET evicted=1,view=json_remove(view,'$.receipt.data')
        WHERE id=? AND json_type(view,'$.receipt.data')='text'`).run(id);
      this.db.prepare("INSERT INTO local_transfer_steps(id,step,fingerprint,view) VALUES (?,?,?,?)")
        .run(id, step, fingerprint, JSON.stringify(view));
    });
  }

  finishTransferStep(id: string, step: number, view: RecordValue, transfer: unknown): void {
    this.transaction(() => {
      this.db.prepare("UPDATE local_transfer_steps SET view=? WHERE id=? AND step=?").run(JSON.stringify(view), id, step);
      this.finishSession(id, transfer);
    });
  }

  admitArtifact(id: string, target: string, owner: string, intent: unknown, view: unknown, diskGiB: number): void {
    this.transaction(() => {
      if (!this.fits({ ...emptyResources(), diskGiB })) throw new ServiceError("Host has insufficient unreserved artifact capacity.", 409);
      const hostCount = Number(this.db.prepare("SELECT count(*) AS count FROM local_scratch").get()!.count);
      const ownerCount = Number(this.db.prepare(`SELECT count(*) AS count FROM local_scratch JOIN sessions USING(id)
        WHERE owner=?`).get(owner)!.count);
      if (hostCount >= 128 || ownerCount >= 32) {
        throw new ServiceError("Host-local artifact limit reached.", 429);
      }
      this.db.prepare("INSERT INTO local_scratch VALUES (?,?)").run(id, diskGiB);
      this.saveSession(id, target, owner, "apps/artifacts", intent, view);
    });
  }

  finishArtifact(id: string, view: unknown, removed: boolean): void {
    this.transaction(() => {
      this.finishSession(id, view);
      if (removed) this.db.prepare("DELETE FROM local_scratch WHERE id=?").run(id);
    });
  }

  update(entry: LocalMachine): void {
    this.db.prepare("UPDATE admissions SET machine=?, observed=?, held=? WHERE id=? AND owner=? AND origin='local' AND held=1")
      .run(JSON.stringify(entry.machine), entry.observed, entry.observed === "deleted" ? 0 : 1, entry.id, entry.owner);
  }
}
