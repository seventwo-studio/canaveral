import assert from "node:assert/strict";
import { createHash, randomUUID } from "node:crypto";
import { copyFile, link, lstat, mkdir, mkdtemp, open, readFile, realpath, rename, rm, symlink, writeFile } from "node:fs/promises";
import { createReadStream, existsSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { setTimeout as yieldToIO } from "node:timers/promises";
import { test } from "node:test";
import type { TestContext } from "node:test";
import { HostRunner } from "../src/host.ts";
import type { HostConfig, HostDependencies } from "../src/host.ts";
import { normalizeOperatorTemplate } from "../src/control/templates.ts";
import { AppleProvider, legacyDigest } from "../src/providers/apple.ts";
import { guestMAC } from "../src/providers/guest-tls.ts";
import { assignmentFingerprint, readRecord, saveRecord } from "../src/runtime-process.ts";
import type { RecordValue } from "../src/runtime-process.ts";
import { archivePrefix } from "../src/cold-storage/archive.ts";
import { openColdStore } from "../src/cold-storage/store.ts";
import type { ColdStore, ColdHostHeartbeat, ColdWorkBinding, ColdWorkReport } from "../src/cold-storage/contracts.ts";

const GiB = 1024 ** 3;
const boot = 1_800_000_000;
const leafs = ["canaveral-owner.json", "apple-prepare.json", "seed.json", "cloud-init.iso"];
const nativeLeafs = ["machine.json", "native-prepared", "efi.bin", "identity.bin", "cloud-init.iso"];
const assignmentLeafs = ["assignment.json", "preparation.json", "access-token.json", "ssh_host_ed25519_key", "ssh_host_ed25519_key.pub"];

async function fixture(t: TestContext, options: { configured?: boolean; supported?: boolean; configFile?: boolean } = {}) {
  const root = await mkdtemp(join(await realpath(tmpdir()), "canaveral-cold-host-"));
  const state = join(root, "state"), storageRoot = join(root, "storage"), storeRoot = join(root, "store");
  const machineId = randomUUID(), hostId = randomUUID(), storeId = randomUUID(), archiveId = randomUUID();
  const storage = join(storageRoot, machineId), native = join(storage, machineId.toUpperCase()), assignment = join(state, "machines", machineId);
  const supported = options.supported !== false;
  const image = { id: "fixture", revision: "1", os: "linux", arch: "arm64", mode: "headless", minimum: { cpu: 1, memoryMiB: 1024, diskGiB: 1 }, image: join(root, "base.raw") };
  const machine = { id: machineId, templateId: image.id, template: normalizeOperatorTemplate(image), resources: image.minimum, name: "Fixture", desired: "stopped", observed: "stopped" };
  const stopped = (generation: number) => ({ ...machine, coldStorageFence: { generation } });
  const fingerprint = assignmentFingerprint(machine);
  const base: ColdWorkBinding = { machineId, hostId, storeId, requestId: archiveId, archiveId, generation: 1, assignmentSha256: fingerprint };
  const upload = { ...base, phase: "park-upload", formatVersion: 1, machine: {
    machineId, hostId, assignmentSha256: fingerprint, diskGiB: 1, name: machine.name, ownerId: null,
    template: { id: image.id, revision: image.revision, arch: image.arch },
  } } as const;

  await Promise.all([native, assignment, storeRoot].map(path => mkdir(path, { mode: 0o700, recursive: true })));
  saveRecord(join(state, "identity.json"), { id: hostId, credential: "a".repeat(43), orchestrator: "http://127.0.0.1:1" });
  saveRecord(join(storeRoot, ".canaveral-cold-store.json"), { version: 1, storeId });
  saveRecord(join(storage, "canaveral-owner.json"), { fingerprint });
  saveRecord(join(storage, "apple-prepare.json"), { fingerprint, request: {
    id: machineId, os: "linux", cpu: 1, memoryMiB: 1024, diskGiB: 1, directory: storage, seedISO: join(storage, "cloud-init.iso"),
  } });
  saveRecord(join(storage, "seed.json"), { fingerprint: legacyDigest("fixture seed") });
  await writeFile(join(storage, "cloud-init.iso"), Buffer.alloc(32768, 0x61), { mode: 0o600 });
  await copyFile(join(storage, "cloud-init.iso"), join(native, "cloud-init.iso"));
  saveRecord(join(native, "machine.json"), { id: machineId.toUpperCase(), name: machine.name, os: "linux", mode: "server",
    cpuCount: 1, memoryGiB: 1, diskGiB: 1, installation: "ready", macAddress: guestMAC(machineId) });
  await writeFile(join(native, "native-prepared"), "prepared\n");
  await writeFile(join(native, "efi.bin"), "efi fixture", { mode: 0o640 });
  await writeFile(join(native, "identity.bin"), "identity fixture", { mode: 0o600 });
  const disk = await open(join(native, "disk.img"), "wx", 0o600);
  try {
    await disk.write(Buffer.from("first extent"), 0, 12, 0);
    await disk.write(Buffer.from("last extent"), 0, 11, GiB - 4096);
    await disk.truncate(GiB);
  } finally { await disk.close(); }
  saveRecord(join(native, "runner-launch.json"), { attemptedAt: boot });
  saveRecord(join(native, "status.json"), { phase: "Stopped", pid: 9876, updatedAt: boot - 978307200 + 1 });
  for (const name of ["runner.log", "runtime.lock"]) await writeFile(join(native, name), "", { mode: 0o600 });
  saveRecord(join(assignment, "assignment.json"), { fingerprint });
  saveRecord(join(assignment, "preparation.json"), { token: "p".repeat(43) });
  saveRecord(join(assignment, "access-token.json"), { token: "t".repeat(43) });
  saveRecord(join(assignment, "apple-boot-request.json"), { machineId, fingerprint, attemptedAt: boot });
  await writeFile(join(assignment, "ssh_host_ed25519_key"), "-----BEGIN OPENSSH PRIVATE KEY-----\nfixture\n");
  await writeFile(join(assignment, "ssh_host_ed25519_key.pub"), "ssh-ed25519 YWJj fixture\n");
  for (const name of ["provider.lock", "preparation-timing.json", "known_hosts"]) await writeFile(join(assignment, name), "", { mode: 0o600 });

  const config: HostConfig = { url: "http://127.0.0.1:1", stateDir: state, name: "fixture", provider: supported ? "apple" : "libvirt",
    storage: storageRoot, templates: [image], capacity: { cpu: 4, memoryMiB: 4096, diskGiB: 16 },
    ...(options.configured !== false ? { coldStorage: { kind: "directory", root: storeRoot, storeId } } : {}) };
  const configFile = join(root, "host.json"), credentialsFile = join(root, "credentials.json");
  if (options.configFile) {
    config.coldStorageConfigFile = configFile;
    saveRecord(configFile, { coldStorage: config.coldStorage });
  }
  const clock = { mono: 10, now() { return this.mono; }, wall() { return boot + this.mono; }, suspendAware: true };
  const runners: HostRunner[] = [];
  t.after(async () => {
    try { for (const runner of runners) await runner.close(); }
    finally { await fixtureStore.close?.(); await rm(root, { recursive: true, force: true }); }
  });
  const fixtureStore = await openColdStore({ kind: "directory", root: storeRoot, storeId },
    { hostId, stateDirectory: state, workingStorage: storageRoot, sameDevice: () => false });
  let response: RecordValue = { machines: [] }, sent: ColdHostHeartbeat | undefined, calls = 0, puts = 0, preflightCount = 0, closureCount = 0;
  let probeFails = false;
  let afterCommand: ((mode: string, path: string) => void) | undefined;
  let afterPut: (() => void | Promise<void>) | undefined;
  let afterDelete: (() => void | Promise<void>) | undefined;
  const store: ColdStore = {
    storeId, head: fixtureStore.head.bind(fixtureStore), list: fixtureStore.list.bind(fixtureStore), get: fixtureStore.get.bind(fixtureStore),
    async delete(...args) { await fixtureStore.delete(...args); await afterDelete?.(); },
    async put(...args) { puts++; await fixtureStore.put(...args); await afterPut?.(); },
    async preflight(signal) { preflightCount++; if (probeFails) throw new Error("Offline fixture"); await fixtureStore.preflight(signal); },
  };
  const apple = new AppleProvider({
    storage: storageRoot, templates: [image], runner: join(root, "unused-runner"), nativeHelper: join(root, "fixture-removal-helper"),
    withFileLock: async (_path: string, call: () => Promise<unknown>) => call(),
    withRuntimeLock: async (_path: string, call: () => Promise<unknown>) => call(),
    probeCommand: async () => ({ exitCode: 1, stdout: "", stderr: "" }),
    processAbsent: (pid: number) => pid === 9876,
    command: async (argv: string[]) => {
      const [, mode, parent, dev, ino, name, dirDev, dirIno, ownerHex, dest] = argv;
      const path = join(parent!, name!);
      assert.equal(dirname(path), parent);
      const parentStat = await lstat(parent!, { bigint: true }), dirStat = await lstat(path, { bigint: true });
      assert.deepEqual([String(parentStat.dev), String(parentStat.ino), String(dirStat.dev), String(dirStat.ino)], [dev, ino, dirDev, dirIno]);
      if (mode!.startsWith("quarantine")) {
        const marker = mode === "quarantine-assignment" ? "assignment.json" : "canaveral-owner.json";
        assert.equal((await readFile(join(path, marker))).toString("hex"), ownerHex);
        assert.equal(existsSync(join(parent!, dest!)), false);
        await rename(path, join(parent!, dest!));
      } else {
        assert.equal(mode, "erase");
        await rm(path, { recursive: true });
      }
      afterCommand?.(mode!, path);
      return "";
    },
  }, state);
  apple.reconcile = async current => { calls++; return { state: current.desired }; };
  const dependencies: HostDependencies = { clock, platform: "darwin",
    providerFactory: () => supported ? apple : { kind: "libvirt", check: async () => ({}), reconcile: apple.reconcile },
    openColdStore: async () => ({ ...store, close: async () => { closureCount++; } }), log: message => { if (process.env.COLD_FIXTURE_TRACE) console.error(message); },
    transport: { request: async (_method, _path, body) => {
      sent = body.coldStorage as ColdHostHeartbeat | undefined;
      const result = response;
      if (response.coldStorage) response = { ...response, coldStorage: { ...(response.coldStorage as RecordValue), acknowledged: [] } };
      return result;
    } },
  };
  async function restart() {
    await runners.at(-1)?.close();
    const runner = new HostRunner(config, dependencies);
    runners.push(runner);
    await runner.initializeProviders();
    await runner.connect();
    return runner;
  }
  let runner = await restart();
  function reply(machines: RecordValue[] = [], tasks: unknown[] = [], acknowledged: unknown[] = []) {
    response = { machines, coldStorage: { protocolVersion: 1, tasks, acknowledged } };
  }
  async function nextReport(predicate: (report: ColdWorkReport) => boolean): Promise<ColdWorkReport> {
    while (!t.signal.aborted) {
      await runner.step();
      await runner.poll();
      const report = sent?.reports.find(predicate);
      if (report) return report;
      await yieldToIO(10, undefined, { signal: t.signal });
    }
    throw t.signal.reason;
  }
  async function ready() {
    reply();
    do { await runner.poll(); await yieldToIO(10, undefined, { signal: t.signal }); } while (!sent?.capability?.ready);
  }
  function ack(report: ColdWorkReport, machines: RecordValue[], tasks: unknown[] = [], status = "accepted") {
    const reportIndex = sent?.reports.findIndex(value => JSON.stringify(report) === JSON.stringify(value));
    assert.ok(reportIndex !== undefined && reportIndex >= 0);
    reply(machines, tasks, [{ reportIndex, status, ...(status === "rejected" ? { code: "cold_report_stale" } : {}) }]);
  }
  return { root, state, machine, archiveId, base, upload, configFile, credentialsFile, stopped, storage, native, assignment, store, clock, ready, nextReport, ack, reply,
    get runner() { return runner; }, get sent() { return sent; }, get puts() { return puts; }, get calls() { return calls; },
    get probes() { return preflightCount; }, get closures() { return closureCount; }, set probeFails(value: boolean) { probeFails = value; },
    set afterCommand(value: typeof afterCommand) { afterCommand = value; }, set afterPut(value: typeof afterPut) { afterPut = value; },
    set afterDelete(value: typeof afterDelete) { afterDelete = value; }, offline: () => { response = { machines: [] }; },
    restart: async () => { runner = await restart(); },
  };
}

const complete = (phase: ColdWorkReport["phase"]) => (report: ColdWorkReport) => report.phase === phase && report.state === "complete";
const blocked = (code: string) => (report: ColdWorkReport) => report.state === "blocked" && report.code === code;

async function digestFile(path: string): Promise<string> {
  const hash = createHash("sha256");
  for await (const chunk of createReadStream(path)) hash.update(chunk);
  return hash.digest("hex");
}

async function uploadMachine(f: Awaited<ReturnType<typeof fixture>>) {
  await f.ready();
  f.reply([f.stopped(1)], [f.upload]);
  const pin = await f.nextReport(complete("park-upload"));
  assert.ok(pin.phase === "park-upload" && pin.state === "complete");
  return pin;
}

const timeout = { timeout: 90_000 };

test("park, replay, remove through quarantine, restore sparse files and release", timeout, async t => {
  const f = await fixture(t);
  const paths = [...leafs.map(name => join(f.storage, name)), ...nativeLeafs.map(name => join(f.native, name)), ...assignmentLeafs.map(name => join(f.assignment, name))];
  const before = await Promise.all(paths.map(async path => ({ bytes: await readFile(path), mode: (await lstat(path)).mode & 0o777 })));
  const diskPath = join(f.native, "disk.img"), diskPin = await digestFile(diskPath);
  const pin = await uploadMachine(f);
  await f.restart();
  await f.ready();
  assert.deepEqual(f.sent?.reports, [pin]);
  const remove = { ...f.base, phase: "park-remove", archive: pin.archive };
  f.ack(pin, [f.stopped(1)], [remove]);
  await f.runner.poll();

  f.afterCommand = mode => { if (mode === "quarantine") throw new Error("Simulated interruption after native rename"); };
  const interrupted = await f.nextReport(blocked("cold_operation_uncertain"));
  assert.equal(interrupted.phase, "park-remove");
  assert.equal(existsSync(f.storage), false);
  assert.equal(existsSync(f.assignment), true);
  await f.restart();
  f.afterCommand = undefined;
  f.offline();
  await f.runner.poll();
  await f.runner.step();
  assert.equal(f.calls, 0);
  assert.throws(() => f.runner.context(f.machine), /fence/);
  await f.ready();
  f.ack(interrupted, [f.stopped(1)], [remove]);
  const removed = await f.nextReport(complete("park-remove"));
  assert.equal(existsSync(f.storage), false);
  assert.equal(existsSync(f.assignment), false);

  const offloaded = await f.runner.inspectStorage();
  assert.deepEqual(offloaded?.entries, []);
  const restore = { ...f.base, requestId: randomUUID(), generation: 2, phase: "restore-publish", archive: pin.archive };
  f.ack(removed, [f.stopped(2)], [restore]);
  const published = await f.nextReport(complete("restore-publish"));
  for (const [i, path] of paths.entries()) {
    assert.deepEqual(await readFile(path), before[i]!.bytes);
    assert.equal((await lstat(path)).mode & 0o777, before[i]!.mode);
  }
  assert.equal(await digestFile(diskPath), diskPin);
  const stat = await lstat(diskPath);
  assert.equal(stat.size, GiB);
  assert.ok(stat.blocks * 512 < GiB / 4, "restored disk stays sparse");
  const disk = await open(join(f.native, "disk.img"));
  try {
    for (const [offset, expected] of [[0, "first extent"], [GiB - 4096, "last extent"]] as const) {
      const buffer = Buffer.alloc(expected.length);
      await disk.read(buffer, 0, buffer.length, offset);
      assert.equal(buffer.toString(), expected);
    }
    const hole = Buffer.alloc(4096, 1);
    await disk.read(hole, 0, hole.length, GiB / 2);
    assert.ok(hole.every(value => !value));
  } finally { await disk.close(); }

  const cleanup = { ...restore, phase: "restore-delete" };
  f.ack(published, [f.stopped(2)], [cleanup]);
  f.afterDelete = () => { throw new Error("Lost delete reply"); };
  const lostDelete = await f.nextReport(report => report.phase === "restore-delete" && report.state === "retrying");
  f.afterDelete = undefined;
  await f.restart();
  await f.ready();
  f.ack(lostDelete, [f.stopped(2)], [cleanup]);
  const deleted = await f.nextReport(complete("restore-delete"));
  assert.ok(deleted.phase === "restore-delete" && deleted.state === "complete" && deleted.archiveDeleted);
  assert.deepEqual((await f.store.list(archivePrefix(f.base))).keys, []);
  f.ack(deleted, [f.stopped(2)]);
  const released = await f.nextReport(report => report.state === "released");
  await f.restart();
  await f.ready();
  assert.deepEqual(f.sent?.reports, [released]);
  assert.throws(() => f.runner.context(f.machine), /fence/);
  f.ack(released, [f.machine]);
  await f.runner.poll();
  assert.equal(f.runner.context(f.machine).folder, f.assignment);
});

for (const kind of ["unknown", "symbolic link", "hard link", "pending boot", "unsupported"] as const) {
  test(`cold upload refuses ${kind} before writing an archive`, timeout, async t => {
    const f = await fixture(t, { supported: kind !== "unsupported" });
    if (kind === "unknown") await writeFile(join(f.native, "other"), "extra");
    if (kind === "symbolic link") {
      await rename(join(f.native, "efi.bin"), join(f.root, "efi.bin"));
      await symlink(join(f.root, "efi.bin"), join(f.native, "efi.bin"));
    }
    if (kind === "hard link") await link(join(f.native, "efi.bin"), join(f.root, "extra"));
    if (kind === "pending boot") await rm(join(f.native, "runner-launch.json"));
    if (kind !== "unsupported") await f.ready();
    else { f.reply(); await f.runner.poll(); }
    f.reply([f.stopped(1)], [f.upload]);
    const code = kind === "unsupported" ? "capability_unsupported" : kind === "pending boot" ? "cold_operation_uncertain" : "cold_source_layout_unsupported";
    await f.nextReport(blocked(code));
    assert.equal(f.puts, 0);
    assert.equal(f.calls, 0);
    assert.equal(existsSync(f.storage), true);
  });
}

test("unconfigured host does not opt in and configured host withdraws failed preflight", timeout, async t => {
  const legacy = await fixture(t, { configured: false });
  legacy.reply();
  await legacy.runner.poll();
  await legacy.runner.poll();
  assert.equal(legacy.sent, undefined);

  const f = await fixture(t);
  await f.ready();
  const probes = f.probes;
  f.probeFails = true;
  f.clock.mono += 30;
  await f.runner.poll();
  while (f.sent?.capability?.ready) { await yieldToIO(10, undefined, { signal: t.signal }); await f.runner.poll(); }
  assert.equal(f.probes, probes + 1);
  assert.equal(f.sent?.capability?.ready, false);
});

test("configuration and credential rotation invalidate readiness within the coalesced probe cadence", timeout, async t => {
  const f = await fixture(t, { configFile: true });
  await f.ready();
  const configuration = { kind: "s3", storeId: f.base.storeId, endpoint: "https://objects.example.net", region: "us-east-1",
    bucket: "canaveral-fixture", prefix: "", pathStyle: true, credentialsFile: f.credentialsFile };
  saveRecord(f.credentialsFile, { accessKeyId: "fixture", secretAccessKey: "fixture" });
  saveRecord(f.configFile, { coldStorage: configuration });
  await f.runner.poll();
  assert.equal(f.sent?.capability?.ready, false);
  assert.equal(f.probes, 1);
  f.clock.mono += 30;
  await f.ready();
  assert.equal(f.probes, 2);
  assert.equal(f.closures, 1);
  saveRecord(f.credentialsFile, { accessKeyId: "fixture-rotated", secretAccessKey: "fixture-rotated" });
  await f.runner.poll();
  assert.equal(f.sent?.capability?.ready, false);
  assert.equal(f.probes, 2);
  f.clock.mono += 30;
  await f.ready();
  assert.equal(f.probes, 3);
  assert.equal(f.closures, 2);
});

test("marker alone survives omission and restart; stale or duplicate directives do not escape it", timeout, async t => {
  const f = await fixture(t);
  f.reply([f.stopped(3)]);
  await f.runner.poll();
  await f.restart();
  f.offline();
  await f.runner.poll();
  await f.runner.step();
  assert.throws(() => f.runner.context(f.machine), /fence/);
  await f.ready();
  f.reply([], [f.upload]);
  await f.runner.poll();
  await f.runner.step();
  f.reply([f.stopped(3)], [{ ...f.upload, generation: 3 }, { ...f.upload, generation: 3 }]);
  await f.runner.poll();
  await f.runner.step();
  assert.equal(f.puts, 0);
  assert.equal(f.calls, 0);
  assert.equal(readRecord(join(f.state, "cold-storage", f.base.machineId, "state.json")).generation, 3);
});

test("expired authority cannot write a completion and a superseding park abort can use retained ownership", timeout, async t => {
  const f = await fixture(t);
  await f.ready();
  let resumed!: () => void;
  let attempted!: () => void;
  const entered = new Promise<void>(resolve => { attempted = resolve; });
  const resume = new Promise<void>(resolve => { resumed = resolve; });
  f.afterPut = async () => { attempted(); await resume; };
  f.reply([f.stopped(1)], [f.upload]);
  await f.runner.poll();
  await f.runner.step();
  await entered;
  f.clock.mono += 20;
  await f.runner.step();
  resumed();
  await f.restart();
  f.afterPut = undefined;
  await f.ready();
  assert.equal(f.sent?.reports.length, 0);
  const abort = { ...f.base, phase: "park-abort", abortId: randomUUID(), archive: null };
  f.reply([{ ...f.stopped(1), resources: { ...f.machine.resources, cpu: 2 } }], [abort]);
  const receipt = await f.nextReport(complete("park-abort"));
  assert.ok(receipt.phase === "park-abort" && receipt.state === "complete" && receipt.uploadDisposition === "tombstoned");
  assert.equal(existsSync(f.storage), true);
  f.ack(receipt, [f.stopped(1)], [], "rejected");
  await f.runner.poll();
  await f.restart();
  await f.ready();
  assert.deepEqual(f.sent?.reports, []);
  assert.throws(() => f.runner.context(f.machine), /fence/);
});

test("changed pinned source blocks removal and park abort tombstones the archive", timeout, async t => {
  const f = await fixture(t);
  const pin = await uploadMachine(f);
  await writeFile(join(f.native, "efi.bin"), "changed source", { mode: 0o640 });
  const remove = { ...f.base, phase: "park-remove", archive: pin.archive };
  f.ack(pin, [f.stopped(1)], [remove]);
  const failure = await f.nextReport(report => report.phase === "park-remove" && report.state === "blocked");
  assert.ok(failure.state === "blocked" && ["cold_archive_integrity", "cold_source_layout_unsupported"].includes(failure.code));
  assert.equal(existsSync(f.storage), true);
  const abort = { ...f.base, phase: "park-abort", abortId: randomUUID(), archive: pin.archive };
  f.ack(failure, [f.stopped(1)], [abort]);
  const report = await f.nextReport(complete("park-abort"));
  assert.ok(report.phase === "park-abort" && report.state === "complete" && report.uploadDisposition === "tombstoned");
  assert.ok((await f.store.list(archivePrefix(f.base))).keys.length);
});

test("park abort after quarantine intent is too late and removal resumes after acknowledgement", timeout, async t => {
  const f = await fixture(t);
  const pin = await uploadMachine(f);
  const remove = { ...f.base, phase: "park-remove", archive: pin.archive };
  f.ack(pin, [f.stopped(1)], [remove]);
  f.afterCommand = mode => { if (mode === "quarantine") throw new Error("Interrupted after quarantine"); };
  const failed = await f.nextReport(blocked("cold_operation_uncertain"));
  const abort = { ...f.base, phase: "park-abort", abortId: randomUUID(), archive: pin.archive };
  f.ack(failed, [f.stopped(1)], [abort]);
  const tooLate = await f.nextReport(blocked("cold_abort_too_late"));
  assert.equal(tooLate.phase, "park-abort");
  f.afterCommand = undefined;
  f.ack(tooLate, [f.stopped(1)], [remove]);
  const removed = await f.nextReport(complete("park-remove"));
  const deletion = { ...f.base, phase: "parked-delete", requestId: randomUUID(), generation: 2, archive: pin.archive };
  f.ack(removed, [], [deletion]);
  const deleted = await f.nextReport(complete("parked-delete"));
  f.ack(deleted, []);
  const release = await f.nextReport(report => report.phase === "parked-delete" && report.state === "released");
  f.ack(release, []);
  await f.runner.poll();
  assert.deepEqual((await f.store.list(archivePrefix(f.base))).keys, []);
});

test("restore refuses an occupied destination and aborts without erasing it or the archive", timeout, async t => {
  const f = await fixture(t);
  const pin = await uploadMachine(f);
  const remove = { ...f.base, phase: "park-remove", archive: pin.archive };
  f.ack(pin, [f.stopped(1)], [remove]);
  const removed = await f.nextReport(complete("park-remove"));
  await mkdir(f.storage, { mode: 0o700 });
  const restore = { ...f.base, requestId: randomUUID(), generation: 2, phase: "restore-publish", archive: pin.archive };
  f.ack(removed, [f.stopped(2)], [restore]);
  const occupied = await f.nextReport(report => report.phase === "restore-publish" && blocked("cold_operation_uncertain")(report));
  assert.equal(existsSync(f.storage), true);
  assert.equal(existsSync(f.assignment), false);
  await rm(f.storage, { recursive: true });
  const abort = { ...restore, phase: "restore-abort", abortId: randomUUID() };
  f.ack(occupied, [{ ...f.stopped(2), resources: { ...f.machine.resources, cpu: 2 } }], [abort]);
  const ended = await f.nextReport(complete("restore-abort"));
  assert.ok(ended.phase === "restore-abort" && ended.state === "complete" && ended.nothingPublished && ended.stagingRemoved);
  assert.ok((await f.store.list(archivePrefix(f.base))).keys.length);
  f.ack(ended, []);
  const release = await f.nextReport(report => report.state === "released");
  f.ack(release, []);
  await f.runner.poll();
});

test("restore publish resumes after first rename and archive abandonment requires no store", timeout, async t => {
  const f = await fixture(t);
  const pin = await uploadMachine(f);
  const remove = { ...f.base, phase: "park-remove", archive: pin.archive };
  f.ack(pin, [f.stopped(1)], [remove]);
  const removed = await f.nextReport(complete("park-remove"));
  const restore = { ...f.base, requestId: randomUUID(), generation: 2, phase: "restore-publish", archive: pin.archive };
  f.ack(removed, [f.stopped(2)], [restore]);
  // Fail after the storage publish rename and before recording its outcome.
  const { ArchiveJournal } = await import("../src/cold-storage/archive-io.ts");
  const write = ArchiveJournal.prototype.write;
  ArchiveJournal.prototype.write = function (name, value) {
    if (name === "staging.json" && (value as RecordValue).storage &&
        ((value as RecordValue).storage as RecordValue).phase === "published" &&
        ((value as RecordValue).assignment as RecordValue).phase === "staged") throw new Error("Interrupted after publication");
    write.call(this, name, value);
  };
  t.after(() => { ArchiveJournal.prototype.write = write; });
  const interrupted = await f.nextReport(report => report.phase === "restore-publish" && blocked("cold_operation_uncertain")(report));
  ArchiveJournal.prototype.write = write;
  assert.equal(existsSync(f.storage), true);
  assert.equal(existsSync(f.assignment), false);
  await f.restart();
  await f.ready();
  const abort = { ...restore, phase: "restore-abort", abortId: randomUUID() };
  f.ack(interrupted, [f.stopped(2)], [abort]);
  const tooLate = await f.nextReport(blocked("cold_abort_too_late"));
  assert.equal(tooLate.phase, "restore-abort");
  f.ack(tooLate, [f.stopped(2)], [restore]);
  const published = await f.nextReport(complete("restore-publish"));
  assert.equal(existsSync(f.assignment), true);

  const keys = (await f.store.list(archivePrefix(f.base))).keys;
  f.probeFails = true;
  f.clock.mono += 30;
  const cleanup = { ...restore, phase: "restore-delete", abandonId: randomUUID() };
  f.ack(published, [f.stopped(2)], [cleanup]);
  const tombstone = await f.nextReport(complete("restore-delete"));
  assert.ok(tombstone.phase === "restore-delete" && tombstone.state === "complete" && tombstone.archiveTombstoned);
  assert.deepEqual((await f.store.list(archivePrefix(f.base))).keys, keys);
  assert.equal(existsSync(f.storage), true);
});
