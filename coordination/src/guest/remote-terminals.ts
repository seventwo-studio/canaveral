import { setTimeout as pause } from 'node:timers/promises';
import { randomUUID } from 'node:crypto';
import { ServiceError } from '../errors.ts';
import type { RecordValue } from '../runtime-process.ts';
import type { SessionChannel } from '../control/session-protocol.ts';
type TerminalChannel = SessionChannel & { readonly open: boolean };
import { TERMINAL_IDLE_SECONDS, TERMINAL_LIFETIME_SECONDS, TERMINALS_PER_HOST, TERMINALS_PER_MACHINE } from '../control/terminal-capability.ts';
import type { SqliteStore } from '../sqlite.ts';
import { operationRequest } from '../control/devices.ts';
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
  stopped(): boolean;
  control(operation: ReturnType<typeof operationRequest>, check?: () => boolean): Promise<RecordValue>;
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
  private readonly attempted = new Map<string, string>();
  private jobs = new Map<string, TerminalJob>();
  private closing = false;
  constructor(private readonly clock: () => number, private readonly wall: () => number, private readonly attachments: TerminalAttachments,
    private readonly store: SqliteStore) {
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
    recover: (receipt: CleanupReceipt) => TerminalTarget | undefined): void {
    this.jobs = new Map(jobs.map(job => [job.id, job]));
    for (const id of this.attempted.keys()) if (!this.jobs.has(id)) this.attempted.delete(id);
    for (const r of this.receipts.values()) {
      if (this.terminals.has(r.id)) continue;
      const owned = recover(r);
      if (!owned) continue;
      const job: TerminalJob = { id: r.id, ownerId: r.owner, machineId: r.machine, generation: '', state: 'detached', reconnect: true, attachBefore: '' };
      this.terminals.set(r.id, { job, target: owned, pty: r.pty, created: 0, used: 0, opened: r.opened === 1,
        mayExist: true, retired: true, recovered: true, retryAt: this.clock(), failures: 0 });
    }
    for (const t of this.terminals.values()) {
      if (!this.active(t)) t.retired = true;
      if (t.retired) { t.channel?.close(); this.cleanup(t); }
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
            unclaimed.filter(r => r.machine === job.machineId).length >= TERMINALS_PER_MACHINE) continue;
        const owned = target(job);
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
    const control = (action: string, args: RecordValue, check?: () => boolean) =>
      t.target.control(operationRequest({ id: randomUUID(), action, arguments: { ...args, session: t.pty } }), check);
    let detach: (() => void) | undefined;
    try {
      const ready = await channel.receive(30);
      if (!ready || ready instanceof Uint8Array || ready.type !== 'ready' || ready.sessionId !== job.id || ready.generation !== job.generation || ready.capability !== 'pty' || !live()) return;
      if (job.reconnect && !t.opened) {
        t.retired = true;
        await terminalError(channel, 'This terminal has ended. Open a new terminal.');
        return;
      }
      detach = this.attachments.claim(job.machineId, t.pty);
      if (!t.opened) {
        const receipt = { id: job.id, machine: job.machineId, owner: job.ownerId, fingerprint: t.target.fingerprint, pty: t.pty, opened: 0 };
        this.store.transaction(db => db.prepare('INSERT INTO remote_pty_cleanup VALUES (?,?,?,?,?,0)')
          .run(receipt.id, receipt.machine, receipt.owner, receipt.fingerprint, receipt.pty));
        this.receipts.set(job.id, receipt);
        t.mayExist = true; // Set before dispatch, including a lost open acknowledgement.
        if ((await control('shell-open', {}, live)).session !== t.pty) throw new ServiceError('Terminal open was not confirmed.', 409);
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
          try { await channel.receive(2); } finally { t.retired = true; }
        },
      });
    } catch {

      if (t.mayExist && !t.opened) t.retired = true;
      if (live()) {
        try { await terminalError(channel, 'The runner could not open this terminal.'); } catch { /* Peer ended. */ }
      }
    } finally { detach?.(); channel.close(); delete t.channel; }
  }

  private cleanup(t: Terminal): void {
    if (t.work || this.clock() < t.retryAt) return;
    const release = () => {
      if (t.mayExist) {
        this.store.transaction(db => db.prepare('DELETE FROM remote_pty_cleanup WHERE id=?').run(t.job.id));
        this.receipts.delete(t.job.id);
      }
      t.target.release(); this.terminals.delete(t.job.id);
    };
    if (!t.mayExist || t.target.stopped()) { release(); return; }
    if (t.closeUncertain && !t.target.canRetryClose) return;
    this.work(t, async () => {
      try {
        const result = await t.target.control(operationRequest({ id: randomUUID(), action: 'shell-close', arguments: { session: t.pty } }));
        if (result.closed === true || result.state === 'closed') { release(); return; }
      } catch (error) {
        if (error instanceof ServiceError && error.status === 404 && t.opened && (!t.recovered || t.target.canRetryClose)) { release(); return; }
      }
      t.closeUncertain = true;
      t.retryAt = this.clock() + Math.min(30, 2 ** Math.min(t.failures++, 5));
    });
  }

  async close(): Promise<void> {
    this.closing = true;
    for (const t of this.terminals.values()) t.channel?.close();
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
  await channel.receive(2);
}
