import test from "node:test";
import assert from "node:assert/strict";
import { MobileProvider, SimulatorScreen, compactLength, dimensions, operationRequest } from "../../src/providers/mobile.ts";
import type { DeviceRequest, NativePipe, RecordValue } from "../../src/providers/mobile.ts";
import { ServiceError } from "../../src/errors.ts";
import { MOBILE_DISPLAY_CAPTURES_PER_HOST, MOBILE_DISPLAY_FRAME_DEADLINE_MS, SimulatorDisplays, mobileDisplayBoot, sameMobileDisplayBoot } from "../../src/providers/simulator-display.ts";
import { setTimeout as delay } from "node:timers/promises";
import { randomUUID } from "node:crypto";
import { tmpdir } from "node:os";
import { join } from "node:path";
import type { DisplayConnection } from "../../src/guest/display.ts";
import { androidFixture, displayFrame, iosFixture } from "./mobile-provider-fixture.ts";
const flush = () => new Promise<void>(resolve => setImmediate(resolve));
const refresh = Buffer.from([3, 0, 0, 0, 0, 0, 0, 32, 0, 24]);
const boot = { identity: "boot", startedAt: 1 };
const shot = () => ({ data: png().toString("base64") });
async function initialize(viewer: DisplayConnection) {
  assert.equal(Buffer.from((await viewer.read(12, 1))!).toString(), "RFB 003.008\n");
  await viewer.write(Buffer.from("RFB 003.008\n")); assert.deepEqual(await viewer.read(2, 1), Buffer.from([1, 1]));
  await viewer.write(Buffer.from([1])); assert.deepEqual(await viewer.read(4, 1), Buffer.alloc(4));
  await viewer.write(Buffer.from([1])); assert.equal((await viewer.read(65536, 1))?.length, 24 + "Canaveral display".length);
  await viewer.write(Buffer.from([2, 0, 0, 1, 255, 255, 254, 252]));
}
function png(width = 1080, height = 2400): Buffer { const value = Buffer.alloc(24); Buffer.from("89504e470d0a1a0a", "hex").copy(value); value.writeUInt32BE(13, 8); value.write("IHDR", 12); value.writeUInt32BE(width, 16); value.writeUInt32BE(height, 20); return value; }
function screen(system = "android") {
  const calls: DeviceRequest[] = []; let density = 3, observations = 0, allowed = true, frame = png();
  const provider = { control: async (_m: RecordValue, _i: RecordValue, _folder: string, request: DeviceRequest) => { calls.push(request); return { data: frame.toString("base64") }; }, displayDensity: async () => { observations++; return density; } };
  const value = new SimulatorScreen(provider, { id: "fixture" }, { os: system }, "/fixture", () => allowed); value.size = [1080, 2400];
  return { value, calls, get observations() { return observations; }, setDensity: (n: number) => { density = n; }, revoke: () => { allowed = false; }, rotate: () => { frame = png(2400, 1080); } };
}

test("PNG dimensions and TightPNG compact lengths preserve bounded binary framing", () => {
  assert.deepEqual(dimensions(png()), [1080, 2400]); assert.throws(() => dimensions(Buffer.from("not PNG"))); assert.throws(() => dimensions(png(0, 10))); assert.deepEqual(compactLength(128), Buffer.from([0x80, 1])); assert.deepEqual(compactLength(16384), Buffer.from([0x80, 0x80, 1])); assert.throws(() => compactLength(4194304));
});

test("iOS gestures use one scale observation, and unsupported scales dispatch no input", async () => {
  const f = screen("ios"); await f.value.pointer(1, 300, 600); await f.value.pointer(0, 600, 900);
  assert.deepEqual({ ...f.calls.at(-1)!.arguments, durationMs: 0 }, { x: 100, y: 200, toX: 200, toY: 300, durationMs: 0 }); assert.equal(f.observations, 1);
  await f.value.pointer(8, 300, 600); assert.equal(f.observations, 2);
  await f.value.key(true, 0xff0d); assert.deepEqual(f.calls.at(-1)!.arguments, { key: "40" }); await f.value.key(false, 0xff0d); assert.equal(f.calls.length, 3);
  for (const density of [0, -1, NaN, Infinity, 1e-320]) { const invalid = screen("ios"); invalid.setDensity(density); await invalid.value.pointer(1, 300, 600); await assert.rejects(invalid.value.pointer(0, 300, 600)); assert.deepEqual(invalid.calls, []); assert.equal(invalid.value.pressed, undefined); }
});

