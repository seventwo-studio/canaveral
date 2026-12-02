import type { DatabaseSync } from "node:sqlite";
import { emptyResources, localReservation, type ResourceVector } from "../protocol/local-api-resources.ts";

const name = "host_local_reservations";
export function recordLocalReservation(db: DatabaseSync, host: string, value: unknown): void {
  if (value === undefined) return; // An older runner cannot attest that a previously held reservation ended.
  const size = localReservation(value);
  db.exec(`CREATE TABLE IF NOT EXISTS ${name} (host TEXT PRIMARY KEY, cpu INTEGER NOT NULL, memoryMiB INTEGER NOT NULL, diskGiB INTEGER NOT NULL)`);
  db.prepare("INSERT OR IGNORE INTO physical_reservation_sources VALUES (?,?)")
    .run("host-local-api-v1", `SELECT cpu,memoryMiB,diskGiB FROM ${name} WHERE host=?`);
  db.prepare(`INSERT OR REPLACE INTO ${name} VALUES (?,?,?,?)`).run(host, size.cpu, size.memoryMiB, size.diskGiB);
}

export function readLocalReservation(db: DatabaseSync, host: string): ResourceVector {
  if (!db.prepare("SELECT 1 FROM sqlite_schema WHERE name=? AND type='table'").get(name)) return emptyResources();
  return localReservation(db.prepare(`SELECT cpu,memoryMiB,diskGiB FROM ${name} WHERE host=?`).get(host) ?? emptyResources());
}
