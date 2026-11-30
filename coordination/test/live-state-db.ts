import { DatabaseSync } from "node:sqlite";

/** Match SqliteStore's busy timeout when a fixture inspects or edits live controller state. */
export function openLiveStateDb(path: string): DatabaseSync {
  return new DatabaseSync(path, { timeout: 15_000 });
}
