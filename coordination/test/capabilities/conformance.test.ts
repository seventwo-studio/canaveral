import assert from "node:assert/strict";
import { createHash, randomUUID } from "node:crypto";
import { ServiceError } from "../../src/errors.ts";
import { operationRequest } from "../../src/protocol/device-operations.ts";
import { MAX_CONTROL_BYTES } from "../../src/protocol/session-protocol.ts";
import type { RelayCapability, SessionChannel } from "../../src/protocol/session-protocol.ts";
import { decodeData, jsonBytes } from "../../src/protocol/transfers.ts";
import type { PinnedDirectory } from "../../src/protocol/transfers.ts";
import type {
  AccessibilityAdapter, AppsAdapter, CommandsAdapter, DisplayAdapter, FileEntry, FilesAdapter,
  InputAdapter, LifecycleAdapter, NetworkAdapter, TerminalAdapter,
} from "../../src/protocol/capabilities/adapters.ts";
import { boundedList, compareNames } from "../../src/protocol/capabilities/bounded-list.ts";
import { capabilityUnsupported } from "../../src/protocol/capabilities/errors.ts";
import type { CapabilityName } from "../../src/protocol/capabilities/names.ts";
import type { CapabilityOperation } from "../../src/protocol/capabilities/descriptor.ts";
import { pinnedPathPolicy } from "../../src/protocol/capabilities/pinned-path.ts";
import { MemoryReceiptStore } from "../../src/protocol/capabilities/receipts.ts";
import { StreamSession } from "../../src/protocol/capabilities/stream-session.ts";
import {
  accessibilityConformance, appsConformance, commandsConformance, displayConformance, filesConformance,
  inputConformance, lifecycleConformance, networkConformance, terminalConformance,
} from "../../src/protocol/capabilities/conformance/index.ts";
import type { ConformanceFixture, ConformanceRequest, ConformanceResponse, OperationCase } from "../../src/protocol/capabilities/conformance/index.ts";

const id = "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa";
const machine = "machine:bbbbbbbb-bbbb-bbbb-bbbb-bbbbbbbbbbbb";
const lease = "lease:bbbbbbbb-bbbb-bbbb-bbbb-bbbbbbbbbbbb:primary";
const otherTarget = "machine:cccccccc-cccc-cccc-cccc-cccccccccccc";
const bad = (message: string) => new ServiceError(message, 400);
const request = (body: Record<string, unknown> = {}, target?: string): ConformanceRequest => ({ id, body, ...(target && { target }) });
const assertResult = (expected: unknown) => (reply: ConformanceResponse) => assert.deepEqual(reply.receipt?.result ?? reply.result, expected);
const queuedCase = <Op extends string>(body: Record<string, unknown>, expected: unknown, changed?: Record<string, unknown>): OperationCase<Op> => ({
  request: request(body), changed: { request: changed ? request(changed) : request(body, otherTarget) }, assertResult: assertResult(expected),
});
const ok = { version: 1, ready: true } as const;

type FixtureMembers<Name extends CapabilityName> = Pick<ConformanceFixture<Name>, "adapter" | "limits" | "cases"> &
  Partial<Pick<ConformanceFixture<Name>, "boundaries" | "listing" | "replyPolicy">>;

