import { DatabaseSync } from "node:sqlite";
import { request as httpRequest } from "node:http";
import test from "node:test";
import type { TestContext } from "node:test";
import assert from "node:assert/strict";
import { randomBytes, randomUUID } from "node:crypto";
import { existsSync, mkdtempSync, readFileSync, realpathSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { startController } from "../../src/main.ts";
import { startDashboard } from "../../src/dashboard.ts";
import { LiveCaptureHub, LiveCaptureRefused } from "../../src/live-capture.ts";
import { HostRunner } from "../../src/host.ts";
import { SessionConnection } from "../../src/host/session-connection.ts";
import { saveRecord } from "../../src/runtime-process.ts";
import type { HostConfig, HostWorkContext } from "../../src/host.ts";
import { MobileProvider, markCaptureNotRunning } from "../../src/providers/mobile.ts";
import type { Authorized, NativePipe, RecordValue } from "../../src/providers/mobile.ts";
import { MachineLiveClient, MobileVideoClient } from "../../src/sdk/video.ts";
import type { LiveStream } from "../../src/sdk/video.ts";
import { ConsumerServiceError } from "../../src/sdk/consumer-client.ts";
import { FragmentEncoder, collect, ordered, stoppedWithin } from "./live-fixture.ts";
import { liveSegmentValid } from "../../src/mobile-live.ts";
import { decodePng, DisplayClient } from "../../src/sdk/visual.ts";
import { displayFrame } from "./mobile-provider-fixture.ts";

/** Live views of account-owned devices: a real controller, broker, dashboard gateway, HostRunner
 * and SDK around a device-free provider whose capture source and encoder are in-process
 * stand-ins. The runner reaches the controller only outbound, as a remote host does. These prove
 * ownership, sharing, limits, endings and reservation proof; no simulator, emulator, idb or
 * FFmpeg runs, so nothing here establishes native capture, frame rate or decoding. */
const key = () => randomBytes(32).toString("base64url");
const sleep = (ms: number) => new Promise(resolve => setTimeout(resolve, ms));
async function until(check: () => boolean | Promise<boolean>, label: string, ms = 20000): Promise<void> {
  const deadline = Date.now() + ms;
  while (Date.now() < deadline) { if (await check()) return; await sleep(50); }
  assert.fail(`Timed out waiting for ${label}`);
}
interface Stats { captures: number; open: number; peak: number; encoders: number; encodersOpen: number; screenshotsDuringRecording: number }
interface Options {
  os?: "android" | "ios";
  /** Host configuration beyond the defaults, for example the iOS live view opt-in. */
  config?: RecordValue;
  /** The native source cannot be proven stopped after an early end. */
  stop?: "unprovable";
  /** How long a device takes to exit once its stop was requested; 400 ms unless given. */
  stopMs?: number;
  recordingCanFinish?: () => boolean;
  onRecordingOpen?: () => void;
}
interface Fixture {
  url: string; admin: string; hostId: string; stats: Stats; runner: HostRunner; image: RecordValue; root: string;
  restartRunner(beforeStart?: (runner: HostRunner) => void): Promise<void>;
  api(method: string, route: string, body?: unknown, token?: string): Promise<{ status: number; body: any }>;
  account(username: string): Promise<{ session: string; id: string }>;
  device(owner: string): Promise<string>;
  reserved(): Promise<RecordValue>;
  watch(token: string, machineId: string, request?: { ttlSeconds?: number }): Promise<{ id: string; stream: LiveStream; got: ReturnType<typeof collect> }>;
}
async function recoveryId(f: Fixture): Promise<{ recoveryId: string }> {
  const hosts = (await f.api("GET", "/v1/hosts")).body.hosts as RecordValue[];
  const recovery = hosts.find(host => host.id === f.hostId)?.captureRecovery as RecordValue;
  return { recoveryId: String(recovery.id) };
}
async function fixture(t: TestContext, options: Options = {}): Promise<Fixture> {
  const root = realpathSync(mkdtempSync(join(tmpdir(), "mobile-live-"))), admin = key(), enrollment = key(), os = options.os ?? "android";
  writeFileSync(join(root, "admin"), admin, { mode: 0o600 }); writeFileSync(join(root, "enroll"), enrollment, { mode: 0o600 });
  const controller = await startController({ statePath: join(root, "controller.sqlite"), adminTokenFile: join(root, "admin"), enrollmentTokenFile: join(root, "enroll"), controllerId: randomUUID(), listen: { host: "127.0.0.1", port: 0 } });
  const url = `http://127.0.0.1:${controller.address.port}`, stats: Stats = { captures: 0, open: 0, peak: 0, encoders: 0, encodersOpen: 0, screenshotsDuringRecording: 0 };
  let recordingOpen = false;
  const devices = new Map<string, { exitAt?: number; recorders: Set<() => void> }>();
  const image: RecordValue = os === "android"
    ? { id: "live-phone", revision: "1", os, arch: "arm64", mode: "device", minimum: { cpu: 1, memoryMiB: 1024, diskGiB: 4 }, device: { systemImage: "system-images;android-35;google_apis;arm64-v8a", profile: "pixel_8" } }
    : { id: "live-iphone", revision: "1", os, arch: "arm64", mode: "device", minimum: { cpu: 1, memoryMiB: 1024, diskGiB: 4 }, device: { runtime: "com.apple.CoreSimulator.SimRuntime.iOS-18-0", deviceType: "com.apple.CoreSimulator.SimDeviceType.iPhone-16" } };
  class Device extends MobileProvider {
    override readonly kind = os;
    async check() { return { ready: true, nativeAcceptance: false }; }
    displayEpoch() { return { identity: "fixture-boot", startedAt: 1 }; }
    override async control(_machine: RecordValue, _image: RecordValue, _folder: string, request: Parameters<MobileProvider["control"]>[3]) {
      assert.equal(request.action, "screenshot");
      if (recordingOpen) stats.screenshotsDuringRecording++;
      return { data: displayFrame.toString("base64") };
    }
    /** A device is a process that takes a moment to exit. Like the Android and iOS providers, this
     * one reports `stopping` while the process is there and `stopped` only once it is gone. */
    async reconcile(machine: RecordValue) {
      const id = String(machine.id), device = devices.get(id);
      if (machine.desired === "running") {
        if (device?.exitAt !== undefined) return { state: "stopping" };
        if (!device) devices.set(id, { recorders: new Set() });
        return { state: "running" };
      }
      if (!device) return { state: "stopped" };
      if (device.exitAt === undefined) {
        device.exitAt = Date.now() + (options.stopMs ?? 400);
        // An Android guest recorder runs inside the device's process and ends with it.
        setTimeout(() => { for (const end of device.recorders) end(); devices.delete(id); }, options.stopMs ?? 400).unref();
      }
      return { state: "stopping" };
    }
    async removeOwnedStorage(machine: RecordValue, _image: RecordValue, _folder: string, requestId: string) {
      assert.equal(devices.has(String(machine.id)), false);
      return { state: "complete", id: requestId, machineId: machine.id };
    }
    /** A frame every 40 ms until the run's time limit, then a clean end, as a native source does. */
    async openVideo(machine: RecordValue, _image: RecordValue, _folder: string, video: { fps: number; durationSeconds: number; bitRate: number }, check: Authorized, cleanupCheck?: Authorized): Promise<NativePipe> {
      assert.equal(video.fps, 30);
      // The preflight of a real provider: a refusal before anything is spawned says so.
      const device = devices.get(String(machine.id));
      if (!await check() || !device || device.exitAt !== undefined) throw markCaptureNotRunning(new Error("capture refused before any source was started"));
      stats.captures++; stats.open++; stats.peak = Math.max(stats.peak, stats.open);
      const started = Date.now(); let completed = false, frame = 0, closing: Promise<void> | undefined, running = true;
      const heldRecording = options.recordingCanFinish !== undefined && video.bitRate === 2_000_000;
      if (heldRecording) {
        recordingOpen = true;
        options.onRecordingOpen?.();
      }
      const stopped = () => {
        if (!running) return;
        running = false;
        device.recorders.delete(stopped);
        stats.open--;
        if (heldRecording) recordingOpen = false;
      };
      if (os === "android") device.recorders.add(stopped);
      return {
        async read() {
          for (;;) {
            if (closing) throw new Error("capture closed");
            if (!running && !completed) throw new Error("the device's process is gone");
            if (!await check()) throw new Error("capture authorization ended");
            if ((!heldRecording || options.recordingCanFinish!()) && Date.now() - started >= video.durationSeconds * 1000) {
              if (!completed) { completed = true; stopped(); }
              return Buffer.alloc(0);
            }
            await sleep(40);
            if (!closing) return Buffer.from([0, 0, 0, 1, 0x65, frame++ & 0xff]);
          }
        },
        async wait() { if (!completed) throw new Error("capture did not end by itself"); return 0; },
        async write() { throw new Error("no source input"); },
        async end() { /* no input channel */ },
        close() {
          closing ??= (async () => {
            if (completed) return;
            // An Android guest recorder is stopped only under the assignment that started it; an
            // iOS source is a host process, stopped by its own protocol.
            if (options.stop === "unprovable" || os === "android" && !(cleanupCheck && await cleanupCheck())) throw new Error("capture stop is unproven");
            stopped();
          })();
          return closing;
        },
      };
    }
    override async pipe(argv: readonly string[]): Promise<NativePipe> {
      assert.equal(argv[0], "/fixture/ffmpeg"); assert.ok(argv.includes("libx264"));
      stats.encoders++; stats.encodersOpen++;
      let open = true;
      return new FragmentEncoder({ close: () => { if (open) { open = false; stats.encodersOpen--; } } });
    }
  }
  const config: HostConfig = { url, stateDir: join(root, "runner"), enrollmentToken: enrollment, name: "remote-device-host", provider: os, storage: join(root, "devices"),
    videoEncoder: "/fixture/ffmpeg", templates: [image], capacity: { cpu: 8, memoryMiB: 8192, diskGiB: 32 }, pollIntervalSeconds: .25, concurrency: 4, ...options.config };
  const makeRunner = () => new HostRunner(config, { providerFactory: (settings, state) => new Device({ ...settings, transport: { run: async () => { throw new Error("Native SDK execution is forbidden in this fixture."); } } }, state) });
  let runner = makeRunner();
  await runner.start();
  t.after(async () => { await runner.close().catch(() => {}); await controller.close().catch(() => {}); rmSync(root, { recursive: true, force: true }); });
  const api = async (method: string, route: string, body?: unknown, token = admin) => {
    const response = await fetch(url + route, { method, headers: { Authorization: `Bearer ${token}`, ...(body === undefined ? {} : { "Content-Type": "application/json" }) }, ...(body === undefined ? {} : { body: JSON.stringify(body) }) });
    return { status: response.status, body: await response.json() as any };
  };
  const password = randomBytes(24).toString("hex");
  const manager = (await api("POST", "/v1/auth/setup", { username: "admin", password })).body.token as string;
  return { url, admin: manager, hostId: runner.identity!.id, stats, get runner() { return runner; }, image, api, root,
    async restartRunner(beforeStart) { await runner.close(); runner = makeRunner(); beforeStart?.(runner); await runner.start(); },
    async account(username) {
      const user = (await api("POST", "/v1/users", { id: randomUUID(), username }, manager)).body, invite = (await api("POST", `/v1/users/${user.id}/invite`, {}, manager)).body;
      return { session: (await api("POST", "/v1/auth/claim", { token: invite.token, password }, "")).body.token as string, id: user.id as string };
    },
    async device(owner) {
      const id = randomUUID(), request = { id, name: `device-${id.slice(0, 8)}`, templateId: image.id, resources: {} };
      // The host is placeable once its first environment check has been reported.
      await until(async () => (await api("GET", "/v1/hosts", undefined, manager)).body.hosts[0]?.placementReady === true, "a placeable host");
      const created = await api("POST", "/v1/machines", request, owner);
      assert.ok([200, 201].includes(created.status), JSON.stringify(created.body));
      await until(async () => { const m = (await api("GET", "/v1/machines", undefined, owner)).body.machines.find((item: RecordValue) => item.id === id); return m?.observed === "running"; }, "a running device");
      return id;
    },
    async reserved() { return ((await api("GET", "/v1/hosts", undefined, manager)).body.hosts as RecordValue[])[0]!.reserved as RecordValue; },
    async watch(token, machineId, request = {}) {
      const id = randomUUID(), stream = await new MachineLiveClient({ baseUrl: url, credential: token, allowLoopbackHttp: true }).watch(machineId, { id, ...request }, { timeoutMs: 20000 });
      return { id, stream, got: collect(stream) };
    },
  };
}
function captureJournal(root: string, machineId: string, id: string): string {
  return join(root, "runner", "work", "live", `${machineId}.${id}.json`);
}
const media = (stream: ReturnType<typeof collect>) => stream.segments.filter(s => s.kind === "media");

test("an owner and an administrator watch an owned device through its remote host; another account cannot, and viewers share one capture", { timeout: 120000 }, async t => {
  const f = await fixture(t), owner = await f.account("owner"), other = await f.account("other");
  const machineId = await f.device(owner.session), base = await f.reserved();
  const live = new MachineLiveClient({ baseUrl: f.url, credential: owner.session, allowLoopbackHttp: true });
  const mine = await f.watch(owner.session, machineId);
  await until(() => media(mine.got).length >= 5, "live segments for the owner");
  const view = await live.inspect(machineId, mine.id);
  assert.deepEqual([view.state, view.machineId, view.capability, view.leaseId], ["ready", machineId, "live", undefined]);
  assert.deepEqual(await f.reserved(), { ...base, cpu: Number(base.cpu) + 1, memoryMiB: Number(base.memoryMiB) + 256 });
  assert.equal(mine.got.segments[0]!.kind, "init"); assert.ok(mine.got.segments.every(s => liveSegmentValid(s.kind, s.data)));
  // An administrator watches the same device under their own credential: one capture, no new reservation.
  const admin = await f.watch(f.admin, machineId);
  await until(() => media(admin.got).length >= 5, "live segments for the administrator");
  assert.equal(f.stats.captures, 1); assert.equal(f.stats.encoders, 1);
  assert.equal((await new MachineLiveClient({ baseUrl: f.url, credential: f.admin, allowLoopbackHttp: true }).inspect(machineId, admin.id)).captureId, view.captureId);
  assert.deepEqual(await f.reserved(), { ...base, cpu: Number(base.cpu) + 1, memoryMiB: Number(base.memoryMiB) + 256 });
  for (const s of media(admin.got).slice(0, 3)) assert.deepEqual(media(mine.got).find(m => m.sequence === s.sequence)?.data ?? (await until(() => media(mine.got).some(m => m.sequence === s.sequence), "the same segment"), media(mine.got).find(m => m.sequence === s.sequence)!.data), s.data);
  // Another account sees no such device: it can neither create, read, close nor attach.
  assert.equal((await f.api("POST", `/v1/machines/${machineId}/live-views`, { id: randomUUID() }, other.session)).status, 404);
  assert.equal((await f.api("GET", `/v1/machines/${machineId}/live-views/${mine.id}`, undefined, other.session)).status, 404);
  assert.equal((await f.api("POST", `/v1/machines/${machineId}/live-views/${mine.id}/close`, {}, other.session)).status, 404);
  await assert.rejects(new MachineLiveClient({ baseUrl: f.url, credential: other.session, allowLoopbackHttp: true }).connect(view, { timeoutMs: 5000 }));
  // Views are bound to the credential that opened them: the administrator's is not the owner's to read or end.
  assert.equal((await f.api("GET", `/v1/machines/${machineId}/live-views/${admin.id}`, undefined, owner.session)).status, 404);
  // A token without machine access, and a host credential, are refused.
  const readOnly = (await f.api("POST", "/v1/auth/tokens", { id: randomUUID(), name: "read", scopes: ["machines:read"], expiresInSeconds: 600 }, owner.session)).body.token as string;
  assert.equal((await f.api("POST", `/v1/machines/${machineId}/live-views`, { id: randomUUID() }, readOnly)).status, 403);
  assert.equal((await f.api("POST", `/v1/machines/${machineId}/live-views`, { id: randomUUID() }, f.runner.identity!.credential)).status, 401);
  // Exact bodies and bounded lifetimes only.
  for (const body of [{}, { id: randomUUID(), member: "primary" }, { id: randomUUID(), ttlSeconds: 5 }, { id: "not-a-uuid" }]) assert.equal((await f.api("POST", `/v1/machines/${machineId}/live-views`, body, owner.session)).status, 400);
  // At most four viewers per device, whoever they are.
  const more = [await f.watch(owner.session, machineId), await f.watch(owner.session, machineId)];
  const over = await f.api("POST", `/v1/machines/${machineId}/live-views`, { id: randomUUID() }, f.admin);
  assert.equal(over.status, 429); assert.equal(over.body.code, "live_view_limit");
  // The capture stops when the last viewer has left, and its reservation follows the cleanup proof.
  for (const viewer of [...more, admin]) { viewer.stream.close(); await viewer.got.done; }
  await sleep(1000); assert.equal(f.stats.open, 1, "the capture still runs for the remaining viewer");
  mine.stream.close(); await mine.got.done;
  assert.ok(ordered(mine.got.segments)); assert.ok(ordered(admin.got.segments));
  await until(async () => f.stats.open === 0 && f.stats.encodersOpen === 0, "the capture to stop");
  await until(async () => (await f.api("GET", `/v1/machines/${machineId}/video-sessions/${view.captureId}`, undefined, owner.session)).body.cleaned === true, "positive capture cleanup");
  assert.deepEqual(await f.reserved(), base);
  assert.equal(f.stats.captures, 1); assert.equal(f.stats.peak, 1);
});

test("stopping a watched device ends its views, and its capture and compute are released", { timeout: 120000 }, async t => {
  const f = await fixture(t), owner = await f.account("owner");
  const machineId = await f.device(owner.session), base = await f.reserved();
  const viewer = await f.watch(owner.session, machineId);
  await until(() => media(viewer.got).length >= 3, "live segments");
  const capture = (await new MachineLiveClient({ baseUrl: f.url, credential: owner.session, allowLoopbackHttp: true }).inspect(machineId, viewer.id)).captureId;
  const session = () => f.api("GET", `/v1/machines/${machineId}/video-sessions/${capture}`, undefined, owner.session);
  // A deletion is refused while the device's capture is live.
  assert.equal((await f.api("POST", `/v1/machines/${machineId}/delete`, { id: randomUUID() }, owner.session)).status, 409);
  assert.equal((await f.api("POST", `/v1/machines/${machineId}/desired`, { state: "stopped" }, owner.session)).status, 200);
  const asked = Date.now();
  await viewer.got.done;
  assert.deepEqual(viewer.stream.ended, { reason: "device_stopped", source: "controller" });
  stoppedWithin(t, viewer.got, asked, "device stop");
  // Whichever came first, the runner's own recorder proof or the device's observed stop, releases it.
  await until(async () => (await session()).body.cleaned === true, "capture cleanup");
  assert.equal(f.stats.encodersOpen, 0);
  await until(async () => { const reserved = await f.reserved(); return reserved.cpu === Number(base.cpu) - 1 && reserved.memoryMiB === Number(base.memoryMiB) - 1024; }, "neither the stopped device's compute nor its capture reserved");
  // A stopped device has no live view.
  assert.equal((await f.api("POST", `/v1/machines/${machineId}/live-views`, { id: randomUUID() }, owner.session)).status, 409);
});

test("an Android capture whose recorder stop is unproven stays reserved until its device is observed stopped, then the device can be watched again", { timeout: 120000 }, async t => {
  // The device takes a second and a half to exit once it is told to stop.
  const f = await fixture(t, { stop: "unprovable", stopMs: 1500 }), owner = await f.account("owner");
  const machineId = await f.device(owner.session), base = await f.reserved();
  const viewer = await f.watch(owner.session, machineId);
  await until(() => media(viewer.got).length >= 3, "live segments");
  const capture = (await new MachineLiveClient({ baseUrl: f.url, credential: owner.session, allowLoopbackHttp: true }).inspect(machineId, viewer.id)).captureId;
  const session = () => f.api("GET", `/v1/machines/${machineId}/video-sessions/${capture}`, undefined, owner.session);
  viewer.stream.close(); await viewer.got.done;
  // The runner could not prove the guest recorder stopped: it reports only its own encoder's exit.
  await until(async () => (await session()).body.hostCleaned === true, "the runner's encoder receipt");
  const journal = JSON.parse(readFileSync(captureJournal(f.root, machineId, capture), "utf8"));
  assert.deepEqual([journal.state, journal.cleaned, journal.hostCleaned], ["unknown", false, true]);
  // That alone releases nothing while the device, and so possibly its recorder, still runs.
  await sleep(2000);
  assert.deepEqual([(await session()).body.state, (await session()).body.cleaned], ["disconnected", false]);
  assert.deepEqual(await f.reserved(), { ...base, cpu: Number(base.cpu) + 1, memoryMiB: Number(base.memoryMiB) + 256 });
  const blocked = await f.api("POST", `/v1/machines/${machineId}/live-views`, { id: randomUUID() }, owner.session);
  assert.equal(blocked.status, 409); assert.equal(blocked.body.code, "capture_cleanup_pending"); assert.equal(blocked.body.retryable, true);
  // The device's own observed stop is the recorder's proof: no administrator is needed. Being asked
  // to stop proves nothing. While its process is still there, and its recorder with it, the capture
  // stays held. (The session is read before the device, and a stop is final, so a device that is
  // not yet stopped means the session was read before the stop.)
  const observed = async () => (await f.api("GET", "/v1/machines", undefined, owner.session)).body.machines.find((m: RecordValue) => m.id === machineId)?.observed as string;
  assert.equal((await f.api("POST", `/v1/machines/${machineId}/desired`, { state: "stopped" }, owner.session)).status, 200);
  let stopping = 0;
  for (const asked = Date.now();;) {
    const before = (await session()).body, state = await observed();
    if (state === "stopped") break;
    assert.equal(before.cleaned, false, `the capture was released while the device was ${state}`);
    if (state === "stopping" && f.stats.open === 1) stopping++;
    assert.ok(Date.now() - asked < 20000, "the device stopped in time"); await sleep(50);
  }
  assert.ok(stopping > 0, "the device was observed stopping, its recorder still running, while the capture was held");
  assert.equal(f.stats.open, 0, "the recorder ended with the device's process before the provider reported it stopped");
  await until(async () => (await session()).body.cleaned === true, "cleanup settled by the device's observed stop");
  // Started again, the device can be watched again.
  assert.equal((await f.api("POST", `/v1/machines/${machineId}/desired`, { state: "running" }, owner.session)).status, 200);
  await until(async () => (await f.api("GET", "/v1/machines", undefined, owner.session)).body.machines.find((m: RecordValue) => m.id === machineId)?.observed === "running", "the restarted device");
  const again = await f.watch(owner.session, machineId);
  await until(() => media(again.got).length >= 2, "segments after the restart");
  again.stream.close(); await again.got.done;
});

test("a view ends when its credential is revoked, and an unprovable capture stop holds the reservation and blocks the device", { timeout: 180000 }, async t => {
  const f = await fixture(t, { os: "ios", config: { liveView: true }, stop: "unprovable" }), owner = await f.account("owner");
  const machineId = await f.device(owner.session), base = await f.reserved();
  const issued = (await f.api("POST", "/v1/auth/tokens", { id: randomUUID(), name: "viewer", scopes: ["machines:access"], expiresInSeconds: 600 }, owner.session)).body;
  const viewer = await f.watch(issued.token as string, machineId);
  await until(() => media(viewer.got).length >= 3, "live segments");
  assert.equal((await f.api("POST", `/v1/auth/tokens/${issued.id}/revoke`, {}, owner.session)).status, 200);
  const revoked = Date.now();
  await viewer.got.done;
  // The revoked token can no longer read why its view ended.
  assert.deepEqual(viewer.stream.ended, { reason: "credential_rejected", source: "controller" });
  stoppedWithin(t, viewer.got, revoked, "credential revocation");
  await until(() => f.stats.encodersOpen === 0, "the encoder to exit");
  // This iOS source could not be proven stopped (as idb's stop cannot on some installations): the
  // capture stays reserved. A device stop does not settle it, because the source is a host process.
  const captures = (await f.api("GET", "/v1/admin/system", undefined, f.admin)).body.sessions.filter((s: RecordValue) => s.machineId === machineId);
  assert.equal(captures.length, 1);
  const capture = captures[0].id as string, session = () => f.api("GET", `/v1/machines/${machineId}/video-sessions/${capture}`, undefined, owner.session);
  await until(async () => (await session()).body.state === "disconnected", "the ended capture");
  await sleep(3000);
  assert.deepEqual([(await session()).body.cleaned, (await session()).body.kind], [false, "live"]);
  assert.deepEqual(await f.reserved(), { ...base, cpu: Number(base.cpu) + 1, memoryMiB: Number(base.memoryMiB) + 256 });
  const refused = await f.api("POST", `/v1/machines/${machineId}/live-views`, { id: randomUUID() }, owner.session);
  assert.equal(refused.status, 409); assert.equal(refused.body.code, "capture_cleanup_pending");
  // A recording is refused while the unproven live capture still holds the device.
  const recording = await f.api("POST", `/v1/machines/${machineId}/video-sessions`, { id: randomUUID(), fps: 30, durationSeconds: 2, bitRate: 4_000_000 }, owner.session);
  assert.deepEqual([recording.status, recording.body.code, recording.body.retryable], [409, "device_live_view_active", false]);
  assert.equal((await f.api("POST", `/v1/machines/${machineId}/desired`, { state: "stopped" }, owner.session)).status, 200);
  await until(async () => (await f.api("GET", "/v1/machines", undefined, owner.session)).body.machines.find((m: RecordValue) => m.id === machineId)?.observed === "stopped", "a stopped device");
  assert.equal((await session()).body.cleaned, false);
  // The owner cannot abandon it; an administrator can, once its deadline has passed.
  assert.equal((await f.api("POST", `/v1/machines/${machineId}/video-sessions/${capture}/abandon`, { reason: "idb stop unconfirmed" }, owner.session)).status, 403);
  const abandon = () => f.api("POST", `/v1/machines/${machineId}/video-sessions/${capture}/abandon`, { reason: "idb stop unconfirmed; host inspected" }, f.admin);
  assert.equal((await abandon()).status, 409);
  using db = new DatabaseSync(join(f.root, "controller.sqlite"));
  db.exec("PRAGMA busy_timeout=5000");
  db.prepare("UPDATE mobile_video_sessions SET deadline=0 WHERE id=?").run(capture);
  assert.equal((await abandon()).status, 200);
  assert.equal((await session()).body.cleaned, false, "abandonment claims no cleanup");
});

test("iOS live view is off unless the host opts in, and a host without an encoder refuses without holding a reservation", { timeout: 60000 }, async t => {
  const f = await fixture(t, { os: "ios" }), owner = await f.account("owner");
  const machineId = await f.device(owner.session), base = await f.reserved();
  const client = new MachineLiveClient({ baseUrl: f.url, credential: owner.session, allowLoopbackHttp: true });
  const view = await client.create(machineId, { id: randomUUID() });
  // The host answers that it has no live capture for this device; nothing native ran.
  await assert.rejects(client.connect(view, { timeoutMs: 20000 }), (error: any) => error.code === "capability_unsupported");
  assert.equal(f.stats.captures, 0); assert.equal(f.stats.encoders, 0);
  await until(async () => (await f.api("GET", `/v1/machines/${machineId}/video-sessions/${view.captureId}`, undefined, owner.session)).body.cleaned === true, "the unused capture released");
  assert.deepEqual(await f.reserved(), base);
});

test("interactive PNG display stays independent of live and recording reservations", { timeout: 120000 }, async t => {
  let allowRecordingEnd = false;
  const opened = Promise.withResolvers<void>();
  const f = await fixture(t, { os: "ios", config: { liveView: true },
    recordingCanFinish: () => allowRecordingEnd, onRecordingOpen: opened.resolve });
  const owner = await f.account("owner"), machineId = await f.device(owner.session), other = await f.device(owner.session);
  const base = await f.reserved();
  const reserved = { ...base, cpu: Number(base.cpu) + 1, memoryMiB: Number(base.memoryMiB) + 256 };
  // An unresolved journal scopes capture refusal to the other device.
  saveRecord(captureJournal(f.root, other, randomUUID()), {
    machineId: other, generation: randomUUID(), state: "unknown", cleaned: false,
  });
  await f.runner.poll();
  const path = `/v1/machines/${machineId}/display-sessions`;
  const display = await f.api("POST", path, { id: randomUUID() }, owner.session);
  assert.equal(display.status, 201);
  const peer = await SessionConnection.connect(f.url, `${path}/${display.body.id}/${display.body.generation}`, owner.session);
  t.after(() => peer.close());
  assert.deepEqual(await peer.receive(10), { type: "ready", sessionId: display.body.id, generation: display.body.generation, capability: "display" });
  const screen = await DisplayClient.connect({
    sessionId: display.body.id,
    sendBytes: value => peer.sendBytes(value),
    sendControl: value => peer.sendControl(value),
    async receive(timeoutMs = 30000) {
      const message = await peer.receive(timeoutMs / 1000);
      return message instanceof Uint8Array ? Buffer.from(message) : message;
    },
    close: () => peer.close(),
  }, { decodeImage: (bytes, _format, width, height) => decodePng(bytes, width, height) });
  assert.deepEqual(await f.reserved(), base, "interactive PNG display holds no capture slot");

  const viewer = await f.watch(owner.session, machineId);
  await until(() => media(viewer.got).length >= 3, "live segments");
  assert.deepEqual(await f.reserved(), reserved);
  assert.deepEqual(await screen.screenshot(), displayFrame);
  viewer.stream.close(); await viewer.got.done;
  await until(async () => JSON.stringify(await f.reserved()) === JSON.stringify(base), "the live reservation released");

  const video = new MobileVideoClient({ baseUrl: f.url, credential: owner.session, allowLoopbackHttp: true });
  const session = await video.create(machineId, { id: randomUUID(), fps: 30, durationSeconds: 1, bitRate: 2_000_000 });
  const chunks: Buffer[] = [];
  const recording = (await video.connect(session, { timeoutMs: 20000 })).record({ write(bytes) { chunks.push(Buffer.from(bytes)); return bytes.length; } });
  void recording.catch(() => {});
  try {
    await opened.promise;
    assert.deepEqual(await screen.screenshot(), displayFrame);
    assert.equal(f.stats.screenshotsDuringRecording, 1);
    screen.close();
    await until(async () => (await f.api("GET", `${path}/${display.body.id}`, undefined, owner.session)).body.state === "disconnected",
      "the interactive display disconnected");
    assert.equal((await video.inspect(machineId, session.id)).state, "ready");
    assert.deepEqual(await f.reserved(), reserved, "closing interactive display leaves the recording reservation intact");
  } finally { allowRecordingEnd = true; }
  const finish = await recording;
  assert.equal(finish.bytes, Buffer.concat(chunks).length); assert.equal(finish.cleaned, true);
  assert.equal(f.stats.peak, 1, "one native capture at a time");
  assert.deepEqual(await f.reserved(), base);
});

test("an opted-in iOS host streams an owned simulator, and recording waits for the view's proven cleanup", { timeout: 120000 }, async t => {
  const f = await fixture(t, { os: "ios", config: { liveView: true } }), owner = await f.account("owner");
  const machineId = await f.device(owner.session), base = await f.reserved();
  const path = `/v1/machines/${machineId}/display-sessions`;
  const display = await f.api("POST", path, { id: randomUUID() }, owner.session);
  assert.equal(display.status, 201);
  const peer = await SessionConnection.connect(f.url, `${path}/${display.body.id}/${display.body.generation}`, owner.session);
  t.after(() => peer.close());
  assert.deepEqual(await peer.receive(10), { type: "ready", sessionId: display.body.id, generation: display.body.generation, capability: "display" });
  const screen = await DisplayClient.connect({
    sessionId: display.body.id,
    sendBytes: value => peer.sendBytes(value),
    sendControl: value => peer.sendControl(value),
    async receive(timeoutMs = 30000) {
      const message = await peer.receive(timeoutMs / 1000);
      return message instanceof Uint8Array ? Buffer.from(message) : message;
    },
    close: () => peer.close(),
  }, { decodeImage: (bytes, _format, width, height) => decodePng(bytes, width, height) });
  assert.deepEqual(await f.reserved(), base, "interactive PNG display holds no capture slot");
  const viewer = await f.watch(owner.session, machineId);
  await until(() => media(viewer.got).length >= 3, "live segments");
  const video = new MobileVideoClient({ baseUrl: f.url, credential: owner.session, allowLoopbackHttp: true });
  const request = { id: randomUUID(), fps: 30, durationSeconds: 2, bitRate: 2_000_000 };
  await assert.rejects(video.create(machineId, request), { code: "device_live_view_active" });
  viewer.stream.close(); await viewer.got.done;
  await until(async () => JSON.stringify(await f.reserved()) === JSON.stringify(base), "the live reservation released");
  const session = await video.create(machineId, request);
  const chunks: Buffer[] = [], finish = await (await video.connect(session, { timeoutMs: 20000 })).record({ write(bytes) { chunks.push(Buffer.from(bytes)); return bytes.length; } });
  assert.equal(finish.bytes, Buffer.concat(chunks).length); assert.equal(finish.cleaned, true);
  assert.equal(f.stats.peak, 1);
  // The host reaches the SDK only through the controller: a host credential opens no view.
  await assert.rejects(new MachineLiveClient({ baseUrl: f.url, credential: f.runner.identity!.credential, allowLoopbackHttp: true }).create(machineId, { id: randomUUID() }), (error: unknown) => error instanceof ConsumerServiceError && error.status === 401);
});

test("the dashboard relays an owned live view to a same-origin cookie session, including in-band renewal", { timeout: 60000 }, async t => {
  const f = await fixture(t), owner = await f.account("owner"), other = await f.account("other");
  const machineId = await f.device(owner.session);
  const dashboard = await startDashboard({ orchestratorUrl: f.url, listen: { host: "127.0.0.1", port: 0 } });
  t.after(() => dashboard.close());
  const home = `http://127.0.0.1:${dashboard.address.port}`, cookie = (token: string) => ({ Cookie: `canaveral_session=${token}`, Origin: home });
  const created = await fetch(`${home}/api/v1/machines/${machineId}/live-views`, { method: "POST", headers: { ...cookie(owner.session), "Content-Type": "application/json" }, body: JSON.stringify({ id: randomUUID(), ttlSeconds: 30 }) });
  assert.equal(created.status, 201);
  const view = await created.json() as { id: string; generation: string }, path = `/api/v1/machines/${machineId}/live-views/${view.id}/${view.generation}`;
  const open = (headers: Record<string, string>) => {
    const socket = new WebSocket(home.replace("http:", "ws:") + path, { protocols: ["canaveral-session-v1"], headers } as unknown as string[]);
    socket.binaryType = "arraybuffer";
    const inbox: (string | Buffer)[] = [];
    socket.onmessage = event => { inbox.push(typeof event.data === "string" ? event.data : Buffer.from(event.data as ArrayBuffer)); };
    return { socket, inbox, opened: new Promise<boolean>(resolve => { socket.onopen = () => resolve(true); socket.onerror = () => resolve(false); }) };
  };
  // No Origin, a foreign Origin, a bearer header and another account are refused; a plain GET is not a route.
  for (const headers of [{ Cookie: `canaveral_session=${owner.session}` }, { ...cookie(owner.session), Origin: "http://attacker.example" }, { Authorization: `Bearer ${owner.session}`, Origin: home }, cookie(other.session)]) assert.equal(await open(headers).opened, false);
  assert.equal((await fetch(home + path, { headers: cookie(owner.session) })).status, 404);
  const page = open(cookie(owner.session));
  assert.equal(await page.opened, true);
  const controls = () => page.inbox.filter((m): m is string => typeof m === "string").map(m => JSON.parse(m) as RecordValue);
  await until(() => controls().some(c => c.type === "segment") && page.inbox.some(m => Buffer.isBuffer(m)), "segments in the browser");
  assert.deepEqual(controls().slice(0, 3).map(c => c.type), ["ready", "live", "init"]);
  assert.deepEqual(controls()[1], { type: "live", mediaType: "video/mp4", codec: "avc1", fps: 30 });
  // The page renews through the same socket; the broker answers and the host never sees it.
  const ready = await (await fetch(`${home}/api/v1/machines/${machineId}/live-views/${view.id}`, { headers: cookie(owner.session) })).json() as { state: string; authorizationDeadline: string };
  assert.equal(ready.state, "ready");
  await sleep(1500);
  page.socket.send(JSON.stringify({ type: "renew" }));
  await until(() => controls().some(c => c.type === "renewal"), "a renewal reply");
  const renewal = controls().find(c => c.type === "renewal")!;
  assert.equal(renewal.renewed, true); assert.ok(Date.parse(String(renewal.authorizationDeadline)) > Date.parse(ready.authorizationDeadline));
  // Any other viewer message ends the session.
  page.socket.send(JSON.stringify({ type: "ack" }));
  await until(() => page.socket.readyState === WebSocket.CLOSED, "the relay to close");
  const closed = await fetch(`${home}/api/v1/machines/${machineId}/live-views/${view.id}/close`, { method: "POST", headers: { ...cookie(owner.session), "Content-Type": "application/json" }, body: "{}" });
  assert.equal(closed.status, 200); assert.equal((await closed.json() as { state: string }).state, "ended");
  assert.equal((await fetch(`${home}/api/v1/machines/${machineId}/live-views/${view.id}`, { headers: cookie(owner.session) })).status, 200);
});

test("live captures and recordings share the host's four video session slots", { timeout: 120000 }, async t => {
  const f = await fixture(t, { config: { capacity: { cpu: 16, memoryMiB: 16384, diskGiB: 64 } } }), owner = await f.account("owner");
  const devices: string[] = [];
  for (let i = 0; i < 5; i++) devices.push(await f.device(owner.session));
  // Three watched devices and one recording fill the host's four slots.
  const viewers = [];
  for (const machineId of devices.slice(0, 3)) viewers.push(await f.watch(owner.session, machineId));
  const video = new MobileVideoClient({ baseUrl: f.url, credential: owner.session, allowLoopbackHttp: true });
  const session = await video.create(devices[3]!, { id: randomUUID(), fps: 30, durationSeconds: 20, bitRate: 4_000_000 });
  for (const viewer of viewers) await until(() => media(viewer.got).length >= 2, "segments on every watched device");
  assert.equal(f.stats.captures, 3);
  // A new live capture cannot displace one already holding a slot.
  assert.equal((await f.api("POST", `/v1/machines/${devices[4]}/live-views`, { id: randomUUID() }, owner.session)).status, 429);
  // More viewers of an already watched device need no slot.
  const joined = await f.watch(owner.session, devices[0]!);
  await until(() => media(joined.got).length >= 2, "segments for a joining viewer");
  assert.equal(f.stats.captures, 3);
  const denied = { id: randomUUID(), fps: 30, durationSeconds: 2, bitRate: 4_000_000 };
  await assert.rejects(video.create(devices[4]!, denied), { status: 429 });
  const live = new MachineLiveClient({ baseUrl: f.url, credential: owner.session, allowLoopbackHttp: true });
  assert.equal((await live.inspect(devices[0]!, viewers[0]!.id)).state, "ready");
  assert.equal((await f.reserved()).cpu, 9, "the rejected recording did not take a slot");
  // Closing the first recording also frees its slot after the runner confirms cleanup.
  await video.close(devices[3]!, session.id);
  await until(async () => (await video.inspect(devices[3]!, session.id)).cleaned === true, "the closed recording's slot");
  const fifth = await f.watch(owner.session, devices[4]!);
  await until(() => media(fifth.got).length >= 2, "segments once a slot is free");
  for (const viewer of [...viewers, joined, fifth]) { viewer.stream.close(); await viewer.got.done; }
  await until(async () => Number((await f.reserved()).cpu) === 5, "every capture released");
  assert.ok(f.stats.peak <= 4);
});

test("when one of two viewers loses its authority the other keeps the same capture, without a gap or a second capture", { timeout: 120000 }, async t => {
  const f = await fixture(t), owner = await f.account("owner");
  const machineId = await f.device(owner.session), base = await f.reserved();
  const issued = (await f.api("POST", "/v1/auth/tokens", { id: randomUUID(), name: "viewer", scopes: ["machines:access"], expiresInSeconds: 600 }, owner.session)).body;
  const kept = await f.watch(owner.session, machineId), lost = await f.watch(issued.token as string, machineId);
  await until(() => media(kept.got).length >= 4 && media(lost.got).length >= 4, "segments for both viewers");
  assert.equal(lost.stream.view.captureId, kept.stream.view.captureId);
  assert.equal((await f.api("POST", `/v1/auth/tokens/${issued.id}/revoke`, {}, owner.session)).status, 200);
  const revoked = Date.now(), before = media(kept.got).length;
  await lost.got.done;
  assert.deepEqual(lost.stream.ended, { reason: "credential_rejected", source: "controller" });
  stoppedWithin(t, lost.got, revoked, "credential revocation beside another viewer");
  // The other viewer's capture went on: the same capture and run, every segment in sequence.
  await until(() => media(kept.got).length >= before + 12, "segments after the other viewer lost its authority");
  assert.equal(kept.stream.ended, undefined);
  const segments = media(kept.got);
  assert.ok(segments.every((s, i) => i === 0 || s.epoch === segments[0]!.epoch && s.sequence === segments[i - 1]!.sequence + 1), "one run without a gap");
  assert.deepEqual([f.stats.captures, f.stats.open, f.stats.peak, f.stats.encoders], [1, 1, 1, 1]);
  assert.deepEqual(await f.reserved(), { ...base, cpu: Number(base.cpu) + 1, memoryMiB: Number(base.memoryMiB) + 256 });
  // The same when the other viewer is closed by its holder instead.
  const closed = await f.watch(owner.session, machineId);
  await until(() => media(closed.got).length >= 2, "segments for a third viewer");
  await new MachineLiveClient({ baseUrl: f.url, credential: owner.session, allowLoopbackHttp: true }).close(machineId, closed.id);
  const at = Date.now(), count = media(kept.got).length;
  await closed.got.done;
  assert.deepEqual(closed.stream.ended, { reason: "closed", source: "controller" });
  stoppedWithin(t, closed.got, at, "close beside another viewer");
  await until(() => media(kept.got).length >= count + 8, "segments after another view was closed");
  assert.ok(ordered(kept.got.segments)); assert.equal(f.stats.captures, 1);
  kept.stream.close(); await kept.got.done;
  await until(async () => (await f.api("GET", `/v1/machines/${machineId}/video-sessions/${kept.stream.view.captureId}`, undefined, owner.session)).body.cleaned === true, "positive capture cleanup");
  assert.deepEqual(await f.reserved(), base);
});

test("a runner that stops proves its running capture clean first, and a view that arrives meanwhile is never attached or journaled", { timeout: 120000 }, async t => {
  const f = await fixture(t), owner = await f.account("owner");
  const watched = await f.device(owner.session), other = await f.device(owner.session), base = await f.reserved();
  const live = new MachineLiveClient({ baseUrl: f.url, credential: owner.session, allowLoopbackHttp: true });
  const session = async (machineId: string, capture: string) => (await f.api("GET", `/v1/machines/${machineId}/video-sessions/${capture}`, undefined, owner.session)).body;
  const viewer = await f.watch(owner.session, watched);
  await until(() => media(viewer.got).length >= 3, "live segments");
  const capture = viewer.stream.view.captureId;
  const send = f.runner.transport.request.bind(f.runner.transport);
  let saved: RecordValue | undefined;
  t.mock.method(f.runner.transport, "request", async (...args: Parameters<typeof send>) => {
    if (args[1].endsWith(`/video-sessions/${capture}/finish`)) {
      saved ??= JSON.parse(readFileSync(captureJournal(f.root, watched, capture), "utf8")) as RecordValue;
      // Hold the receipt so the controller does not close the broker before the
      // viewer can observe the host's in-band end. Then let the real receipt settle.
      await viewer.got.done;
    }
    return send(...args);
  });
  const id = randomUUID();
  const dispatched = Promise.withResolvers<void>(), hubClosing = Promise.withResolvers<void>(), lateDone = Promise.withResolvers<void>();
  const runner = f.runner as unknown as { launch(key: string, authorized: () => boolean, work: (context: HostWorkContext) => Promise<void>): void };
  const launch = runner.launch.bind(runner);
  t.mock.method(runner, "launch", (key: string, authorized: () => boolean, work: (context: HostWorkContext) => Promise<void>) => {
    if (key !== `live:${id}`) return launch(key, authorized, work);
    launch(key, authorized, async context => {
      dispatched.resolve();
      await hubClosing.promise;
      try { await work(context); } finally { lateDone.resolve(); }
    });
  });
  const close = LiveCaptureHub.prototype.close;
  t.mock.method(LiveCaptureHub.prototype, "close", async function (this: LiveCaptureHub) {
    const closing = close.call(this);
    hubClosing.resolve();
    await Promise.all([closing, lateDone.promise]);
  });
  let unjournaled = false, attachmentAttempts = 0;
  const acquire = LiveCaptureHub.prototype.acquire;
  t.mock.method(LiveCaptureHub.prototype, "acquire", function (this: LiveCaptureHub, ...args: Parameters<typeof acquire>) {
    try { return acquire.apply(this, args); }
    catch (error) {
      if (args[0].machineId === other) unjournaled = error instanceof LiveCaptureRefused && !error.journaled;
      throw error;
    }
  });
  const connect = SessionConnection.connect;
  t.mock.method(SessionConnection, "connect", (...args: Parameters<typeof connect>) => {
    if (args[1].includes(`/live-views/${id}/`)) { attachmentAttempts++; throw new Error("Unexpected late attachment"); }
    return connect(...args);
  });
  let late;
  try {
    late = await live.create(other, { id });
    await dispatched.promise;
    await f.runner.close();
  } finally { hubClosing.resolve(); lateDone.resolve(); }
  assert.equal(unjournaled, true, "the dispatched view reached the stopped hub without a journal");
  assert.equal(attachmentAttempts, 0);
  await viewer.got.done;
  // Its viewer is told by the host, in-band, that the capture is ending.
  assert.deepEqual(viewer.stream.ended, { reason: "capture_ended", source: "host" });
  // The running capture was stopped and proven while the runner still could, and reported.
  assert.deepEqual([saved?.state, saved?.cleaned], ["finished", true]);
  assert.deepEqual([f.stats.open, f.stats.encodersOpen], [0, 0]);
  assert.equal((await session(watched, capture)).cleaned, true, "the receipt reached the controller before the runner let go");
  // The late view was taken by no one: no journal, no attachment, nothing native.
  assert.equal(existsSync(captureJournal(f.root, other, late.captureId)), false);
  assert.equal(f.stats.captures, 1);
  assert.equal((await live.inspect(other, late.id)).state, "pending");
  assert.equal((await session(other, late.captureId)).state, "pending");
  // Its capture never had a host attached, so the controller releases it by itself: no receipt
  // is owed, and nothing is left for an administrator.
  assert.equal((await live.close(other, late.id)).state, "ended");
  const released = await session(other, late.captureId);
  assert.deepEqual([released.state, released.cleaned], ["disconnected", true]);
  assert.deepEqual(await f.reserved(), base);
});

test("concurrent admissions select one native capture reservation in either order", { timeout: 30000 }, async t => {
  const f = await fixture(t), owner = await f.account("owner"), machineId = await f.device(owner.session);
  const base = await f.reserved();
  const paths = {
    live: `/v1/machines/${machineId}/live-views`,
    record: `/v1/machines/${machineId}/video-sessions`,
  };
  const request = (kind: keyof typeof paths) => kind === "live"
    ? { id: randomUUID() }
    : { id: randomUUID(), fps: 30, durationSeconds: 3, bitRate: 4_000_000 };
  for (const first of ["live", "record"] as const) {
    const second = first === "live" ? "record" : "live";
    const data = Buffer.from(JSON.stringify(request(second))), started = Promise.withResolvers<void>();
    const late = Promise.withResolvers<{ status: number; code: string }>();
    const pending = httpRequest(f.url + paths[second], {
      method: "POST", headers: {
        Authorization: "Bearer " + owner.session, "Content-Type": "application/json", "Content-Length": data.length,
      },
    }, response => {
      const chunks: Buffer[] = [];
      response.on("data", data => chunks.push(data));
      response.on("error", late.reject);
      response.on("end", () => {
        try { late.resolve({ status: response.statusCode!, code: JSON.parse(Buffer.concat(chunks).toString()).code }); }
        catch (error) { late.reject(error); }
      });
    });
    pending.once("error", error => { started.reject(error); late.reject(error); });
    pending.write(data.subarray(0, 1), () => started.resolve());
    void late.promise.catch(() => {});
    await started.promise;
    try {
      const winner = await f.api("POST", paths[first], request(first), owner.session);
      assert.equal(winner.status, 201);
      pending.end(data.subarray(1));
      const refused = await late.promise;
      assert.equal(refused.status, 409);
      assert.equal(refused.code, first === "live" ? "device_live_view_active" : "device_recording_active");
      assert.equal(Number((await f.reserved()).cpu), Number(base.cpu) + 1);
      assert.equal((await f.api("POST", paths[first] + `/${winner.body.id}/close`, {}, owner.session)).status, 200);
      await until(async () => Number((await f.reserved()).cpu) === Number(base.cpu), "the winner's reservation released");
    } finally { pending.destroy(); }
  }
  assert.equal(f.stats.captures, 0, "both races completed before a consumer attached");
});

test("a restored flat journal fences its recorded device even when the sidecar names another", { timeout: 30000 }, async t => {
  const f = await fixture(t), owner = await f.account("owner"), machineId = await f.device(owner.session);
  const journalId = randomUUID(), work = join(f.root, "runner", "work", "live");
  saveRecord(join(work, `${journalId}.json`), { machineId, generation: randomUUID(), state: "started" });
  saveRecord(join(work, "owners", `${journalId}.json`), { machineId: randomUUID() });
  await f.restartRunner();

  const live = new MachineLiveClient({ baseUrl: f.url, credential: owner.session, allowLoopbackHttp: true });
  const view = await live.create(machineId, { id: randomUUID() });
  await assert.rejects(live.connect(view, { timeoutMs: 5000 }), { code: "capture_cleanup_unproven", retryable: false });
  assert.equal(f.stats.captures, 0);
});

test("an unreadable capture retains its reservation but allows stop proof and deletion after abandonment", { timeout: 30000 }, async t => {
  const f = await fixture(t, { stop: "unprovable" }), owner = await f.account("owner"), machineId = await f.device(owner.session);
  const route = `/v1/machines/${machineId}`;
  const viewer = await f.watch(owner.session, machineId), { captureId } = viewer.stream.view;
  const session = () => f.api("GET", `${route}/video-sessions/${captureId}`, undefined, owner.session);
  await until(() => media(viewer.got).length > 0, "live capture before journal damage");
  const send = f.runner.transport.request.bind(f.runner.transport), receipt = Promise.withResolvers<void>();
  const stop = Promise.withResolvers<string>();
  t.mock.method(f.runner.transport, "request", async (...args: Parameters<typeof send>) => {
    if (args[1].endsWith(`/video-sessions/${captureId}/finish`)) {
      receipt.resolve();
      throw new Error("Capture receipt unavailable.");
    }
    if (args[1].endsWith("/heartbeat")) {
      const state = (args[2].reports as Record<string, RecordValue>)[machineId]?.state;
      if (state === "stopped" || state === "unknown") stop.resolve(state);
    }
    return send(...args);
  });
  viewer.stream.close(); await viewer.got.done; await receipt.promise;
  await until(async () => (await session()).body.state === "disconnected", "the ended capture");
  const path = captureJournal(f.root, machineId, captureId);
  writeFileSync(path, "unreadable");
  await f.runner.poll();
  const cleanupRoute = `/v1/hosts/${f.hostId}/video-sessions/${captureId}/finish`;
  const { generation } = (await session()).body;
  for (const receipt of [{ cleaned: true }, { hostCleaned: true }]) {
    const refused = await f.api("POST", cleanupRoute, { generation, ...receipt }, f.runner.identity!.credential);
    assert.deepEqual([refused.status, refused.body.code], [409, "capture_journal_uncertain"]);
  }
  // Advance the ended session's abandonment deadline without a wall-clock wait.
  using db = new DatabaseSync(join(f.root, "controller.sqlite"));
  db.exec("PRAGMA busy_timeout=5000");
  db.prepare("UPDATE mobile_video_sessions SET deadline=0 WHERE id=?").run(captureId);
  assert.equal((await f.api("POST", `${route}/video-sessions/${captureId}/abandon`, { reason: "Journal unreadable" })).status, 200);
  const refused = await f.api("POST", `${route}/live-views`, { id: randomUUID() }, owner.session);
  assert.deepEqual([refused.status, refused.body.code], [409, "capture_journal_uncertain"]);

  assert.equal((await f.api("POST", `${route}/desired`, { state: "stopped" }, owner.session)).status, 200);
  assert.equal(await stop.promise, "stopped");
  await until(async () => (await f.api("GET", "/v1/machines", undefined, owner.session)).body.machines.some((m: RecordValue) => m.id === machineId && m.observed === "stopped"), "published device stop");
  assert.equal((await session()).body.cleaned, false);
  const guard = f.runner as unknown as { unprovenCapture(kind: "live", machineId: string, except: string): boolean };
  assert.equal(guard.unprovenCapture("live", machineId, randomUUID()), true);
  assert.equal((await f.reserved()).cpu, 1, "the abandoned capture still reserves capacity");
  assert.equal((await f.api("POST", `${route}/delete`, { id: randomUUID() }, owner.session)).status, 200);
  await until(async () => !(await f.api("GET", "/v1/machines", undefined, owner.session)).body.machines.some((m: RecordValue) => m.id === machineId), "device deletion");
  assert.equal((await f.reserved()).cpu, 1, "the marked host keeps the abandoned reservation held");
  rmSync(path);
  await f.restartRunner();
  assert.equal((await f.api("POST", `/v1/hosts/${f.hostId}/capture-recovery/clear`, await recoveryId(f))).status, 200);
  await until(async () => (await f.reserved()).cpu === 0, "operator clear and clean report to release the abandoned reservation");
  assert.equal(f.stats.captures, 1);
});

test("a runner refuses an older controller's unowned live assignment through the broker", { timeout: 30000 }, async t => {
  const f = await fixture(t), owner = await f.account("owner"), machineId = await f.device(owner.session);
  const send = f.runner.transport.request.bind(f.runner.transport);
  t.mock.method(f.runner.transport, "request", async (...args: Parameters<typeof send>) => {
    const reply = await send(...args);
    if (args[1].endsWith("/heartbeat")) {
      for (const machine of reply.machines as RecordValue[]) if (machine.id === machineId) delete machine.ownerId;
    }
    return reply;
  });
  const live = new MachineLiveClient({ baseUrl: f.url, credential: owner.session, allowLoopbackHttp: true });
  const view = await live.create(machineId, { id: randomUUID() });
  await assert.rejects(live.connect(view, { timeoutMs: 5000 }), { code: "session_incomplete" });
  await until(async () => (await f.api("GET", `/v1/machines/${machineId}/video-sessions/${view.captureId}`, undefined, owner.session)).body.cleaned === true, "receipt for the refused capture");
  assert.equal(f.stats.captures, 0);
});

test("journal refusal takes precedence while a second viewer waits for broker readiness", { timeout: 30000 }, async t => {
  const f = await fixture(t), owner = await f.account("owner"), machineId = await f.device(owner.session);
  const live = new MachineLiveClient({ baseUrl: f.url, credential: owner.session, allowLoopbackHttp: true });
  const video = new MobileVideoClient({ baseUrl: f.url, credential: owner.session, allowLoopbackHttp: true });
  const first = await f.watch(owner.session, machineId);
  t.after(() => first.stream.close());
  await until(() => media(first.got).length > 0, "the first viewer's media");

  const id = randomUUID(), waiting = Promise.withResolvers<void>();
  const connect = SessionConnection.connect.bind(SessionConnection);
  t.mock.method(SessionConnection, "connect", async (...args: Parameters<typeof connect>) => {
    const channel = await connect(...args);
    if (args[1].includes(`/live-views/${id}/`)) {
      const receive = channel.receive.bind(channel);
      t.mock.method(channel, "receive", (seconds?: number) => {
        waiting.resolve();
        return receive(seconds);
      });
    }
    return channel;
  });
  const second = await live.create(machineId, { id });
  assert.equal(second.captureId, first.stream.view.captureId);
  await waiting.promise;
  writeFileSync(captureJournal(f.root, machineId, randomUUID()), "{");
  await f.runner.poll();

  const error = { code: "capture_journal_uncertain", retryable: false };
  await assert.rejects(live.connect(second, { timeoutMs: 5000 }), error);
  await assert.rejects(video.create(machineId, { id: randomUUID(), fps: 30, durationSeconds: 1, bitRate: 1_000_000 }), error);
  assert.equal(f.stats.captures, 1);
  first.stream.close(); await first.got.done;
  await until(async () => (await video.inspect(machineId, second.captureId)).state === "disconnected", "ended capture");
  assert.equal((await video.inspect(machineId, second.captureId)).cleaned, false);
});

for (const damage of ["flat and scoped copies", "several scoped copies", "uppercase extension", "unparseable body", "duplicate fields",
  "unattributable legacy journal", "rolled back to started", "unknown state", "inconsistent cleanup evidence", "filename ownership mismatch"] as const) {
  test(`capture journals with ${damage} refuse both kinds without releasing a held capture`, { timeout: 30000 }, async t => {
    const f = await fixture(t), owner = await f.account("owner");
    const machineId = await f.device(owner.session), otherDevice = await f.device(owner.session);
    const video = new MobileVideoClient({ baseUrl: f.url, credential: owner.session, allowLoopbackHttp: true });
    const live = new MachineLiveClient({ baseUrl: f.url, credential: owner.session, allowLoopbackHttp: true });
    const viewer = await f.watch(owner.session, machineId);
    const { captureId } = viewer.stream.view;
    await until(() => media(viewer.got).length > 0, "a capture whose cleanup receipt will be lost");
    const finish = `/video-sessions/${captureId}/finish`, cleanupAttempted = Promise.withResolvers<void>();
    const originalSend = f.runner.transport.request.bind(f.runner.transport);
    t.mock.method(f.runner.transport, "request", async (...args: Parameters<typeof originalSend>) => {
      if (args[1].endsWith(finish)) { cleanupAttempted.resolve(); throw Error("Fixture dropped the cleanup receipt."); }
      return originalSend(...args);
    });
    viewer.stream.close(); await viewer.got.done; await cleanupAttempted.promise;
    const session = () => video.inspect(machineId, captureId);
    await until(async () => (await session()).state === "disconnected", "the ended capture");
    const { generation } = await session();
    await f.runner.poll();
    const before = await f.reserved();

    const scoped = captureJournal(f.root, machineId, captureId), work = join(f.root, "runner", "work", "live");
    const flat = join(work, `${captureId}.json`), otherScoped = captureJournal(f.root, otherDevice, captureId);
    const started = { generation, machineId, state: "started" };
    const receipts: RecordValue[] = [];
    let offending = scoped;
    await f.restartRunner(runner => {
      switch (damage) {
        case "flat and scoped copies":
          saveRecord(scoped, started);
          saveRecord(flat, { ...started, state: "attaching" });
          break;
        case "several scoped copies":
          saveRecord(scoped, { ...started, state: "attaching" });
          saveRecord(otherScoped, { ...started, machineId: otherDevice });
          break;
        case "uppercase extension":
          rmSync(scoped);
          offending = scoped.slice(0, -5) + ".JSON";
          saveRecord(offending, { ...started, state: "attaching" });
          break;
        case "unparseable body":
          writeFileSync(scoped, "{");
          break;
        case "duplicate fields":
          writeFileSync(scoped, JSON.stringify(started).slice(0, -1) + ',"state":"attaching"}');
          break;
        case "unattributable legacy journal":
          rmSync(scoped);
          offending = flat;
          saveRecord(flat, { generation, state: "attaching" });
          break;
        case "rolled back to started":
          saveRecord(scoped, started);
          break;
        case "unknown state":
          saveRecord(scoped, { ...started, state: "future_state", cleaned: true });
          break;
        case "inconsistent cleanup evidence":
          saveRecord(scoped, { ...started, cleaned: true });
          break;
        case "filename ownership mismatch":
          saveRecord(scoped, { ...started, machineId: otherDevice });
          break;
      }
      const send = runner.transport.request.bind(runner.transport);
      t.mock.method(runner.transport, "request", async (...args: Parameters<typeof send>) => {
        if (args[1].endsWith("/finish") && args[1].includes("/video-sessions/")) receipts.push(args[2]);
        return send(...args);
      });
    });
    // Publish the refusal and exercise any replay work still listed by the controller.
    await f.runner.poll(); await f.runner.step();
    const recording = { fps: 30 as const, durationSeconds: 1, bitRate: 1_000_000 };
    const assertRefusal = async () => {
      const error = { code: "capture_journal_uncertain", retryable: false };
      await assert.rejects(live.create(otherDevice, { id: randomUUID() }), error);
      await assert.rejects(video.create(otherDevice, { ...recording, id: randomUUID() }), error);
    };
    await assertRefusal();
    const diagnostics = (f.runner.captureHealth().checks as RecordValue[]).find(check => check.id === "capture-journals");
    if (damage === "rolled back to started") {
      const hosts = (await f.api("GET", "/v1/hosts")).body.hosts as RecordValue[];
      const status = hosts.find(host => host.id === f.hostId)?.captureRecovery as RecordValue;
      assert.ok((status.issues as RecordValue[]).some(issue => issue.id === captureId && String(issue.reason).includes("regressed")));
    } else assert.ok(String(diagnostics?.detail).includes(offending));
    if (damage === "flat and scoped copies") assert.ok(String(diagnostics?.detail).includes(flat));
    if (damage === "several scoped copies") assert.ok(String(diagnostics?.detail).includes(otherScoped));
    assert.deepEqual(receipts, []);
    assert.equal((await session()).cleaned, false);
    assert.deepEqual(await f.reserved(), before);
    assert.equal(f.stats.captures, 1);

    if (damage === "flat and scoped copies") {
      // Removing the files while the process is still running cannot lift the refusal.
      rmSync(flat); rmSync(scoped);
      await assertRefusal();
      await f.restartRunner();
      await f.runner.poll();
      await assertRefusal();
      const clear = `/v1/hosts/${f.hostId}/capture-recovery/clear`;
      assert.equal((await f.api("POST", clear, {}, owner.session)).status, 403);
      assert.equal((await f.api("POST", clear, await recoveryId(f))).body.captureRecovery.state, "awaiting_report");
      await f.runner.poll();
      await assertRefusal();
      assert.equal((await session()).cleaned, false, "a clean scan cannot hide a missing held capture");
    }
  });
}