test("revocation, rotation and reset barriers cannot turn stale mouse-down into native input", async () => {
  const f = screen(); await f.value.pointer(1, 100, 200); assert.equal(f.value.resetInput(), true); await f.value.pointer(0, 100, 200); assert.deepEqual(f.calls, []);
  await f.value.pointer(1, 100, 200); f.rotate(); const frame = await f.value.frame(new Set([-260, -223])); assert.equal(frame.readUInt16BE(2), 2); assert.equal(frame.readInt32BE(12), -223); assert.equal(f.value.pressed, undefined);
  f.revoke(); const before = f.calls.length; await assert.rejects(f.value.capture(), /authorization/); assert.equal(f.calls.length, before);
});

test("private RFB duplex performs handshake, demand captures and discrete input without durable operations", async () => {
  const f = screen(), encodings = Buffer.alloc(12); encodings[0] = 2; encodings.writeUInt16BE(2, 2); encodings.writeInt32BE(-260, 4); encodings.writeInt32BE(-223, 8);
  const request = Buffer.from([3, 0, 0, 0, 0, 0, 4, 56, 9, 96]), pointer = (mask: number) => { const b = Buffer.alloc(6); b[0] = 5; b[1] = mask; b.writeUInt16BE(50, 2); b.writeUInt16BE(60, 4); return b; }, key = Buffer.alloc(8); key[0] = 4; key[1] = 1; key.writeUInt32BE(97, 4);
  const input = Buffer.concat([Buffer.from("RFB 003.008\n"), Buffer.from([1, 1]), encodings, request, pointer(1), pointer(0), key, request]), output: Buffer[] = []; let offset = 0, closed = false;
  const pipe: NativePipe = { read: async count => { const b = input.subarray(offset, offset + Math.min(count, 3)); offset += b.length; return b; }, write: async data => { output.push(Buffer.from(data)); return data.length; }, end: async () => {}, wait: async () => 0, close: async () => { closed = true; } };
  await assert.rejects(f.value.serve(pipe), /interrupted/);
  assert.equal(Buffer.concat(output).subarray(0, 12).toString(), "RFB 003.008\n"); assert.ok(closed); assert.equal(f.calls.filter(c => c.action === "screenshot").length, 3);
  assert.deepEqual(f.calls.filter(c => c.action !== "screenshot").map(c => [c.action, c.arguments]), [["tap", { x: 50, y: 60 }], ["text", { text: "a" }]]);
});

test("shared screenshot commands keep the per-device and host permits through viewer churn", async () => {
  const displays = new SimulatorDisplays(), release = Promise.withResolvers<void>(), admitted = Promise.withResolvers<void>();
  const starts: string[] = [];
  const provider = {
    async control(machine: RecordValue) {
      starts.push(String(machine.id));
      if (starts.length === MOBILE_DISPLAY_CAPTURES_PER_HOST) admitted.resolve();
      await release.promise;
      return { data: png().toString("base64") };
    },
    async displayDensity() { return 1; },
  };
  const open = (id: string) => displays.connect(provider, { id }, { os: "android" }, "/fixture", { identity: "boot", startedAt: 1 }, () => true);
  const original = Array.from({ length: MOBILE_DISPLAY_CAPTURES_PER_HOST }, (_, i) => open(String(i)));
  await admitted.promise;
  for (const viewer of original) await viewer.close();
  try {
    for (let i = 0; i < 20; i++) {
      const replacement = open("0");
      const excess = open("another");
      await flush();
      await excess.close();
      await replacement.close();
    }
    assert.deepEqual(starts, ["0", "1", "2", "3"]);
    const first = open("0"), second = open("0");
    release.resolve();
    assert.equal(Buffer.from((await first.read(12, 1))!).toString(), "RFB 003.008\n");
    assert.equal(Buffer.from((await second.read(12, 1))!).toString(), "RFB 003.008\n");
    assert.equal(starts.length, 5, "one new command serves both replacements");
    await first.close(); await second.close();
    const available = open("another");
    assert.equal(Buffer.from((await available.read(12, 1))!).toString(), "RFB 003.008\n");
    assert.equal(starts.length, 6);
    await available.close();
  } finally { release.resolve(); }
});

