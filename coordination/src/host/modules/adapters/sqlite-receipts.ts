import type { SqliteStore } from "../../../sqlite.ts";
import { LedgerReceiptStore } from "../../../protocol/capabilities/receipts.ts";
import type { ReceiptPolicy, ReceiptRow } from "../../../protocol/capabilities/receipts.ts";

/** Private operation journal for host-owned admission. Its owner checks target
 * visibility before dispatch or receipt lookups. */
export class SqliteCapabilityReceipts extends LedgerReceiptStore {
  constructor(store: SqliteStore, policy: ReceiptPolicy = {}) {
    store.transaction(db => db.exec("CREATE TABLE IF NOT EXISTS capability_receipts (id TEXT PRIMARY KEY, body TEXT NOT NULL, receipt TEXT NOT NULL)"));
    super({
      transaction: work => store.transaction(db => work({
        get(id) {
          const row = db.prepare("SELECT body,receipt FROM capability_receipts WHERE id=?").get(id);
          return row ? { body: JSON.parse(String(row.body)), receipt: JSON.parse(String(row.receipt)) } as ReceiptRow : undefined;
        },
        set(id, row) {
          db.prepare("INSERT INTO capability_receipts VALUES (?,?,?) ON CONFLICT(id) DO UPDATE SET receipt=excluded.receipt")
            .run(id, JSON.stringify(row.body), JSON.stringify(row.receipt));
        },
      })),
    }, policy, () => store.clock() * 1000);
  }
}
