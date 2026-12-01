import { aliasHeaders } from "./target-aliases.ts";
import { matchesSession, upgradeTargets } from "./targets.ts";
import type { TargetRoute } from "./targets.ts";
import { capabilityUnsupported } from "../protocol/capabilities/errors.ts";
import { requireDomainAdmission, requireHostAdmission } from "./maintenance.ts";
import { createHash, randomUUID, timingSafeEqual } from "node:crypto";
import type { IncomingMessage } from "node:http";
import type { DatabaseSync } from "node:sqlite";
import type { Duplex } from "node:stream";
import { ConsumerIdentities, identifier } from "../consumers.ts";
import { RunnerEnrollment } from "../enrollment.ts";
import type { Binding } from "../enrollment.ts";
import { LinuxLeases } from "../linux-leases.ts";
import { captureJournalRefusal } from "../mobile-live.ts";
import { secret, ServiceError } from "../errors.ts";
import type { SqliteStore } from "../sqlite.ts";
import type { ControlModule, ControlOptions, ControlRequest, ControlResponse } from "./contracts.ts";
import { registerMachineHooks } from "./machines.ts";
import { legacyDigest } from "../protocol/templates.ts";
import { legacySessionLease, refreshLegacyLeases, legacyMachineReady, leaseEligible, capabilities } from "./leases.ts";
import { exact, MAX_BINARY_BYTES, SESSION_PROTOCOL, validateRelayMessage } from "../protocol/session-protocol.ts";
import type { SessionCapability, SessionSide } from "../protocol/session-protocol.ts";
import type { RelayCapability } from '../protocol/session-protocol.ts';
import type { VideoSessionCommand } from './mobile-video-sessions.ts';
import type { DisplaySessionCommand } from './display-sessions.ts';
import type { LiveViewCommand } from './live-views.ts';
import type { TunnelCommand } from './lease-tunnels.ts';
import { TUNNEL_AUTHORITY_MS, TUNNEL_RELAY_BYTES, TUNNEL_RELAY_MESSAGES, TUNNEL_RELAY_OPENS } from "../tunnel-relay.ts";
import { heartbeatOption, SocketPeer } from "../protocol/session-socket.ts";
import type { SessionHeartbeat } from "../protocol/session-socket.ts";

const LIVE = ["pending", "attaching", "ready"];
const CAPABILITIES = { pty: "pty", display: "displayStream", upload: "files", download: "files", accessibility: "hierarchy" } as const;
interface SessionRow {
  id: string; lease: string; machine: string; assignment: string; host: string; controller: string; runner_generation: number; incarnation: string;
  request: string; generation: string; credential: string; state: string; created: number; attach_deadline: number; deadline: number;
  consumer_attached: number; host_attached: number;
  ledger: "legacy" | "linux";
}
interface LeaseRow { id: string; application: string; credential: string | null; expires: number; state: string; runtime: string; member: string; capabilities: string; required: string; domain: string; backend: string; image_id: string; image_revision: string; arch: string; digest: string }
interface AssignmentRow { id: string; lease: string; controller: string; runner: string; generation: number; incarnation: string; report: string | null; closed: number }
export interface SessionView {
  id: string; leaseId: string; member: string; capability: SessionCapability; generation: string; protocol: typeof SESSION_PROTOCOL;
  state: string; createdAt: string; attachBefore: string; authorizationDeadline: string;
}
export type SessionCommand =
  | { type: "sessions.attach"; targetRoute?: TargetRoute; sessionId: string; generation: string; side: SessionSide; ownerId: string; token: string; binding?: Binding }
  | { type: "sessions.authorized"; sessionId: string; generation: string; ready?: boolean }
  | { type: "sessions.disconnect"; sessionId: string; generation: string };
export interface SessionModule extends ControlModule { sessionCommand(command: SessionCommand): unknown; requireLeaseKey(id: string, token: string): void }
function bindingOf(a: AssignmentRow): Binding { return { controllerId: a.controller, runnerId: a.runner, generation: a.generation, incarnationId: a.incarnation }; }
function hash(token: string): string { return createHash("sha256").update("linux-lease:" + secret(token), "ascii").digest("hex"); }
function matches(a: string, b: string): boolean { return a.length === b.length && timingSafeEqual(Buffer.from(a, "hex"), Buffer.from(b, "hex")); }
function utc(value: number): string { return new Date(value * 1000).toISOString(); }

