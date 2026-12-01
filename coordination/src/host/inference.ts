import { createHash } from "node:crypto";
import { execFileSync } from "node:child_process";
import { readFileSync, statfsSync } from "node:fs";
import { platform } from "node:os";
import { ServiceError } from "../errors.ts";
import { modelJobCanRelease, modelReceiptMatches, parseModelJob } from "../model-job.ts";
import type { ModelJob } from "../model-job.ts";
import type { SqliteStore } from "../sqlite.ts";
import { terminal, normalizeReport, inferenceOffer, inferenceRequest, inferenceSubmission } from "../protocol/inference.ts";
import type { InferenceModel, InferenceReport, InferenceAssignment } from "../protocol/inference.ts";

export const MiB = 1024 ** 2, GiB = 1024 ** 3;

export interface MemorySample { physical: number; available: number; normal: boolean; written: number }
function sampleValid(sample: MemorySample): MemorySample {
  if (![sample.physical, sample.available, sample.written].every(n => Number.isSafeInteger(n) && n >= 0) || sample.physical <= 0 || sample.available > sample.physical || typeof sample.normal !== "boolean") throw new Error("Invalid host memory telemetry.");
  return sample;
}
export function macMemorySample(vmstat: string, physical: number, pressure: number): MemorySample {
  const page = Number(/page size of (\d+) bytes/.exec(vmstat)?.[1]);
  if (!Number.isSafeInteger(page) || page < 1) throw new Error("Invalid memory page size.");
  const counts = new Map([...vmstat.matchAll(/^(.+?):\s+(\d+)\./gm)].map(match => [match[1]!, Number(match[2])]));
  const count = (key: string): number => {
    const n = counts.get(key);
    if (n === undefined || !Number.isSafeInteger(n) || n < 0) throw new Error("Missing memory counter.");
    return n;
  };
  const capacity = Math.max(0, physical - page * (count("Pages wired down") + count("Pages occupied by compressor")));
  const free = Math.min(page * count("Pages free"), capacity);
  const cache = Math.min(page * Math.max(0, count("File-backed pages") - count("Pages speculative")), capacity - free);
  const purgeable = Math.min(page * count("Pages purgeable"), capacity - free - cache);
  if (!Number.isFinite(pressure)) throw new Error("Missing memory pressure.");
  return sampleValid({ physical, available: free + cache + purgeable, normal: pressure === 1, written: count("Swapouts") * page });
}
export function linuxMemorySample(meminfo: string, vmstat: string, page: number): MemorySample {
  const info = new Map([...meminfo.matchAll(/^(\w+):\s+(\d+) kB/gm)].map(match => [match[1], Number(match[2]) * 1024]));
  const physical = info.get("MemTotal")!, available = info.get("MemAvailable")!;
  const swap = /(?:^|\n)pswpout\s+(\d+)(?:\n|$)/.exec(vmstat)?.[1];
  if (swap === undefined || !Number.isSafeInteger(page) || page < 1) throw new Error("Missing swap counter or page size.");
  return sampleValid({ physical, available, normal: available >= Math.max(2 * GiB, Math.floor(physical / 10)), written: Number(swap) * page });
}
/** Invoked only by an explicitly configured runner, never by controller admission. */
export function memorySample(): MemorySample {
  const command = (path: string, args: string[]): string => execFileSync(path, args, { timeout: 3000, maxBuffer: MiB, encoding: "utf8", env: { PATH: "/usr/bin:/bin:/usr/sbin:/sbin", LC_ALL: "C" }, stdio: ["ignore", "pipe", "pipe"] });
  if (platform() === "darwin") return macMemorySample(command("/usr/bin/vm_stat", []), Number(command("/usr/sbin/sysctl", ["-n", "hw.memsize"])), Number(command("/usr/sbin/sysctl", ["-n", "kern.memorystatus_vm_pressure_level"])));
  if (platform() === "linux") return linuxMemorySample(readFileSync("/proc/meminfo", "utf8"), readFileSync("/proc/vmstat", "utf8"), Number(command("/usr/bin/getconf", ["PAGESIZE"])));
  throw new Error("Host memory admission supports Mac and Linux only.");
}

