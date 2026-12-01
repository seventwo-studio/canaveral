import { domainAdmissionClosed, hostAdmissionClosed } from "./maintenance.ts";
import { pressureAdmission } from "./pressure.ts";
import { createHash, randomBytes, timingSafeEqual } from "node:crypto";
import type { DatabaseSync } from "node:sqlite";
import { Requests } from "../requests.ts";
import { ConsumerIdentities } from "../consumers.ts";
import { RunnerEnrollment } from "../enrollment.ts";
import { LinuxLeases } from "../linux-leases.ts";
import type { Application, ApplicationSpec } from "../consumers.ts";
import { object, secret, ServiceError } from "../errors.ts";
import type { SqliteStore } from "../sqlite.ts";
import type { ControlModule, ControlOptions, ControlRequest, ControlResponse } from "./contracts.ts";
import { MachineStore, SHARED_HOST_ISOLATION, leaseImageReference, machineDigest, machineIdentifier, registerMachineHooks, validateMachineRequest, persistedOffer, validateTemplate } from "./machines.ts";
import { supportedStoredHostOffer } from "../protocol/templates.ts";
import { cleanupView, computeReserved, ensureLeaseCleanup, initializeLifecycle, isDeleted, leaseCleanup, refreshLeaseCleanup } from "./lifecycle.ts";
import { createModule as operationModule, initializeConsumerOperations, refreshConsumerOperations } from "./consumer-operations.ts";
import { applicationArtifactDisk, releaseLeaseArtifacts } from "./install-cleanup.ts";
import { applicationVideoUsage, settleLeaseVideoSessions } from "./video-cleanup.ts";
import { WarmPool, claimWarmDevice, memberSource, settleWarmDevices, warmAssignment, warmReport } from "./warm-pool.ts";
import { recordLeaseRefusal } from "../observability.ts";

export const ACTIVE = ["provisioning", "ready"];
export interface LegacyLeaseRow {
  id: string; consumer: string; request: string; state: string; revision: number;
  created: number; expires: number; provision_deadline: number; credential: string | null; cleanup: string;
}
export type LegacyMachineRow = Record<string, unknown>;
export type Capability = "command" | "pty" | "files" | "screenshot" | "displayStream" | "input" | "hierarchy";
const resourceKeys = ["cpu", "memoryMiB", "diskGiB"] as const;
export function legacyTable(db: DatabaseSync, name: string): boolean {
  return !!db.prepare("SELECT 1 FROM sqlite_master WHERE type='table' AND name=?").get(name);
}
export function utc(seconds: number): string {
  const micros = Math.round(seconds * 1_000_000), whole = Math.floor(micros / 1_000_000), fraction = micros - whole * 1_000_000;
  return new Date(whole * 1000).toISOString().replace(".000Z", fraction ? `.${String(fraction).padStart(6, "0")}Z` : "Z");
}
export function sameJson(a: unknown, b: unknown): boolean { return machineDigest(a) === machineDigest(b); }
function positive(value: unknown, label: string, max: number): number {
  if (typeof value !== "number" || !Number.isSafeInteger(value) || value < 1 || value > max) throw new ServiceError(`Invalid ${label}.`, 400);
  return value;
}
function equals(a: string, b: string): boolean {
  return a.length === b.length && timingSafeEqual(Buffer.from(a), Buffer.from(b));
}
export function capabilities(image: Record<string, unknown>): Record<Capability, boolean> {
  const mobile = image.os === "android" || image.os === "ios", guest = Boolean(image.guestAccess);
  const shell = image.os === "android" || guest, display = (mobile || guest) && image.mode !== "headless";
  return { command: shell, pty: shell, files: mobile || guest, screenshot: display, displayStream: display, input: display, hierarchy: display };
}
/** Exact installed definition and explicit runtime selector; no host-wide inheritance. An iOS
 * selector matches only with its explicit shared-host isolation declaration. */
export function leaseEligible(offer: Record<string, unknown>, image: Record<string, unknown>): boolean {
  if (offer.leaseProtocol !== 1 || !Array.isArray(offer.templates) || !offer.templates.some(item => sameJson(item, image)) || !Array.isArray(offer.leaseImages)) return false;
  try {
    const reference = leaseImageReference(offer, image);
    return offer.leaseImages.some(item => sameJson(item, reference));
  } catch { return false; }
}
/** The isolation class a lease of this template runs in, when it is weaker than its runtime's
 * own contract. Today that is only `shared-host`: an iOS simulator lease is never isolated from
 * the Mac host that runs it. Shown in the catalogue and on every lease and member view. */
