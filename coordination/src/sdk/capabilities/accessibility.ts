import type { AccessibilityActionRequest, SessionOpenRequest } from "../../protocol/capabilities/adapters.ts";
import type { TargetRef } from "../../protocol/capabilities/target.ts";
import { TargetTransport } from "./transport.ts";
import type { TargetClientOptions } from "./transport.ts";
export type { AccessibilityActionRequest, AccessibilitySnapshot, NativeHierarchy } from "../../protocol/capabilities/adapters.ts";

export function accessibility(options: TargetClientOptions | TargetTransport) {
  const client = TargetTransport.from(options);
  return {
    tree: (target: TargetRef, request: SessionOpenRequest) => client.queued(target, "accessibility/tree", "accessibility", request),
    raw: (target: TargetRef, request: SessionOpenRequest) => client.queued(target, "accessibility/raw", "hierarchy", request),
    act: (target: TargetRef, request: AccessibilityActionRequest & SessionOpenRequest) => client.queued(target, "accessibility/act", "accessibility-action", request),
  };
}
