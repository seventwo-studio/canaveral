import assert from "node:assert/strict";
import { mkdtempSync, realpathSync, readdirSync, readFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, relative } from "node:path";
import { fileURLToPath } from "node:url";
import test from "node:test";
import { HostRunner } from "../../src/host.ts";
import { loadHostConfig } from "../../src/protocol/templates.ts";
import { AndroidProvider } from "../../src/providers/android.ts";
import type { RecordValue } from "../../src/runtime-process.ts";

const root = fileURLToPath(new URL("../../../../", import.meta.url));
const examples = join(root, "examples");
const baseline = join(root, "coordination/test/host-modules/stage-2.json");
const cases = Object.fromEntries(readdirSync(examples).filter(file => /^host-.*\.json$/.test(file))
  .map(file => [file, loadHostConfig(join(examples, file))] as const)) as Record<string, RecordValue>;
// Inline fixtures cover the physical-host catalogue forms used by the host-runner tests.
for (const [provider, runtimes] of [
  ["macos", { ios: {}, apple: {}, android: {} }],
  ["linux", ["android", "libvirt"]],
  ["windows", ["hyperv"]],
] as const) {
  cases[`fixture-${provider}`] = { name: provider, provider, runtimes, storage: "/fixture/disks",
    templates: [], capacity: { cpu: 4, memoryMiB: 8192, diskGiB: 40 } };
}

async function observe(config: RecordValue) {
  const stateDir = mkdtempSync(join(realpathSync(tmpdir()), "canaveral-parity-"));
  const events: string[] = [];
  let heartbeat: RecordValue | undefined;
  const runner = new HostRunner({
    ...config, url: "http://localhost", stateDir, enrollmentToken: "fixture".repeat(8), pressure: { enabled: false },
    ...(config.runtimes && !Array.isArray(config.runtimes) ?
      { runtimes: { ...config.runtimes as object, apple: { stateDirectory: join(stateDir, "apple") } } } : {}),
  }, {
    platform: config.provider === "ios" || config.provider === "macos" ? "darwin" : "linux",
    clock: { now: () => 10, wall: () => 1000, suspendAware: true },
    inference: { execute: async () => ({}) },
    guest: { control: async () => ({}) },
    transport: { request: async (_method, path, body) => {
      if (path.endsWith("/heartbeat")) heartbeat = body;
      return { machines: [] };
    } },
    providerFactory(settings, state) {
      const kind = String(settings.provider);
      events.push(`create:${kind}`);
      const mobile = kind === "android" || kind === "ios";
      return Object.assign(kind === "android" ? Object.create(AndroidProvider.prototype) : {}, {
        kind, state, config: settings,
        check: async () => { events.push(`check:${kind}`); },
        reconcile: async () => ({}),
        sweep: async () => { events.push(`sweep:${kind}`); },
        close: async () => { events.push(`close:${kind}`); },
        ...(mobile ? { transport: { shells: true }, control() {}, displayDensity() {}, displayEpoch() {},
          withDisplayAuthorization() {}, executionAllowed() {}, runtimeOperation() {}, baselineInventory: () => [] } : {}),
        ...(kind === "apple" ? { guestHelperBinding() {} } : {}),
      });
    },
  });
  const capabilities = ({ name: _name, capacity: _capacity, templates: _templates, ...fields }: RecordValue) => fields;
  const clean = <T>(value: T): T => JSON.parse(JSON.stringify(value).replaceAll(stateDir, "$state").replaceAll(root, "$repo/"));
  try {
    await runner.initializeProviders();
    const runtimes = [...runner.runtimes].map(([name, runtime]) => ({ name, kind: runtime.kind,
      state: relative(stateDir, runtime.state!), storage: runtime.config?.storage,
      templates: (runtime.config?.templates as RecordValue[]).map(t => t.id) }));
    await runner.connect();
    await runner.checkEnvironment();
    await runner.poll();
    assert.ok(heartbeat);
    await runner.close();
    return clean({ runtimes, offer: capabilities(runner.offer), heartbeat: {
      offer: capabilities(heartbeat.offer as RecordValue), upkeep: heartbeat.upkeep,
      hostOperationReports: heartbeat.hostOperationReports, baselines: heartbeat.baselines, health: heartbeat.health,
    }, events });
  } finally {
    await runner.close();
    rmSync(stateDir, { recursive: true, force: true });
  }
}

// Captured from HostRunner at 39cb0d4 with the same injected portable providers.
const expected = JSON.parse(readFileSync(baseline, "utf8")) as Record<string, unknown>;
assert.deepEqual(Object.keys(cases).sort(), Object.keys(expected).sort());
for (const [name, config] of Object.entries(cases)) {
  test(`Stage 2 runtime, capability and lifecycle parity for ${name}`, async () => {
    assert.deepEqual(await observe(config), expected[name]);
  });
}
