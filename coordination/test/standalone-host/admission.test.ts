import assert from "node:assert/strict";
import { createHash, randomUUID } from "node:crypto";
import { mkdirSync, mkdtempSync, realpathSync, renameSync, rmSync, unlinkSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { test } from "node:test";
import { DatabaseSync } from "node:sqlite";
import { MachineStore } from "../../src/control/machines.ts";
import { LocalAdmission } from "../../src/host/local-api/admission.ts";
import { ImageLibrary } from "../../src/host/images.ts";
import { releaseControllerReservation } from "../../src/host/local-api/reservations.ts";
import { SqliteStore } from "../../src/sqlite.ts";
import { ResourceDomains } from "../../src/resource-domains.ts";

const capacity = { cpu: 2, memoryMiB: 2048, diskGiB: 16 };
const zero = { cpu: 0, memoryMiB: 0, diskGiB: 0 };
const reservation = { cpu: 1, memoryMiB: 1024, diskGiB: 8 };

test("the public ID migration preserves existing native IDs, owner lookup and replay", t => {
  const state = mkdtempSync(join(realpathSync(tmpdir()), "canaveral-local-migration-"));
  t.after(() => rmSync(state, { recursive: true, force: true }));
  const id = randomUUID(), controller = randomUUID(), intent = { name: "existing" };
  const machine = { id, resources: reservation, ownerId: "owner" };
  new LocalAdmission(state, capacity).close();
  const old = new DatabaseSync(LocalAdmission.path(state));
  try {
    old.exec("DROP INDEX local_public_identity; ALTER TABLE admissions DROP COLUMN public_id");
    old.prepare("INSERT INTO admissions VALUES (?,'local','owner',?,?,'stopped',1,1024,8,1)")
      .run(id, JSON.stringify(intent), JSON.stringify(machine));
    old.prepare("INSERT INTO admissions VALUES (?,'controller',NULL,NULL,NULL,NULL,1,1024,8,0)").run(controller);
  } finally { old.close(); }
  const migrated = new LocalAdmission(state, capacity);
  try {
    const entry = migrated.read(id, "owner");
    assert.equal(entry?.id, id);
    assert.equal(entry?.publicId, id);
    assert.deepEqual(entry?.machine, machine);
    assert.equal(migrated.read(id, "other"), undefined);
    assert.equal(migrated.create(id, "owner", intent, () => assert.fail("existing ID must replay"), () => {}).created, false);
    assert.notEqual(migrated.create(id, "other", intent, () => ({ resources: reservation }), () => {}).entry.id, id);
    assert.equal(migrated.read(controller, "owner"), undefined);
  } finally { migrated.close(); }
});

test("uncertain installs pin only the owning target's artifact", t => {
  const state = mkdtempSync(join(realpathSync(tmpdir()), "canaveral-install-owner-"));
  const db = new LocalAdmission(state, capacity);
  t.after(() => { db.close(); rmSync(state, { recursive: true, force: true }); });
  const target = "machine:" + randomUUID(), artifact = randomUUID();
  const receipts = db.operationReceipts("owner", target);
  const { receipt } = receipts.admit({ id: randomUUID(), target, capability: "apps", operation: "install", body: { artifact } });
  receipts.settle(receipt.id, "unknown", { code: "helper_cancellation_uncertain" });
  assert.equal(db.hasUncertainInstall(target, artifact, "owner"), true);
  assert.equal(db.hasUncertainInstall(target, artifact, "other"), false);
});

test("local and controller admissions retain origin and capacity across uncertain work and restart", t => {
  const state = mkdtempSync(join(realpathSync(tmpdir()), "canaveral-admit-"));
  const id = randomUUID(), assigned = randomUUID(), blocked = randomUUID();
  let db = new LocalAdmission(state, capacity);
  t.after(() => { db.close(); rmSync(state, { recursive: true, force: true }); });
  const intent = { name: "fixture" }, prepare = () => ({ id, resources: reservation });
  assert.throws(() => db.create(id, "a", intent, prepare, () => { throw new Error("revoked"); }), /revoked/);
  assert.deepEqual(db.localReservation(), zero);
  const local = db.create(id, "a", intent, prepare, () => {});
  assert.equal(local.created, true);
  assert.equal(db.create(id, "a", intent, () => assert.fail("replay may not dispatch"), () => {}).created, false);
  assert.throws(() => db.create(id, "a", { name: "changed" }, prepare, () => {}), { status: 409 });
  assert.deepEqual(db.read(id, "a"), local.entry);
  assert.equal(db.read(id, "b"), undefined);
  const batch = [local.entry.id, assigned, blocked].map(id => ({ id, resources: reservation }));
  let result = db.admitController(batch, new Set());
  assert.deepEqual(result.accepted.map(machine => machine.id), [assigned]);
  assert.deepEqual(result.refused.map(machine => machine.id), [local.entry.id, blocked]);
  assert.throws(() => db.create(assigned, "a", intent, prepare, () => {}), { status: 409 });
  db.update({ ...local.entry, observed: "unknown" });
  db.close();
  db = new LocalAdmission(state, capacity);
  assert.deepEqual(db.localReservation(), reservation);
  assert.equal(db.read(id, "a")?.observed, "unknown");
  result = db.admitController([{ id: blocked, resources: reservation }], new Set([assigned]));
  assert.equal(result.accepted[0]?.id, blocked);
  db.update({ ...local.entry, observed: "deleted" });
  assert.deepEqual(db.localReservation(), zero);
  assert.equal(db.admitController([{ id: local.entry.id, resources: reservation }], new Set()).refused.length, 1, "cleanup must not confer controller origin");
});

test("authenticated heartbeat reservation reduces controller placement capacity, including an explicit clear", t => {
  const state = mkdtempSync(join(realpathSync(tmpdir()), "canaveral-placement-"));
  t.after(() => rmSync(state, { recursive: true, force: true }));
  const db = new SqliteStore(join(state, "controller.sqlite"), () => 10);
  const enrollmentToken = "e".repeat(43), credential = "h".repeat(43), host = randomUUID();
  const controller = new MachineStore(db, { adminToken: "a".repeat(43), enrollmentToken, controllerId: randomUUID() });
  const offer = { provider: "libvirt", name: "fixture", templates: [], capacity };
  controller.enroll({ id: host, offer, credential }, enrollmentToken);
  const remaining = () => db.transaction(sql => controller.remainingCapacity(sql, host));
  assert.deepEqual(remaining(), capacity);
  assert.throws(() => controller.heartbeat(host, credential, { offer, localReservation: { ...reservation, cpu: -1 } }), { status: 400 });
  controller.heartbeat(host, credential, { offer, localReservation: reservation });
  assert.deepEqual(remaining(), reservation);
  controller.heartbeat(host, credential, { offer });
  assert.deepEqual(remaining(), reservation);
  controller.heartbeat(host, credential, { offer, localReservation: zero });
  assert.deepEqual(remaining(), capacity);
  db.transaction(sql => {
    ResourceDomains.schema(sql);
    const domain = randomUUID();
    new ResourceDomains().define(sql, { id: domain, name: "fixture", capacity }, 10);
    sql.prepare("INSERT INTO physical_domains(host,domain) VALUES (?,?)").run(host, domain);
  });
  controller.heartbeat(host, credential, { offer, localReservation: reservation });
  assert.deepEqual(remaining(), reservation, "mapped placement also includes the local reservation");
});

test("shared legacy jobs and local reservations exclude each other across restarts", t => {
  const state = mkdtempSync(join(realpathSync(tmpdir()), "canaveral-jobs-"));
  const id = randomUUID();
  let db = new LocalAdmission(state, capacity);
  t.after(() => { db.close(); rmSync(state, { recursive: true, force: true }); });
  const create = () => db.create(id, "a", {}, () => ({ id, resources: reservation }), () => {});
  assert.ok(db.holdControllerWork("inference:fixture"));
  assert.ok(db.holdControllerWork("images:fixture"));
  db.close();
  db = new LocalAdmission(state, capacity);
  assert.throws(create, /Controller work holds/);
  db.releaseControllerWork("inference:fixture");
  assert.throws(create, /Controller work holds/);
  db.releaseControllerWork("images:fixture");
  assert.ok(create().created);
  assert.equal(db.holdControllerWork("images:other"), false);
});

test("missing controller reservations require explicit release and allow fresh controller admission", t => {
  const state = mkdtempSync(join(realpathSync(tmpdir()), "canaveral-missing-"));
  const db = new LocalAdmission(state, reservation), id = randomUUID(), other = randomUUID(), row = { id, resources: reservation };
  t.after(() => { db.close(); rmSync(state, { recursive: true, force: true }); });
  db.admitController([row], new Set());
  assert.equal(db.releaseMissingController(id), false);
  assert.deepEqual(db.admitController([{ id: other, resources: reservation }], new Set()).refused.map(row => row.id), [other]);
  assert.deepEqual(db.missingControllerIds(), [id]);
  assert.equal(db.controllerOwns(id), true);
  assert.equal(db.releaseMissingController(id), true);
  assert.equal(db.admitController([row], new Set()).accepted.length, 1);
  assert.throws(() => db.create(id, "a", {}, () => ({ id, resources: reservation }), () => {}), { status: 409 });
});

test("artifact quota leaves slots for a second local owner", t => {
  const state = mkdtempSync(join(realpathSync(tmpdir()), "canaveral-artifact-quota-"));
  const db = new LocalAdmission(state, { ...capacity, diskGiB: 256 });
  t.after(() => { db.close(); rmSync(state, { recursive: true, force: true }); });
  const reserve = (owner: string) => db.admitArtifact(randomUUID(), "machine:" + randomUUID(), owner, {}, {}, 1);
  for (let i = 0; i < 32; i++) reserve("first");
  assert.throws(() => reserve("first"), { status: 429 });
  for (const owner of ["second", "third", "fourth"]) for (let i = 0; i < 32; i++) reserve(owner);
  assert.throws(() => reserve("fifth"), { status: 429 });
});

test("offline reservation release needs both a missing assignment and runtime absence proof", async t => {
  const { releaseControllerReservation } = await import("../../src/host/local-api/reservations.ts");
  const { saveRecord, StateLock } = await import("../../src/runtime-process.ts");
  const state = mkdtempSync(join(realpathSync(tmpdir()), "canaveral-reservation-recovery-"));
  t.after(() => rmSync(state, { recursive: true, force: true }));
  const db = new LocalAdmission(state, capacity), id = randomUUID();
  const machine = { id, resources: reservation, template: { id: "fixture" } };
  db.admitController([machine], new Set());
  db.admitController([], new Set());
  db.close();
  saveRecord(join(state, "update-assignments.json"), { machines: [machine] });
  const config = { provider: "libvirt", templates: [], capacity }, lock = new StateLock(join(state, "host-runner.sqlite"));
  let proof = false;
  const provider = () => ({ kind: "libvirt", async reconcile() { return {}; }, async check() {},
    async assignmentGone(checked: string) { assert.equal(checked, id); return proof; },
  });
  const release = () => releaseControllerReservation(state, config, id, provider);
  try { await assert.rejects(release(), { code: "assignment_busy" }); } finally { lock.close(); }
  await assert.rejects(release(), /absence cannot be verified/);
  assert.deepEqual(LocalAdmission.listMissing(state), [id]);
  proof = true;
  await release();
  assert.deepEqual(LocalAdmission.listMissing(state), []);
});

test("upload reservation recovery requires a quiescent library without unbound bytes", async t => {
  const state = mkdtempSync(join(realpathSync(tmpdir()), "canaveral-upload-proof-"));
  t.after(() => rmSync(state, { recursive: true, force: true }));
  const db = new LocalAdmission(state, capacity), library = new ImageLibrary(state);
  const hold = "upload:" + randomUUID(), id = randomUUID();
  assert.ok(db.holdControllerWork(hold));
  db.close();
  const staged = join(library.root, randomUUID() + ".partial");
  const orphaned = join(library.root, "a".repeat(64) + ".raw");
  writeFileSync(staged, "interrupted upload");
  writeFileSync(orphaned, "publication without a manifest");
  const release = () => releaseControllerReservation(state, { capacity }, hold);
  await assert.rejects(release(), /absence cannot be verified/);
  unlinkSync(staged);
  await assert.rejects(release(), /absence cannot be verified/);
  assert.deepEqual(LocalAdmission.listMissing(state), [hold]);
  const blocked = new LocalAdmission(state, capacity);
  try { assert.throws(() => blocked.create(id, "owner", {}, () => ({ resources: reservation }), () => {}), /Controller work holds/); }
  finally { blocked.close(); }
  unlinkSync(orphaned);
  await release();
  assert.deepEqual(LocalAdmission.listMissing(state), []);
  const available = new LocalAdmission(state, capacity);
  try { assert.ok(available.create(id, "owner", {}, () => ({ resources: reservation }), () => {}).created); }
  finally { available.close(); }
});

test("upload recovery accepts unrelated quarantine but refuses its own quarantine and legacy job journal", async t => {
  const state = mkdtempSync(join(realpathSync(tmpdir()), "canaveral-upload-quarantine-"));
  t.after(() => rmSync(state, { recursive: true, force: true }));
  const db = new LocalAdmission(state, capacity), library = new ImageLibrary(state);
  const id = randomUUID(), quarantined = randomUUID(), legacy = randomUUID();
  const spec = { id: quarantined, name: "capture", os: "linux", arch: "amd64", mode: "headless", mediaType: "disk", format: "raw", minimum: reservation };
  await library.importStream(spec, { read: count => Buffer.alloc(count, 1) }, 512, () => true);
  renameSync(join(library.root, quarantined + ".json"), join(library.root, quarantined + ".quarantined"));
  for (const key of ["upload:" + id, "upload:" + quarantined, "images:" + legacy]) assert.ok(db.holdControllerWork(key));
  db.close();
  const legacyDir = join(state, "work", "images");
  mkdirSync(legacyDir, { recursive: true, mode: 0o700 });
  writeFileSync(join(legacyDir, legacy + ".json"), "{}", { mode: 0o600 });
  await releaseControllerReservation(state, { capacity }, "upload:" + id);
  for (const key of ["upload:" + quarantined, "images:" + legacy]) {
    await assert.rejects(releaseControllerReservation(state, { capacity }, key), /absence cannot be verified/);
  }
  assert.deepEqual(LocalAdmission.listMissing(state), ["images:" + legacy, "upload:" + quarantined]);
});

test("an uncertain upload publication retains its hold even after closing the staging file", async t => {
  const state = mkdtempSync(join(realpathSync(tmpdir()), "canaveral-upload-outcome-"));
  t.after(() => rmSync(state, { recursive: true, force: true }));
  const db = new LocalAdmission(state, capacity), library = new ImageLibrary(state);
  const id = randomUUID(), hold = "upload:" + id;
  const spec = { id, name: "base", os: "linux", arch: "amd64", mode: "headless", mediaType: "disk", format: "raw", minimum: reservation };
  const bytes = Buffer.alloc(512, 1);
  const orphaned = join(library.root, createHash("sha256").update(bytes).digest("hex") + ".raw");
  writeFileSync(orphaned, Buffer.alloc(bytes.length, 2), { mode: 0o600 });
  try {
    await assert.rejects(library.importStream(spec, { read: () => bytes }, bytes.length, () => true, {
      beforeScratch: () => assert.ok(db.holdControllerWork(hold, true)),
      scratchReleased: () => assert.fail("uncertain publication must retain capacity"),
    }), /checksum failed/);
    assert.deepEqual(LocalAdmission.listMissing(state), [hold]);
  } finally { db.close(); }
  await assert.rejects(releaseControllerReservation(state, { capacity }, hold), /absence cannot be verified/);
  unlinkSync(orphaned);
  await releaseControllerReservation(state, { capacity }, hold);
  assert.deepEqual(LocalAdmission.listMissing(state), []);
});
