import { createHash } from "node:crypto";
import { identifier } from "../consumers.ts";
import { object, ServiceError } from "../errors.ts";
import { LIVE_HOST_END_REASONS, MAX_LIVE_INIT_BYTES, MAX_LIVE_SEGMENT_BYTES, captureConflict, captureJournalRefusal, captureCleanupUnproven } from "../mobile-live.ts";
import { TUNNEL_RESET_REASONS, TUNNEL_WINDOW_BYTES } from "../tunnel-relay.ts";

export const SESSION_PROTOCOL = "canaveral-session-v1";
export const MAX_CONTROL_BYTES = 16_384;
export const MAX_BINARY_BYTES = 65_536;
export const INSPECTION_SCHEMA = "canaveral-accessibility-v1";
export const MAX_INSPECTION_BYTES = 6 * 1_048_576;
export const MAX_INSPECTION_NODES = 2_000;
export type SessionCapability = "pty" | "display" | "upload" | "download" | "accessibility";
export type RelayCapability = SessionCapability | 'video' | 'live' | 'tunnel';
export type SessionSide = "host" | "consumer";
export type SessionMessage = Record<string, unknown> | Uint8Array;
export interface SessionChannel {
  receive(timeoutSeconds?: number): Promise<SessionMessage | null>;
  sendControl(value: Record<string, unknown>): Promise<void>;
  sendBytes(value: Uint8Array): Promise<void>;
  close(): void;
}
export function exact(value: unknown, required: readonly string[], optional: readonly string[] = []): Record<string, unknown> {
  const v = object(value);
  if (required.some(k => !Object.hasOwn(v, k)) || Object.keys(v).some(k => !required.includes(k) && !optional.includes(k)))
    throw new ServiceError("Invalid session control fields.", 400);
  return v;
}
export function transferLength(value: unknown): number {
  if (typeof value !== "number" || !Number.isSafeInteger(value) || value < 0) throw new ServiceError("Invalid transfer length.", 400);
  return value;
}
function finite(value: unknown): value is number { return typeof value === "number" && Number.isFinite(value); }
export function sessionString(value: unknown, maximum = 4096): string {
  if (typeof value !== "string" || !value.trim() || value.includes("\0") || Array.from(value).length > maximum || /[\uD800-\uDBFF](?![\uDC00-\uDFFF])|(?<![\uD800-\uDBFF])[\uDC00-\uDFFF]/u.test(value))
    throw new ServiceError("Invalid session string.", 400);
  return value;
}
export function encodeControl(value: unknown): string {
  object(value);
  let data: string;
  try {
    data = JSON.stringify(value, (_key, item: unknown) => {
      if (typeof item === "number" && !Number.isFinite(item)) throw new Error();
      if (typeof item === "undefined" || typeof item === "function" || typeof item === "symbol") throw new Error();
      return item;
    });
  } catch { throw new ServiceError("Session control is not finite JSON.", 400); }
  if (Buffer.byteLength(data, "utf8") > MAX_CONTROL_BYTES) throw new ServiceError("Session control exceeds 16 KiB.", 400);
  return data;
}
/** Relay checks preserve worker-owned schemas. Ready may only originate in the broker. */
export function validateRelayMessage(capability: RelayCapability, side: SessionSide, data: Uint8Array, binary: boolean): SessionMessage {
  if (data.byteLength > (binary ? MAX_BINARY_BYTES : MAX_CONTROL_BYTES)) throw new ServiceError("Session message exceeds its budget.", 400);
  if (binary) {
    // Tunnel bytes flow both ways: a four-byte stream number and at least one payload byte.
    if (capability === 'tunnel' && data.byteLength < 5) throw new ServiceError("Tunnel data needs a stream number and payload.", 400);
    if ((capability === "pty" && side === "consumer") || (capability === "upload" && side === "host") ||
        ((capability === "download" || capability === "accessibility" || capability === 'video' || capability === 'live') && side === "consumer"))
      throw new ServiceError("Binary payload is not valid in this session direction.", 400);
    return data;
  }
  let value: Record<string, unknown>;
  try { value = object(JSON.parse(new TextDecoder("utf-8", { fatal: true }).decode(data))); }
  catch { throw new ServiceError("Invalid session control.", 400); }
  if (value.type === "ready") throw new ServiceError("Ready is reserved to the broker.", 400);
  // JSON permits exponents that overflow IEEE-754 even though NaN/Infinity literals are forbidden.
  encodeControl(value);
  if (capability === 'video') {
    if (side === 'consumer') { const v = exact(value, ['type']); if (v.type !== 'ack') throw new ServiceError('Video consumers may only acknowledge completion.', 400); }
    else if (value.type === 'video') {
      const v = exact(value, ['type','mediaType','codec','fps']);
      if (v.mediaType !== 'video/mp4' || v.codec !== 'avc1' || v.fps !== 30) throw new ServiceError('Invalid video metadata.', 400);
    } else if (value.type === 'finish') {
      const v = exact(value, ['type','bytes','sha256','cleaned']);
      if (!Number.isSafeInteger(v.bytes) || Number(v.bytes) < 1 || Number(v.bytes) > 512 * 1024 * 1024 || typeof v.sha256 !== 'string' || !/^[a-f0-9]{64}$/.test(v.sha256) || v.cleaned !== true) throw new ServiceError('Invalid video completion.', 400);
    } else if (value.type === 'error') {
      const v = exact(value, ['type','code','message','outcome']);
      if (typeof v.code !== 'string' || !Object.hasOwn(WORKER_MESSAGES, v.code) || typeof v.message !== 'string' || v.outcome !== 'unknown') throw new ServiceError('Invalid video worker error.', 400);
    } else throw new ServiceError('Invalid video control.', 400);
  }
  if (capability === 'live') {
    const count = (v: unknown, maximum: number, minimum = 0) => typeof v === 'number' && Number.isSafeInteger(v) && v >= minimum && v <= maximum;
    // A viewer's only message renews its view; the broker answers it and never relays it.
    if (side === 'consumer') { const v = exact(value, ['type']); if (v.type !== 'renew') throw new ServiceError('Live viewers may only renew their view.', 400); }
    else if (value.type === 'live') {
      const v = exact(value, ['type','mediaType','codec','fps']);
      if (v.mediaType !== 'video/mp4' || v.codec !== 'avc1' || v.fps !== 30) throw new ServiceError('Invalid live metadata.', 400);
    } else if (value.type === 'init') {
      const v = exact(value, ['type','epoch','bytes']);
      if (!count(v.epoch, Number.MAX_SAFE_INTEGER) || !count(v.bytes, MAX_LIVE_INIT_BYTES, 16)) throw new ServiceError('Invalid live initialization segment.', 400);
    } else if (value.type === 'segment') {
      const v = exact(value, ['type','epoch','sequence','keyframe','bytes']);
      if (!count(v.epoch, Number.MAX_SAFE_INTEGER) || !count(v.sequence, Number.MAX_SAFE_INTEGER) || typeof v.keyframe !== 'boolean' || !count(v.bytes, MAX_LIVE_SEGMENT_BYTES, 16)) throw new ServiceError('Invalid live media segment.', 400);
    } else if (value.type === 'end') {
      const v = exact(value, ['type','reason']);
      if (!(LIVE_HOST_END_REASONS as readonly unknown[]).includes(v.reason)) throw new ServiceError('Invalid live end reason.', 400);
    } else if (value.type === 'error') {
      const v = exact(value, ['type','code','message','outcome']);
      if (typeof v.code !== 'string' || !Object.hasOwn(WORKER_MESSAGES, v.code) || typeof v.message !== 'string' || v.outcome !== 'unknown') throw new ServiceError('Invalid live worker error.', 400);
    } else throw new ServiceError('Invalid live control.', 400);
  }
  if (capability === 'tunnel') tunnelControl(value, side);
  return value;
}
/** Tunnel controls carry stream numbers only. No control names a destination, so neither peer
 * can steer the other's endpoint; which side may open streams is checked by the broker. */
