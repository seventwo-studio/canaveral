import { lstatSync, readdirSync, unlinkSync } from 'node:fs';
import { basename, join } from 'node:path';
import { isDeepStrictEqual } from 'node:util';
import { identifier } from './consumers.ts';
import { captureJournalRefusal } from './mobile-live.ts';
import { noLinks, present, readRecord, saveRecord, unknownOutcome } from './runtime-process.ts';
import { strictJson } from './strict-json.ts';

type Kind = 'live' | 'video';
type Saved = Record<string, unknown>;
type Journal = { kind: Kind; id: string; path: string; machineId: string; generation: string };
type ObservedJournal = Journal & { saved: Saved; restored: boolean };
export const LEGACY_CLEANUP_ATTEMPTS = 3;

export function legacyCleanupDue(saved: Saved, now: number): boolean {
  return saved.cleanupAcknowledged !== true && Number(saved.legacyCleanupAttempts ?? 0) < LEGACY_CLEANUP_ATTEMPTS &&
    now >= Number(saved.legacyCleanupRetryAt ?? 0);
}

const kinds = ['live', 'video'] as const;
const uuid = (value: unknown): string => {
  if (identifier(value) !== value) throw new Error('Expected a canonical UUID.');
  return value as string;
};

function validate(kind: Kind, saved: Saved): void {
  const { state, cleaned, hostCleaned, deviceStopped, ackReceived, legacyReceipt, cleanupAcknowledged, unclaimed, legacyCleanupAttempts, legacyCleanupRetryAt, stop } = saved;
  const unfinished = state === 'attaching' || state === 'started';
  const finished = state === 'finished' && cleaned === true;
  const unknown = state === 'unknown' && cleaned === false;
  if (unfinished ? cleaned !== undefined : !finished && !unknown) throw new Error('Invalid capture state or cleanup marker.');
  if ([hostCleaned, deviceStopped, ackReceived, legacyReceipt, cleanupAcknowledged, unclaimed].some(value => value !== undefined && value !== true) ||
      (unfinished && [hostCleaned, deviceStopped, ackReceived, legacyReceipt, cleanupAcknowledged, stop].some(value => value !== undefined)) ||
      (cleanupAcknowledged && !finished && !hostCleaned) || (unclaimed && (!finished || ackReceived || hostCleaned || stop)) ||
      (ackReceived && (kind !== 'video' || !finished)) ||
      (deviceStopped && (kind !== 'live' || hostCleaned !== true))) throw new Error('Invalid capture cleanup evidence.');
  if (legacyCleanupAttempts !== undefined || legacyCleanupRetryAt !== undefined) {
    if (!(finished || hostCleaned) || unclaimed || typeof legacyCleanupAttempts !== 'number' ||
        !Number.isInteger(legacyCleanupAttempts) || legacyCleanupAttempts < 1 || legacyCleanupAttempts > LEGACY_CLEANUP_ATTEMPTS ||
        typeof legacyCleanupRetryAt !== 'number' || !Number.isFinite(legacyCleanupRetryAt) || legacyCleanupRetryAt < 0) {
      throw new Error('Invalid legacy cleanup retry state.');
    }
  }
  if (stop !== undefined) {
    if (kind !== 'live' || stop === null || typeof stop !== 'object' ||
        Object.keys(stop).sort().join(',') !== 'cause,leaseId,leaseRevision') throw new Error('Invalid capture stop evidence.');
    const { cause, leaseId, leaseRevision } = stop as Saved;
    uuid(leaseId);
    if (cause !== 'fence' || !Number.isSafeInteger(leaseRevision) || Number(leaseRevision) < 1) throw new Error('Invalid capture stop evidence.');
  }
}

export class CaptureJournals {
  private readonly entries = new Map<string, ObservedJournal>();
  private readonly stamps = new Map<string, string>();
  private readonly problems = new Map<string, string>();

  constructor(private readonly state: string, private readonly log: (message: string) => void) {}

  get blocked(): boolean { return this.problems.size !== 0; }
  get issues(): ReadonlyMap<string, string> { return this.problems; }

  requireReady(): void {
    if (this.blocked) throw captureJournalRefusal();
  }

  private fault(path: string, reason: string): void {
    if (this.problems.has(path)) return;
    this.problems.set(path, reason);
    this.log(`Capture journal refusal at ${JSON.stringify(path)}: ${reason}`);
  }

  private directory(kind: Kind): string { return join(this.state, 'work', kind); }

