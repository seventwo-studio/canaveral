import assert from "node:assert/strict";
import { mkdirSync, mkdtempSync, readFileSync, realpathSync, rmSync, writeFileSync } from "node:fs";
import { randomUUID } from "node:crypto";
import { tmpdir } from "node:os";
import { dirname, join, resolve } from "node:path";
import { test } from "node:test";
import { createProvider } from "../../src/providers/index.ts";
import { assignmentFingerprint, saveRecord } from "../../src/runtime-process.ts";
import { legacyModuleFactories, LegacyProviderModule, RuntimeModule } from "../../src/host/modules/legacy-providers.ts";
import { HostModuleRegistry } from "../../src/host/modules/registry.ts";
import { arch, systemImage } from "../control/android-fixture.ts";

for (const kind of ["apple", "hyperv", "libvirt", "android", "ios"]) {
  test(`legacy ${kind} module preserves createProvider parity for the example config`, async () => {
    const config = JSON.parse(readFileSync(new URL(`../../../../examples/host-${kind}.json`, import.meta.url), "utf8"));
    const state = resolve("fixture-state");
    const direct = createProvider(config, state);
    const registry = await HostModuleRegistry.create([{ config, state }]);
    const module = registry.get(kind);
    assert.ok(module instanceof LegacyProviderModule);
    assert.equal(module.name, kind);
    assert.equal(module.provider.kind, kind);
    assert.equal(Object.getPrototypeOf(module.provider), Object.getPrototypeOf(direct));
    assert.deepEqual(Object.getOwnPropertyDescriptor(module.provider, "config")?.value, Object.getOwnPropertyDescriptor(direct, "config")?.value);
    assert.equal(module.provider.state, Object.getOwnPropertyDescriptor(direct, "state")?.value);
    assert.deepEqual(module.resources, { templates: config.templates, storage: [config.storage] });
    assert.deepEqual(module.capabilities, []);

    const injected = await HostModuleRegistry.create([{ config, state }], legacyModuleFactories(async (value, dir) => {
      assert.equal(value, config);
      assert.equal(dir, state);
      return direct;
    }));
    const wrapper = injected.get(kind);
    assert.ok(wrapper instanceof LegacyProviderModule);
    assert.equal(wrapper.provider, direct);
  });
}

test("Android check is read-only and startup invokes the existing provider's ADB setup once", async t => {
  const state = mkdtempSync(join(realpathSync(tmpdir()), "host-module-android-"));
  t.after(() => rmSync(state, { recursive: true, force: true }));
  for (const path of ["platform-tools/adb", "emulator/emulator", "cmdline-tools/latest/bin/avdmanager"]) {
    const file = join(state, path);
    mkdirSync(dirname(file), { recursive: true });
    writeFileSync(file, "");
  }
  mkdirSync(join(state, ...systemImage.split(";")), { recursive: true });
  const commands: (readonly string[])[] = [];
  const config = { provider: "android", hostPlatform: "linux", hostArch: arch, androidSDK: state, storage: state,
    templates: [{ os: "android", mode: "device", arch, device: { systemImage, profile: "pixel_6" } }],
    transport: { async run(argv: readonly string[]) { commands.push(argv); return { stdout: "", exitCode: 0 }; } },
  };
  const registry = await HostModuleRegistry.create([{ config, state }]);
  assert.equal((await registry.check()).get("android")?.state, "ready");
  assert.deepEqual(commands, []);
  assert.equal((await registry.start()).get("android")?.state, "ready");
  await registry.start();
  assert.deepEqual(commands, [[join(state, "platform-tools/adb"), "start-server"]]);
  await registry.close();
});

test("legacy reconcile keeps the ownership receipt and authorization in front of provider effects", async t => {
  const state = mkdtempSync(join(realpathSync(tmpdir()), "host-module-owner-"));
  t.after(() => rmSync(state, { recursive: true, force: true }));
  const machine = { id: randomUUID(), template: {}, resources: {}, lease: { id: randomUUID() } };
  const folder = join(state, "machines", machine.id);
  const image = {};
  const signal = new AbortController();
  let calls = 0;
  const registry = await HostModuleRegistry.create([{ config: { provider: "hyperv" }, state }], legacyModuleFactories(() => ({
    kind: "hyperv",
    async check() { return true; },
    async reconcile(m, i, f) {
      calls++;
      assert.equal(m, machine);
      assert.equal(i, image);
      assert.equal(f, folder);
      return { state: "running" };
    },
  })));
  await registry.start();
  const assignment = { machine, image, folder, authorized: () => true, signal: signal.signal };
  await assert.rejects(registry.reconcile("hyperv", assignment), { code: "ENOENT" });
  saveRecord(join(folder, "assignment.json"), { fingerprint: assignmentFingerprint(machine), leaseId: randomUUID() });
  await assert.rejects(registry.reconcile("hyperv", assignment), /ownership receipt differs/);
  saveRecord(join(folder, "assignment.json"), { fingerprint: assignmentFingerprint(machine), leaseId: machine.lease.id });
  await assert.rejects(registry.reconcile("hyperv", { ...assignment, authorized: () => false }), { code: "lease_ended" });
  assert.equal(calls, 0);
  assert.deepEqual(await registry.reconcile("hyperv", assignment), { state: "running" });
  assert.equal(calls, 1);
  signal.abort();
  await assert.rejects(registry.reconcile("hyperv", assignment), { code: "lease_ended" });
  await registry.close();
});

test("containerd and model modules report detection status without offering execution", async () => {
  const registry = await HostModuleRegistry.create(
    ["model", "containerd"].map(kind => ({ kind, config: {}, state: "/fixture/state" })),
    legacyModuleFactories(() => assert.fail("status modules must not create providers"), { platform: "linux", arch: "arm64", receipt: () => undefined,
      lstat: () => { throw Object.assign(new Error("Fixture path absent"), { code: "ENOENT" }); },
      run: async () => assert.fail("unconfigured status modules must not launch a tool") }),
  );
  const checks = await registry.check();
  assert.equal(checks.get("containerd")?.findings[0]?.code, "containerd_root_installer_required");
  assert.equal(checks.get("model")?.findings[0]?.code, "model_executor_not_configured");
  for (const name of ["containerd", "model"]) {
    const module = registry.get(name)!;
    assert.deepEqual(module.capabilities, []);
    assert.deepEqual(module.resources.templates, []);
    await assert.rejects(module.start(), { code: "capability_unsupported", retryable: false });
    await assert.rejects(module.reconcile({ machine: {}, image: {}, folder: "", authorized: () => true, signal: new AbortController().signal }),
      { code: "capability_unsupported", retryable: false });
  }
});

test("runtime modules retain legacy capability declarations and bound methods", () => {
  const closeTunnels = async () => {};
  const provider = {
    kind: "android", async check() {}, async reconcile() { return {}; }, closeTunnels,
  };
  const module = new RuntimeModule("android", "android", {}, "/fixture", provider);
  const adapters = module.adapters, capabilities = module.capabilities;
  const originalClose = adapters.network?.close;
  assert.ok(originalClose);
  provider.closeTunnels = async () => assert.fail("construction-time binding changed");
  assert.equal(module.adapters, adapters);
  assert.equal(module.capabilities, capabilities);
  assert.equal(module.adapters.network?.close, originalClose);
});
