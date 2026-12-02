import { createHash } from "node:crypto";
import { identifier } from "../consumers.ts";
import { object, ServiceError } from "../errors.ts";
import { MAX_BINARY_BYTES, INSPECTION_SCHEMA, MAX_INSPECTION_BYTES, exact, transferLength, WORKER_MESSAGES, validateSnapshot, transferBegin, UploadReader } from "../protocol/session-protocol.ts";
import type { SessionChannel, RunnerSessionJob, RunnerSessionBackend, RunnerSessionOptions } from "../protocol/session-protocol.ts";

const delay = (ms: number): Promise<void> => new Promise(resolve => setTimeout(resolve, ms));
/** Portable worker state machine. All native effects require an injected assignment-bound backend. */
export class RunnerSession {
  private cancelled = false;
  private connection: SessionChannel | undefined;
  private ptyStarted = false;
  constructor(readonly job: RunnerSessionJob, readonly options: RunnerSessionOptions) {
    for (const key of ["id", "generation", "leaseId", "machineId"] as const) identifier(job[key]);
    if (!["pty", "display", "upload", "download", "accessibility"].includes(job.capability)) throw new ServiceError("Unsupported session capability.", 400);
  }
  authorized = (): boolean => { try { return !this.cancelled && this.options.authorized(this.job) === true; } catch { return false; } };
  private check(): void { if (!this.authorized()) throw new ServiceError("Lease access ended.", 410); }
  close(): void { this.cancelled = true; this.connection?.close(); }
  private async control(backend: RunnerSessionBackend, action: string, args: Record<string, unknown>): Promise<Record<string, unknown>> {
    if (!backend.control) throw new ServiceError("This worker has no terminal adapter.", 409, { code: "capability_unsupported" });
    return backend.control(action, { ...args, session: this.job.id });
  }
  private async pty(backend: RunnerSessionBackend, c: SessionChannel): Promise<void> {
    this.ptyStarted = true; this.check(); await this.control(backend, "shell-open", {});
    let offset = 0, lastRead = 0;
    while (this.authorized()) {
      const value = await c.receive(0.025);
      if (value !== null) {
        const v = exact(value, ["action", "arguments"]), args = object(v.arguments);
        if (!["shell-write", "shell-resize"].includes(v.action as string) || Object.hasOwn(args, "session")) throw new ServiceError("Invalid terminal control; ownership is fixed by its broker session.", 400);
        if (v.action === "shell-write") {
          exact(args, ["text"]);
          if (typeof args.text !== "string" || args.text.includes("\0") || Array.from(args.text).length > 16000) throw new ServiceError("Invalid terminal text.", 400);
        } else {
          exact(args, ["cols", "rows"]);
          if ([args.cols, args.rows].some(n => typeof n !== "number" || !Number.isInteger(n) || n < 1 || n > 500)) throw new ServiceError("Invalid terminal dimensions.", 400);
        }
        this.check(); await this.control(backend, v.action as string, args);
      }
      if (Date.now() - lastRead < 50) continue;
      this.check(); const result = await this.control(backend, "shell-read", { offset }); lastRead = Date.now(); this.check();
      const encoded = result.data;
      if (typeof encoded !== "string" || !/^(?:[A-Za-z0-9+/]{4})*(?:[A-Za-z0-9+/]{2}==|[A-Za-z0-9+/]{3}=)?$/.test(encoded) || encoded.length > 87384) throw new ServiceError("Invalid terminal output encoding.", 409);
      const data = Buffer.from(encoded, "base64");
      if (data.length > MAX_BINARY_BYTES || !Number.isSafeInteger(result.offset) || (result.offset as number) < offset) throw new ServiceError("Terminal output exceeds its bounded read or cursor.", 409);
      if (result.truncated === true) await c.sendControl({ type: "truncated" });
      if (data.length) await c.sendBytes(data);
      offset = result.offset as number;
      if (result.exited === true) { await c.sendControl({ type: "exited", exitCode: result.exitCode ?? null }); return; }
    }
    this.check();
  }
  private async upload(backend: RunnerSessionBackend, c: SessionChannel): Promise<void> {
    const v = transferBegin(await c.receive(30), true), reader = new UploadReader(c, v.size);
    if (!reader.size) await reader.finish(); this.check();
    if (!backend.upload) throw new ServiceError("This provider has no streaming upload.", 409, { code: "capability_unsupported" });
    const result = await backend.upload(v.path as string, v.app as string | undefined, reader, reader.size, this.authorized);
    if (reader.remaining || !reader.finished || result.uploaded !== reader.size || result.durable !== true) throw new ServiceError("Durable upload publication was not confirmed.", 409, { code: "upload_publication_uncertain", outcome: "unknown", retryable: false });
    this.check(); await c.sendControl({ type: "finish", bytes: reader.size, sha256: reader.checksum(), durable: true });
  }
  private async download(backend: RunnerSessionBackend, c: SessionChannel): Promise<void> {
    const v = transferBegin(await c.receive(30)); this.check();
    if (!backend.download) throw new ServiceError("This provider has no streaming download.", 409, { code: "capability_unsupported" });
    const source = await backend.download(v.path as string, v.app as string | undefined);
    try {
      const size = transferLength(source.size), checksum = createHash("sha256"); let remaining = size;
      this.check(); await c.sendControl({ type: "begin", size });
      while (remaining) {
        this.check(); const data = await source.read(Math.min(MAX_BINARY_BYTES, remaining)); this.check();
        if (!(data instanceof Uint8Array) || !data.length || data.length > Math.min(MAX_BINARY_BYTES, remaining)) throw new ServiceError("Download source ended early or exceeded its declared size.", 409);
        checksum.update(data); await c.sendBytes(data); remaining -= data.length;
      }
      if (await source.verify() !== true) throw new ServiceError("Download source identity could not be verified.", 409);
      this.check(); await c.sendControl({ type: "finish", bytes: size, sha256: checksum.digest("hex") });
    } finally { await source.close(); }
  }
  private async accessibility(backend: RunnerSessionBackend, c: SessionChannel): Promise<void> {
    const v = exact(await c.receive(30), ["type"]);
    if (v.type !== "begin") throw new ServiceError("Accessibility accepts only an empty begin control.", 400);
    this.check(); if (!backend.inspect) throw new ServiceError("This provider has no native accessibility adapter.", 409, { code: "capability_unsupported" });
    const raw = object(await backend.inspect()); this.check();
    const snapshot = { ...raw }; delete snapshot.frame; validateSnapshot(snapshot);
    let data: Buffer;
    try { data = Buffer.from(JSON.stringify(snapshot, (_key, item: unknown) => { if (typeof item === "number" && !Number.isFinite(item)) throw new Error(); return item; })); }
    catch { throw new ServiceError("Accessibility snapshot is not finite JSON.", 409); }
    if (data.length > MAX_INSPECTION_BYTES) throw new ServiceError("Accessibility snapshot exceeds its transfer envelope.", 413);
    await c.sendControl({ type: "begin", schema: INSPECTION_SCHEMA, size: data.length });
    for (let i = 0; i < data.length; i += MAX_BINARY_BYTES) { this.check(); await c.sendBytes(data.subarray(i, i + MAX_BINARY_BYTES)); }
    this.check(); await c.sendControl({ type: "finish", bytes: data.length, sha256: createHash("sha256").update(data).digest("hex") });
  }
  async run(): Promise<void> {
    if (!this.options.receipts.claim(this.job)) return;
    let state: "complete" | "unknown" = "unknown", cleanup: "notNeeded" | "unknown" | "complete" = "notNeeded";
    let backend: RunnerSessionBackend | undefined;
    try {
      this.check(); await this.options.beginExecution(this.job); this.check();
      backend = this.options.backend(this.job);
      const c = this.connection = await this.options.connect(this.job, this.authorized);
      const ready = exact(await c.receive(30), ["type", "sessionId", "generation", "capability"]);
      if (ready.type !== "ready" || ready.sessionId !== this.job.id || ready.generation !== this.job.generation || ready.capability !== this.job.capability) throw new ServiceError("Outbound session did not become ready.", 409);
      this.check(); this.options.receipts.update(this.job, "active", cleanup);
      switch (this.job.capability) {
        case "pty": await this.pty(backend, c); break;
        case "upload": await this.upload(backend, c); break;
        case "download": await this.download(backend, c); break;
        case "accessibility": await this.accessibility(backend, c); break;
        case "display":
          if (!backend.display) throw new ServiceError("This runner has no display adapter.", 409, { code: "capability_unsupported" });
          await backend.display(c, this.authorized, this.job); break;
      }
      state = "complete";
    } catch (error) {
      const code = error instanceof ServiceError && Object.hasOwn(WORKER_MESSAGES, error.code) ? error.code : "session_incomplete";
      try { await this.connection?.sendControl({ type: "error", code, message: WORKER_MESSAGES[code]!, outcome: "unknown" }); } catch { /* no replay */ }
    } finally {
      if (this.ptyStarted && backend) {
        cleanup = "unknown";
        try { if ((await this.control(backend, "shell-close", {})).closed === true) cleanup = "complete"; } catch { /* uncertain cleanup remains fenced */ }
      }
      this.close(); this.options.receipts.update(this.job, state, cleanup);
    }
  }
}
export class RunnerSessions {
  private readonly sessions = new Map<string, { session: RunnerSession; work: Promise<void> }>();
  private stopped = false;
  constructor(readonly options: RunnerSessionOptions) {}
  step(jobs: readonly RunnerSessionJob[]): void {
    for (const { session } of this.sessions.values()) if (!session.authorized()) session.close();
    if (this.stopped) return;
    for (const job of jobs) {
      if (this.sessions.has(job.id) || !this.options.authorized(job)) continue;
      const session = new RunnerSession(job, this.options);
      // Defer until the map records this attempt, even if claim immediately refuses a tombstone.
      const work = Promise.resolve().then(() => session.run()).catch(() => { session.close(); }).finally(() => this.sessions.delete(job.id));
      this.sessions.set(job.id, { session, work });
    }
  }
  closeMachine(id: string): void { for (const { session } of this.sessions.values()) if (session.job.machineId === id) session.close(); }
  async close(): Promise<void> { this.stopped = true; for (const { session } of this.sessions.values()) session.close(); await Promise.race([Promise.all([...this.sessions.values()].map(s => s.work)), delay(5000)]); }
}