test("a transient frame failure is retried once for every waiting viewer", async t => {
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const displays = new SimulatorDisplays();
  let attempts = 0, fail = false;
  const provider = { async control() { if (fail && ++attempts === 1) throw new Error("temporary SDK failure"); return shot(); } };
  const open = () => displays.connect(provider, { id: "one" }, { os: "android" }, "/fixture", boot, () => true);
  const viewers = [open(), open()];
  await Promise.all(viewers.map(initialize));
  t.mock.timers.tick(250);
  fail = true;
  await Promise.all(viewers.map(viewer => viewer.write(Buffer.concat([refresh, refresh]))));
  await flush();
  if (!attempts) { t.mock.timers.tick(250); await flush(); }
  assert.equal(attempts, 1);
  t.mock.timers.tick(100); await flush();
  assert.equal(attempts, 2);
  const frames = await Promise.all(viewers.map(viewer => viewer.read(65536, 0)));
  assert.deepEqual(frames[0], frames[1]);
  assert.deepEqual(Buffer.from(frames[0]!).subarray(-24), png());
  await Promise.all(viewers.map(viewer => viewer.close()));
});

for (const platform of ["Android", "iOS", "deleted iOS"] as const) {
  test(`confirmed ${platform === "deleted iOS" ? "iOS deletion" : `${platform} stop`} ends display without taking another screenshot permit`, async t => {
    t.mock.timers.enable({ apis: ["setTimeout"] });
    const android = platform === "Android" ? androidFixture(t) : undefined;
    const ios = android ? undefined : iosFixture(t);
    const { provider, machine, image, root } = (android ?? ios)!;
    await provider.reconcile(machine, image, root);
    android?.setDevices({ "emulator-5554": "device" });
    const control = t.mock.method(provider, "control");
    const runtime = {
      control: (m: RecordValue, i: RecordValue, folder: string, request: RecordValue) => provider.control(m, i, folder, operationRequest(request)),
      displayEpoch: provider.displayEpoch.bind(provider),
      withDisplayAuthorization: provider.withDisplayAuthorization.bind(provider),
    };
    const displays = new SimulatorDisplays(), epoch = mobileDisplayBoot(runtime, machine, image, root);
    const current = () => sameMobileDisplayBoot(runtime, machine, image, root, epoch);
    const open = () => displays.connect(runtime, machine, image, root, epoch, current);
    const viewer = open(), idle = open();
    await Promise.all([initialize(viewer), initialize(idle)]);
    assert.equal(control.mock.callCount(), 1);
    t.mock.timers.tick(250);

    // ADB alone can lose the serial while its emulator is still running.
    if (android) android.setDevices({});
    else ios!.device.state = "Booting";
    await viewer.write(refresh);
    await flush();
    assert.equal(control.mock.callCount(), 2);
    assert.equal(current(), true);
    if (android) android.setDevices({ "emulator-5554": "device" });
    else ios!.device.state = "Booted";
    t.mock.timers.tick(100);
    await flush();
    const frame = await viewer.read(65536, 0);
    assert.deepEqual(Buffer.from(frame!).subarray(-displayFrame.length), displayFrame);
    assert.equal(control.mock.callCount(), 3);
    t.mock.timers.tick(250);

    if (android) { android.setDevices({}); android.setStopped(); }
    else if (platform === "deleted iOS") ios!.setInventory([]);
    else ios!.device.state = "Shutdown";
    await viewer.write(refresh);
    await flush();
    t.mock.timers.tick(250); // Per-viewer frame interval, measured with performance.now().
    await flush();
    assert.equal(control.mock.callCount(), 4);
    assert.equal(current(), false);
    await assert.rejects(viewer.read(65536, 0), { code: "lease_ended" });
    await assert.rejects(idle.read(65536, 0), { code: "lease_ended" });
    assert.throws(() => mobileDisplayBoot(runtime, machine, image, root));
    t.mock.timers.tick(100); await flush();
    t.mock.timers.tick(250); await flush();
    assert.equal(control.mock.callCount(), 4);
    await displays.close();
    if (platform === "iOS") {
      assert.equal((await provider.reconcile(machine, image, root)).state, "running");
      assert.notEqual(mobileDisplayBoot(runtime, machine, image, root).identity, epoch.identity);
    }
  });
}