export function leaseIsolation(image: Record<string, unknown>): typeof SHARED_HOST_ISOLATION | undefined {
  return image.os === "ios" ? SHARED_HOST_ISOLATION : undefined;
}
function availableTemplate(value: unknown): Record<string, unknown> | undefined {
  try {
    const image = object(JSON.parse(String(value)));
    validateTemplate(image);
    return image;
  }
  catch (error) { if (error instanceof ServiceError || error instanceof SyntaxError) return undefined; throw error; }
}
function template(row: LegacyMachineRow): Record<string, unknown> { return object(typeof row.template === "string" ? JSON.parse(row.template) : row.template); }
/** Inventory is not readiness: guests and leased devices need the runner's positive access check. */
function observedReady(db: DatabaseSync, row: LegacyMachineRow, now: number): boolean {
  const image = template(row), required = (image.preparationDriver ?? "none") !== "none", checked = Boolean(image.guestAccess) || image.os === "android" || image.os === "ios";
  return now - Number(row.seen) < 30 && row.observed === "running" && (!required || Boolean(row.prepared_at)) &&
    (!checked || Boolean(row.access_ready)) && !isDeleted(db, String(row.id)) &&
    !db.prepare("SELECT 1 FROM machine_deletions WHERE machine=?").get(String(row.id)) && !leaseCleanup(db, String(row.id));
}
/** SQL input: m.*, h.seen, h.enabled, h.offer AS host_offer. */
export function legacyMachineReady(db: DatabaseSync, row: LegacyMachineRow, now: number): boolean {
  const offer = supportedStoredHostOffer(row.host_offer ?? row.offer);
  return Boolean(row.enabled) && row.desired === "running" && observedReady(db, row, now) &&
    !!offer && leaseEligible(offer, template(row));
}
export function initializeLeases(db: DatabaseSync): void {
  db.exec(`CREATE TABLE IF NOT EXISTS leases (id TEXT PRIMARY KEY,consumer TEXT NOT NULL,request TEXT NOT NULL,state TEXT NOT NULL,revision INTEGER NOT NULL,created REAL NOT NULL,expires REAL NOT NULL,provision_deadline REAL NOT NULL,credential TEXT,cleanup TEXT NOT NULL);
    CREATE TABLE IF NOT EXISTS lease_members (lease TEXT NOT NULL,name TEXT NOT NULL,machine TEXT NOT NULL UNIQUE,PRIMARY KEY(lease,name));
    CREATE TABLE IF NOT EXISTS lease_mutations (consumer TEXT NOT NULL,lease TEXT NOT NULL,action TEXT NOT NULL,id TEXT NOT NULL,request TEXT NOT NULL,result TEXT NOT NULL,PRIMARY KEY(consumer,lease,action,id));
    CREATE INDEX IF NOT EXISTS leases_consumer ON leases(consumer,state);`);
  initializeLifecycle(db);
  initializeConsumerOperations(db);
}
function leaseRow(db: DatabaseSync, id: string): LegacyLeaseRow | undefined {
  return db.prepare("SELECT * FROM leases WHERE id=?").get(id) as unknown as LegacyLeaseRow | undefined;
}
function credentialDigest(token: string): string {
  try { return machineDigest(secret(token)); } catch { throw new ServiceError("Lease credential rejected.", 401); }
}
/** Inspection/mutation accepts the owning application or current scoped lease key, even after termination. */
export function legacyLeaseAccess(db: DatabaseSync, leaseId: string, token: string, consumerOnly = false): LegacyLeaseRow {
  const id = machineIdentifier(leaseId), hash = credentialDigest(token), row = leaseRow(db, id);
  const consumer = db.prepare("SELECT id FROM consumers WHERE credential=? AND revoked=0").get(hash);
  if (consumer) {
    if (!row || row.consumer !== consumer.id) throw new ServiceError("Unknown lease.", 404);
    return row;
  }
  if (!consumerOnly && row?.credential && equals(row.credential, hash) && db.prepare("SELECT 1 FROM consumers WHERE id=? AND revoked=0").get(row.consumer)) return row;
  throw new ServiceError("Lease credential rejected.", 401);
}
/** Sessions/guest effects never accept application, operator, runner or another namespace's key. */
export function legacySessionLease(db: DatabaseSync, leaseId: string, token: string): LegacyLeaseRow {
  const row = leaseRow(db, machineIdentifier(leaseId)), hash = credentialDigest(token);
  if (!row?.credential || !equals(row.credential, hash) || !db.prepare("SELECT 1 FROM consumers WHERE id=? AND revoked=0").get(row.consumer)) throw new ServiceError("Lease credential rejected.", 401);
  return row;
}
export function endLegacyLease(db: DatabaseSync, row: LegacyLeaseRow, state: "expired" | "released" | "failed", now: number): void {
  if (!ACTIVE.includes(row.state)) return;
  db.prepare("UPDATE leases SET state=?,revision=revision+1,cleanup='pending' WHERE id=?").run(state, row.id);
  refreshConsumerOperations(db, now, row.id);
  for (const member of db.prepare("SELECT machine FROM lease_members WHERE lease=?").all(row.id)) {
    db.prepare("UPDATE machines SET desired='stopped' WHERE id=?").run(member.machine!);
    db.prepare("UPDATE device_operations SET state='failed',result=?,updated=? WHERE machine=? AND state='queued'")
      .run(JSON.stringify({ detail: "Lease ended before operation completion; any in-flight effects require inspection." }), now, member.machine!);
  }
  ensureLeaseCleanup(db, row.id, now);
}
/** Safe as an outer transaction hook, including during other module constructors. */
export function refreshLegacyLeases(db: DatabaseSync, now: number): void {
  if (!["leases", "lease_members", "consumers", "machines", "hosts", "lease_cleanup_members", "consumer_operations", "device_operations"].every(name => legacyTable(db, name))) return;
  for (const row of db.prepare("SELECT * FROM leases WHERE state IN ('provisioning','ready')").all() as unknown as LegacyLeaseRow[]) {
    // Foreign/opaque experimental fixtures are not valid generic lease identities.
    try { if (machineIdentifier(row.id) !== row.id) continue; } catch { continue; }
    const consumer = db.prepare("SELECT revoked FROM consumers WHERE id=?").get(row.consumer);
    if (!consumer || consumer.revoked) { endLegacyLease(db, row, "released", now); continue; }
    if (now >= row.expires) { endLegacyLease(db, row, "expired", now); continue; }
    const members = db.prepare("SELECT m.*,h.seen,h.offer AS host_offer FROM machines m JOIN lease_members lm ON lm.machine=m.id JOIN hosts h ON h.id=m.host WHERE lm.lease=?").all(row.id);
    if (members.some(m => !supportedStoredHostOffer(m.host_offer) || m.observed === "error" || m.preparation_state === "failed") || (row.state === "provisioning" && now >= row.provision_deadline)) { endLegacyLease(db, row, "failed", now); continue; }
    if (row.state === "provisioning" && members.length && members.every(m => observedReady(db, m, now))) db.prepare("UPDATE leases SET state='ready',revision=revision+1 WHERE id=?").run(row.id);
  }
  refreshLeaseCleanup(db, now);
  refreshConsumerOperations(db, now);
  // Recordings and uploads of ended leases release only on their own or the lease's cleanup proof.
  settleLeaseVideoSessions(db);
  releaseLeaseArtifacts(db);
}
/** Add to the host assignment, retaining the independent lifecycle cleanup fields. */
export function legacyLeaseAssignment<T extends { id: string }>(db: DatabaseSync, machine: T, now: number): T & { lease?: Record<string, unknown> } {
  const row = db.prepare("SELECT l.* FROM leases l JOIN lease_members lm ON lm.lease=l.id WHERE lm.machine=?").get(machine.id) as unknown as LegacyLeaseRow | undefined;
  return row ? { ...machine, lease: { id: row.id, state: row.state, revision: row.revision, authorizationDeadline: row.expires, controllerNow: now, cleanup: row.cleanup } } : machine;
}
export function legacyLeaseView(db: DatabaseSync, row: LegacyLeaseRow, now: number) {
  const members = db.prepare("SELECT m.*,h.seen,h.offer AS host_offer,lm.name AS member_name FROM machines m JOIN lease_members lm ON lm.machine=m.id JOIN hosts h ON h.id=m.host WHERE lm.lease=? ORDER BY lm.name").all(row.id).map(m => {
    const cleanup = leaseCleanup(db, String(m.id)), source = memberSource(db, String(m.id)), isolation = leaseIsolation(template(m));
    const online = !!supportedStoredHostOffer(m.host_offer) && now - Number(m.seen) < 30;
    return { name: String(m.member_name), machineId: String(m.id), state: online ? String(m.observed) : "unknown",
      ready: online && ACTIVE.includes(row.state) && observedReady(db, m, now), capabilities: capabilities(template(m)), resources: object(JSON.parse(String(m.request))).resources,
      // Whether this device was taken from the warm pool or booted for the lease. Absent while a
      // claimed warm device is still being handed over. Nothing about the host is exposed.
      ...(source ? { source } : {}),
      ...(isolation ? { isolation } : {}), ...(cleanup ? { cleanup: cleanupView(cleanup) } : {}) };
  });
  const isolation = members.length === 1 ? members[0]!.isolation : undefined;
  // The caller's label from acquisition (default `lease-<uuid>`). Display only: nothing is selected or authorized by it.
  // Read tolerantly: a row whose stored request predates this shape still has to be inspected and released.
  const name = (JSON.parse(row.request) as { machine?: { name?: unknown } } | null)?.machine?.name;
  return { id: row.id, name: typeof name === "string" ? name : null, state: row.state, runtimeState: members.length === 1 ? members[0]!.state : "unknown", revision: row.revision,
    createdAt: utc(row.created), expiresAt: utc(row.expires), cleanup: { state: row.cleanup }, members,
    capabilities: members.length === 1 ? members[0]!.capabilities : {}, ...(isolation ? { isolation } : {}) };
}
/** Application quotas span both independently scheduled ledgers. Terminal reservations remain held. */
export function applicationLeaseUsage(db: DatabaseSync, applicationId: string): { active: number; resources: { cpu: number; memoryMiB: number; diskGiB: number } } {
  let active = 0;
  const resources = { cpu: 0, memoryMiB: 0, diskGiB: 0 };
  if (legacyTable(db, "leases")) active += Number(db.prepare("SELECT count(*) AS n FROM leases WHERE consumer=? AND state IN ('provisioning','ready')").get(applicationId)!.n);
  if (["leases", "lease_members", "machines"].every(name => legacyTable(db, name))) {
    for (const m of db.prepare("SELECT m.* FROM machines m JOIN lease_members lm ON lm.machine=m.id JOIN leases l ON l.id=lm.lease WHERE l.consumer=?").all(applicationId)) {
      if (isDeleted(db, String(m.id))) continue;
      const size = object(object(JSON.parse(String(m.request))).resources);
      resources.diskGiB += Number(size.diskGiB);
      if (computeReserved(db, { id: String(m.id), desired: String(m.desired), observed: String(m.observed) })) { resources.cpu += Number(size.cpu); resources.memoryMiB += Number(size.memoryMiB); }
    }
  }
  if (legacyTable(db, "linux_leases")) {
    for (const l of db.prepare("SELECT id,state,resources,reservation FROM linux_leases WHERE application=?").all(applicationId)) {
      if (ACTIVE.includes(String(l.state))) active++;
      const reservation = legacyTable(db, "resource_reservations") ? db.prepare("SELECT state,owner FROM resource_reservations WHERE id=?").get(l.reservation!) : undefined;
      // Only an exact released reservation proves reclamation; missing ownership fails closed.
      if (reservation?.state === "released" && reservation.owner === l.id) continue;
      const size = object(JSON.parse(String(l.resources)));
      for (const k of resourceKeys) resources[k] += Number(size[k]);
    }
  }
  // Lease recordings and uploads hold host capacity until their cleanup is proven; they count too.
  const video = applicationVideoUsage(db, applicationId);
  resources.cpu += video.cpu; resources.memoryMiB += video.memoryMiB;
  resources.diskGiB += applicationArtifactDisk(db, applicationId);
  return { active, resources };
}
/** Refuses an additional lease-held reservation that would exceed the application's resource limits. */
export function requireApplicationCapacity(db: DatabaseSync, applicationId: string, extra: Partial<Record<typeof resourceKeys[number], number>>): void {
  const spec = JSON.parse(String(db.prepare("SELECT specification FROM consumers WHERE id=?").get(applicationId)!.specification)) as ApplicationSpec;
  const used = applicationLeaseUsage(db, applicationId).resources;
  if (resourceKeys.some(k => used[k] + (extra[k] ?? 0) > spec.limits.resources[k])) throw new ServiceError("Application resource limit exceeded.", 429);
}
/** The lease-key view of one member: the current key of an active application, a ready lease and
 * a checked, ready member machine with the required capability. Lease-scoped recording and
 * uploads use it; administrative and application credentials never satisfy it. */
