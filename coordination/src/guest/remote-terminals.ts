import { setTimeout as pause } from 'node:timers/promises';
import { randomUUID } from 'node:crypto';
import { ServiceError } from '../errors.ts';
import type { RecordValue } from '../runtime-process.ts';
import type { SessionChannel } from '../protocol/session-protocol.ts';
type TerminalChannel = SessionChannel & { readonly open: boolean };
import { TERMINAL_IDLE_SECONDS, TERMINAL_LIFETIME_SECONDS, TERMINALS_PER_HOST, TERMINALS_PER_MACHINE } from '../protocol/terminal-capability.ts';
import type { SqliteStore } from '../sqlite.ts';
import { operationRequest } from '../protocol/device-operations.ts';
import { serveTerminal } from './server.ts';
import type { TerminalAttachments } from './terminal-attachments.ts';

export interface TerminalJob {
  id: string; machineId: string; ownerId: string; generation: string;
  state: string; reconnect: boolean; attachBefore: string;
}
export interface TerminalTarget {
  fingerprint: string;
  canRetryClose: boolean;
  authorized(): boolean;
  bootStopped?(): boolean;
  /** Call dispatch immediately before handing an open to the provider. A refusal before it has no effect. */
  control(operation: ReturnType<typeof operationRequest>, check?: () => boolean, dispatch?: () => void): Promise<RecordValue>;
  release(): void;
}
interface CleanupReceipt { id: string; machine: string; owner: string; fingerprint: string; pty: string; opened: number }
interface Terminal {
  job: TerminalJob;
  target: TerminalTarget;
  pty: string;
  created: number;
  used: number;
  opened: boolean;
  mayExist: boolean;
  retired: boolean;
  stopProven?: boolean;
  closeUncertain?: boolean;
  recovered?: boolean;
  channel?: TerminalChannel;
  work?: Promise<void>;
  retryAt: number;
  failures: number;
}

/** Owns private PTY identities and holds their permits through pending open, detach and cleanup. */
export class RemoteTerminals {
  private readonly terminals = new Map<string, Terminal>();
  private readonly receipts: Map<string, CleanupReceipt>;
  private readonly reportedFailure = new Map<string, Set<string>>();
  private readonly attempted = new Map<string, string>();
  private jobs = new Map<string, TerminalJob>();
  private closing = false;
  private refusal?: { work: Promise<void>; close(): void };
  constructor(private readonly clock: () => number, private readonly wall: () => number, private readonly attachments: TerminalAttachments,
    private readonly store: SqliteStore, private readonly log: (message: string) => void = () => {}) {
    this.receipts = new Map(store.transaction(db => {
      db.exec(`CREATE TABLE IF NOT EXISTS remote_pty_cleanup (
      id TEXT PRIMARY KEY, machine TEXT NOT NULL, owner TEXT NOT NULL, fingerprint TEXT NOT NULL, pty TEXT NOT NULL, opened INTEGER NOT NULL)`);
      return (db.prepare('SELECT * FROM remote_pty_cleanup').all() as unknown as CleanupReceipt[]).map(r => [r.id, r]);
    }));
  }

  private active(t: Terminal): boolean {
    const job = this.jobs.get(t.job.id), now = this.clock();
    return !this.closing && !t.retired && job?.machineId === t.job.machineId && job.ownerId === t.job.ownerId &&
      now < t.created + TERMINAL_LIFETIME_SECONDS && now < t.used + TERMINAL_IDLE_SECONDS && t.target.authorized();
  }

  step(jobs: readonly TerminalJob[], target: (job: TerminalJob) => TerminalTarget | undefined,
    connect: (job: TerminalJob, check: () => boolean) => Promise<TerminalChannel>,
    recover: (receipt: CleanupReceipt) => TerminalTarget | undefined,
    gone: (machine: string) => boolean = () => false): void {
    this.jobs = new Map(jobs.map(job => [job.id, job]));
    for (const id of this.attempted.keys()) if (!this.jobs.has(id)) this.attempted.delete(id);
    for (const r of this.receipts.values()) {
      if (this.terminals.has(r.id)) continue;
      let owned: TerminalTarget | undefined;
      try {
        if (gone(r.machine)) { this.forget(r.id); continue; }
        owned = recover(r);
      } catch { this.reportFailure(r, "assignment or adapter recovery failed"); continue; }
      if (!owned) { this.reportFailure(r, "assignment or adapter unavailable"); continue; }
      this.reportedFailure.delete(r.id);
      const job: TerminalJob = { id: r.id, ownerId: r.owner, machineId: r.machine, generation: '', state: 'detached', reconnect: true, attachBefore: '' };
      this.terminals.set(r.id, { job, target: owned, pty: r.pty, created: 0, used: 0, opened: r.opened === 1,
        mayExist: true, retired: true, recovered: true, retryAt: this.clock(), failures: 0 });
    }
    for (const t of this.terminals.values()) {
      try {
        t.stopProven ||= gone(t.job.machineId) || t.target.bootStopped?.() === true;
        if (t.stopProven || !this.active(t)) t.retired = true;
        if (t.retired) { t.channel?.close(); this.cleanup(t); }
      } catch {
        t.retired = true; t.channel?.close();
        const receipt = this.receipts.get(t.job.id);
        if (receipt) this.reportFailure(receipt, "stop verification or cleanup failed");
      }
    }
    if (this.closing) return;
    for (const job of jobs) {
      if (this.attempted.get(job.id) === job.generation || !['pending', 'attaching'].includes(job.state) || this.wall() >= Date.parse(job.attachBefore) / 1000) continue;
      let t = this.terminals.get(job.id);
      if (!t) {
        if (this.receipts.has(job.id)) continue;
        const unclaimed = [...this.receipts.values()].filter(r => !this.terminals.has(r.id));
        if (this.terminals.size + unclaimed.length >= TERMINALS_PER_HOST ||
            [...this.terminals.values()].filter(other => other.job.machineId === job.machineId).length +
            unclaimed.filter(r => r.machine === job.machineId).length >= TERMINALS_PER_MACHINE) {
          if (!this.refusal) this.refuseCapacity(job, connect);
          continue;
        }
        let owned: TerminalTarget | undefined;
        try { owned = target(job); } catch { continue; }
        if (!owned) continue;
        const now = this.clock();
        t = { job, target: owned, pty: randomUUID(), created: now, used: now, opened: false, mayExist: false, retired: false, retryAt: now, failures: 0 };
        this.terminals.set(job.id, t);
      }
      if (t.work || this.clock() < t.retryAt || !this.active(t)) continue;
      const terminal = t;
      this.work(t, () => this.attach(terminal, job, connect));
    }
  }

