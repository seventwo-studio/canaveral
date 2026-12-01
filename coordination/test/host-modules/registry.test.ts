import assert from "node:assert/strict";
import { test } from "node:test";
import { HostModuleRegistry } from "../../src/host/modules/registry.ts";
import type { Assignment, ModuleFactory, ModuleKind } from "../../src/protocol/host-module.ts";

const state = "/fixture/state";
const registration = (provider: string) => ({ config: { provider, name: "host" }, state });
const assignment: Assignment = { machine: {}, image: {}, folder: state, authorized: () => true, signal: new AbortController().signal };

function fixture(kind: ModuleKind, events: string[], fail?: "check" | "start" | "sweep" | "close" | "adapters"): ModuleFactory {
  return {
    kind,
    async create(config, moduleState, name = kind) {
      assert.equal(config.provider, kind);
      assert.equal(moduleState, state);
      events.push(`create:${kind}`);
      return {
        kind, name, capabilities: fail === "adapters" ? ["files"] : [], adapters: {},
        resources: { templates: [], storage: [] },
        async check() {
          events.push(`check:${kind}`);
          if (fail === "check") throw new Error("failed check");
          return { state: "ready", findings: [] };
        },
        async start() { events.push(`start:${kind}`); if (fail === "start") throw new Error("failed start"); },
        async reconcile(value) { assert.equal(value, assignment); events.push(`reconcile:${kind}`); return { state: "running" }; },
        async sweep(active) {
          assert.deepEqual([...active], ["active"]);
          events.push(`sweep:${kind}`);
          if (fail === "sweep") throw new Error("failed sweep");
          return { removed: [], retained: [] };
        },
        async close() {
          events.push(`close:${kind}`);
          if (fail === "close") throw new Error("failed close");
          return { clean: true, pending: [] };
        },
      };
    },
  };
}

test("constructs only configured modules and preserves legacy host settings", async () => {
  const events: string[] = [];
  const registry = await HostModuleRegistry.create(
    [{ ...registration("android"), name: "devices" }, registration("apple")],
    [fixture("apple", events), fixture("android", events), fixture("ios", events)],
  );
  assert.equal(registry.get("devices")?.kind, "android");
  assert.equal(registry.get("apple")?.kind, "apple");
  assert.equal(registry.get("host"), undefined);
  assert.deepEqual(events, ["create:android", "create:apple"]);
});

test("rejects unknown and unregistered kinds before invoking any factory", async () => {
  const events: string[] = [];
  for (const kind of ["toString", "external-module", "cold-storage"]) {
    await assert.rejects(HostModuleRegistry.create([registration("apple"), registration(kind)], [fixture("apple", events)]),
      { code: "unsupported_host_provider", status: 400 });
  }
  assert.deepEqual(events, []);
});

test("rejects duplicate names, kinds and factories before construction", async () => {
  const events: string[] = [];
  const apple = fixture("apple", events), ios = fixture("ios", events);
  await assert.rejects(HostModuleRegistry.create([registration("apple"), { ...registration("apple"), name: "second" }], [apple, ios]), /Duplicate/);
  await assert.rejects(HostModuleRegistry.create([registration("apple"), { ...registration("ios"), name: "apple" }], [apple, ios]), /Duplicate/);
  await assert.rejects(HostModuleRegistry.create([registration("apple")], [apple, apple]), /Duplicate/);
  assert.deepEqual(events, []);
});

test("runs lifecycle phases in configuration order and leaves reconcile order to the host", async () => {
  const events: string[] = [];
  const registry = await HostModuleRegistry.create([registration("ios"), registration("apple")], [
    fixture("apple", events), fixture("ios", events),
  ]);
  await assert.rejects(registry.reconcile("apple", assignment), { code: "capability_unsupported" });
  await Promise.all([registry.start(), registry.start()]);
  await registry.sweep(new Set(["active"]));
  assert.deepEqual(await registry.reconcile("apple", assignment), { state: "running" });
  await registry.reconcile("ios", assignment);
  await Promise.all([registry.close(), registry.close()]);
  await assert.rejects(registry.reconcile("apple", assignment), { code: "capability_unsupported" });
  assert.deepEqual(events, [
    "create:ios", "create:apple", "check:ios", "check:apple", "start:ios", "start:apple",
    "sweep:ios", "sweep:apple", "reconcile:apple", "reconcile:ios", "close:ios", "close:apple",
  ]);
});

test("fences failed modules and continues other lifecycle calls after a failure", async () => {
  const events: string[] = [];
  const registry = await HostModuleRegistry.create(
    ["ios", "libvirt", "hyperv", "apple", "android"].map(registration),
    [fixture("ios", events, "check"), fixture("libvirt", events, "start"), fixture("hyperv", events, "adapters"),
      fixture("apple", events, "sweep"), fixture("android", events, "close")],
  );
  const results = await registry.start();
  for (const name of ["ios", "libvirt", "hyperv", "missing"]) {
    if (name !== "missing") assert.equal(results.get(name)?.state, "unavailable");
    await assert.rejects(registry.reconcile(name, assignment), { code: "capability_unsupported", retryable: false });
  }
  assert.equal(results.get("android")?.state, "ready");
  assert.equal(events.includes("start:ios"), false);
  assert.equal(events.includes("start:hyperv"), false);
  assert.equal((await registry.sweep(new Set(["active"]))).get("apple")?.status, "rejected");
  assert.equal(events.at(-1), "sweep:android");
  assert.equal((await registry.close()).get("android")?.status, "rejected");
});