/** Owns additive session claims; never adopts legacy host/lease tables or stores payloads. */
export class AccessSessions implements SessionModule {
  readonly applications: ConsumerIdentities;
  readonly runners: RunnerEnrollment;
  readonly leases: LinuxLeases;
  constructor(readonly store: SqliteStore, readonly options: ControlOptions) {
    this.applications = new ConsumerIdentities(store);
    this.runners = new RunnerEnrollment(store, options.controllerId);
    this.leases = new LinuxLeases(store, this.applications, this.runners);
    store.transaction(db => {
      db.exec(`CREATE TABLE IF NOT EXISTS control_access_sessions (
        id TEXT PRIMARY KEY,lease TEXT NOT NULL,machine TEXT NOT NULL,assignment TEXT NOT NULL,host TEXT NOT NULL,
        controller TEXT NOT NULL,runner_generation INTEGER NOT NULL,incarnation TEXT NOT NULL,request TEXT NOT NULL,generation TEXT NOT NULL,
        credential TEXT NOT NULL,state TEXT NOT NULL,created REAL NOT NULL,attach_deadline REAL NOT NULL,deadline REAL NOT NULL,
        consumer_attached INTEGER NOT NULL DEFAULT 0,host_attached INTEGER NOT NULL DEFAULT 0,ledger TEXT NOT NULL DEFAULT 'linux');
        CREATE INDEX IF NOT EXISTS control_access_sessions_host ON control_access_sessions(host,state);
        UPDATE control_access_sessions SET state='disconnected' WHERE state IN ('pending','attaching','ready');`);
      if (db.prepare("SELECT 1 FROM sqlite_master WHERE type='table' AND name='access_sessions'").get()) {
        for (const old of db.prepare("SELECT * FROM access_sessions").all()) {
          const v = JSON.parse(String(old.request)) as { id: string; member: string; capability: string };
          const request = JSON.stringify({ id: identifier(v.id), member: v.member, capability: v.capability });
          const existing = this.row(db, String(old.id));
          if (existing) {
            if (existing.ledger !== "legacy" || existing.lease !== old.lease || existing.generation !== old.generation || existing.request !== request)
              throw new ServiceError("Persisted session identity conflicts across ledgers.", 409);
            continue;
          }
          db.prepare("INSERT INTO control_access_sessions VALUES (?,?,?,'',?,'',0,'',?,?,?,?,?,?,?, ?,?,'legacy')")
            .run(String(old.id), String(old.lease), String(old.machine), String(old.host), request, String(old.generation), String(old.credential),
              LIVE.includes(String(old.state)) ? "disconnected" : String(old.state), Number(old.created), Number(old.attach_deadline), Number(old.deadline), Number(old.consumer_attached), Number(old.host_attached));
        }
        db.exec("UPDATE access_sessions SET state='disconnected' WHERE state IN ('pending','attaching','ready')");
      }
    });
    registerMachineHooks(store, { heartbeatResponse: (db, host) => {
      this.refresh(db);
      return { accessSessions: (db.prepare("SELECT * FROM control_access_sessions WHERE ledger='legacy' AND host=? AND host_attached=0 AND state IN ('pending','attaching') ORDER BY created,id LIMIT 100")
        .all(host) as unknown as SessionRow[]).map(row => ({ ...this.view(row), machineId: row.machine, controllerNow: store.clock() })) };
    } });
  }
  private isLegacy(db: DatabaseSync, id: string): boolean {
    const legacy = !!db.prepare("SELECT 1 FROM sqlite_master WHERE type='table' AND name='leases'").get() && !!db.prepare("SELECT 1 FROM leases WHERE id=?").get(id);
    if (legacy && this.lease(db, id)) throw new ServiceError("Lease identity is ambiguous across ledgers.", 409);
    return legacy;
  }
  private legacyMachine(db: DatabaseSync, lease: string, member: string): Record<string, unknown> | undefined {
    return db.prepare("SELECT m.*,h.seen,h.enabled,h.offer AS host_offer FROM machines m JOIN lease_members lm ON lm.machine=m.id JOIN hosts h ON h.id=m.host WHERE lm.lease=? AND lm.name=?").get(lease, member);
  }
  private refreshLegacy(db: DatabaseSync, row: SessionRow, now: number): void {
    const l = db.prepare("SELECT l.*,c.revoked FROM leases l JOIN consumers c ON c.id=l.consumer WHERE l.id=?").get(row.lease);
    let state = row.state;
    if (!l || l.revoked || l.credential !== row.credential) state = "revoked";
    else if (l.state === "expired" || now >= Number(l.expires)) state = "expired";
    else if (!["provisioning", "ready"].includes(String(l.state))) state = "revoked";
    else if (state !== "ready" && now >= row.attach_deadline) state = "expired";
    else {
      const machine = this.legacyMachine(db, row.lease, this.view(row).member);
      if (!machine || machine.id !== row.machine || machine.host !== row.host || machine.desired !== "running" ||
        !leaseEligible(JSON.parse(String(machine.host_offer)), JSON.parse(String(machine.template))) || !legacyMachineReady(db, machine, now)) state = "disconnected";
    }
    db.prepare("UPDATE control_access_sessions SET state=?,deadline=? WHERE id=?").run(state, Number(l?.expires ?? row.deadline), row.id);
  }
  private createLegacy(db: DatabaseSync, leaseId: string, token: string, id: string, request: string, route?: TargetRoute): { created: boolean; session: SessionView } {
    const l = legacySessionLease(db, leaseId, token), old = this.row(db, id), v = JSON.parse(request) as { member: string; capability: SessionCapability };
    if (old) {
      if (old.lease !== leaseId || old.ledger !== "legacy") throw new ServiceError("Unknown session.", 404);
      if (old.request !== request) throw new ServiceError("Session identity belongs to another request.", 409);
      this.checkTarget(db, old, route);
      return { created: false, session: this.view(old) };
    }
    const now = this.store.clock();
    if (!["provisioning", "ready"].includes(String(l.state)) || now >= Number(l.expires)) throw new ServiceError("Lease has ended.", 410);
    const m = this.legacyMachine(db, leaseId, v.member);
    if (!m) throw new ServiceError("Unknown environment member.", 404);
    requireHostAdmission(db, String(m.host));
    const image = JSON.parse(String(m.template)) as Record<string, unknown>;
    if (route?.session === "transfer" && image.os === "android") throw capabilityUnsupported();
    if (!capabilities(image)[CAPABILITIES[v.capability]]) throw new ServiceError("Requested session capability is unsupported.", 409, { code: "capability_unsupported" });
    if (l.state !== "ready" || m.desired !== "running" || !leaseEligible(JSON.parse(String(m.host_offer)), image) || !legacyMachineReady(db, m, now))
      throw new ServiceError("Environment member is not ready for access.", 409, { code: "member_not_ready" });
    db.prepare("INSERT INTO control_access_sessions VALUES (?,?,?,'',?,'',0,'',?,?,?,'pending',?,?,?,0,0,'legacy')")
      .run(id, leaseId, String(m.id), String(m.host), request, randomUUID(), String(l.credential), now, now + 30, Number(l.expires));
    return { created: true, session: this.view(this.row(db, id)!) };
  }
  private row(db: DatabaseSync, id: string): SessionRow | undefined {
    return db.prepare("SELECT * FROM control_access_sessions WHERE id=?").get(id) as unknown as SessionRow | undefined;
  }
  private lease(db: DatabaseSync, id: string): LeaseRow | undefined { return db.prepare("SELECT * FROM linux_leases WHERE id=?").get(id) as unknown as LeaseRow | undefined; }
  private assignment(db: DatabaseSync, lease: string): AssignmentRow | undefined {
    return db.prepare("SELECT * FROM linux_lease_assignments WHERE lease=?").get(lease) as unknown as AssignmentRow | undefined;
  }
  private view(row: SessionRow): SessionView {
    const request = JSON.parse(row.request) as { member: string; capability: SessionCapability };
    return { id: row.id, leaseId: row.lease, member: request.member, capability: request.capability, generation: row.generation,
      protocol: SESSION_PROTOCOL, state: row.state, createdAt: utc(row.created), attachBefore: utc(row.attach_deadline), authorizationDeadline: utc(row.deadline) };
  }
  /** Account/admin/application credentials deliberately cannot substitute for a current lease key. */
  private authenticate(db: DatabaseSync, id: string, token: string): LeaseRow {
    const lease = this.lease(db, identifier(id));
    let supplied: string;
    try { supplied = hash(token); } catch { throw new ServiceError("Lease credential rejected.", 401); }
    if (!lease?.credential || !matches(lease.credential, supplied) || !this.applications.active(db, lease.application)) {
      // Distinguish an owning application from malformed/cross-role credentials without disclosing another lease.
      let owner = false;
      try { owner = this.applications.verify(db, token).id === lease?.application; } catch { /* fixed refusal */ }
      if (owner) throw new ServiceError("A lease-scoped credential is required for guest access.", 403, { code: "lease_credential_required" });
      throw new ServiceError("Lease credential rejected.", 401);
    }
    return lease;
  }
  private eligible(db: DatabaseSync, lease: LeaseRow, a: AssignmentRow | undefined, capability: SessionCapability): boolean {
    if (!a || a.closed || lease.state !== "ready" || lease.runtime !== "running" || !this.runners.current(db, bindingOf(a))) return false;
    const report: unknown = a.report ? JSON.parse(a.report) : null;
    const required = JSON.parse(lease.required) as string[], offered = JSON.parse(lease.capabilities) as string[];
    const index = ["command", "pty", "files"].indexOf(CAPABILITIES[capability]);
    // This ledger only admits headless Linux: no synthetic display/accessibility fallback.
    if (index < 0 || !offered.includes(CAPABILITIES[capability]) || !Array.isArray(report) || report.length !== 14 || report[6 + index] !== true ||
        !required.every(c => report[6 + ["command", "pty", "files"].indexOf(c)] === true)) return false;
    const approval = db.prepare("SELECT * FROM linux_lease_runner_approvals WHERE controller=? AND runner=? AND generation=? AND incarnation=? AND revoked=0")
      .get(a.controller, a.runner, a.generation, a.incarnation) as { domain: string; backend: string; images: string } | undefined;
    const image = JSON.stringify([lease.image_id, lease.image_revision, lease.arch, lease.digest]);
    return !!approval && approval.domain === lease.domain && approval.backend === lease.backend && (JSON.parse(approval.images) as string[]).includes(image);
  }
  private refresh(db: DatabaseSync): void {
    const now = this.store.clock();
    if (db.prepare("SELECT 1 FROM sqlite_master WHERE type='table' AND name='leases'").get()) refreshLegacyLeases(db, now);
    for (const row of db.prepare("SELECT * FROM control_access_sessions WHERE state IN ('pending','attaching','ready')").all() as unknown as SessionRow[]) {
      if (row.ledger === "legacy") { this.refreshLegacy(db, row, now); continue; }
      const lease = this.lease(db, row.lease), a = lease ? this.assignment(db, lease.id) : undefined;
      let state = row.state;
      if (!lease || !this.applications.active(db, lease.application) || lease.credential !== row.credential) state = "revoked";
      else if (lease.state === "expired" || now >= lease.expires) state = "expired";
      else if (!["provisioning", "ready"].includes(lease.state)) state = "revoked";
      else if (row.state !== "ready" && now >= row.attach_deadline) state = "expired";
      else if (!a || a.id !== row.assignment || a.runner !== row.host || a.controller !== row.controller || a.generation !== row.runner_generation || a.incarnation !== row.incarnation ||
        !this.eligible(db, lease, a, this.view(row).capability)) state = "disconnected";
      db.prepare("UPDATE control_access_sessions SET state=?,deadline=? WHERE id=?").run(state, lease?.expires ?? row.deadline, row.id);
    }
  }
  private transaction<T>(fn: (db: DatabaseSync) => T): T { return this.store.transaction(db => { this.refresh(db); return fn(db); }); }
  create(leaseId: string, token: string, value: unknown, route?: TargetRoute): { created: boolean; session: SessionView } {
    const v = exact(value, ["id", "member", "capability"]), id = identifier(v.id), lease = identifier(leaseId);
    if (typeof v.member !== "string" || typeof v.capability !== "string" || !Object.hasOwn(CAPABILITIES, v.capability)) throw new ServiceError("Session requires an explicit member and supported capability.", 400);
    if (!matchesSession(route?.session, v.capability as SessionCapability)) throw new ServiceError("Invalid transfer direction.", 400);
    const request = JSON.stringify({ id, member: v.member, capability: v.capability });
    return this.transaction(db => {
      if (this.isLegacy(db, lease)) return this.createLegacy(db, lease, token, id, request, route);
      const l = this.authenticate(db, lease, token), old = this.row(db, id);
      if (route?.session === "transfer") throw capabilityUnsupported();
      if (old) {
        if (old.lease !== lease || old.ledger !== "linux") throw new ServiceError("Unknown session.", 404);
        if (old.request !== request) throw new ServiceError("Session identity belongs to another request.", 409);
        return { created: false, session: this.view(old) };
      }
      const now = this.store.clock();
      if (!["provisioning", "ready"].includes(l.state) || now >= l.expires) throw new ServiceError("Lease has ended.", 410);
      if (v.member !== "primary") throw new ServiceError("Unknown environment member.", 404);
      if (!(JSON.parse(l.capabilities) as string[]).includes(CAPABILITIES[v.capability as SessionCapability])) throw new ServiceError("Requested session capability is unsupported.", 409, { code: "capability_unsupported" });
      requireDomainAdmission(db, l.domain);
      const a = this.assignment(db, lease);
      if (!this.eligible(db, l, a, v.capability as SessionCapability)) throw new ServiceError("Environment member is not ready for access.", 409, { code: "member_not_ready" });
      db.prepare("INSERT INTO control_access_sessions VALUES (?,?,?,?,?,?,?,?,?,?,?,'pending',?,?,?,0,0,'linux')")
        .run(id, lease, l.member, a!.id, a!.runner, a!.controller, a!.generation, a!.incarnation, request, randomUUID(), l.credential!, now, now + 30, l.expires);
      return { created: true, session: this.view(this.row(db, id)!) };
    });
  }
  requireLeaseKey(id: string, token: string): void {
    this.store.transaction(db => { this.authenticate(db, id, token); });
  }
  private checkTarget(db: DatabaseSync, row: SessionRow, route?: TargetRoute): void {
    if (route?.target.kind !== "lease") return;
    const session = this.view(row);
    if (session.member !== route.target.member || !matchesSession(route.session, session.capability))
      throw new ServiceError("Unknown session.", 404);
    if (route.session === "transfer" && row.ledger === "legacy" &&
        db.prepare("SELECT json_extract(template,'$.os') AS os FROM machines WHERE id=?").get(row.machine)?.os === "android")
      throw capabilityUnsupported();
  }
  inspect(leaseId: string, sessionId: string, token: string, close = false, route?: TargetRoute): SessionView {
    return this.transaction(db => {
      if (this.isLegacy(db, identifier(leaseId))) legacySessionLease(db, identifier(leaseId), token);
      else this.authenticate(db, leaseId, token);
      const row = this.row(db, identifier(sessionId));
      if (!row || row.lease !== identifier(leaseId)) throw new ServiceError("Unknown session.", 404);
      this.checkTarget(db, row, route);
      if (close && LIVE.includes(row.state)) { db.prepare("UPDATE control_access_sessions SET state='closed' WHERE id=?").run(row.id); row.state = "closed"; }
      return this.view(row);
    });
  }
  sessionCommand(command: SessionCommand | VideoSessionCommand | DisplaySessionCommand | LiveViewCommand | TunnelCommand): unknown {
    if (command.type !== 'sessions.attach' && command.type !== 'sessions.authorized' && command.type !== 'sessions.disconnect') throw new ServiceError('Video, display, live-view and tunnel sessions require their separate brokers.', 400);
    const id = identifier(command.sessionId), generation = identifier(command.generation);
    return this.transaction(db => {
      const row = this.row(db, id);
      if (command.type === "sessions.disconnect") {
        db.prepare("UPDATE control_access_sessions SET state='disconnected' WHERE id=? AND generation=? AND state IN ('pending','attaching','ready')").run(id, generation);
        return { disconnected: true };
      }
      if (command.type === "sessions.authorized") return { authorized: !!row && row.generation === generation && (command.ready ? row.state === "ready" : LIVE.includes(row.state)) };
      const owner = identifier(command.ownerId);
      if (command.side === "consumer") {
        if (this.isLegacy(db, owner)) legacySessionLease(db, owner, command.token);
        else this.authenticate(db, owner, command.token);
      }
      else if (command.side === "host") {
        if (row?.ledger === "legacy") {
          const host = db.prepare("SELECT credential FROM hosts WHERE id=?").get(owner);
          let supplied: string; try { secret(command.token); supplied = legacyDigest(command.token); } catch { throw new ServiceError("Host credential rejected.", 401); }
          if (command.binding || !host || !matches(String(host.credential), supplied)) throw new ServiceError("Host credential rejected.", 401);
        } else {
          if (!command.binding || command.binding.runnerId !== owner) throw new ServiceError("Runner binding is required.", 401);
          this.runners.verify(db, command.token, command.binding);
        }
      } else throw new ServiceError("Invalid session peer.", 400);
      if (!row || row[command.side === "host" ? "host" : "lease"] !== owner) throw new ServiceError("Unknown session.", 404);
      this.checkTarget(db, row, command.targetRoute);
      if (row.generation !== generation) throw new ServiceError("Session generation changed.", 409);
      if (command.side === "host" && row.ledger === "linux" && (command.binding!.controllerId !== row.controller || command.binding!.generation !== row.runner_generation || command.binding!.incarnationId !== row.incarnation)) throw new ServiceError("Session assignment binding differs.", 403);
      if (!LIVE.includes(row.state)) throw new ServiceError("Session has ended. Negotiate a new session identity.", 410);
      const column = command.side === "host" ? "host_attached" : "consumer_attached", other = command.side === "host" ? row.consumer_attached : row.host_attached;
      if (row[column]) throw new ServiceError("This session peer is already attached.", 409);
      db.prepare(`UPDATE control_access_sessions SET ${column}=1,state=? WHERE id=?`).run(other ? "ready" : "attaching", id);
      return this.view(this.row(db, id)!);
    });
  }
  /** Runner polling is bounded and authenticated to the exact current assignment binding. */
  assigned(token: string, binding: unknown): unknown {
    return this.transaction(db => {
      const b = this.runners.verify(db, token, binding);
      return { accessSessions: (db.prepare("SELECT * FROM control_access_sessions WHERE host=? AND controller=? AND runner_generation=? AND incarnation=? AND host_attached=0 AND state IN ('pending','attaching') ORDER BY created,id LIMIT 100")
        .all(b.runnerId, b.controllerId, b.generation, b.incarnationId) as unknown as SessionRow[]).map(row => ({ ...this.view(row), machineId: row.machine, assignmentId: row.assignment, controllerNow: this.store.clock() })) };
    });
  }
  handle(req: ControlRequest): ControlResponse | undefined {
    const p = req.parts;
    if (p[0] !== "v1") return undefined;
    if (p.length === 4 && p[1] === "runners" && p[2] === "sessions" && p[3] === "assignments" && req.method === "POST") {
      const v = exact(req.body, ["binding"]); return { body: this.assigned(req.token, v.binding) };
    }
    if (p[1] !== "leases" || p[3] !== "sessions" || !p[2]) return undefined;
    // These routes use the stronger lease-key role; an account principal or admin is insufficient.
    if (p.length === 4 && req.method === "POST") { const result = this.create(p[2], req.token, req.body, req.targetRoute); return { status: result.created ? 201 : 200, body: result.session }; }
    if (p.length === 5 && p[4] && req.method === "GET") return { body: this.inspect(p[2], p[4], req.token, false, req.targetRoute) };
    if (p.length === 6 && p[4] && p[5] === "close" && req.method === "POST") { exact(req.body, []); return { body: this.inspect(p[2], p[4], req.token, true, req.targetRoute) }; }
    return undefined;
  }
}
export function createModule(store: SqliteStore, options: ControlOptions): SessionModule { return new AccessSessions(store, options); }

