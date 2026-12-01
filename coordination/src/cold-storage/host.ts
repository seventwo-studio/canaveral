import { createHash } from "node:crypto";
import { lstatSync, readdirSync, realpathSync, rmSync, unlinkSync } from "node:fs";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import { ServiceError, object } from "../errors.ts";
import { contactFresh, noLinks, present, privateDirectory, readRecord } from "../runtime-process.ts";
import type { RecordValue } from "../runtime-process.ts";
import { ArchiveJournal, archivePrefix, failure } from "./archive-io.ts";
import { ColdHostWork, coldWorkJournal, workBinding } from "./host-work.ts";
import type { ColdHostTarget } from "./host-work.ts";
import { COLD_HEARTBEAT_BATCH, COLD_STORAGE_VERSION, coldStorageErrors, parseColdArchivePin,
  parseColdAssignmentFence, parseColdControllerHeartbeat, parseColdMachineIdentity, parseColdStoreConfig, parseColdWorkReport, parseColdWorkTask } from "../protocol/cold-storage.ts";
import type { ColdArchivePin, ColdHostHeartbeat, ColdStore, ColdStoreConfig, ColdWorkReceipt, ColdWorkReport, ColdWorkTask } from "../protocol/cold-storage.ts";
import { openColdStore } from "./store.ts";

