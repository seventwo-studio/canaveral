import { lstatSync } from "node:fs";
import { join } from "node:path";
import { identifier } from "../consumers.ts";
import { ServiceError } from "../errors.ts";
import type { SqliteStore } from "../sqlite.ts";

/** Durable runner attempt ledger. Only correlation identities and completion/cleanup states are retained. */
export class SqliteSessionReceipts {
  constructor(readonly store: SqliteStore, readonly legacyDirectory?: string) {
    store.transaction(db => db.exec("CREATE TABLE IF NOT EXISTS runner_access_session_attempts (id TEXT PRIMARY KEY,binding TEXT NOT NULL,state TEXT NOT NULL,cleanup TEXT NOT NULL)"));
  }
  private binding(job: import("../protocol/session-protocol.ts").RunnerSessionJob): string {
    return JSON.stringify([identifier(job.id), identifier(job.generation), identifier(job.leaseId), identifier(job.machineId), job.capability]);
  }
  claim(job: import("../protocol/session-protocol.ts").RunnerSessionJob): boolean {
    return this.store.transaction(db => {
      const binding = this.binding(job), row = db.prepare("SELECT binding FROM runner_access_session_attempts WHERE id=?").get(job.id);
      if (row) { if (row.binding !== binding) throw new ServiceError("Session attempt identity belongs to another binding.", 409); return false; }
      if (this.legacyDirectory !== undefined) {
        try { lstatSync(join(this.legacyDirectory, identifier(job.id) + ".json")); return false; }
        catch (error) { if ((error as NodeJS.ErrnoException).code !== "ENOENT") throw new ServiceError("Prior session attempt requires inspection.", 409, { retryable: false, outcome: "unknown" }); }
      }
      db.prepare("INSERT INTO runner_access_session_attempts VALUES (?,?,'connecting','notNeeded')").run(job.id, binding); return true;
    });
  }
  update(job: import("../protocol/session-protocol.ts").RunnerSessionJob, state: "active" | "complete" | "unknown", cleanup: "notNeeded" | "unknown" | "complete"): void {
    this.store.transaction(db => {
      if (!db.prepare("UPDATE runner_access_session_attempts SET state=?,cleanup=? WHERE id=? AND binding=?").run(state, cleanup, job.id, this.binding(job)).changes) throw new ServiceError("Session attempt binding differs.", 409);
    });
  }
}
