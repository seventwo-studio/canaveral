import test from "node:test";
import assert from "node:assert/strict";
import { MobileProvider, SimulatorScreen, compactLength, dimensions } from "../../src/providers/mobile.ts";
import type { DeviceRequest, NativePipe, RecordValue } from "../../src/providers/mobile.ts";
import { ServiceError } from "../../src/errors.ts";
import { MOBILE_DISPLAY_CAPTURES_PER_HOST, SimulatorDisplays } from "../../src/providers/simulator-display.ts";
import { setTimeout as delay } from "node:timers/promises";
import { randomUUID } from "node:crypto";
import { tmpdir } from "node:os";
import { join } from "node:path";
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
      await assert.rejects(excess.read(12, 1), /authorization ended/);
      await replacement.close();
    }
    assert.deepEqual(starts, ["0", "1", "2", "3"]);
    const first = open("0"), second = open("0");
    release.resolve();
    assert.equal(Buffer.from((await first.read(12, 1))!).toString(), "RFB 003.008\n");
    assert.equal(Buffer.from((await second.read(12, 1))!).toString(), "RFB 003.008\n");
    assert.equal(starts.length, 4);
    await first.close(); await second.close();
    const available = open("another");
    assert.equal(Buffer.from((await available.read(12, 1))!).toString(), "RFB 003.008\n");
    assert.equal(starts.length, 5);
    await available.close();
  } finally { release.resolve(); }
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
