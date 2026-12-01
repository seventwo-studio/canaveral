import { mkdtempSync, realpathSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { ServiceError } from "../../../src/errors.ts";
import type { AdapterContext } from "../../../src/protocol/capabilities/adapters.ts";
import type { CapabilityOperation } from "../../../src/protocol/capabilities/descriptor.ts";
import type { CapabilityName } from "../../../src/protocol/capabilities/names.ts";
import type { ConformanceRequest } from "../../../src/protocol/capabilities/conformance/index.ts";
import { SqliteStore } from "../../../src/sqlite.ts";
import { dispatchCapability } from "../../../src/host/modules/adapters/queued-dispatch.ts";
import { SqliteCapabilityReceipts } from "../../../src/host/modules/adapters/sqlite-receipts.ts";
import type { ReceiptPolicy } from "../../../src/protocol/capabilities/receipts.ts";

export const identity = "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa";

export function queuedFixture<Name extends CapabilityName>(name: Name, machine: Record<string, unknown>, image: Record<string, unknown>,
  policy: ReceiptPolicy = {}) {
  const folder = realpathSync(mkdtempSync(join(tmpdir(), "capability-fixture-")));
  const target = `machine:${machine.id}`;
  const fence = new AbortController();
  const context = () => ({ machine, image, folder, authorized: () => !fence.signal.aborted, signal: fence.signal });
  const effects: unknown[] = [];
  let effectsAfterRevocation = 0;
  let failure: string | undefined;
  const store = new SqliteStore(join(folder, "receipts.sqlite"));
  return {
    context,
    close: () => rmSync(folder, { recursive: true, force: true }),
    revoke: () => fence.abort(),
    observe: () => ({ effects, effectsAfterRevocation }),
    failAt: (point: string) => { failure = point; },
    effect(value: unknown) {
      if (fence.signal.aborted) effectsAfterRevocation++;
      effects.push(value);
    },
    async invoke(operation: CapabilityOperation<Name>, request: ConformanceRequest, ctx: AdapterContext,
      operations: readonly CapabilityOperation<Name>[], run: (context: AdapterContext) => Promise<unknown>) {
      const receipts = new SqliteCapabilityReceipts(store, policy);
      return dispatchCapability(ctx, operations, { ...request, target, capability: name, operation }, receipts, async operationContext => {
        if (failure === "revoke-during") {
          fence.abort();
          // Let the adapter decide whether to dispatch after the fence.
          try { return await run(operationContext); }
          catch { throw new ServiceError("Fixture lost dispatch authority.", 410, { outcome: "unknown" }); }
        }
        if (failure === "before-dispatch" || failure === "before-publication") throw new ServiceError("Fixture refused dispatch.", 409);
        const result = await run(operationContext);
        if (failure === "after-dispatch" || failure === "after-publication") {
          throw new ServiceError("Fixture lost dispatch acknowledgement.", 503, { outcome: "unknown" });
        }
        return result;
      });
    },
  };
}