function memory<Name extends CapabilityName>(name: Name, target = machine) {
  type Fixture = ConformanceFixture<Name>;
  const controller = new AbortController();
  const effects: unknown[] = [];
  let effectsAfterRevocation = 0;
  let failure: Parameters<Fixture["failAt"]>[0] | undefined;
  let state: unknown;
  let session: StreamSession | undefined;
  let control: NonNullable<ReturnType<NonNullable<Fixture["stream"]>>["maxControl"]> | undefined;
  const revoke = () => controller.abort();
  const authorized = () => !controller.signal.aborted;
  const check = () => { if (!authorized()) throw new ServiceError("Authorization ended.", 401); };
  const ctx = () => ({ machine: {}, image: {}, folder: "/fixture", signal: controller.signal, authorized });
  const effect = (value: unknown) => {
    // At this point any fixture preparation has happened, but nothing was dispatched.
    if (failure === "revoke-during") revoke();
    check();
    if (failure === "before-dispatch" || failure === "before-publication") throw new ServiceError("Fixture refused before dispatch.", 409);
    if (!authorized()) effectsAfterRevocation++;
    effects.push(value);
    if (failure === "after-dispatch" || failure === "after-publication") {
      throw new ServiceError("The fixture lost its acknowledgement.", 409, { code: "session_incomplete", outcome: "unknown" });
    }
  };
  const stream = (message: Record<string, unknown>) => {
    control = { side: "host", message };
    assert.ok(session);
  };
  return {
    effect,
    state: () => state,
    stream,
    fixture(members: FixtureMembers<Name>, dispatch: (operation: CapabilityOperation<Name>, body: Readonly<Record<string, unknown>>, context: ReturnType<typeof ctx>) => Promise<unknown>,
      relay?: RelayCapability, streamOperation?: CapabilityOperation<Name>, stateOnly: readonly CapabilityOperation<Name>[] = []): Fixture {
      const ledger = new MemoryReceiptStore(members.replyPolicy, () => 0);
      const streams = new Map<string, { request: ConformanceRequest; result: unknown }>();
      return {
        ...members, boundaries: members.boundaries ?? {}, context: ctx, revoke,
        seed: value => { state = value; }, observe: () => ({ effects, effectsAfterRevocation }),
        failAt: point => { failure = point; },
        async invoke(operation, req, context) {
          if (!(members.adapter.descriptor(context).operations as readonly string[]).includes(operation)) throw capabilityUnsupported();
          check();
          if (operation === streamOperation) {
            assert.ok(relay && req.id);
            const old = streams.get(req.id);
            if (old) {
              if (JSON.stringify(req) !== JSON.stringify(old.request)) throw new ServiceError("Different session intent.", 409);
              return { status: 200, result: old.result };
            }
            session = new StreamSession({ id: req.id, target, capability: name, generation: randomUUID(),
              createdAt: new Date(0).toISOString(), authorizationDeadline: new Date(120_000).toISOString() },
            relay, { attachSeconds: 30, perTarget: 1, perHost: 1, perCredential: 1, authorized });
            await dispatch(operation, { ...req.body, id: req.id }, context);
            const result = session.view;
            streams.set(req.id, { request: req, result });
            return { status: 201, result };
          }
          if (stateOnly.includes(operation) || !req.id) return { status: 200, result: await dispatch(operation, req.body, context) };
          const admitted = ledger.admit({ id: req.id, target: req.target ?? target, capability: name, operation, body: req.body });
          if (!admitted.created) return { status: admitted.status, receipt: admitted.receipt };
          const { status } = admitted;
          try {
            return { status, receipt: ledger.settle(req.id, "succeeded", await dispatch(operation, req.body, context)) };
          } catch (error) {
            if (!(error instanceof ServiceError) || [400, 401, 403, 404].includes(error.status)) throw error;
            return { status, receipt: ledger.settle(req.id, error.outcome === "unknown" ? "unknown" : "failed", { code: error.code }) };
          }
        },
        stream() {
          assert.ok(session && control);
          const s = session;
          return {
            view: () => s.view, attach: async (...args) => s.attach(...args), send: async (...args) => s.enqueue(...args),
            receive: async (...args) => s.take(...args), close: async () => s.close(), control,
            ...(relay === "pty" && { maxControl: control }),
          };
        },
      };
    },
  };
}

const pinned: PinnedDirectory = { exists: () => false, createExclusive() { throw Error("not used"); }, sync() {} };
const pathPolicy = pinnedPathPolicy("absolute", async parts => {
  if (parts.includes("link")) throw bad("Symlink leaves the fixture root.");
  return { ...pinned, name: parts.at(-1) ?? "." };
});
const digest = (data: Uint8Array) => createHash("sha256").update(data).digest("hex");
const fileEntry = (name: string): FileEntry => ({ name, kind: "file" });
const paths = (field: string, rest: Record<string, unknown> = {}) => ({
  traversal: request({ ...rest, [field]: "/../escape" }),
  link: request({ ...rest, [field]: "/link/out" }),
  namespace: request({ ...rest, [field]: "relative/path" }),
});