  /** Inspect both directories before replay. A local refusal lasts until this runner exits. */
  scan(): void {
    if (this.blocked) return;
    const found = new Set<string>();
    const byId = new Map<string, string>();
    for (const kind of kinds) {
      const directory = this.directory(kind);
      let names: string[];
      try {
        noLinks(directory);
        names = present(directory) ? readdirSync(directory) : [];
      } catch {
        this.fault(directory, 'Cannot read the capture journal directory.');
        continue;
      }
      for (const name of names) {
        if (!name.toLowerCase().endsWith('.json')) continue;
        const path = join(directory, name);
        found.add(path);
        const parts = name.slice(0, -5).split('.');
        let id: string, scopedDevice: string | undefined;
        try {
          if (!name.endsWith('.json') || parts.length > 2) throw new Error();
          id = uuid(parts.at(-1));
          scopedDevice = parts.length === 2 ? uuid(parts[0]) : undefined;
        } catch {
          this.fault(path, 'Invalid capture journal filename.');
          continue;
        }
        const duplicate = byId.get(id);
        if (duplicate) {
          this.fault(duplicate, `Conflicting journal for the same capture at ${JSON.stringify(path)}.`);
          this.fault(path, `Conflicting journal for the same capture at ${JSON.stringify(duplicate)}.`);
          continue;
        }
        byId.set(id, path);
        let stamp: string;
        try {
          const stat = lstatSync(path, { bigint: true });
          if (!stat.isFile()) throw new Error();
          stamp = `${stat.dev}:${stat.ino}:${stat.size}:${stat.mtimeNs}:${stat.ctimeNs}`;
        } catch { this.fault(path, 'Cannot inspect the capture journal as a regular file.'); continue; }
        if (this.stamps.get(path) === stamp) continue;
        const saved = this.readBody(kind, path);
        if (!saved) continue;
        let machineId: string, generation: string;
        try { machineId = uuid(saved.machineId); generation = uuid(saved.generation); }
        catch {
          this.fault(path, 'Missing or invalid capture device or generation.');
          continue;
        }
        if (scopedDevice && scopedDevice !== machineId) {
          this.fault(path, 'Capture device disagrees with the filename.');
          continue;
        }
        const previous = this.entries.get(id);
        if (previous) {
          if (previous.path !== path || !isDeepStrictEqual(previous.saved, saved)) {
            this.fault(path, 'Capture journal changed outside a runner transition.');
            continue;
          }
        }
        this.entries.set(id, { kind, id, path, machineId, generation, saved, restored: previous?.restored ?? true });
        this.stamps.set(path, stamp);
      }
    }
    for (const { path } of this.entries.values()) if (!found.has(path)) this.fault(path, 'Capture journal disappeared while the runner was active.');
  }

  private readBody(kind: Kind, path: string): Saved | undefined {
    let saved: Saved;
    try { saved = readRecord(path, undefined, strictJson); }
    catch { this.fault(path, 'Cannot read or parse the capture journal.'); return; }
    try { validate(kind, saved); }
    catch { this.fault(path, 'Invalid capture state or cleanup evidence.'); return; }
    return saved;
  }

  private read(entry: ObservedJournal): Saved {
    const saved = this.readBody(entry.kind, entry.path);
    if (saved && !isDeepStrictEqual(entry.saved, saved)) {
      this.fault(entry.path, 'Capture journal changed outside a runner transition.');
    }
    this.requireReady();
    return saved!;
  }

  private entry(kind: Kind, machineId: string, id: string, generation: string): Journal {
    this.requireReady();
    const existing = this.entries.get(id);
    if (existing && (existing.kind !== kind || existing.machineId !== machineId || existing.generation !== generation)) {
      this.fault(existing.path, 'Capture journal disagrees with the requested kind, device or generation.');
      this.requireReady();
    }
    return existing ?? { kind, id, machineId, generation, path: join(this.directory(kind), `${machineId}.${id}.json`) };
  }

  load(kind: Kind, machineId: string, id: string, generation: string): { path: string; saved: Saved } | undefined {
    this.entry(kind, uuid(machineId), uuid(id), uuid(generation));
    const entry = this.entries.get(id);
    return entry && { path: entry.path, saved: this.read(entry) };
  }

