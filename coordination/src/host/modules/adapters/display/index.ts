import { ServiceError } from "../../../../errors.ts";
import type { AdapterContext, DisplayAdapter } from "../../../../protocol/capabilities/adapters.ts";
import type { CapabilityOperation } from "../../../../protocol/capabilities/descriptor.ts";
import { capabilityUnsupported } from "../../../../protocol/capabilities/errors.ts";
import { decodeData, uuid } from "../../../../protocol/transfers.ts";
import { LIVE_VIEW_MIN_SECONDS, LIVE_VIEW_SECONDS } from "../../../../mobile-live.ts";
import { validateVideoOptions } from "../../../../protocol/video.ts";
import { dimensions, MAX_OUTPUT } from "../../../../providers/mobile.ts";
import { requireAuthority } from "../authority.ts";
import type { Control } from "../operations.ts";

/** Attach only through existing host session owners. They own the generation,
 * assignment boot identity, display input ownership and capture cleanup. */
export type DisplaySessions = Pick<DisplayAdapter, "view" | "live" | "record"> & {
  /** Availability of the session owner, including handlers bound when a broker job attaches. */
  offered(ctx: AdapterContext, operation: "view" | "live" | "record"): boolean;
};

export function displayAdapter(os: "linux" | "macos" | "android" | "ios", control: Control, sessions?: DisplaySessions): DisplayAdapter {
  const mobile = os === "android" || os === "ios";
  const descriptor: DisplayAdapter["descriptor"] = ctx => {
    const { image, machine } = ctx;
    const operations: CapabilityOperation<"display">[] = [];
    const access = image.os === os && (mobile ? image.mode === "device" : image.mode === "desktop" && image.guestAccess === true);
    if (access) {
      if (os !== "macos") operations.push("screenshot");
      if (sessions?.offered(ctx, "view")) operations.push("view");
      if (mobile && (!machine.lease || os === "android")) {
        if (sessions?.offered(ctx, "live")) operations.push("live");
        if (sessions?.offered(ctx, "record")) operations.push("record");
      }
    }
    return { version: 1, ready: machine.ready === true, operations,
      limits: operations.includes("view") ? { encodings: ["raw", "desktopSize"] } : {} };
  };
  const requireOperation = (ctx: AdapterContext, operation: CapabilityOperation<"display">) => {
    if (!descriptor(ctx).operations.includes(operation)) throw capabilityUnsupported();
    requireAuthority(ctx);
  };
  return {
    descriptor,
    async screenshot(ctx) {
      requireOperation(ctx, "screenshot");
      const result = await control(ctx, "screenshot", {});
      const data = decodeData(result.data, MAX_OUTPUT);
      if (result.mediaType !== "image/png") throw new ServiceError("Guest screenshot is not PNG.", 409);
      const [width, height] = dimensions(data);
      return { data: data.toString("base64"), mediaType: "image/png", width, height };
    },
    async view(ctx, request, channel) {
      requireOperation(ctx, "view");
      if (!sessions?.view) throw capabilityUnsupported();
      await sessions.view(ctx, { id: uuid(request.id) }, channel);
    },
    async live(ctx, request, channel) {
      requireOperation(ctx, "live");
      const { ttlSeconds } = request;
      if (ttlSeconds !== undefined && (!Number.isSafeInteger(ttlSeconds) || ttlSeconds < LIVE_VIEW_MIN_SECONDS || ttlSeconds > LIVE_VIEW_SECONDS)) {
        throw new ServiceError("Invalid live view duration.", 400);
      }
      if (!sessions?.live) throw capabilityUnsupported();
      await sessions.live(ctx, { ...request, id: uuid(request.id) }, channel);
    },
    async record(ctx, request, channel) {
      requireOperation(ctx, "record");
      validateVideoOptions(request);
      if (!sessions?.record) throw capabilityUnsupported();
      await sessions.record(ctx, { ...request, id: uuid(request.id) }, channel);
    },
  };
}
