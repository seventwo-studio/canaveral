import type { TapRequest, SwipeRequest, TextRequest, KeyRequest, RotateRequest, LocationRequest, SessionOpenRequest } from "../../protocol/capabilities/adapters.ts";
import type { TargetRef } from "../../protocol/capabilities/target.ts";
import { TargetTransport } from "./transport.ts";
import type { TargetClientOptions } from "./transport.ts";
export type { TapRequest, SwipeRequest, TextRequest, KeyRequest, RotateRequest, LocationRequest } from "../../protocol/capabilities/adapters.ts";

export function input(options: TargetClientOptions | TargetTransport) {
  const client = TargetTransport.from(options);
  return {
    tap: (target: TargetRef, request: TapRequest & SessionOpenRequest) => client.queued(target, "input/tap", "tap", request),
    swipe: (target: TargetRef, request: SwipeRequest & SessionOpenRequest) => client.queued(target, "input/swipe", "swipe", request),
    text: (target: TargetRef, request: TextRequest & SessionOpenRequest) => client.queued(target, "input/text", "text", request),
    key: (target: TargetRef, request: KeyRequest & SessionOpenRequest) => client.queued(target, "input/key", "key", request),
    rotate: (target: TargetRef, request: RotateRequest & SessionOpenRequest) => client.queued(target, "input/rotate", "rotate", request),
    location: (target: TargetRef, request: LocationRequest & SessionOpenRequest) => client.queued(target, "input/location", "location", request),
  };
}