/** Cache-aware estimates, not an OS reservation or native fit evidence. Missing telemetry blocks work. */
export class ResourceGuard {
  private history: Array<{ time: number; written: number }> = [];
  constructor(readonly directory: string, readonly sample: () => MemorySample = memorySample,
    readonly clock: () => number = () => performance.now() / 1000,
    readonly freeDisk: () => number = () => { const stat = statfsSync(directory); return stat.bavail * stat.bsize; }) {}
  restriction(budgetMiB: number, running = false): string | undefined {
    try {
      const sample = sampleValid(this.sample()), now = this.clock();
      if (!Number.isSafeInteger(budgetMiB) || budgetMiB < 1 || !Number.isFinite(now) || now < 0) throw new Error("Invalid admission sample.");
      const last = this.history.at(-1);
      if (last && (sample.written < last.written || now < last.time)) this.history = [];
      // At most one bucket per second keeps a 30-second baseline even under fast polling.
      const previous = this.history.at(-1);
      if (!previous || Math.floor(previous.time) !== Math.floor(now)) this.history.push({ time: now, written: sample.written });
      while (this.history.length > 1 && this.history[1]!.time <= now - 30) this.history.shift();
      if (this.history.length < 2) return "Collecting a baseline for active swap traffic.";
      if (!sample.normal) return "Waiting for normal system memory pressure.";
      if (sample.written - this.history[0]!.written >= 32 * MiB) return "Waiting for SSD swap activity to settle.";
      if (sample.available < Math.max(2 * GiB, Math.floor(sample.physical / 10)) + (running ? 0 : budgetMiB * MiB)) return "Waiting for RAM after reclaimable cache and system headroom.";
      const disk = this.freeDisk();
      if (!Number.isFinite(disk) || disk < 0) throw new Error("Invalid disk telemetry.");
      if (disk < 2 * GiB) return "Waiting for at least 2 GiB of free disk space.";
      return undefined;
    } catch { return "Host memory or disk telemetry is unavailable."; }
  }
}

/** Adapter must use owned execution with a durable launch journal, no pull/retry, isolated
 * credentials/environment, pinned local inventory and positive process-group cleanup.
 * Existing Rust model-execution implements that execution boundary for model-job routes;
 * its standalone HTTP loop does not consume these legacy heartbeat assignments.
 */
export interface InferenceExecutor {
  execute(submission: ModelJob, control: () => "continue" | "cancel" | "fence", restriction: () => string | undefined): Promise<ModelJob>;
}
interface RunnerReceipt { fingerprint: string; report: string }

/** Portable legacy runner state machine. A real executor is explicit; no subprocess or
 * network fallback exists here. Keep this private runner store separate from controller state.
 */