const uuid = /^[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}$/;
const releasePhases = ["park-abort", "restore-abort", "restore-delete", "parked-delete"];
interface Evidence {
  report: ColdWorkReport;
  delivery?: "accepted" | "rejected" | "superseded";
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
  invalidMarker?: true;
  settled?: ColdWorkReceipt;
  prune?: { generations: number[]; archiveId?: string };
}
interface Snapshot {
  machineId: string;
  evidence: Evidence;
}
interface Directive {
  task: ColdWorkTask;
  assignment: RecordValue | undefined;
  sent: number;
  rejected: Set<string>;
  verifiedStore?: ColdStore;
  contention?: { since: number; delay: number; at: number };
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
  target(machineId: string, assignment: RecordValue | undefined, task: ColdWorkTask): ColdHostTarget;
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

function matchesReport(task: ColdWorkTask, report: ColdWorkReport): boolean {
  return same(workBinding(task), workBinding(report)) && task.phase === report.phase &&
    (!("abortId" in task) || "abortId" in report && task.abortId === report.abortId);
}

function resumeAfterAbort(task: ColdWorkTask): ColdWorkTask | undefined {
  if (task.phase === "park-abort" && task.archive) return { ...workBinding(task), phase: "park-remove", archive: task.archive };
  if (task.phase === "restore-abort") return { ...workBinding(task), phase: "restore-publish", archive: task.archive };
}

function acceptedProof(record: MachineJournal, task: ColdWorkTask): boolean {
  if (record.settled && matchesReport(task, record.settled)) return true;
  return record.reports.some(e => e.delivery === "accepted" && e.report.state === "complete" && e.report.phase === task.phase &&
    e.report.generation === task.generation && e.report.requestId === task.requestId &&
    ("abortId" in task ? "abortId" in e.report && e.report.abortId === task.abortId : true));
}

function released(record: MachineJournal, task: ColdWorkTask): boolean {
  if (record.settled && matchesReport(task, record.settled)) return true;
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

export function coldConfigFromFile(path: string, now: () => number): () => unknown {
  let stamp: string | undefined, config: unknown, error: unknown, next = -Infinity;
  // Resolve operator-selected system aliases (such as /etc on macOS) once.
  try { path = realpathSync(path); } catch { /* The regular read reports the error. */ }
  return () => {
    const time = now();
    if (time >= next) {
      next = time + 10;
      try {
        const current = fileStamp(path);
        if (current !== stamp) {
          config = readRecord(path, 32 * 1024 ** 2).coldStorage;
          stamp = current;
        }
        error = undefined;
      } catch (failure) { error = failure; }
    }
    if (error) throw error;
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
  private readonly invalidJournals = new Set<string>();
  private invalidRoot = false;
  private firstProbeUntil = -Infinity;
  private firstProbeFinished = false;
  private directives = new Map<string, Directive>();
  private readonly active = new Map<string, Active>();
  private readonly retries = new Map<string, { task: ColdWorkTask; at: number; delay: number; state: string }>();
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

  private quarantine(id: string): void {
    if (!this.invalidJournals.has(id)) this.options.log(`Invalid cold storage journal for ${id}; assignment is fenced.`);
    this.invalidJournals.add(id);
    this.active.get(id)?.controller.abort();
  }

  private journals(): Map<string, MachineJournal> {
    if (this.records) return this.records;
    const records = this.records = new Map<string, MachineJournal>();
    try {
      if (!present(this.directory)) return records;
      noLinks(this.directory);
      for (const id of readdirSync(this.directory)) {
        if (!uuid.test(id)) continue;
        try {
          const dir = join(this.directory, id), path = join(dir, "state.json");
          noLinks(dir);
          if (!lstatSync(dir).isDirectory()) throw failure("uncertain", "Invalid cold journal directory.");
          if (!present(path)) {
            const entries = readdirSync(dir, { withFileTypes: true });
            if (entries.some(entry => !entry.isFile() || !entry.name.startsWith(".") ||
                !entry.name.endsWith(".tmp") || !uuid.test(entry.name.slice(1, -4)))) {
              this.quarantine(id);
            } else {
              // No work can have started until the first state record was published.
              for (const entry of entries) unlinkSync(join(dir, entry.name));
            }
            continue;
          }
          const value = readRecord(path, 64 * 1024 ** 2) as unknown as MachineJournal;
          if (!Number.isSafeInteger(value.generation) || value.generation < 0 ||
              typeof value.fenced !== "boolean" || !Array.isArray(value.reports) ||
              value.invalidMarker !== undefined && value.invalidMarker !== true) {
            throw failure("uncertain", "Cold host journal is invalid.");
          }
          for (const task of [value.task, value.tooLate]) if (task && parseColdWorkTask(task).machineId !== id) {
            throw failure("uncertain", "Cold journal task belongs to another machine.");
          }
          if (value.assignment && object(value.assignment).id !== id) {
            throw failure("uncertain", "Cold journal assignment belongs to another machine.");
          }
          if (value.parked) {
            const parked = object(value.parked);
            parseColdArchivePin(parked.pin);
            if (!uuid.test(String(parked.archiveId)) || !uuid.test(String(parked.storeId)) ||
                !/^[a-f0-9]{64}$/.test(String(parked.assignmentSha256))) throw failure("uncertain", "Cold parked binding is invalid.");
          }
          for (const entry of value.reports) {
            if (parseColdWorkReport(entry.report).machineId !== id ||
                entry.delivery !== undefined && !["accepted", "rejected", "superseded"].includes(entry.delivery)) {
              throw failure("uncertain", "Cold journal report is invalid.");
            }
          }
          if (value.settled && (parseColdWorkReport(value.settled).machineId !== id ||
              value.settled.state !== "complete" || !releasePhases.includes(value.settled.phase))) {
            throw failure("uncertain", "Cold final receipt is invalid.");
          }
          records.set(id, value);
          this.recoverSettled(id, value);
        } catch { this.quarantine(id); }
      }
    } catch {
      this.invalidRoot = true;
      this.options.log("Cold storage journal directory is unreadable; assignment custody is unknown.");
    }
    return records;
  }

  private save(id: string, record: MachineJournal, onFailure: "quarantine" | "defer" = "quarantine"): boolean {
    const records = this.journals();
    if (this.invalidRoot || this.invalidJournals.has(id)) return false;
    try {
      privateDirectory(this.directory);
      new ArchiveJournal(join(this.directory, id)).write("state.json", record);
      records.set(id, record);
      return true;
    } catch {
      if (onFailure === "quarantine") this.quarantine(id);
      return false;
    }
  }

  private recoverSettled(id: string, record: MachineJournal): void {
    this.pruneSettled(id, record);
    let current = this.records?.get(id) ?? record;
    const releases = current.reports.filter(entry => entry.delivery === "accepted" && entry.report.state === "released")
      .map(entry => entry.report).sort((a, b) => a.generation - b.generation);
    for (const release of releases) {
      if (current.prune) return;
      try {
        const next = structuredClone(current);
        this.compact(id, next, release);
        if (!next.prune) return;
        if (!this.save(id, next, "defer")) throw failure("uncertain", "Cold journal cleanup plan could not be saved.");
        this.pruneSettled(id, next);
        current = this.records?.get(id) ?? next;
      } catch {
        this.options.log("Cold storage final receipt could not be compacted.");
        return;
      }
    }
  }

  private pruneSettled(id: string, record: MachineJournal): void {
    const plan = record.prune;
    if (!plan) return;
    try {
      if (!Array.isArray(plan.generations) || plan.generations.some(g => !Number.isSafeInteger(g) || g <= 0 || g > record.generation) ||
          plan.archiveId !== undefined && !uuid.test(plan.archiveId)) throw failure("uncertain", "Invalid cold journal cleanup plan.");
      if (this.active.has(id)) return;
      const directory = join(this.directory, id);
      noLinks(directory);
      const journal = new ArchiveJournal(directory);
      for (const generation of plan.generations) {
        const receipt = parseColdWorkReport(journal.read(`final-${generation}.json`));
        if (receipt.machineId !== id || receipt.generation !== generation || receipt.state !== "complete") {
          throw failure("uncertain", "Cold journal cleanup lacks its final receipt.");
        }
      }
      if (plan.archiveId && !plan.generations.some(generation => {
        const receipt = parseColdWorkReport(journal.read(`final-${generation}.json`));
        return receipt.archiveId === plan.archiveId &&
          (receipt.phase === "restore-delete" || receipt.phase === "parked-delete" || receipt.phase === "park-abort");
      })) throw failure("uncertain", "Cold archive cleanup differs from its final receipt.");
      for (const generation of plan.generations) rmSync(join(directory, `generation-${generation}`), { recursive: true, force: true });
      if (plan.archiveId) rmSync(join(directory, `archive-${plan.archiveId}`), { recursive: true, force: true });
      const { prune: _, ...next } = record;
      if (!this.save(id, next, "defer")) throw failure("uncertain", "Cold journal cleanup result could not be saved.");
    } catch { this.options.log("Cold storage journal cleanup was deferred."); }
  }

  private compact(id: string, record: MachineJournal, release: ColdWorkReport): void {
    const receipt = record.reports.find(e => e.delivery === "accepted" && e.report.state === "complete" &&
      e.report.generation === release.generation && e.report.phase === release.phase &&
      same(workBinding(e.report), workBinding(release)))?.report as ColdWorkReceipt | undefined;
    if (!receipt) return;
    const generations = new Set([receipt.generation]);
    const journal = new ArchiveJournal(join(this.directory, id));
    // Keep a permanent tombstone (including any abandon approval) with the final receipt.
    const tombstoneFile = receipt.phase === "park-abort" && receipt.uploadDisposition === "tombstoned"
      ? join(journal.directory, `archive-${receipt.archiveId}`, "aborted.json")
      : receipt.phase === "restore-delete" && receipt.archiveTombstoned
        ? join(journal.directory, `generation-${receipt.generation}`, "archive-tombstone.json") : undefined;
    const tombstone = tombstoneFile ? (present(tombstoneFile) ? readRecord(tombstoneFile) : { prefix: archivePrefix(receipt) }) : undefined;
    journal.write(`final-${receipt.generation}.json`, { ...receipt, ...(tombstone ? { tombstone } : {}) });
    if (receipt.phase === "restore-delete" || receipt.phase === "parked-delete") {
      const parked = record.reports.find(e => e.delivery === "accepted" && e.report.state === "complete" &&
        e.report.phase === "park-remove" && e.report.archiveId === receipt.archiveId)?.report;
      if (parked) {
        journal.write(`final-${parked.generation}.json`, parked);
        generations.add(parked.generation);
      }
    }
    if (!record.settled || record.settled.generation <= receipt.generation) record.settled = receipt;
    record.reports = record.reports.filter(e => !generations.has(e.report.generation) || !e.delivery);
    record.prune = { generations: [...generations],
      ...(receipt.phase !== "restore-abort" ? { archiveId: receipt.archiveId } : {}) };
  }

  journalIssues(): string[] {
    const records = this.journals();
    return [...(this.invalidRoot ? ["journal directory"] : []), ...new Set([
      ...this.invalidJournals, ...[...records].filter(([, record]) => record.invalidMarker).map(([id]) => id),
    ])];
  }

  hasRetainedState(): boolean { return this.journals().size > 0 || this.invalidRoot || this.invalidJournals.size > 0; }
  fenced(id: string): boolean {
    const record = this.journals().get(id);
    return this.invalidRoot || this.invalidJournals.has(id) || record?.fenced === true || record?.invalidMarker === true ||
      !!record?.reports.some(e => e.report.state === "released" && e.delivery !== "accepted");
  }
  hasWork(): boolean {
    return this.journalIssues().length > 0 || this.active.size !== 0 || [...this.journals().values()].some(record =>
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
    this.firstProbeFinished = false;
    this.firstProbeUntil = this.options.now() + 60;
    this.clearArchiveVerification();
    const store = this.store;
    this.store = undefined;
    this.probeController?.abort();
    for (const work of this.active.values()) if (work.usesStore) work.controller.abort();
    this.closeStore(store);
  }

  private clearArchiveVerification(): void {
    for (const directive of this.directives.values()) delete directive.verifiedStore;
  }

  tick(): void {
    this.refreshSettings();
    if (this.readyUntil !== -Infinity && this.options.now() >= this.readyUntil) {
      this.readyUntil = -Infinity;
      this.clearArchiveVerification();
    }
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
          this.clearArchiveVerification();
          for (const work of this.active.values()) if (work.usesStore) work.controller.abort();
          this.options.log("Cold storage preflight failed. Readiness is withdrawn.");
        } else if (!existing) {
          if (this.store === store) this.store = undefined;
          this.closeStore(store);
        }
      } finally { if (!signal.aborted) this.firstProbeFinished = true; this.probe = undefined; this.probeController = undefined; }
    });
  }

