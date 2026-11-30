import { lstatSync, readdirSync } from "node:fs";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import { ServiceError } from "../errors.ts";
import { contactFresh, noLinks, present, privateDirectory, readRecord } from "../runtime-process.ts";
import type { RecordValue } from "../runtime-process.ts";
import { ArchiveJournal, failure } from "./archive-io.ts";
import { ColdHostWork, coldWorkJournal, workBinding } from "./host-work.ts";
import type { ColdHostTarget } from "./host-work.ts";
import { COLD_HEARTBEAT_BATCH, COLD_STORAGE_VERSION, coldStorageErrors, parseColdArchivePin,
  parseColdAssignmentFence, parseColdControllerHeartbeat, parseColdMachineIdentity, parseColdStoreConfig, parseColdWorkReport } from "./contracts.ts";
import type { ColdArchivePin, ColdHostHeartbeat, ColdStore, ColdStoreConfig, ColdWorkReport, ColdWorkTask } from "./contracts.ts";
import { openColdStore } from "./store.ts";

const uuid = /^[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}$/;
const releasePhases = ["park-abort", "restore-abort", "restore-delete", "parked-delete"];
interface Evidence {
  report: ColdWorkReport;
  delivery?: "accepted" | "rejected";
  rejectionCode?: string;
}
interface MachineJournal {
  generation: number;
  fenced: boolean;
  task?: ColdWorkTask;
  assignment?: RecordValue;
  parked?: { pin: ColdArchivePin; archiveId: string; storeId: string; assignmentSha256: string };
  reports: Evidence[];
  tooLate?: ColdWorkTask;
}
interface Snapshot {
  machineId: string;
  evidence: Evidence;
}
interface Directive {
  task: ColdWorkTask;
  assignment: RecordValue | undefined;
  sent: number;
}
interface Active {
  directive: Directive;
  controller: AbortController;
  usesStore: boolean;
  done: Promise<void>;
}
type OpenStore = typeof openColdStore;
type OpenedStore = Awaited<ReturnType<OpenStore>>;

export interface ColdHostOptions {
  state: string;
  now(): number;
  config(): unknown;
  hostId(): string | undefined;
  storage(): string | undefined;
  admission(): boolean;
  busy(id: string): boolean;
  closeAccess(id: string): Promise<void>;
  target(machineId: string, assignment: RecordValue | undefined): ColdHostTarget;
  log(message: string): void;
  openStore?: OpenStore;
}

function fields(task: ColdWorkTask) {
  return { ...workBinding(task), phase: task.phase, ...("abortId" in task ? { abortId: task.abortId } : {}) };
}

function knownTask(task: ColdWorkTask): ColdWorkTask {
  const identity = fields(task);
  if (task.phase === "park-upload") {
    const { machineId, hostId, ownerId, name, template: { id, revision, arch }, diskGiB, assignmentSha256 } = parseColdMachineIdentity(task.machine, true);
    return { ...identity, phase: task.phase, formatVersion: 1, machine: {
      machineId, hostId, ownerId, name, template: { id, revision, arch }, diskGiB, assignmentSha256,
    } };
  }
  let archive: ColdArchivePin | null = null;
  if (task.archive !== null) {
    const { formatVersion, manifestSha256, manifestBytes, logicalBytes, archiveBytes } = parseColdArchivePin(task.archive, true);
    archive = { formatVersion, manifestSha256, manifestBytes, logicalBytes, archiveBytes };
  }
  return { ...identity, archive, ...("abandonId" in task ? { abandonId: task.abandonId } : {}) } as ColdWorkTask;
}
const same = (left: unknown, right: unknown): boolean => JSON.stringify(left) === JSON.stringify(right);

function assignmentScope(machine: RecordValue | undefined): unknown {
  if (!machine) return null;
  const { id, desired, templateId, template, resources, lease, warm, coldStorageFence, deletion, powerOffRequest, preparation } = machine;
  return { id, desired, templateId, template, resources, lease, warm, coldStorageFence, deletion, powerOffRequest, preparation };
}

function acceptedProof(record: MachineJournal, task: ColdWorkTask): boolean {
  return record.reports.some(e => e.delivery === "accepted" && e.report.state === "complete" && e.report.phase === task.phase &&
    e.report.generation === task.generation && e.report.requestId === task.requestId &&
    ("abortId" in task ? "abortId" in e.report && e.report.abortId === task.abortId : true));
}