export class InferenceRunner {
  private busy = false;
  private waiting = new Map<string, number>();
  constructor(readonly store: SqliteStore, readonly models: InferenceModel[], readonly guard: ResourceGuard,
    readonly executor?: InferenceExecutor, readonly clock: () => number = () => performance.now() / 1000) {
    store.transaction(db => db.exec("CREATE TABLE IF NOT EXISTS inference_runner_receipts (job TEXT PRIMARY KEY, fingerprint TEXT NOT NULL, report TEXT NOT NULL)"));
  }
  private save(id: string, fingerprint: string, report: InferenceReport): void {
    this.store.transaction(db => db.prepare("INSERT INTO inference_runner_receipts VALUES (?,?,?) ON CONFLICT(job) DO UPDATE SET report=excluded.report WHERE fingerprint=excluded.fingerprint").run(id, fingerprint, JSON.stringify(report)));
  }
  async reconcile(job: InferenceAssignment, control: () => "continue" | "cancel" | "fence", started: () => void = () => {}): Promise<InferenceReport> {
    if (this.busy) throw new ServiceError("Inference execution is already in progress.", 409);
    this.busy = true;
    try {
      const submission = inferenceSubmission(job);
      const fingerprint = createHash("sha256").update(JSON.stringify({ host: job.hostId, request: inferenceRequest(job.request), definition: inferenceOffer({ runtime: "ollama", models: [job.definition] }).models[0] })).digest("hex");
      const previous = this.store.transaction(db => db.prepare("SELECT * FROM inference_runner_receipts WHERE job=?").get(job.id) as unknown as RunnerReceipt | undefined);
      if (previous) {
        if (previous.fingerprint !== fingerprint) return { state: "unknown", detail: "Local inference identity conflicts with the assignment.", stopped: false, cleanup: "pending" };
        const report = JSON.parse(previous.report) as InferenceReport;
        if (terminal(report.state)) return report;
        return { state: "unknown", detail: "Previous inference outcome is uncertain. Fence the old runtime; this job will not be replayed.", stopped: false, cleanup: "pending" };
      }
      let cancelRequested = job.desired === "cancelled";
      const checkedControl = (): "continue" | "cancel" | "fence" => {
        const signal = control();
        if (signal === "cancel") cancelRequested = true;
        return signal;
      };
      const signal = checkedControl();
      if (signal === "fence") return { state: "waitingForResources", detail: "Controller contact is not fresh; no runtime was started." };
      let report: InferenceReport | undefined;
      if (job.desired === "cancelled" || signal === "cancel") {
        report = { state: "cancelled", cancelRequested: true, stopped: true, cleanup: "complete" };
      } else if (!this.models.some(model => JSON.stringify(inferenceOffer({ runtime: "ollama", models: [model] }).models[0]) === JSON.stringify(inferenceOffer({ runtime: "ollama", models: [job.definition] }).models[0]))) {
        report = { state: "failed", detail: "The pinned model contract is no longer installed on this host.", stopped: true, cleanup: "complete" };
      } else if (!this.executor) {
        return { state: "waitingForResources", detail: "Owned model execution adapter is not configured; no runtime was started." };
      } else {
        const reason = this.guard.restriction(job.definition.resources.memoryMiB);
        if (reason) {
          const now = this.clock(), since = this.waiting.get(job.id) ?? now;
          this.waiting.set(job.id, since);
          if (now - since < 600) return { state: "waitingForResources", detail: reason };
          report = { state: "failed", detail: `Resource wait expired: ${reason}`, stopped: true, cleanup: "complete" };
        }
      }
      // The unique insert arbitrates concurrent runner processes before any launch or receipt.
      const won = this.store.transaction(db => db.prepare("INSERT OR IGNORE INTO inference_runner_receipts VALUES (?,?,?)").run(job.id, fingerprint, JSON.stringify(report ?? { state: "running" })).changes);
      if (!won) return { state: "unknown", detail: "Another runner invocation owns the durable inference receipt.", stopped: false, cleanup: "pending" };
      if (!report) {
        try {
          started();
          const receipt = parseModelJob(await this.executor!.execute(submission, checkedControl, () => this.guard.restriction(job.definition.resources.memoryMiB, true)));
          if (!modelReceiptMatches(submission, receipt) || receipt.message.type !== "receipt") throw new Error("Execution receipt identity mismatch.");
          const message = receipt.message;
          if (!terminal(message.state) && message.state !== "unknown") throw new Error("Execution returned without a durable outcome.");
          report = normalizeReport({ state: message.state, stopped: message.stopped, cleanup: message.cleanup, cancelRequested: message.cancelRequested,
            ...(message.result ? { result: message.result } : {}) }, { id: job.id, host: job.hostId, desired: cancelRequested ? "cancelled" : "running", request: JSON.stringify(job.request) });
          if (message.state === "succeeded" && !modelJobCanRelease(receipt)) report.detail = "Generation returned, but process stop or cleanup remains unconfirmed.";
        } catch { report = { state: "unknown", detail: "Execution or cleanup is uncertain; inspect the durable owned executor journal.", stopped: false, cleanup: "pending" }; }
      }
      this.waiting.delete(job.id);
      this.save(job.id, fingerprint, report);
      return report;
    } finally { this.busy = false; }
  }

  /** One job per worker turn. A prior launch with no terminal receipt blocks new work. */
  async work(jobs: InferenceAssignment[], control: (job: InferenceAssignment) => "continue" | "cancel" | "fence"): Promise<{ id: string; report: InferenceReport } | undefined> {
    const uncertain = this.store.transaction(db => db.prepare("SELECT job,report FROM inference_runner_receipts").all().find(row => {
      const report = JSON.parse(String(row.report)) as InferenceReport;
      return !terminal(report.state) || !report.stopped || report.cleanup !== "complete";
    }));
    if (uncertain) {
      const job = jobs.find(job => job.id === uncertain.job);
      return job ? { id: job.id, report: await this.reconcile(job, () => control(job)) } : undefined;
    }
    const pending = jobs.filter(job => job.reservationHeld);
    const next = pending.find(job => job.desired === "cancelled") ?? pending[0];
    return next ? { id: next.id, report: await this.reconcile(next, () => control(next)) } : undefined;
  }
}
