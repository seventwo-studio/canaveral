import { ServiceError } from "../../../src/errors.ts";
import type { AdapterContext } from "../../../src/protocol/capabilities/adapters.ts";
import type { CapabilityOperation } from "../../../src/protocol/capabilities/descriptor.ts";
import type { CapabilityName } from "../../../src/protocol/capabilities/names.ts";
import type { ConformanceRequest } from "../../../src/protocol/capabilities/conformance/index.ts";
import { capabilityUnsupported } from "../../../src/protocol/capabilities/errors.ts";
import { MemoryReceiptStore } from "../../../src/protocol/capabilities/receipts.ts";
import type { ReceiptPolicy } from "../../../src/protocol/capabilities/receipts.ts";
import { requireAuthority } from "../../../src/host/modules/adapters/authority.ts";

export const identity = "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa";
const target = `machine:${identity}`;

export function queuedFixture<Name extends CapabilityName>(name: Name, machine: Record<string, unknown>, image: Record<string, unknown>,
  policy: ReceiptPolicy = {}) {
  const fence = new AbortController();
  const context = () => ({ machine, image, folder: "/fixture", authorized: () => !fence.signal.aborted, signal: fence.signal });
  const effects: unknown[] = [];
  let effectsAfterRevocation = 0;
  let failure: string | undefined;
  const receipts = new MemoryReceiptStore(policy);
  return {
    context,
    revoke: () => fence.abort(),
    observe: () => ({ effects, effectsAfterRevocation }),
    failAt: (point: string) => { failure = point; },
    effect(value: unknown) {
      if (fence.signal.aborted) effectsAfterRevocation++;
      effects.push(value);
    },
    async invoke(operation: CapabilityOperation<Name>, request: ConformanceRequest, ctx: AdapterContext,
      operations: readonly CapabilityOperation<Name>[], run: () => Promise<unknown>) {
      if (!operations.includes(operation)) throw capabilityUnsupported();
      requireAuthority(ctx);
      if (!request.id) return { status: 200, result: await run() };
      const { created, status, receipt } = receipts.admit({ id: request.id, target, capability: name, operation, body: request.body });
      if (!created) return { status, receipt };
      if (failure === "revoke-during") fence.abort();
      try {
        if (failure === "before-dispatch" || failure === "before-publication") throw new ServiceError("Fixture refused dispatch.", 409);
        const result = await run();
        if (failure === "after-dispatch" || failure === "after-publication") {
          throw new ServiceError("Fixture lost dispatch acknowledgement.", 503, { outcome: "unknown" });
        }
        return { status, receipt: receipts.settle(receipt.id, "succeeded", result) };
      } catch (error) {
        if (!(error instanceof ServiceError)) throw error;
        if (failure === undefined) throw error;
        return { status, receipt: receipts.settle(receipt.id, error.outcome === "unknown" || failure === "revoke-during" ? "unknown" : "failed", { code: error.code }) };
      }
    },
  };
}
