import assert from "node:assert/strict";
import { test } from "node:test";
import { GuestHelperAccess } from "../../../src/guest/helper-access.ts";
import { createGuestServices } from "../../../src/guest/server.ts";
import { guestFixture } from "./guest-fixture.ts";
import { mobileProvider, mobileRecords } from "./mobile-fixture.ts";
import { androidTerminal } from "../../../src/host/modules/adapters/terminal/android.ts";
import { guestTerminal } from "../../../src/host/modules/adapters/terminal/guest.ts";
import { androidCommands } from "../../../src/host/modules/adapters/commands/android.ts";
import { commandsConformance, terminalConformance } from "../../../src/protocol/capabilities/conformance/index.ts";
import { operationRequest } from "../../../src/protocol/device-operations.ts";
import { GuestHelperBinding, MAX_BINARY_BYTES, validateRelayMessage } from "../../../src/protocol/session-protocol.ts";
import { MAX_OUTPUT } from "../../../src/providers/mobile.ts";
import { identity, queuedFixture } from "./queued-fixture.ts";
import { fixtureStream } from "./streams.ts";

for (const runtime of ["android", "linux", "macos", "libvirt"] as const) {
  const os = runtime === "libvirt" ? "linux" : runtime;
  terminalConformance(runtime, async () => {
    const { machine, image } = os === "android" ? mobileRecords("android") :
      { machine: { id: identity, ready: true }, image: { os, mode: "desktop", guestAccess: true } };
    const fixture = queuedFixture("terminal", machine, image);
    const broker = fixtureStream("terminal", "pty", { side: "host", message: { type: "truncated" } });
    const perform = (action: unknown) => {
      fixture.effect(action);
      return action === "shell-read" ? { data: "YQ==", offset: 1, truncated: false, exited: true, exitCode: 0 }
        : action === "shell-resize" ? { resized: true } : {};
    };
    let closeGuest: (() => Promise<void>) | undefined;
    const adapter = os === "android"
      ? androidTerminal(mobileProvider("android", fixture.context().folder, machine, image,
        () => assert.fail("Unexpected Android terminal command"), { shells: {
          async open() {
            perform("shell-open");
            return {
              async read() { return perform("shell-read"); },
              async write(text) { return { written: Buffer.byteLength(text) }; },
              async resize(rows, cols) { perform("shell-resize"); return { rows, cols }; },
              async close() { perform("shell-close"); },
            };
          },
        } }), true)
      : os === "macos"
        ? guestTerminal("macos", new GuestHelperAccess(() => new GuestHelperBinding(async (route, body) => {
          const action = "shell-" + route.split("/").at(-1);
          return { ...perform(action), session: body?.session, closed: action === "shell-close" };
        }, () => true)), true)
        : await (async () => {
          const bound = await guestFixture(createGuestServices({
            ready: () => true,
            files: { async list() { return {}; }, async download() { assert.fail(); }, async parent() { assert.fail(); } },
            shells: { async control(action) { return perform(action); } },
          }));
          closeGuest = bound.close;
          return guestTerminal("linux", bound.guest, true);
        })();
    const dimensions = (cols: number) => ({ id: identity, body: { cols } });
    const request = dimensions(80);
    return {
      ...fixture, adapter, limits: adapter.descriptor(fixture.context()).limits, seed() {},
      async close() { try { await closeGuest?.(); } finally { fixture.close(); } },
      cases: { open: [{ request, changed: { request: dimensions(100) },
        assertResult: reply => assert.equal((reply.result as { state: string }).state, "pending") }] },
      invoke(_op, request, ctx) {
        return broker.invoke(request, ctx, id => adapter.open!(ctx, { id, ...request.body }, {
          async receive() { return null; },
          async sendBytes(bytes) { assert.deepEqual(Buffer.from(bytes), Buffer.from("a")); },
          async sendControl(message) { assert.deepEqual(message, { type: "exited", exitCode: 0 }); },
          close() {},
        }));
      },
      stream: broker.stream,
      boundaries: {
        dimensionMax: { at: f => f.invoke("open", dimensions(500), f.context()), over: f => f.invoke("open", dimensions(501), f.context()) },
        textCharacters: {
          async at() { operationRequest({ id: identity, action: "shell-write", arguments: { session: identity, text: "a".repeat(16000) } }); },
          async over() { operationRequest({ id: identity, action: "shell-write", arguments: { session: identity, text: "a".repeat(16001) } }); },
        },
        binaryMessageBytes: {
          async at() { validateRelayMessage("pty", "host", Buffer.alloc(MAX_BINARY_BYTES), true); },
          async over() { validateRelayMessage("pty", "host", Buffer.alloc(MAX_BINARY_BYTES + 1), true); },
        },
      },
    };
  });
}
commandsConformance("android", () => {
  const { machine, image } = mobileRecords("android");
  const fixture = queuedFixture("commands", machine, image);
  let size = 2;
  const adapter = androidCommands(mobileProvider("android", fixture.context().folder, machine, image, argv => {
    assert.equal(argv[3], "shell");
    if (size <= MAX_OUTPUT) fixture.effect(argv);
    return "a".repeat(size);
  }));
  const request = { id: identity, body: { argv: ["pwd"] } };
  return {
    ...fixture, adapter, limits: adapter.descriptor(fixture.context()).limits, seed(value) { size = Number(value); },
    cases: { run: [{
      request, changed: { request: { ...request, body: { argv: ["id"] } } },
      assertResult: reply => assert.deepEqual(reply.receipt?.result, {
        exitCode: null, signal: null, timedOut: null, durationMs: null, stdoutBase64: "YWE=",
        stderrBase64: null, stdoutBytes: 2, stderrBytes: null, truncated: null, terminationConfirmed: null,
      }),
    }] },
    invoke(op, req, ctx) {
      return fixture.invoke(op, req, ctx, adapter.descriptor(ctx).operations, operationContext =>
        adapter.run!(operationContext, { argv: req.body.argv as string[] }));
    },
    boundaries: { captureBytes: {
      async at(f) { await f.seed(MAX_OUTPUT); await f.invoke("run", request, f.context()); },
      async over(f) {
        // The native capture transport stops at its limit. Exercise the
        // adapter's refusal if a transport nevertheless returns oversized text.
        await f.seed(MAX_OUTPUT + 1);
        return f.adapter.run!(f.context(), { argv: ["pwd"] });
      },
      refusal: { status: 413, code: "payload_too_large" },
    } },
  };
});

