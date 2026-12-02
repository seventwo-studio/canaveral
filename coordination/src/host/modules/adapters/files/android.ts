import type { AndroidProvider } from "../../../../providers/android.ts";
import { capabilityUnsupported } from "../../../../protocol/capabilities/errors.ts";
import { pinnedFiles } from "./index.ts";

export function androidFiles(provider: Pick<AndroidProvider, "config" | "transport" | "requireDurableUpload" | "streamUpload">) {
  return pinnedFiles("absolute", {
    available: ({ image }) => image.os === "android" && image.mode === "device",
    canUpload: () => provider.config.transferHelperManifest != null && !!provider.transport?.pipe,
    upload(machine, image, folder, path, app, reader, size, authorized) {
      if (provider.config.transferHelperManifest == null) throw capabilityUnsupported();
      provider.requireDurableUpload(image);
      return provider.streamUpload(machine, image, folder, path, app, { read: async count => reader.read(count) }, size, authorized);
    },
  }, true);
}