export function leaseScopedMember(db: DatabaseSync, leaseId: string, token: string, member: unknown, capability: Capability, now: number): { lease: LegacyLeaseRow; machine: LegacyMachineRow } {
  const lease = legacySessionLease(db, leaseId, token);
  if (typeof member !== "string" || !member.trim() || [...member].length > 100) throw new ServiceError("An explicit member is required.", 400);
  if (!ACTIVE.includes(lease.state)) throw new ServiceError("Lease has ended.", 410, { code: "lease_ended" });
  const machine = db.prepare("SELECT m.*,h.seen,h.enabled,h.offer AS host_offer FROM machines m JOIN hosts h ON h.id=m.host JOIN lease_members lm ON lm.machine=m.id WHERE lm.lease=? AND lm.name=?").get(lease.id, member);
  if (!machine) throw new ServiceError("Unknown environment member.", 404);
  if (!capabilities(template(machine))[capability]) throw new ServiceError("Requested operation capability is unsupported.", 409, { code: "capability_unsupported" });
  if (lease.state !== "ready" || now >= lease.expires || !legacyMachineReady(db, machine, now)) throw new ServiceError("Environment member is not ready for access.", 409, { code: "member_not_ready" });
  return { lease, machine };
}

/** One UUID-ordered page across both ledgers. Filtering happens before ordering and limiting. */
export function mergedLeasePage(db: DatabaseSync, applicationId: string, cursor: string, now: number, linuxView: (id: string) => unknown) {
  const sources: string[] = [], args: string[] = [];
  if (legacyTable(db, "leases")) { sources.push("SELECT id,'legacy' AS ledger FROM leases WHERE consumer=? AND id>?"); args.push(applicationId, cursor); }
  if (legacyTable(db, "linux_leases")) { sources.push("SELECT id,'linux' AS ledger FROM linux_leases WHERE application=? AND id>?"); args.push(applicationId, cursor); }
  if (!sources.length) return { leases: [], nextCursor: null };
  const rows = db.prepare(sources.join(" UNION ALL ") + " ORDER BY id LIMIT 101").all(...args);
  if (rows.some((row, index) => index && row.id === rows[index - 1]!.id)) throw new ServiceError("Lease identity is ambiguous across ledgers.", 409);
  return { leases: rows.slice(0, 100).map(row => row.ledger === "legacy" ? legacyLeaseView(db, leaseRow(db, String(row.id))!, now) : linuxView(String(row.id))),
    nextCursor: rows.length > 100 ? String(rows[99]!.id) : null };
}