function tunnelControl(value: Record<string, unknown>, side: SessionSide): void {
  const invalid = (): never => { throw new ServiceError('Invalid tunnel control.', 400); };
  const stream = (v: Record<string, unknown>): void => { if (!Number.isSafeInteger(v.stream) || Number(v.stream) < 1 || Number(v.stream) > 0xffff_ffff) invalid(); };
  switch (value.type) {
    case 'tunnel': {
      const v = exact(value, ['type', 'direction', 'devicePort']);
      if (side !== 'host' || !['reverse', 'forward'].includes(v.direction as string) || !Number.isSafeInteger(v.devicePort) || Number(v.devicePort) < 1 || Number(v.devicePort) > 65535) invalid();
      return;
    }
    case 'error': {
      const v = exact(value, ['type', 'code', 'message', 'outcome']);
      if (side !== 'host' || typeof v.code !== 'string' || !Object.hasOwn(WORKER_MESSAGES, v.code) || typeof v.message !== 'string' || v.outcome !== 'unknown') invalid();
      return;
    }
    case 'open': case 'accept': case 'end': stream(exact(value, ['type', 'stream'])); return;
    case 'credit': {
      const v = exact(value, ['type', 'stream', 'bytes']); stream(v);
      if (!Number.isSafeInteger(v.bytes) || Number(v.bytes) < 1 || Number(v.bytes) > TUNNEL_WINDOW_BYTES) invalid();
      return;
    }
    case 'reset': {
      const v = exact(value, ['type', 'stream', 'reason']); stream(v);
      if (!(TUNNEL_RESET_REASONS as readonly unknown[]).includes(v.reason)) invalid();
      return;
    }
    default: invalid();
  }
}
export const WORKER_MESSAGES: Readonly<Record<string, string>> = {
  capture_journal_uncertain: captureJournalRefusal().message,
  capture_cleanup_unproven: captureCleanupUnproven().message,
  device_live_view_active: captureConflict('live').message,
  device_recording_active: captureConflict('record').message,
  capability_unsupported: "This worker does not support the requested access capability. Inspect the session before choosing another environment.",
  display_capture_unavailable: "The device screen could not be captured.",
  session_incomplete: "Access ended without confirmed completion. Inspect before retrying.",
  upload_publication_uncertain: "Upload publication may have occurred. Inspect the destination before retrying.",
  tunnel_mapping_failed: "The device port mapping could not be created; the device port may be in use. Inspect the tunnel before opening another.",
  tunnel_mapping_lost: "The device port mapping disappeared, for example because the adb server or the device transport restarted. The tunnel ended; open a new one.",
  tunnel_open_rate: "Connections kept arriving faster than the tunnel's open rate. The tunnel ended; open a new one once the client behaves.",
};
export function workerError(value: unknown, requestId?: string): (ServiceError & { requestId?: string }) | undefined {
  if (!value || typeof value !== "object" || (value as Record<string, unknown>).type !== "error") return undefined;
  const v = value as Record<string, unknown>;
  const valid = Object.keys(v).sort().join() === "code,message,outcome,type" && typeof v.code === "string" &&
    Object.hasOwn(WORKER_MESSAGES, v.code) && typeof v.message === "string" && v.outcome === "unknown";
  const e: ServiceError & { requestId?: string } = new ServiceError(valid ? WORKER_MESSAGES[v.code as string]! : "Invalid worker error control; completion was not confirmed.", 409,
    { code: valid ? v.code as string : "session_protocol_error", retryable: false, outcome: "unknown" });
  if (requestId !== undefined) e.requestId = requestId;
  return e;
}
export function validateSnapshot(value: unknown): Record<string, unknown> {
  const fail = (message: string): never => { throw new ServiceError(message, 409); };
  if (!value || typeof value !== "object" || Array.isArray(value) || "frame" in value) fail("Expected a native accessibility snapshot without image data.");
  const v = value as Record<string, unknown>;
  try { identifier(v.snapshotId); } catch { fail("Invalid accessibility snapshot identity."); }
  if (!finite(v.capturedAt) || v.capturedAt < 0) fail("Invalid accessibility capture time.");
  if (typeof v.source !== "string" || !v.source || !["screen-pixels", "screen-points"].includes(v.coordinateSpace as string)) fail("Accessibility source or coordinate space is missing.");
  if (typeof v.truncated !== "boolean" || typeof v.coverage !== "string" || !v.coverage) fail("Accessibility coverage must be explicit.");
  if (Object.hasOwn(v, "unavailableNodes") && (!Number.isSafeInteger(v.unavailableNodes) || (v.unavailableNodes as number) < 0)) fail("Invalid unavailable node count.");
  if (!Array.isArray(v.nodes) || v.nodes.length > MAX_INSPECTION_NODES) fail("Accessibility nodes exceed the snapshot envelope.");
  const seen = new Map<string, number>();
  for (const item of v.nodes as unknown[]) {
    if (!item || typeof item !== "object" || Array.isArray(item)) fail("Malformed accessibility node.");
    const n = item as Record<string, unknown>, p = n.parentId;
    if (typeof n.id !== "string" || !n.id || seen.has(n.id)) fail("Accessibility node identity is missing or duplicated.");
    if (!Object.hasOwn(n, "parentId") || (p !== null && (typeof p !== "string" || !seen.has(p)))) fail("Accessibility parent must precede its child.");
    if (!Number.isInteger(n.depth) || (n.depth as number) < 0 || (n.depth as number) > 30 || n.depth !== (p === null ? 0 : seen.get(p as string)! + 1)) fail("Accessibility depth differs from its parent.");
    if (["role", "name", "identifier"].some(k => typeof n[k] !== "string")) fail("Malformed accessibility labels.");
    if (!n.states || typeof n.states !== "object" || (Array.isArray(n.states) && n.states.some(s => typeof s !== "string"))) fail("Malformed accessibility states.");
    if (!Array.isArray(n.actions) || n.actions.some(a => typeof a !== "string") || !n.properties || typeof n.properties !== "object" || Array.isArray(n.properties)) fail("Malformed accessibility actions or properties.");
    if (!Object.hasOwn(n, "bounds")) fail("Accessibility bounds must be explicit or null.");
    if (n.bounds !== null) {
      const b = n.bounds as Record<string, unknown>;
      if (!b || typeof b !== "object" || ["x", "y", "width", "height"].some(k => !finite(b[k])) || (b.width as number) < 0 || (b.height as number) < 0) fail("Malformed accessibility bounds.");
    }
    seen.set(n.id as string, n.depth as number);
  }
  return v;
}
export function transferBegin(value: unknown, upload = false): Record<string, unknown> {
  const v = exact(value, upload ? ["type", "path", "size"] : ["type", "path"], ["app"]);
  if (v.type !== "begin") throw new ServiceError("Invalid file transfer begin control.", 400);
  sessionString(v.path); if ("app" in v) sessionString(v.app, 200); if (upload) transferLength(v.size);
  return v;
}
/** Final bytes never reach a provider until finish/count/digest have been verified. */
export class UploadReader {
  readonly hash = createHash("sha256");
  readonly size: number;
  remaining: number;
  finished = false;
  private pending: Uint8Array = new Uint8Array();
  private digest: string | undefined;
  constructor(readonly connection: SessionChannel, size: unknown) { this.size = transferLength(size); this.remaining = this.size; }
  checksum(): string { if (!this.digest) throw new ServiceError("Upload is incomplete.", 409); return this.digest; }
  async finish(): Promise<void> {
    if (this.finished) return;
    if (this.remaining || this.pending.byteLength) throw new ServiceError("Upload is incomplete.", 400);
    const v = exact(await this.connection.receive(30), ["type", "bytes", "sha256"]);
    this.digest = this.hash.digest("hex");
    if (v.type !== "finish" || v.bytes !== this.size || v.sha256 !== this.digest) throw new ServiceError("Upload finish or content digest did not match.", 400);
    this.finished = true;
  }
  async read(size: number): Promise<Uint8Array> {
    transferLength(size);
    if (!size || !this.remaining) return new Uint8Array();
    if (!this.pending.byteLength) {
      const value = await this.connection.receive(30);
      if (!(value instanceof Uint8Array) || !value.byteLength || value.byteLength > MAX_BINARY_BYTES || value.byteLength > this.remaining) throw new ServiceError("Upload ended early or exceeded its declared length.", 400);
      this.pending = value;
    }
    const data = this.pending.slice(0, Math.min(size, this.remaining));
    this.pending = this.pending.slice(data.byteLength); this.remaining -= data.byteLength; this.hash.update(data);
    if (!this.remaining) await this.finish();
    return data;
  }
}
/** Injected authenticated native transport. This selects no endpoint, enrollment or capability. */
export class GuestHelperBinding {
  constructor(readonly request: (path: string, body: Record<string, unknown> | null) => Promise<unknown>, readonly authorized: () => boolean,
    readonly cleanupAuthorized?: () => boolean) {}
  async call(path: string, body: Record<string, unknown> | null, cleanup = false, dispatch?: () => void): Promise<Record<string, unknown>> {
    if (cleanup && !["/v1/display/release", "/v1/shell/close"].includes(path)) throw new ServiceError("This operation is not owned input or terminal cleanup.", 409);
    const allowed = cleanup ? this.cleanupAuthorized ?? this.authorized : this.authorized;
    const check = (): boolean => { try { return allowed() === true; } catch { return false; } };
    if (!check()) throw new ServiceError("Guest assignment authorization ended.", 410);
    let result: unknown;
    dispatch?.();
    try { result = await this.request(path, body); }
    catch (error) {
      const known = error instanceof ServiceError && error.status === 409 && ["input_busy", "input_stale", "input_reset_uncertain", "capability_unsupported"].includes(error.code);
      throw new ServiceError("Native guest request was not confirmed; inspect before retrying.", error instanceof ServiceError ? error.status : 409,
        { retryable: false, ...(known ? { code: (error as ServiceError).code } : {}), ...((error instanceof ServiceError && error.outcome) || (body !== null && !known) ? { outcome: "unknown" as const } : {}) });
    }
    const stillAllowed = check();
    if (!stillAllowed || !result || typeof result !== "object" || Array.isArray(result)) throw new ServiceError("Native guest acknowledgement was not confirmed.", !stillAllowed ? 410 : 409,
      { retryable: false, ...(body !== null ? { outcome: "unknown" as const } : {}) });
    return result as Record<string, unknown>;
  }
}