  private refuseCapacity(job: TerminalJob, connect: (job: TerminalJob, check: () => boolean) => Promise<TerminalChannel>): void {
    // One refusal connection per runner. It owns no PTY and never queues native work.
    let channel: TerminalChannel | undefined;
    const allowed = () => !this.closing && this.jobs.get(job.id)?.generation === job.generation;
    this.attempted.set(job.id, job.generation);
    const work = (async () => {
      channel = await connect(job, allowed);
      if (!await this.ready(channel, job) || !allowed()) return;
      await terminalError(channel, 'Remote terminal capacity is full. Existing terminals or unconfirmed cleanup still hold permits.');
    })().catch(() => {}).finally(() => { channel?.close(); delete this.refusal; });
    this.refusal = { work, close: () => channel?.close() };
  }

  private async ready(channel: TerminalChannel, job: TerminalJob): Promise<boolean> {
    const ready = await channel.receive(30);
    return !!ready && !(ready instanceof Uint8Array) && ready.type === 'ready' &&
      ready.sessionId === job.id && ready.generation === job.generation && ready.capability === 'pty';
  }

  private work(t: Terminal, operation: () => Promise<void>): void {
    t.work = Promise.resolve().then(operation).finally(() => { delete t.work; });
    void t.work.catch(() => { t.retired = true; });
  }

  private async attach(t: Terminal, job: TerminalJob, connect: (job: TerminalJob, check: () => boolean) => Promise<TerminalChannel>): Promise<void> {
    const allowed = () => this.active(t) && this.jobs.get(job.id)?.generation === job.generation && this.jobs.get(job.id)?.state !== 'detached';
    let channel: TerminalChannel;
    try { channel = await connect(job, allowed); }
    catch (error) {
      if (error instanceof ServiceError && error.status < 500 && error.status !== 429) {
        this.attempted.set(job.id, job.generation);
      }
      else t.retryAt = this.clock() + Math.min(2, .125 * 2 ** Math.min(t.failures++, 4));
      return;
    }
    t.channel = channel;
    this.attempted.set(job.id, job.generation);
    t.failures = 0;
    const live = () => allowed() && channel.open;
    const control = (action: string, args: RecordValue, check?: () => boolean, dispatch?: () => void) =>
      t.target.control(operationRequest({ id: randomUUID(), action, arguments: { ...args, session: t.pty } }), check, dispatch);
    let detach: (() => void) | undefined;
    try {
      if (!await this.ready(channel, job) || !live()) return;
      if (job.reconnect && !t.opened) {
        try { await terminalError(channel, 'This terminal has ended. Open a new terminal.'); }
        finally { t.retired = true; }
        return;
      }
      detach = this.attachments.claim(job.machineId, t.pty);
      if (!t.opened) {
        const receipt = { id: job.id, machine: job.machineId, owner: job.ownerId, fingerprint: t.target.fingerprint, pty: t.pty, opened: 0 };
        const dispatch = () => {
          if (t.mayExist) return;
          this.store.transaction(db => db.prepare('INSERT INTO remote_pty_cleanup VALUES (?,?,?,?,?,0)')
            .run(receipt.id, receipt.machine, receipt.owner, receipt.fingerprint, receipt.pty));
          this.receipts.set(job.id, receipt);
          t.mayExist = true;
        };
        try {
          const result = await control('shell-open', {}, live, dispatch);
          // A response from an adapter already holding this identity is also evidence.
          dispatch();
          if (result.session !== t.pty) throw new ServiceError('Terminal open was not confirmed.', 409);
        } catch (error) {
          if (!t.mayExist) this.release(t);
          throw error;
        }
        t.opened = true;
        this.store.transaction(db => db.prepare('UPDATE remote_pty_cleanup SET opened=1 WHERE id=?').run(job.id));
        receipt.opened = 1;
      }
      await serveTerminal(channel, t.pty, async request => {
        try {
          const operation = operationRequest(request);
          const result = await terminalReadRetry(() => t.target.control(operation, live), request.action === 'shell-read', live);
          if (request.action === 'shell-write' && result.written !== Buffer.byteLength(String(operation.arguments.text)) ||
              request.action === 'shell-resize' && result.resized !== true) t.retired = true;
          if (request.action !== 'shell-read' || result.data) t.used = this.clock();
          return result;
        } catch (error) {
          // Never let a new viewer take over a PTY with uncertain native input.
          if (request.action !== 'shell-read' || error instanceof ServiceError && error.status === 404) t.retired = true;
          throw error;
        }
      }, live, {
        async onExit() {
          // Keep the connection open until the browser receives the exit status.
          try { await awaitViewerClose(channel); } finally { t.retired = true; }
        },
      });
    } catch {
      if (live()) {
        try { await terminalError(channel, 'The runner could not open this terminal.'); } catch { /* Peer ended. */ }
      }
      if (t.mayExist && !t.opened) t.retired = true;
    } finally { detach?.(); channel.close(); delete t.channel; }
  }