filesConformance("memory", () => {
  const m = memory("files");
  const limits = { listEntries: 2, writeBytes: 4 };
  const adapter: FilesAdapter = {
    descriptor: () => ({ ...ok, operations: ["list", "write"], paths: "absolute", limits }),
    async list(_ctx, path) {
      await pathPolicy.open(path);
      return boundedList(m.state() as readonly FileEntry[], limits.listEntries, compareNames);
    },
    async write(_ctx, path, data) {
      await pathPolicy.open(path);
      m.effect({ path, data });
      return { durable: true, bytes: data.byteLength, sha256: digest(data) };
    },
  };
  const content = Buffer.from("1234");
  const listCase = queuedCase<CapabilityOperation<"files">>({ path: "/dir" }, { path: "/dir", entries: [fileEntry("a")], truncated: false });
  const writeCase = queuedCase<CapabilityOperation<"files">>({ path: "/dir/file", data: content.toString("base64") },
    { durable: true, bytes: content.length, sha256: digest(content) }, { path: "/dir/other", data: content.toString("base64") });
  return m.fixture({
    adapter, limits,
    cases: {
      list: [{ ...listCase, seed: [fileEntry("a")], paths: paths("path") }],
      write: [{ ...writeCase, publication: true, paths: paths("path", { data: content.toString("base64") }) }],
    },
    listing: names => ({ seed: names.map(fileEntry), request: { id: randomUUID(), body: { path: "/dir" } } }),
    boundaries: {
      listEntries: {
        at: async f => {
          await f.seed(["b", "a"].map(fileEntry));
          const reply = await f.invoke("list", request({ path: "/dir" }), f.context());
          assert.deepEqual(reply.receipt?.result, { path: "/dir", entries: ["a", "b"].map(fileEntry), truncated: false });
        },
        over: async f => {
          await f.seed(["c", "b", "a"].map(fileEntry));
          return (await f.invoke("list", request({ path: "/dir" }), f.context())).receipt?.result;
        },
        assertTruncated: result => assert.deepEqual(result, { path: "/dir", entries: ["a", "b"].map(fileEntry), truncated: true }),
      },
      writeBytes: {
        at: async f => assert.equal((await f.invoke("write", writeCase.request, f.context())).receipt?.state, "succeeded"),
        over: f => f.invoke("write", request({ path: "/dir/file", data: Buffer.alloc(5).toString("base64") }), f.context()),
      },
    },
  }, async (op, body, ctx) => {
    const path = body.path as string;
    if (op === "list") return { path, ...await adapter.list!(ctx, path) };
    return adapter.write!(ctx, path, decodeData(body.data, limits.writeBytes));
  });
});

const dummyChannel: SessionChannel = { receive: async () => null, sendBytes: async () => {}, sendControl: async () => {}, close() {} };
const streamCase = <Op extends string>(body: Record<string, unknown>, changed: Record<string, unknown>): OperationCase<Op> => ({
  request: request(body), changed: { request: request(changed) },
  assertResult: reply => assert.equal((reply.result as { state: string }).state, "pending"),
});

terminalConformance("memory", () => {
  const m = memory("terminal");
  const limits = { dimensionMax: 500 };
  const control = { type: "error", code: "session_incomplete", message: "", outcome: "unknown" };
  control.message = "x".repeat(MAX_CONTROL_BYTES - Buffer.byteLength(JSON.stringify(control)));
  const adapter: TerminalAdapter = {
    descriptor: () => ({ ...ok, operations: ["open"], limits }),
    async open(_ctx, value) {
      if (!Number.isInteger(value.cols) || value.cols! < 1 || value.cols! > limits.dimensionMax) throw bad("Invalid dimensions.");
      m.stream(control);
    },
  };
  return m.fixture({
    adapter, limits, cases: { open: [streamCase({ cols: 120 }, { cols: 121 })] },
    boundaries: { dimensionMax: {
      at: async f => assert.equal((await f.invoke("open", request({ cols: 500 }), f.context())).status, 201),
      over: f => f.invoke("open", request({ cols: 501 }), f.context()),
    } },
  }, (_op, body, ctx) => adapter.open!(ctx, body as never, dummyChannel), "pty", "open");
});

commandsConformance("memory", () => {
  const m = memory("commands", lease);
  const limits = { argvBytes: 16, timeoutMs: 1800000 };
  const result = { exitCode: 0, signal: null, timedOut: false, durationMs: 1, stdoutBase64: "", stderrBase64: "",
    stdoutBytes: 0, stderrBytes: 0, truncated: false, terminationConfirmed: true };
  const adapter: CommandsAdapter = {
    descriptor: () => ({ ...ok, operations: ["run"], limits }),
    async run(_ctx, { argv, timeoutMs = 30000 }) {
      if (!Number.isInteger(timeoutMs) || timeoutMs < 1 || timeoutMs > limits.timeoutMs) throw bad("Invalid timeout.");
      if (jsonBytes(argv, 1048576).length > limits.argvBytes) throw bad("Argument bytes exceeded.");
      m.effect(argv);
      return result;
    },
  };
  return m.fixture({
    adapter, limits, replyPolicy: { createdStatus: 201 },
    cases: { run: [queuedCase({ argv: ["fixture"] }, result, { argv: ["other"] })] },
    boundaries: {
      argvBytes: {
        at: async f => assert.equal((await f.invoke("run", request({ argv: ["x".repeat(12)] }), f.context())).receipt?.state, "succeeded"),
        over: f => f.invoke("run", request({ argv: ["x".repeat(13)] }), f.context()),
      },
      timeoutMs: {
        at: async f => assert.equal((await f.invoke("run", request({ argv: ["fixture"], timeoutMs: limits.timeoutMs }), f.context())).receipt?.state, "succeeded"),
        over: f => f.invoke("run", request({ argv: ["fixture"], timeoutMs: limits.timeoutMs + 1 }), f.context()),
      },
    },
  }, (_op, body, ctx) => adapter.run!(ctx, body as never));
});