export interface RunnerSessionJob { id: string; generation: string; leaseId: string; machineId: string; capability: SessionCapability }
export interface SessionReceiptStore {
  /** Atomically and durably refuse any previously attempted session identity, including uncertain attempts. */
  claim(job: RunnerSessionJob): boolean;
  update(job: RunnerSessionJob, state: "active" | "complete" | "unknown", cleanup: "notNeeded" | "unknown" | "complete"): void;
}
export interface SessionDownload {
  size: number;
  read(maximum: number): Promise<Uint8Array> | Uint8Array;
  verify(): Promise<boolean> | boolean;
  close(): Promise<void> | void;
}
export interface RunnerSessionBackend {
  control?(action: string, args: Record<string, unknown>): Promise<Record<string, unknown>>;
  upload?(path: string, app: string | undefined, reader: UploadReader, size: number, authorized: () => boolean): Promise<{ uploaded: number; durable: boolean }>;
  download?(path: string, app: string | undefined): Promise<SessionDownload>;
  inspect?(): Promise<unknown>;
  display?(connection: SessionChannel, authorized: () => boolean, job: RunnerSessionJob): Promise<void>;
}
export interface RunnerSessionOptions {
  authorized(job: RunnerSessionJob): boolean;
  /** Verify the persisted assignment fingerprint and begin its independent lease execution guard. */
  beginExecution(job: RunnerSessionJob): Promise<void> | void;
  receipts: SessionReceiptStore;
  connect(job: RunnerSessionJob, authorized: () => boolean): Promise<SessionChannel>;
  backend(job: RunnerSessionJob): RunnerSessionBackend;
}
