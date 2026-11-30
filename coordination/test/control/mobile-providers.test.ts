import test from "node:test";
import assert from "node:assert/strict";
import * as fs from "node:fs";
import * as path from "node:path";
import { randomUUID } from "node:crypto";
import { assignmentFingerprint } from "../../src/runtime-process.ts";
import { digest, operationRequest, readJson, saveJson } from "../../src/providers/mobile.ts";

import { androidFixture, iosFixture } from "./mobile-provider-fixture.ts";

test("Android creates a private AVD once, applies disk sizing and records exact launch identity", async t => {
  const f = androidFixture(t);
  assert.equal((await f.provider.reconcile(f.machine, f.image, f.root)).state, "starting");
  const storage = f.provider.storage(f.machine, f.image), launch = readJson(path.join(storage, "launch.json"))!;
  assert.equal(launch.version, 2); assert.equal(launch.machineId, f.machine.id); assert.equal(launch.fingerprint, digest(f.provider.binding(f.machine, f.image)));
  assert.deepEqual(launch.argv, f.provider.launchArguments(f.machine, 5554));
  assert.match(fs.readFileSync(path.join(storage, "device.avd", "config.ini"), "utf8"), /disk.dataPartition.size=8G/);
  await f.provider.reconcile(f.machine, f.image, f.root); assert.equal(f.spawned, 1);
  assert.equal(f.calls.filter(c => c.includes("create")).length, 1); assert.ok(f.calls.every(c => !c.includes("--force")));
  assert.equal(f.provider.environment().ANDROID_AVD_HOME, path.join(f.root, "storage", "avds"));
});

test("Android refuses foreign/offline serials and contradictory immutable launch arguments", async t => {
  const f = androidFixture(t); await f.provider.reconcile(f.machine, f.image, f.root); f.setDevices({ "emulator-5554": "device" }); f.setName("personal-phone");
  await assert.rejects(f.provider.reconcile(f.machine, f.image, f.root), /another AVD/);
  f.setDevices({ "emulator-5554": "offline" }); const before = f.calls.length; await assert.rejects(f.provider.reconcile(f.machine, f.image, f.root), /offline/); assert.equal(f.calls.length, before + 1);
  const storage = f.provider.storage(f.machine, f.image), launch = readJson(path.join(storage, "launch.json"))!; saveJson(path.join(storage, "launch.json"), { ...launch, argv: ["foreign"] });
  await assert.rejects(f.provider.reconcile(f.machine, f.image, f.root), /contradictory/);
});

test("Android uncertain launch and failed shutdown never relaunch or release reservations", async t => {
  const f = androidFixture(t); await f.provider.reconcile(f.machine, f.image, f.root);
  const storage = f.provider.storage(f.machine, f.image), launch = readJson(path.join(storage, "launch.json"))!; saveJson(path.join(storage, "launch.json"), { ...launch, startedAt: 0 });
  assert.equal((await f.provider.reconcile(f.machine, f.image, f.root)).state, "unknown"); assert.equal(f.spawned, 1);
  f.setDevices({ "emulator-5554": "device" }); f.failShutdown();
  await assert.rejects(f.provider.reconcile({ ...f.machine, desired: "stopped" }, f.image, f.root));
  f.setDevices({}); f.setStopped(); assert.equal((await f.provider.reconcile({ ...f.machine, desired: "stopped" }, f.image, f.root)).state, "unknown"); assert.ok(fs.existsSync(path.join(storage, "launch.json")));
});

