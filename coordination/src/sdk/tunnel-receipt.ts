import { identifier, record } from '../protocol/sdk-session.ts';
import { tunnelIntent } from '../tunnel-relay.ts';
import type { Tunnel } from './tunnel.ts';

const STATES = ['pending', 'attaching', 'ready', 'closed', 'expired', 'revoked', 'disconnected'];
export function tunnelReceipt(value: unknown): Tunnel {
  if (!record(value) || typeof value.member !== 'string' || !value.member || !tunnelIntent(value.direction, value.devicePort, value.idleSeconds) || value.capability !== 'tunnel' ||
      value.protocol !== 'canaveral-session-v1' || !STATES.includes(String(value.state)) || typeof value.mappingRemoved !== 'boolean' ||
      !record(value.limits) || !Number.isSafeInteger(value.limits.connections) || !Number.isSafeInteger(value.limits.windowBytes)) throw new Error('tunnel');
  identifier(value.id); identifier(value.leaseId); identifier(value.generation);
  return value as unknown as Tunnel;
}
