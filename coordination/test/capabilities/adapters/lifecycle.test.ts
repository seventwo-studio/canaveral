import assert from "node:assert/strict";
import { lifecycleAdapter } from "../../../src/host/modules/adapters/lifecycle/index.ts";
import { lifecycleConformance } from "../../../src/protocol/capabilities/conformance/index.ts";
import type { LifecycleAdapter } from "../../../src/protocol/capabilities/adapters.ts";
import type { ConformanceFixture } from "../../../src/protocol/capabilities/conformance/index.ts";
import { identity, queuedFixture } from "./queued-fixture.ts";

for (const [runtime, os] of [
  ["apple", "macos"], ["apple", "linux"], ["libvirt", "linux"], ["hyperv", "windows"], ["android", "android"], ["ios", "ios"],
] as const) {
  lifecycleConformance(`${runtime}/${os}`, () => {
    const fixture = queuedFixture("lifecycle", { id: identity, ownerId: "owner" }, { os, mode: os === runtime ? "device" : "desktop" });
    let desired: string | undefined;
    const adapter = lifecycleAdapter(runtime, {
      ready: () => true,
      supports: () => true,
      async desired(_ctx, state) {
        if (desired !== state) fixture.effect(state);
        desired = state;
      },
      async request(_ctx, operation) { fixture.effect(operation); },
    });
    const descriptor = adapter.descriptor(fixture.context());
    const cases: ConformanceFixture<"lifecycle">["cases"] = {};
    for (const operation of descriptor.operations) {
      if (operation === "start" || operation === "stop") {
        cases[operation] = [{ request: { body: {} }, assertResult: reply => assert.equal(reply.result, operation === "start" ? "running" : "stopped") }];
      } else {
        const body = operation === "abandon" ? { confirmMachineId: identity, loss: "host" } :
          operation === "park-abort" || operation === "restore-abort" ? { operationId: identity } : {};
        cases[operation] = [{
          request: { id: identity, body },
          changed: { request: { id: identity, body: { ...body, fixtureChanged: true } } },
          assertResult: reply => assert.equal(reply.receipt?.result, operation),
        }];
      }
    }
    return {
      ...fixture, adapter, cases, limits: {}, boundaries: {}, seed() {},
      invoke(operation, request, ctx) {
        const run = adapter[operation] as ((ctx: Parameters<NonNullable<LifecycleAdapter["start"]>>[0], body: typeof request.body) => Promise<void>);
        return fixture.invoke(operation, request, ctx, adapter.descriptor(ctx).operations, async () => {
          await run(ctx, request.body);
          return request.id ? fixture.observe().effects.at(-1) : desired;
        });
      },
    };
  });
}
