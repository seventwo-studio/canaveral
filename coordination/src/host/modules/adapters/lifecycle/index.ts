import type { AdapterContext, LifecycleAdapter } from "../../../../protocol/capabilities/adapters.ts";
import type { CapabilityOperation } from "../../../../protocol/capabilities/descriptor.ts";
import { capabilityUnsupported } from "../../../../protocol/capabilities/errors.ts";
import { requireAuthority } from "../authority.ts";

type Operation = CapabilityOperation<"lifecycle">;
type Intent = Exclude<Operation, "start" | "stop" | "snapshot">;
type IntentRequest = Parameters<NonNullable<LifecycleAdapter["abandon"]>>[1] |
  Parameters<NonNullable<LifecycleAdapter["park-abort"]>>[1];

/** Provided by the owner of the machine state and lifecycle request ledgers. */
export interface LifecycleAuthority {
  ready(ctx: AdapterContext): boolean;
  desired(ctx: AdapterContext, state: "running" | "stopped"): Promise<void>;
  supports(ctx: AdapterContext, operation: Intent): boolean;
  request(ctx: AdapterContext, operation: Intent, body?: IntentRequest): Promise<void>;
}

const cold = ["park", "restore", "park-abort", "restore-abort", "delete-parked", "abandon"] as const;

export function lifecycleAdapter(runtime: string, authority: LifecycleAuthority): LifecycleAdapter {
  const descriptor: LifecycleAdapter["descriptor"] = ctx => {
    const { machine, image } = ctx;
    const operations: Operation[] = [];
    if (!machine.lease && !machine.warm && typeof machine.ownerId === "string") {
      operations.push("start", "stop");
      const apple = runtime === "apple" && (image.os === "macos" || image.os === "linux");
      const mobile = (runtime === "android" || runtime === "ios") && image.os === runtime && image.mode === "device";
      const intents: Intent[] = [];
      if (apple) intents.push("power-off");
      if (apple || mobile || runtime === "libvirt" && image.os === "linux") intents.push("delete");
      if (apple && image.os === "linux") intents.push(...cold);
      operations.push(...intents.filter(operation => authority.supports(ctx, operation)));
    }
    return { version: 1, ready: authority.ready(ctx), operations, limits: {} };
  };
  const requireOperation = (ctx: AdapterContext, operation: Operation) => {
    if (!descriptor(ctx).operations.includes(operation)) throw capabilityUnsupported();
    requireAuthority(ctx);
  };
  const desired = (operation: "start" | "stop", state: "running" | "stopped") => async (ctx: AdapterContext) => {
    requireOperation(ctx, operation);
    await authority.desired(ctx, state);
  };
  const request = (operation: Intent) => async (ctx: AdapterContext, body?: IntentRequest) => {
    requireOperation(ctx, operation);
    await authority.request(ctx, operation, body);
  };
  return {
    descriptor,
    start: desired("start", "running"),
    stop: desired("stop", "stopped"),
    "power-off": request("power-off"),
    delete: request("delete"),
    park: request("park"),
    restore: request("restore"),
    "park-abort": request("park-abort"),
    "restore-abort": request("restore-abort"),
    "delete-parked": request("delete-parked"),
    abandon: request("abandon"),
  };
}