  save(kind: Kind, id: string, saved: Saved): void {
    this.scan();
    const entry = this.entry(kind, uuid(saved.machineId), uuid(id), uuid(saved.generation));
    const previous = this.entries.get(entry.id);
    if (previous ? saved.state === 'attaching' : saved.state !== 'attaching') {
      throw unknownOutcome('Capture journal cannot be created or replaced out of order.');
    }
    if (previous) {
      const current = this.read(previous);
      // Keep settled capture evidence immutable while recording receipt progress.
      if ((current.state === 'finished' || current.state === 'unknown') &&
          !isDeepStrictEqual({ ...current, ...(saved.legacyReceipt ? { legacyReceipt: true } : {}),
            ...(saved.cleanupAcknowledged ? { cleanupAcknowledged: true } : {}),
            ...(saved.legacyCleanupAttempts === Number(current.legacyCleanupAttempts ?? 0) + 1 ?
              { legacyCleanupAttempts: saved.legacyCleanupAttempts, legacyCleanupRetryAt: saved.legacyCleanupRetryAt } : {}),
            ...(saved.deviceStopped ? { deviceStopped: true } : {}), ...(saved.ackReceived ? { ackReceived: true } : {}) }, saved)) {
        throw unknownOutcome('Capture journal cannot change settled capture evidence.');
      }
    }
    validate(kind, saved);
    try { saveRecord(entry.path, saved); }
    catch {
      this.fault(entry.path, 'Could not durably save the capture journal.');
      this.requireReady();
    }
    this.entries.set(entry.id, { ...entry, restored: previous?.restored ?? false, saved: structuredClone(saved) });
  }

  report(challenge?: string) {
    this.scan();
    const issues = [...this.problems].slice(0, 64).map(([path, reason]) => ({
      id: basename(path).slice(0, 300), reason: reason.slice(0, 600),
    }));
    if (this.entries.size > 32768) issues.push({ id: 'journal-inventory', reason: 'Capture journal inventory exceeds the reporting limit.' });
    return { version: 1, ...(challenge ? { challenge } : {}), issues: issues.slice(0, 64),
      entries: [...this.entries.values()].slice(0, 32768).map(({ kind, id, machineId, generation, saved, restored }) => ({
        kind: kind === 'video' ? 'record' : 'live', id, machineId, generation, state: saved.state,
        restored, hostCleaned: saved.hostCleaned === true,
      })) };
  }

  /** Accept only acknowledgements of entries in the heartbeat snapshot, after work has drained. */
  retire(report: ReturnType<CaptureJournals['report']>, acknowledged: Set<unknown>, busy: (id: string) => boolean, legacy: boolean): void {
    if (this.blocked) return;
    for (const observed of report.entries) {
      if (busy(observed.id)) continue;
      const entry = this.entries.get(observed.id);
      if (!entry || entry.saved.state !== observed.state || entry.generation !== observed.generation ||
          entry.machineId !== observed.machineId || entry.restored !== observed.restored ||
          entry.kind !== (observed.kind === 'record' ? 'video' : 'live')) continue;
      const controllerSettled = acknowledged.has(entry.id) && (entry.restored ||
        entry.saved.state === 'finished' || entry.saved.state === 'unknown');
      if (controllerSettled) this.remove(entry);
    }
    if (!legacy) return;
    // These proofs are local. They remain usable when the inventory is too
    // large to fit in a heartbeat sent to a controller that ignores it.
    let retired = 0;
    for (const entry of this.entries.values()) {
      if (busy(entry.id) || (entry.saved.unclaimed !== true && entry.saved.cleanupAcknowledged !== true)) continue;
      this.remove(entry);
      if (++retired === 256) break;
    }
  }

  private remove(entry: ObservedJournal): void {
    this.read(entry);
    unlinkSync(entry.path);
    this.entries.delete(entry.id);
    this.stamps.delete(entry.path);
  }

  unacknowledgedReceipts(now: number): Journal[] {
    return [...this.entries.values()].filter(({ saved }) => (saved.state === 'finished' || saved.hostCleaned === true) &&
      saved.unclaimed !== true && legacyCleanupDue(saved, now));
  }

  restoredInFlight(id: string): boolean {
    const entry = this.entries.get(id);
    return entry?.restored === true && (entry.saved.state === 'attaching' || entry.saved.state === 'started');
  }

  forDevice(kind: Kind, machineId: string): { id: string; saved: Saved; restored: boolean }[] {
    this.scan();
    this.requireReady();
    return [...this.entries.values()]
      .filter(entry => entry.kind === kind && entry.machineId === machineId)
      .map(entry => ({ id: entry.id, saved: this.read(entry), restored: entry.restored }));
  }
}