displayConformance("memory", () => {
  const m = memory("display");
  const result = { data: "AA==", mediaType: "image/png" as const, width: 1, height: 1 };
  const adapter: DisplayAdapter = {
    descriptor: () => ({ ...ok, operations: ["screenshot"], limits: {} }),
    async screenshot() { return result; },
  };
  return m.fixture({ adapter, limits: {}, cases: { screenshot: [queuedCase({}, result)] } }, (_op, _body, ctx) => adapter.screenshot!(ctx));
});

inputConformance("memory", () => {
  const m = memory("input");
  const adapter: InputAdapter = {
    descriptor: () => ({ ...ok, operations: ["tap"], limits: { coordinateSpace: "screen-points" } }),
    async tap(_ctx, body) { m.effect(operationRequest({ id, action: "tap", arguments: body }).arguments); },
  };
  return m.fixture({ adapter, limits: { coordinateSpace: "screen-points" }, cases: {
    tap: [queuedCase({ x: 32768, y: 0 }, undefined, { x: 0, y: 32768 })],
  } }, (_op, body, ctx) => adapter.tap!(ctx, body as never));
});

accessibilityConformance("memory", () => {
  const m = memory("accessibility");
  const snapshot = { snapshotId: id, capturedAt: 0, source: "fixture", coordinateSpace: "screen-pixels" as const,
    nodes: [], truncated: false, coverage: "fixture" };
  const adapter: AccessibilityAdapter = {
    descriptor: () => ({ ...ok, operations: ["tree"], limits: {} }),
    async tree() { return snapshot; },
  };
  return m.fixture({ adapter, limits: {}, cases: { tree: [queuedCase({}, snapshot)] } }, (_op, _body, ctx) => adapter.tree!(ctx));
});

appsConformance("memory", () => {
  const m = memory("apps");
  const installCase = queuedCase<CapabilityOperation<"apps">>({ artifact: "demo-app" }, undefined, { artifact: "other-app" });
  const adapter: AppsAdapter = {
    descriptor: () => ({ ...ok, operations: ["install"], limits: {} }),
    async install(_ctx, { artifact }) {
      if (artifact !== "demo-app" && artifact !== "other-app") throw bad("Unknown fixture artifact reference.");
      m.effect(artifact);
    },
  };
  return m.fixture({ adapter, limits: {}, cases: {
    install: [{ ...installCase, multiStep: true, paths: paths("artifact") }],
  } }, (_op, body, ctx) => adapter.install!(ctx, body as never));
});

networkConformance("memory", () => {
  const m = memory("network", lease);
  const adapter: NetworkAdapter = {
    descriptor: () => ({ ...ok, operations: ["tunnel"], limits: {} }),
    async tunnel() { m.stream({ type: "tunnel", direction: "forward", devicePort: 1024 }); },
  };
  return m.fixture({ adapter, limits: {}, cases: {
    tunnel: [streamCase({ direction: "forward", devicePort: 1024 }, { direction: "forward", devicePort: 1025 })],
  } }, (_op, body, ctx) => adapter.tunnel!(ctx, body as never, dummyChannel), "tunnel", "tunnel");
});

lifecycleConformance("memory", () => {
  const m = memory("lifecycle");
  let desired = "stopped";
  const setDesired = (state: string) => {
    if (desired !== state) { m.effect(state); desired = state; }
  };
  const adapter: LifecycleAdapter = {
    descriptor: () => ({ ...ok, operations: ["start", "stop", "power-off"], limits: {} }),
    async start() { setDesired("running"); },
    async stop() { setDesired("stopped"); },
    async "power-off"() { m.effect("powered off"); },
  };
  return m.fixture({ adapter, limits: {}, cases: {
    start: [{ request: { body: {} }, assertResult: reply => assert.equal(reply.status, 200) }],
    stop: [{ request: { body: {} }, assertResult: reply => assert.equal(reply.status, 200) }],
    "power-off": [queuedCase({}, undefined)],
  } }, (op, _body, ctx) => adapter[op as "start" | "stop" | "power-off"]!(ctx), undefined, undefined, ["start", "stop"]);
});
