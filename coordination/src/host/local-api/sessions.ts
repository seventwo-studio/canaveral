import { createHash, randomUUID } from "node:crypto";
import type { IncomingMessage } from "node:http";
import type { Duplex } from "node:stream";
import { isDeepStrictEqual } from "node:util";
import { ServiceError } from "../../errors.ts";
import type { AdapterContext, CapabilityAdapters } from "../../protocol/capabilities/adapters.ts";
import type { CapabilityName } from "../../protocol/capabilities/names.ts";
import type { StreamSessionView } from "../../protocol/capabilities/stream-session.ts";
import { capabilityUnsupported } from "../../protocol/capabilities/errors.ts";
import { SocketPeer } from "../../protocol/session-socket.ts";
import { encodeControl, exact, SESSION_PROTOCOL, validateRelayMessage, type RelayCapability, type SessionChannel } from "../../protocol/session-protocol.ts";
import { uuid } from "../../protocol/transfers.ts";
import { adapterMethod, boundedInteger } from "./requests.ts";
import { countHeader, notFound, type LocalReply } from "./server.ts";

export interface SessionSpec {
  capability: CapabilityName;
  operation: string;
  relay: RelayCapability;
  lifetime: number;
  idle?: number;
  exclusive?: boolean;
  fields?: Record<string, unknown>;
  resource?(view: StreamSessionView): Record<string, unknown>;
  onEnd?(): void;
  call(ctx: AdapterContext, channel: SessionChannel): Promise<void>;
}
export function localSessionSpec(adapters: Partial<CapabilityAdapters>, family: string, value: Record<string, unknown>): SessionSpec {
  const id = uuid(value.id);
  if (family === "terminal/sessions" && adapters.terminal) {
    exact(value, ["id"], ["cols", "rows"]);
    const dimensions = { ...(value.cols === undefined ? {} : { cols: boundedInteger(value.cols, 1, 500) }),
      ...(value.rows === undefined ? {} : { rows: boundedInteger(value.rows, 1, 500) }) };
    const open = adapterMethod(adapters.terminal, "open");
    return { capability: "terminal", operation: "open", relay: "pty", lifetime: 3600, idle: 300, fields: { reconnect: false },
      call: (ctx, channel) => open(ctx, { id, ...dimensions }, channel) };
  }
  if (family === "display/sessions" && adapters.display) {
    exact(value, ["id"]);
    const view = adapterMethod(adapters.display, "view");
    return { capability: "display", operation: "view", relay: "display", lifetime: 3600, idle: 300,
      call: (ctx, channel) => view(ctx, { id }, channel) };
  }
  if (family === "display/live" && adapters.display) {
    exact(value, ["id"], ["ttlSeconds"]);
    const ttlSeconds = boundedInteger(value.ttlSeconds ?? 60, 10, 120);
    const live = adapterMethod(adapters.display, "live");
    return { capability: "display", operation: "live", relay: "live", lifetime: ttlSeconds, exclusive: true,
      call: (ctx, channel) => live(ctx, { id, ttlSeconds }, channel) };
  }
  if (family === "display/recordings" && adapters.display) {
    exact(value, ["id", "fps", "durationSeconds", "bitRate"]);
    const fps = boundedInteger(value.fps, 30, 30) as 30;
    const durationSeconds = boundedInteger(value.durationSeconds, 1, 180);
    const bitRate = boundedInteger(value.bitRate, 100000, 20000000);
    const record = adapterMethod(adapters.display, "record");
    return { capability: "display", operation: "record", relay: "video", lifetime: durationSeconds + 60, exclusive: true,
      call: (ctx, channel) => record(ctx, { id, fps, durationSeconds, bitRate }, channel) };
  }
  if (family === "network/tunnels" && adapters.network) {
    exact(value, ["id", "direction", "devicePort"], ["idleSeconds"]);
    const { direction } = value;
    if (direction !== "reverse" && direction !== "forward") throw new ServiceError("Invalid tunnel direction.", 400);
    const devicePort = boundedInteger(value.devicePort, direction === "reverse" ? 1024 : 1, 65535);
    if (devicePort === 5555) throw new ServiceError("Invalid device port.", 400);
    const idleSeconds = boundedInteger(value.idleSeconds ?? 600, 10, 3600);
    const tunnel = adapterMethod(adapters.network, "tunnel");
    return { capability: "network", operation: "tunnel", relay: "tunnel", lifetime: 3600, idle: idleSeconds,
      fields: { direction, devicePort, idleSeconds, mappingRemoved: false, limits: { connections: 8, windowBytes: 65536 } },
      call: (ctx, channel) => tunnel(ctx, { id, direction, devicePort, idleSeconds }, channel) };
  }
  throw capabilityUnsupported();
}

