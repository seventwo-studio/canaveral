import assert from "node:assert/strict";
import { randomUUID } from "node:crypto";
import { mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { test } from "node:test";
import { Worker } from "node:worker_threads";
import type { TestContext } from "node:test";
import { CapacityLedger } from "../../src/capacity.ts";
import type { ColdArchivePin, ColdControllerHeartbeat, ColdWorkTask } from "../../src/cold-storage/contracts.ts";
import { COLD_MAX_DISK_GIB, parseColdActionStatus, parseColdControllerHeartbeat } from "../../src/cold-storage/contracts.ts";
import { ConsumerIdentities } from "../../src/consumers.ts";
import { MachineStore } from "../../src/control/machines.ts";
import { createModule as lifecycle } from "../../src/control/lifecycle.ts";
import { createModule as images } from "../../src/control/images.ts";
import { createModule as inference } from "../../src/control/inference.ts";
import { createModule as devices } from "../../src/control/devices.ts";
import { createModule as upkeep } from "../../src/control/upkeep.ts";
import { InfrastructureStore, consolidateLocalRuntimes } from "../../src/control/infrastructure.ts";
import { Observability } from "../../src/control/observability.ts";
import { OwnerDisplaySessions } from "../../src/control/display-sessions.ts";
import { legacyDigest, normalizeTemplate } from "../../src/protocol/templates.ts";
import type { ControlRequest, Principal } from "../../src/control/contracts.ts";
import { ServiceError } from "../../src/errors.ts";
import { assignmentFingerprint } from "../../src/providers/apple.ts";
import { PhysicalDomains } from "../../src/physical-domains.ts";
import { ResourceDomains } from "../../src/resource-domains.ts";
import { SqliteStore } from "../../src/sqlite.ts";

const operator: Principal = { kind: "operator", user: null, scopes: ["admin"] };
const user = (): Principal => ({
  kind: "token", user: { id: randomUUID(), username: "fixture", role: "user", status: "active" },
  scopes: ["machines:read", "machines:write", "machines:access"],
});
const size = { cpu: 2, memoryMiB: 1024, diskGiB: 10 };
const archive: ColdArchivePin = {
  formatVersion: 1, manifestSha256: "a".repeat(64), manifestBytes: 100, logicalBytes: 1024, archiveBytes: 300,
};
const digest = { manifestSha256: archive.manifestSha256 };
const uploaded = { archive, readBackVerified: true };
const removed = { ...digest, storageRemoved: true };
const published = { ...digest, storagePublished: true, executionStopped: true };
const erased = { ...digest, archiveDeleted: true };

function fixture(t: TestContext, legacy = false) {
  const dir = mkdtempSync(join(tmpdir(), "canaveral-cold-controller-"));
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  let now = 1000;
  const store = new SqliteStore(join(dir, "controller.sqlite"), () => now);
  const options = { adminToken: "a".repeat(43), enrollmentToken: "e".repeat(43), controllerId: randomUUID() };
  const host = randomUUID(), storeId = randomUUID(), credential = "h".repeat(43), owner = user(), stranger = user();
  const legacyId = randomUUID();
  const capacity = { cpu: 8, memoryMiB: 8192, diskGiB: 25 };
  const template = normalizeTemplate({ id: "linux", revision: "1", os: "linux", arch: "arm64", mode: "headless", minimum: size });
  const offer = { provider: "apple", name: "Fixture", capacity, templates: [template] };
  if (legacy) store.transaction(db => {
    db.exec(`
    CREATE TABLE hosts (id TEXT PRIMARY KEY,credential TEXT NOT NULL,offer TEXT NOT NULL,seen REAL NOT NULL,enabled INTEGER NOT NULL DEFAULT 1);
    CREATE TABLE machines (id TEXT PRIMARY KEY,request TEXT NOT NULL,host TEXT NOT NULL,template TEXT NOT NULL,desired TEXT NOT NULL,observed TEXT NOT NULL,detail TEXT NOT NULL,updated REAL NOT NULL);
    CREATE TABLE machine_deletions (id TEXT PRIMARY KEY,machine TEXT NOT NULL UNIQUE,state TEXT NOT NULL,created REAL NOT NULL);
    `);
    db.prepare("INSERT INTO hosts VALUES (?,?,?,?,1)").run(host, legacyDigest(credential), JSON.stringify(offer), now);
    db.prepare("INSERT INTO machines VALUES (?,?,?,?,'stopped','stopped','',?)").run(
      legacyId, JSON.stringify({ id: legacyId, name: "Legacy VM", resources: size }), host, JSON.stringify(template), now);
  });
  let machines = new MachineStore(store, options);
  machines.enroll({ id: host, credential, offer }, options.enrollmentToken);
  const infrastructure = new InfrastructureStore(store), ledger = new CapacityLedger(store);
  const modules = [lifecycle(store, options), images(store, options), inference(store, options), devices(store, options), upkeep(store, options),
    new OwnerDisplaySessions(store, machines, () => owner), new OwnerDisplaySessions(store, machines, () => owner, true),
    new Observability(store, options, new ConsumerIdentities(store))];
  function route(path: string, method: "GET" | "POST" = "GET", body = {}, principal = owner, token = "fixture") {
    const [pathname, query] = path.split("?");
    const req: ControlRequest = { method, path: pathname!, parts: pathname!.split("/").filter(Boolean),
      body, query: new URLSearchParams(query), token, principal: () => principal };
    for (const module of [machines, ...modules]) {
      const result = module.handle(req);
      if (result) { assert.ok(!("then" in result)); return result.body; }
    }
    assert.fail("unhandled fixture route " + path);
  }
  function add(ownerId: string | null = owner.user!.id, diskGiB = size.diskGiB) {
    const id = randomUUID(), request = { id, name: "Fixture VM", resources: { ...size, diskGiB } };
    store.transaction(db => db.prepare(`INSERT INTO machines (id,request,host,template,desired,observed,detail,updated,owner,intent)
      VALUES (?,?,?,?,'stopped','stopped','',?,?,?)`).run(id, JSON.stringify(request), host, JSON.stringify(template), now, ownerId, JSON.stringify(request)));
    return id;
  }
  function beat(reports: unknown[] = [], cap: "ready" | "down" | "legacy" | "malformed" = "ready", ordinary = {}, hostId = host, extras = {}) {
    const reply = machines.heartbeat(hostId, credential, {
      ...extras,
      offer, reports: ordinary, ...(cap === "legacy" ? {} : { coldStorage: cap === "malformed" ? {} : {
        protocolVersion: 1, capability: { protocolVersion: 1, storeId, ready: cap === "ready" }, reports,
      } }),
    }) as { coldStorage: ColdControllerHeartbeat; machines: { id: string; desired: string; coldStorageFence?: { generation: number } }[] };
    if (cap === "malformed") assert.equal(reply.coldStorage, undefined);
    else assert.deepEqual(parseColdControllerHeartbeat(reply.coldStorage).tasks.rejected, []);
    return reply;
  }
  const task = (response: ReturnType<typeof beat>, phase: ColdWorkTask["phase"]) => {
    const match = response.coldStorage.tasks.find(work => work.phase === phase);
    assert.ok(match, `missing task ${phase}`); return match;
  };
  const post = (machine: string, action: string, body: Record<string, unknown> = { id: randomUUID() }, principal = owner) =>
    parseColdActionStatus(route(`/v1/machines/${machine}/cold-storage/${action}`, "POST", body, principal));
  const status = (machine: string, id: string, principal = owner) =>
    parseColdActionStatus(route(`/v1/machines/${machine}/cold-storage/requests/${id}`, "GET", {}, principal));
  const detail = (machine: string) => route(`/v1/machines/${machine}`) as Record<string, any>;
  const events = (principal = owner) => (route("/v1/events?kind=machine.cold_storage", "GET", {}, principal) as { events: any[] }).events;
  const reserved = () => store.transaction(db => {
    const used = ledger.used(db, host);
    assert.deepEqual(machines.used(db, host), used);
    assert.deepEqual(infrastructure.hostResources(host).reserved, used);
    return used;
  });
  const archiveBytes = () => infrastructure.hostResources(host).archiveBytes;
  function park(machine: string) {
    const intent = post(machine, "park");
    const upload = task(beat(), "park-upload");
    const remove = task(beat([receipt(upload, uploaded)]), "park-remove");
    const response = beat([receipt(remove, removed)]);
    assert.deepEqual(response.coldStorage.acknowledged, [{ reportIndex: 0, status: "accepted" }]);
    assert.ok(!response.machines.some(m => m.id === machine));
    return intent;
  }
  beat([], "legacy");
  return { store, legacyId, host, owner, stranger, route, beat, task, add, post, status, detail, events, park, reserved, archiveBytes, options, offer, credential,
    addHost: (id: string) => machines.enroll({ id, credential, offer }, options.enrollmentToken),
    tick: (seconds: number) => { now += seconds; },
    restart: () => { machines = new MachineStore(new SqliteStore(store.path, () => now), options); },
  };
}

function receipt(task: ColdWorkTask, proof: Record<string, unknown>, state = "complete") {
  const { machineId, hostId, requestId, generation, archiveId, storeId, assignmentSha256, phase } = task;
  return { machineId, hostId, requestId, generation, archiveId, storeId, assignmentSha256, phase,
    ...(phase === "park-abort" || phase === "restore-abort" ? { abortId: task.abortId } : {}),
    state, ...proof };
}
function refusal(fn: () => unknown, code: string, status = 409) {
  assert.throws(fn, error => error instanceof ServiceError && error.status === status && error.code === code);
}
const accepted = [{ reportIndex: 0, status: "accepted" }];

test("park to durable stopped restore, with accounting, replay and fence release", t => {
  const f = fixture(t), machine = f.add();
  const ordinary = f.beat([], "legacy").machines[0]!;
  assert.equal(f.detail(machine).capabilities.park, false);
  refusal(() => f.post(machine, "park"), "capability_unsupported");
  assert.deepEqual(f.route("/v1/cold-storage"), { protocolVersion: 1 });
  f.beat();
  assert.equal(f.detail(machine).capabilities.park, true);
  const oversized = f.add(f.stranger.user!.id, COLD_MAX_DISK_GIB + 1);
  refusal(() => f.post(oversized, "park", { id: randomUUID() }, f.stranger), "capability_unsupported");
  f.store.transaction(db => db.prepare("DELETE FROM machines WHERE id=?").run(oversized));
  const id = randomUUID(), park = f.post(machine, "park", { id });
  assert.deepEqual(f.post(machine, "park", { id }), park);
  assert.equal(f.events().length, 1);
  refusal(() => f.status(machine, id, f.stranger), "not_found", 404);
  refusal(() => f.post(machine, "park", { id }, f.stranger), "not_found", 404);
  const foreignTarget = f.add(f.stranger.user!.id);
  refusal(() => f.post(foreignTarget, "park", { id }, f.stranger), "not_found", 404);
  assert.deepEqual(f.events(f.stranger), []);
  assert.deepEqual(f.detail(machine).coldStorage, { state: "parking", parked: null });
  const uploadResponse = f.beat([], "ready", { [machine]: { state: "running" } });
  const upload = f.task(uploadResponse, "park-upload");
  assert.equal(upload.assignmentSha256, assignmentFingerprint(ordinary));
  assert.equal(f.detail(machine).observed, "stopped");
  assert.deepEqual(uploadResponse.machines.find(row => row.id === machine)?.coldStorageFence, { generation: 1 });
  assert.ok(!f.beat([], "legacy").machines.some(m => m.id === machine));
  assert.ok(!f.beat([], "malformed").machines.some(m => m.id === machine));
  f.tick(31);
  assert.equal(f.detail(machine).observed, "unknown");
  assert.deepEqual(f.reserved(), { cpu: 0, memoryMiB: 0, diskGiB: 20 });
  const unrelated = f.beat([receipt(upload, { ...uploaded, generation: 2 })]);
  assert.equal(unrelated.coldStorage.acknowledged[0]?.status, "rejected");
  const pin = f.beat([receipt(upload, { ...uploaded, archive: { ...archive, extra: true } })]);
  assert.deepEqual(pin.coldStorage.acknowledged, accepted);
  const remove = f.task(pin, "park-remove");
  assert.deepEqual(f.detail(machine).coldStorage.parked.archive, archive);
  assert.equal(f.detail(machine).coldStorage.parked.localRemoval, "pending");
  assert.equal(f.archiveBytes(), archive.archiveBytes);
  assert.equal(f.reserved().diskGiB, 20);
  assert.deepEqual(f.beat([receipt(remove, { ...removed, manifestSha256: "b".repeat(64) })]).coldStorage.acknowledged,
    [{ reportIndex: 0, status: "rejected", code: "cold_report_stale" }]);
  assert.equal(f.status(machine, id).code, "cold_operation_uncertain");
  assert.equal(f.reserved().diskGiB, 20);
  f.restart();
  assert.deepEqual(f.beat([receipt(remove, removed)]).coldStorage.acknowledged, accepted);
  assert.equal(f.status(machine, id).state, "complete");
  refusal(() => f.post(machine, "park-abort", { id: randomUUID(), operationId: id }), "cold_abort_too_late");
  assert.equal(f.reserved().diskGiB, 10);
  const list = f.route("/v1/machines") as { machines: { coldStorage: unknown }[] };
  assert.deepEqual(list.machines.map(row => row.coldStorage), [f.detail(machine).coldStorage]);
  const restore = f.post(machine, "restore");
  assert.equal(f.detail(machine).coldStorage.state, "restoring");
  assert.equal(f.reserved().diskGiB, 20);
  const publishing = f.task(f.beat(), "restore-publish");
  assert.equal(publishing.generation, 2);
  assert.equal(publishing.archiveId, id);
  const cleanup = f.task(f.beat([receipt(publishing, published)]), "restore-delete");
  assert.equal(f.detail(machine).coldStorage.state, "stopped");
  assert.equal(f.archiveBytes(), archive.archiveBytes);
  const deleted = f.beat([receipt(cleanup, erased)]);
  assert.deepEqual(f.detail(machine).coldStorage, { state: "stopped", parked: null });
  assert.equal(f.archiveBytes(), 0);
  assert.equal(f.reserved().diskGiB, 20);
  assert.ok(deleted.machines.find(m => m.id === machine)?.coldStorageFence);
  const released = f.beat([receipt(cleanup, {}, "released")]);
  assert.deepEqual(released.coldStorage.acknowledged, accepted);
  assert.equal(released.machines.find(m => m.id === machine)?.coldStorageFence, undefined);
  assert.equal(f.detail(machine).coldStorage, undefined);
  assert.equal(f.status(machine, restore.id).state, "complete");
  const events = f.events();
  for (const replay of [receipt(cleanup, {}, "released"), receipt(cleanup, erased), receipt(upload, uploaded)])
    assert.deepEqual(f.beat([replay]).coldStorage.acknowledged, accepted);
  assert.deepEqual(f.events(), events);
  f.post(machine, "park");
  assert.equal(f.task(f.beat(), "park-upload").generation, 3);
});

test("disk admission checks host and shared domain and ordinary work is fenced", t => {
  const f = fixture(t), machine = f.add();
  f.beat();
  f.park(machine);
  for (const [action, body] of [
    ["desired", { state: "running" }], ["desired", { state: "stopped" }], ["power-off", { id: randomUUID() }],
    ["delete", { id: randomUUID() }], ["authorize", { action: "access" }],
    ["display-sessions", { id: randomUUID() }], ["terminal-sessions", { id: randomUUID() }],
  ] as const) refusal(() => f.route(`/v1/machines/${machine}/${action}`, "POST", body), "conflict");
  refusal(() => f.route("/v1/images/captures", "POST", { id: randomUUID(), machineId: machine, name: "copy" }, operator), "conflict");
  const capacity = new CapacityLedger(f.store);
  capacity.save(f.host, { limits: { ...size, diskGiB: 9 } });
  const id = randomUUID();
  refusal(() => f.post(machine, "restore", { id }), "cold_restore_capacity");
  capacity.save(f.host, { limits: { ...size, diskGiB: 25 } });
  const domain = randomUUID(), domains = new ResourceDomains();
  f.store.transaction(db => {
    ResourceDomains.schema(db);
    domains.define(db, { id: domain, name: "shared", capacity: { ...size, diskGiB: 12 } }, 1000);
    new PhysicalDomains().map(db, f.host, domain);
    assert.ok(domains.reserve(db, { id: randomUUID(), domain, kind: "fixture", owner: randomUUID(), resources: { cpu: 1, memoryMiB: 128, diskGiB: 3 } }, 1000));
  });
  refusal(() => f.post(machine, "restore", { id }), "cold_restore_capacity");
  refusal(() => f.status(machine, id), "not_found", 404);
  assert.equal(f.reserved().diskGiB, 3);
});

test("parked delete uses archive proof and retains owner-visible request and events", t => {
  const f = fixture(t), machine = f.add();
  f.beat(); f.park(machine);
  const pinnedHash = f.detail(machine).coldStorage.parked.machine.assignmentSha256;
  const op = f.post(machine, "delete");
  const response = f.beat(), deletion = f.task(response, "parked-delete");
  assert.equal(response.machines.length, 0);
  assert.equal(deletion.assignmentSha256, pinnedHash);
  assert.equal(f.detail(machine).coldStorage.state, "deleting");
  assert.equal(f.reserved().diskGiB, 0);
  assert.equal(f.archiveBytes(), archive.archiveBytes);
  assert.deepEqual(f.beat([receipt(deletion, erased)]).coldStorage.acknowledged, accepted);
  refusal(() => f.detail(machine), "not_found", 404);
  assert.equal(f.archiveBytes(), 0);
  assert.equal(f.status(machine, op.id).state, "complete");
  assert.deepEqual(f.beat([receipt(deletion, {}, "released")]).coldStorage.acknowledged, accepted);
  assert.ok(f.events().some(event => event.requestId === op.id));
  assert.deepEqual(f.events(f.stranger), []);
});

for (const disposition of ["deleted", "tombstoned"] as const) test(`park abort with ${disposition} namespace`, t => {
  const f = fixture(t), machine = f.add();
  f.beat();
  const park = f.post(machine, "park"), upload = f.task(f.beat(), "park-upload");
  if (disposition === "tombstoned") {
    const pin = f.beat([receipt(upload, uploaded)]);
    f.task(pin, "park-remove");
    assert.equal(f.archiveBytes(), archive.archiveBytes);
  }
  const abort = f.post(machine, "park-abort", { id: randomUUID(), operationId: park.id });
  const task = f.task(f.beat([], "down"), "park-abort");
  assert.equal(task.generation, upload.generation);
  assert.equal(f.reserved().diskGiB, 10);
  const finish = f.beat([receipt(task, { localStorageVerified: true, fenceReleased: true, uploadDisposition: disposition, assignmentSha256: "f".repeat(64) })], "down");
  assert.deepEqual(finish.coldStorage.acknowledged, accepted);
  assert.ok(finish.machines[0]?.coldStorageFence);
  assert.equal(f.status(machine, park.id).state, "aborted");
  assert.equal(f.status(machine, abort.id).state, "complete");
  assert.equal(f.archiveBytes(), 0);
  refusal(() => f.post(machine, "park"), "conflict");
  assert.equal(f.store.read(db => db.prepare("SELECT count(*) AS n FROM cold_leaks").get()?.n), disposition === "tombstoned" ? 1 : 0);
  assert.deepEqual(f.beat([receipt(task, {}, "released")], "down").coldStorage.acknowledged, accepted);
  assert.equal(f.detail(machine).coldStorage, undefined);
});

test("restore abort releases disk only on staging proof and waits for release before reuse", t => {
  const f = fixture(t), machine = f.add();
  f.beat(); f.park(machine);
  const restore = f.post(machine, "restore");
  f.task(f.beat(), "restore-publish");
  const abort = f.post(machine, "restore-abort", { id: randomUUID(), operationId: restore.id });
  assert.equal(f.reserved().diskGiB, 10);
  const task = f.task(f.beat([], "down"), "restore-abort");
  const finished = f.beat([receipt(task, { ...digest, stagingRemoved: true, nothingPublished: true, assignmentSha256: "f".repeat(64) })]);
  assert.deepEqual(finished.coldStorage.acknowledged, accepted);
  assert.equal(finished.machines.length, 0);
  assert.equal(f.reserved().diskGiB, 0);
  assert.equal(f.archiveBytes(), archive.archiveBytes);
  assert.equal(f.status(machine, restore.id).state, "aborted");
  assert.equal(f.status(machine, abort.id).state, "complete");
  refusal(() => f.post(machine, "restore"), "conflict");
  f.beat([receipt(task, {}, "released")]);
  assert.equal(f.post(machine, "restore").state, "pending");
});

for (const race of ["publication receipt", "too-late failure"]) test(`restore publication wins abort via ${race}`, t => {
  const f = fixture(t), machine = f.add();
  f.beat(); f.park(machine);
  const restore = f.post(machine, "restore"), publishing = f.task(f.beat(), "restore-publish");
  const abort = f.post(machine, "restore-abort", { id: randomUUID(), operationId: restore.id });
  const directive = f.task(f.beat(), "restore-abort");
  if (race === "publication receipt") {
    const contradictory = f.beat([receipt(directive, { ...digest, stagingRemoved: true, nothingPublished: true }), receipt(publishing, published)]);
    assert.deepEqual(contradictory.coldStorage.acknowledged, [0, 1].map(reportIndex =>
      ({ reportIndex, status: "rejected", code: "cold_report_stale" })));
    assert.equal(f.detail(machine).coldStorage.state, "restoring");
  }
  if (race === "too-late failure") {
    const failed = receipt(directive, { code: "cold_abort_too_late" }, "blocked");
    assert.deepEqual(f.task(f.beat([failed]), "restore-publish"), publishing);
    assert.deepEqual(f.beat([failed]).coldStorage.acknowledged, accepted);
    refusal(() => f.post(machine, "restore-abort", { id: randomUUID(), operationId: restore.id }), "cold_abort_too_late");
  }
  f.task(f.beat([receipt(publishing, published)]), "restore-delete");
  assert.equal(f.status(machine, abort.id).state, "refused");
  assert.equal(f.status(machine, abort.id).code, "cold_abort_too_late");
  assert.equal(f.reserved().diskGiB, 10);
  refusal(() => f.post(machine, "restore-abort", { id: randomUUID(), operationId: restore.id }), "cold_abort_too_late");
});

for (const loss of ["host", "store"] as const) test(`administrator can abandon permanently lost ${loss}`, t => {
  const f = fixture(t), machine = f.add();
  f.beat(); f.park(machine);
  let restore: ReturnType<typeof f.post> | undefined, task: ColdWorkTask | undefined;
  if (loss === "host") {
    restore = f.post(machine, "restore");
    task = f.task(f.beat(), "restore-publish");
    f.tick(31);
  } else f.beat([], "down");
  const body = { id: randomUUID(), confirmMachineId: machine, loss };
  refusal(() => f.post(machine, "abandon", body), "forbidden", 403);
  const abandon = f.post(machine, "abandon", body, operator);
  assert.deepEqual(f.post(machine, "abandon", { loss, confirmMachineId: machine, id: body.id }, operator), abandon);
  if (restore) assert.equal(f.status(machine, restore.id).state, "abandoned");
  assert.equal(f.reserved().diskGiB, 0);
  assert.equal(f.archiveBytes(), 0);
  refusal(() => f.detail(machine), "not_found", 404);
  const event = f.events().find(event => event.requestId === abandon.id);
  assert.equal(event.data.hostReceipt, false);
  assert.equal(event.data.loss, loss);
  assert.equal(event.data.actorId, null);
  const late = f.beat(task ? [receipt(task, published)] : []);
  if (task) assert.deepEqual(late.coldStorage.acknowledged, [{ reportIndex: 0, status: "rejected", code: "cold_report_stale" }]);
  assert.equal(late.machines.length, 0);
});

test("heartbeats isolate invalid and stale reports and cap active work per host", t => {
  const f = fixture(t);
  f.beat();
  for (let n = 0; n < 64; n++) f.post(f.add(), "park");
  const blocked = f.add(), id = randomUUID();
  refusal(() => f.post(blocked, "park", { id }), "cold_storage_unavailable", 503);
  assert.equal(f.detail(blocked).capabilities.park, false);
  const first = f.beat().coldStorage.tasks;
  assert.equal(first.length, 64);
  assert.equal(new Set(first.map(task => task.machineId)).size, 64);
  assert.ok(first.every(task => task.phase === "park-upload" && task.formatVersion === 1));
  const response = f.beat([
    receipt(first[0]!, { ...uploaded, archive: { ...archive, formatVersion: 2 } }),
    receipt(first[1]!, { ...uploaded, generation: 999 }),
    receipt(first[2]!, uploaded),
    receipt(first[3]!, uploaded),
    receipt(first[3]!, uploaded),
  ]);
  assert.deepEqual(response.coldStorage.acknowledged, [
    { reportIndex: 0, status: "rejected", code: "cold_item_invalid" },
    { reportIndex: 1, status: "rejected", code: "cold_report_stale" },
    { reportIndex: 2, status: "accepted" },
    { reportIndex: 3, status: "rejected", code: "cold_item_invalid" },
    { reportIndex: 4, status: "rejected", code: "cold_item_invalid" },
  ]);
  assert.equal(f.detail(first[2]!.machineId).coldStorage.state, "parked");
  assert.equal(f.detail(first[3]!.machineId).coldStorage.state, "parking");
  for (const index of [0, 3]) {
    const work = first[index]!;
    assert.equal(f.status(work.machineId, work.requestId).code, "cold_operation_uncertain");
  }
  assert.equal(f.status(first[1]!.machineId, first[1]!.requestId).state, "pending");
  const remove = f.task(response, "park-remove");
  f.beat([receipt(remove, removed)]);
  assert.equal(f.post(blocked, "park", { id }).state, "pending");
});

for (const race of ["removal receipt", "too-late failure"]) test(`park removal wins abort via ${race}`, t => {
  const f = fixture(t), machine = f.add();
  f.beat();
  const park = f.post(machine, "park");
  const remove = f.task(f.beat([receipt(f.task(f.beat(), "park-upload"), uploaded)]), "park-remove");
  const abort = f.post(machine, "park-abort", { id: randomUUID(), operationId: park.id });
  if (race === "too-late failure") {
    const abortTask = f.task(f.beat([], "down"), "park-abort");
    assert.deepEqual(f.task(f.beat([receipt(abortTask, { code: "cold_abort_too_late" }, "blocked")]), "park-remove"), remove);
  }
  assert.deepEqual(f.beat([receipt(remove, removed)]).coldStorage.acknowledged, accepted);
  assert.equal(f.status(machine, park.id).state, "complete");
  assert.equal(f.status(machine, abort.id).state, "refused");
  assert.equal(f.status(machine, abort.id).code, "cold_abort_too_late");
  assert.equal(f.reserved().diskGiB, 0);
});

for (const disposition of ["tombstoned", "deleted"] as const) test(`store loss preserves local storage after archive ${disposition} proof`, t => {
  const f = fixture(t), machine = f.add();
  const abandon = () => f.post(machine, "abandon", { id: randomUUID(), confirmMachineId: machine, loss: "store" }, operator);
  f.beat();
  f.post(machine, "park");
  refusal(abandon, "conflict");
  const upload = f.task(f.beat(), "park-upload"), remove = f.task(f.beat([receipt(upload, uploaded)]), "park-remove");
  refusal(abandon, "conflict");
  f.beat([receipt(remove, removed)]);
  const restore = f.post(machine, "restore"), publish = f.task(f.beat(), "restore-publish");
  refusal(abandon, "conflict");
  const publication = f.beat([receipt(publish, published)], disposition === "deleted" ? "ready" : "down");
  const op = abandon();
  assert.equal(op.state, "pending");
  assert.equal(f.archiveBytes(), archive.archiveBytes);
  const cleanup = f.task(disposition === "deleted" ? publication : f.beat([], "down"), "restore-delete");
  assert.ok(cleanup.phase === "restore-delete");
  assert.equal(cleanup.abandonId, disposition === "deleted" ? undefined : op.id);
  if (disposition === "tombstoned") {
    assert.equal(publication.coldStorage.tasks.length, 0);
    assert.deepEqual(f.beat([receipt(cleanup, erased)], "down").coldStorage.acknowledged, stale);
    assert.equal(f.status(machine, op.id).state, "pending");
    assert.equal(f.archiveBytes(), archive.archiveBytes);
  }
  const proof = disposition === "deleted" ? erased : { ...digest, archiveTombstoned: true };
  assert.deepEqual(f.beat([receipt(cleanup, proof)], "down").coldStorage.acknowledged, accepted);
  assert.equal(f.status(machine, op.id).state, "complete");
  assert.equal(f.status(machine, restore.id).state, "complete");
  assert.equal(f.archiveBytes(), 0);
  assert.equal(f.reserved().diskGiB, 10);
  const event = f.events().find(event => event.requestId === op.id && event.data.state === "complete");
  if (disposition === "tombstoned") assert.match(event.data.possibleObjectPrefix, /canaveral-cold\/v1\/hosts\//);
  else assert.equal(event.data.possibleObjectPrefix, null);
  assert.equal(event.data.possibleLocalStorage, false);
  refusal(() => f.post(machine, "park"), "conflict");
  assert.deepEqual(f.beat([receipt(cleanup, {}, "released")], "down").coldStorage.acknowledged, accepted);
  assert.equal(f.detail(machine).coldStorage, undefined);
});

test("host loss supersedes an archive-only abandon without claiming a host receipt", t => {
  const f = fixture(t), machine = f.add();
  f.beat();
  f.park(machine);
  f.post(machine, "restore");
  f.beat([receipt(f.task(f.beat(), "restore-publish"), published)], "down");
  const pending = f.post(machine, "abandon", { id: randomUUID(), confirmMachineId: machine, loss: "store" }, operator);
  f.tick(31);
  const ended = f.post(machine, "abandon", { id: randomUUID(), confirmMachineId: machine, loss: "host" }, operator);
  assert.equal(f.status(machine, pending.id).state, "abandoned");
  assert.equal(ended.state, "complete");
  assert.equal(f.events().find(event => event.requestId === ended.id).data.hostReceipt, false);
  assert.equal(f.reserved().diskGiB, 0);
});

const stale = [{ reportIndex: 0, status: "rejected", code: "cold_report_stale" }];
const abandon = (f: ReturnType<typeof fixture>, machine: string, loss: "host" | "store") =>
  f.post(machine, "abandon", { id: randomUUID(), confirmMachineId: machine, loss }, operator);

function legacyTombstone(f: ReturnType<typeof fixture>, machine: string, id: string) {
  // This is the permanent-delete predicate read by the previous controller.
  assert.equal(f.store.read(db => db.prepare("SELECT id FROM machine_deletions WHERE machine=? AND state='complete'").get(machine)?.id), id);
}

for (const phase of ["park-abort", "restore-abort", "restore-delete"] as const) test(`offline host loss while awaiting ${phase} release`, t => {
  const f = fixture(t), machine = f.add();
  f.beat();
  let ending: ColdWorkTask;
  if (phase === "park-abort") {
    const park = f.post(machine, "park");
    f.task(f.beat(), "park-upload");
    f.post(machine, "park-abort", { id: randomUUID(), operationId: park.id });
    ending = f.task(f.beat(), phase);
    f.beat([receipt(ending, { localStorageVerified: true, fenceReleased: true, uploadDisposition: "deleted" })]);
  } else {
    f.park(machine);
    const restore = f.post(machine, "restore"), publish = f.task(f.beat(), "restore-publish");
    if (phase === "restore-abort") {
      f.post(machine, phase, { id: randomUUID(), operationId: restore.id });
      ending = f.task(f.beat(), phase);
      f.beat([receipt(ending, { ...digest, stagingRemoved: true, nothingPublished: true })]);
    } else {
      ending = f.task(f.beat([receipt(publish, published)]), phase);
      f.beat([receipt(ending, erased)]);
    }
  }
  refusal(() => abandon(f, machine, "host"), "conflict");
  refusal(() => abandon(f, machine, "store"), "conflict");
  refusal(() => f.route(`/v1/machines/${machine}/desired`, "POST", { state: "running" }), "conflict");
  f.tick(31);
  const op = abandon(f, machine, "host");
  assert.equal(op.state, "complete");
  legacyTombstone(f, machine, op.id);
  assert.equal(f.reserved().diskGiB, 0);
  assert.deepEqual(f.beat([receipt(ending, {}, "released")]).coldStorage.acknowledged, stale);
});

for (const [phase, loss] of [["parking", "host"], ["deleting", "host"], ["deleting", "store"]] as const) test(`abandon ${phase} after ${loss} loss`, t => {
  const f = fixture(t), machine = f.add();
  f.beat();
  if (phase === "deleting") f.park(machine);
  const op = f.post(machine, phase === "parking" ? "park" : "delete");
  if (loss === "host") {
    f.route(`/v1/hosts/${f.host}/accepting`, "POST", { enabled: false }, operator);
    refusal(() => abandon(f, machine, "host"), "conflict");
    f.tick(31);
  }
  const ended = abandon(f, machine, loss);
  assert.equal(f.status(machine, op.id).state, "abandoned");
  legacyTombstone(f, machine, ended.id);
  assert.equal(f.archiveBytes(), 0);
});

test("disabled hosts keep receiving admitted cold work", t => {
  const f = fixture(t), machine = f.add(), idle = f.add();
  f.beat();
  const op = f.post(machine, "park");
  f.route(`/v1/hosts/${f.host}/accepting`, "POST", { enabled: false }, operator);
  assert.equal(f.detail(idle).capabilities.park, false);
  refusal(() => f.post(idle, "park"), "host_draining");
  f.task(f.beat(), "park-upload");
  f.post(machine, "park-abort", { id: randomUUID(), operationId: op.id });
  f.task(f.beat([], "down"), "park-abort");
});

test("blocked progress resists retry replays and acknowledges old cleanup progress during abandonment", t => {
  const f = fixture(t), machine = f.add();
  f.beat();
  const park = f.post(machine, "park"), upload = f.task(f.beat(), "park-upload");
  const retry = receipt(upload, { code: "cold_storage_unavailable" }, "retrying");
  const blocked = receipt(upload, { code: "cold_archive_integrity" }, "blocked");
  f.beat([retry]); f.beat([blocked]);
  const events = f.events();
  assert.deepEqual(f.beat([retry]).coldStorage.acknowledged, accepted);
  assert.equal(f.status(machine, park.id).code, "cold_archive_integrity");
  assert.deepEqual(f.events(), events);
  f.beat([receipt(upload, { code: "cold_assignment_mismatch" }, "blocked")]);
  assert.equal(f.status(machine, park.id).code, "cold_assignment_mismatch");
  f.beat([receipt(f.task(f.beat([receipt(upload, uploaded)]), "park-remove"), removed)]);
  const restore = f.post(machine, "restore"), publish = f.task(f.beat(), "restore-publish");
  const cleanup = f.task(f.beat([receipt(publish, published)]), "restore-delete");
  abandon(f, machine, "store");
  const before = f.events();
  assert.deepEqual(f.beat([receipt(cleanup, { code: "cold_archive_integrity" }, "blocked")]).coldStorage.acknowledged, accepted);
  assert.equal(f.status(machine, restore.id).state, "pending");
  assert.deepEqual(f.events(), before);
});

test("receipt bindings protect disk, pins, and the active phase", t => {
  const f = fixture(t), machine = f.add(), foreign = randomUUID();
  f.addHost(foreign);
  f.beat(); f.beat([], "legacy", {}, foreign);
  const park = f.post(machine, "park"), upload = f.task(f.beat(), "park-upload");
  assert.deepEqual(f.beat([receipt(upload, uploaded)], "ready", {}, foreign).coldStorage.acknowledged, stale);
  assert.equal(f.status(machine, park.id).state, "pending");
  for (const binding of [{ storeId: randomUUID() }]) {
    const reply = f.beat([receipt(upload, { ...uploaded, ...binding })]);
    assert.equal(reply.coldStorage.acknowledged[0]?.status, "rejected");
    assert.equal(f.archiveBytes(), 0);
  }
  const remove = f.task(f.beat([receipt(upload, uploaded)]), "park-remove");
  assert.deepEqual(f.beat([receipt(upload, { ...uploaded, archive: { ...archive, archiveBytes: 301 } })]).coldStorage.acknowledged, stale);
  assert.equal(f.status(machine, park.id).state, "pending");
  f.beat([receipt(remove, removed)]);
  const restore = f.post(machine, "restore"), publish = f.task(f.beat(), "restore-publish");
  assert.deepEqual(f.beat([receipt(publish, { ...published, archiveId: randomUUID() })]).coldStorage.acknowledged, stale);
  const wrongDigest = { manifestSha256: "b".repeat(64) };
  assert.deepEqual(f.beat([receipt(publish, { ...published, ...wrongDigest })]).coldStorage.acknowledged, stale);
  assert.equal(f.detail(machine).coldStorage.state, "restoring");
  f.post(machine, "restore-abort", { id: randomUUID(), operationId: restore.id });
  const abort = f.task(f.beat(), "restore-abort");
  const proof = { ...digest, stagingRemoved: true, nothingPublished: true };
  assert.deepEqual(f.beat([receipt(abort, { ...proof, abortId: randomUUID() })]).coldStorage.acknowledged, stale);
  assert.equal(f.reserved().diskGiB, 10);
  f.beat([receipt(abort, proof)]);
  f.beat([receipt(abort, {}, "released")]);
  const deletion = f.post(machine, "delete"), work = f.task(f.beat(), "parked-delete");
  assert.deepEqual(f.beat([receipt(work, { ...erased, ...wrongDigest })]).coldStorage.acknowledged, stale);
  assert.equal(f.detail(machine).coldStorage.state, "deleting");
  assert.equal(f.archiveBytes(), archive.archiveBytes);
  f.beat([receipt(work, erased)]);
  legacyTombstone(f, machine, deletion.id);
});

test("cleanup proof must match a delivered ordinary or abandoned archive directive", t => {
  const f = fixture(t), machine = f.add();
  f.beat(); f.park(machine);
  f.post(machine, "restore");
  const publish = f.task(f.beat(), "restore-publish");
  f.beat([receipt(publish, published)], "down");
  const madeUpCleanup = { ...receipt(publish, erased), phase: "restore-delete" };
  assert.deepEqual(f.beat([madeUpCleanup], "down").coldStorage.acknowledged, stale);
  const cleanup = f.task(f.beat(), "restore-delete");
  assert.deepEqual(f.beat([receipt(cleanup, { ...digest, archiveTombstoned: true })]).coldStorage.acknowledged, stale);
  assert.equal(f.archiveBytes(), archive.archiveBytes);
  assert.deepEqual(f.beat([receipt(cleanup, erased)]).coldStorage.acknowledged, accepted);
  assert.equal(f.store.read(db => db.prepare("SELECT id FROM machine_deletions WHERE machine=?").get(machine)), undefined);
});

test("two controllers racing restore admission reserve one disk and one request", async t => {
  const f = fixture(t), machine = f.add();
  f.beat(); f.park(machine);
  const ids = [randomUUID(), randomUUID()];
  const workerSource = `
    const { parentPort, workerData: d } = require("node:worker_threads");
    async function run() {
      const { MachineStore } = await import(d.machines);
      const { SqliteStore } = await import(d.sqlite);
      const machines = new MachineStore(new SqliteStore(d.path, () => 1000), d.options);
      const path = "/v1/machines/" + d.machine + "/cold-storage/restore";
      parentPort.postMessage("ready");
      parentPort.once("message", () => {
        try {
          const result = machines.handle({ method: "POST", path, parts: path.split("/").filter(Boolean),
            body: { id: d.id }, query: new URLSearchParams(), token: "fixture", principal: () => d.owner });
          parentPort.postMessage(result.body);
        } catch (error) { parentPort.postMessage({ code: error.code }); }
      });
    }
    run().catch(error => { throw error; });
  `;
  const workers = ids.map(id => new Worker(workerSource, { eval: true, workerData: {
    id, machine, path: f.store.path, options: f.options, owner: f.owner,
    machines: new URL("../../src/control/machines.js", import.meta.url).href,
    sqlite: new URL("../../src/sqlite.js", import.meta.url).href,
  } }));
  t.after(() => Promise.all(workers.map(worker => worker.terminate())).then(() => undefined));
  const results = await new Promise<Array<{ id?: string; state?: string; code?: string }>>((resolve, reject) => {
    let ready = 0;
    const replies: Array<{ id?: string; state?: string; code?: string }> = [];
    for (const worker of workers) {
      worker.on("error", reject);
      worker.on("message", value => {
        if (value === "ready") {
          if (++ready === workers.length) for (const peer of workers) peer.postMessage("restore");
        } else {
          replies.push(value);
          if (replies.length === workers.length) resolve(replies);
        }
      });
    }
  });
  assert.equal(results.filter(result => result.code === "conflict").length, 1);
  const id = results.find(result => result.state === "pending")?.id;
  assert.ok(id);
  assert.equal(f.post(machine, "restore", { id }).id, id);
  assert.equal(f.events().filter(event => event.data.action === "restore").length, 1);
  assert.equal(f.reserved().diskGiB, size.diskGiB);
  assert.equal(f.beat().coldStorage.tasks.filter(task => task.phase === "restore-publish").length, 1);
});

test("cold request scopes and identities follow machine ownership and share lifecycle UUIDs", t => {
  const f = fixture(t), first = f.add(), second = f.add(), foreign = f.add(f.stranger.user!.id);
  f.beat();
  const readOnly = { ...f.owner, scopes: ["machines:read"] };
  refusal(() => f.post(first, "park", { id: randomUUID() }, readOnly), "forbidden", 403);
  const power = { id: randomUUID() }, deletion = { id: randomUUID() };
  f.route(`/v1/machines/${second}/power-off`, "POST", power);
  f.route(`/v1/machines/${foreign}/delete`, "POST", deletion, f.stranger);
  refusal(() => f.post(first, "park", power), "conflict");
  refusal(() => f.post(first, "park", deletion), "not_found", 404);
  const park = f.post(first, "park");
  assert.equal(f.status(first, park.id, readOnly).state, "pending");
  refusal(() => f.post(second, "park-abort", { id: randomUUID(), operationId: park.id }), "conflict");
  refusal(() => f.post(foreign, "park-abort", { id: randomUUID(), operationId: park.id }, f.stranger), "not_found", 404);
});

test("older ordinary receipts replay while parked and new device or preparation work is fenced", t => {
  const f = fixture(t), machine = f.add();
  f.beat();
  const power = { id: randomUUID() }, powerPath = `/v1/machines/${machine}/power-off`;
  f.route(powerPath, "POST", power);
  f.beat([], "ready", { [machine]: { state: "stopped", powerOffId: power.id } });
  const powerReceipt = f.route(powerPath, "POST", power);
  const capture = { id: randomUUID(), machineId: machine, name: "Before park" };
  f.route("/v1/images/captures", "POST", capture, operator);
  const preparationKey = "p".repeat(43);
  f.store.transaction(db => {
    db.prepare("UPDATE image_tasks SET state='failed',reserved_disk=0 WHERE id=?").run(capture.id);
    db.prepare("UPDATE machines SET preparation_hash=? WHERE id=?").run(legacyDigest(preparationKey), machine);
  });
  const captureReceipt = f.route("/v1/images/captures", "POST", capture, operator);
  f.park(machine);
  assert.deepEqual(f.route(powerPath, "POST", power), powerReceipt);
  assert.deepEqual(f.route("/v1/images/captures", "POST", capture, operator), captureReceipt);
  refusal(() => f.route(`/v1/machines/${machine}/operations`, "POST", { id: randomUUID(), action: "screenshot", arguments: {} }), "conflict");
  refusal(() => f.route(`/v1/machines/${machine}/prepared`, "POST", { state: "ready" }, f.owner, preparationKey), "conflict");
});

test("legacy machine migration preserves ordinary delivery and accounting before any cold operation", t => {
  const f = fixture(t, true);
  const inventory = f.route(`/v1/machines/${f.legacyId}`, "GET", {}, operator) as Record<string, unknown>;
  assert.equal(inventory.name, "Legacy VM");
  assert.equal(inventory.coldStorage, undefined);
  const entry = f.beat([], "legacy").machines.find(machine => machine.id === f.legacyId);
  assert.equal(entry?.desired, "stopped");
  assert.equal(entry?.coldStorageFence, undefined);
  assert.deepEqual(f.reserved(), { cpu: 0, memoryMiB: 0, diskGiB: size.diskGiB });
});

test("cold pins prevent physical consolidation and legacy promotion", t => {
  const f = fixture(t), machine = f.add();
  f.beat(); f.park(machine);
  const proposed = { ...f.offer, provider: "macos", runtimes: ["apple", "android"] };
  assert.throws(() => consolidateLocalRuntimes(f.store, f.host, [], proposed, () => undefined), /fenced for cold storage/);
  // Set up the preconditions of the legacy migration route without changing the existing cold pin.
  f.store.transaction(db => db.prepare("UPDATE hosts SET offer=?,enabled=0,seen=0 WHERE id=?")
    .run(JSON.stringify({ ...f.offer, provider: "android", templates: [] }), f.host));
  assert.throws(() => f.route(`/v1/hosts/${f.host}/promote-macos`, "POST",
    { credential: f.credential, replacementCredential: "r".repeat(43), offer: proposed }, operator, f.options.adminToken), /fenced for cold storage/);
});

test("park excludes lease members, warm devices, open sessions and pending power-off", t => {
  const f = fixture(t);
  const [leased, warm, open, powering] = Array.from({ length: 4 }, () => f.add()) as [string, string, string, string];
  f.beat();
  f.store.transaction(db => {
    db.exec("CREATE TABLE lease_members (machine TEXT); CREATE TABLE warm_devices (machine TEXT,hold TEXT,host TEXT,state TEXT,lease TEXT,origin TEXT);");
    db.prepare("INSERT INTO lease_members VALUES (?)").run(leased);
    db.prepare("INSERT INTO warm_devices VALUES (?,?,?,'ready',NULL,NULL)").run(warm, randomUUID(), f.host);
    db.prepare("INSERT INTO owner_display_sessions VALUES (?,?,?,?,?,?,?,'ready',1000,0,0,1000)")
      .run(randomUUID(), open, f.host, "binding", randomUUID(), "fixture-digest", "fixture-host-digest");
    db.prepare("INSERT INTO machine_power_offs VALUES (?,?,'queued',1000)").run(randomUUID(), powering);
  });
  for (const machine of [leased, warm, open, powering]) {
    assert.equal(f.detail(machine).capabilities.park, false);
    refusal(() => f.post(machine, "park"), [leased, warm].includes(machine) ? "capability_unsupported" : "conflict");
  }
});

test("cold custody prevents purge even when a host inspection lists it removable", t => {
  const f = fixture(t), machine = f.add();
  f.beat(); f.park(machine);
  const extras = { upkeep: { version: 1, platforms: [], idleStop: { defaultSeconds: null, templates: {} }, busy: [] } };
  const operations = `/v1/hosts/${f.host}/operations`, inspection = randomUUID();
  f.beat([], "ready", {}, f.host, extras);
  f.route(operations, "POST", { id: inspection, kind: "storage-inspect" }, operator);
  f.beat([], "ready", {}, f.host, { ...extras, hostOperationReports: {
    [inspection]: { state: "succeeded", result: { complete: true, entries: [{ name: machine, machineId: machine, removable: true }] } },
  } });
  refusal(() => f.route(operations, "POST", { id: randomUUID(), kind: "storage-purge", arguments: { inspection, entries: [machine] } }, operator), "storage_owner_exists");
});

test("cold events contain bounded metadata without credentials, object keys or local files", t => {
  const f = fixture(t), machine = f.add();
  f.beat();
  f.post(machine, "park");
  const upload = f.task(f.beat(), "park-upload");
  const remove = f.task(f.beat([receipt(upload, { ...uploaded, credential: "private-fixture-secret", objectKey: "objects/00000000", path: "/tmp/private-vm" })]), "park-remove");
  f.beat([receipt(remove, removed)]);
  abandon(f, machine, "store");
  const json = JSON.stringify(f.events());
  for (const secret of [f.credential, "private-fixture-secret", "objects/00000000", "/tmp/private-vm"]) assert.ok(!json.includes(secret));
  assert.ok(json.includes("possibleObjectPrefix"));
});

test("permanently deleted machines awaiting release do not hold host admission slots", t => {
  const f = fixture(t), deleted = f.add();
  f.beat(); f.park(deleted);
  f.post(deleted, "delete");
  const work = f.task(f.beat(), "parked-delete");
  f.beat([receipt(work, erased)]);
  for (let n = 0; n < 64; n++) assert.equal(f.post(f.add(), "park").state, "pending");
  refusal(() => f.post(f.add(), "park"), "cold_storage_unavailable", 503);
  assert.deepEqual(f.beat([receipt(work, {}, "released")]).coldStorage.acknowledged, accepted);
});
