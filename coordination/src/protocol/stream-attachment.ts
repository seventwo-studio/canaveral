import type { IncomingMessage } from "node:http";
import type { Duplex } from "node:stream";

export type Authorization = () => Promise<boolean>;

/** Native WebSocket adapters own protocol framing and must fence every received message
 * and every write with authorized(), including after blocking I/O; a message is fenced
 * once complete, before it is acted on. The gateway also cancels idle
 * transports on revocation. No native adapter is installed by default. */
export interface StreamAttachment {
  machineId: string; sessionId: string | undefined; request: IncomingMessage;
  socket: Duplex; head: Buffer; authorized: Authorization; signal: AbortSignal;
}
