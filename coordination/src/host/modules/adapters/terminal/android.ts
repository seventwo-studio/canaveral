import { randomUUID } from "node:crypto";
import { ServiceError } from "../../../../errors.ts";
import { operationRequest } from "../../../../protocol/device-operations.ts";
import type { AndroidProvider } from "../../../../providers/android.ts";
import { authorized, requireAuthority } from "../authority.ts";
import { mobileControl, mobileTarget } from "../operations.ts";
import type { Control } from "../operations.ts";
import { terminalAdapter } from "./index.ts";

type Provider = Pick<AndroidProvider, "control" | "withOperationAuthority" | "withDisplayAuthorization" | "ownerShellControl" | "transport">;

export function androidTerminal(provider: Provider, ownerOffered: boolean) {
  const lease = mobileControl(provider);
  const control: Control = async (ctx, action, args, id) => {
    if (ctx.machine.lease) {
      const result = await lease(ctx, action, args, id);
      return action === "shell-resize" && result.rows === args.rows && result.cols === args.cols ? { resized: true } : result;
    }
    requireAuthority(ctx);
    const request = operationRequest({ id, action, arguments: args });
    return provider.withDisplayAuthorization(() => authorized(ctx),
      () => provider.ownerShellControl(ctx.machine, ctx.image, ctx.folder, request, () => requireAuthority(ctx)));
  };
  return terminalAdapter(ctx => mobileTarget("android", ctx) && !!provider.transport?.shells && (ownerOffered || !!ctx.machine.lease),
    async (ctx, action, args, id) => {
      if (action !== "shell-open") return control(ctx, action, args, id);
      const { session, rows, cols } = args;
      const opened = await control(ctx, "shell-open", { session }, id);
      if (rows !== 24 || cols !== 80) {
        const resized = await control(ctx, "shell-resize", { session, rows, cols }, randomUUID());
        if (resized.resized !== true) throw new ServiceError("Terminal dimensions were not confirmed.", 409, { outcome: "unknown" });
      }
      return opened;
    });
}