test("Android deletion requires owned registration and positive stop, preserves neighbors and replays", async t => {
  const f = androidFixture(t);
  await f.provider.reconcile(f.machine, f.image, f.root);
  const machine = { ...f.machine, desired: "stopped" }, request = randomUUID();
  saveJson(path.join(f.root, "assignment.json"), { fingerprint: assignmentFingerprint(machine) });
  const storage = f.provider.storage(machine, f.image), registry = f.provider.environment().ANDROID_AVD_HOME!;
  const ini = path.join(registry, f.provider.name(machine) + ".ini"), neighbor = path.join(registry, "other.ini");
  fs.writeFileSync(neighbor, "untouched");
  fs.writeFileSync(ini, "path=/foreign/device.avd");
  f.setDevices({ "emulator-5554": "device" });
  const remove = () => f.provider.removeOwnedStorage(machine, f.image, f.root, request);
  await assert.rejects(remove(), /stop is unconfirmed/);
  await assert.rejects(remove(), /stop is unconfirmed/);
  f.setStopped();
  await assert.rejects(remove(), /registration points outside/);
  assert.ok(fs.existsSync(storage));
  fs.writeFileSync(ini, "path=" + path.join(storage, "device.avd"));
  const receipt = await remove();
  assert.equal(receipt.state, "complete");
  assert.deepEqual(await remove(), receipt);
  assert.equal(fs.existsSync(storage), false);
  assert.equal(fs.existsSync(ini), false);
  assert.equal(fs.readFileSync(neighbor, "utf8"), "untouched");
});

test("Android acknowledged stop waits for child exit, preserves data and reuses its AVD", async t => {
  const f = androidFixture(t); await f.provider.reconcile(f.machine, f.image, f.root); f.setDevices({ "emulator-5554": "device" });
  const storage = f.provider.storage(f.machine, f.image); fs.writeFileSync(path.join(storage, "keep-app-data"), "keep");
  assert.equal((await f.provider.reconcile({ ...f.machine, desired: "stopped" }, f.image, f.root)).state, "stopping");
  assert.equal((await f.provider.reconcile({ ...f.machine, desired: "stopped" }, f.image, f.root)).state, "stopping");
  f.setStopped(); assert.equal((await f.provider.reconcile({ ...f.machine, desired: "stopped" }, f.image, f.root)).state, "stopped"); assert.equal(fs.readFileSync(path.join(storage, "keep-app-data"), "utf8"), "keep");
  await f.provider.reconcile(f.machine, f.image, f.root); assert.equal(f.calls.filter(c => c.includes("create")).length, 1);
});

test("Android port reservation excludes other assignments and literal guest shell input stays quoted", async t => {
  const f = androidFixture(t), other = { ...f.machine, id: randomUUID() };
  await f.provider.reconcile(f.machine, f.image, f.root); await f.provider.reconcile(other, f.image, f.root);
  assert.equal(readJson(path.join(f.provider.storage(other, f.image), "endpoint.json"))!.port, 5556);
  f.setDevices({ "emulator-5554": "device" });
  const request = operationRequest({ id: randomUUID(), action: "shell", arguments: { argv: ["echo", "a';$(touch sentinel)"] } });
  await f.provider.control(f.machine, f.image, f.root, request);
  assert.equal(f.calls.at(-1)!.at(-1), "'echo' 'a'\"'\"';$(touch sentinel)'");
  assert.ok(!f.calls.some(c => c.includes("kill-server") || c.includes("-a")));
});

test("mobile maintenance distinguishes stopped uncreated devices from uncertain creation", async t => {
  const android = androidFixture(t), ios = iosFixture(t);
  for (const [f, intent] of [[android, "avd-create-started.json"], [ios, "create-started.json"]] as const) {
    f.machine.desired = "stopped";
    assert.equal((await f.provider.reconcile(f.machine, f.image, f.root)).state, "stopped");
    assert.equal(await f.provider.maintenanceStorage(f.machine, f.image), "notMaterialized");
    const storage = f.provider.storage(f.machine, f.image);
    saveJson(path.join(storage, intent), {});
    assert.equal(await f.provider.maintenanceStorage(f.machine, f.image), "unknown");
    fs.rmSync(storage, { recursive: true });
    assert.equal(await f.provider.maintenanceStorage(f.machine, f.image), "absent");
  }
});