function handshake(request: IncomingMessage): string {
  const key = request.headers["sec-websocket-key"];
  if (request.method !== "GET" || request.httpVersion !== "1.1" ||
      ["content-length", "transfer-encoding", "expect", "trailer", "sec-websocket-extensions"].some(header => request.headers[header] !== undefined) ||
      ["upgrade", "connection", "sec-websocket-version", "sec-websocket-key", "sec-websocket-protocol"].some(header => countHeader(request, header) !== 1) ||
      request.headers.upgrade?.toLowerCase() !== "websocket" ||
      !request.headers.connection?.split(",").some(value => value.trim().toLowerCase() === "upgrade") ||
      request.headers["sec-websocket-version"] !== "13" ||
      typeof key !== "string" || !/^[A-Za-z0-9+/]{22}==$/.test(key) ||
      !request.headers["sec-websocket-protocol"]?.split(",").some(value => value.trim() === SESSION_PROTOCOL)) {
    throw new ServiceError("Invalid session WebSocket upgrade.", 400);
  }
  return createHash("sha1").update(key + "258EAFA5-E914-47DA-95CA-C5AB0DC85B11").digest("base64");
}

interface SessionRow {
  view: StreamSessionView;
  owner: string;
  credential: string;
  family: string;
  intent: Record<string, unknown>;
  spec: SessionSpec;
  authorized(): boolean;
  active?: Promise<void>;
  cancel?: AbortController;
  peer?: SocketPeer;
  lastActivity: number;
  finalized?: number;
  persist?(value: Record<string, unknown>): void;
}

export class LocalSessions {
  private readonly rows = new Map<string, SessionRow>();
  private readonly timer: NodeJS.Timeout;
  private closed = false;

  constructor() {
    // The timer does no adapter or network awaits. Recheck even when an adapter is
    // blocked in receive, native I/O or a socket write. Never retain a positive auth cache.
    this.timer = setInterval(() => this.tick(), 100);
    this.timer.unref();
  }

  private value(row: SessionRow): Record<string, unknown> { return row.spec.resource?.(row.view) ?? { ...row.view, ...row.spec.fields }; }

  private live(row: SessionRow): boolean {
    return row.view.state === "pending" || row.view.state === "attaching" || row.view.state === "ready";
  }

  busy(): boolean { return [...this.rows.values()].some(row => this.live(row) || row.active); }

  uses(target: string, owner: string): boolean {
    return [...this.rows.values()].some(row => row.view.target === target && row.owner === owner && (this.live(row) || row.active));
  }

  private end(row: SessionRow, state: StreamSessionView["state"]): void {
    if (!this.live(row)) return;
    row.view.state = state;
    row.finalized = Date.now();
    row.spec.onEnd?.();
    row.cancel?.abort();
    row.peer?.close();
    try { row.persist?.(this.value(row)); } catch { /* The durable admission still refuses attachment after restart. */ }
  }

  private current(row: SessionRow, authorization: () => boolean = row.authorized): boolean {
    if (!this.live(row)) return false;
    const now = Date.now();
    if (this.closed || !authorization() || !row.authorized()) this.end(row, "revoked");
    else if (now >= Date.parse(row.view.authorizationDeadline) ||
        (row.view.state !== "ready" && now >= Date.parse(row.view.attachBefore)) ||
        (row.spec.idle && now - row.lastActivity >= row.spec.idle * 1000)) this.end(row, "expired");
    return this.live(row);
  }

  private tick(): void {
    for (const [id, row] of this.rows) {
      this.current(row);
      if (row.finalized && !row.active && Date.now() - row.finalized >= 300_000) this.rows.delete(id);
    }
  }

  create(target: string, owner: string, credential: string, family: string, intent: Record<string, unknown>,
    spec: SessionSpec, authorized: () => boolean, persist?: SessionRow["persist"]): LocalReply {
    const id = uuid(intent.id), existing = this.rows.get(id);
    if (existing) {
      if (existing.owner !== owner || existing.view.target !== target) throw notFound();
      if (existing.family !== family || !isDeepStrictEqual(existing.intent, { ...intent, id })) throw new ServiceError("Session ID belongs to a different intent.", 409);
      this.current(existing);
      return { status: 200, body: this.value(existing) };
    }
    const now = Date.now(), active = [...this.rows.values()].filter(row => this.current(row) || row.active);
    const targetRows = active.filter(row => row.view.target === target && row.owner === owner);
    if (!authorized() || this.closed) throw new ServiceError("Session authorization ended.", 401);
    if (this.rows.size >= 4096 || active.length >= 16 || targetRows.length >= 4 ||
        active.filter(row => row.credential === credential).length >= 8 ||
        active.filter(row => row.owner === owner).length >= 8 ||
        [...this.rows.values()].filter(row => row.view.target === target && row.owner === owner).length >= 64) {
      throw new ServiceError("Host-local session limit reached.", 429);
    }
    if (spec.exclusive) {
      const capture = targetRows.find(row => row.spec.exclusive);
      if (capture) throw new ServiceError("This target already has active capture work.", 409, {
        code: capture.spec.relay === "live" ? "device_live_view_active" : "device_recording_active",
      });
      if (active.filter(row => row.spec.exclusive).length >= 4) throw new ServiceError("Host-local capture limit reached.", 429);
    }
    const row: SessionRow = { view: {
      id, target, capability: spec.capability, protocol: SESSION_PROTOCOL, generation: randomUUID(), state: "pending",
      createdAt: new Date(now).toISOString(), attachBefore: new Date(now + 30_000).toISOString(),
      authorizationDeadline: new Date(now + spec.lifetime * 1000).toISOString(),
    }, owner, credential, family, intent: { ...intent, id }, spec, authorized, lastActivity: now, ...(persist ? { persist } : {}) };
    this.rows.set(id, row);
    return { status: 201, body: this.value(row) };
  }

