/** Owner display and terminal sessions for unleased machines. The dashboard opens one per viewer under the
 * viewer's own credential; the machine's host attaches outbound. Every relayed message
 * and a 250 ms monitor re-check this same ownership, scope and assignment state. */
import { coldFenced, requireNotCold } from "./cold-ledger.ts";
import { randomUUID } from 'node:crypto';
import type { DatabaseSync } from 'node:sqlite';
import { tokenHash } from '../accounts.ts';
import { ServiceError, object } from '../errors.ts';
import type { SqliteStore } from '../sqlite.ts';
import { owns, requireScope } from './contracts.ts';
import type { ControlModule, ControlRequest, Principal } from './contracts.ts';
import { MachineStore, machineDigest, mobileDisplaySelectors, offersMobileDisplay, registerMachineHooks } from './machines.ts';
import { deletion, leaseOwned } from './lifecycle.ts';
import { uuid } from '../protocol/transfers.ts';
import { terminalSelectors, offersTerminal, TERMINAL_LIFETIME_SECONDS, TERMINAL_RECONNECT_SECONDS } from '../protocol/terminal-capability.ts';
import type { SessionSide } from '../protocol/session-protocol.ts';

type OwnerSegment = 'display-sessions' | 'terminal-sessions';
type OwnerSessionCommand<S extends OwnerSegment> = S extends OwnerSegment ?
  | { type: `${S}.attach`; sessionId: string; generation: string; side: SessionSide; ownerId: string; token: string }
  | { type: `${S}.authorized`; sessionId: string; generation: string; ready?: boolean }
  | { type: `${S}.disconnect`; sessionId: string; generation: string } : never;
export type DisplaySessionCommand = OwnerSessionCommand<OwnerSegment>;
type Row = { id: string; machine: string; host: string; binding: string; generation: string; credential: string; host_credential: string | null; state: string; created: number; host_attached: number; consumer_attached: number; seen: number | null; attempt?: number; attach_started?: number | null };
const LIVE = ['pending', 'attaching', 'ready'];
/** Both peers must attach within this window; a ready session has no fixed lifetime. */
export const DISPLAY_ATTACH_SECONDS = 30;
/** Live sessions per machine, host and creating credential; rows per machine in any state
 * within the retention window, so a create/close loop cannot grow the table. */
const PER_MACHINE = 4, PER_HOST = 16, PER_CREDENTIAL = 8, ROWS_PER_MACHINE = 64, RETAIN_SECONDS = 300;
/** One owner's live sessions on a shared host, across all of their credentials. */
const PER_OWNER_HOST = 8;
/** A ready session whose broker has not re-checked it for this long has lost its relay
 * (for example a crashed broker or a lost disconnect) and releases its slot. */
const READY_LIVENESS_SECONDS = 10;
/** A successful re-check refreshes the liveness timestamp at most this often, so a session
 * that is still being re-checked never comes within READY_LIVENESS_SECONDS of lapsing. */
const LIVENESS_WRITE_SECONDS = 1;
function binding(m: Record<string, unknown>): string { return machineDigest([m.id, m.host, m.owner, m.template, m.request]); }

