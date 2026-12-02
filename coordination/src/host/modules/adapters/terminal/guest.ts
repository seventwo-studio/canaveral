import type { GuestAccess } from "../../../../guest/access.ts";
import type { GuestHelperAccess } from "../../../../guest/helper-access.ts";
import { authorized, requireAuthority } from "../authority.ts";
import { terminalAdapter } from "./index.ts";

export function guestTerminal(os: "macos" | "linux", guest: Pick<GuestAccess | GuestHelperAccess, "control">, ownerOffered: boolean) {
  return terminalAdapter(({ image, machine }) => image.os === os && image.guestAccess === true && (ownerOffered || !!machine.lease),
    (ctx, action, args, id) => guest.control(ctx.machine, ctx.image, ctx.folder, { id, action, arguments: args },
      () => authorized(ctx), () => requireAuthority(ctx)));
}
