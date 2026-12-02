import assert from "node:assert/strict";
import { mkdirSync } from "node:fs";
import { join } from "node:path";
import { mobileControl } from "../../../src/host/modules/adapters/operations.ts";
import { mobileProvider, mobileRecords } from "./mobile-fixture.ts";
import { mobileApps } from "../../../src/host/modules/adapters/apps/mobile.ts";
import { androidNetwork } from "../../../src/host/modules/adapters/network/android.ts";
import type { ArtifactReceipt } from "../../../src/protocol/capabilities/adapters.ts";
import { appsConformance, networkConformance } from "../../../src/protocol/capabilities/conformance/index.ts";
import type { ConformanceFixture } from "../../../src/protocol/capabilities/conformance/index.ts";
import { capabilityUnsupported } from "../../../src/protocol/capabilities/errors.ts";
import { identity, queuedFixture } from "./queued-fixture.ts";
import { fixtureStream } from "./streams.ts";

const digest = "f".repeat(64), artifactId = "bbbbbbbb-bbbb-bbbb-bbbb-bbbbbbbbbbbb";
const channel = { async receive() { return null; }, async sendBytes() {}, async sendControl() {}, close() {} };
for (const os of ["android", "ios"] as const) {
  appsConformance(os, () => {
    const { machine, image } = mobileRecords(os);
    const fixture = queuedFixture("apps", machine, image);
    const { folder } = fixture.context();
    const provider = mobileProvider(os, folder, machine, image, argv => {
      if (argv.at(-1)?.includes("list") && argv.at(-1)?.includes("packages")) return "package:fixture.app\n";
      if (argv.includes("listapps")) return "{ fixture.app = { }; }";
      if (argv.includes("logcat") || argv.includes("log")) return "fixture log";
      fixture.effect(argv);
      return "";
    });
    mkdirSync(join(provider.storage(machine, image), "operations"));
    const adapter = mobileApps(os, mobileControl(provider), {
      async upload(_ctx, request) {
        fixture.effect(request);
        const receipt: ArtifactReceipt = { ...request, target: `machine:${identity}`, received: 0, state: "uploading", chunkBytes: 524288 };
        return {
          async read() { return receipt; }, async write(_offset, data) { receipt.received += data.length; return receipt; },
          async complete() { receipt.state = "ready"; return receipt; },
          async delete() { receipt.state = "deleted"; return receipt; },
        };
      },
      async installUploaded(_ctx, request) { fixture.effect(request); },
      async "inspect-install"(ctx, request) { return provider.inspectInstall(ctx.machine, ctx.image, { ...request }); },
    });
    const format = os === "android" ? "apk" : "ios-app-tar";
    const upload = { format, bytes: 1, sha256: digest };
    const installed = { artifact: "fixture" };
    const inspect = { artifact: artifactId, operation: identity };
    const paths = (body: Record<string, unknown>) => ({
      traversal: { body: { ...body, artifact: "../artifact" } },
      link: { body: { ...body, artifact: "/linked/artifact" } },
      namespace: { body: { ...body, artifact: "lease:other:primary" } },
    });
    const request = (body: Record<string, unknown>) => ({ id: identity, body });
    const mutate = (body: Record<string, unknown>, changed: Record<string, unknown>) => ({
      request: request(body), changed: { request: request(changed) },
      assertResult: (reply: { receipt?: { state: string } }) => assert.equal(reply.receipt?.state, "succeeded"),
    });
    const cases: ConformanceFixture<"apps">["cases"] = {
      list: [{ request: { body: {} }, assertResult: reply => assert.deepEqual(reply.result, { apps: [{ app: "fixture.app" }] }) }],
      logs: [{ request: { body: {} }, assertResult: reply => assert.deepEqual(reply.result, { output: "fixture log" }) }],
      upload: [mutate(upload, { ...upload, bytes: 2 })],
      install: [{ ...mutate(installed, { artifact: "alternate" }), paths: paths(installed) }],
      "inspect-install": [{ request: { body: inspect }, paths: paths(inspect), assertResult: reply => assert.deepEqual(reply.result, { ...inspect, providerReceipt: "absent", stagedArtifacts: os === "ios" ? "absent" : "not-inspectable", artifactCleaned: true }) }],
      launch: [mutate({ app: "fixture.app" }, { app: "other.app" })],
      terminate: [mutate({ app: "fixture.app" }, { app: "other.app" })],
      uninstall: [mutate({ app: "fixture.app" }, { app: "other.app" })],
      "open-url": [mutate({ url: "https://example.invalid" }, { url: "https://other.invalid" })],
      permission: [mutate({ app: "fixture.app", permission: "camera", state: "grant" }, { app: "fixture.app", permission: "camera", state: "revoke" })],
    };
    return {
      ...fixture, adapter, cases, limits: {}, boundaries: {}, seed() {},
      invoke(op, req, ctx) {
        return fixture.invoke(op, req, ctx, adapter.descriptor(ctx).operations, async operationContext => {
          if (op === "upload") {
            const handle = await adapter.upload!(operationContext, { id: identity, ...req.body } as never);
            await handle.write(0, Uint8Array.of(1));
            const ready = await handle.complete();
            assert.equal(ready.state, "ready");
            return handle.read();
          }
          return adapter[op]!(operationContext, req.body as never);
        });
      },
    };
  });
}
networkConformance("android lease", () => {
  const fixture = queuedFixture("network", { id: identity, ready: true, lease: { id: artifactId } }, { os: "android", mode: "device" });
  const control = { type: "tunnel", direction: "forward", devicePort: 1024 };
  const broker = fixtureStream("network", "tunnel", { side: "host", message: control });
  const adapter = androidNetwork({ config: { leaseTunnelProtocol: 1 }, async openTunnel() { assert.fail("mapping belongs to the session owner"); } }, {
    offered: () => true,
    async tunnel(_ctx, request) { fixture.effect(request); },
    async list() { return []; },
  });
  const tunnel = (devicePort: number, idleSeconds = 600) => ({ id: identity, body: { direction: "forward", devicePort, idleSeconds } });
  return {
    ...fixture, adapter, limits: adapter.descriptor(fixture.context()).limits, seed() {},
    cases: {
      tunnel: [{ request: tunnel(1024), changed: { request: tunnel(2048) }, assertResult: reply => assert.equal((reply.result as { state: string }).state, "pending") }],
      list: [{ request: { body: {} }, assertResult: reply => assert.deepEqual(reply.result, []) }],
    },
    invoke(op, req, ctx) {
      const operations = adapter.descriptor(ctx).operations;
      if (!operations.includes(op)) return Promise.reject(capabilityUnsupported());
      return op === "list" ? fixture.invoke(op, req, ctx, operations, () => adapter.list!(ctx))
        : broker.invoke(req, ctx, id => adapter.tunnel!(ctx, { id, ...req.body } as never, channel));
    },
    stream: broker.stream,
    boundaries: {
      devicePort: { at: f => f.invoke("tunnel", tunnel(65535), f.context()), over: f => f.invoke("tunnel", tunnel(65536), f.context()) },
      idleSeconds: { at: f => f.invoke("tunnel", tunnel(1024, 3600), f.context()), over: f => f.invoke("tunnel", tunnel(1024, 3601), f.context()) },
    },
  };
});
