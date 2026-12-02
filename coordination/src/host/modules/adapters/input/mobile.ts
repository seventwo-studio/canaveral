import { ServiceError } from "../../../../errors.ts";
import type { AdapterContext, InputAdapter } from "../../../../protocol/capabilities/adapters.ts";
import { CAPABILITY_OPERATIONS } from "../../../../protocol/capabilities/descriptor.ts";
import type { CapabilityOperation } from "../../../../protocol/capabilities/descriptor.ts";
import { capabilityUnsupported } from "../../../../protocol/capabilities/errors.ts";
import { mobileTarget } from "../operations.ts";
import type { Control } from "../operations.ts";

export function mobileInput(os: "android" | "ios", control: Control): InputAdapter {
  const dispatch = (action: CapabilityOperation<"input">) => async (ctx: AdapterContext, args: object) => {
    if (!mobileTarget(os, ctx)) throw capabilityUnsupported();
    await control(ctx, action, { ...args });
  };
  const text = dispatch("text");
  return {
    descriptor: ctx => ({
      version: 1, ready: ctx.machine.ready === true,
      operations: mobileTarget(os, ctx) ? CAPABILITY_OPERATIONS.input : [],
      limits: { coordinateSpace: os === "ios" ? "screen-points" : "screen-pixels" },
    }),
    tap: dispatch("tap"), swipe: dispatch("swipe"), key: dispatch("key"), rotate: dispatch("rotate"), location: dispatch("location"),
    async text(ctx, request) {
      if (!mobileTarget(os, ctx)) throw capabilityUnsupported();
      if (os === "android" && (typeof request.text !== "string" || /[^\x20-\x7e]/.test(request.text))) {
        throw new ServiceError("Android text must be single-line ASCII.", 400);
      }
      await text(ctx, request);
    },
  };
}
