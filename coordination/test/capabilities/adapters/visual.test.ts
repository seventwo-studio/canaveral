import assert from "node:assert/strict";
import { accessibilityAdapter } from "../../../src/host/modules/adapters/accessibility/index.ts";
import { displayAdapter } from "../../../src/host/modules/adapters/display/index.ts";
import { mobileInput } from "../../../src/host/modules/adapters/input/mobile.ts";
import { mobileControl } from "../../../src/host/modules/adapters/operations.ts";
import { accessibilityConformance, displayConformance, inputConformance } from "../../../src/protocol/capabilities/conformance/index.ts";
import type { ConformanceFixture } from "../../../src/protocol/capabilities/conformance/index.ts";
import type { AccessibilitySnapshot, DisplayRecordRequest } from "../../../src/protocol/capabilities/adapters.ts";
import { MAX_INSPECTION_BYTES, MAX_INSPECTION_NODES } from "../../../src/protocol/session-protocol.ts";
import { capabilityUnsupported } from "../../../src/protocol/capabilities/errors.ts";
import { identity, queuedFixture } from "./queued-fixture.ts";
import { fixtureStream } from "./streams.ts";

const png = Buffer.from("89504e470d0a1a0a0000000d494844520000000100000001", "hex").toString("base64");
const screenshot = { data: png, mediaType: "image/png", width: 1, height: 1 };
const channel = { async receive() { return null; }, async sendBytes() {}, async sendControl() {}, close() {} };
const imageFor = (os: string) => ({ os, mode: ["android", "ios"].includes(os) ? "device" : "desktop", guestAccess: true });