/** Read-only: what a waiting model call would reserve and the runner domains whose current,
 * unrevoked approval serves its model, by the claim's own eligibility. Undefined when none does. */
function modelDemand(db: DatabaseSync, intent: Record<string, unknown>, current: (binding: Record<string, unknown>) => boolean): { need: { cpu: number; memoryMiB: number; diskGiB: number }; domains: string[] } | undefined {
  if (!legacyTable(db, "model_catalog") || !legacyTable(db, "model_runner_approvals")) return undefined;
  const entry = db.prepare("SELECT resources FROM model_catalog WHERE model=? AND digest=? AND adapter=?").get(String(intent.model), String(intent.digest), String(intent.adapter));
  if (!entry) return undefined;
  const domains = new Set<string>();
  for (const approval of db.prepare("SELECT * FROM model_runner_approvals WHERE revoked=0 ORDER BY domain,runner").all()) {
    const serves = (JSON.parse(String(approval.models)) as [string, string][]).some(([model, digest]) => model === intent.model && digest === intent.digest);
    if (serves && !domainAdmissionClosed(db, String(approval.domain)) && current({ controllerId: approval.controller, runnerId: approval.runner, generation: approval.generation, incarnationId: approval.incarnation })) domains.add(String(approval.domain));
  }
  return domains.size ? { need: JSON.parse(String(entry.resources)) as { cpu: number; memoryMiB: number; diskGiB: number }, domains: [...domains] } : undefined;
}
function memberId(leaseId: string): string {
  const bytes = createHash("sha1").update(Buffer.from(leaseId.replaceAll("-", ""), "hex")).update("primary").digest().subarray(0, 16);
  bytes[6] = (bytes[6]! & 0x0f) | 0x50; bytes[8] = (bytes[8]! & 0x3f) | 0x80;
  return machineIdentifier(bytes.toString("hex"));
}

