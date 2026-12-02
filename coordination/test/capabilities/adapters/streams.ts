import { randomUUID } from "node:crypto";
import { isDeepStrictEqual } from "node:util";
import { ServiceError } from "../../../src/errors.ts";
import type { AdapterContext } from "../../../src/protocol/capabilities/adapters.ts";
import type { CapabilityName } from "../../../src/protocol/capabilities/names.ts";
import type { ConformanceRequest, StreamDriver } from "../../../src/protocol/capabilities/conformance/index.ts";
import { StreamSession } from "../../../src/protocol/capabilities/stream-session.ts";
import type { RelayCapability, SessionSide } from "../../../src/protocol/session-protocol.ts";
import { requireAuthority } from "../../../src/host/modules/adapters/authority.ts";

export function fixtureStream(capability: CapabilityName, relay: RelayCapability, control: StreamDriver["control"], binarySide?: SessionSide) {
  let session: StreamSession | undefined;
  let admission: ConformanceRequest | undefined;
  let result: StreamSession["view"] | undefined;
  return {
    async invoke(request: ConformanceRequest, ctx: AdapterContext, open: (id: string) => Promise<void>) {
      requireAuthority(ctx);
      if (!request.id) throw new ServiceError("A session needs an identity.", 400);
      if (admission) {
        if (!isDeepStrictEqual(admission, request)) throw new ServiceError("Different session intent.", 409);
        return { status: 200, result };
      }
      // The portable worker gets a preattached fixture channel to exercise dispatch.
      await open(request.id);
      session = new StreamSession({ id: request.id, target: `machine:${ctx.machine.id}`, capability, generation: randomUUID(),
        createdAt: new Date(0).toISOString(), authorizationDeadline: new Date(120_000).toISOString() },
      relay, { attachSeconds: 30, perTarget: 1, perHost: 1, perCredential: 1, authorized: () => ctx.authorized() });
      admission = structuredClone(request);
      result = session.view;
      return { status: 201, result };
    },
    stream(): StreamDriver {
      const current = session!;
      return {
        view: () => current.view, attach: async (...args) => current.attach(...args),
        send: async (...args) => current.enqueue(...args), receive: async (...args) => current.take(...args),
        close: async () => current.close(), control, ...(binarySide ? { binarySide } : {}),
      };
    },
  };
}