function released(record: MachineJournal, task: ColdWorkTask): boolean {
  return record.reports.some(e => e.delivery === "accepted" && e.report.state === "released" &&
    e.report.generation === task.generation && e.report.phase === task.phase && e.report.requestId === task.requestId);
}

function advance(record: MachineJournal, task: ColdWorkTask): boolean {
  const old = record.task;
  if (!old || old.generation < task.generation) {
    if (task.phase === "park-upload" || task.phase === "park-abort") {
      return !record.parked && (!old || released(record, old)) &&
        (task.phase !== "park-abort" || task.archive === null);
    }
    const parked = record.parked;
    return !!parked && (task.phase === "restore-publish" || task.phase === "restore-abort" || task.phase === "parked-delete") &&
      task.archiveId === parked.archiveId && task.storeId === parked.storeId &&
      (task.phase === "restore-abort" || task.assignmentSha256 === parked.assignmentSha256) && same(task.archive, parked.pin) &&
      !!old && acceptedProof(record, old) && (old.phase === "park-remove" || old.phase === "restore-abort" && released(record, old));
  }
  if (!same(workBinding(old), workBinding(task))) return false;
  if ("abortId" in task && record.tooLate && same(fields(record.tooLate), fields(task)) && old.phase !== task.phase) return false;
  if (same(old, task)) return true;
  if (!record.fenced) return false;
  if (old.phase === "restore-delete" && task.phase === old.phase && same(old.archive, task.archive) && !old.abandonId && task.abandonId) return true;
  if ((old.phase === "park-remove" && task.phase === "park-abort" || old.phase === "restore-publish" && task.phase === "restore-abort") &&
      same(old.archive, task.archive)) return true;
  if (old.phase === "park-upload" && (task.phase === "park-remove" || task.phase === "park-abort")) {
    if (task.archive === null) return true;
    return record.reports.some(e => e.report.state === "complete" && e.report.phase === "park-upload" &&
      e.report.generation === old.generation && (task.phase === "park-abort" || e.delivery === "accepted") && same(e.report.archive, task.archive));
  }
  if (old.phase === "restore-publish" && task.phase === "restore-delete") return acceptedProof(record, old) && same(old.archive, task.archive);
  if (old.phase === "park-abort" && task.phase === "park-remove" || old.phase === "restore-abort" && task.phase === "restore-publish") {
    return same(record.tooLate, old) && same(old.archive, task.archive);
  }
  return false;
}

function fileStamp(path: string): string {
  noLinks(path);
  const stat = lstatSync(path, { bigint: true });
  return [stat.dev, stat.ino, stat.uid, stat.mode, stat.nlink, stat.size, stat.ctimeNs].join(":");
}

export function coldConfigFromFile(path: string): () => unknown {
  let stamp: string | undefined, config: unknown;
  return () => {
    const current = fileStamp(path);
    if (current !== stamp) {
      config = readRecord(path, 32 * 1024 ** 2).coldStorage;
      stamp = current;
    }
    return config;
  };
}

function credentials(config: ColdStoreConfig): string {
  if (config.kind !== "s3") return "";
  return [config.credentialsFile, config.caFile].filter((path): path is string => !!path).map(path => {
    try { return fileStamp(path); }
    catch { return "unavailable"; }
  }).join("/");
}

function version(): string {
  // Source and standard distributions include the workspace package manifest.
  for (const candidate of [
    new URL(import.meta.url.endsWith(".ts") ? "../../../package.json" : "../../../../package.json", import.meta.url),
    new URL(import.meta.url.endsWith(".ts") ? "../../package.json" : "../../../package.json", import.meta.url),
  ]) {
    try {
      const value = readRecord(fileURLToPath(candidate)).version;
      if (typeof value === "string") return value;
    } catch { /* Minimal host images carry only the coordination manifest. */ }
  }
  throw failure("uncertain", "Canaveral version is unavailable.");
}

export class ColdHost {
  private readonly directory: string;
  private records: Map<string, MachineJournal> | undefined;
  private negotiated = false;
  private directives = new Map<string, Directive>();
  private readonly active = new Map<string, Active>();
  private readonly retries = new Map<string, { task: ColdWorkTask; at: number; delay: number }>();
  private settings: ColdStoreConfig | undefined;
  private settingsKey: string | undefined;
  private store: OpenedStore | undefined;
  private readonly closingStores = new Map<OpenedStore, Promise<void>>();
  private readyUntil = -Infinity;
  private nextProbe = -Infinity;
  private probe: Promise<void> | undefined;
  private probeController: AbortController | undefined;
  private stopped = false;

  constructor(private readonly options: ColdHostOptions) {
    this.directory = join(options.state, "cold-storage");
  }

