/** Production process boundary. No command is invoked at module load or provider construction. */
import { spawn as nodeSpawn, spawnSync } from "node:child_process";
import * as fs from "node:fs";
import * as path from "node:path";
import { createServer } from "node:net";
import { ServiceError, object } from "../errors.ts";
import { SupervisorLaunchError } from "./mobile.ts";
import type { CommandResult, LeaseSupervisorTransport, MobileTransport, NativePipe, RecordValue, ShellAdapter } from "./mobile.ts";

import { command, decodeNative, mobileNativeHelper, NativeCommandNotStarted, NativeRpc, nativeContainerFiles, NodeMobilePipe, timeout } from "../protocol/native-files.ts";
export { mobileNativeHelper, NativeCommandNotStarted, nativeContainerFiles, NodeMobilePipe } from "../protocol/native-files.ts";

async function executableAvailable(executable: string): Promise<boolean> {
  const candidates = executable.includes(path.sep) ? [executable] : (process.env.PATH ?? "").split(path.delimiter).filter(Boolean).map(dir => path.join(dir, executable));
  for (const candidate of candidates) try { if (fs.statSync(candidate).isFile()) { fs.accessSync(candidate, fs.constants.X_OK); return true; } } catch { /* Try the next installed candidate. */ }
  return false;
}
async function portPairAvailable(port: number): Promise<boolean> {
  const servers = [createServer(), createServer()];
  try {
    for (const [index, server] of servers.entries()) await new Promise<void>((resolve, reject) => { server.once("error", reject); server.listen({ host: "127.0.0.1", port: port + index, exclusive: true }, () => { server.removeListener("error", reject); resolve(); }); });
    return true;
  } catch { return false; }
  finally { await Promise.all(servers.map(server => new Promise<void>(resolve => { if (server.listening) server.close(() => resolve()); else resolve(); }))); }
}
export function createNodeMobileTransport(config: RecordValue, selection?: NodeNativeHelperSelection): MobileTransport {
  return {
    async run(argv, options): Promise<CommandResult> {
      let pipe: NodeMobilePipe;
      try { pipe = new NodeMobilePipe(argv, options); }
      catch (error) { if (!options.waitForExit) throw error; throw new NativeCommandNotStarted("Unable to start display SDK command.", { cause: error }); }
      const output: Buffer[] = [];
      const deadline = performance.now() + options.timeoutMs; let length = 0;
      try {
        const input = (async () => { if (options.input) await pipe.write(options.input, Math.max(1, deadline - performance.now())); await pipe.end(); })();
        // Observe both branches even when one fails; no unhandled child/input rejection.
        const receive = (async () => {
          for (;;) {
            const data = Buffer.from(await pipe.read(Math.min(65536, Math.max(1, options.maxBytes - length + 1)), Math.max(1, deadline - performance.now())));
            if (!data.length) break; length += data.length;
            if (length > options.maxBytes) throw new ServiceError("Native output exceeds its bounded envelope.", 413);
            output.push(data);
          }
        })();
        const results = await Promise.allSettled([input, receive]);
        for (const result of results) if (result.status === "rejected") throw result.reason;
        return { stdout: Buffer.concat(output), exitCode: await pipe.wait(Math.max(1, deadline - performance.now())) };
      } catch (error) {
        if (options.waitForExit && pipe.child.pid === undefined) throw new NativeCommandNotStarted("Unable to start display SDK command.", { cause: error });
        throw error;
      } finally {
        await pipe.close();
        // Display permits belong to native work, even when its viewer already left.
        if (options.waitForExit) await pipe.exited;
      }
    },
    async spawn(argv, options) {
      const [executable, args] = command(argv);
      const fd = fs.openSync(options.log, fs.constants.O_WRONLY | fs.constants.O_CREAT | fs.constants.O_APPEND | fs.constants.O_NOFOLLOW, 0o600);
      try {
        if (!fs.fstatSync(fd).isFile()) throw new ServiceError("Emulator log must be a regular file.");
        const child = nodeSpawn(executable, args, { env: options.env, stdio: ["ignore", fd, fd], detached: true, shell: false, windowsHide: true });
        await new Promise<void>((resolve, reject) => { child.once("spawn", resolve); child.once("error", reject); });
        if (!child.pid) throw new ServiceError("Emulator launch has no retained process identity.");
        return { pid: child.pid, stopped: async () => child.exitCode !== null || child.signalCode !== null };
      } finally { fs.closeSync(fd); }
    },
    async pipe(argv, options) { return new NodeMobilePipe(argv, options); },
    async processAbsent(pid) {
      if (!Number.isSafeInteger(pid) || pid <= 0) return false;
      try { process.kill(pid, 0); return false; } catch (error) { return (error as NodeJS.ErrnoException).code === "ESRCH"; }
    },
    portPairAvailable, executableAvailable, leases: nativeLeaseSupervisor,
    ...nativeAdapters(config, selection),
  };
}
/** The supervisor is spawned detached in its own session, so it outlives the host runner.
 * Its launch request travels on stdin, never argv; it answers with one bounded line. */
