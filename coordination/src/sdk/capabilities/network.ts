import { ConsumerConfigurationError } from "../consumer-client.ts";
import { tunnelReceipt } from "../tunnel-receipt.ts";
import { tunnelIntent } from "../../tunnel-relay.ts";
import type { TunnelRequest } from "../../protocol/capabilities/adapters.ts";
import type { TargetRef } from "../../protocol/capabilities/target.ts";
import { identifier } from "../../protocol/sdk-session.ts";
import { TargetTransport, targetMatches, targetRecord } from "./transport.ts";
import type { TargetClientOptions } from "./transport.ts";
import type { Tunnel } from "../tunnel.ts";
export type { TunnelRequest } from "../../protocol/capabilities/adapters.ts";
export type { Tunnel } from "../tunnel.ts";

const route = "network/tunnels";
function boundTunnel(value: unknown, target: TargetRef, id?: string): Tunnel {
  const tunnel = tunnelReceipt(value);
  if (!targetMatches(targetRecord(tunnel), target) || (id !== undefined && tunnel.id !== id)) throw new TypeError("Invalid tunnel binding.");
  return tunnel;
}

export function network(options: TargetClientOptions | TargetTransport) {
  const client = TargetTransport.from(options);
  async function read(target: TargetRef, tunnelId: string, close = false) {
    const id = identifier(tunnelId);
    return (await client.call(target, `${route}/${id}${close ? "/close" : ""}`, close ? "POST" : "GET", close ? {} : undefined,
      value => boundTunnel(value, target, id), id)).value;
  }
  return {
    async create(target: TargetRef, request: TunnelRequest) {
      const id = identifier(request.id), intent = tunnelIntent(request.direction, request.devicePort, request.idleSeconds);
      if (!intent || Object.keys(request).some(key => !["id", "direction", "devicePort", "idleSeconds"].includes(key))) {
        throw new ConsumerConfigurationError("Invalid tunnel request.", "invalid_request");
      }
      const { value: tunnel, created } = await client.call(target, route, "POST", { ...request, id }, value => {
        const result = boundTunnel(value, target, id);
        if (result.direction !== intent.direction || result.devicePort !== intent.devicePort || result.idleSeconds !== intent.idleSeconds) throw new TypeError("Invalid tunnel intent.");
        return result;
      }, id);
      return { created, tunnel };
    },
    inspect: (target: TargetRef, id: string) => read(target, id),
    close: (target: TargetRef, id: string) => read(target, id, true),
    async list(target: TargetRef) {
      return (await client.call(target, route, "GET", undefined, value => {
        const { tunnels } = targetRecord(value);
        if (!Array.isArray(tunnels)) throw new TypeError("Invalid tunnel list.");
        return tunnels.map(tunnel => boundTunnel(tunnel, target));
      })).value;
    },
    async attach(target: TargetRef, tunnel: Tunnel) {
      try { boundTunnel(tunnel, target); }
      catch { throw new ConsumerConfigurationError("Tunnel must belong to this target and protocol."); }
      return client.attach(target, route, tunnel.id, tunnel.generation);
    },
  };
}