  private journals(): Map<string, MachineJournal> {
    if (this.records) return this.records;
    const records = new Map<string, MachineJournal>();
    if (present(this.directory)) {
      noLinks(this.directory);
      for (const id of readdirSync(this.directory)) {
        if (!uuid.test(id)) continue;
        const path = join(this.directory, id, "state.json");
        if (present(path)) {
          const value = readRecord(path, 64 * 1024 ** 2) as unknown as MachineJournal;
          if (!Number.isSafeInteger(value.generation) || typeof value.fenced !== "boolean" || !Array.isArray(value.reports)) {
            throw failure("uncertain", "Cold host journal is invalid.");
          }
          records.set(id, value);
        }
      }
    }
    return this.records = records;
  }

  private save(id: string, record: MachineJournal): void {
    privateDirectory(this.directory);
    new ArchiveJournal(join(this.directory, id)).write("state.json", record);
    this.journals().set(id, record);
  }

  hasRetainedState(): boolean { return this.journals().size > 0; }
  fenced(id: string): boolean {
    const record = this.journals().get(id);
    return record?.fenced === true || !!record?.reports.some(e => e.report.state === "released" && e.delivery !== "accepted");
  }
  hasWork(): boolean {
    return this.active.size !== 0 || [...this.journals().values()].some(record =>
      record.fenced && (record.task?.phase !== "park-remove" || record.generation !== record.task.generation || !acceptedProof(record, record.task)) ||
      record.reports.some(e => e.report.state === "released" && e.delivery !== "accepted"));
  }

  private ready(): boolean {
    return !!this.store && this.options.now() < this.readyUntil && !!this.options.storage();
  }

  private closeStore(store: OpenedStore | undefined): void {
    if (!store?.close || this.closingStores.has(store)) return;
    const closed = Promise.resolve().then(() => store.close!()).catch(() => {
      this.options.log("Cold storage store closure was not confirmed.");
    }).finally(() => this.closingStores.delete(store));
    this.closingStores.set(store, closed);
  }

  private refreshSettings(): void {
    let settings: ColdStoreConfig | undefined, key: string | undefined;
    try {
      const raw = this.options.config();
      if (raw !== undefined) {
        settings = parseColdStoreConfig(raw);
        key = JSON.stringify(settings) + credentials(settings);
      }
    } catch {
      key = "invalid";
      if (key !== this.settingsKey) this.options.log("Cold storage configuration is unavailable.");
    }
    if (key === this.settingsKey) return;
    this.readyUntil = -Infinity;
    this.settingsKey = key;
    this.settings = settings;
    const store = this.store;
    this.store = undefined;
    this.probeController?.abort();
    for (const work of this.active.values()) if (work.usesStore) work.controller.abort();
    this.closeStore(store);
  }

  tick(): void {
    this.refreshSettings();
    for (const [id, work] of this.active) if (!this.authorized(id, work.directive)) work.controller.abort();
    const settings = this.settings, workingStorage = this.options.storage(), hostId = this.options.hostId();
    if (this.stopped || !settings || !workingStorage || !hostId || this.probe) return;
    const now = this.options.now();
    if (!Number.isFinite(now) || now < this.nextProbe) return;
    this.nextProbe = now + 30;
    const controller = this.probeController = new AbortController();
    const signal = controller.signal;
    this.probe = Promise.resolve().then(async () => {
      const existing = this.store;
      let store = existing;
      try {
        store ??= await (this.options.openStore ?? openColdStore)(settings,
          { hostId, workingStorage, stateDirectory: this.options.state });
        signal.throwIfAborted();
        this.store = store;
        await store.preflight(signal);
        if (!signal.aborted) this.readyUntil = this.options.now() + 60;
      } catch {
        if (!signal.aborted) {
          this.readyUntil = -Infinity;
          for (const work of this.active.values()) if (work.usesStore) work.controller.abort();
          this.options.log("Cold storage preflight failed. Readiness is withdrawn.");
        } else if (!existing) {
          if (this.store === store) this.store = undefined;
          this.closeStore(store);
        }
      } finally { this.probe = undefined; this.probeController = undefined; }
    });
  }

