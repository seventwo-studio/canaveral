import { isDeepStrictEqual } from "node:util";
import { APP_ARTIFACT_BYTES, APP_CHUNK_BYTES } from "../../app-artifact-contract.ts";
import { ServiceError } from "../../errors.ts";
import type { AdapterContext, AppsAdapter, ArtifactReceipt, ArtifactUpload } from "../../protocol/capabilities/adapters.ts";
import { capabilityUnsupported } from "../../protocol/capabilities/errors.ts";
import { relayAbort } from "./requests.ts";
import { exact } from "../../protocol/session-protocol.ts";
import { decodeData, uuid } from "../../protocol/transfers.ts";
import type { LocalAdmission } from "./admission.ts";
import { adapterMethod, boundedInteger } from "./requests.ts";
import { notFound, type LocalReply } from "./server.ts";

interface Handle {
  upload?: ArtifactUpload;
  authorized?: () => boolean;
  abort: AbortController;
}

const conflict = () => new ServiceError("Artifact identity or state conflicts with the request.", 409);
const uncertain = () => new ServiceError("Host-local artifact publication or cleanup is unconfirmed.", 409,
  { code: "helper_cancellation_uncertain", outcome: "unknown", retryable: false });

export class LocalArtifacts {
  private readonly handles = new Map<string, Handle>();
  constructor(private readonly ledger: LocalAdmission) {}

  close(): void {
    for (const handle of this.handles.values()) handle.abort.abort();
  }

  private saved(id: string, target: string, owner: string) {
    return this.ledger.session(id, target, owner, "apps/artifacts");
  }

  read(id: string, target: string, owner: string): ArtifactReceipt {
    const saved = this.saved(id, target, owner);
    if (!saved) throw notFound();
    if (saved.view.uncertain) throw uncertain();
    return saved.view as unknown as ArtifactReceipt;
  }

  requireReady(id: string, target: string, owner: string): void {
    if (this.read(id, target, owner).state !== "ready") throw conflict();
  }

  private validate(expected: ArtifactReceipt, actual: ArtifactReceipt, state: ArtifactReceipt["state"], received: number, nativeId: unknown): ArtifactReceipt {
    const { id, target, format, bytes, sha256, chunkBytes } = expected;
    if (actual.id !== id || actual.target !== "machine:" + uuid(nativeId) || actual.format !== format || actual.bytes !== bytes || actual.sha256 !== sha256 ||
        actual.state !== state || actual.received !== received || actual.chunkBytes !== chunkBytes) throw uncertain();
    return { id, target, format, bytes, sha256, chunkBytes, received, state };
  }

  async create(target: string, owner: string, ctx: AdapterContext, adapter: AppsAdapter | undefined, body: Record<string, unknown>, cap: number): Promise<LocalReply> {
    exact(body, ["id", "format", "bytes", "sha256"]);
    const id = uuid(body.id), { format, sha256 } = body, bytes = boundedInteger(body.bytes, 1, Math.min(cap, APP_ARTIFACT_BYTES));
    const expectedFormat = ctx.image.os === "android" ? "apk" : ctx.image.os === "ios" ? "ios-app-tar" : null;
    if (format !== expectedFormat || (format !== "apk" && format !== "ios-app-tar") ||
        typeof sha256 !== "string" || sha256.length !== 64 || !/^[a-f0-9]{64}$/.test(sha256)) throw new ServiceError("Invalid app artifact intent.", 400);
    const intent = { id, format, bytes, sha256 } as const;
    const previous = this.saved(id, target, owner);
    if (previous) {
      if (!isDeepStrictEqual(previous.intent, intent)) throw conflict();
      return { status: 200, body: this.read(id, target, owner) };
    }
    if (!adapter) throw capabilityUnsupported();
    const upload = adapterMethod(adapter, "upload");
    if (!ctx.authorized()) throw new ServiceError("Host-local artifact authorization ended.", 401);
    const expected: ArtifactReceipt = { ...intent, target, received: 0, state: "uploading", chunkBytes: APP_CHUNK_BYTES };
    this.ledger.admitArtifact(id, target, owner, intent, { ...expected, uncertain: true }, 1 + Math.ceil(2 * bytes / 1024 ** 3));
    const handle: Handle = { authorized: ctx.authorized, abort: new AbortController() };
    this.handles.set(id, handle);
    const detach = relayAbort(ctx.signal, handle.abort);
    const authorized = () => !handle.abort.signal.aborted && handle.authorized?.() === true;
    try {
      if (!authorized()) throw uncertain();
      handle.upload = await upload({ ...ctx, authorized, signal: handle.abort.signal }, intent);
      if (!authorized()) throw uncertain();
      const actual = await handle.upload.read();
      const result = this.validate(expected, actual, "uploading", 0, ctx.machine.id);
      if (!authorized()) throw uncertain();
      this.ledger.finishArtifact(id, result, false);
      return { status: 201, body: result };
    } catch { throw uncertain(); }
    finally { detach(); delete handle.authorized; }
  }

  async change(id: string, target: string, owner: string, ctx: AdapterContext, action: string, body: Record<string, unknown>): Promise<LocalReply> {
    const expected = this.read(id, target, owner);
    let operation: (upload: ArtifactUpload) => Promise<ArtifactReceipt>, state = expected.state, received = expected.received;
    if (action === "chunks") {
      exact(body, ["offset", "data"]);
      if (state !== "uploading") throw conflict();
      const offset = boundedInteger(body.offset, 0, expected.bytes - 1), data = decodeData(body.data, expected.chunkBytes);
      if (offset > received || offset % expected.chunkBytes || data.length !== Math.min(expected.chunkBytes, expected.bytes - offset)) throw conflict();
      received = Math.max(received, offset + data.length);
      operation = upload => upload.write(offset, data);
    } else {
      exact(body, []);
      if (action === "complete") {
        if (state === "ready") return { body: expected };
        if (state !== "uploading" || received !== expected.bytes) throw conflict();
        state = "ready";
        operation = upload => upload.complete();
      } else if (action === "delete") {
        if (state === "deleted") return { body: expected };
        state = "deleted";
        operation = upload => upload.delete();
      } else throw notFound();
    }
    const handle = this.handles.get(id);
    if (!handle?.upload || handle.abort.signal.aborted || handle.authorized || !ctx.authorized()) throw uncertain();
    handle.authorized = ctx.authorized;
    const detach = relayAbort(ctx.signal, handle.abort);
    try {
      this.ledger.finishArtifact(id, { ...expected, uncertain: true }, false);
      const receipt = await operation(handle.upload);
      if (!ctx.authorized()) throw uncertain();
      // Cleanup receipts can retain the final cursor or reset it to zero.
      const result = this.validate(expected, receipt, state, state === "deleted" && receipt.received === 0 ? 0 : received, ctx.machine.id);
      this.ledger.finishArtifact(id, result, state === "deleted");
      if (state === "deleted") this.handles.delete(id);
      return { body: result };
    } catch (error) {
      if (error instanceof ServiceError && error.status === 409 && error.outcome === undefined && action === "chunks" &&
          Number(body.offset) < expected.received) this.ledger.finishArtifact(id, expected, false);
      throw error instanceof ServiceError && error.outcome === undefined ? error : uncertain();
    } finally { detach(); delete handle.authorized; }
  }
}
