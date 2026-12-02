import { randomBytes } from "node:crypto";
import type { Duplex } from "node:stream";
import { ServiceError } from "../errors.ts";
import { MAX_BINARY_BYTES, MAX_CONTROL_BYTES } from "./session-protocol.ts";

/** Peer liveness: ping every `intervalMs`; drop a peer from which no frame arrived for
 * `timeoutMs`. Any received frame counts, so a pong queued behind media still in socket
 * buffers does not drop a peer whose stream is merely slow to drain. Only tests shorten
 * it. A peer answers pings only while a read is outstanding. */
export interface SessionHeartbeat { intervalMs: number; timeoutMs: number }
export const SESSION_HEARTBEAT: Readonly<SessionHeartbeat> = Object.freeze({ intervalMs: 10_000, timeoutMs: 30_000 });
export function heartbeatOption(value: SessionHeartbeat | undefined): SessionHeartbeat {
  if (value === undefined) return SESSION_HEARTBEAT;
  if (!Number.isSafeInteger(value.intervalMs) || !Number.isSafeInteger(value.timeoutMs) || value.intervalMs < 10 || value.timeoutMs <= value.intervalMs) throw new ServiceError("Invalid session heartbeat.", 400);
  return { intervalMs: value.intervalMs, timeoutMs: value.timeoutMs };
}
/** One assembled input message and one pending socket write per direction. No retry/reconnect.
 * Ping and pong frames have their own small queue, so they never fail on, or wait for
 * queue space behind, a continuous media stream; all frames still serialize through one
 * writer, so bytes already written are sent first. */
export class SocketPeer {
  private writer: Promise<void> = Promise.resolve();
  private queued = 0;
  private controlQueued = 0;
  private lastFrame = Date.now();
  private lastPing = Date.now();
  private timer: NodeJS.Timeout;
  constructor(readonly socket: Duplex, readonly server = true, heartbeat: SessionHeartbeat = SESSION_HEARTBEAT, readonly writeDeadline = 30_000) {
    socket.on("error", () => {});
    this.timer = setInterval(() => {
      if (Date.now() - this.lastFrame >= heartbeat.timeoutMs) { this.close(); return; }
      if (!this.controlQueued && Date.now() - this.lastPing >= heartbeat.intervalMs) {
        this.lastPing = Date.now(); void this.send(Buffer.from("canaveral"), 9).catch(() => this.close());
      }
    }, Math.min(500, Math.max(5, Math.floor(heartbeat.intervalMs / 4))));
    this.timer.unref();
    socket.once("close", () => clearInterval(this.timer));
  }
  close(): void { clearInterval(this.timer); this.socket.destroy(); }
  async read(size: number): Promise<Buffer> {
    const result = Buffer.alloc(size); let offset = 0;
    while (offset < size) {
      if (this.socket.destroyed || this.socket.readableEnded) throw new ServiceError("Session disconnected.", 410, { code: "session_disconnected" });
      const part = this.socket.read(Math.min(size - offset, this.socket.readableLength || size - offset)) as Buffer | null;
      if (part) { part.copy(result, offset); offset += part.length; continue; }
      await new Promise<void>((resolve, reject) => {
        const done = (): void => { cleanup(); resolve(); };
        const ended = (): void => { cleanup(); reject(new ServiceError("Session disconnected.", 410)); };
        const cleanup = (): void => { this.socket.off("readable", done); this.socket.off("close", ended); this.socket.off("end", ended); this.socket.off("error", ended); };
        this.socket.once("readable", done); this.socket.once("close", ended); this.socket.once("end", ended); this.socket.once("error", ended);
      });
    }
    return result;
  }
  async send(data: Uint8Array, opcode = 1): Promise<void> {
    const control = opcode >= 8;
    if (this.socket.destroyed || (control ? this.controlQueued : this.queued) >= 2) throw new ServiceError("Session output is blocked or disconnected.", 410);
    if (control) this.controlQueued++; else this.queued++;
    const previous = this.writer;
    let release!: () => void;
    this.writer = new Promise<void>(resolve => { release = resolve; });
    await previous;
    try {
      const length = data.byteLength;
      const header = Buffer.alloc(length < 126 ? 2 : length <= 65535 ? 4 : 10);
      header[0] = 0x80 | opcode;
      if (length < 126) header[1] = length;
      else if (length <= 65535) { header[1] = 126; header.writeUInt16BE(length, 2); }
      else { header[1] = 127; header.writeBigUInt64BE(BigInt(length), 2); }
      if (this.server) await this.write(Buffer.concat([header, data]));
      else {
        header[1] = header[1]! | 128;
        const mask = randomBytes(4), payload = Buffer.from(data);
        for (let i = 0; i < payload.length; i++) payload[i] = payload[i]! ^ mask[i % 4]!;
        await this.write(Buffer.concat([header, mask, payload]));
      }
    } finally { if (control) this.controlQueued--; else this.queued--; release(); }
  }
  async write(data: Uint8Array): Promise<void> {
    await new Promise<void>((resolve, reject) => {
      const timer = setTimeout(() => { this.close(); finish(new ServiceError("Session output remained blocked; delivery is uncertain.", 408, { retryable: false, outcome: "unknown" })); }, this.writeDeadline);
      const closed = (): void => finish(new ServiceError("Session disconnected during output.", 410));
      const finish = (error?: Error | null): void => { clearTimeout(timer); this.socket.off("close", closed); error ? reject(error) : resolve(); };
      this.socket.once("close", closed);
      this.socket.write(data, error => finish(error));
    });
  }
  async message(): Promise<{ binary: boolean; data: Uint8Array } | null> {
    let kind = 0, size = 0;
    const assembled = Buffer.alloc(MAX_BINARY_BYTES);
    for (;;) {
      const h = await this.read(2), opcode = h[0]! & 15, final = !!(h[0]! & 128);
      if ((h[0]! & 112) || !!(h[1]! & 128) !== this.server) throw new ServiceError("Invalid masked session frame.", 400);
      let length = h[1]! & 127;
      if (length === 126) { length = (await this.read(2)).readUInt16BE(); if (length < 126) throw new ServiceError("Noncanonical session frame.", 400); }
      else if (length === 127) {
        const n = (await this.read(8)).readBigUInt64BE();
        if (n < 65536n || n > BigInt(MAX_BINARY_BYTES)) throw new ServiceError("Session frame exceeds its budget.", 400);
        length = Number(n);
      }
      if (![0, 1, 2, 8, 9, 10].includes(opcode) || (opcode >= 8 && (!final || length > 125))) throw new ServiceError("Unsupported session frame.", 400);
      if (opcode < 8) {
        if (opcode === 0 ? kind === 0 : kind !== 0) throw new ServiceError("Invalid fragmented session message.", 400);
        if (opcode !== 0) kind = opcode;
        if (size + length > (kind === 1 ? MAX_CONTROL_BYTES : MAX_BINARY_BYTES)) throw new ServiceError("Session message exceeds its budget.", 400);
      }
      const mask = this.server ? await this.read(4) : undefined, data = await this.read(length);
      this.lastFrame = Date.now();
      if (mask) for (let i = 0; i < length; i++) data[i] = data[i]! ^ mask[i % 4]!;
      if (opcode === 8) return null;
      if (opcode === 9) { await this.send(data, 10); continue; }
      if (opcode === 10) continue;
      data.copy(assembled, size); size += length;
      if (final) return { binary: kind === 2, data: assembled.subarray(0, size) };
    }
  }
}
