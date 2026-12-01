import { randomUUID } from "node:crypto";
import { ServiceError } from "../../../errors.ts";
import type { AdapterContext } from "../../../protocol/capabilities/adapters.ts";
import { operationRequest } from "../../../protocol/device-operations.ts";
import type { MobileProvider } from "../../../providers/mobile.ts";
import { authorized, requireAuthority } from "./authority.ts";

export type Control = (ctx: AdapterContext, action: string, args: Record<string, unknown>, id?: string) => Promise<Record<string, unknown>>;

export const mobileTarget = (os: "android" | "ios", { image }: AdapterContext): boolean =>
  image.os === os && image.mode === "device";

export function mobileControl(provider: Pick<MobileProvider, "control" | "withOperationAuthority">): Control {
  return async (ctx, action, args, id = ctx.operationId ?? randomUUID()) => {
    requireAuthority(ctx);
    const request = operationRequest({ id, action, arguments: args });
    const result = await provider.withOperationAuthority(() => authorized(ctx),
      () => provider.control(ctx.machine, ctx.image, ctx.folder, request));
    if (!authorized(ctx)) throw new ServiceError("Device acknowledgement was lost after authorization ended.", 410, { outcome: "unknown" });
    return result;
  };
}