  private lookup(target: string, owner: string, family: string, id: string): SessionRow {
    const row = this.rows.get(uuid(id));
    if (!row || row.view.target !== target || row.owner !== owner || row.family !== family) throw notFound();
    return row;
  }

  list(target: string, owner: string, family: string): Record<string, unknown>[] {
    return [...this.rows.values()].filter(row => row.view.target === target && row.owner === owner && row.family === family)
      .map(row => { this.current(row); return this.value(row); });
  }

  view(target: string, owner: string, family: string, id: string, close = false): Record<string, unknown> {
    const row = this.lookup(target, owner, family, id);
    this.current(row);
    if (close) this.end(row, "closed");
    return this.value(row);
  }

  attach(target: string, owner: string, family: string, id: string, generation: string, ctx: AdapterContext,
    request: IncomingMessage, socket: Duplex, head: Buffer): void {
    const row = this.lookup(target, owner, family, id);
    if (row.view.generation !== uuid(generation)) throw notFound();
    if (!this.current(row, ctx.authorized)) throw new ServiceError("Host-local session ended.", 410);
    if (row.view.state !== "pending" || row.active) throw new ServiceError("Host-local session is already attached.", 409);
    const accept = handshake(request);
    const cancel = new AbortController(), peer = new SocketPeer(socket);
    if (head.length) socket.unshift(head);
    row.cancel = cancel;
    row.peer = peer;
    row.view.state = "attaching";
    const authorized = () => this.current(row, ctx.authorized);
    // Attach authorization remains live even when there is no relay traffic.
    const recheck = setInterval(authorized, 100);
    recheck.unref();
    socket.once("close", () => { clearInterval(recheck); this.end(row, "disconnected"); });
    let reading = false, writing = false;
    let pending: ReturnType<SocketPeer["message"]> | undefined;
    const check = () => { if (!authorized()) throw new ServiceError("Host-local session authorization ended.", 410); };
    const send = async (data: Uint8Array, binary: boolean) => {
      check();
      if (writing) throw new ServiceError("Host-local session already has pending output.", 409);
      writing = true;
      try {
        validateRelayMessage(row.spec.relay, "host", data, binary);
        await peer.send(data, binary ? 2 : 1);
        check();
        row.lastActivity = Date.now();
      } finally { writing = false; }
    };
    const channel: SessionChannel = {
      async receive(timeoutSeconds?: number) {
        check();
        if (reading) throw new ServiceError("Host-local session already has a pending read.", 409);
        reading = true;
        let timer: NodeJS.Timeout | undefined;
        try {
          pending ??= peer.message();
          const idle = Symbol();
          const message = timeoutSeconds === undefined ? await pending : await Promise.race([
            pending, new Promise<typeof idle>(resolve => { timer = setTimeout(() => resolve(idle), timeoutSeconds * 1000); }),
          ]);
          check();
          // Short terminal polls must leave an unfinished frame for the next read.
          if (message === idle) return null;
          pending = undefined;
          if (!message) return null;
          row.lastActivity = Date.now();
          return validateRelayMessage(row.spec.relay, "consumer", message.data, message.binary);
        } finally { clearTimeout(timer); reading = false; }
      },
      sendControl: value => send(Buffer.from(encodeControl(value)), false),
      sendBytes: value => send(value, true),
      close: () => this.end(row, "closed"),
    };
    row.active = (async () => {
      try {
        await peer.write(Buffer.from(`HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: ${accept}\r\nSec-WebSocket-Protocol: ${SESSION_PROTOCOL}\r\n\r\n`));
        check();
        row.view.state = "ready";
        await peer.send(Buffer.from(encodeControl({ type: "ready" })));
        check();
        await row.spec.call({ ...ctx, authorized, signal: cancel.signal }, channel);
      } catch {
        this.end(row, authorized() ? "disconnected" : "revoked");
      } finally {
        clearInterval(recheck);
        this.end(row, "closed");
        delete row.active;
      }
    })();
  }

  async close(): Promise<void> {
    this.closed = true;
    clearInterval(this.timer);
    for (const row of this.rows.values()) this.end(row, "closed");
    await Promise.allSettled([...this.rows.values()].flatMap(row => row.active ?? []));
  }
}