test("five established devices take turns under four permits", async t => {
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const displays = new SimulatorDisplays(), started: string[] = [];
  const holds = Array.from({ length: 5 }, () => Promise.withResolvers<void>());
  let holdFrames = false, input = 0;
  const provider = {
    async control(machine: RecordValue, _image: RecordValue, _folder: string, request: RecordValue) {
      if (request.action === "text") { input++; return {}; }
      if (holdFrames) { started.push(String(machine.id)); await holds[Number(machine.id)]!.promise; }
      return shot();
    },
  };
  const viewers = holds.map((_, id) => displays.connect(provider, { id: String(id) }, { os: "android" }, "/fixture", boot, () => true));
  await Promise.all(viewers.map(initialize));
  t.mock.timers.tick(250);
  holdFrames = true;
  for (const viewer of viewers) await viewer.write(refresh);
  await flush(); t.mock.timers.tick(250); await flush();
  assert.equal(started.length, 4);
  assert.equal(new Set(started).size, 4);
  const waiting = viewers.findIndex((_, id) => !started.includes(String(id)));
  assert.notEqual(waiting, -1);
  const key = Buffer.alloc(8); key[0] = 4; key[1] = 1; key.writeUInt32BE(97, 4);
  await viewers[waiting]!.write(key);
  await flush();
  assert.equal(input, 1, "input reaches the provider even when every screenshot slot is occupied");
  holds[Number(started[0])]!.resolve();
  await flush();
  assert.equal(started.length, 5);
  assert.equal(started.at(-1), String(waiting));
  for (const hold of holds) hold.resolve();
  const frames = await Promise.all(viewers.map(viewer => viewer.read(65536, 1)));
  for (const frame of frames) assert.deepEqual(Buffer.from(frame!).subarray(-24), png());
  await Promise.all(viewers.map(viewer => viewer.close()));
});

test("persistent failure ends the frame after three attempts with a stable reason", async t => {
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const displays = new SimulatorDisplays();
  let attempts = 0;
  const provider = { async control() { attempts++; throw new Error("SDK unavailable"); } };
  const viewer = displays.connect(provider, { id: "one" }, { os: "android" }, "/fixture", boot, () => true);
  const failure = assert.rejects(viewer.read(12, 1), { code: "display_capture_unavailable" });
  await flush();
  assert.equal(attempts, 1);
  t.mock.timers.tick(100); await flush();
  assert.equal(attempts, 2);
  t.mock.timers.tick(250);
  await failure;
  assert.equal(attempts, 3);
});

test("a finite burst of waiting devices is drained in order", async t => {
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const displays = new SimulatorDisplays(), release = Promise.withResolvers<void>();
  const devices = Array.from({ length: 68 }, (_, id) => String(id));
  const started: string[] = [];
  const provider = { async control(machine: RecordValue) { started.push(String(machine.id)); await release.promise; return shot(); } };
  const viewers = devices.map(id => displays.connect(provider, { id }, { os: "android" }, "/fixture", boot, () => true));
  await flush();
  assert.deepEqual(started, devices.slice(0, MOBILE_DISPLAY_CAPTURES_PER_HOST));
  release.resolve();
  await Promise.all(viewers.map(async viewer => assert.ok((await viewer.read(12, 1))?.length)));
  assert.deepEqual(started, devices);
  await Promise.all(viewers.map(viewer => viewer.close()));
});

test("a frame deadline reports failure while native work keeps its permit until exit", async t => {
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const displays = new SimulatorDisplays(), hold = Promise.withResolvers<void>();
  const started: string[] = [];
  const provider = { async control(machine: RecordValue) { started.push(String(machine.id)); await hold.promise; return shot(); } };
  const open = (id: string) => displays.connect(provider, { id }, { os: "android" }, "/fixture", boot, () => true);
  const active = Array.from({ length: MOBILE_DISPLAY_CAPTURES_PER_HOST }, (_, id) => open(String(id)));
  await flush();
  t.mock.timers.tick(MOBILE_DISPLAY_FRAME_DEADLINE_MS);
  await flush();
  await Promise.all(active.map(viewer => assert.rejects(viewer.read(12, 1), { code: "display_capture_unavailable" })));
  const next = open("next");
  await flush();
  assert.equal(started.length, MOBILE_DISPLAY_CAPTURES_PER_HOST);
  hold.resolve();
  assert.equal(Buffer.from((await next.read(12, 1))!).toString(), "RFB 003.008\n");
  assert.equal(started.at(-1), "next");
  await next.close();
});

