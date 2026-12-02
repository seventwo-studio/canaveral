import { authorized } from "../authority.ts";
import type { IosProvider } from "../../../../providers/ios.ts";
import { pinnedFiles } from "./index.ts";

export function iosFiles(provider: Pick<IosProvider, "transport" | "streamDownload" | "streamUpload">) {
  return pinnedFiles("container", {
    available: ({ image }) => image.os === "ios" && image.mode === "device" && !!provider.transport?.files,
    download: provider.streamDownload.bind(provider),
    upload: provider.streamUpload.bind(provider),
    streamUpload(ctx, path, app, reader, size, replace) {
      return provider.streamUpload(ctx.machine, ctx.image, ctx.folder, path, app,
        { read: async count => reader.read(count) }, size, () => authorized(ctx), replace);
    },
  }, true);
}
