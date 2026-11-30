import assert from "node:assert/strict";
import { randomUUID } from "node:crypto";
import { mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { test } from "node:test";
import type { TestContext } from "node:test";
import { CapacityLedger } from "../../src/capacity.ts";
import type { ColdArchivePin, ColdControllerHeartbeat, ColdWorkTask } from "../../src/cold-storage/contracts.ts";
import { COLD_MAX_DISK_GIB, parseColdActionStatus, parseColdControllerHeartbeat } from "../../src/cold-storage/contracts.ts";
import { ConsumerIdentities } from "../../src/consumers.ts";
import { MachineStore } from "../../src/control/machines.ts";
import { createModule as lifecycle } from "../../src/control/lifecycle.ts";
import { createModule as images } from "../../src/control/images.ts";
import { createModule as inference } from "../../src/control/inference.ts";
import { InfrastructureStore } from "../../src/control/infrastructure.ts";
import { Observability } from "../../src/control/observability.ts";
import { OwnerDisplaySessions } from "../../src/control/display-sessions.ts";
import { normalizeTemplate } from "../../src/control/templates.ts";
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

function fixture(t: TestContext) {
  const dir = mkdtempSync(join(tmpdir(), "canaveral-cold-controller-"));
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  let now = 1000;
  const store = new SqliteStore(join(dir, "controller.sqlite"), () => now);
  const options = { adminToken: "a".repeat(43), enrollmentToken: "e".repeat(43), controllerId: randomUUID() };
  const host = randomUUID(), storeId = randomUUID(), credential = "h".repeat(43), owner = user(), stranger = user();
  let machines = new MachineStore(store, options);
  const capacity = { cpu: 8, memoryMiB: 8192, diskGiB: 25 };
  const template = normalizeTemplate({ id: "linux", revision: "1", os: "linux", arch: "arm64", mode: "headless", minimum: size });
  const offer = { provider: "apple", name: "Fixture", capacity, templates: [template] };
  machines.enroll({ id: host, credential, offer }, options.enrollmentToken);
  const infrastructure = new InfrastructureStore(store), ledger = new CapacityLedger(store);
  const modules = [lifecycle(store, options), images(store, options), inference(store, options),
    new OwnerDisplaySessions(store, machines, () => owner), new OwnerDisplaySessions(store, machines, () => owner, true),
    new Observability(store, options, new ConsumerIdentities(store))];
  function route(path: string, method: "GET" | "POST" = "GET", body = {}, principal = owner) {
    const [pathname, query] = path.split("?");
    const req: ControlRequest = { method, path: pathname!, parts: pathname!.split("/").filter(Boolean),
      body, query: new URLSearchParams(query), token: "fixture", principal: () => principal };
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
  function beat(reports: unknown[] = [], cap: "ready" | "down" | "legacy" | "malformed" = "ready", ordinary = {}) {
    const reply = machines.heartbeat(host, credential, {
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
  return { store, host, owner, stranger, route, beat, task, add, post, status, detail, events, park, reserved, archiveBytes,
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
  refusal(() => f.post(machine, "abandon", { id: randomUUID(), confirmMachineId: machine, loss: "host" }, operator), "conflict");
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
  const ended = f.post(machine, "abandon", { id: randomUUID(), confirmMachineId: machine, loss: "host" }, operator);
  assert.equal(f.status(machine, pending.id).state, "abandoned");
  assert.equal(ended.state, "complete");
  assert.equal(f.events().find(event => event.requestId === ended.id).data.hostReceipt, false);
  assert.equal(f.reserved().diskGiB, 0);
});