const ACQUISITION_FIELDS = ["id", "name", "templateId", "templateRevision", "arch", "resources", "ttlSeconds", "requiredCapabilities"];
/** State-independent validation shared by direct acquisition and queued submission. */
function validateAcquisition(value: unknown) {
  const input = object(value);
  if (Object.keys(input).some(k => !ACQUISITION_FIELDS.includes(k))) throw new ServiceError("Invalid lease acquisition.", 400);
  const id = machineIdentifier(input.id);
  if (Object.hasOwn(input, "ttlSeconds")) positive(input.ttlSeconds, "lease TTL", 2 ** 31 - 1);
  if (input.arch !== "arm64" && input.arch !== "amd64") throw new ServiceError("Lease image architecture must be arm64 or amd64.", 400);
  const request = validateMachineRequest({ ...Object.fromEntries(Object.entries(input).filter(([k]) => !["ttlSeconds", "requiredCapabilities"].includes(k))), id: memberId(id), name: Object.hasOwn(input, "name") ? input.name : `lease-${id}` });
  if (!request.templateRevision || !request.arch) throw new ServiceError("Lease image revision and architecture must be explicit.", 400);
  const required = Object.hasOwn(input, "requiredCapabilities") ? input.requiredCapabilities : [], known = capabilities({ os: "linux", mode: "headless" });
  if (!Array.isArray(required) || required.some(k => typeof k !== "string" || !Object.hasOwn(known, k)) || new Set(required).size !== required.length) throw new ServiceError("Invalid required capabilities.", 400);
  return { input, id, request, required };
}
export class LegacyLeases implements ControlModule {
  readonly applications: ConsumerIdentities;
  readonly machines: MachineStore;
  readonly linux: LinuxLeases;
  readonly requests: Requests;
  readonly warm: WarmPool;
  private operations: ControlModule;
  constructor(readonly store: SqliteStore, readonly options: ControlOptions) {
    this.applications = new ConsumerIdentities(store);
    this.machines = new MachineStore(store, options);
    this.warm = new WarmPool(store, this.machines, {
      // The application's own limits, as admission applies them after placement.
      withinLimits: (db, applicationId, need) => {
        const row = db.prepare("SELECT specification,revoked FROM consumers WHERE id=?").get(applicationId);
        if (!row || row.revoked) return false;
        const limits = (JSON.parse(String(row.specification)) as ApplicationSpec).limits, usage = applicationLeaseUsage(db, applicationId);
        return usage.active < limits.activeLeases && resourceKeys.every(key => usage.resources[key] + need[key] <= limits.resources[key]);
      },
      runnerDemand: (db, request) => request.kind === "linux-lease" ? this.linux.demand(db, request.intent)
        : request.kind === "model-job" ? modelDemand(db, request.intent, binding => !!this.linux.runners?.current(db, binding)) : undefined,
    });
    this.linux = new LinuxLeases(store, this.applications, new RunnerEnrollment(store, options.controllerId));
    store.transaction(initializeLeases);
    store.addTransactionHook(refreshLegacyLeases);
    store.transaction(db => refreshLegacyLeases(db, store.clock()));
    // Request admission skips a whole intent group after a 429 or 503 refusal, so neither acquisition path may
    // decide those from the request UUID: UUID conflicts are 409 and capacity, quota and limits are UUID-free.
    this.requests = new Requests(store, this.applications, (kind, app, intent) => {
      if (kind === "lease") this.acquireForApplication(app, intent);
      else this.linux.acquireForApplication(app, intent);
    }, (db, row, token) => {
      if (row.kind === "lease") this.mutation(db, row.id, token, "release", { id: row.id });
      else this.linux.mutate(token, row.id, "release", { id: row.id });
    }, (kind, intent) => {
      if (kind === "linux-lease") { this.linux.validateAcquisition(intent); return; }
      validateAcquisition(intent);
    });
    this.operations = operationModule(store, options);
    registerMachineHooks(store, {
      reportFields: ["leaseFenced", "warm"],
      beforeTransaction(db) { refreshLegacyLeases(db, store.clock()); },
      beforeHeartbeat(db) { refreshLegacyLeases(db, store.clock()); },
      reportMachine(db, _host, mid, report) {
        if (report.leaseFenced !== undefined && typeof report.leaseFenced !== "boolean") throw new ServiceError("Invalid lease fence receipt.", 400);
        // A pool device's report counts only for the binding it names: a warm-phase observation
        // never makes a claimed device ready for its lease.
        if (!warmReport(db, mid, report, store.clock())) return false;
        if (report.leaseFenced === true) {
          const row = db.prepare("SELECT l.* FROM leases l JOIN lease_members lm ON lm.lease=l.id WHERE lm.machine=?").get(mid) as unknown as LegacyLeaseRow | undefined;
          if (row) endLegacyLease(db, row, "failed", store.clock());
        }
      },
      afterHeartbeat(db) { settleWarmDevices(db, store.clock()); refreshLegacyLeases(db, store.clock()); },
      assignment(db, machine, forHost) { return warmAssignment(db, legacyLeaseAssignment(db, machine as { id: string }, store.clock()), forHost, store.clock()); },
    });
  }
  /** Timer and post-request entry: admit waiting requests first, then let the warm pool settle and refill. */
  wake(): boolean { const admitted = this.requests.wake(); return this.warm.wake() && admitted; }
  acquire(token: string, value: unknown): ControlResponse {
    try { return this.acquireAuthorized(value, db => this.applications.verify(db, token)); }
    catch (error) { recordLeaseRefusal(this.store, db => this.applications.verify(db, token).id, error, "generic", value); throw error; }
  }
  /** Internal queue entry; shares every validation, reservation and lifecycle rule with direct acquisition. */
  acquireForApplication(application: string, value: unknown) {
    return this.acquireAuthorized(value, db => this.applications.admission(db, application));
  }
  private acquireAuthorized(value: unknown, authorize: (db: DatabaseSync) => Application) {
    const { input, id, request, required } = validateAcquisition(value);
    return this.store.transaction(db => {
      const app = authorize(db), limits = app.limits;
      this.linux.refreshAuthorization(db, this.store.clock());
      const ttl = positive(Object.hasOwn(input, "ttlSeconds") ? input.ttlSeconds : limits.defaultTTLSeconds, "lease TTL", limits.maxTTLSeconds);
      const frozen = { machine: request, ttlSeconds: ttl, requiredCapabilities: [...required].sort() };
      const old = leaseRow(db, id);
      if (old) {
        if (old.consumer !== app.id) throw new ServiceError("Unknown lease.", 404);
        if (!sameJson(JSON.parse(old.request), frozen)) throw new ServiceError("Lease ID already belongs to another acquisition.", 409);
        return { body: legacyLeaseView(db, old, this.store.clock()) };
      }
      if (legacyTable(db, "linux_leases") && db.prepare("SELECT 1 FROM linux_leases WHERE id=?").get(id)) throw new ServiceError("Lease identity is already in use.", 409);
      const allowed = { id: request.templateId, revision: request.templateRevision, arch: request.arch };
      if (!app.templates.some(item => sameJson(item, allowed))) throw new ServiceError("Image is not permitted for this application.", 403);
      const imageRow = db.prepare("SELECT definition FROM templates WHERE id=? AND revision=? AND arch=?").get(String(allowed.id), String(allowed.revision), String(allowed.arch));
      if (!imageRow) throw new ServiceError("Permitted image revision is unavailable.", 503);
      const image = availableTemplate(imageRow.definition);
      if (!image) throw new ServiceError("Permitted image revision is unavailable.", 503);
      const caps = capabilities(image);
      if ((required as Capability[]).some(k => !caps[k])) throw new ServiceError("Required capability is unsupported by this image.", 409, { code: "capability_unsupported" });
      const count = applicationLeaseUsage(db, app.id).active;
      if (count >= limits.activeLeases) throw new ServiceError("Application active lease limit exceeded.", 429);
      if (db.prepare("SELECT 1 FROM machines WHERE id=?").get(String(request.id))) throw new ServiceError("Lease machine identity already exists.", 409);
      const now = this.store.clock();
      // A ready warm device of exactly this image and size is taken over: the lease becomes the owner
      // of that machine and its existing reservation, so nothing is reserved twice or released in
      // between. Otherwise the lease gets its own machine and a cold boot.
      const wanted = { ...object(image.defaults ?? image.minimum), ...request.resources } as { cpu: number; memoryMiB: number; diskGiB: number };
      const warm = claimWarmDevice(db, id, image, wanted, now);
      if (!warm) {
        try { this.machines.createMachine(db, request, true); }
        catch (error) {
          if (error instanceof ServiceError && error.message.startsWith("No online accepting host")) throw new ServiceError("No eligible lease-capable host has capacity.", 503, { code: "capacity_unavailable" });
          if (error instanceof ServiceError && (error.code === "host_pressure" || error.code === "host_pressure_unknown")) throw new ServiceError(error.message, 503, { code: error.code });
          throw error;
        }
      }
      db.prepare("INSERT INTO leases VALUES (?,?,?,'provisioning',1,?,?,?,?, 'notRequested')").run(id, app.id, JSON.stringify(frozen), now, now + ttl, now + limits.provisioningTimeoutSeconds, null);
      db.prepare("INSERT INTO lease_members VALUES (?,?,?)").run(id, "primary", warm ?? String(request.id));
      const used = applicationLeaseUsage(db, app.id).resources;
      if (resourceKeys.some(k => used[k] > limits.resources[k])) throw new ServiceError("Application resource limit exceeded.", 429);
      return { status: 201, body: legacyLeaseView(db, leaseRow(db, id)!, now) };
    });
  }
  private catalogue(db: DatabaseSync, app: Application) {
    const templates = app.templates.flatMap(allowed => {
      const row = db.prepare("SELECT definition FROM templates WHERE id=? AND revision=? AND arch=?").get(allowed.id, allowed.revision, allowed.arch);
      if (!row) return [];
      const image = availableTemplate(row.definition);
      if (!image) return [];
      const available = db.prepare("SELECT * FROM hosts WHERE enabled=1").all().some(host => {
        if (hostAdmissionClosed(db, String(host.id)).closed || this.store.clock() - Number(host.seen) >= 30) return false;
        const health = legacyTable(db, "host_health") ? db.prepare("SELECT report,received FROM host_health WHERE host=?").get(host.id!) : undefined;
        if (health?.report && (this.store.clock() - Number(health.received) >= 120 || !["passed", "warning"].includes(object(JSON.parse(String(health.report))).status as string))) return false;
        if (pressureAdmission(db, String(host.id), this.store.clock()).blocked) return false;
        const offer = persistedOffer(host.offer);
        return !!offer && leaseEligible(offer, image);
      });
      const isolation = leaseIsolation(image);
      return [{ ...image, available, capabilities: capabilities(image), ...(isolation ? { isolation } : {}) }];
    });
    return { templates, limits: app.limits };
  }
  private mutation(db: DatabaseSync, id: string, token: string, action: "renew" | "release", value: Record<string, unknown>) {
    const fields = action === "renew" ? ["id", "expectedRevision", "ttlSeconds"] : ["id"];
    if (Object.keys(value).length !== fields.length || fields.some(k => !Object.hasOwn(value, k))) throw new ServiceError("Invalid lease mutation.", 400);
    const mutation = machineIdentifier(value.id), row = legacyLeaseAccess(db, id, token);
    const old = db.prepare("SELECT * FROM lease_mutations WHERE consumer=? AND lease=? AND action=? AND id=?").get(row.consumer, row.id, action, mutation);
    if (old) {
      if (!sameJson(JSON.parse(String(old.request)), value)) throw new ServiceError("Mutation ID already belongs to another request.", 409);
      return { mutation: JSON.parse(String(old.result)) as unknown, lease: legacyLeaseView(db, row, this.store.clock()) };
    }
    if (action === "renew") {
      const spec = JSON.parse(String(db.prepare("SELECT specification FROM consumers WHERE id=?").get(row.consumer)!.specification)) as ApplicationSpec;
      const ttl = positive(value.ttlSeconds, "lease TTL", spec.limits.maxTTLSeconds), revision = positive(value.expectedRevision, "lease revision", Number.MAX_SAFE_INTEGER);
      if (!ACTIVE.includes(row.state)) throw new ServiceError("Ended leases cannot be renewed.", 409);
      if (row.revision !== revision) throw new ServiceError("Lease revision changed.", 409);
      const expires = Math.max(row.expires, Math.min(this.store.clock() + ttl, row.created + spec.limits.maxLifetimeSeconds));
      db.prepare("UPDATE leases SET expires=?,revision=revision+1 WHERE id=?").run(expires, row.id);
    } else endLegacyLease(db, row, "released", this.store.clock());
    const current = leaseRow(db, id)!, result = { id: mutation, state: current.state, revision: current.revision, expiresAt: utc(current.expires) };
    db.prepare("INSERT INTO lease_mutations VALUES (?,?,?,?,?,?)").run(row.consumer, row.id, action, mutation, JSON.stringify(value), JSON.stringify(result));
    return { mutation: result, lease: legacyLeaseView(db, current, this.store.clock()) };
  }
  handle(req: ControlRequest): ControlResponse | undefined | Promise<ControlResponse | undefined> {
    if (req.parts[0] === "v1" && req.parts[1] === "requests") {
      if ([...req.query.keys()].some(k => k !== "after") || req.query.getAll("after").length > 1) throw new ServiceError("Only an after cursor is supported.",400);
      // Authenticate before any admission work so an invalid credential cannot drive passes.
      this.requests.authenticate(req.token);
      if (req.parts.length === 2 && req.method === "POST") {
        this.requests.pass();
        const result = this.requests.submit(req.token, req.body);
        this.requests.pass();
        return { status: result.created ? 201 : 200, body: this.requests.inspect(req.token,result.request.id) };
      }
      // Cancellation wins if still waiting when it obtains the SQLite write lock.
      if (req.parts.length === 4 && req.parts[3] === "cancel" && req.method === "POST") return { body: this.requests.cancel(req.token,req.parts[2]!,req.body) };
      this.requests.pass();
      if (req.parts.length === 2 && req.method === "GET") return { body:this.requests.list(req.token, req.query.get("after") ?? undefined) };
      if (req.parts.length === 3 && req.method === "GET") return { body:this.requests.inspect(req.token,req.parts[2]!) };
      throw new ServiceError("Unknown request route.",404);
    }
    if (req.path === "/v1/environments/templates" && req.method === "GET") {
      return this.store.transaction(db => {
        const app = this.applications.verify(db, req.token);
        // Linux images have a different backend/digest contract. A wholly Linux catalogue stays with that module.
        const catalogue = this.catalogue(db, app);
        if (!catalogue.templates.length) return db.prepare("SELECT 1 FROM linux_lease_images").get() ? undefined : { body: catalogue };
        const linux = object(this.linux.catalogue(req.token));
        const images = [...catalogue.templates, ...(Array.isArray(linux.templates) ? linux.templates : [])] as Record<string, unknown>[];
        const identities = images.map(image => JSON.stringify([image.id, image.revision, image.arch]));
        if (new Set(identities).size !== identities.length) throw new ServiceError("Image identity is ambiguous across lease ledgers.", 409);
        images.sort((a, b) => { for (const key of ["id", "revision", "arch"]) { const x = String(a[key]), y = String(b[key]); if (x !== y) return x < y ? -1 : 1; } return 0; });
        return { body: { templates: images, limits: catalogue.limits } };
      });
    }
    if (req.parts[0] !== "v1" || req.parts[1] !== "leases") return undefined;
    if (req.parts.length === 2) {
      if (req.method === "POST") {
        const id = machineIdentifier(req.body.id);
        const generic = this.store.transaction(db => {
          if (leaseRow(db, id)) return true;
          if (db.prepare("SELECT 1 FROM linux_leases WHERE id=?").get(id)) return false;
          const imageArgs = [String(req.body.templateId), String(req.body.templateRevision), String(req.body.arch)];
          const installed = db.prepare("SELECT 1 FROM templates WHERE id=? AND revision=? AND arch=?").get(...imageArgs);
          const linuxImage = db.prepare("SELECT digest FROM linux_lease_images WHERE id=? AND revision=? AND arch=?").get(...imageArgs);
          if (!linuxImage) return ["templateId", "templateRevision", "arch", "name"].some(k => Object.hasOwn(req.body, k));
          if (!installed) return false;
          const app = this.applications.verify(db, req.token);
          const genericAllowed = app.templates.some(image => image.id === req.body.templateId && image.revision === req.body.templateRevision && image.arch === req.body.arch);
          const linuxGrant = db.prepare("SELECT digest FROM linux_lease_grants WHERE application=? AND image_id=? AND image_revision=? AND arch=? AND revoked=0").get(app.id, ...imageArgs);
          const linuxAllowed = linuxGrant?.digest === linuxImage.digest;
          if (genericAllowed && linuxAllowed) throw new ServiceError("Image identity is ambiguous across lease ledgers.", 409);
          return genericAllowed || !linuxAllowed;
        });
        if (!generic) return undefined;
        return this.acquire(req.token, req.body);
      }
      if (req.method !== "GET") return undefined;
      return { body: this.linux.list(req.token, req.query.has("after") ? String(req.query.get("after")) : undefined) };
    }
    const id = machineIdentifier(req.parts[2]);
    // Route ownership is determined from identity, never from success/failure of authentication.
    if (!this.store.transaction(db => !!leaseRow(db, id))) return undefined;
    if (req.parts[3] === "operations") return this.operations.handle(req);
    return this.store.transaction(db => {
      const row = legacyLeaseAccess(db, id, req.token);
      if (req.parts.length === 3 && req.method === "GET") return { body: legacyLeaseView(db, row, this.store.clock()) };
      if (req.parts.length !== 4 || req.method !== "POST") return undefined;
      if (req.parts[3] === "credential") {
        legacyLeaseAccess(db, id, req.token, true);
        if (Object.keys(req.body).length) throw new ServiceError("Credential exchange requires an empty object.", 400);
        if (!ACTIVE.includes(row.state)) throw new ServiceError("Lease has ended.", 410);
        const token = randomBytes(32).toString("base64url");
        db.prepare("UPDATE leases SET credential=? WHERE id=?").run(machineDigest(token), id);
        refreshConsumerOperations(db, this.store.clock());
        return { body: { id, credential: token } };
      }
      if (req.parts[3] === "renew" || req.parts[3] === "release") return { body: this.mutation(db, id, req.token, req.parts[3], req.body) };
      return undefined;
    });
  }
}
export function createModule(store: SqliteStore, options: ControlOptions): ControlModule { return new LegacyLeases(store, options); }