test("revoked queued and retrying viewers leave promptly without releasing another command's permit", async t => {
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const displays = new SimulatorDisplays(), starts: string[] = [];
  const holds = Array.from({ length: 4 }, () => Promise.withResolvers<void>());
  const provider = {
    async control(machine: RecordValue) {
      starts.push(String(machine.id));
      if (machine.id === "retry") throw new Error("temporary failure");
      await holds[Number(machine.id)]?.promise;
      return shot();
    },
  };
  const open = (id: string, check = () => true) => displays.connect(provider, { id }, { os: "android" }, "/fixture", boot, check);
  let retryAuthorized = true, queueAuthorized = true;
  const retry = open("retry", () => retryAuthorized);
  await flush();
  const active = holds.map((_, id) => open(String(id)));
  const queued = open("queued", () => queueAuthorized), next = open("next");
  await flush();
  assert.deepEqual(starts, ["retry", "0", "1", "2", "3"]);
  retryAuthorized = queueAuthorized = false;
  await assert.rejects(retry.read(12, 1), /authorization ended/);
  await assert.rejects(queued.read(12, 1), /authorization ended/);
  t.mock.timers.tick(400); await flush();
  assert.deepEqual(starts, ["retry", "0", "1", "2", "3"]);
  for (const hold of holds) hold.resolve();
  assert.equal(Buffer.from((await next.read(12, 1))!).toString(), "RFB 003.008\n");
  assert.deepEqual(starts, ["retry", "0", "1", "2", "3", "next"]);
  await Promise.all([...active, next].map(viewer => viewer.close()));
});

test("a slow reader hits the private output bound without delaying another viewer", async () => {
  const displays = new SimulatorDisplays(), frame = Buffer.alloc(3_400_000);
  png().copy(frame);
  const provider = { async control() { return { data: frame.toString("base64") }; }, async displayDensity() { return 1; } };
  const open = () => displays.connect(provider, { id: "shared" }, { os: "android" }, "/fixture", { identity: "boot", startedAt: 1 }, () => true);
  const slow = open(), fast = open();
  try {
    for (const viewer of [slow, fast]) {
      assert.equal(Buffer.from((await viewer.read(12, 1))!).toString(), "RFB 003.008\n");
      await viewer.write(Buffer.from("RFB 003.008\n")); assert.deepEqual(await viewer.read(2, 1), Buffer.from([1, 1]));
      await viewer.write(Buffer.from([1])); assert.deepEqual(await viewer.read(4, 1), Buffer.alloc(4));
      await viewer.write(Buffer.from([1])); assert.equal((await viewer.read(65536, 1))?.length, 24 + "Canaveral display".length);
      await viewer.write(Buffer.from([2, 0, 0, 1, 255, 255, 254, 252]));
    }
    const refresh = Buffer.from([3, 0, 0, 0, 0, 0, 0, 32, 0, 24]);
    for (let i = 0; i < 2; i++) {
      await slow.write(refresh);
      await fast.write(refresh);
      let bytes = 0;
      const size = 17 + compactLength(frame.length).length + frame.length;
      while (bytes < size) {
        const part = await fast.read(65536, 1);
        assert.ok(part?.length);
        bytes += part.length;
      }
      assert.equal(bytes, size);
      if (!i) await delay(275);
    }
    await assert.rejects(slow.read(65536, 1), /authorization ended/);
    assert.equal(await fast.cancelInput?.(), true);
  } finally { await slow.close(); await fast.close(); }
});

test("display checks provider execution and refuses leased and warm assignments before native work", async () => {
  const displays = new SimulatorDisplays(), checked: RecordValue[] = [];
  const provider = {
    executionAllowed(machine: RecordValue) { checked.push(machine); },
    async control() { assert.fail("unexpected provider command"); }
  };
  for (const member of [{ lease: { id: "leased" } }, { warm: { id: "held" } }]) {
    assert.throws(() => displays.connect(provider, { id: "device", ...member }, { os: "android" }, "/fixture",
      { identity: "boot", startedAt: 1 }, () => true), { code: "capability_unsupported" });
  }
  assert.equal(checked.length, 2);
  assert.throws(() => displays.connect({ ...provider, executionAllowed() { throw new ServiceError("Provider refused execution."); } },
    { id: "device" }, { os: "android" }, "/fixture", { identity: "boot", startedAt: 1 }, () => true), /Provider refused/);
  const changed: RecordValue = { id: "became-warm" };
  const viewer = displays.connect(provider, changed, { os: "android" }, "/fixture", { identity: "boot", startedAt: 1 }, () => true);
  changed.warm = { id: "hold" };
  await assert.rejects(viewer.read(12, 1), /authorization ended/);
  assert.equal(checked.length, 4, "provider authorization is checked again at dispatch");
});

test("a definite SDK spawn failure does not leave input uncertain", async () => {
  const provider = new MobileProvider({}, tmpdir()), states: string[] = [];
  await assert.rejects(provider.withDisplayAuthorization(() => true,
    () => provider.run([join(tmpdir(), randomUUID(), "missing-sdk")], { displayInput: true }),
    state => states.push(state)), /unavailable/);
  assert.deepEqual(states, ["pending", "confirmed"]);
});