export const nativeLeaseSupervisor: LeaseSupervisorTransport = {
  async supervise(helper, storage, request) {
    if (!path.isAbsolute(helper) || !path.isAbsolute(storage)) throw new ServiceError("Lease supervisor paths must be absolute.", 400);
    const child = nodeSpawn(helper, ["lease-supervise", storage], { env: {}, stdio: ["pipe", "pipe", "ignore"], detached: true, shell: false, windowsHide: true });
    try {
      await new Promise<void>((resolve, reject) => { child.once("spawn", resolve); child.once("error", reject); });
      child.stdin.end(JSON.stringify(request) + "\n");
      const line = await timeout(new Promise<string>((resolve, reject) => {
        let data = "";
        child.stdout.setEncoding("utf8");
        child.stdout.on("data", (chunk: string) => { data += chunk; if (data.length > 4096) reject(new Error("envelope")); else if (data.includes("\n")) resolve(data.slice(0, data.indexOf("\n"))); });
        child.stdout.once("end", () => reject(new Error("closed")));
      }), 30000);
      const value = object(JSON.parse(line));
      if (value.supervisorPid !== child.pid || !Number.isSafeInteger(value.childPid) || (value.childPid as number) <= 1) throw new Error("identity");
      child.stdout.destroy(); child.unref();
      return { pid: value.childPid as number, supervisorPid: child.pid!, supervisorExited: async () => child.exitCode !== null || child.signalCode !== null };
    } catch {
      child.stdout.destroy();
      // Report an exit only when the retained child ended by status, never by signal.
      await new Promise<void>(resolve => { if (child.exitCode !== null || child.signalCode !== null) resolve(); else { const timer = setTimeout(resolve, 2000); child.once("exit", () => { clearTimeout(timer); resolve(); }); } });
      throw new SupervisorLaunchError(child.exitCode !== null && child.signalCode === null ? child.exitCode : undefined);
    }
  },
  async clock(helper) {
    if (!path.isAbsolute(helper)) throw new ServiceError("Lease supervisor path must be absolute.", 400);
    const result = spawnSync(helper, ["lease-clock"], { env: {}, shell: false, encoding: "utf8", timeout: 1000, maxBuffer: 1024, windowsHide: true });
    try {
      if (result.error || result.status !== 0) throw new Error();
      const value = object(JSON.parse(result.stdout));
      if (value.version !== 1 || typeof value.bootSessionID !== "string" || typeof value.continuous !== "number" || !Number.isFinite(value.continuous) || value.continuous < 0) throw new Error();
      return { version: 1, bootSessionID: value.bootSessionID, continuous: value.continuous };
    } catch { throw new ServiceError("Native lease clock is unavailable.", 409, { outcome: "unknown" }); }
  },
  async groupAbsent(pgid) {
    if (!Number.isSafeInteger(pgid) || pgid <= 1) return false;
    try { process.kill(-pgid, 0); return false; } catch (error) { return (error as NodeJS.ErrnoException).code === "ESRCH"; }
  },
  async status(helper, storage) {
    if (!path.isAbsolute(helper) || !path.isAbsolute(storage)) throw new ServiceError("Lease supervisor paths must be absolute.", 400);
    const result = spawnSync(helper, ["lease-status", storage], { env: {}, shell: false, encoding: "utf8", timeout: 2000, maxBuffer: 1024, windowsHide: true });
    try {
      if (result.error || result.status !== 0) throw new Error();
      const value = object(JSON.parse(result.stdout));
      if (value.version !== 1 || typeof value.bootSessionID !== "string" || typeof value.continuous !== "number" || !Number.isFinite(value.continuous) || value.continuous < 0 || !["held", "free", "absent"].includes(String(value.supervisor))) throw new Error();
      return { version: 1, bootSessionID: value.bootSessionID, continuous: value.continuous, supervisor: value.supervisor as "held" | "free" | "absent" };
    } catch { throw new ServiceError("Native lease supervisor status is unavailable.", 409, { outcome: "unknown" }); }
  },
  async simulatorTree(helper, storage, deviceSet, udid, recovery) {
    if (!path.isAbsolute(helper) || !path.isAbsolute(storage) || !path.isAbsolute(deviceSet)) throw new ServiceError("Lease supervisor paths must be absolute.", 400);
    // The helper bounds its own inventory at ten seconds; this is only the outer limit.
    const verb = recovery === "probe" ? "lease-simulator-recover" : recovery === "finish" ? "lease-simulator-recover-finish" : "lease-simulator-status";
    const result = spawnSync(helper, [verb, storage, deviceSet, udid], { env: {}, shell: false, encoding: "utf8", timeout: 15000, maxBuffer: 1024, windowsHide: true });
    try {
      if (result.error || result.status !== 0) throw new Error();
      const value = object(JSON.parse(result.stdout));
      if (value.version !== 1 || !["absent", "present", "unknown"].includes(String(value.tree)) || typeof value.observed !== "boolean") throw new Error();
      return { tree: value.tree as "absent" | "present" | "unknown", observed: value.observed, ...(value.recovering === true && { recovering: true as const }) };
    } catch { throw new ServiceError("Leased simulator process inventory is unavailable.", 409, { outcome: "unknown" }); }
  },
  async commandLines() {
    // Full-width argv for every process this account can see; truncation would hide a match.
    const result = spawnSync("/bin/ps", ["-axww", "-o", "command="], { env: {}, shell: false, encoding: "utf8", timeout: 5000, maxBuffer: 64 * 1048576, windowsHide: true });
    if (result.error || result.status !== 0) throw new ServiceError("Process inventory is unavailable.", 409, { outcome: "unknown" });
    return result.stdout.split("\n").filter(Boolean);
  },
};
/** Freshness uses a suspend-aware native clock, never civil time or awake-only hrtime. */
export function nativeElapsedClock(config: RecordValue): () => number {
  return () => {
    if (process.platform === "linux") {
      const value = Number(fs.readFileSync("/proc/uptime", "utf8").split(" ")[0]);
      if (!Number.isFinite(value) || value < 0) throw new ServiceError("Continuous host clock is unavailable."); return value;
    }
    const result = spawnSync(mobileNativeHelper(config), ["clock"], { env: {}, shell: false, encoding: "utf8", timeout: 1000, maxBuffer: 1024, windowsHide: true });
    const value = Number(result.stdout?.trim());
    if (result.error || result.status !== 0 || !result.stdout?.trim() || !Number.isFinite(value) || value < 0) throw new ServiceError("Continuous native mobile clock is unavailable.", 409, { code: "capability_unsupported" }); return value;
  };
}

