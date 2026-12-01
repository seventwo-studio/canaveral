import type { AndroidProvider } from "../../../../providers/android.ts";
import { pinnedFiles } from "./index.ts";

export function androidFiles(provider: Pick<AndroidProvider, "hasPinnedUpload" | "streamUpload">) {
  return pinnedFiles("absolute", {
    available: ({ image }) => image.os === "android" && image.mode === "device",
    canUpload: ({ image }) => provider.hasPinnedUpload(image),
    upload(machine, image, folder, path, app, reader, size, authorized) {
      return provider.streamUpload(machine, image, folder, path, app, { read: async count => reader.read(count) }, size, authorized, true);
    },
  });
}
