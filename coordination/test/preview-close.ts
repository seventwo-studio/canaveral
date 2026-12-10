import type { DatabaseSync } from "node:sqlite";
import type { TestContext } from "node:test";
import type { DashboardPreviews } from "../src/dashboard-previews.ts";

/** close() stops future ticks. Existing advances own the database until their last finally handler. */
export function trackPreviewClose(t: { mock: Pick<TestContext["mock"], "method"> }, manager: DashboardPreviews): () => Promise<void> {
  const { db } = manager as unknown as { db: DatabaseSync };
  const closeDb = db.close.bind(db), drained = Promise.withResolvers<void>();
  t.mock.method(db, "close", () => { closeDb(); drained.resolve(); });
  let closing = false;
  return async () => {
    if (!closing) { closing = true; manager.close(); }
    await drained.promise;
  };
}
