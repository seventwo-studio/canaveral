import type { OperationState } from "../../../protocol/device-operations.ts";
import { ServiceError } from "../../../errors.ts";
import type { AdapterContext } from "../../../protocol/capabilities/adapters.ts";
import { capabilityUnsupported } from "../../../protocol/capabilities/errors.ts";
import type { OperationIntent, ReceiptStore } from "../../../protocol/capabilities/receipts.ts";
import { requireAuthority } from "./authority.ts";

/** Dispatch one operation on an already authenticated assignment. The caller
 * supplies the ledger bound to that principal and route, including its reply policy. */
export async function dispatchCapability(
  ctx: AdapterContext,
  operations: readonly string[],
  intent: Omit<OperationIntent, "id"> & { id?: string },
  receipts: ReceiptStore,
  run: (context: AdapterContext) => Promise<unknown>,
  classify?: (result: unknown, failure?: { error: unknown }) => { state: OperationState; result: unknown },
) {
  if (!operations.includes(intent.operation)) throw capabilityUnsupported();
  requireAuthority(ctx);
  if (!intent.id) return { status: 200, result: await run(ctx) };

  const admission = receipts.admit({ ...intent, id: intent.id });
  if (!admission.created) return { status: admission.status, receipt: admission.receipt };
  const id = admission.receipt.id;
  let result: unknown;
  try {
    result = await run({ ...ctx, operationId: id });
  } catch (error) {
    if (classify) {
      const outcome = classify(undefined, { error });
      return { status: admission.status, receipt: receipts.settle(id, outcome.state, outcome.result) };
    }
    const known = error instanceof ServiceError;
    const state = !known || error.outcome === "unknown" ? "unknown" : "failed";
    const receipt = receipts.settle(id, state, { code: known ? error.code : "unavailable" });
    if (known && state === "failed" && [400, 413].includes(error.status)) throw error;
    return { status: admission.status, receipt };
  }
  const outcome = classify?.(result) ?? { state: "succeeded", result };
  return { status: admission.status, receipt: receipts.settle(id, outcome.state, outcome.result) };
}