for (const runtime of ["android", "ios", "linux", "macos", "libvirt"] as const) {
  const os = runtime === "libvirt" ? "linux" : runtime;
  displayConformance(runtime, () => {
    const fixture = queuedFixture("display", { id: identity, ready: true }, imageFor(os));
    const key = { side: "host", message: { type: "error", code: "session_incomplete", message: "fixture", outcome: "unknown" } } as const;
    const brokers = { view: fixtureStream("display", "display", key), live: fixtureStream("display", "live", key),
      record: fixtureStream("display", "video", key) };
    let active: keyof typeof brokers = "view";
    const adapter = displayAdapter(os, async (_ctx, action) => { assert.equal(action, "screenshot"); return screenshot; }, {
      offered: () => true,
      async view() { fixture.effect("view"); }, async live() { fixture.effect("live"); }, async record() { fixture.effect("record"); },
    });
    const streamCase = (body: Record<string, unknown>, changed: Record<string, unknown>) => ({
      request: { body, id: identity }, changed: { request: { body: changed, id: identity } },
      assertResult: (reply: { result?: unknown }) => assert.equal((reply.result as { state: string }).state, "pending"),
    });
    return {
      ...fixture, adapter, limits: adapter.descriptor(fixture.context()).limits, boundaries: {}, seed() {},
      cases: {
        screenshot: [{ request: { body: {} }, assertResult: reply => assert.deepEqual(reply.result, screenshot) }],
        view: [streamCase({}, { selected: "other" })],
        live: [streamCase({ ttlSeconds: 30 }, { ttlSeconds: 40 })],
        record: [streamCase({ fps: 30, durationSeconds: 1, bitRate: 100000 }, { fps: 30, durationSeconds: 2, bitRate: 100000 })],
      },
      invoke(op, req, ctx) {
        const operations = adapter.descriptor(ctx).operations;
        if (!operations.includes(op)) return Promise.reject(capabilityUnsupported());
        if (op === "screenshot") return fixture.invoke(op, req, ctx, operations, () => adapter.screenshot!(ctx));
        active = op;
        return brokers[op].invoke(req, ctx, id => adapter[op]!(ctx, { ...req.body, id } as DisplayRecordRequest, channel));
      },
      stream: () => brokers[active].stream(),
    };
  });

  accessibilityConformance(runtime, () => {
    const fixture = queuedFixture("accessibility", { id: identity, ready: true }, imageFor(os));
    const empty: AccessibilitySnapshot = { snapshotId: identity, capturedAt: 0, source: "fixture", coordinateSpace: "screen-points",
      nodes: [], truncated: false, coverage: "fixture" };
    let snapshot = empty;
    const raw = os === "android" ? "<hierarchy/>" : '[{"role":"window"}]';
    const adapter = accessibilityAdapter(os, async (_ctx, action, args) => {
      if (action === "accessibility") return snapshot;
      if (action === "hierarchy") return { output: raw };
      assert.equal(action, "accessibility-action");
      fixture.effect(args);
      return {};
    });
    const request = { body: {} };
    const limits = adapter.descriptor(fixture.context()).limits;
    const act = { snapshotId: identity, nodeId: "1", nativeAction: "click" };
    const node = (index: number, depth: number, parentId: string | null) => ({
      id: String(index), depth, parentId, role: "", name: "", identifier: "", states: [], actions: [], properties: {}, bounds: null,
    });
    return {
      ...fixture, adapter, limits, seed(value) { snapshot = { ...empty, ...value as Partial<AccessibilitySnapshot> }; },
      cases: {
        tree: [{ request, assertResult: reply => assert.deepEqual(reply.result, empty) }],
        raw: [{ request, assertResult: reply => assert.deepEqual(reply.result, os === "android" ? raw : JSON.parse(raw)) }],
        act: [{ request: { id: identity, body: act }, changed: { request: { id: identity, body: { ...act, nodeId: "2" } } },
          assertResult: reply => assert.equal(reply.receipt?.state, "succeeded") }],
      },
      invoke(op, req, ctx) {
        return fixture.invoke(op, req, ctx, adapter.descriptor(ctx).operations, () =>
          op === "act" ? adapter.act!(ctx, req.body as typeof act) : adapter[op]!(ctx));
      },
      boundaries: {
        snapshotBytes: {
          async at(f) {
            const size = MAX_INSPECTION_BYTES - Buffer.byteLength(JSON.stringify({ ...empty, fixture: "" }));
            await f.seed({ fixture: "x".repeat(size) });
            await f.invoke("tree", request, f.context());
          },
          async over(f) {
            await f.seed({ fixture: "x".repeat(MAX_INSPECTION_BYTES) });
            return f.invoke("tree", request, f.context());
          },
          refusal: { status: 413, code: "payload_too_large" },
        },
        nodes: {
          async at(f) {
            await f.seed({ nodes: Array.from({ length: MAX_INSPECTION_NODES }, (_, i) => node(i, 0, null)) });
            await f.invoke("tree", request, f.context());
          },
          async over(f) {
            await f.seed({ nodes: Array.from({ length: MAX_INSPECTION_NODES + 1 }, (_, i) => node(i, 0, null)) });
            return f.invoke("tree", request, f.context());
          },
          refusal: { status: 409, code: "conflict" },
        },
        depth: {
          async at(f) {
            await f.seed({ nodes: Array.from({ length: 31 }, (_, i) => node(i, i, i ? String(i - 1) : null)) });
            await f.invoke("tree", request, f.context());
          },
          async over(f) {
            await f.seed({ nodes: Array.from({ length: 32 }, (_, i) => node(i, i, i ? String(i - 1) : null)) });
            return f.invoke("tree", request, f.context());
          },
          refusal: { status: 409, code: "conflict" },
        },
      },
    };
  });
}
for (const os of ["android", "ios"] as const) {
  inputConformance(os, () => {
    const fixture = queuedFixture("input", { id: identity, ready: true }, imageFor(os));
    const adapter = mobileInput(os, mobileControl({
      withOperationAuthority: (_check, work) => work(),
      async control(_m, _i, _f, request) { fixture.effect(request); return {}; },
    }));
    const vectors = {
      tap: [{ x: 1, y: 1 }, { x: 2, y: 1 }],
      swipe: [{ x: 1, y: 1, toX: 2, toY: 2, durationMs: 200 }, { x: 1, y: 1, toX: 2, toY: 2, durationMs: 300 }],
      text: [{ text: "hello" }, { text: "world" }], key: [{ key: "3" }, { key: "4" }],
      rotate: [{ orientation: "PORTRAIT" }, { orientation: "LANDSCAPE_LEFT" }],
      location: [{ latitude: 0, longitude: 0 }, { latitude: 1, longitude: 1 }],
    };
    const cases: ConformanceFixture<"input">["cases"] = {};
    for (const op of adapter.descriptor(fixture.context()).operations) {
      const [body, changed] = vectors[op];
      cases[op] = [{ request: { id: identity, body: body! }, changed: { request: { id: identity, body: changed! } },
        assertResult: reply => assert.equal(reply.receipt?.state, "succeeded") }];
    }
    return {
      ...fixture, adapter, limits: adapter.descriptor(fixture.context()).limits, cases, boundaries: {}, seed() {},
      invoke(op, req, ctx) {
        return fixture.invoke(op, req, ctx, adapter.descriptor(ctx).operations, () => adapter[op]!({ ...ctx, operationId: req.id! }, req.body as never));
      },
    };
  });
}
