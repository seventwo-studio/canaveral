import type { GuestHelperAccess } from "../../../../guest/helper-access.ts";
import { pinnedFiles } from "./index.ts";

export function macosFiles(guest: Pick<GuestHelperAccess, "streamDownload">) {
  return pinnedFiles("absolute", {
    available: ({ image }) => image.os === "macos" && image.guestAccess === true,
    download: guest.streamDownload.bind(guest),
  }, false);
}
