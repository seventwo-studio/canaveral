import type { TerminalOpenRequest } from "../../protocol/capabilities/adapters.ts";
import type { TargetRef } from "../../protocol/capabilities/target.ts";
import { reconnectTerminal, sessions } from "./sessions.ts";
import { TargetTransport } from "./transport.ts";
import type { TargetClientOptions } from "./transport.ts";
export type { TerminalOpenRequest } from "../../protocol/capabilities/adapters.ts";

export function terminal(options: TargetClientOptions | TargetTransport) {
  const client = TargetTransport.from(options);
  const session = sessions<TerminalOpenRequest>(client, "terminal/sessions", ["pty"]);
  return { ...session, open: session.create, reconnect: (target: TargetRef, id: string) => reconnectTerminal(client, target, id) };
}