export interface SessionCommandClient { request(command: SessionCommand | VideoSessionCommand | DisplaySessionCommand | LiveViewCommand | TunnelCommand): Promise<unknown> }
/** Session families with their own controller modules; ordinary lease sessions use none. */
export type SessionFamily = 'video' | 'display' | 'terminal' | 'live' | 'tunnel';
/** Route segment and command prefix of each family, and who may attach its consumer side. */
const FAMILIES = { video: { segment: 'video-sessions', owners: 'hosts|machines|leases' }, display: { segment: 'display-sessions', owners: 'hosts|machines' }, terminal: { segment: 'terminal-sessions', owners: 'hosts|machines' }, live: { segment: 'live-views', owners: 'hosts|machines|leases' }, tunnel: { segment: 'tunnels', owners: 'hosts|leases' } } as const;
interface Pair {
  view: { id: string; generation: string; capability: RelayCapability; direction?: string; captureId?: string }; peers: Partial<Record<SessionSide, SocketPeer>>; started: Promise<void>; start(): void; closed: boolean;
  /** Video: the host's finish was relayed, so the consumer may acknowledge it. */
  finished?: boolean;
  ready?: boolean;
  recoveryReported?: boolean;
  /** Tunnel pairs only. */
  gate?: TunnelGate;
}
/** Authority and relay budget of one tunnel pair. A tunnel moves far more messages than any other
 * session family, and a controller round trip for each one would let a single lease starve the
 * control worker that HTTP requests, host heartbeats and every other session share. A tunnel's
 * authority is therefore checked on an interval and not per message. Nothing is relayed unless a
 * check succeeded within the last TUNNEL_AUTHORITY_MS, and between two checks each direction
 * relays at most a fixed budget of bytes, messages and stream opens. So once the controller's
 * state says a tunnel's authority ended, at most that interval and that budget can still pass.
 * Every other family keeps its per-message check. */
