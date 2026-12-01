import assert from "node:assert/strict";
import { createHash, randomUUID } from "node:crypto";
import { copyFile, link, lstat, mkdir, mkdtemp, open, readFile, readdir, realpath, rename, rm, symlink, writeFile } from "node:fs/promises";
import { closeSync, constants, createReadStream, existsSync, openSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { setTimeout as yieldToIO } from "node:timers/promises";
import { test } from "node:test";
import type { TestContext } from "node:test";
import { ArchiveJournal } from "../src/cold-storage/archive-io.ts";
import { HostRunner } from "../src/host.ts";
import type { HostConfig, HostDependencies } from "../src/host.ts";
import { normalizeOperatorTemplate } from "../src/protocol/templates.ts";
import { AppleProvider, legacyDigest } from "../src/providers/apple.ts";
import { appleColdSources } from "../src/providers/apple-cold.ts";
import { guestMAC } from "../src/providers/guest-tls.ts";
import { assignmentFingerprint, readRecord, saveRecord } from "../src/runtime-process.ts";
import type { RecordValue } from "../src/runtime-process.ts";
import { archivePrefix, writeColdArchive } from "../src/cold-storage/archive.ts";
import { openColdStore } from "../src/cold-storage/store.ts";
import type { ColdStore, ColdHostHeartbeat, ColdWorkBinding, ColdWorkReport } from "../src/cold-storage/contracts.ts";

const GiB = 1024 ** 3;
const boot = 1_800_000_000;
const leafs = ["canaveral-owner.json", "apple-prepare.json", "seed.json", "cloud-init.iso"];
const nativeLeafs = ["machine.json", "native-prepared", "efi.bin", "identity.bin", "cloud-init.iso"];
const assignmentLeafs = ["assignment.json", "preparation.json", "access-token.json", "ssh_host_ed25519_key", "ssh_host_ed25519_key.pub"];

async function fixture(t: TestContext, options: { configured?: boolean; supported?: boolean; configFile?: boolean; guestAccess?: boolean; nativeLocks?: boolean; realReconcile?: boolean; probeIO?: boolean; settlesWrites?: boolean } = {}) {
  const root = await mkdtemp(join(await realpath(tmpdir()), "canaveral-cold-host-"));
  const state = join(root, "state"), storageRoot = join(root, "storage"), storeRoot = join(root, "store");
  const machineId = randomUUID(), hostId = randomUUID(), storeId = randomUUID(), archiveId = randomUUID();
  const storage = join(storageRoot, machineId), native = join(storage, machineId.toUpperCase()), assignment = join(state, "machines", machineId);
  const supported = options.supported !== false;
  const clientKey = "ssh-ed25519 YWJj";
  const image = { ...(options.guestAccess ? { guestAccess: true, prepare: { driver: "cloud-init", user: "fixture",
    sshAuthorizedKeys: [clientKey], files: [], packages: [], commands: [] } } : {}), id: "fixture", revision: "1", os: "linux", arch: "arm64", mode: "headless", minimum: { cpu: 1, memoryMiB: 1024, diskGiB: 1 }, image: join(root, "base.raw") };
  const machine = { id: machineId, templateId: image.id, template: normalizeOperatorTemplate(image), resources: image.minimum, name: "Fixture", desired: "stopped", observed: "stopped",
    ...(options.guestAccess ? { preparation: { tokenHash: legacyDigest("p".repeat(43)) } } : {}) };
  const stopped = (generation: number) => ({ ...machine, coldStorageFence: { generation } });
  const fingerprint = assignmentFingerprint(machine);
  const base: ColdWorkBinding = { machineId, hostId, storeId, requestId: archiveId, archiveId, generation: 1, assignmentSha256: fingerprint };
  const upload = { ...base, phase: "park-upload", formatVersion: 1, machine: {
    machineId, hostId, assignmentSha256: fingerprint, diskGiB: 1, name: machine.name, ownerId: null,
    template: { id: image.id, revision: image.revision, arch: "arm64" },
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

  const identityFile = join(root, "client-key");
  if (options.guestAccess) {
    await writeFile(identityFile, "fixture", { mode: 0o600 });
    await writeFile(identityFile + ".pub", clientKey + "\n");
    saveRecord(join(storage, "seed.json"), { fingerprint: legacyDigest("original helper bundle and callback URL"),
      isoSha256: await digestFile(join(storage, "cloud-init.iso")), macAddress: guestMAC(machineId),
      preparationTokenHash: legacyDigest("p".repeat(43)) });
  }
  const config: HostConfig = { url: "http://127.0.0.1:1", stateDir: state, name: "fixture", provider: supported ? "apple" : "libvirt",
    ...(options.guestAccess ? { guestAccess: { identityFile, helperManifest: join(root, "missing-new-helper.json") } } : {}),
    storage: storageRoot, templates: [image], capacity: { cpu: 4, memoryMiB: 4096, diskGiB: 16 },
    ...(options.configured !== false ? { coldStorage: { kind: "directory", root: storeRoot, storeId } } : {}) };
  const configFile = join(root, "host.json"), credentialsFile = join(root, "credentials.json");
  if (options.configFile) {
    const alias = join(root, "config-alias");
    await symlink(root, alias);
    config.coldStorageConfigFile = join(alias, "host.json");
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
  let probeFails = false, locksObserved = 0, nativeBusy = false, gets = 0;
  let beforeProbe: (() => Promise<void>) | undefined;
  let beforeErase: ((path: string) => Promise<void>) | undefined;
  let afterCommand: ((mode: string, path: string) => void) | undefined;
  let afterPut: (() => void | Promise<void>) | undefined;
  let onSettle: (() => void) | undefined;
  let duringPut: (() => Promise<void>) | undefined;
  const storedKeys: string[] = [];
  let contend = false, lockAttempts = 0;
  let afterDelete: (() => void | Promise<void>) | undefined;
  const store: ColdStore = {
    storeId, head: fixtureStore.head.bind(fixtureStore), list: fixtureStore.list.bind(fixtureStore),
    async get(...args) { gets++; return fixtureStore.get(...args); },
    async delete(...args) { await fixtureStore.delete(...args); await afterDelete?.(); },
    async put(key, value, signal) {
      puts++;
      if (duringPut) {
        const pause = duringPut, source = value.body;
        value = { ...value, body: (async function* () {
          for await (const bytes of source) {
            const middle = Math.max(1, Math.floor(bytes.length / 2));
            yield bytes.subarray(0, middle);
            await pause();
            yield bytes.subarray(middle);
          }
        })() };
      }
      await fixtureStore.put(key, value, signal);
      storedKeys.push(key);
      await afterPut?.();
    },
    async preflight(signal) { preflightCount++; await beforeProbe?.(); if (probeFails) throw new Error("Offline fixture"); if (options.probeIO !== false) await fixtureStore.preflight(signal); },
  };
  const nativeLocks = options.nativeLocks && process.platform === "darwin";
  function assertLockHeld(path: string) {
    assert.throws(() => { const fd = openSync(path, constants.O_RDONLY | constants.O_NONBLOCK | 0x20); closeSync(fd); },
      (error: NodeJS.ErrnoException) => ["EWOULDBLOCK", "EAGAIN"].includes(error.code ?? ""));
    locksObserved++;
  }
  const apple = new AppleProvider({
    storage: storageRoot, templates: [image], runner: join(root, "unused-runner"), nativeHelper: join(root, "fixture-removal-helper"),
    ...(!nativeLocks ? { withFileLock: async (_path: string, call: () => Promise<unknown>) => {
      lockAttempts++;
      if (contend) throw Object.assign(new Error("Fixture lock held"), { code: "EAGAIN" });
      return call();
    },
      withRuntimeLock: async (_path: string, call: () => Promise<unknown>) => call() } : {}),
    probeCommand: async () => {
      if (nativeLocks) {
        assertLockHeld(join(assignment, "provider.lock"));
        assertLockHeld(join(native, "runtime.lock"));
      }
      return { exitCode: nativeBusy ? 0 : 1, stdout: "", stderr: "" };
    },
    processAbsent: (pid: number) => pid === 9876,
    command: async (argv: string[]) => {
      if (argv[1] === "inspect") { calls++; return '{"locked":false}'; }
      const [, mode, parent, dev, ino, name, dirDev, dirIno, ownerHex, dest] = argv;
      const path = join(parent!, name!);
      assert.equal(dirname(path), parent);
      const parentStat = await lstat(parent!, { bigint: true }), dirStat = await lstat(path, { bigint: true });
      assert.deepEqual([String(parentStat.dev), String(parentStat.ino), String(dirStat.dev), String(dirStat.ino)], [dev, ino, dirDev, dirIno]);
      if (mode!.startsWith("quarantine")) {
        if (nativeLocks) {
          const nativeRoot = existsSync(storage) ? storage : join(storageRoot, `.removing-${machineId}-${archiveId}`);
          assertLockHeld(join(assignment, "provider.lock"));
          assertLockHeld(join(nativeRoot, machineId.toUpperCase(), "runtime.lock"));
        }
        const marker = mode === "quarantine-assignment" ? "assignment.json" : "canaveral-owner.json";
        assert.equal((await readFile(join(path, marker))).toString("hex"), ownerHex);
        assert.equal(existsSync(join(parent!, dest!)), false);
        await rename(path, join(parent!, dest!));
      } else {
        assert.equal(mode, "erase");
        await beforeErase?.(path);
        await rm(path, { recursive: true });
      }
      afterCommand?.(mode!, path);
      return "";
    },
  }, state);
  if (!options.realReconcile) apple.reconcile = async current => { calls++; return { state: current.desired }; };
  const dependencies: HostDependencies = { clock, platform: "darwin",
    providerFactory: () => supported ? apple : { kind: "libvirt", check: async () => ({}), reconcile: apple.reconcile },
    openColdStore: async () => ({ ...store, close: async () => { closureCount++; },
      ...(options.settlesWrites ? { settleWrites: (signal: AbortSignal, prefix: string) => {
        onSettle?.();
        return fixtureStore.settleWrites!(signal, prefix);
      } } : {}) }), log: message => { if (process.env.COLD_FIXTURE_TRACE) console.error(message); },
    transport: { request: async (_method, _path, body) => {
      sent = body.coldStorage as ColdHostHeartbeat | undefined;
      const result = response;
      if (response.coldStorage) response = { ...response, coldStorage: { ...(response.coldStorage as RecordValue), acknowledged: [] } };
      return result;
    } },
  };
  async function restart(crash = false) {
    if (!crash) await runners.at(-1)?.close();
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
      const active = Reflect.get(Reflect.get(runner, "cold"), "active") as Map<string, { done: Promise<void> }>;
      await active.get(machineId)?.done;
      await runner.poll();
      const report = sent?.reports.find(predicate);
      if (report) return report;
      await yieldToIO(10, undefined, { signal: t.signal });
    }
    throw t.signal.reason;
  }
  async function ready() {
    reply();
    do {
      await runner.poll();
      const probe = Reflect.get(Reflect.get(runner, "cold"), "probe") as Promise<void> | undefined;
      if (probe) await probe;
      else await yieldToIO(10, undefined, { signal: t.signal });
    } while (!sent?.capability?.ready);
  }
  function ack(report: ColdWorkReport, machines: RecordValue[], tasks: unknown[] = [], status = "accepted") {
    const reportIndex = sent?.reports.findIndex(value => JSON.stringify(report) === JSON.stringify(value));
    assert.ok(reportIndex !== undefined && reportIndex >= 0);
    reply(machines, tasks, [{ reportIndex, status, ...(status === "rejected" ? { code: "cold_report_stale" } : {}) }]);
  }
  return { root, state, machine, archiveId, base, upload, config, configFile, credentialsFile, stopped, storage, native, assignment, store, clock, ready, nextReport, ack, reply,
    get runner() { return runner; }, get sent() { return sent; }, get puts() { return puts; }, get calls() { return calls; },
    get probes() { return preflightCount; }, get gets() { return gets; }, set nativeBusy(value: boolean) { nativeBusy = value; }, get locksObserved() { return locksObserved; },
    set beforeProbe(value: typeof beforeProbe) { beforeProbe = value; }, set beforeErase(value: typeof beforeErase) { beforeErase = value; },
    malformed: (machines: RecordValue[] = []) => { response = { machines, coldStorage: { protocolVersion: 1, tasks: null } }; }, get closures() { return closureCount; }, set probeFails(value: boolean) { probeFails = value; },
    set afterCommand(value: typeof afterCommand) { afterCommand = value; }, set afterPut(value: typeof afterPut) { afterPut = value; },
    set duringPut(value: typeof duringPut) { duringPut = value; },
    set onSettle(value: typeof onSettle) { onSettle = value; },
    set afterDelete(value: typeof afterDelete) { afterDelete = value; }, offline: () => { response = { machines: [] }; },
    restart: async (crash = false) => { runner = await restart(crash); },
    storedKeys, get lockAttempts() { return lockAttempts; }, set contend(value: boolean) { contend = value; },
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

const timeout = { timeout: 150_000 };

test("park, replay, remove through quarantine, restore sparse files and release", timeout, async t => {
  const f = await fixture(t, { guestAccess: true, nativeLocks: true, settlesWrites: true });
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
  if (process.platform === "darwin") {
    assert.ok(f.locksObserved >= 8);
    for (const lock of [join(f.assignment, "provider.lock"), join(f.native, "runtime.lock")]) {
      closeSync(openSync(lock, constants.O_RDONLY | constants.O_NONBLOCK | 0x20));
    }
  }
  const secondId = randomUUID();
  const second = { ...f.upload, generation: 3, requestId: secondId, archiveId: secondId };
  const writes = f.storedKeys.length;
  const { promise: streaming, resolve: entered } = Promise.withResolvers<void>();
  const { promise: allowWrite, resolve: resumeWrite } = Promise.withResolvers<void>();
  const { promise: settling, resolve: queued } = Promise.withResolvers<void>();
  f.duringPut = async () => {
    if (f.storedKeys.length >= writes + 2) { entered(); await allowWrite; }
  };
  f.onSettle = queued;
  f.reply([f.stopped(3)], [second]);
  await f.runner.poll();
  await f.runner.step();
  await streaming;
  const abort = { ...second, phase: "park-abort", archive: null, abortId: randomUUID() };
  f.reply([f.stopped(3)], [abort]);
  await f.runner.poll();
  const finishedAbort = f.nextReport(complete("park-abort"));
  try {
    await settling;
    assert.ok(!f.sent?.reports.some(complete("park-abort")));
  } finally { resumeWrite(); }
  const aborted = await finishedAbort;
  assert.ok(aborted.phase === "park-abort" && aborted.state === "complete" && aborted.uploadDisposition === "deleted");
  assert.deepEqual((await f.store.list(archivePrefix(second))).keys, []);
  f.ack(aborted, [f.stopped(3)]);
  const secondRelease = await f.nextReport(report => report.phase === "park-abort" && report.state === "released");
  f.ack(secondRelease, [f.machine]);
  await f.runner.poll();
  const journals = join(f.state, "cold-storage", f.base.machineId);
  assert.deepEqual((await readdir(journals)).filter(name => name !== "work.sqlite").sort(),
    ["final-1.json", "final-2.json", "final-3.json", "state.json"]);
  const compact = readRecord(join(journals, "state.json"));
  assert.equal(compact.generation, 3);
  assert.deepEqual(compact.reports, []);
  await f.restart();
  await f.ready();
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
  f.clock.mono += 10;
  await f.runner.poll();
  assert.equal(f.sent?.capability?.ready, false);
  assert.equal(f.probes, 1);
  f.clock.mono += 20;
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
  const f = await fixture(t, { realReconcile: true });
  f.reply([f.stopped(3)]);
  await f.runner.poll();
  await f.restart();
  f.offline();
  await f.runner.poll();
  await f.runner.step();
  assert.throws(() => f.runner.context(f.machine), /fence/);
  await f.ready();
  f.reply([{ ...f.machine, desired: "running" }, { ...f.machine, id: randomUUID(), desired: "stopped" }]);
  await f.runner.poll();
  await f.runner.step();
  assert.equal(f.calls, 0);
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
  f.ack(failed, [f.stopped(1)], [abort], "rejected");
  const tooLate = await f.nextReport(blocked("cold_abort_too_late"));
  assert.equal(tooLate.phase, "park-abort");
  f.afterCommand = undefined;
  f.ack(tooLate, [f.stopped(1)], [remove]);
  const removed = await f.nextReport(complete("park-remove"));
  const deletion = { ...f.base, phase: "parked-delete", requestId: randomUUID(), generation: 2, archive: pin.archive };
  f.ack(removed, [], [deletion]);
  f.afterDelete = () => { throw new Error("Lost parked deletion reply"); };
  const lost = await f.nextReport(report => report.phase === "parked-delete" && report.state === "retrying");
  f.afterDelete = undefined;
  f.config.templates = [];
  await f.restart();
  await f.ready();
  f.ack(lost, [], [deletion]);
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
  await journalCrash(t, f, "publish intent", record => (record.storage as RecordValue)?.phase === "publishing", "staging.json");
  assert.equal(existsSync(f.storage), false);
  await f.restart();
  await f.ready();
  f.reply([f.stopped(2)], [restore]);
  const { promise: storageMoved, resolve: sawStorageMove } = Promise.withResolvers<void>();
  // Fail after the storage publish rename and before recording its outcome.
  const { ArchiveJournal } = await import("../src/cold-storage/archive-io.ts");
  const write = ArchiveJournal.prototype.write;
  ArchiveJournal.prototype.write = function (name, value) {
    if (name === "staging.json" && (value as RecordValue).storage &&
        ((value as RecordValue).storage as RecordValue).phase === "published" &&
        ((value as RecordValue).assignment as RecordValue).phase === "staged") {
      sawStorageMove();
      throw new Error("Interrupted after publication");
    }
    write.call(this, name, value);
  };
  t.after(() => { ArchiveJournal.prototype.write = write; });
  await f.runner.poll();
  await f.runner.step();
  await storageMoved;
  const interrupted = await f.nextReport(report => report.phase === "restore-publish" && blocked("cold_operation_uncertain")(report));
  ArchiveJournal.prototype.write = write;
  assert.equal(existsSync(f.storage), true);
  assert.equal(existsSync(f.assignment), false);
  await f.restart();
  await f.ready();
  const abort = { ...restore, phase: "restore-abort", abortId: randomUUID() };
  f.ack(interrupted, [f.stopped(2)], [abort], "rejected");
  const tooLate = await f.nextReport(blocked("cold_abort_too_late"));
  assert.equal(tooLate.phase, "restore-abort");
  f.ack(tooLate, [f.stopped(2)], [restore]);
  const { promise: renamed, resolve: sawRename } = Promise.withResolvers<void>();
  ArchiveJournal.prototype.write = function (name, value) {
    write.call(this, name, value);
    if (name === "staging.json" && ((value as RecordValue).assignment as RecordValue)?.phase === "published") {
      sawRename();
      throw new Error("Interrupted after both roots reached their destinations");
    }
  };
  await f.runner.poll();
  await f.runner.step();
  await renamed;
  ArchiveJournal.prototype.write = write;
  await f.restart();
  const keys = (await f.store.list(archivePrefix(f.base))).keys;
  f.probeFails = true;
  f.reply([f.stopped(2)], [restore]);
  const published = await f.nextReport(complete("restore-publish"));
  assert.equal(existsSync(f.assignment), true);
  assert.equal(f.sent?.capability?.ready, false);
  const cleanup = { ...restore, phase: "restore-delete", abandonId: randomUUID() };
  f.ack(published, [f.stopped(2)], [cleanup]);
  const tombstone = await f.nextReport(complete("restore-delete"));
  assert.ok(tombstone.phase === "restore-delete" && tombstone.state === "complete" && tombstone.archiveTombstoned);
  assert.deepEqual((await f.store.list(archivePrefix(f.base))).keys, keys);
  assert.equal(existsSync(f.storage), true);
});

test("one corrupt or malformed fence stays isolated from other assignments", timeout, async t => {
  const f = await fixture(t);
  const dir = join(f.state, "cold-storage", f.base.machineId);
  await mkdir(dir, { recursive: true, mode: 0o700 });
  await writeFile(join(dir, "state.json"), "{torn", { mode: 0o600 });
  await f.restart();
  await f.ready();
  const second = { ...f.machine, id: randomUUID(), coldStorageFence: { generation: "bad" } };
  const third = { ...f.machine, id: randomUUID() };
  f.reply([f.stopped(1), second, third], [f.upload, { invalid: true }]);
  await f.runner.poll();
  await f.runner.step();
  assert.throws(() => f.runner.context(f.machine), /fence/);
  assert.throws(() => f.runner.context({ ...third, id: second.id }), /fence/);
  assert.equal(f.runner.context(third).folder, join(f.state, "machines", third.id));
  const warning = (f.runner.captureHealth().checks as RecordValue[]).find(check => check.id === "cold-journals");
  assert.match(String(warning?.detail), new RegExp(f.base.machineId));
  assert.match(String(warning?.detail), new RegExp(second.id));
  assert.deepEqual(readRecord(join(f.state, "cold-storage", "invalid-tasks.json")).rejected,
    [{ index: 1, code: "cold_item_invalid" }]);
  await f.restart();
  f.reply();
  await f.runner.poll();
  assert.throws(() => f.runner.context({ ...third, id: second.id }), /fence/);
  assert.equal(f.puts, 0);
});

test("an interrupted chunk resumes without uploading already committed objects again", timeout, async t => {
  const f = await fixture(t);
  await f.ready();
  const afterCommitted = 2;
  f.duringPut = async () => {
    if (f.storedKeys.length === afterCommitted) throw new Error("Simulated crash during chunk PUT");
  };
  f.reply([f.stopped(1)], [f.upload]);
  const write = ArchiveJournal.prototype.write;
  ArchiveJournal.prototype.write = function (name, value) {
    if (name === "state.json" && ((value as RecordValue).reports as unknown[]).length > 0) {
      throw new Error("Simulated crash before saving the failed PUT receipt");
    }
    write.call(this, name, value);
  };
  try {
    await f.runner.poll();
    await f.runner.step();
    const active = Reflect.get(Reflect.get(f.runner, "cold"), "active") as Map<string, { done: Promise<void> }>;
    const upload = active.get(f.base.machineId);
    assert.ok(upload);
    await upload.done;
  } finally { ArchiveJournal.prototype.write = write; }
  const committed = [...f.storedKeys];
  assert.equal(committed.length, afterCommitted);
  const putsBeforeRestart = f.puts;
  assert.equal(putsBeforeRestart, afterCommitted + 1);
  f.duringPut = undefined;
  await f.restart(true);
  await f.ready();
  f.reply([f.stopped(1)], [f.upload]);
  await f.nextReport(complete("park-upload"));
  for (const key of committed) assert.equal(f.storedKeys.filter(stored => stored === key).length, 1);
  assert.equal(f.puts, f.storedKeys.length + 1, "only the interrupted PUT was attempted twice");
});

test("a malformed extension revokes an in-flight upload", timeout, async t => {
  const f = await fixture(t);
  await f.ready();
  const { promise: entered, resolve: enter } = Promise.withResolvers<void>();
  const { promise: released, resolve: resume } = Promise.withResolvers<void>();
  f.duringPut = async () => { enter(); await released; };
  f.reply([f.stopped(1)], [f.upload]);
  await f.runner.poll();
  await f.runner.step();
  await entered;
  f.malformed([f.stopped(1)]);
  await f.runner.poll();
  resume();
  f.duringPut = undefined;
  await f.restart();
  await f.ready();
  assert.equal(f.sent?.reports.length, 0);
  f.reply([f.stopped(1)], [f.upload]);
  const pin = await f.nextReport(complete("park-upload"));
  assert.equal(pin.phase, "park-upload");
});

test("coalesced preflight holds park abort until the first probe settles", timeout, async t => {
  const f = await fixture(t, { nativeLocks: true });
  const { promise, resolve } = Promise.withResolvers<void>();
  f.beforeProbe = () => promise;
  const abort = { ...f.base, phase: "park-abort", abortId: randomUUID(), archive: null };
  f.reply([f.stopped(1)], [abort]);
  await f.runner.poll();
  for (let i = 0; i < 4; i++) {
    f.clock.mono += 10;
    await f.runner.poll();
    await f.runner.step();
  }
  assert.equal(f.probes, 1);
  assert.deepEqual(f.sent?.reports, []);
  resolve();
  while (!f.sent?.capability?.ready) {
    await f.runner.poll();
    await yieldToIO(10, undefined, { signal: t.signal });
  }
  if (process.platform === "darwin") {
    const active = Reflect.get(Reflect.get(f.runner, "cold"), "active") as Map<string, { done: Promise<void> }>;
    for (const path of [join(f.assignment, "provider.lock"), join(f.native, "runtime.lock")]) {
      const fd = openSync(path, constants.O_RDONLY | constants.O_NONBLOCK | 0x20);
      try {
        await f.runner.step();
        const waiting = active.get(f.base.machineId);
        assert.ok(waiting, "the current directive attempts the native lock");
        await waiting.done;
        await f.runner.poll();
        assert.deepEqual(f.sent?.reports, []);
      } finally { closeSync(fd); }
      f.clock.mono += 2;
    }
  }
  const done = await f.nextReport(complete("park-abort"));
  assert.ok(done.phase === "park-abort" && done.state === "complete" && done.uploadDisposition === "deleted");
  if (process.platform === "darwin") assert.ok(f.locksObserved >= 2);
});

test("blocked work waits a minute, then doubles its delay and suppresses only stint-local rejections", timeout, async t => {
  const f = await fixture(t, { probeIO: false });
  await f.ready();
  const path = join(f.native, "invalid-layout");
  await writeFile(path, "unexpected");
  f.reply([f.stopped(1)], [f.upload]);
  let attempts = 0;
  const write = ArchiveJournal.prototype.write;
  ArchiveJournal.prototype.write = function (name, value) {
    if (name === "state.json" && ((value as RecordValue).task as RecordValue)?.phase === "park-upload" &&
        (value as RecordValue).fenced && (value as RecordValue).generation === 1) attempts++;
    write.call(this, name, value);
  };
  t.after(() => { ArchiveJournal.prototype.write = write; });
  const first = await f.nextReport(blocked("cold_source_layout_unsupported"));
  f.ack(first, [f.stopped(1)], [f.upload], "rejected");
  await f.runner.poll();
  const afterAck = attempts;
  for (let i = 0; i < 5; i++) {
    f.clock.mono += 10;
    await f.runner.poll();
    await f.runner.step();
  }
  assert.equal(attempts, afterAck);
  f.clock.mono += 10;
  await f.runner.poll();
  await f.runner.step();
  while (attempts === afterAck) await yieldToIO(10, undefined, { signal: t.signal });
  // Let the synchronous layout refusal settle before advancing the monotonic clock.
  await yieldToIO(0);
  assert.equal(attempts, afterAck + 1);
  for (let i = 0; i < 11; i++) {
    f.clock.mono += 10;
    await f.runner.poll();
    await f.runner.step();
  }
  assert.equal(attempts, afterAck + 1);
  await f.runner.poll();
  assert.deepEqual(f.sent?.reports, []);
  f.reply([f.stopped(1)]);
  await f.runner.poll();
  f.reply([f.stopped(1)], [f.upload]);
  const replay = await f.nextReport(blocked("cold_source_layout_unsupported"));
  assert.deepEqual(replay, first);
});

for (const phase of ["park-remove", "restore-publish"] as const) {
  test(`an acknowledged ${phase} completion racing abort advances its journal`, timeout, async t => {
    const f = await fixture(t);
    const archive = { formatVersion: 1, manifestSha256: "1".repeat(64), manifestBytes: 2, logicalBytes: 0, archiveBytes: 2 };
    const binding = phase === "park-remove" ? f.base : { ...f.base, requestId: randomUUID(), generation: 2 };
    const abort = { ...binding, phase: phase === "park-remove" ? "park-abort" : "restore-abort", abortId: randomUUID(), archive };
    const report = { ...binding, phase, state: "complete", manifestSha256: archive.manifestSha256,
      ...(phase === "park-remove" ? { storageRemoved: true } : { storagePublished: true, executionStopped: true }) } as ColdWorkReport;
    const dir = join(f.state, "cold-storage", f.base.machineId);
    await mkdir(dir, { recursive: true, mode: 0o700 });
    saveRecord(join(dir, "state.json"), { generation: binding.generation, fenced: true, task: abort, assignment: f.machine,
      reports: [{ report }], parked: { pin: archive, archiveId: binding.archiveId, storeId: binding.storeId, assignmentSha256: binding.assignmentSha256 } });
    await f.restart();
    await f.ready();
    f.ack(report, [f.stopped(binding.generation)]);
    await f.runner.poll();
    assert.equal((readRecord(join(dir, "state.json")).task as RecordValue).phase, phase);
  });
}

type Fixture = Awaited<ReturnType<typeof fixture>>;

async function refusedOrphans(f: Fixture, prefix: string) {
  const inventory = await f.runner.inspectStorage();
  const entries = (inventory?.entries as RecordValue[]).filter(entry => String(entry.name).startsWith(prefix));
  assert.ok(entries.length > 0);
  assert.ok(entries.every(entry => entry.removable === false && entry.reason === "cold_storage_custody"));
  const names = entries.map(entry => entry.name);
  const purge = Reflect.get(f.runner, "purgeStorage") as (id: string, args: RecordValue, live: () => boolean) => Promise<RecordValue>;
  const attempt = await purge.call(f.runner, randomUUID(), { entries: names }, () => true);
  assert.ok(((attempt.result as RecordValue).entries as RecordValue[]).every(entry => entry.state === "refused"));
}

async function journalCrash(t: TestContext, f: Fixture, phase: string, match: (value: RecordValue) => boolean, journal: string) {
  const write = ArchiveJournal.prototype.write;
  const { promise, resolve } = Promise.withResolvers<void>();
  function interrupt(this: ArchiveJournal, name: string, value: unknown) {
    write.call(this, name, value);
    if (name === journal && match(value as RecordValue)) {
      resolve();
      throw new Error(`Interrupted at ${phase}`);
    }
  }
  ArchiveJournal.prototype.write = interrupt;
  try {
    await f.runner.poll();
    await f.runner.step();
    await Promise.race([promise, new Promise<void>((_, reject) => {
      t.signal.addEventListener("abort", () => reject(t.signal.reason), { once: true });
    })]);
  } finally { ArchiveJournal.prototype.write = write; }
}

test("removal recovers before rename, after assignment rename, during erase and before receipt", timeout, async t => {
  const f = await fixture(t);
  const pin = await uploadMachine(f);
  const remove = { ...f.base, phase: "park-remove", archive: pin.archive };
  const phases = (record: RecordValue, storage: string, assignment: string) =>
    (record.storage as RecordValue)?.phase === storage && (record.assignment as RecordValue)?.phase === assignment;
  f.ack(pin, [f.stopped(1)], [remove]);
  await journalCrash(t, f, "removal intent", record => phases(record, "planned", "planned"), "removal.json");
  assert.ok(existsSync(f.storage) && existsSync(f.assignment));
  await f.restart();
  await f.ready();

  const { promise: renamed, resolve: sawRename } = Promise.withResolvers<void>();
  f.afterCommand = mode => { if (mode === "quarantine-assignment") { sawRename(); throw new Error("Lost assignment rename reply"); } };
  f.reply([f.stopped(1)], [remove]);
  await f.runner.poll();
  await f.runner.step();
  await renamed;
  f.afterCommand = undefined;
  assert.ok(!existsSync(f.storage) && !existsSync(f.assignment));
  await refusedOrphans(f, ".removing-");
  await f.restart();
  await f.ready();

  const { promise: partial, resolve: sawPartial } = Promise.withResolvers<void>();
  f.beforeErase = async path => {
    await rm(join(path, f.base.machineId.toUpperCase(), "disk.img"));
    sawPartial();
    throw new Error("Lost reply during descriptor-relative erase");
  };
  f.reply([f.stopped(1)], [remove]);
  await f.runner.poll();
  await f.runner.step();
  await partial;
  f.beforeErase = undefined;
  await f.restart();
  await f.ready();

  f.reply([f.stopped(1)], [remove]);
  await journalCrash(t, f, "completed erase", record => phases(record, "absent", "absent"), "removal.json");
  await f.restart();
  await f.ready();
  f.reply([f.stopped(1)], [remove]);
  assert.equal((await f.nextReport(complete("park-remove"))).phase, "park-remove");
});

test("archive readback can settle removal when both payloads disappeared without a removal journal", timeout, async t => {
  const f = await fixture(t);
  const pin = await uploadMachine(f);
  await rm(f.storage, { recursive: true });
  await rm(f.assignment, { recursive: true });
  f.ack(pin, [f.stopped(1)], [{ ...f.base, phase: "park-remove", archive: pin.archive }]);
  assert.equal((await f.nextReport(complete("park-remove"))).phase, "park-remove");
  assert.ok(!existsSync(join(f.state, "cold-storage", f.base.machineId, "generation-1", "removal.json")));
});

test("restore abort adopts and clears a staging directory created before its identity was saved", timeout, async t => {
  const f = await fixture(t);
  const pin = await uploadMachine(f);
  const remove = { ...f.base, phase: "park-remove", archive: pin.archive };
  f.ack(pin, [f.stopped(1)], [remove]);
  const removed = await f.nextReport(complete("park-remove"));
  const restore = { ...f.base, requestId: randomUUID(), generation: 2, phase: "restore-publish", archive: pin.archive };
  const stage = join(dirname(f.storage), `.cold-restore-${f.base.machineId}-2`);
  const write = ArchiveJournal.prototype.write;
  ArchiveJournal.prototype.write = function (name, value) {
    if (name === "staging.json" && ((value as RecordValue).storage as RecordValue)?.phase === "staged" && existsSync(stage)) {
      throw new Error("Interrupted after mkdir, before recording the stage identity");
    }
    write.call(this, name, value);
  };
  t.after(() => { ArchiveJournal.prototype.write = write; });
  f.ack(removed, [f.stopped(2)], [restore]);
  const blockedRestore = await f.nextReport(report => report.phase === "restore-publish" && blocked("cold_operation_uncertain")(report));
  ArchiveJournal.prototype.write = write;
  await f.restart();
  await f.ready();
  await refusedOrphans(f, ".cold-restore-");
  f.ack(blockedRestore, [f.stopped(2)], [{ ...restore, phase: "restore-abort", abortId: randomUUID() }]);
  await f.nextReport(complete("restore-abort"));
  assert.equal(existsSync(stage), false);
  assert.equal(existsSync(f.storage), false);
});

test("blocked removal rechecks the manifest without rereading unchanged archive chunks", timeout, async t => {
  const f = await fixture(t, { probeIO: false });
  const pin = await uploadMachine(f);
  const remove = { ...f.base, phase: "park-remove", archive: pin.archive };
  f.nativeBusy = true;
  f.ack(pin, [f.stopped(1)], [remove]);
  const blockedRemoval = await f.nextReport(report => report.phase === "park-remove" && blocked("cold_operation_uncertain")(report));
  assert.ok(existsSync(f.storage));
  f.ack(blockedRemoval, [f.stopped(1)], [remove]);
  await f.runner.poll();
  const gets = f.gets;
  for (let i = 0; i < 5; i++) {
    f.clock.mono += 10;
    await f.runner.poll();
    await f.runner.step();
  }
  assert.equal(f.gets, gets);
  f.nativeBusy = false;
  f.clock.mono += 10;
  await f.runner.poll();
  await f.nextReport(complete("park-remove"));
  assert.equal(f.gets, gets + 1);
});

test("restart discards temporary files left before the first machine journal was published", timeout, async t => {
  const f = await fixture(t);
  const dir = join(f.state, "cold-storage", f.base.machineId);
  await mkdir(dir, { recursive: true, mode: 0o700 });
  const temp = join(dir, `.${randomUUID()}.tmp`);
  await writeFile(temp, "{torn", { mode: 0o600 });
  await f.restart();
  await f.ready();
  assert.equal(existsSync(temp), false);
  assert.equal(f.runner.context(f.machine).folder, f.assignment);
  assert.deepEqual(f.runner.captureHealth().checks, []);
});

test("snapshot selects the newest pending receipt for a phase", timeout, async t => {
  const f = await fixture(t);
  const dir = join(f.state, "cold-storage", f.base.machineId);
  await mkdir(dir, { recursive: true, mode: 0o700 });
  const proof = { ...f.base, phase: "park-remove", state: "complete", manifestSha256: "1".repeat(64), storageRemoved: true };
  saveRecord(join(dir, "state.json"), { generation: 1, fenced: true, reports: [
    { report: { ...f.base, phase: "park-remove", state: "blocked", code: "cold_operation_uncertain" } },
    { report: proof },
  ] });
  await f.restart();
  await f.ready();
  assert.deepEqual(f.sent?.reports, [proof]);
});

test("native lock contention backs off to 60 seconds and becomes visible after ten minutes", timeout, async t => {
  const f = await fixture(t, { probeIO: false });
  await f.ready();
  f.contend = true;
  f.reply([f.stopped(1)], [f.upload]);
  const active = Reflect.get(Reflect.get(f.runner, "cold"), "active") as Map<string, { done: Promise<void> }>;
  const times = [0, 1, 3, 7, ...Array.from({ length: 60 }, (_, i) => (i + 1) * 10)];
  for (const elapsed of times) {
    f.clock.mono = 10 + elapsed;
    await f.runner.poll();
    await f.runner.step();
    await active.get(f.base.machineId)?.done;
    if (elapsed < 600) assert.deepEqual(f.sent?.reports, []);
    if (elapsed === 10) assert.equal(f.lockAttempts, 4);
  }
  await f.runner.poll();
  assert.ok(f.sent?.reports.some(blocked("cold_operation_uncertain")));
  assert.ok(f.lockAttempts < 20);
});

for (const [field, wrong] of [
  ["isoSha256", "0".repeat(64)],
  ["macAddress", "02:00:00:00:00:00"],
  ["preparationTokenHash", "0".repeat(64)],
] as const) {
  test(`a mismatched seed ${field} blocks park and restore publication`, timeout, async t => {
    const f = await fixture(t, { guestAccess: true });
    const seed = join(f.storage, "seed.json");
    saveRecord(seed, { ...readRecord(seed), [field]: wrong });
    await f.ready();
    f.reply([f.stopped(1)], [f.upload]);
    await f.nextReport(blocked("cold_archive_integrity"));
    assert.equal(f.puts, 0);

    // Archive the bad fixture directly so restore sees a valid archive containing inconsistent custody.
    const sources = appleColdSources({ storage: f.storage, assignment: f.assignment }, f.base.machineId);
    const { archive } = await writeColdArchive({ store: f.store, binding: f.base, machine: f.upload.machine,
      journalDirectory: join(f.root, "fixture-archive"), producerVersion: "0.8.0", sources });
    await rm(f.storage, { recursive: true });
    await rm(f.assignment, { recursive: true });
    const dir = join(f.state, "cold-storage", f.base.machineId);
    const task = { ...f.base, phase: "park-remove", archive };
    saveRecord(join(dir, "state.json"), { generation: 1, fenced: true, task, assignment: f.machine,
      parked: { pin: archive, archiveId: task.archiveId, storeId: task.storeId, assignmentSha256: task.assignmentSha256 },
      reports: [{ delivery: "accepted", report: { ...f.base, phase: task.phase, state: "complete",
        manifestSha256: archive.manifestSha256, storageRemoved: true } }] });
    await f.restart();
    await f.ready();
    const restore = { ...f.base, phase: "restore-publish", generation: 2, requestId: randomUUID(), archive };
    f.reply([f.stopped(2)], [restore]);
    await f.nextReport(report => report.phase === restore.phase && blocked("cold_archive_integrity")(report));
    assert.equal(existsSync(f.storage), false);
    assert.equal(existsSync(f.assignment), false);
  });
}

test("an unavailable store preserves the abort tombstone after journal compaction", timeout, async t => {
  const f = await fixture(t, { settlesWrites: true });
  const pin = await uploadMachine(f);
  f.probeFails = true;
  f.clock.mono += 30;
  while (f.sent?.capability?.ready) {
    await f.runner.poll();
    await yieldToIO(10, undefined, { signal: t.signal });
  }
  const abort = { ...f.base, phase: "park-abort", archive: pin.archive, abortId: randomUUID() };
  f.ack(pin, [f.stopped(1)], [abort]);
  const receipt = await f.nextReport(complete("park-abort"));
  assert.ok(receipt.phase === "park-abort" && receipt.state === "complete" && receipt.uploadDisposition === "tombstoned");
  f.ack(receipt, [f.stopped(1)]);
  const released = await f.nextReport(report => report.state === "released");
  f.ack(released, [f.machine]);
  await f.runner.poll();
  const dir = join(f.state, "cold-storage", f.base.machineId);
  assert.equal(readRecord(join(dir, "final-1.json")).uploadDisposition, "tombstoned");
  assert.ok(!existsSync(join(dir, `archive-${f.base.archiveId}`)));
  assert.ok((await f.store.list(archivePrefix(f.base))).keys.length > 0);
});

test("startup compacts fully acknowledged journals from before compaction was introduced", timeout, async t => {
  const f = await fixture(t);
  const dir = join(f.state, "cold-storage", f.base.machineId);
  const generation = join(dir, "generation-1"), archive = join(dir, `archive-${f.base.archiveId}`);
  await mkdir(generation, { mode: 0o700, recursive: true });
  await mkdir(archive, { mode: 0o700 });
  const task = { ...f.base, phase: "park-abort", abortId: randomUUID(), archive: null };
  const binding = { ...f.base, phase: task.phase, abortId: task.abortId };
  saveRecord(join(archive, "aborted.json"), { uploadDisposition: "tombstoned", prefix: archivePrefix(f.base) });
  saveRecord(join(dir, "state.json"), {
    generation: 1, fenced: false, task, assignment: f.machine, reports: [
      { delivery: "accepted", report: { ...binding, state: "complete", localStorageVerified: true,
        fenceReleased: true, uploadDisposition: "tombstoned" } },
      { delivery: "accepted", report: { ...binding, state: "released" } },
    ],
  });
  await f.restart();
  await f.ready();
  assert.equal(f.runner.context(f.machine).folder, f.assignment);
  assert.deepEqual((await readdir(dir)).sort(), ["final-1.json", "state.json"]);
  assert.deepEqual(readRecord(join(dir, "state.json")).reports, []);
  assert.equal((readRecord(join(dir, "final-1.json")).tombstone as RecordValue).prefix, archivePrefix(f.base));
});

for (const deferred of [false, true]) {
  test(deferred ? "release compaction preserves a deferred cleanup plan" : "release acknowledgement survives failed compaction", timeout, async t => {
    const f = await fixture(t);
    const dir = join(f.state, "cold-storage", f.base.machineId);
    const priorDir = join(dir, "generation-1");
    await mkdir(priorDir, { mode: 0o700, recursive: true });
    const binding = { ...f.base, phase: "park-abort" as const, generation: 2, abortId: randomUUID() };
    const receipt = { ...binding, state: "complete" as const, localStorageVerified: true, fenceReleased: true, uploadDisposition: "deleted" as const };
    const released = { ...binding, state: "released" as const };
    saveRecord(join(dir, "state.json"), { generation: 2, fenced: false, task: { ...binding, archive: null }, assignment: f.machine,
      reports: [{ delivery: "accepted", report: receipt }, { report: released }],
      ...(deferred ? { prune: { generations: [1] } } : {}) });
    await f.restart();
    await f.ready();

    const write = ArchiveJournal.prototype.write;
    if (!deferred) ArchiveJournal.prototype.write = function (name, value) {
      if (name === "final-2.json") throw Object.assign(new Error("Fixture receipt write failed."), { code: "ENOSPC" });
      return write.call(this, name, value);
    };
    try {
      f.ack(released, [f.machine]);
      await f.runner.poll();
      const state = readRecord(join(dir, "state.json"));
      assert.deepEqual((state.reports as RecordValue[]).at(-1), { delivery: "accepted", report: released });
      assert.equal(f.runner.context(f.machine).folder, f.assignment);
      assert.ok(!existsSync(join(dir, "final-2.json")));
      if (deferred) assert.deepEqual(state.prune, { generations: [1] });
      f.reply([f.machine]);
      await f.runner.poll();
      assert.deepEqual(f.sent?.reports, []);
    } finally { ArchiveJournal.prototype.write = write; }

    if (deferred) {
      saveRecord(join(dir, "final-1.json"), { ...receipt, generation: 1 });
      await f.runner.step();
      assert.ok(!existsSync(priorDir));
    } else {
      await f.restart();
      await f.ready();
    }
    assert.ok(existsSync(join(dir, "final-2.json")));
    assert.deepEqual(readRecord(join(dir, "state.json")).reports, []);
  });
}
