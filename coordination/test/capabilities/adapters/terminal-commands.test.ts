import assert from "node:assert/strict";
import { ServiceError } from "../../../src/errors.ts";
import { androidTerminal } from "../../../src/host/modules/adapters/terminal/android.ts";
import { guestTerminal } from "../../../src/host/modules/adapters/terminal/guest.ts";
import { androidCommands } from "../../../src/host/modules/adapters/commands/android.ts";
import { commandsConformance, terminalConformance } from "../../../src/protocol/capabilities/conformance/index.ts";
import { operationRequest } from "../../../src/protocol/device-operations.ts";
import { MAX_BINARY_BYTES, validateRelayMessage } from "../../../src/protocol/session-protocol.ts";
import { MAX_OUTPUT } from "../../../src/providers/mobile.ts";
import type { Authorized } from "../../../src/providers/mobile.ts";
import { identity, queuedFixture } from "./queued-fixture.ts";
import { fixtureStream } from "./streams.ts";

const scoped = async <T>(authorized: Authorized, work: () => Promise<T>) => {
  if (!await authorized()) throw new ServiceError("Fixture revoked.", 410);
  return work();
};

for (const runtime of ["android", "linux", "macos", "libvirt"] as const) {
  const os = runtime === "libvirt" ? "linux" : runtime;
  terminalConformance(runtime, () => {
    const fixture = queuedFixture("terminal", { id: identity, ready: true }, { os, mode: os === "android" ? "device" : "desktop", guestAccess: true });
    const broker = fixtureStream("terminal", "pty", { side: "host", message: { type: "truncated" } });
    const perform = (action: unknown) => {
      fixture.effect(action);
      return action === "shell-read" ? { data: "YQ==", offset: 1, truncated: false, exited: true, exitCode: 0 }
        : action === "shell-resize" ? { resized: true } : {};
    };
    const adapter = os === "android" ? androidTerminal({
      transport: { shells: {} } as never, withOperationAuthority: scoped,
      withDisplayAuthorization: scoped,
      async ownerShellControl(_m, _i, _f, request) { return perform(request.action); },
      async control(_m, _i, _f, request) { return perform(request.action); },
    }, true) : guestTerminal(os, {
      async control(_m, _i, _f, request, check, dispatch) {
        assert.equal(check?.(), true);
        dispatch?.();
        return perform(request.action);
      },
    }, true);
    const dimensions = (cols: number) => ({ id: identity, body: { cols } });
    const request = dimensions(80);
    return {
      ...fixture, adapter, limits: adapter.descriptor(fixture.context()).limits, seed() {},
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
  const fixture = queuedFixture("commands", { id: identity, ready: true }, { os: "android", mode: "device" });
  let size = 2;
  const adapter = androidCommands({
    withOperationAuthority: scoped,
    async control(_m, _i, _f, request) {
      assert.equal(request.action, "shell");
      if (size <= MAX_OUTPUT) fixture.effect(request.arguments.argv);
      return { output: "a".repeat(size) };
    },
  });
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
      return fixture.invoke(op, req, ctx, adapter.descriptor(ctx).operations, () =>
        adapter.run!(ctx, { argv: req.body.argv as string[] }));
    },
    boundaries: { captureBytes: {
      async at(f) { await f.seed(MAX_OUTPUT); await f.invoke("run", request, f.context()); },
      async over(f) {
        // The native capture transport stops at its limit. Exercise the
        // adapter's refusal if a transport nevertheless returns oversized text.
        await f.seed(MAX_OUTPUT + 1);
        return f.adapter.run!(f.context(), { argv: ["pwd"] });
      },
      refusal: { status: 409, code: "conflict" },
    } },
  };
});