export function nativeShells(helper: string | NodeNativeHelperSelection, requireCleanExit = false): ShellAdapter {
  return { async open(argv, env) {
    const rpc = helper instanceof NodeNativeHelperSelection ? helper.open(["pty"], env) : new NativeRpc(helper, ["pty"], env);
    try { await rpc.call("ptyOpen", { argv: [...argv] }); } catch (error) { await rpc.release().catch(() => {}); throw error; }
    let buffer = Buffer.alloc(0), base = 0, cursor = 0, exited = false, exitCode: unknown = null, closed = false, failure: unknown, polling: Promise<void> | undefined;
    const poll = async () => {
      if (closed) return;
      if (polling) return polling;
      polling = (async () => { const value = object(await rpc.call("ptyRead")), data = decodeNative(value.data); buffer = Buffer.concat([buffer, data]); cursor += data.length;
        if (buffer.length > 1048576) { const lost = buffer.length - 1048576; buffer = buffer.subarray(lost); base += lost; }
        exited = value.exited === true; exitCode = value.exitCode;
      })();
      try { await polling; } finally { polling = undefined; }
    };
    let timer: ReturnType<typeof setTimeout> | undefined, closing: Promise<void> | undefined;
    const pump = async () => { try { await poll(); if (!closed && !exited) { timer = setTimeout(() => { void pump(); }, 50); timer.unref(); } } catch (error) { failure = error; } };
    void pump();
    return {
      read: async offset => { if (!Number.isSafeInteger(offset) || offset < 0) throw new ServiceError("Invalid shell offset.", 400); if (failure) throw failure; await poll(); if (offset > cursor) throw new ServiceError("Shell cursor exceeds output.", 400); return { data: buffer.subarray(Math.max(0, offset - base)).toString("base64"), offset: cursor, truncated: offset < base, exited, exitCode }; },
      write: async value => { if (closed) throw new ServiceError("Shell is closed."); const data = Buffer.from(value); for (let at = 0; at < data.length; at += 65536) await rpc.call("ptyWrite", { data: data.subarray(at, at + 65536).toString("base64") }); return { written: data.length }; },
      resize: async (rows, cols) => { if (closed) throw new ServiceError("Shell is closed."); await rpc.call("ptyResize", { rows, cols }); return { rows, cols }; },
      close: () => closing ??= (async () => {
        closed = true;
        if (timer) clearTimeout(timer);
        await polling?.catch(() => {});
        await rpc.release(requireCleanExit);
      })(),
    };
  } };
}
function nativeAdapters(config: RecordValue, selection?: NodeNativeHelperSelection): Pick<MobileTransport, "files" | "shells"> {
  const helper = selection ?? mobileNativeHelper(config);
  return { files: nativeContainerFiles(helper), shells: nativeShells(helper, config.provider === "android") };
}

