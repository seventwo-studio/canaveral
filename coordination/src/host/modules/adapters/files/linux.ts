import type { GuestAccess } from "../../../../guest/access.ts";
import { pinnedFiles } from "./index.ts";

export function linuxFiles(guest: Pick<GuestAccess, "streamDownload" | "streamUpload">) {
  return pinnedFiles("absolute", {
    available: ({ image }) => image.os === "linux" && image.guestAccess === true,
    download: (...args) => guest.streamDownload(...args, true),
    upload: (...args) => guest.streamUpload(...args, true),
  });
}
