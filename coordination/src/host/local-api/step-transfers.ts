import { createHash, type Hash } from "node:crypto";
import { isDeepStrictEqual } from "node:util";
import { ServiceError } from "../../errors.ts";
import type { AdapterContext, FilesAdapter, TransferResource } from "../../protocol/capabilities/adapters.ts";
import type { ChunkedUpload } from "../../protocol/capabilities/chunked-transfer.ts";
import type { CapabilityDescriptor } from "../../protocol/capabilities/descriptor.ts";
import { capabilityUnsupported } from "../../protocol/capabilities/errors.ts";
import { exact } from "../../protocol/session-protocol.ts";
import { legacyDigest } from "../../protocol/templates.ts";
import { decodeData, type VerifiedDownload } from "../../protocol/transfers.ts";
import type { LocalAdmission } from "./admission.ts";
import { boundedInteger, adapterMethod, relayAbort } from "./requests.ts";
import { notFound, type LocalReply } from "./server.ts";
import { transferIntent } from "./stream-transfers.ts";

type Intent = ReturnType<typeof transferIntent>;
interface Active {
  hash: Hash;
  lifetime: AbortController;
  authorized?: () => boolean;
  upload?: ChunkedUpload;
  download?: VerifiedDownload;
}
const isOpen = (state: unknown) => ["created", "reading", "writing"].includes(String(state));
const fail = (code: string, status = 400) => new ServiceError("Host-local transfer request refused.", status, { code, retryable: false });

export class LocalStepTransfers {
  private readonly active = new Map<string, Active>();

  constructor(private readonly ledger: LocalAdmission) {}

  async close(): Promise<void> {
    const handles = [...this.active.values()];
    for (const handle of handles) handle.lifetime.abort();
    // In-flight submissions still belong to the HTTP server's shutdown barrier.
    // Close only idle readers here.
    await Promise.all(handles.filter(handle => !handle.authorized).map(handle => handle.download?.close()));
  }

  private saved(id: string, target: string, owner: string) {
    const saved = this.ledger.session(id, target, owner, "files/transfers");
    if (!saved || saved.view.mode !== "steps") throw notFound();
    return { intent: saved.intent as Intent, view: saved.view as unknown as TransferResource };
  }

  create(target: string, owner: string, adapter: FilesAdapter, descriptor: CapabilityDescriptor<"files">,
    body: Record<string, unknown>, authorized: () => boolean): LocalReply {
    const intent = transferIntent(descriptor, body), id = intent.id;
    if (!descriptor.limits.transferModes?.includes("steps") || intent.app !== undefined ||
        (intent.direction === "upload" ? !adapter.uploadSteps : !adapter.download)) throw capabilityUnsupported();
    const saved = this.ledger.session(id, target, owner, "files/transfers");
    if (saved) {
      if (!isDeepStrictEqual(saved.intent, body)) throw fail("idempotency_conflict", 409);
      return { status: 200, body: { created: false, transfer: saved.view } };
    }
    if (!authorized()) throw fail("unauthenticated", 401);
    if (this.active.size >= 16 || this.ledger.hasOpenTransfer(target, owner)) throw fail("transfer_busy", 429);
    const view: TransferResource = { id, target, direction: intent.direction, mode: "steps", state: "created",
      offset: 0, bytes: intent.bytes ?? null, sha256: intent.sha256 ?? null, durable: false,
      error: null, updatedAt: new Date().toISOString() };
    this.ledger.saveSession(id, target, owner, "files/transfers", body, view);
    this.active.set(id, { hash: createHash("sha256"), lifetime: new AbortController() });
    return { status: 201, body: { created: true, transfer: view } };
  }

  step(id: string, target: string, owner: string, step: number): LocalReply {
    this.saved(id, target, owner);
    const row = this.ledger.transferStep(id, step);
    if (!row) throw notFound();
    return { body: row.view };
  }