/** One host-owned selection shared by every scoped files/PTY adapter using this helper.
 * A lost scoped connection remains counted: process exit alone cannot prove workload cleanup.
 */
export class NodeNativeHelperSelection {
  private active = 0;
  private fenced = false;
  private probe: NativeRpc | undefined;
  private proof: { binding: string; acknowledgement: string } | undefined;
  constructor(private helper: string, readonly helperId = "mobile-native") {}
  open(args: string[], env: Record<string, string>): NativeRpc {
    if (this.fenced) throw new Error("Native helper admission is fenced");
    this.active++;
    try { return new NativeRpc(this.helper, args, env, () => { this.active--; }); }
    catch (error) { this.active--; throw error; }
  }
  block(): void { this.fenced = true; }
  async fence(): Promise<void> {
    if (this.fenced) throw new Error("Native helper admission is already fenced");
    this.fenced = true;
    if (this.active !== 0) throw new Error("Native helper has active or uncertain handles");
    if (this.probe) { await this.probe.release(); this.probe = undefined; this.proof = undefined; }
  }
  async acknowledge(executable: string, binding: string): Promise<string> {
    if (!this.fenced || this.active !== 0 || this.probe) throw new Error("Native helper boundary is not closed");
    this.probe = new NativeRpc(executable, ["pty"], {}, () => {});
    const acknowledgement = await this.probe.identity(binding);
    this.proof = { binding, acknowledgement };
    return acknowledgement;
  }
  inspect(binding: string): string | undefined {
    return !this.fenced && this.probe?.alive() && this.proof?.binding === binding ? this.proof.acknowledgement : undefined;
  }
  commit(executable: string, binding: string): void {
    if (!this.probe?.alive() || this.proof?.binding !== binding) throw new Error("Native helper instance is no longer owned");
    this.helper = executable; this.fenced = false;
  }
  /** Does not stop active handles; only closes the idle identity probe. */
  async close(): Promise<void> {
    if (this.active) throw new Error("Native helper has active or uncertain handles");
    this.fenced = true;
    if (this.probe) { await this.probe.release(); this.probe = undefined; this.proof = undefined; }
  }
}