test("iOS create, boot, control and shutdown always target the same saved UDID", async t => {
  const f = iosFixture(t); assert.equal((await f.provider.reconcile(f.machine, f.image, f.root)).state, "running");
  assert.ok(f.calls.some(c => c.argv.slice(-2).join(" ") === "boot " + f.udid));
  await f.provider.control(f.machine, f.image, f.root, operationRequest({ id: randomUUID(), action: "text", arguments: { text: "--udid personal ;$(touch sentinel)" } }));
  assert.deepEqual(f.calls.at(-1)!.argv.slice(-4), ["--udid", f.udid.toUpperCase(), "--", "--udid personal ;$(touch sentinel)"]);
  assert.equal((await f.provider.reconcile({ ...f.machine, desired: "stopped" }, f.image, f.root)).state, "stopping");
  assert.equal((await f.provider.reconcile({ ...f.machine, desired: "stopped" }, f.image, f.root)).state, "stopped");
  assert.equal(readJson(path.join(f.provider.storage(f.machine, f.image), "simulator.json"))!.udid, f.udid);
});

test("iOS never adopts foreign names, lost creates, replaced UDIDs or altered runtime identities", async t => {
  const f = iosFixture(t); f.setInventory([f.device]); await assert.rejects(f.provider.reconcile(f.machine, f.image, f.root), /without an owner receipt/); assert.ok(!f.calls.some(c => c.argv.includes("create")));
  f.setInventory([]); f.loseCreate(); await assert.rejects(f.provider.reconcile(f.machine, f.image, f.root));
  const createCount = f.calls.filter(c => c.argv.includes("create")).length;
  await assert.rejects(f.provider.reconcile(f.machine, f.image, f.root), /uncertain/); assert.equal(f.calls.filter(c => c.argv.includes("create")).length, createCount);
  const storage = f.provider.storage(f.machine, f.image); saveJson(path.join(storage, "simulator.json"), { udid: f.udid, fingerprint: digest(f.provider.binding(f.machine, f.image)) });
  f.setInventory([{ ...f.device, name: "personal" }]); await assert.rejects(f.provider.owned(f.machine, f.image, storage), /differs/);
  f.setInventory([{ ...f.device, udid: randomUUID() }]); await assert.rejects(f.provider.owned(f.machine, f.image, storage), /missing/);
});

test("iOS rejects container traversal before file adapter access", async t => {
  const f = iosFixture(t); await f.provider.reconcile(f.machine, f.image, f.root);
  for (const value of ["../../secret", "/etc/passwd", "a/../secret"]) await assert.rejects(f.provider.control(f.machine, f.image, f.root, operationRequest({ id: randomUUID(), action: "pull", arguments: { app: "com.example.app", path: value } })), /relative/);
});

test("iOS removal erases only the assigned UDID and storage and replays completion", async t => {
  const f = iosFixture(t), id = randomUUID();
  await f.provider.reconcile(f.machine, f.image, f.root);
  const neighbor = { ...f.device, udid: randomUUID(), name: "personal" };
  f.setInventory([neighbor, f.device]);
  const other = f.provider.storage({ ...f.machine, id: randomUUID() }, f.image);
  const remove = () => f.provider.removeOwnedStorage(f.machine, f.image, f.root, id);
  assert.equal((await remove()).state, "complete");
  assert.equal((await remove()).state, "complete");
  assert.deepEqual(f.calls.filter(c => c.argv.includes("delete")).map(c => c.argv.at(-1)), [f.udid]);
  assert.equal(fs.existsSync(path.join(f.root, "storage", String(f.machine.id))), false);
  assert.ok(fs.existsSync(path.join(other, "canaveral-owner.json")));
  assert.deepEqual((await f.provider.inventory()).map(entry => entry.device.udid), [neighbor.udid]);
});

test("iOS removal preserves an uncertain create without deleting by name", async t => {
  const f = iosFixture(t); f.loseCreate();
  await assert.rejects(f.provider.reconcile(f.machine, f.image, f.root));
  await assert.rejects(f.provider.removeOwnedStorage(f.machine, f.image, f.root, randomUUID()), /creation outcome/);
  assert.ok(!f.calls.some(c => c.argv.includes("delete")));
  assert.ok(fs.existsSync(path.join(f.root, "storage", String(f.machine.id), "create-started.json")));
});