  snapshot(): { body: ColdHostHeartbeat | undefined; sent: Snapshot[] } {
    this.tick();
    const records = this.journals(), sent: Snapshot[] = [];
    if (!this.negotiated || (!this.settings && !records.size)) return { body: undefined, sent };
    const phases = new Set<string>();
    for (const [machineId, record] of records) {
      for (const evidence of record.reports) {
        if (sent.length === COLD_HEARTBEAT_BATCH) break;
        const key = `${machineId}/${evidence.report.generation}/${evidence.report.phase}`;
        if (!evidence.delivery && !phases.has(key)) {
          phases.add(key);
          sent.push({ machineId, evidence });
        }
      }
    }
    return { body: { protocolVersion: COLD_STORAGE_VERSION, capability: this.settings ?
      { protocolVersion: COLD_STORAGE_VERSION, storeId: this.settings.storeId, ready: this.ready() } : null,
      reports: sent.map(item => item.evidence.report) }, sent };
  }

  observe(value: unknown, sent: Snapshot[], machines: RecordValue[], at: number | undefined): void {
    let extension;
    try { if (value !== undefined) extension = parseColdControllerHeartbeat(value); }
    catch { this.options.log("Cold storage heartbeat extension was refused."); }
    this.negotiated = !!extension;
    for (const machine of machines) {
      if (!Object.hasOwn(machine, "coldStorageFence")) continue;
      const id = String(machine.id);
      if (!uuid.test(id)) continue;
      try {
        const { generation } = parseColdAssignmentFence(machine.coldStorageFence);
        const old = this.journals().get(id);
        if (!old || old.generation < generation) {
          this.save(id, { ...old, reports: old?.reports ?? [], generation, fenced: true });
        }
      } catch (error) {
        if (!(error instanceof ServiceError) || error.status !== 400) throw error;
        const old = this.journals().get(id);
        if (!old?.fenced) this.save(id, { ...old, reports: old?.reports ?? [], generation: old?.generation ?? 0, fenced: true });
        this.options.log("Cold storage assignment marker was refused.");
      }
    }
    // Acknowledgements refer only to this request's exact, bounded snapshot.
    for (const { value: ack } of extension?.acknowledged.items ?? []) {
      const item = sent[ack.reportIndex];
      if (!item) continue;
      const saved = this.journals().get(item.machineId);
      if (!saved) continue;
      const record = structuredClone(saved);
      const evidence = record.reports.find(e => same(e.report, item.evidence.report));
      if (!evidence || evidence.delivery) continue;
      evidence.delivery = ack.status;
      if (ack.status === "rejected") {
        evidence.rejectionCode = ack.code;
        this.options.log(`Cold storage report rejected (${ack.code}). Local evidence is retained.`);
      } else {
        const { report } = evidence, task = record.task;
        if (task && record.generation === report.generation && same(workBinding(task), workBinding(report)) && task.phase === report.phase &&
            (!("abortId" in report) || "abortId" in task && report.abortId === task.abortId)) {
          if (report.state === "blocked" && report.code === "cold_abort_too_late") record.tooLate = task;
          if (report.state === "complete" && releasePhases.includes(report.phase)) {
            record.fenced = false;
            if (report.phase !== "restore-abort") delete record.parked;
            record.reports.push({ report: parseColdWorkReport({ ...fields(task), state: "released" }) });
          }
        }
      }
      this.save(item.machineId, record);
    }

    if (extension?.tasks.rejected.length) this.options.log("Cold storage heartbeat included invalid or duplicate tasks.");
    const next = new Map<string, Directive>(), assignments = new Map(machines.map(machine => [machine.id, machine]));
    if (extension && at !== undefined && contactFresh(at, this.options.now())) {
      for (const { value } of extension.tasks.items) {
        const task = knownTask(value), id = task.machineId;
        if (task.hostId !== this.options.hostId()) continue;
        const assignment = assignments.get(id);
        if (assignment) {
          try {
            if (assignment.desired !== "stopped" || parseColdAssignmentFence(assignment.coldStorageFence).generation !== task.generation) continue;
          } catch { continue; }
        }
        next.set(id, { task, assignment, sent: at });
      }
    }
    this.directives = next;
    for (const [id, work] of this.active) {
      const directive = next.get(id);
      if (directive && this.authorized(id, work.directive) && same(directive.task, work.directive.task) &&
          same(assignmentScope(directive.assignment), assignmentScope(work.directive.assignment))) {
        work.directive.sent = directive.sent;
      } else work.controller.abort();
    }
  }

  private authorized(id: string, directive: Directive): boolean {
    const current = this.directives.get(id);
    return !this.stopped && this.options.admission() && this.negotiated && !!current &&
      same(current.task, directive.task) && same(assignmentScope(current.assignment), assignmentScope(directive.assignment)) && contactFresh(directive.sent, this.options.now());
  }

