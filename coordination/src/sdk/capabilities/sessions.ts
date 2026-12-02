import { ConsumerConfigurationError } from "../consumer-client.ts";
import { identifier } from "../../protocol/sdk-session.ts";
import { SESSION_PROTOCOL } from "../../protocol/session-protocol.ts";
import type { StreamSessionView } from "../../protocol/capabilities/stream-session.ts";
import type { SessionOpenRequest } from "../../protocol/capabilities/adapters.ts";
import type { TargetRef } from "../../protocol/capabilities/target.ts";
import { targetMatches, targetRecord } from "./transport.ts";
import type { TargetTransport } from "./transport.ts";

export type SessionReceipt = Record<string, unknown> &
  Pick<StreamSessionView, "id" | "generation" | "protocol"> & { capability: string; state: string };

export function sessionReceipt(value: unknown, target: TargetRef, id: string, capabilities: readonly string[]): SessionReceipt {
  const view = targetRecord(value);
  if (view.id !== id || !targetMatches(view, target) || view.protocol !== SESSION_PROTOCOL ||
      typeof view.capability !== "string" || !capabilities.includes(view.capability) || typeof view.state !== "string") {
    throw new TypeError("Invalid capability session.");
  }
  identifier(view.generation);
  return view as SessionReceipt;
}

export function sessions<Request extends SessionOpenRequest>(
  client: TargetTransport, route: string, capabilities: readonly string[], validate?: (request: Request) => void,
) {
  async function read(target: TargetRef, sessionId: string, action?: "close" | "reconnect") {
    const id = identifier(sessionId);
    return (await client.call(target, `${route}/${id}${action ? "/" + action : ""}`, action ? "POST" : "GET",
      action ? {} : undefined, value => sessionReceipt(value, target, id, capabilities), id)).value;
  }
  return {
    async create(target: TargetRef, request: Request) {
      const id = identifier(request.id);
      if (validate) {
        try { validate(request); }
        catch { throw new ConsumerConfigurationError("Invalid capability session request.", "invalid_request"); }
      }
      return (await client.call(target, route, "POST", { ...request, id },
        value => sessionReceipt(value, target, id, capabilities), id)).value;
    },
    inspect: (target: TargetRef, id: string) => read(target, id),
    close: (target: TargetRef, id: string) => read(target, id, "close"),
    async attach(target: TargetRef, session: SessionReceipt) {
      try { sessionReceipt(session, target, identifier(session.id), capabilities); }
      catch { throw new ConsumerConfigurationError("Session must belong to this target and protocol."); }
      // This is the verified WebSocket connection. Each capability has its own ready/control messages.
      return client.attach(target, route, session.id, session.generation);
    },
  };
}

export function reconnectTerminal(client: TargetTransport, target: TargetRef, sessionId: string) {
  const id = identifier(sessionId);
  return client.call(target, `terminal/sessions/${id}/reconnect`, "POST", {},
    value => sessionReceipt(value, target, id, ["pty"]), id).then(reply => reply.value);
}
