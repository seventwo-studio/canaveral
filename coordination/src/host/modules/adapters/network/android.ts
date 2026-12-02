import { ServiceError } from "../../../../errors.ts";
import type { AdapterContext, NetworkAdapter } from "../../../../protocol/capabilities/adapters.ts";
import { capabilityUnsupported } from "../../../../protocol/capabilities/errors.ts";
import { uuid } from "../../../../protocol/transfers.ts";
import type { AndroidProvider } from "../../../../providers/android.ts";
import { tunnelIntent } from "../../../../tunnel-relay.ts";
import { requireAuthority } from "../authority.ts";
import { mobileTarget } from "../operations.ts";

/** The existing tunnel session owner journals mapping installation and cleanup.
 * Its list binding must return only the authenticated lease member's sessions. */
export type TunnelSessions = Pick<NetworkAdapter, "tunnel" | "list"> & { offered(ctx: AdapterContext): boolean };

export function androidNetwork(provider: Pick<AndroidProvider, "config"> & Partial<Pick<AndroidProvider, "openTunnel">>, sessions: TunnelSessions): NetworkAdapter {
  const descriptor: NetworkAdapter["descriptor"] = ctx => ({
    version: 1, ready: ctx.machine.ready === true,
    operations: mobileTarget("android", ctx) && ctx.machine.lease && provider.config.leaseTunnelProtocol === 1 && sessions.offered(ctx)
      ? [...(typeof provider.openTunnel === "function" ? ["tunnel" as const] : []), ...(sessions.list ? ["list" as const] : [])] : [],
    limits: { devicePort: 65535, idleSeconds: 3600 },
  });
  return {
    descriptor,
    async tunnel(ctx, request, channel) {
      if (!descriptor(ctx).operations.includes("tunnel")) throw capabilityUnsupported();
      requireAuthority(ctx);
      const intent = tunnelIntent(request.direction, request.devicePort, request.idleSeconds);
      if (!intent) throw new ServiceError("Invalid lease tunnel intent.", 400);
      if (!sessions.tunnel) throw capabilityUnsupported();
      await sessions.tunnel(ctx, { id: uuid(request.id), ...intent }, channel);
    },
    async list(ctx) {
      if (!descriptor(ctx).operations.includes("list")) throw capabilityUnsupported();
      requireAuthority(ctx);
      const views = await sessions.list!(ctx);
      requireAuthority(ctx);
      return views;
    },
  };
}