test("iOS lost delete response waits for absence without repeating the command", async t => {
  const f = iosFixture(t), id = randomUUID();
  await f.provider.reconcile(f.machine, f.image, f.root);
  const simctl = f.provider.simctl.bind(f.provider);
  let attempts = 0;
  f.provider.simctl = async (args, options) => {
    if (args[0] === "delete") { attempts++; throw new Error("lost delete response"); }
    return simctl(args, options);
  };
  const remove = () => f.provider.removeOwnedStorage(f.machine, f.image, f.root, id);
  await assert.rejects(remove(), /lost delete/);
  await assert.rejects(remove(), /unconfirmed/);
  f.setInventory([]);
  assert.equal((await remove()).state, "complete");
  assert.equal(attempts, 1);
});

test("Android stop proceeds while an owned PTY close fails", async t => {
  const f = androidFixture(t), closing = Promise.withResolvers<void>();
  void closing.promise.catch(() => {});

  let closeCalls = 0;
  f.transport.shells = { async open() { return {
    async read() { return {}; }, async write() { return {}; }, async resize() { return {}; },
    close() { closeCalls++; return closing.promise; },
  }; } };
  const machine = { ...f.machine, ownerId: randomUUID() };
  await f.provider.reconcile(machine, f.image, f.root);
  f.setDevices({ "emulator-5554": "device" });
  const open = operationRequest({ id: randomUUID(), action: "shell-open", arguments: { session: randomUUID() } });
  await f.provider.ownerShellControl(machine, f.image, f.root, open);
  const stopping = { ...machine, desired: "stopped" };
  const work = f.provider.reconcile(stopping, f.image, f.root);
  closing.reject(new Error("PTY close unconfirmed"));
  assert.equal((await work).state, "stopping");
  assert.equal(f.calls.filter(argv => argv.slice(-2).join(" ") === "emu kill").length, 1);
  f.setStopped();
  assert.equal((await f.provider.reconcile(stopping, f.image, f.root)).state, "stopped");
  assert.equal(closeCalls, 1);
});

test("Android retires the old terminal boot on verified exit before an immediate restart", async t => {
  const f = androidFixture(t), machine = { ...f.machine, ownerId: randomUUID() };
  let opens = 0, closeAttempts = 0, verified = 0;
  f.transport.shells = { async open() {
    opens++;
    return {
      async read() { return {}; }, async write() { return {}; }, async resize() { return {}; },
      async close() { closeAttempts++; throw new Error("PTY close unconfirmed"); },
    };
  } };
  await f.provider.reconcile(machine, f.image, f.root);
  f.setDevices({ "emulator-5554": "device" });
  const boot = f.provider.displayEpoch(machine, f.image);
  assert.equal(typeof boot?.identity, "string");
  const unwatch = f.provider.watchTerminalStop(String(boot!.identity), () => { verified++; });
  t.after(unwatch);
  const job = operationRequest({ id: randomUUID(), action: "shell-open", arguments: { session: randomUUID() } });
  await f.provider.ownerShellControl(machine, f.image, f.root, job);
  assert.equal((await f.provider.reconcile({ ...machine, desired: "stopped" }, f.image, f.root)).state, "stopping");
  assert.equal(closeAttempts, 1);
  assert.equal(verified, 0, "sending stop and losing the PTY close acknowledgement proves no exit");
  f.setStopped();
  assert.equal((await f.provider.reconcile(machine, f.image, f.root)).state, "starting");
  assert.equal(verified, 1);
  assert.equal(f.spawned, 2);
  f.setDevices({ "emulator-5554": "device" });
  await f.provider.ownerShellControl(machine, f.image, f.root, job);
  assert.equal(opens, 2, "the same private identity opens a new PTY instead of finding the failed old close");
});