  snapshot(): { body: ColdHostHeartbeat | undefined; sent: Snapshot[] } {
    this.tick();
    const records = this.journals(), sent: Snapshot[] = [];
    if (!this.negotiated || (!this.settings && !records.size)) return { body: undefined, sent };
    const phases = new Set<string>();
    for (const [machineId, record] of records) {
      for (const evidence of record.reports.toReversed()) {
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
      if (this.invalidJournals.has(id)) continue;
      try {
        const { generation } = parseColdAssignmentFence(machine.coldStorageFence);
        const old = this.journals().get(id);
        if (!old || old.generation < generation) {
          this.save(id, { ...old, reports: old?.reports ?? [], generation, fenced: true });
        }
      } catch (error) {
        if (!(error instanceof ServiceError) || error.status !== 400) throw error;
        const old = this.journals().get(id);
        if (!old?.invalidMarker) {
          this.save(id, { ...old, reports: old?.reports ?? [], generation: old?.generation ?? 0, fenced: true, invalidMarker: true });
          this.options.log(`Malformed cold storage fence for ${id}; assignment is fenced.`);
        }
      }
    }
    // Acknowledgements refer only to this request's exact, bounded snapshot.
    for (const { value: ack } of extension?.acknowledged.items ?? []) {
      const item = sent[ack.reportIndex];
      if (!item) continue;
      const saved = this.journals().get(item.machineId);
      if (!saved || this.invalidJournals.has(item.machineId)) continue;
      const record = structuredClone(saved);
      const evidence = record.reports.findLast(e => !e.delivery && same(e.report, item.evidence.report));
      if (!evidence || evidence.delivery) continue;
      evidence.delivery = ack.status;
      if (ack.status === "rejected") {
        this.directives.get(item.machineId)?.rejected.add(JSON.stringify(evidence.report));
        evidence.rejectionCode = ack.code;
        this.options.log(`Cold storage report rejected (${ack.code}). Local evidence is retained.`);
      } else {
        const { report } = evidence, task = record.task;
        if (task && matchesReport(task, report)) {
          if (report.state === "blocked" && report.code === "cold_abort_too_late") {
            const resumed = resumeAfterAbort(task);
            if (resumed) {
              record.tooLate = task;
              record.task = resumed;
            }
          }
          if (report.state === "complete" && record.generation === report.generation && releasePhases.includes(report.phase)) {
            record.fenced = false;
            if (report.phase !== "restore-abort") delete record.parked;
            record.reports.push({ report: parseColdWorkReport({ ...fields(task), state: "released" }) });
          }
        } else if (task && report.state === "complete") {
          const resumed = resumeAfterAbort(task);
          if (resumed && matchesReport(resumed, report)) {
            record.tooLate = task;
            record.task = resumed;
          }
        }
        // Keep superseded progress as evidence, without sending it after a completion.
        if (report.state === "complete") for (const prior of record.reports) {
          if (!prior.delivery && prior.report.generation === report.generation && prior.report.phase === report.phase &&
              prior.report.state !== "complete" && prior.report.state !== "released") prior.delivery = "superseded";
        }
      }
      if (this.save(item.machineId, record) && ack.status === "accepted" && evidence.report.state === "released") {
        this.recoverSettled(item.machineId, record);
      }
    }

    if (extension?.tasks.rejected.length) {
      this.options.log("Cold storage heartbeat included invalid or duplicate tasks.");
      try {
        const tasks = object(value).tasks as unknown[];
        const digests = extension.tasks.rejected.map(({ index }) =>
          createHash("sha256").update(JSON.stringify(tasks[index]) ?? "null").digest("hex"));
        new ArchiveJournal(this.directory).write("invalid-tasks.json", { hostId: this.options.hostId(),
          receivedAt: new Date().toISOString(), rejected: extension.tasks.rejected, digests });
      } catch { this.options.log("Cold storage invalid task diagnostics could not be saved."); }
    }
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
        const previous = this.directives.get(id);
        const unchanged = previous && same(previous.task, task) &&
          same(assignmentScope(previous.assignment), assignmentScope(assignment));
        if (unchanged && contactFresh(previous.sent, this.options.now())) {
          previous.sent = at;
          next.set(id, previous);
        } else {
          if (!unchanged) this.retries.delete(id);
          next.set(id, { task, assignment, sent: at, rejected: unchanged ? previous.rejected : new Set(),
            ...(unchanged && previous.contention ? { contention: previous.contention } : {}) });
        }
      }
    }
    this.directives = next;
    for (const [id, work] of this.active) {
      const directive = next.get(id);
      if (directive !== work.directive || !this.authorized(id, work.directive)) work.controller.abort();
    }
  }

  private authorized(id: string, directive: Directive): boolean {
    const current = this.directives.get(id);
    return !this.stopped && this.options.admission() && this.negotiated && !!current &&
      current === directive && contactFresh(directive.sent, this.options.now());
  }

  step(limit: number): void {
    this.tick();
    for (const [id, record] of this.journals()) if (record.prune) this.recoverSettled(id, record);
    for (const [id, directive] of this.directives) {
      if (this.active.size >= limit) break;
      if (this.active.has(id) || this.options.busy(id) || !this.authorized(id, directive)) continue;
      const task = directive.task;
      const record = structuredClone(this.journals().get(id) ?? { generation: task.generation, fenced: true, reports: [] });
      if (this.invalidRoot || this.invalidJournals.has(id) || record.invalidMarker ||
          task.generation < record.generation || !advance(record, task)) continue;
      if (record.settled && matchesReport(task, record.settled)) continue;
      const completion = record.reports.findLast(e => e.report.state === "complete" && matchesReport(task, e.report));
      if (completion) {
        const replay = completion.delivery === "rejected" && !directive.rejected.has(JSON.stringify(completion.report));
        if (replay) record.reports.push({ report: completion.report });
        if (replay || !same(record.task, task)) {
          record.task = task;
          this.save(id, record);
        }
        continue;
      }
      if (task.phase === "park-abort" && this.settings && !this.firstProbeFinished && this.options.now() < this.firstProbeUntil) continue;
      if (directive.contention && this.options.now() < directive.contention.at) continue;
      const retry = this.retries.get(id);
      if (retry && same(retry.task, task) && this.options.now() < retry.at) continue;

      const abort = task.phase === "park-abort" || task.phase === "restore-abort";
      record.generation = task.generation;
      record.task = task;
      record.fenced = true;
      if (directive.assignment && (!abort || !record.assignment)) record.assignment = directive.assignment;
      if (!this.save(id, record)) continue;
      const controller = new AbortController();
      const store = this.ready() && this.store?.storeId === task.storeId ? this.store : undefined;
      const usesStore = task.phase !== "restore-abort" && !(task.phase === "restore-delete" && task.abandonId) && !!store;
      const { signal } = controller;
      const throwIfAborted = signal.throwIfAborted.bind(signal);
      signal.throwIfAborted = () => {
        if (!this.authorized(id, directive)) controller.abort();
        throwIfAborted();
      };
      const done = this.execute(id, record, task, abort ? record.assignment : directive.assignment, store, signal, directive).catch(() => {
        this.options.log("Cold storage work journal requires inspection.");
      }).finally(() => this.active.delete(id));
      this.active.set(id, { directive, controller, usesStore, done });
    }
  }

  private async execute(id: string, record: MachineJournal, task: ColdWorkTask, assignment: RecordValue | undefined,
    store: OpenedStore | undefined, signal: AbortSignal, directive: Directive): Promise<void> {
    let report: ColdWorkReport;
    try {
      await this.options.closeAccess(id);
      signal.throwIfAborted();
      const target = this.options.target(id, assignment ?? record.assignment, task);
      const journal = coldWorkJournal(join(this.directory, id), task, signal);
      const proof = await new ColdHostWork(task, target, journal, store, signal, version(), {
        current: () => !!store && directive.verifiedStore === store,
        verified: () => { if (store) directive.verifiedStore = store; },
      }).run();
      signal.throwIfAborted();
      report = parseColdWorkReport({ ...fields(task), state: "complete", ...proof });
    } catch (error) {
      if (signal.aborted) return;
      const errno = (error as NodeJS.ErrnoException | undefined)?.code;
      const locked = errno === "EAGAIN" || errno === "EWOULDBLOCK" || errno === "assignment_busy";
      if (locked) {
        const now = this.options.now(), previous = directive.contention;
        const since = previous?.since ?? now;
        const delay = Math.min(60, previous ? previous.delay * 2 : 1);
        directive.contention = { since, delay, at: now - since < 600 ? Math.min(now + delay, since + 600) : now + delay };
        if (now - since < 600) return;
      } else delete directive.contention;
      const code = error instanceof ServiceError ? error.code :
        task.phase === "restore-publish" && (errno === "ENOSPC" || errno === "EDQUOT") ? coldStorageErrors.capacity.code : "";
      if (code === coldStorageErrors.unavailable.code && store) {
        this.readyUntil = -Infinity;
        this.clearArchiveVerification();
        for (const [other, work] of this.active) if (other !== id && work.usesStore) work.controller.abort();
      }
      const state = code === coldStorageErrors.unavailable.code || code === coldStorageErrors.capacity.code && task.phase === "restore-publish" ? "retrying" : "blocked";
      try { report = parseColdWorkReport({ ...fields(task), state, code }); }
      catch { report = parseColdWorkReport({ ...fields(task), state: "blocked", code: coldStorageErrors.uncertain.code }); }
      const last = this.retries.get(id);
      const minimum = state === "retrying" ? 1 : 60;
      const delay = Math.min(minimum * 60, last?.state === state && same(last.task, task) ? last.delay * 2 : minimum);
      if (!locked) this.retries.set(id, { task, at: this.options.now() + delay, delay, state });
    }
    // An acknowledgement may have updated the same record during the effect.
    const current = this.journals().get(id);
    if (!current || current.generation !== task.generation || !same(current.task, task)) return;
    const next = structuredClone(current);
    if (report.state === "complete" && task.phase === "park-remove") {
      next.parked = { pin: task.archive, archiveId: task.archiveId, storeId: task.storeId, assignmentSha256: task.assignmentSha256 };
    }
    if (!directive.rejected.has(JSON.stringify(report)) &&
        !next.reports.some(e => e.delivery !== "rejected" && same(e.report, report))) {
      if (report.state === "complete") for (const prior of next.reports) {
        if (!prior.delivery && matchesReport(task, prior.report)) prior.delivery = "superseded";
      }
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
