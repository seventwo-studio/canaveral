import type { AndroidProvider } from "../../../../providers/android.ts";
import { authorized } from "../authority.ts";
import { pinnedFiles } from "./index.ts";

export function androidFiles(provider: Pick<AndroidProvider, "hasPinnedUpload" | "streamUpload" | "hasPinnedList" | "listPinned">) {
  return pinnedFiles("absolute", {
    available: ({ image }) => image.os === "android" && image.mode === "device",
    canList: ({ image }) => provider.hasPinnedList(image),
    list: (ctx, path) => provider.listPinned(ctx.machine, ctx.image, ctx.folder, path, () => authorized(ctx)),
    canUpload: ({ image }) => provider.hasPinnedUpload(image),
    upload(machine, image, folder, path, app, reader, size, authorized) {
      return provider.streamUpload(machine, image, folder, path, app, { read: async count => reader.read(count) }, size, authorized, true);
    },
  });
}
