import { randomUUID } from "node:crypto";
import { serveTerminal } from "../../../../guest/server.ts";
import { ServiceError } from "../../../../errors.ts";
import type { AdapterContext, TerminalAdapter } from "../../../../protocol/capabilities/adapters.ts";
import { capabilityUnsupported } from "../../../../protocol/capabilities/errors.ts";
import { MAX_BINARY_BYTES } from "../../../../protocol/session-protocol.ts";
import { uuid } from "../../../../protocol/transfers.ts";
import { authorized, requireAuthority } from "../authority.ts";
import type { Control } from "../operations.ts";

export function terminalAdapter(available: (ctx: AdapterContext) => boolean, control: Control): TerminalAdapter {
  const descriptor: TerminalAdapter["descriptor"] = ctx => ({
    version: 1, ready: ctx.machine.ready === true,
    operations: available(ctx) ? ["open"] : [],
    limits: { textCharacters: 16000, dimensionMax: 500, binaryMessageBytes: MAX_BINARY_BYTES },
  });
  return {
    descriptor,
    async open(ctx, request, channel) {
      if (!available(ctx)) throw capabilityUnsupported();
      requireAuthority(ctx);
      const session = uuid(request.id);
      const { cols = 80, rows = 24 } = request;
      if ([cols, rows].some(n => !Number.isInteger(n) || n < 1 || n > 500)) throw new ServiceError("Invalid terminal dimensions.", 400);
      try {
        await control(ctx, "shell-open", { session, cols, rows }, randomUUID());
        await serveTerminal(channel, session, request => control(ctx, String(request.action), request.arguments as Record<string, unknown>, String(request.id)),
          () => authorized(ctx), { async onExit() {} });
      } finally {
        try {
          if (authorized(ctx)) await control(ctx, "shell-close", { session }, randomUUID());
        } finally {
          channel.close();
        }
      }
    },
  };
}