test("Android terminal initial resize has a different operation ID from shell open", async t => {
  const { machine, image } = mobileRecords("android");
  const fixture = queuedFixture("terminal", machine, image);
  t.after(fixture.close);
  const ctx = fixture.context();
  const provider = mobileProvider("android", ctx.folder, machine, image, () => assert.fail("Unexpected Android terminal command"), {
    shells: { async open() {
      return {
        async read() { return { data: "", offset: 0, truncated: false, exited: true, exitCode: 0 }; },
        async write(text) { return { written: Buffer.byteLength(text) }; },
        async resize(rows, cols) { return { rows, cols }; },
        async close() {},
      };
    } },
  });
  const control = provider.ownerShellControl.bind(provider);
  const ids = new Map<string, string>();
  provider.ownerShellControl = (machine, image, folder, request, dispatch) => {
    ids.set(request.action, request.id);
    return control(machine, image, folder, request, dispatch);
  };
  await androidTerminal(provider, true).open!(ctx, { id: identity, cols: 120, rows: 40 }, {
    async receive() { return null; }, async sendBytes() {}, async sendControl() {}, close() {},
  });
  assert.ok(ids.has("shell-open") && ids.has("shell-resize"));
  assert.notEqual(ids.get("shell-open"), ids.get("shell-resize"));
});