  async submit(id: string, target: string, owner: string, ctx: AdapterContext, adapter: FilesAdapter | undefined,
    descriptor: CapabilityDescriptor<"files">, body: Record<string, unknown>): Promise<LocalReply> {
    const { intent, view } = this.saved(id, target, owner);
    const input = exact(body, ["step", "request"]), step = boundedInteger(input.step, 1, Number.MAX_SAFE_INTEGER);
    const request = exact(input.request, ["action"], ["path", "bytes", "sha256", "replace", "offset", "data", "maxBytes"]);
    const fingerprint = legacyDigest(request), prior = this.ledger.transferStep(id, step);
    if (prior) {
      if (prior.fingerprint !== fingerprint) throw fail("idempotency_conflict", 409);
      return { body: { completed: prior.view.state !== "queued", step: prior.view } };
    }
    if (!adapter || !descriptor.limits.transferModes?.includes("steps")) throw capabilityUnsupported();
    const handle = this.active.get(id);
    if (!handle || handle.lifetime.signal.aborted || !isOpen(view.state)) throw fail("lease_ended", 410);
    if (handle.authorized) throw fail("step_pending", 409);
    const { action } = request;
    const maximum = descriptor.limits.transferChunkBytes ?? 65536;
    const transition = (state: TransferResource["state"], fields: Partial<TransferResource> = {}) => ({ ...view, ...fields, state, updatedAt: new Date().toISOString() });
    const guarded = { ...ctx, authorized: () => !handle.lifetime.signal.aborted && handle.authorized?.() === true, signal: handle.lifetime.signal };
    let effect: () => Promise<{ transfer: TransferResource; receipt: Record<string, unknown> }>;
    if (action === "abort") {
      exact(request, ["action"]);
      effect = async () => {
        if (handle.upload && await handle.upload.abort() !== "removed") throw fail("publication_unknown", 409);
        await handle.download?.close();
        return { transfer: transition("aborted"), receipt: { state: "aborted" } };
      };
    } else if (view.state === "created" && action === "beginUpload" && view.direction === "upload") {
      exact(request, ["action", "path", "bytes", "sha256", "replace"]);
      if (request.path !== intent.path || request.bytes !== intent.bytes || request.sha256 !== intent.sha256 || request.replace !== intent.replace) throw fail("invalid_request");
      effect = async () => {
        handle.upload = await adapterMethod(adapter, "uploadSteps")(guarded);
        if (!guarded.authorized()) throw fail("authorization_lost", 401);
        await handle.upload.begin({ id, direction: "upload", path: intent.path, bytes: view.bytes!, sha256: view.sha256!, replace: request.replace as boolean });
        return { transfer: transition("writing"), receipt: { state: "writing", offset: 0 } };
      };
    } else if (view.state === "created" && action === "beginDownload" && view.direction === "download") {
      exact(request, ["action", "path"]);
      if (request.path !== intent.path) throw fail("invalid_request");
      effect = async () => {
        handle.download = await adapterMethod(adapter, "download")(guarded, intent.path);
        const bytes = boundedInteger(handle.download.size, 0, descriptor.limits.transferBytes ?? Number.MAX_SAFE_INTEGER);
        return { transfer: transition("reading", { bytes }), receipt: { state: "reading", offset: 0, bytes } };
      };
    } else if (view.state === "writing" && action === "write" && handle.upload) {
      exact(request, ["action", "offset", "data"]);
      if (request.offset !== view.offset) throw fail("invalid_cursor");
      const data = decodeData(request.data, maximum), offset = view.offset + data.byteLength;
      if (!data.byteLength || offset > view.bytes!) throw fail("invalid_cursor");
      effect = async () => {
        if (await handle.upload!.write(view.offset, data) !== offset) throw fail("publication_unknown", 409);
        handle.hash.update(data);
        return { transfer: transition("writing", { offset }), receipt: { state: "writing", offset } };
      };
    } else if (view.state === "reading" && action === "read" && handle.download) {
      exact(request, ["action", "offset", "maxBytes"]);
      if (request.offset !== view.offset) throw fail("invalid_cursor");
      const max = Math.min(boundedInteger(request.maxBytes, 1, maximum), view.bytes! - view.offset);
      effect = async () => {
        const data = max === 0 ? new Uint8Array() : await handle.download!.read(max);
        if (!(data instanceof Uint8Array) || data.byteLength > max || (!data.byteLength && max)) throw fail("source_changed", 409);
        handle.hash.update(data);
        const offset = view.offset + data.byteLength;
        return { transfer: transition("reading", { offset }), receipt: { state: "reading", offset, data: Buffer.from(data).toString("base64") } };
      };
    } else if (action === "finish" && (view.state === "reading" || view.state === "writing")) {
      exact(request, ["action", "bytes", "sha256"]);
      const bytes = view.offset, sha256 = handle.hash.copy().digest("hex");
      if (bytes !== view.bytes || request.bytes !== bytes) throw fail("invalid_cursor");
      if (request.sha256 !== sha256 || (view.direction === "upload" && view.sha256 !== sha256)) throw fail("digest_mismatch");
      effect = async () => {
        if (handle.upload) {
          if ((await handle.upload.finish(bytes, sha256)).durable !== true) throw fail("publication_unknown", 409);
          return { transfer: transition("committed", { durable: true }), receipt: { state: "committed", bytes, sha256, durable: true } };
        }
        if (!handle.download || await handle.download.verify() !== true) throw fail("source_changed", 409);
        await handle.download.close();
        return { transfer: transition("verified", { sha256 }), receipt: { state: "verified", bytes, sha256 } };
      };
    } else throw fail("invalid_request");
    if (!ctx.authorized()) throw fail("unauthenticated", 401);
    this.ledger.admitTransferStep(id, step, fingerprint, { id, step, state: "queued", receipt: null, updatedAt: new Date().toISOString() });
    handle.authorized = ctx.authorized;
    const detach = relayAbort(ctx.signal, handle.lifetime);
    try {
      if (!guarded.authorized()) throw fail("authorization_lost", 401);
      const { transfer, receipt } = await effect();
      if (!guarded.authorized()) throw fail("authorization_lost", 401);
      const result = { id, step, state: "succeeded", receipt, updatedAt: transfer.updatedAt };
      this.ledger.finishTransferStep(id, step, result, transfer);
      if (!isOpen(transfer.state)) this.active.delete(id);
      return { body: { completed: true, step: result } };
    } catch (error) {
      const code = error instanceof ServiceError ? error.code : "transport_unknown";
      const result = { id, step, state: "unknown", receipt: { state: "unknown", code }, updatedAt: new Date().toISOString() };
      this.ledger.finishTransferStep(id, step, result, transition("unknown", { error: code }));
      handle.lifetime.abort();
      await Promise.resolve(handle.download?.close()).catch(() => undefined);
      return { body: { completed: true, step: result } };
    } finally { detach(); delete handle.authorized; }
  }
}