  step(limit: number): void {
    this.tick();
    for (const [id, directive] of this.directives) {
      if (this.active.size >= limit) break;
      if (this.active.has(id) || this.options.busy(id) || !this.authorized(id, directive)) continue;
      const task = directive.task;
      const record = structuredClone(this.journals().get(id) ?? { generation: task.generation, fenced: true, reports: [] });
      if (task.generation < record.generation || !advance(record, task)) continue;
      if (record.reports.some(e => e.report.generation === task.generation && e.report.phase === task.phase &&
          (e.report.state === "complete" || e.delivery === "rejected"))) continue;
      const retry = this.retries.get(id);
      if (retry && same(retry.task, task) && this.options.now() < retry.at) continue;

      const abort = task.phase === "park-abort" || task.phase === "restore-abort";
      record.generation = task.generation;
      record.task = task;
      record.fenced = true;
      if (directive.assignment && (!abort || !record.assignment)) record.assignment = directive.assignment;
      this.save(id, record);
      const controller = new AbortController();
      const store = this.ready() && this.store?.storeId === task.storeId ? this.store : undefined;
      const usesStore = task.phase !== "restore-abort" && !(task.phase === "restore-delete" && task.abandonId) && !!store;
      const { signal } = controller;
      const throwIfAborted = signal.throwIfAborted.bind(signal);
      signal.throwIfAborted = () => {
        if (!this.authorized(id, directive)) controller.abort();
        throwIfAborted();
      };
      const done = this.execute(id, record, task, abort ? record.assignment : directive.assignment, store, signal).catch(() => {
        this.options.log("Cold storage work journal requires inspection.");
      }).finally(() => this.active.delete(id));
      this.active.set(id, { directive, controller, usesStore, done });
    }
  }

  private async execute(id: string, record: MachineJournal, task: ColdWorkTask, assignment: RecordValue | undefined,
    store: ColdStore | undefined, signal: AbortSignal): Promise<void> {
    let report: ColdWorkReport;
    try {
      await this.options.closeAccess(id);
      signal.throwIfAborted();
      const target = this.options.target(id, assignment ?? record.assignment);
      const journal = coldWorkJournal(join(this.directory, id), task, signal);
      const proof = await new ColdHostWork(task, target, journal, store, signal, version()).run();
      signal.throwIfAborted();
      report = parseColdWorkReport({ ...fields(task), state: "complete", ...proof });
    } catch (error) {
      if (signal.aborted) return;
      const errno = (error as NodeJS.ErrnoException | undefined)?.code;
      const code = error instanceof ServiceError ? error.code :
        task.phase === "restore-publish" && (errno === "ENOSPC" || errno === "EDQUOT") ? coldStorageErrors.capacity.code : "";
      if (code === coldStorageErrors.unavailable.code && store) {
        this.readyUntil = -Infinity;
        for (const [other, work] of this.active) if (other !== id && work.usesStore) work.controller.abort();
      }
      const state = code === coldStorageErrors.unavailable.code || code === coldStorageErrors.capacity.code && task.phase === "restore-publish" ? "retrying" : "blocked";
      try { report = parseColdWorkReport({ ...fields(task), state, code }); }
      catch { report = parseColdWorkReport({ ...fields(task), state: "blocked", code: coldStorageErrors.uncertain.code }); }
      const last = this.retries.get(id);
      const delay = state === "retrying" ? Math.min(60, last && same(last.task, task) ? last.delay * 2 : 1) : 5;
      this.retries.set(id, { task, at: this.options.now() + delay, delay });
    }
    // An acknowledgement may have updated the same record during the effect.
    const current = this.journals().get(id);
    if (!current || current.generation !== task.generation || !same(current.task, task)) return;
    const next = structuredClone(current);
    if (report.state === "complete" && task.phase === "park-remove") {
      next.parked = { pin: task.archive, archiveId: task.archiveId, storeId: task.storeId, assignmentSha256: task.assignmentSha256 };
    }
    if (!next.reports.some(e => same(e.report, report))) {
      next.reports.push({ report });
      this.save(id, next);
      if (report.state !== "complete" && report.state !== "released") this.options.log(`Cold storage ${task.phase} ${report.state} (${report.code}).`);
    }
  }

  async close(): Promise<void> {
    this.stopped = true;
    this.probeController?.abort();
    for (const work of this.active.values()) work.controller.abort();
    await Promise.all([...this.active.values()].map(work => work.done).concat(this.probe ?? []));
    this.closeStore(this.store);
    this.store = undefined;
    await Promise.all(this.closingStores.values());
  }
}
