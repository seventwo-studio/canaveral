import type { GuestAccess } from "../../../../guest/access.ts";
import { authorized, requireAuthority } from "../authority.ts";
import { pinnedFiles } from "./index.ts";

export function linuxFiles(guest: Pick<GuestAccess, "streamDownload" | "streamUpload" | "control">) {
  return pinnedFiles("absolute", {
    available: ({ image }) => image.os === "linux" && image.guestAccess === true,
    list: (ctx, path) => guest.control(ctx.machine, ctx.image, ctx.folder, { action: "list-files-pinned", arguments: { path } },
      () => authorized(ctx), () => requireAuthority(ctx)),
    download: (...args) => guest.streamDownload(...args, true),
    upload: (...args) => guest.streamUpload(...args, true),
  });
}
