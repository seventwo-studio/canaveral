import type { DatabaseSync } from "node:sqlite";
import type { ColdActionStatus, ColdMachineIdentity, ColdMachineStorage, ColdParkedRecord, ColdWorkPhase } from "../cold-storage/contracts.ts";
import { ServiceError } from "../errors.ts";
import { eventSchema } from "../events.ts";

export interface ColdMachineRow {
  machine: string;
  host: string;
  generation: number;
  state: ColdMachineStorage["state"] | "retired" | null;
  request: string;
  abort: string | null;
  abandon: string | null;
  phase: ColdWorkPhase | null;
  identity: string;
  archive: string;
  store: string;
  parked: string | null;
  issued: number;
  upload_issued: number;
  manifest_sha256: string | null;
  remove_delivered: number;
  publish_issued: number;
  cleanup_delivered: number;
  awaiting_release: number;
}

export type ColdOperationRow = Omit<ColdActionStatus, "machineId"> & {
  machine: string;
  host: string;
  actor_kind: "account" | "admin";
  actor_id: string | null;
  intent: string;
};

export function coldTable(db: DatabaseSync, name: string): boolean {
  return !!db.prepare("SELECT 1 FROM sqlite_master WHERE type='table' AND name=?").get(name);
}

export function initializeColdStorage(db: DatabaseSync): void {
  eventSchema(db);
  db.exec(`
    CREATE TABLE IF NOT EXISTS cold_machines (
      machine TEXT PRIMARY KEY, host TEXT NOT NULL, generation INTEGER NOT NULL,
      state TEXT, request TEXT NOT NULL, abort TEXT, abandon TEXT, phase TEXT, identity TEXT NOT NULL,
      archive TEXT NOT NULL, store TEXT NOT NULL, parked TEXT, manifest_sha256 TEXT,
      issued INTEGER NOT NULL DEFAULT 0, upload_issued INTEGER NOT NULL DEFAULT 0,
      remove_delivered INTEGER NOT NULL DEFAULT 0, publish_issued INTEGER NOT NULL DEFAULT 0, cleanup_delivered INTEGER NOT NULL DEFAULT 0,
      awaiting_release INTEGER NOT NULL DEFAULT 0
    );
    CREATE INDEX IF NOT EXISTS cold_machines_delivery ON cold_machines(host,machine) WHERE phase IS NOT NULL;
    CREATE TABLE IF NOT EXISTS cold_operations (
      id TEXT PRIMARY KEY, machine TEXT NOT NULL, host TEXT NOT NULL, action TEXT NOT NULL,
      phase TEXT NOT NULL, state TEXT NOT NULL, code TEXT, actor_kind TEXT NOT NULL, actor_id TEXT, intent TEXT NOT NULL
    );
    CREATE TABLE IF NOT EXISTS cold_receipts (
      request TEXT NOT NULL, phase TEXT NOT NULL, state TEXT NOT NULL, proof TEXT NOT NULL,
      PRIMARY KEY(request,phase,state)
    );
    CREATE TABLE IF NOT EXISTS cold_host_protocol (
      host TEXT PRIMARY KEY, capability TEXT, negotiated INTEGER NOT NULL DEFAULT 0, cursor TEXT NOT NULL DEFAULT ''
    );
    CREATE TABLE IF NOT EXISTS cold_leaks (
      request TEXT PRIMARY KEY, machine TEXT NOT NULL, host TEXT NOT NULL, archive TEXT NOT NULL,
      store TEXT NOT NULL, manifest_sha256 TEXT, possible_prefix TEXT, possible_local_storage INTEGER NOT NULL, loss TEXT
    );
  `);
}

export function coldMachine(db: DatabaseSync, id: string): ColdMachineRow | undefined {
  return coldTable(db, "cold_machines")
    ? db.prepare("SELECT * FROM cold_machines WHERE machine=?").get(id) as unknown as ColdMachineRow | undefined
    : undefined;
}

export function coldOperation(db: DatabaseSync, id: string): ColdOperationRow | undefined {
  return coldTable(db, "cold_operations")
    ? db.prepare("SELECT * FROM cold_operations WHERE id=?").get(id) as unknown as ColdOperationRow | undefined
    : undefined;
}

export function coldIdentity(row: ColdMachineRow): ColdMachineIdentity {
  return JSON.parse(row.identity) as ColdMachineIdentity;
}

export function coldParked(row: ColdMachineRow): ColdParkedRecord | null {
  return row.parked ? JSON.parse(row.parked) as ColdParkedRecord : null;
}

export function coldInventory(row: ColdMachineRow | undefined): ColdMachineStorage | undefined {
  if (!row?.state || row.state === "retired") return undefined;
  const parked = coldParked(row);
  return row.state === "parking" || row.state === "stopped"
    ? { state: row.state, parked } as ColdMachineStorage
    : { state: row.state, parked: parked! };
}

export function coldDiskReserved(db: DatabaseSync, id: string): boolean {
  const row = coldMachine(db, id);
  if (!row || row.state === null) return true;
  if (row.state === "retired" || row.state === "deleting") return false;
  return row.state !== "parked" || coldParked(row)?.localRemoval !== "complete";
}

export function coldFenced(db: DatabaseSync, id: string): boolean {
  return coldMachine(db, id)?.state != null;
}

export function requireNotCold(db: DatabaseSync, id: string): void {
  if (coldFenced(db, id)) throw new ServiceError("Machine is fenced for cold storage.", 409);
}
