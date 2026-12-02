import { createHash, randomBytes } from "node:crypto";
import { spawn as nodeSpawn } from "node:child_process";
import type { ChildProcessWithoutNullStreams } from "node:child_process";
import * as fs from "node:fs";
import * as path from "node:path";
import { fileURLToPath } from "node:url";
import { ServiceError, object } from "../errors.ts";
import { pinnedFileList } from "./capabilities/file-list.ts";
import type { ContainerDirectory, ContainerFiles, Download, NativePipe, RunOptions } from "./native-file-types.ts";

export function command(argv: readonly string[]): [string, string[]] {
  if (!argv.length || argv.some(a => typeof a !== "string" || a.includes("\0")) || !argv[0]) throw new ServiceError("Invalid native command.", 400);
  return [argv[0], argv.slice(1)];
}
export async function timeout<T>(promise: Promise<T>, ms: number): Promise<T> {
  let timer: ReturnType<typeof setTimeout> | undefined;
  try { return await Promise.race([promise, new Promise<never>((_resolve, reject) => { timer = setTimeout(() => reject(new ServiceError("Native mobile command timed out; effects may be uncertain.", 409, { outcome: "unknown" })), Math.max(1, ms)); })]); }
  finally { if (timer) clearTimeout(timer); }
}
/** The display adapter can release input when the SDK process never started. */
export class NativeCommandNotStarted extends Error {}