  private reportFailure(receipt: CleanupReceipt, cause: string): void {
    const causes = this.reportedFailure.get(receipt.id) ?? new Set<string>();
    if (causes.has(cause)) return;
    causes.add(cause);
    this.reportedFailure.set(receipt.id, causes);
    const safeId = (id: string) => /^[a-f0-9]{8}(?:-[a-f0-9]{4}){3}-[a-f0-9]{12}$/.test(id) ? id : "invalid";
    // Report only fixed causes. Provider errors can contain transport details.
    try { this.log(`Terminal cleanup receipt ${safeId(receipt.id)} for machine ${safeId(receipt.machine)}: ${cause}.`); }
    catch { /* Logging must never make cleanup block another assignment. */ }
  }

  private forget(id: string): void {
    this.store.transaction(db => db.prepare('DELETE FROM remote_pty_cleanup WHERE id=?').run(id));
    this.receipts.delete(id);
    this.reportedFailure.delete(id);
  }

  private release(t: Terminal): void {
    if (this.receipts.has(t.job.id)) this.forget(t.job.id);
    t.target.release();
    this.terminals.delete(t.job.id);
  }

  private cleanup(t: Terminal): void {
    if (t.work) return;
    if (!t.mayExist || t.stopProven || t.target.bootStopped?.()) { this.release(t); return; }
    if (this.clock() < t.retryAt) return;
    if (t.closeUncertain && !t.target.canRetryClose) return;
    this.work(t, async () => {
      try {
        const result = await t.target.control(operationRequest({ id: randomUUID(), action: 'shell-close', arguments: { session: t.pty } }));
        if (result.closed === true || result.state === 'closed') { this.release(t); return; }
      } catch (error) {
        if (error instanceof ServiceError && error.status === 404 && t.opened && (!t.recovered || t.target.canRetryClose)) { this.release(t); return; }
      }
      const receipt = this.receipts.get(t.job.id);
      if (receipt) this.reportFailure(receipt, "PTY close remains unconfirmed");
      t.closeUncertain = true;
      t.retryAt = this.clock() + Math.min(30, 2 ** Math.min(t.failures++, 5));
    });
  }

  async close(): Promise<void> {
    this.closing = true;
    this.refusal?.close();
    for (const t of this.terminals.values()) t.channel?.close();
    await this.refusal?.work;
    await Promise.allSettled([...this.terminals.values()].map(t => t.work));
    for (const t of this.terminals.values()) { t.retryAt = this.clock(); this.cleanup(t); }
    await Promise.allSettled([...this.terminals.values()].map(t => t.work));
    if (this.terminals.size) throw new ServiceError('Terminal cleanup remains unconfirmed.', 409);
  }
}

async function terminalReadRetry(work: () => Promise<RecordValue>, read: boolean, live: () => boolean): Promise<RecordValue> {
  for (let wait = 250; live(); wait *= 2) {
    try { return await work(); }
    catch (error) {
      if (!read || !(error instanceof ServiceError) || error.status < 500 || wait > 4000) throw error;
      await pause(wait);
    }
  }
  throw new ServiceError('Terminal authorization ended.', 410);
}

async function terminalError(channel: TerminalChannel, message: string): Promise<void> {
  await channel.sendControl({ type: 'error', code: 'session_incomplete', message, outcome: 'unknown' });
  await awaitViewerClose(channel);
}

/** The dashboard closes its socket after consuming exited. Input already in
 * flight cannot acknowledge output. A single deadline bounds the entire drain. */
async function awaitViewerClose(channel: TerminalChannel): Promise<void> {
  const deadline = setTimeout(() => channel.close(), 2000);
  try {
    while (channel.open) await channel.receive(2);
  } finally { clearTimeout(deadline); }
}
