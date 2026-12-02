import { ServiceError } from "../../../../errors.ts";
import type { AccessibilityAdapter, AccessibilitySnapshot } from "../../../../protocol/capabilities/adapters.ts";
import type { CapabilityOperation } from "../../../../protocol/capabilities/descriptor.ts";
import { capabilityUnsupported } from "../../../../protocol/capabilities/errors.ts";
import { MAX_INSPECTION_BYTES, MAX_INSPECTION_NODES, validateSnapshot } from "../../../../protocol/session-protocol.ts";
import { jsonBytes } from "../../../../protocol/transfers.ts";
import { requireAuthority } from "../authority.ts";
import type { Control } from "../operations.ts";

export function accessibilityAdapter(os: "linux" | "macos" | "android" | "ios", control: Control): AccessibilityAdapter {
  const mobile = os === "android" || os === "ios";
  const descriptor: AccessibilityAdapter["descriptor"] = ({ image, machine }) => {
    const operations: CapabilityOperation<"accessibility">[] = [];
    if (image.os === os && (mobile ? image.mode === "device" : image.guestAccess === true && image.mode === "desktop")) {
      operations.push("tree");
      if (mobile) operations.push("raw");
      if (os !== "macos") operations.push("act");
    }
    return { version: 1, ready: machine.ready === true, operations, limits: { snapshotBytes: MAX_INSPECTION_BYTES, nodes: MAX_INSPECTION_NODES, depth: 30 },
      ...(mobile ? { extensions: { "native.hierarchy": true } } : {}) };
  };
  return {
    descriptor,
    async tree(ctx) {
      if (!descriptor(ctx).operations.includes("tree")) throw capabilityUnsupported();
      requireAuthority(ctx);
      const data = { ...await control(ctx, "accessibility", os === "linux" ? { includeFrame: false } : {}) };
      delete data.frame;
      jsonBytes(data, MAX_INSPECTION_BYTES);
      return validateSnapshot(data) as AccessibilitySnapshot;
    },
    async raw(ctx) {
      if (!descriptor(ctx).operations.includes("raw")) throw capabilityUnsupported();
      requireAuthority(ctx);
      const { output } = await control(ctx, "hierarchy", {});
      if (typeof output !== "string") throw new ServiceError("Malformed native hierarchy.", 409);
      if (os === "android") return output;
      try {
        const value: unknown = JSON.parse(output);
        if (!value || typeof value !== "object") throw new Error();
        return value as Record<string, unknown> | readonly unknown[];
      } catch {
        throw new ServiceError("Malformed native hierarchy.", 409);
      }
    },
    async act(ctx, request) {
      if (!descriptor(ctx).operations.includes("act")) throw capabilityUnsupported();
      requireAuthority(ctx);
      await control(ctx, "accessibility-action", { ...request });
    },
  };
}