export class NodeMobilePipe implements NativePipe {
  readonly child: ChildProcessWithoutNullStreams;
  readonly exited: Promise<void>;
  private readonly completion: Promise<{ code: number; error?: Error }>;
  private failure: Error | undefined;
  private closed = false;
  constructor(argv: readonly string[], options: RunOptions) {
    const [executable, args] = command(argv);
    this.child = nodeSpawn(executable, args, { env: options.env, stdio: ["pipe", "pipe", "pipe"], shell: false, windowsHide: true });
    this.exited = new Promise(resolve => {
      this.child.once("exit", () => resolve());
      this.child.once("error", () => { if (this.child.pid === undefined) resolve(); });
    });
    this.child.stderr.resume();
    this.child.stdout.on("error", error => { this.failure = error; });
    this.child.stdin.on("error", error => { this.failure = error; });
    this.completion = new Promise(resolve => {
      this.child.once("error", error => { this.failure = error; resolve({ code: -1, error }); });
      this.child.once("close", code => resolve({ code: code ?? -1, ...(this.failure ? { error: this.failure } : {}) }));
    });
  }
  async read(count: number, ms: number): Promise<Uint8Array> {
    if (!Number.isSafeInteger(count) || count <= 0 || count > 16 * 1048576) throw new ServiceError("Invalid pipe read size.", 400);
    const stream = this.child.stdout, deadline = performance.now() + ms;
    for (;;) {
      if (this.failure) throw this.failure;
      const data: Buffer | null = stream.read(Math.min(count, Math.max(1, stream.readableLength)));
      if (data) return data;
      if (stream.readableEnded || stream.destroyed || this.closed) return Buffer.alloc(0);
      await new Promise<void>((resolve, reject) => {
        const done = (error?: Error) => { stream.off("readable", ready); stream.off("end", ready); stream.off("close", ready); stream.off("error", failed); this.child.off("error", failed); clearTimeout(timer); if (error) reject(error); else resolve(); };
        const ready = () => done(), failed = (error: Error) => done(error);
        const timer = setTimeout(() => done(new ServiceError("Native pipe read timed out.", 409, { outcome: "unknown" })), Math.max(1, deadline - performance.now()));
        stream.once("readable", ready); stream.once("end", ready); stream.once("close", ready); stream.once("error", failed); this.child.once("error", failed);
      });
    }
  }
  async write(data: Uint8Array, ms: number): Promise<number> {
    if (this.closed || this.failure || this.child.stdin.destroyed) throw this.failure ?? new ServiceError("Native pipe is closed.");
    await timeout(new Promise<void>((resolve, reject) => this.child.stdin.write(data, error => error ? reject(error) : resolve())), ms);
    return data.byteLength;
  }
  async end(): Promise<void> {
    if (this.child.stdin.writableEnded || this.child.stdin.destroyed) return;
    await timeout(new Promise<void>((resolve, reject) => { this.child.stdin.once("error", reject); this.child.stdin.end(() => { this.child.stdin.off("error", reject); resolve(); }); }), 30000);
  }
  async wait(ms: number): Promise<number> { const result = await timeout(this.completion, ms); if (result.error) throw result.error; return result.code; }
  async interrupt(): Promise<void> {
    // The retained ChildProcess, never a recovered PID or a process-name match.
    if (this.child.exitCode === null && this.child.signalCode === null) this.child.kill('SIGINT');
    if (await this.wait(5000) !== 0) throw new ServiceError('Native capture did not acknowledge graceful termination.', 409, { outcome: 'unknown' });
  }
  async close(): Promise<void> {
    if (this.closed) return; this.closed = true;
    this.child.stdin.destroy(); this.child.stdout.destroy();
    if (this.child.exitCode === null && this.child.signalCode === null) {
      // Only the retained unreaped direct ChildProcess is ever signalled.
      this.child.kill("SIGTERM");
      try { await timeout(this.completion, 2000); } catch { if (this.child.exitCode === null && this.child.signalCode === null) this.child.kill("SIGKILL"); }
    }
    await timeout(this.completion, 2000).catch(() => {});
  }
}
export function mobileNativeHelper(config: Record<string, unknown>): string {
  const configured = config.mobileNativeHelper ?? config.nativeHelper;
  if (typeof configured === "string") {
    if (!path.isAbsolute(configured)) throw new ServiceError("nativeHelper must be an absolute operator-configured path.", 400);
    return configured;
  }
  for (const relative of ["../../../native/canaveral-mobile-native", "../../../../native/canaveral-mobile-native"]) { const candidate = fileURLToPath(new URL(relative, import.meta.url)); if (fs.existsSync(candidate)) return candidate; }
  for (const relative of ["../../../target/", "../../../../target/", "../../../crates/mobile-native/target/", "../../../../crates/mobile-native/target/"]) {
    const directory = fileURLToPath(new URL(relative, import.meta.url));
    for (const profile of ["release", "debug"]) { const candidate = path.join(directory, profile, "canaveral-mobile-native"); if (fs.existsSync(candidate)) return candidate; }
  }
  return "canaveral-mobile-native"; // Normal installed binary on the operator's PATH.
}
/** One scoped helper process owns its descriptors. Requests and replies never enter argv. */
export class NativeRpc {
  private sequence = 0;
  private queue: Promise<unknown> = Promise.resolve();
  private references = 1;
  private failed = false;
  private readonly pipe: NodeMobilePipe;
  constructor(helper: string, args: string[], env: Record<string, string>, private readonly onClosed?: () => void) {
    this.pipe = new NodeMobilePipe([helper, ...args], { env, timeoutMs: 30000, maxBytes: 1048576 });
  }
  alive(): boolean { return !this.failed && this.pipe.child.exitCode === null && this.pipe.child.signalCode === null && this.pipe.child.pid !== undefined; }
  async identity(binding: string): Promise<string> {
    const nonce = randomBytes(32).toString("hex"), protocol = "canaveral-mobile-native-update-v1";
    const body = object(await this.call("updateIdentity", { protocol, nonce, binding }));
    if (!this.alive() || Object.keys(body).sort().join(",") !== "binding,nonce,pid,protocol" || body.protocol !== protocol || body.nonce !== nonce || body.binding !== binding || body.pid !== this.pipe.child.pid) throw new Error("Native helper identity acknowledgement mismatch");
    return createHash("sha256").update(JSON.stringify({ protocol, nonce, binding, pid: body.pid })).digest("hex");
  }
  retain(): void { this.references++; }
  call(op: string, args: Record<string, unknown> = {}): Promise<unknown> {
    const work = this.queue.then(async () => {
      if (this.failed) throw new ServiceError("Scoped mobile helper connection was lost; inspect before retrying.", 409, { outcome: "unknown" });
      const seq = ++this.sequence, request = Buffer.from(JSON.stringify({ seq, op, ...args }) + "\n");
      if (request.length > 1048576) throw new ServiceError("Native helper request exceeds its bounded envelope.", 413);
      try {
        await this.pipe.write(request, 30000);
        const parts: Buffer[] = []; let length = 0;
        const deadline = performance.now() + 30000;
        for (;;) {
          const bytes = Buffer.from(await this.pipe.read(65536, Math.max(1, deadline - performance.now())));
          if (!bytes.length) throw new Error("helper closed");
          parts.push(bytes); length += bytes.length;
          if (length > 1048576) throw new Error("helper envelope");
          if (bytes.includes(10)) { if (bytes.at(-1) !== 10 || Buffer.concat(parts).subarray(0, -1).includes(10)) throw new Error("helper framing"); break; }
        }
        const response = object(JSON.parse(Buffer.concat(parts).toString("utf8")));
        if (response.seq !== seq || typeof response.ok !== "boolean") throw new Error("helper identity");
        if (!response.ok) throw new ServiceError("Scoped native operation failed; inspect before retrying.", 409, { outcome: "unknown" });
        return response.body;
      } catch (error) {
        if (!(error instanceof ServiceError) || error.message !== "Scoped native operation failed; inspect before retrying.") { this.failed = true; await this.pipe.close(); }
        throw error;
      }
    });
    this.queue = work.catch(() => {}); return work;
  }
  async release(requireCleanExit = false): Promise<void> {
    if (--this.references > 0) return;
    try {
      if (this.failed) { if (this.onClosed || requireCleanExit) throw new Error("Native helper stop is uncertain"); return; }
      await this.call("shutdown"); await this.pipe.end();
      const code = await this.pipe.wait(3000);
      if ((this.onClosed || requireCleanExit) && code !== 0) throw new Error("Native helper stop is unconfirmed");
      this.onClosed?.();
    }
    finally { await this.pipe.close(); }
  }
}
function resultId(value: unknown): number {
  const id = object(value).id;
  if (!Number.isSafeInteger(id) || (id as number) < 0) throw new ServiceError("Native helper returned an invalid handle.");
  return id as number;
}
export function decodeNative(value: unknown): Buffer {
  if (typeof value !== "string" || value.length > 87384 || !/^(?:[A-Za-z0-9+/]{4})*(?:[A-Za-z0-9+/]{2}==|[A-Za-z0-9+/]{3}=)?$/.test(value)) throw new ServiceError("Native helper returned invalid bounded bytes.");
  const data = Buffer.from(value, "base64"); if (data.length > 65536) throw new ServiceError("Native helper byte envelope exceeded."); return data;
}
class NativeDirectory implements ContainerDirectory {
  private closed = false;
  private readonly stages = new Map<string, number>();
  constructor(private readonly rpc: NativeRpc, private readonly id: number) {}
  private args(name?: string): Record<string, unknown> { if (this.closed) throw new ServiceError("Container directory is closed."); return { directory: this.id, ...(name === undefined ? {} : { name }) }; }
  async directory(name: string): Promise<ContainerDirectory> { const id = resultId(await this.rpc.call("directory", this.args(name))); this.rpc.retain(); return new NativeDirectory(this.rpc, id); }
  async exists(name: string): Promise<boolean> { const value = object(await this.rpc.call("exists", this.args(name))); if (typeof value.exists !== "boolean") throw new ServiceError("Invalid native existence result."); return value.exists; }
  async list(): Promise<{ name: string; kind: "file" | "directory" }[]> {
    const entries = await this.rpc.call("list", this.args());
    if (!Array.isArray(entries) || entries.length > 2001) throw new ServiceError("Invalid bounded container listing.");
    return entries.map(entry => { const v = object(entry); if (typeof v.name !== "string" || (v.kind !== "file" && v.kind !== "directory")) throw new ServiceError("Invalid container entry."); return { name: v.name, kind: v.kind }; });
  }
  async listPinned() { return pinnedFileList(await this.rpc.call("listPinned", this.args())); }
  async createExclusive(name: string) {
    const stage = resultId(await this.rpc.call("create", this.args(name))); this.stages.set(name, stage);
    return {
      write: async (data: Uint8Array): Promise<number> => {
        const result = object(await this.rpc.call("stageWrite", { stage, data: Buffer.from(data.subarray(0, 65536)).toString("base64") }));
        if (!Number.isSafeInteger(result.count) || (result.count as number) <= 0 || (result.count as number) > Math.min(data.length, 65536)) throw new ServiceError("Invalid native stage write count."); return result.count as number;
      },
      sync: async () => { await this.rpc.call("stageSync", { stage }); },
      close: async () => { /* Descriptor remains owned until publication/cleanup; directory close releases it. */ },
    };
  }
  async renameOwned(from: string, to: string): Promise<void> { await this.publishOwned(from, to, true); }
  async publishOwned(from: string, to: string, replace: boolean): Promise<"published" | "exists"> {
    if (typeof replace !== "boolean") throw new ServiceError("Replacement must be explicit.", 400);
    const stage = this.stages.get(from); if (stage === undefined) throw new ServiceError("Unknown owned upload stage.");
    const value = object(await this.rpc.call("publish", { stage, name: to, replace }));
    if (value.state !== "published" && value.state !== "exists") throw new ServiceError("Invalid native publication result."); return value.state;
  }
  async removeOwned(name: string): Promise<void> { const stage = this.stages.get(name); if (stage !== undefined) { await this.rpc.call("removeStage", { stage }); this.stages.delete(name); } }
  async sync(): Promise<void> { await this.rpc.call("syncDirectory", this.args()); }
  async download(name: string): Promise<Download> {
    const value = object(await this.rpc.call("download", this.args(name))), download = resultId(value), size = value.size;
    if (!Number.isSafeInteger(size) || (size as number) < 0) throw new ServiceError("Invalid native download size.");
    this.rpc.retain(); let closed = false;
    return { size: size as number,
      read: async count => { if (closed || !Number.isSafeInteger(count) || count < 1) throw new ServiceError("Invalid download read."); return decodeNative(object(await this.rpc.call("downloadRead", { download, count: Math.min(count, 65536) })).data); },
      verify: async () => { if (closed) throw new ServiceError("Download is closed."); await this.rpc.call("downloadVerify", { download }); return true; },
      close: async () => { if (!closed) { closed = true; try { await this.rpc.call("downloadClose", { download }); } finally { await this.rpc.release(); } } },
    };
  }
  async close(): Promise<void> { if (!this.closed) { this.closed = true; try { await this.rpc.call("closeDirectory", { directory: this.id }); } finally { await this.rpc.release(); } } }
}
export function nativeContainerFiles(helper: string | { open(args: string[], env: Record<string, string>): NativeRpc }): ContainerFiles {
  return { async openRoot(root) {
    const rpc = typeof helper !== "string" ? helper.open(["files", root], process.env as Record<string, string>) : new NativeRpc(helper, ["files", root], process.env as Record<string, string>);
    // Verify that the helper actually opened its pinned root before returning it.
    try { await rpc.call("syncDirectory", { directory: 0 }); return new NativeDirectory(rpc, 0); }
    catch (error) { await rpc.release().catch(() => {}); throw error; }
  } };
}
