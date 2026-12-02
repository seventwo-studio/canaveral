import { isDeepStrictEqual } from "node:util";
import { ServiceError, object } from "../../errors.ts";
import { MAX_RESULT, TERMINAL } from "../device-operations.ts";
import type { OperationState } from "../device-operations.ts";
import { jsonBytes, uuid } from "../transfers.ts";
import type { CapabilityName } from "./names.ts";
import { formatTarget, parseTarget } from "./target.ts";

export type ReceiptState = "queued" | OperationState;

export interface OperationIntent {
  id: string;
  target: string;
  capability: CapabilityName;
  operation: string;
  body: unknown;
}

export interface OperationReceipt<Result = unknown> {
  id: string;
  target: string;
  capability: CapabilityName;
  operation: string;
  state: ReceiptState;
  updatedAt: string;
  result?: Result;
}

export interface ReceiptAdmission {
  created: boolean;
  status: number;
  receipt: OperationReceipt;
}

export interface ReceiptStore {
  admit(intent: OperationIntent): ReceiptAdmission;
  settle(id: string, state: OperationState, result: unknown): OperationReceipt;
  read(id: string): OperationReceipt | undefined;
}

export interface ReceiptPolicy {
  createdStatus?: number;
  replayStatus?: number;
  conflict?: { status: number; code: "conflict" | "idempotency_conflict" };
}

export interface ReceiptRow {
  body: unknown;
  receipt: OperationReceipt;
}

export interface ReceiptRows {
  transaction<T>(work: (rows: { get(id: string): ReceiptRow | undefined; set(id: string, row: ReceiptRow): void }) => T): T;
}

/** Receipt rules for a ledger whose caller has already checked principal and target ownership. */
export class LedgerReceiptStore implements ReceiptStore {
  constructor(private readonly rows: ReceiptRows, readonly policy: ReceiptPolicy = {}, private readonly clock: () => number = Date.now) {}

  admit(intent: OperationIntent): ReceiptAdmission {
    const id = uuid(intent.id);
    const target = formatTarget(parseTarget(intent.target));
    const { capability, operation } = intent;
    if (capability === "lifecycle" && (operation === "start" || operation === "stop")) {
      throw new ServiceError("Desired state changes have no operation receipt.", 400);
    }
    const body: unknown = JSON.parse(jsonBytes(object(intent.body), 1048576).toString());
    return this.rows.transaction(rows => {
      const row = rows.get(id);
      if (row) {
        if (row.receipt.target !== target || row.receipt.capability !== capability ||
            row.receipt.operation !== operation || !isDeepStrictEqual(row.body, body)) {
          throw new ServiceError("Request identity already belongs to another operation.", this.policy.conflict?.status ?? 409, {
            code: this.policy.conflict?.code === "idempotency_conflict" ? "idempotency_conflict" : "conflict",
          });
        }
        return { created: false, status: this.policy.replayStatus ?? 200, receipt: structuredClone(row.receipt) };
      }
      const receipt: OperationReceipt = { id, target, capability, operation, state: "queued", updatedAt: new Date(this.clock()).toISOString() };
      rows.set(id, { body, receipt });
      return { created: true, status: this.policy.createdStatus ?? 200, receipt: structuredClone(receipt) };
    });
  }

  settle(value: string, state: OperationState, result: unknown): OperationReceipt {
    return this.rows.transaction(rows => {
      const id = uuid(value), row = rows.get(id);
      if (!row) throw new ServiceError("Unknown operation.", 404);
      if (row.receipt.state !== "queued") return structuredClone(row.receipt);
      if (!TERMINAL.includes(state)) throw new ServiceError("Invalid terminal receipt state.", 400);
      if (state !== "succeeded" && typeof object(result).code !== "string") {
        throw new ServiceError("An unsuccessful receipt requires an error code.", 400);
      }
      const encoded = result === undefined ? undefined : jsonBytes(result, MAX_RESULT);
      row.receipt = { ...row.receipt, state, updatedAt: new Date(this.clock()).toISOString(),
        ...(encoded && { result: JSON.parse(encoded.toString()) }) };
      rows.set(id, row);
      return structuredClone(row.receipt);
    });
  }

  read(id: string): OperationReceipt | undefined {
    return this.rows.transaction(rows => structuredClone(rows.get(uuid(id))?.receipt));
  }
}

// Portable contract fixture. Host dispatch uses durable rows supplied by its ledger.
export class MemoryReceiptStore extends LedgerReceiptStore {
  constructor(policy: ReceiptPolicy = {}, clock: () => number = Date.now) {
    const rows = new Map<string, ReceiptRow>();
    super({ transaction: work => work(rows) }, policy, clock);
  }
}
