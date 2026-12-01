import { DatabaseSync, type SQLOutputValue } from "node:sqlite";
import { join } from "node:path";
import { isDeepStrictEqual } from "node:util";
import { ServiceError } from "../../errors.ts";
import { emptyResources, resourceKeys, type ResourceVector } from "../../protocol/local-api-resources.ts";
import { resources } from "../../protocol/templates.ts";
import { uuid } from "../../protocol/transfers.ts";
import { noLinks, present, privateDirectory, type RecordValue } from "../../runtime-process.ts";

type LocalState = "pending" | "running" | "stopped" | "unknown" | "deleted";
export interface LocalMachine {
  id: string;
  owner: string;
  intent: RecordValue;
  machine: RecordValue;
  observed: LocalState;
}

const conflict = () => new ServiceError("Machine ID belongs to another intent or origin.", 409);

export class LocalAdmission {
  static path(state: string): string { return join(state, "local-api", "admission.sqlite"); }
  static exists(state: string): boolean { return present(this.path(state)); }
  private readonly db: DatabaseSync;

  constructor(state: string, private readonly capacity: ResourceVector) {
    const path = LocalAdmission.path(state);
    privateDirectory(join(state, "local-api"));
    noLinks(path);
    this.db = new DatabaseSync(path, { timeout: 0 });
    try {
      this.db.exec(`PRAGMA journal_mode=DELETE; PRAGMA synchronous=FULL;
        CREATE TABLE IF NOT EXISTS admissions (
          id TEXT PRIMARY KEY, origin TEXT NOT NULL CHECK(origin IN ('local', 'controller')),
          owner TEXT, intent TEXT, machine TEXT, observed TEXT,
          cpu INTEGER NOT NULL, memoryMiB INTEGER NOT NULL, diskGiB INTEGER NOT NULL,
          held INTEGER NOT NULL CHECK(held IN (0, 1)),
          CHECK((origin = 'local') = (owner IS NOT NULL AND intent IS NOT NULL AND machine IS NOT NULL AND observed IS NOT NULL))
        );`);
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

  private local(row: Record<string, SQLOutputValue>): LocalMachine {
    return { id: String(row.id), owner: String(row.owner), intent: JSON.parse(String(row.intent)) as RecordValue,
      machine: JSON.parse(String(row.machine)) as RecordValue, observed: row.observed as LocalState };
  }

  private sum(origin?: "local" | "controller"): ResourceVector {
    const totals = this.db.prepare(`SELECT COALESCE(SUM(cpu), 0) AS cpu, COALESCE(SUM(memoryMiB), 0) AS memoryMiB,
      COALESCE(SUM(diskGiB), 0) AS diskGiB FROM admissions WHERE held=1 AND (? IS NULL OR origin=?)`).get(origin ?? null, origin ?? null)!;
    const result = emptyResources();
    for (const key of resourceKeys) result[key] = Number(totals[key]);
    return result;
  }

  localReservation(): ResourceVector { return this.sum("local"); }
  busy(): boolean { return !!this.db.prepare("SELECT 1 FROM admissions WHERE origin='local' AND held=1 LIMIT 1").get(); }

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
        if (!previous) this.insertController(id, size);
      }
    });
  }

  private insertController(id: string, size: ResourceVector): void {
    this.db.prepare("INSERT INTO admissions(id,origin,cpu,memoryMiB,diskGiB,held) VALUES (?,'controller',?,?,?,1)")
      .run(id, size.cpu, size.memoryMiB, size.diskGiB);
  }

  /** Controller acknowledgement proves the previous cleanup report was accepted. */
  admitController<T extends RecordValue>(machines: T[], retired: ReadonlySet<string>): { accepted: T[]; refused: T[] } {
    return this.transaction(() => {
      for (const id of retired) this.db.prepare("UPDATE admissions SET held=0 WHERE id=? AND origin='controller'").run(id);
      const accepted: T[] = [], refused: T[] = [];
      for (const machine of machines) {
        const id = uuid(machine.id), row = this.row(id), size = resources(machine.resources);
        const current = row?.origin === "controller" && row.held === 1 ?
          { cpu: Number(row.cpu), memoryMiB: Number(row.memoryMiB), diskGiB: Number(row.diskGiB) } : emptyResources();
        // Never shrink an old reservation without a cleanup receipt.
        const held = { cpu: Math.max(size.cpu, current.cpu), memoryMiB: Math.max(size.memoryMiB, current.memoryMiB),
          diskGiB: Math.max(size.diskGiB, current.diskGiB) };
        if (row?.origin === "local" || row?.held === 0 || (!isDeepStrictEqual(held, current) && !this.fits(held, current))) {
          refused.push(machine);
          continue;
        }
        if (!row) this.insertController(id, held);
        else this.db.prepare("UPDATE admissions SET cpu=?,memoryMiB=?,diskGiB=? WHERE id=?").run(held.cpu, held.memoryMiB, held.diskGiB, id);
        accepted.push(machine);
      }
      return { accepted, refused };
    });
  }

  create(id: string, owner: string, intent: RecordValue, prepare: () => RecordValue, authorized: () => void): { entry: LocalMachine; created: boolean } {
    uuid(id);
    return this.transaction(() => {
      authorized();
      const row = this.row(id);
      if (row?.origin === "controller") throw conflict();
      if (row) {
        if (row.owner !== owner) throw new ServiceError("Unknown host-local machine.", 404);
        const entry = this.local(row);
        if (!isDeepStrictEqual(entry.intent, intent)) throw conflict();
        return { entry, created: false };
      }
      const machine = prepare();
      const size = resources(machine.resources);
      if (!this.fits(size)) throw new ServiceError("Host has insufficient unreserved capacity.", 409);
      this.db.prepare(`INSERT INTO admissions(id,origin,owner,intent,machine,observed,cpu,memoryMiB,diskGiB,held)
        VALUES (?,'local',?,?,?,'pending',?,?,?,1)`).run(id, owner, JSON.stringify(intent), JSON.stringify(machine), size.cpu, size.memoryMiB, size.diskGiB);
      return { entry: { id, owner, intent, machine, observed: "pending" }, created: true };
    });
  }

  read(id: string, owner: string): LocalMachine | undefined {
    const row = this.row(id);
    return row?.origin === "local" && row.owner === owner && row.held === 1 ? this.local(row) : undefined;
  }

  list(owner?: string): LocalMachine[] {
    return this.db.prepare("SELECT * FROM admissions WHERE origin='local' AND held=1 AND (? IS NULL OR owner=?) ORDER BY id")
      .all(owner ?? null, owner ?? null).map(row => this.local(row));
  }

  update(entry: LocalMachine): void {
    this.db.prepare("UPDATE admissions SET machine=?, observed=?, held=? WHERE id=? AND owner=? AND origin='local' AND held=1")
      .run(JSON.stringify(entry.machine), entry.observed, entry.observed === "deleted" ? 0 : 1, entry.id, entry.owner);
  }
}
