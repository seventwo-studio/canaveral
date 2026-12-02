import { randomUUID } from "node:crypto";
import type { GuestAccess } from "../../../guest/access.ts";
import type { GuestHelperAccess } from "../../../guest/helper-access.ts";
import { authorized, requireAuthority } from "./authority.ts";
import type { Control } from "./operations.ts";

export function guestControl(guest: Pick<GuestAccess | GuestHelperAccess, "control">): Control {
  return async (ctx, action, args, id = ctx.operationId ?? randomUUID()) => {
    requireAuthority(ctx);
    const result = await guest.control(ctx.machine, ctx.image, ctx.folder, { id, action, arguments: args },
      () => authorized(ctx), () => requireAuthority(ctx));
    requireAuthority(ctx);
    return result;
  };
}
