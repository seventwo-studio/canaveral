import type { GuestHelperAccess } from "../../../../guest/helper-access.ts";
import { guestControl } from "../guest-control.ts";
import { pinnedFiles } from "./index.ts";

export function macosFiles(guest: Pick<GuestHelperAccess, "control" | "streamDownload">) {
  const control = guestControl(guest);
  return pinnedFiles("absolute", {
    available: ({ image }) => image.os === "macos" && image.guestAccess === true,
    list: (ctx, path) => control(ctx, "list-files", { path }),
    download: guest.streamDownload.bind(guest),
  });
}
