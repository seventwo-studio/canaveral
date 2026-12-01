import { createHash, randomBytes } from "node:crypto";
import { request as httpRequest } from "node:http";
import { request as httpsRequest } from "node:https";
import type { ConnectionOptions } from "node:tls";
import type { Duplex } from "node:stream";
import type { Binding } from "../enrollment.ts";
import { captureJournalRefusal } from "../mobile-live.ts";
import { secret, ServiceError } from "../errors.ts";
import { encodeControl, MAX_BINARY_BYTES, SESSION_PROTOCOL, workerError } from "../protocol/session-protocol.ts";
import type { SessionChannel, SessionMessage } from "../protocol/session-protocol.ts";
import { heartbeatOption, SocketPeer } from "../protocol/session-socket.ts";
import type { SessionHeartbeat } from "../protocol/session-socket.ts";

/** Bounded raw-socket client, with default TLS verification and no automatic reconnect.
  * It keeps one bounded read outstanding, so peer pings are answered while the caller is only
 * sending, for example during a native capture. At most one received message waits for
 * `receive()`; once it waits, TCP backpressure applies and pings are answered again only after
 * the caller reads it. Video channels read nothing during capture, so their slot stays empty. */
export class SessionConnection implements SessionChannel {
  private pending: Promise<SessionMessage> | undefined;
  private failure: ServiceError | undefined;
  private readonly timer: NodeJS.Timeout;
  private reading = false;
  private constructor(private readonly peer: SocketPeer, readonly authorized: () => boolean, readonly sessionId: string) {
    this.timer = setInterval(() => { if (!this.allowed()) this.close(); }, 250); this.timer.unref();
    this.readAhead();
  }
  private readAhead(): Promise<SessionMessage> {
    this.pending ??= this.peer.message().then(message => {
      if (!message) throw new ServiceError("Session disconnected; open a new identity without replaying input.", 410, { code: "session_disconnected" });
      if (message.binary) return message.data;
      let value: Record<string, unknown>;
      try { value = JSON.parse(new TextDecoder("utf-8", { fatal: true }).decode(message.data)) as Record<string, unknown>; encodeControl(value); }
      catch { throw new ServiceError("Invalid session control.", 400); }
      return value;
    }).catch(error => { this.failure ??= error instanceof ServiceError ? error : new ServiceError("Session protocol failed; input is not replayed.", 503, { retryable: false }); this.close(); throw this.failure; });
    void this.pending.catch(() => {});
    return this.pending;
  }
  private allowed(): boolean { try { return this.authorized() === true && !this.peer.socket.destroyed && !this.peer.socket.readableEnded; } catch { return false; } }
  /** False once the controller ends the pair (for example on revocation) or authority lapses. */
  get open(): boolean { return !this.failure && this.allowed(); }
  private check(): void { if (this.failure) throw this.failure; if (!this.allowed()) throw new ServiceError("Session authorization or connection ended.", 410, { code: "session_disconnected", retryable: false }); }
  static async connect(origin: string, path: string, token: string, options: { authorized?: () => boolean; binding?: Binding; ca?: ConnectionOptions["ca"]; heartbeat?: SessionHeartbeat; onUnclaimed?: () => void } = {}): Promise<SessionConnection> {
    let url: URL; try { url = new URL(origin); } catch { throw new ServiceError("Invalid session origin.", 400); }
    if (!["http:", "https:"].includes(url.protocol) || url.username || url.password || url.pathname !== "/" || url.search || url.hash || !/^\/v1\/(?:(hosts|leases)\/[0-9a-f-]+\/(?:sessions|tunnels)|(hosts|machines)\/[0-9a-f-]+\/(?:video-sessions|display-sessions|terminal-sessions|live-views)|leases\/[0-9a-f-]+\/(?:video-sessions|live-views))\/[0-9a-f-]+\/[0-9a-f-]+$/.test(path)) throw new ServiceError("Invalid session origin or attachment path.", 400);
    secret(token);
    const allowed = options.authorized ?? (() => true), heartbeat = heartbeatOption(options.heartbeat);
    if (!allowed()) { options.onUnclaimed?.(); throw new ServiceError("Session authorization ended.", 410); }
    const key = randomBytes(16).toString("base64"), expected = createHash("sha1").update(key + "258EAFA5-E914-47DA-95CA-C5AB0DC85B11").digest("base64");
    const socket = await new Promise<Duplex>((resolve, reject) => {
      const req = (url.protocol === "https:" ? httpsRequest : httpRequest)(url, { method: "GET", path, agent: false, timeout: 20_000,
        ...(options.ca === undefined ? {} : { ca: options.ca }), rejectUnauthorized: true,
        headers: { Authorization: "Bearer " + token, Connection: "Upgrade", Upgrade: "websocket", "Sec-WebSocket-Version": "13", "Sec-WebSocket-Key": key, "Sec-WebSocket-Protocol": SESSION_PROTOCOL,
          ...(options.binding ? { "x-canaveral-controller-id": options.binding.controllerId, "x-canaveral-runner-generation": String(options.binding.generation), "x-canaveral-incarnation-id": options.binding.incarnationId } : {}) } });
      const timer = setTimeout(() => req.destroy(new Error("deadline")), 20_000);
      req.once("upgrade", (response, stream, head) => {
        clearTimeout(timer);
        if (response.statusCode !== 101 || response.headers["sec-websocket-accept"] !== expected || response.headers["sec-websocket-protocol"] !== SESSION_PROTOCOL || response.headers["sec-websocket-extensions"] !== undefined || head.length > MAX_BINARY_BYTES + 14 || !allowed()) {
          stream.destroy(); reject(new ServiceError("Session upgrade was not accepted.", 409)); return;
        }
        stream.pause(); if (head.length) stream.unshift(head); resolve(stream);
      });
      req.once("response", response => {
        clearTimeout(timer); response.destroy();
        // Capture brokers return these authentication and identity refusals
        // before claiming a peer, including in v0.7.1. EOF and other statuses
        // can occur after a durable claim, so they cannot prove non-attachment.
        if ([401, 403, 404].includes(response.statusCode ?? 0)) options.onUnclaimed?.();
        reject(response.statusCode === 409 && response.headers["x-canaveral-error"] === "capture_journal_uncertain"
          ? captureJournalRefusal() : new ServiceError("Session upgrade rejected.", response.statusCode ?? 503));
      });
      req.once("error", () => { clearTimeout(timer); reject(new ServiceError("Session connection failed; no input is automatically replayed.", 503, { retryable: false })); });
      req.end();
    });
    return new SessionConnection(new SocketPeer(socket, false, heartbeat), allowed, path.split("/")[5]!);
  }
  async sendControl(value: Record<string, unknown>): Promise<void> { this.check(); await this.peer.send(Buffer.from(encodeControl(value))); this.check(); }
  async sendBytes(value: Uint8Array): Promise<void> {
    this.check(); if (!(value instanceof Uint8Array) || value.byteLength > MAX_BINARY_BYTES) throw new ServiceError("Session binary messages must fit 64 KiB.", 400);
    await this.peer.send(value, 2); this.check();
  }
  async receive(timeoutSeconds = 30): Promise<SessionMessage | null> {
    this.check();
    if (this.reading) throw new ServiceError("Concurrent session reads are not permitted.", 409);
    if (!Number.isFinite(timeoutSeconds) || timeoutSeconds < 0 || timeoutSeconds > 120) throw new ServiceError("Invalid session receive timeout.", 400);
    this.reading = true;
    let timer: NodeJS.Timeout | undefined;
    try {
      const value = await Promise.race([this.readAhead(), new Promise<null>(resolve => { timer = setTimeout(() => resolve(null), timeoutSeconds * 1000); })]);
      if (value !== null) {
        this.pending = undefined; this.check();
        if (!(value instanceof Uint8Array)) this.failure = workerError(value, this.sessionId);
        if (!this.failure) this.readAhead();
      }
      return value;
    } finally { if (timer) clearTimeout(timer); this.reading = false; }
  }
  close(): void { clearInterval(this.timer); this.peer.close(); }
}
