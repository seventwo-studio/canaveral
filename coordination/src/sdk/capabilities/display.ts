import { validateVideoOptions } from "../../protocol/capabilities/video-options.ts";
import type { DisplayLiveRequest, DisplayRecordRequest, SessionOpenRequest } from "../../protocol/capabilities/adapters.ts";
import type { TargetRef } from "../../protocol/capabilities/target.ts";
import { sessions } from "./sessions.ts";
import { TargetTransport } from "./transport.ts";
import type { TargetClientOptions } from "./transport.ts";
export type { DisplayLiveRequest, DisplayRecordRequest, ScreenshotResult } from "../../protocol/capabilities/adapters.ts";

export function display(options: TargetClientOptions | TargetTransport) {
  const client = TargetTransport.from(options);
  return {
    screenshot: (target: TargetRef, request: SessionOpenRequest) => client.queued(target, "display/screenshot", "screenshot", request),
    sessions: sessions<SessionOpenRequest>(client, "display/sessions", ["display"]),
    live: sessions<DisplayLiveRequest>(client, "display/live", ["live"]),
    recordings: sessions<DisplayRecordRequest>(client, "display/recordings", ["video"], validateVideoOptions),
  };
}