export class OwnerDisplaySessions implements ControlModule {
  private readonly table: string;
  private readonly segment: OwnerSegment;
  private readonly live: string;
  constructor(readonly store: SqliteStore, readonly machines: MachineStore, readonly principalHash: (db: DatabaseSync, hash: string) => Principal,
    private readonly terminal = false) {
    this.table = terminal ? 'owner_terminal_sessions' : 'owner_display_sessions';
    this.segment = terminal ? 'terminal-sessions' : 'display-sessions';
    this.live = terminal ? "'pending','attaching','ready','detached'" : "'pending','attaching','ready'";
    store.transaction(db => { db.exec(`CREATE TABLE IF NOT EXISTS ${this.table} (
      id TEXT PRIMARY KEY,machine TEXT NOT NULL,host TEXT NOT NULL,binding TEXT NOT NULL,generation TEXT NOT NULL,
      credential TEXT NOT NULL,host_credential TEXT,state TEXT NOT NULL,created REAL NOT NULL,
      host_attached INTEGER NOT NULL,consumer_attached INTEGER NOT NULL,seen REAL${terminal ? ',attempt INTEGER NOT NULL DEFAULT 0,attach_started REAL' : ''});
      CREATE INDEX IF NOT EXISTS ${this.table}_host ON ${this.table}(host,state);
      CREATE INDEX IF NOT EXISTS ${this.table}_state ON ${this.table}(state,created);
      CREATE INDEX IF NOT EXISTS ${this.table}_machine ON ${this.table}(machine,created);
      UPDATE ${this.table} SET state='disconnected' WHERE state IN (${this.live});`);
      // Additive column for databases created before the liveness timestamp.
      if (!(db.prepare(`PRAGMA table_info(${this.table})`).all() as Array<{ name: string }>).some(c => c.name === 'seen'))
        db.exec(`ALTER TABLE ${this.table} ADD COLUMN seen REAL`); });
    registerMachineHooks(store, {
      heartbeatResponse: (db, host) => {
        this.refresh(db); this.prune(db);
        return { [terminal ? 'terminalSessions' : 'displaySessions']: (db.prepare(`SELECT * FROM ${this.table} WHERE host=? AND state IN (${this.live}) ORDER BY created,id LIMIT ?`).all(host, PER_HOST) as unknown as Row[]).map(r => this.view(r, db)) };
      },
    });
  }
  private fail(status = 409): never { throw new ServiceError(this.terminal ? 'Terminal session rejected.' : 'Display session rejected.', status); }
  private row(db: DatabaseSync, id: string): Row {
    return db.prepare(`SELECT * FROM ${this.table} WHERE id=?`).get(uuid(id)) as unknown as Row ?? this.fail(404);
  }
  private view(r: Row, db: DatabaseSync) {
    return { id: r.id, machineId: r.machine, generation: r.generation, capability: this.terminal ? 'pty' : 'display', protocol: 'canaveral-session-v1', state: r.state,
      attachBefore: new Date(((r.attach_started ?? r.created) + DISPLAY_ATTACH_SECONDS) * 1000).toISOString(),
      ...(this.terminal ? { ownerId: this.target(db, r.machine).owner, reconnect: Number(r.attempt) > 0 } : {}) };
  }
  private target(db: DatabaseSync, id: string, principal?: Principal): Record<string, unknown> {
    const m = db.prepare(`SELECT m.*,h.enabled,h.seen,CASE WHEN json_extract(m.template,'$.mode')='device' THEN ${mobileDisplaySelectors} END AS mobileDisplay,
      ${this.terminal ? terminalSelectors + ' AS terminalPlatforms,' : ''} h.credential AS hostCredential FROM machines m JOIN hosts h ON h.id=m.host WHERE m.id=?`).get(uuid(id));
    if (!m || principal && !owns(principal, m.owner)) return this.fail(404);
    return m;
  }
  private supported(m: Record<string, unknown>, template = object(JSON.parse(String(m.template)))): boolean {
    if (this.terminal) return typeof m.owner === 'string' && offersTerminal(m.terminalPlatforms, template);
    return template.mode === 'desktop' || typeof m.owner === 'string' && offersMobileDisplay(m.mobileDisplay, template);
  }
  /** The creating credential must still hold machine access to this exact, running,
   * unleased assignment on a fresh host whose credential has not rotated since attach. */
  private current(db: DatabaseSync, r: Row): boolean {
    try {
      const principal = this.principalHash(db, r.credential), m = this.target(db, r.machine, principal);
      if (this.terminal && principal.kind === 'token' && !principal.scopes.includes('machines:access')) return false;
      if (!(principal.kind === 'operator' || principal.user?.role === 'admin' && principal.scopes.includes('admin') || principal.scopes.includes('machines:access'))) return false;
      if (coldFenced(db, r.machine)) return false;
      const now = this.store.clock();
      return binding(m) === r.binding && m.host === r.host && m.enabled === 1 && m.desired === 'running' && m.observed === 'running' && now - Number(m.seen) < 30 &&
        !deletion(db, r.machine) && !leaseOwned(db, r.machine) && this.supported(m) &&
        (!this.terminal || now < r.created + TERMINAL_LIFETIME_SECONDS) &&
        (r.state === 'ready' ? now - Number(r.seen ?? r.created) < READY_LIVENESS_SECONDS :
          r.state === 'detached' ? now < Number(r.seen) + TERMINAL_RECONNECT_SECONDS : now < (r.attach_started ?? r.created) + DISPLAY_ATTACH_SECONDS) && (!r.host_credential || r.host_credential === m.hostCredential);
    } catch { return false; }
  }
  private refresh(db: DatabaseSync): void {
    for (const r of db.prepare(`SELECT * FROM ${this.table} WHERE state IN (${this.live})`).all() as unknown as Row[]) if (!this.current(db, r)) this.disconnect(db, r);
  }
  private prune(db: DatabaseSync): void {
    db.prepare(`DELETE FROM ${this.table} WHERE state='disconnected' AND ${this.terminal ? 'COALESCE(seen,created)' : 'created'}<?`).run(this.store.clock() - RETAIN_SECONDS);
  }
  private disconnect(db: DatabaseSync, r: Row): void { db.prepare(`UPDATE ${this.table} SET state='disconnected' WHERE id=? AND state IN (${this.live})`).run(r.id); }
  command(command: DisplaySessionCommand): unknown {
    return this.store.transaction(db => {
      // The broker asks once per relayed message: check only this row, and record a lapse.
      const r = this.row(db, command.sessionId);
      if (!command.type.startsWith(this.segment + '.') || r.generation !== uuid(command.generation)) return this.fail(403);
      if (command.type === 'display-sessions.disconnect' || command.type === 'terminal-sessions.disconnect') {
        if (this.terminal && r.state === 'ready' && this.current(db, r))
          db.prepare(`UPDATE ${this.table} SET state='detached',seen=? WHERE id=?`).run(this.store.clock(), r.id);
        else if (r.state !== 'detached') this.disconnect(db, r);
        return { disconnected: true };
      }
      if (command.type === 'display-sessions.authorized' || command.type === 'terminal-sessions.authorized') {
        const authorized = LIVE.includes(r.state) && this.current(db, r);
        if (LIVE.includes(r.state) && !authorized) this.disconnect(db, r);
        // Each successful broker re-check keeps a ready session alive, but the timestamp is
        // written at most once per LIVENESS_WRITE_SECONDS: the broker asks once per relayed
        // input message, and a durable commit for each one bounded input throughput by disk
        // latency. Authority is still evaluated on every check.
        const now = this.store.clock(), age = now - Number(r.seen);
        if (authorized && (r.seen === null || !(age >= 0 && age < LIVENESS_WRITE_SECONDS))) db.prepare(`UPDATE ${this.table} SET seen=? WHERE id=?`).run(now, r.id);
        return { authorized: authorized && (!command.ready || r.state === 'ready') };
      }
      if (!('side' in command) || !LIVE.includes(r.state) || !this.current(db, r)) return this.fail(410);
      if (command.side === 'host') {
        if (uuid(command.ownerId) !== r.host) return this.fail(403);
        this.machines.authenticateHost(r.host, command.token);
        if (r.host_attached) return this.fail(409);
        db.prepare(`UPDATE ${this.table} SET host_attached=1,host_credential=?,state=?,seen=? WHERE id=?`).run(machineDigest(command.token), r.consumer_attached ? 'ready' : 'attaching', this.store.clock(), r.id);
      } else {
        if (uuid(command.ownerId) !== r.machine || tokenHash(command.token) !== r.credential || r.consumer_attached) return this.fail(403);
        db.prepare(`UPDATE ${this.table} SET consumer_attached=1,state=?,seen=? WHERE id=?`).run(r.host_attached ? 'ready' : 'attaching', this.store.clock(), r.id);
      }
      return this.view(this.row(db, r.id), db);
    });
  }
  handle(req: ControlRequest) {
    const p = req.parts;
    if (!(p[0] === 'v1' && p[1] === 'machines' && p[3] === this.segment && (p.length === 4 && req.method === 'POST' || p.length === 5 && req.method === 'GET' || p.length === 6 && (p[5] === 'close' || this.terminal && p[5] === 'reconnect') && req.method === 'POST'))) return undefined;
    if (req.query.size) return this.fail(400);
    return this.store.transaction(db => {
      this.refresh(db);
      const principal = requireScope(req, 'access');
      if (this.terminal && principal.kind === 'token' && !principal.scopes.includes('machines:access')) return this.fail(403);
      const m = this.target(db, p[2]!, principal), hash = tokenHash(req.token);
      if (p.length !== 4) {
        const r = this.row(db, p[4]!);
        // Sessions are bearer-bound: another credential of the same owner cannot observe or end them.
        if (r.machine !== m.id || r.credential !== hash) return this.fail(404);
        if (p.length === 6) {
          if (Object.keys(req.body).length) this.fail(400);
          if (p[5] === 'close') this.disconnect(db, r);
          else if (r.state === 'detached' && this.current(db, r)) {
            db.prepare(`UPDATE ${this.table} SET state='pending',generation=?,attempt=attempt+1,attach_started=?,host_attached=0,consumer_attached=0 WHERE id=?`)
              .run(randomUUID(), this.store.clock(), r.id);
          } else if (!(r.state === 'pending' && Number(r.attempt) > 0)) {
            throw new ServiceError(r.state === 'disconnected' ? 'This terminal has ended. Open a new terminal.' : 'The terminal viewer is still detaching.',
              r.state === 'disconnected' ? 410 : 409);
          }
        }
        return { body: this.view(this.row(db, r.id), db) };
      }
      if (Object.keys(req.body).length !== 1 || !Object.hasOwn(req.body, 'id')) return this.fail(400);
      const id = uuid(req.body.id);
      const old = db.prepare(`SELECT * FROM ${this.table} WHERE id=?`).get(id) as unknown as Row | undefined;
      if (old) {
        if (old.machine !== m.id || old.binding !== binding(m) || old.credential !== hash) return this.fail(this.terminal ? 404 : 409);
        if (this.terminal && old.state !== 'pending') return this.fail(old.state === 'disconnected' ? 410 : 409);
        return { body: this.view(this.row(db, id), db) };
      }
      const template = object(JSON.parse(String(m.template)));
      requireNotCold(db, String(m.id));
      if (m.enabled !== 1 || m.desired !== 'running' || m.observed !== 'running' || this.store.clock() - Number(m.seen) >= 30 || deletion(db, String(m.id)) || leaseOwned(db, String(m.id))) return this.fail(409);
      if (!this.supported(m, template)) {
        if (this.terminal) throw new ServiceError('This machine has no remote terminal adapter.', 409, { code: 'capability_unsupported' });
        if (template.mode === 'device' && typeof m.owner === 'string') throw new ServiceError('This host has no interactive display adapter for this device.', 409, { code: 'capability_unsupported' });
        return this.fail(409);
      }
      const live = (column: string, value: unknown) => Number(db.prepare(`SELECT COUNT(*) AS n FROM ${this.table} WHERE ${column}=? AND state IN (${this.live})`).get(value as string)!.n);
      const recent = Number(db.prepare(`SELECT COUNT(*) AS n FROM ${this.table} WHERE machine=? AND created>=?`).get(String(m.id), this.store.clock() - RETAIN_SECONDS)!.n);
      const ownerOnHost = Number(db.prepare(`SELECT COUNT(*) AS n FROM ${this.table} s JOIN machines o ON o.id=s.machine WHERE s.host=? AND o.owner IS ? AND s.state IN (${this.live})`).get(String(m.host), m.owner as string)!.n);
      if (live('machine', m.id) >= PER_MACHINE || live('host', m.host) >= PER_HOST || live('credential', hash) >= PER_CREDENTIAL || ownerOnHost >= PER_OWNER_HOST || recent >= ROWS_PER_MACHINE) return this.fail(429);
      db.prepare(`INSERT INTO ${this.table} (id,machine,host,binding,generation,credential,host_credential,state,created,host_attached,consumer_attached,seen) VALUES (?,?,?,?,?,?,?,'pending',?,0,0,NULL)`).run(id, String(m.id), String(m.host), binding(m), randomUUID(), hash, this.terminal ? String(m.hostCredential) : null, this.store.clock());
      return { status: 201, body: this.view(this.row(db, id), db) };
    });
  }
}
