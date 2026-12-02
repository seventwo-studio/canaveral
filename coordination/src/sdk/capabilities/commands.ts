import type { CommandRunRequest, SessionOpenRequest } from "../../protocol/capabilities/adapters.ts";
import type { TargetRef } from "../../protocol/capabilities/target.ts";
import { TargetTransport } from "./transport.ts";
import type { TargetClientOptions } from "./transport.ts";
export type { CommandRunRequest, CommandResult } from "../../protocol/capabilities/adapters.ts";

export function commands(options: TargetClientOptions | TargetTransport) {
  const client = TargetTransport.from(options);
  return {
    run: (target: TargetRef, request: CommandRunRequest & SessionOpenRequest) => client.queued(target, "commands/run", "shell", request),
  };
}