interface TunnelGate { checked: number; checking?: Promise<boolean> | undefined; ready: boolean; used: Record<SessionSide, { bytes: number; messages: number; opens: number }> }
const unusedBudget = (): TunnelGate["used"] => ({ host: { bytes: 0, messages: 0, opens: 0 }, consumer: { bytes: 0, messages: 0, opens: 0 } });
const pause = (ms: number): Promise<void> => new Promise(resolve => { setTimeout(resolve, Math.max(1, ms)); });

/** HTTP boundary checks are repeated here before durable attachment, including on direct callers. */
type AttachCommand = Extract<SessionCommand | VideoSessionCommand | DisplaySessionCommand | LiveViewCommand | TunnelCommand, { type: 'sessions.attach' | 'video-sessions.attach' | 'display-sessions.attach' | 'terminal-sessions.attach' | 'live-views.attach' | 'tunnels.attach' }>;
function upgradeRequest(req: IncomingMessage, family?: SessionFamily): { key: string; token: string; command: AttachCommand } {
  const path = req.url ?? "", p = path.split("/");
  // Video and live-view consumers also attach through their lease; display relays remain owner-only; tunnels are lease-only.
  const route = family ? new RegExp(`^/v1/(${FAMILIES[family].owners})/[0-9a-f-]+/${FAMILIES[family].segment}/[0-9a-f-]+/[0-9a-f-]+$`) : /^\/v1\/(hosts|leases)\/[0-9a-f-]+\/sessions\/[0-9a-f-]+\/[0-9a-f-]+$/;
  if (req.method !== "GET" || !route.test(path)) throw new ServiceError("Invalid session attachment path.", 400);
  const counts = new Map<string, number>();
  for (let i = 0; i < req.rawHeaders.length; i += 2) { const k = req.rawHeaders[i]!.toLowerCase(); counts.set(k, (counts.get(k) ?? 0) + 1); }
  if ([...counts.values()].some(count => count !== 1) || req.headers.origin !== undefined || req.headers.cookie !== undefined) throw new ServiceError("Session upgrade headers rejected.", 403);
  const h = req.headers;
  if (typeof h.host !== "string" || !h.host || h.upgrade?.toLowerCase() !== "websocket" || !h.connection?.toLowerCase().split(/\s*,\s*/).includes("upgrade") || h["sec-websocket-version"] !== "13" ||
    typeof h["sec-websocket-protocol"] !== "string" || !h["sec-websocket-protocol"].split(/\s*,\s*/).includes(SESSION_PROTOCOL) || h["sec-websocket-extensions"] !== undefined ||
    h["transfer-encoding"] !== undefined || (h["content-length"] !== undefined && h["content-length"] !== "0")) throw new ServiceError("Invalid session WebSocket upgrade.", 400);
  const key = h["sec-websocket-key"], authorization = h.authorization;
  if (typeof key !== "string" || !/^[A-Za-z0-9+/]{22}==$/.test(key) || Buffer.from(key, "base64").toString("base64") !== key || !authorization?.startsWith("Bearer ")) throw new ServiceError("Invalid session WebSocket credentials or key.", 400);
  const side: SessionSide = p[2] === "hosts" ? "host" : "consumer";
  const command: AttachCommand = { type: family ? `${FAMILIES[family].segment}.attach` : 'sessions.attach', sessionId: identifier(p[5]), generation: identifier(p[6]), side, ownerId: identifier(p[3]), token: authorization.slice(7) };
  const targetRoute = upgradeTargets.get(req);
  if (targetRoute && command.type !== "terminal-sessions.attach" && command.type !== "display-sessions.attach") command.targetRoute = targetRoute;
  const controller = h["x-canaveral-controller-id"], generation = h["x-canaveral-runner-generation"], incarnation = h["x-canaveral-incarnation-id"];
  if (side === "host" && [controller, generation, incarnation].some(x => x !== undefined)) {
    if (command.type !== 'sessions.attach') throw new ServiceError('Owner session host binding headers are unsupported.', 400);
    if (typeof controller !== "string" || typeof generation !== "string" || !/^[1-9][0-9]*$/.test(generation) || !Number.isSafeInteger(Number(generation)) || typeof incarnation !== "string") throw new ServiceError("Invalid runner session binding.", 400);
    command.binding = { controllerId: identifier(controller), runnerId: command.ownerId, generation: Number(generation), incarnationId: identifier(incarnation) };
  }
  return { key, token: command.token, command };
}
/** Concurrent monitor checks, and consecutive transient failures (at 250 ms) before a pair ends. */
const MONITOR_CONCURRENCY = 8, MONITOR_TRANSIENT_LIMIT = 40;
export function createSessionUpgradeHandler(client: SessionCommandClient, options: { video?: boolean; display?: boolean; live?: boolean; tunnel?: boolean; terminal?: boolean; heartbeat?: SessionHeartbeat; releaseEpoch?: number | null } = {}): { handle(req: IncomingMessage, socket: Duplex, head: Buffer): Promise<void>; captureDispatchGuard(id: string, generation: string): () => boolean; close(): void } {
  if ([options.video, options.display, options.live, options.tunnel, options.terminal].filter(Boolean).length > 1) throw new ServiceError("Choose one session family.", 400);
  const family: SessionFamily | undefined = options.video ? 'video' : options.display ? 'display' : options.terminal ? 'terminal' : options.live ? 'live' : options.tunnel ? 'tunnel' : undefined;
  const capability = family === 'terminal' ? 'pty' : family;
  const prefix = family ? FAMILIES[family].segment : 'sessions' as const;
  const pairs = new Map<string, Pair>(), heartbeat = heartbeatOption(options.heartbeat); let stopped = false, monitoring = false;
  const disconnect = (pair: Pair): void => {
    if (pair.closed) return;
    pair.closed = true; pair.start();
    for (const p of Object.values(pair.peers)) p.close();
    pairs.delete(pair.view.id + ":" + pair.view.generation);
    void client.request({ type: `${prefix}.disconnect`, sessionId: pair.view.id, generation: pair.view.generation }).catch(() => {});
  };
  const authorized = async (pair: Pair, ready = false, finish = false): Promise<boolean> => {
    const result = await client.request({ type: `${prefix}.authorized`, sessionId: pair.view.id, generation: pair.view.generation, ready, ...(finish ? { finish: true } : {}) }) as { authorized?: boolean };
    return result?.authorized === true;
  };
  const reportRecovery = async (pair: Pair, error: unknown): Promise<void> => {
    if (pair.recoveryReported || !(error instanceof ServiceError) || error.code !== 'capture_journal_uncertain') return;
    pair.recoveryReported = true;
    await pair.peers.consumer?.send(Buffer.from(JSON.stringify({
      type: 'error', code: error.code, message: captureJournalRefusal().message, outcome: 'unknown',
    }))).catch(() => {});
  };
  // The monitor shares the controller client's pending-request budget with HTTP traffic.
  // It runs a bounded number of checks at once, and a busy or briefly unavailable
  // controller is not lost access: only a definite refusal, or about 10 s of consecutive
  // transient failures, ends a pair.
  const failures = new WeakMap<Pair, number>();
  const transient = (error: unknown) => !(error instanceof ServiceError) || error.status === 429 || error.status >= 500;
  /** One authority check per tunnel pair at a time, shared by the monitor and both relay
   * directions. A success starts a new interval and a new relay budget. */
  const terminalAuthority = async (pair: Pair): Promise<boolean> => {
    for (let delay = 50; !pair.closed; delay *= 2) {
      try { return await authorized(pair, true); }
      catch (error) {
        if (!transient(error) || delay > 800) throw error;
        await pause(delay);
      }
    }
    return false;
  };
  const attempt = (pair: Pair): Promise<boolean> => {
    const gate = pair.gate!;
    if (!gate.checking) {
      const run = authorized(pair, gate.ready).then(ok => { if (ok) { gate.checked = performance.now(); gate.used = unusedBudget(); } return ok; });
      gate.checking = run;
      void run.catch(() => {}).finally(() => { if (gate.checking === run) gate.checking = undefined; });
    }
    return gate.checking;
  };
  /** Admits one tunnel message to the relay, or waits. A used-up budget and a busy or briefly
   * unavailable controller are both backpressure: this direction stops reading its peer until
   * the next successful check. Only a definite refusal, or about 10 s without an answer, throws
   * and thereby ends the pair. */
  const admit = async (pair: Pair, side: SessionSide, bytes: number, open: boolean): Promise<void> => {
    const gate = pair.gate!;
    for (let failed = 0; ; ) {
      if (pair.closed) throw new ServiceError("Session peer ended.", 410);
      const age = performance.now() - gate.checked;
      if (age >= TUNNEL_AUTHORITY_MS) {
        let allowed: boolean;
        try { allowed = await attempt(pair); }
        catch (error) {
          if (!transient(error) || ++failed >= MONITOR_TRANSIENT_LIMIT) throw error;
          await pause(TUNNEL_AUTHORITY_MS); continue;
        }
        if (!allowed) throw new ServiceError("Session authorization ended.", 410);
        failed = 0; continue;
      }
      const used = gate.used[side];
      if (used.bytes + bytes <= TUNNEL_RELAY_BYTES && used.messages < TUNNEL_RELAY_MESSAGES && (!open || used.opens < TUNNEL_RELAY_OPENS)) {
        used.bytes += bytes; used.messages++; if (open) used.opens++;
        return;
      }
      await pause(TUNNEL_AUTHORITY_MS - age);
    }
  };
  const timer = setInterval(() => {
    if (monitoring) return; monitoring = true;
    const queue = [...pairs.values()];
    const work = async () => {
      for (let pair = queue.shift(); pair; pair = queue.shift()) {
        // A tunnel pair checked moments ago, by this monitor or by its own relay, is not asked again:
        // at most about five checks a second per tunnel, however much it carries.
        try { if (pair.gate ? performance.now() - pair.gate.checked < TUNNEL_AUTHORITY_MS - 50 || await attempt(pair) : await authorized(pair)) failures.delete(pair); else disconnect(pair); }
        catch (error) {
          const count = (failures.get(pair) ?? 0) + 1;
          if (!transient(error) || count >= MONITOR_TRANSIENT_LIMIT) { await reportRecovery(pair, error); disconnect(pair); } else failures.set(pair, count);
        }
      }
    };
    void Promise.all(Array.from({ length: MONITOR_CONCURRENCY }, work)).finally(() => { monitoring = false; });
  }, 250); timer.unref();
  const open = (pair: Pair) => pair.ready && !pair.closed && Object.values(pair.peers).every(p =>
    !p.socket.destroyed && !p.socket.readableEnded && !p.socket.writableEnded);
  return {
    captureDispatchGuard(id, generation) {
      const eligible = family === 'video' ? [pairs.get(id + ':' + generation)] :
        family === 'live' ? [...pairs.values()].filter(pair => pair.view.captureId === id) : [];
      const snapshot = eligible.filter((pair): pair is Pair => pair !== undefined && open(pair) === true);
      return () => snapshot.some(open);
    },
    close(): void { stopped = true; clearInterval(timer); for (const pair of [...pairs.values()]) disconnect(pair); },
    async handle(req, socket, head): Promise<void> {
      let pair: Pair | undefined, peer: SocketPeer | undefined, claimed: AttachCommand | undefined, upgraded = false;
      socket.on("error", () => {});
      try {
        if (stopped) throw new ServiceError("Session service is shutting down.", 503);
        const { key, command } = upgradeRequest(req, family);
        if (head.length > MAX_BINARY_BYTES + 14) throw new ServiceError("Session upgrade input exceeds its budget.", 400);
        socket.pause();
        const view = await client.request(command) as Pair['view']; claimed = command;
        if (family ? view.capability !== capability : view.capability === 'video' || view.capability === 'live') throw new ServiceError('Session capability differs from its broker.', 409);
        if (stopped || socket.destroyed) throw new ServiceError("Session disconnected during admission.", 410);
        const identity = view.id + ":" + view.generation;
        pair = pairs.get(identity);
        if (!pair) {
          let start!: () => void;
          const started = new Promise<void>(resolve => { start = resolve; });
          pair = { view, peers: {}, started, start, closed: false, ...(family === 'tunnel' ? { gate: { checked: 0, ready: false, used: unusedBudget() } } : {}) }; pairs.set(identity, pair);
        }
        if (pair.closed || pair.peers[command.side]) throw new ServiceError("Session peer cannot be replaced.", 409);
        peer = new SocketPeer(socket, true, heartbeat, family === 'terminal' ? 5_000 : undefined); pair.peers[command.side] = peer;
        const currentPair = pair;
        socket.once("close", () => disconnect(currentPair));
        const accept = createHash("sha1").update(key + "258EAFA5-E914-47DA-95CA-C5AB0DC85B11").digest("base64");
        const headers = !upgradeTargets.has(req) && aliasHeaders(req.url!, "UPGRADE", {}, view, options.releaseEpoch);
        const alias = headers ? `Deprecation: ${headers.Deprecation}\r\nLink: ${headers.Link}\r\n` : "";
        await peer.write(Buffer.from("HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: " + accept + "\r\nSec-WebSocket-Protocol: " + SESSION_PROTOCOL + "\r\n" + alias + "\r\n"));
        upgraded = true;
        if (head.length) socket.unshift(head);
        // Each handle may reach this while the other handshake is in flight. The second stored
        // peer owns startup; socket writes complete before ready is emitted.
        (peer as SocketPeer & { accepted?: boolean }).accepted = true;
        if (Object.values(pair.peers).length === 2 && Object.values(pair.peers).every(p => (p as SocketPeer & { accepted?: boolean }).accepted)) {
          if (!await (family === 'terminal' ? terminalAuthority(pair) : authorized(pair, true)) || pair.closed || Object.values(pair.peers).some(p => p.socket.destroyed || p.socket.readableEnded)) throw new ServiceError("Session authorization ended.", 410);
          if (pair.gate) { pair.gate.ready = true; pair.gate.checked = performance.now(); pair.gate.used = unusedBudget(); }
          pair.ready = true;
          const ready = Buffer.from(JSON.stringify({ type: "ready", sessionId: view.id, generation: view.generation, capability: view.capability }));
          await Promise.all(Object.values(pair.peers).map(p => p.send(ready))); pair.start();
        }
        await pair.started;
        while (!pair.closed) {
          const message = await peer.message(); if (!message || pair.closed) break;
          const relayed = validateRelayMessage(view.capability, command.side, message.data, message.binary);
          // The video consumer may only acknowledge a relayed finish. An early message would sit
          // unread in the capturing runner and is never a valid completion proof.
          if (view.capability === "video" && command.side === "consumer" && !pair.finished) throw new ServiceError("Video acknowledgement preceded completion.", 409);
          if (view.capability === "live" && command.side === "consumer") {
            // A live viewer's only message renews its bounded view. The broker answers with the
            // resulting deadline; the capturing host is never sent viewer input.
            const reply = await client.request({ type: 'live-views.renew', sessionId: view.id, generation: view.generation }) as { renewed?: boolean; authorizationDeadline?: string };
            await peer.send(Buffer.from(JSON.stringify({ type: "renewal", renewed: reply?.renewed === true, authorizationDeadline: String(reply?.authorizationDeadline) })));
            continue;
          }
          // Only the listening side of a tunnel opens streams: the runner for a reverse tunnel (the
          // device connected), the lease holder for a forward tunnel. The other side never initiates.
          if (view.capability === "tunnel" && !(relayed instanceof Uint8Array) && relayed.type === "open" && (view.direction === "reverse") !== (command.side === "host")) throw new ServiceError("Tunnel streams open only from the listening side.", 409);
          const finishing = view.capability === "video" && command.side === "host" && !(relayed instanceof Uint8Array) && relayed.type === "finish";
          if (pair.gate) await admit(pair, command.side, message.data.byteLength, !(relayed instanceof Uint8Array) && relayed.type === "open");
          else if (!await (family === 'terminal' ? terminalAuthority(pair) : authorized(pair, true, finishing))) throw new ServiceError("Session authorization ended.", 410);
          if (pair.closed) throw new ServiceError("Session authorization ended.", 410);
          const other = pair.peers[command.side === "host" ? "consumer" : "host"];
          if (!other) throw new ServiceError("Session peer ended.", 410);
          // Set before relaying, so an acknowledgement can never race the flag.
          if (finishing) pair.finished = true;
          await other.send(message.data, message.binary ? 2 : 1);
        }
      } catch (error) {
        if (!upgraded && !socket.destroyed) {
          const status = error instanceof ServiceError ? error.status : 503;
          // No backend error, endpoint, token or payload is copied into the response.
          const recovery = error instanceof ServiceError && error.code === 'capture_journal_uncertain' ? 'X-Canaveral-Error: capture_journal_uncertain\r\n' : '';
          socket.end(`HTTP/1.1 ${status} Session Rejected\r\n${recovery}Connection: close\r\nContent-Length: 0\r\n\r\n`);
        } else if (pair) await reportRecovery(pair, error);
      } finally {
        if (pair) disconnect(pair);
        else {
          if (upgraded) peer?.close();
          if (claimed) void client.request({ type: `${prefix}.disconnect`, sessionId: claimed.sessionId, generation: claimed.generation }).catch(() => {});
        }
      }
    },
  };
}
