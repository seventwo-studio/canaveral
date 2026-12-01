import assert from "node:assert/strict";
import { describe, test } from "node:test";
import { ServiceError } from "../../../errors.ts";
import { MAX_BINARY_BYTES, MAX_CONTROL_BYTES } from "../../session-protocol.ts";
import type { SessionMessage, SessionSide } from "../../session-protocol.ts";
import type { AdapterContext, CapabilityAdapters, FileListResult } from "../adapters.ts";
import { compareNames } from "../bounded-list.ts";
import { CAPABILITY_OPERATIONS, validateCapabilityDescriptor } from "../descriptor.ts";
import type { CapabilityLimits, CapabilityOperation } from "../descriptor.ts";
import type { CapabilityName } from "../names.ts";
import type { OperationReceipt, ReceiptPolicy } from "../receipts.ts";
import { STREAM_ATTACH_SECONDS } from "../stream-session.ts";
import type { StreamSessionView } from "../stream-session.ts";

export interface ConformanceRequest {
  id?: string;
  body: Readonly<Record<string, unknown>>;
  target?: string;
}

export interface ConformanceResponse {
  status: number;
  result?: unknown;
  receipt?: OperationReceipt;
}

interface Refusal { status: number; code: string }
type FailurePoint = "before-dispatch" | "after-dispatch" | "before-publication" | "after-publication" | "revoke-during";
type OperationKind = "read" | "mutation" | "stream" | "state" | "resource";

export interface OperationCase<Op extends string> {
  request: ConformanceRequest;
  seed?: unknown;
  assertResult(response: ConformanceResponse): void;
  /** A different valid intent, retaining the original UUID. */
  changed?: { operation?: Op; request: ConformanceRequest };
  /** Each files operation with a path supplies these, with a seeded escaping link. */
  paths?: { traversal: ConformanceRequest; link: ConformanceRequest; namespace: ConformanceRequest };
  multiStep?: boolean;
  publication?: boolean;
  /** Only transfer directions override the operation's default kind. */
  transferKind?: "read" | "resource" | "stream";
}

export interface StreamDriver {
  view(): StreamSessionView;
  attach(side: SessionSide, generation: string, now: number): Promise<StreamSessionView>;
  send(side: SessionSide, message: SessionMessage, now: number): Promise<void>;
  receive(side: SessionSide, now: number): Promise<SessionMessage | undefined>;
  close(): Promise<StreamSessionView>;
  binarySide?: SessionSide;
  /** Valid control from either side. Must be serialized by the fixture's relay. */
  control: { side: SessionSide; message: Record<string, unknown> };
  /** Where applicable, exercise the protocol's exactly-16-KiB control boundary. */
  maxControl?: { side: SessionSide; message: Record<string, unknown> };
}

export interface Boundary<Fixture> {
  at(fixture: Fixture): Promise<unknown>;
  over(fixture: Fixture): Promise<unknown>;
  /** Output caps truncate instead of refusing the request. */
  assertTruncated?(response: unknown): void;
  refusal?: Refusal;
}

export interface ConformanceFixture<Name extends CapabilityName> {
  adapter: CapabilityAdapters[Name];
  context(): AdapterContext;
  revoke(): void;
  seed(state: unknown): void | Promise<void>;
  observe(): { effects: readonly unknown[]; effectsAfterRevocation: number };
  failAt(point: FailurePoint): void;
  limits: CapabilityLimits[Name];
  cases: Partial<Record<CapabilityOperation<Name>, readonly OperationCase<CapabilityOperation<Name>>[]>>;
  /** Limit vectors cover setup and exercise input limits, output budgets, or quotas. */
  boundaries: Partial<Record<keyof CapabilityLimits[Name], Boundary<ConformanceFixture<Name>>>>;
  replyPolicy?: ReceiptPolicy;
  /** Exercise admission and wait for an admitted queued operation to settle. */
  invoke(operation: CapabilityOperation<Name>, request: ConformanceRequest, ctx: AdapterContext): Promise<ConformanceResponse>;
  stream?(response: ConformanceResponse): StreamDriver;
  /** Route parity vectors are supplied when old and new handlers are both wired. */
  denials?: readonly { expected: Refusal; legacy(): Promise<unknown>; unified(): Promise<unknown> }[];
  /** The backend caps its enumeration before the adapter sorts the returned subset. */
  truncatesBeforeSorting?: boolean;
  /** Builds seed data for an unbounded directory. Both listings use the normal adapter. */
  listing?(names: readonly string[]): { seed: unknown; request: ConformanceRequest };
  close?(): Promise<void> | void;
}

export type FixtureFactory<Name extends CapabilityName> = () => ConformanceFixture<Name> | Promise<ConformanceFixture<Name>>;

const kinds = {
  files: { list: "read", read: "read", write: "mutation", transfer: "resource", stat: "read", delete: "mutation" },
  terminal: { open: "stream" },
  commands: { run: "mutation", cancel: "mutation" },
  display: { screenshot: "read", view: "stream", live: "stream", record: "stream" },
  input: { tap: "mutation", swipe: "mutation", text: "mutation", key: "mutation", rotate: "mutation", location: "mutation" },
  accessibility: { tree: "read", raw: "read", act: "mutation" },
  apps: { list: "read", upload: "resource", install: "mutation", "inspect-install": "read", launch: "mutation",
    terminate: "mutation", uninstall: "mutation", "open-url": "mutation", permission: "mutation", logs: "read" },
  network: { tunnel: "stream", list: "read" },
  lifecycle: { start: "state", stop: "state", "power-off": "mutation", delete: "mutation", park: "mutation", restore: "mutation",
    "park-abort": "mutation", "restore-abort": "mutation", "delete-parked": "mutation", abandon: "mutation", snapshot: "mutation" },
} as const satisfies { [Name in CapabilityName]: Record<CapabilityOperation<Name>, OperationKind> };

const unsupported = { status: 409, code: "capability_unsupported" };
const invalid = { status: 400, code: "invalid_request" };
const identity = "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa";

function matches(expected?: Refusal): (error: unknown) => boolean {
  return error => error instanceof ServiceError && (!expected || (error.status === expected.status && error.code === expected.code));
}
function successful(reply: ConformanceResponse): void {
  assert.ok(reply.status >= 200 && reply.status < 300);
  if (reply.receipt) assert.equal(reply.receipt.state, "succeeded");
}

async function streamChecks(make: () => Promise<{ driver: StreamDriver; revoke(): void }>): Promise<void> {
  const expired = (await make()).driver;
  const start = expired.view();
  assert.equal(Date.parse(start.attachBefore) - Date.parse(start.createdAt), STREAM_ATTACH_SECONDS * 1000);
  assert.equal((await expired.attach("host", start.generation, Date.parse(start.createdAt))).state, "attaching");
  await assert.rejects(() => expired.attach("consumer", start.generation, Date.parse(start.attachBefore)), matches());
  assert.equal(expired.view().state, "expired");

  const { driver, revoke } = await make();
  const view = driver.view();
  const now = Date.parse(view.createdAt);
  await assert.rejects(() => driver.attach("host", `${view.generation}-stale`, now), matches());
  assert.equal((await driver.attach("host", view.generation, now)).state, "attaching");
  assert.equal((await driver.attach("consumer", view.generation, now)).state, "ready");
  const binary = new Uint8Array(MAX_BINARY_BYTES);
  const sender = driver.binarySide ?? "host";
  const receiver = sender === "host" ? "consumer" : "host";
  await driver.send(sender, binary, now);
  await assert.rejects(() => driver.send(sender, binary, now), matches());
  const received = await driver.receive(receiver, now);
  assert.ok(received instanceof Uint8Array);
  assert.deepEqual(Uint8Array.from(received), binary);
  await assert.rejects(() => driver.send(sender, new Uint8Array(MAX_BINARY_BYTES + 1), now), matches(invalid));
  const control = driver.maxControl ?? driver.control;
  const other = control.side === "host" ? "consumer" : "host";
  if (driver.maxControl) assert.equal(Buffer.byteLength(JSON.stringify(control.message)), MAX_CONTROL_BYTES);
  await driver.send(control.side, control.message, now);
  assert.deepEqual(await driver.receive(other, now), control.message);
  await assert.rejects(() => driver.send(control.side, { ...control.message, oversized: "x".repeat(MAX_CONTROL_BYTES) }, now), matches());
  await driver.send(control.side, control.message, now);
  revoke();
  await assert.rejects(() => driver.receive(other, now), matches());
  assert.equal(driver.view().state, "revoked");

  const closed = (await make()).driver;
  assert.equal((await closed.close()).state, "closed");
  assert.equal((await closed.close()).state, "closed");
  await assert.rejects(() => closed.attach("host", closed.view().generation, now), matches());
}

function conformance<Name extends CapabilityName>(name: Name, label: string, factory: FixtureFactory<Name>, skip?: string): void {
  type Op = CapabilityOperation<Name>;
  const operations: readonly Op[] = CAPABILITY_OPERATIONS[name];
  const modes: { [Key in CapabilityName]: Record<CapabilityOperation<Key>, OperationKind> } = kinds;
  describe(`${name} conformance: ${label}`, skip ? { skip } : {}, () => {
    test("descriptor and operation admission", async t => {
      const fixture = async () => {
        const f = await factory();
        t.after(() => f.close?.());
        return f;
      };
      const root = await fixture();
      const descriptor = validateCapabilityDescriptor(name, root.adapter.descriptor(root.context()));
      assert.deepEqual(descriptor.limits, root.limits);
      assert.equal(descriptor.ready, true, "fixture must be ready to exercise its advertised operations");
      for (const op of operations) {
        const claimed = descriptor.operations.includes(op);
        await t.test(`${op}: ${claimed ? "advertised" : "refused"}`, async t => {
          const fresh = async (seed?: unknown) => {
            const f = await factory();
            t.after(() => f.close?.());
            if (seed !== undefined) await f.seed(seed);
            return f;
          };
          const invoke = (f: ConformanceFixture<Name>, request: ConformanceRequest, operation = op) => f.invoke(operation, request, f.context());
          if (!claimed) {
            const f = await fresh();
            const before = structuredClone(f.observe());
            const request = root.cases[op]?.[0]?.request ?? { id: identity, body: {} };
            await assert.rejects(() => invoke(f, request), error =>
              matches(unsupported)(error) && error instanceof ServiceError && !error.retryable && error.outcome === undefined);
            assert.deepEqual(structuredClone(f.observe()), before);
            return;
          }

          const adapter = root.adapter as unknown as Record<string, unknown>;
          const methods = name === "files" && op === "transfer" ? ["upload", "uploadSteps", "download"] : [op];
          assert.ok(methods.some(method => typeof adapter[method] === "function"), "advertised operation needs an adapter method");
          const vectors = root.cases[op];
          assert.ok(vectors?.length, "advertised operation needs a fixture case");
          for (const vector of vectors) {
            const kind = vector.transferKind ?? modes[name][op];
            const f = await fresh(vector.seed);
            const reply = await invoke(f, vector.request);
            successful(reply);
            vector.assertResult(reply);
            if (kind === "state") {
              assert.equal(vector.request.id, undefined);
              assert.equal(reply.receipt, undefined);
              const observed = structuredClone(f.observe());
              const repeated = await invoke(f, vector.request);
              assert.equal(repeated.receipt, undefined);
              vector.assertResult(repeated);
              assert.deepEqual(structuredClone(f.observe()), observed);
            }
            if (kind === "mutation") assert.ok(reply.receipt, "mutations require a receipt");
            if (kind === "stream") assert.equal(reply.status, 201);
            if (reply.receipt) {
              assert.equal(reply.receipt.id, vector.request.id);
              assert.equal(reply.receipt.capability, name);
              assert.equal(reply.receipt.operation, op);
            }

            const fenced = await fresh(vector.seed);
            const before = structuredClone(fenced.observe());
            fenced.revoke();
            await assert.rejects(() => invoke(fenced, vector.request), matches());
            assert.deepEqual(structuredClone(fenced.observe().effects), before.effects);

            if ((name === "files" && "path" in vector.request.body) || (name === "apps" && (op === "install" || op === "inspect-install"))) {
              assert.ok(vector.paths, "path operations need traversal, link and namespace cases");
            }
            for (const path of Object.values(vector.paths ?? {})) {
              const blocked = await fresh(vector.seed);
              const before = structuredClone(blocked.observe());
              await assert.rejects(() => invoke(blocked, path), matches());
              assert.deepEqual(structuredClone(blocked.observe()), before);
            }

            if (vector.multiStep || vector.publication || kind === "resource") {
              const interrupted = await fresh(vector.seed);
              interrupted.failAt("revoke-during");
              const response = await invoke(interrupted, vector.request).catch(error => {
                assert.ok(matches()(error));
                return undefined;
              });
              if (response) assert.equal(response.receipt?.state, "unknown");
              assert.equal(interrupted.observe().effectsAfterRevocation, 0);
            }

            if (kind === "mutation" || (kind === "read" && reply.receipt) || kind === "resource" || kind === "stream") {
              const replayStatus = root.replyPolicy?.replayStatus ?? 200;
              if (reply.receipt) assert.equal(reply.status, root.replyPolicy?.createdStatus ?? 200);
              const observed = structuredClone(f.observe());
              const replay = await invoke(f, vector.request);
              assert.equal(replay.status, replayStatus);
              assert.deepEqual(replay.receipt ?? replay.result, reply.receipt ?? reply.result);
              assert.deepEqual(structuredClone(f.observe()), observed);
              assert.ok(vector.changed, "UUID-keyed operation needs a changed intent");
              const conflict = root.replyPolicy?.conflict ?? { status: 409, code: "conflict" };
              assert.equal(vector.changed.request.id, vector.request.id);
              assert.notDeepEqual([vector.changed.operation ?? op, vector.changed.request], [op, vector.request]);
              await assert.rejects(() => invoke(f, vector.changed!.request, vector.changed!.operation ?? op), matches(conflict));
              assert.deepEqual(structuredClone(f.observe()), observed);
            }

            if (kind === "mutation") {
              const points: FailurePoint[] = vector.publication ? ["after-dispatch", "after-publication"] : ["after-dispatch"];
              for (const point of points) {
                const lost = await fresh(vector.seed);
                lost.failAt(point);
                const unknown = await invoke(lost, vector.request);
                assert.equal(unknown.receipt?.state, "unknown");
                assert.equal(typeof (unknown.receipt?.result as { code?: string } | undefined)?.code, "string");
                const observed = structuredClone(lost.observe());
                assert.ok(observed.effects.length > 0, "failure must occur after an effect was dispatched");
                assert.deepEqual((await invoke(lost, vector.request)).receipt, unknown.receipt);
                assert.deepEqual(structuredClone(lost.observe()), observed);
              }
              for (const point of (vector.publication ? ["before-dispatch", "before-publication"] : ["before-dispatch"]) as FailurePoint[]) {
                const failed = await fresh(vector.seed);
                const before = structuredClone(failed.observe());
                failed.failAt(point);
                const reply = await invoke(failed, vector.request).catch(error => {
                  assert.ok(matches()(error));
                  return undefined;
                });
                if (reply) assert.equal(reply.receipt?.state, "failed");
                assert.deepEqual(structuredClone(failed.observe()), before);
              }
            }
            if (kind === "stream") {
              await streamChecks(async () => {
                const prepared = await fresh(vector.seed);
                assert.ok(prepared.stream, "stream operation requires a relay driver");
                const result = await invoke(prepared, vector.request);
                return { driver: prepared.stream(result), revoke: () => prepared.revoke() };
              });
            }
          }
        });
      }
      for (const [key, limit] of Object.entries(root.limits as object)) {
        if (typeof limit !== "number" || key === "reportsExitStatus") continue;
        await t.test(`limit: ${key}`, async () => {
          const boundary = root.boundaries[key as keyof CapabilityLimits[Name]];
          assert.ok(boundary, "declared numeric limit needs boundary coverage");
          await boundary.at(await fixture());
          const f = await fixture();
          if (boundary.assertTruncated) {
            boundary.assertTruncated(await boundary.over(f));
          } else {
            const before = structuredClone(f.observe());
            await assert.rejects(() => boundary.over(f), matches(boundary.refusal ?? invalid));
            assert.deepEqual(structuredClone(f.observe()), before);
          }
        });
      }
      if (name === "files" && (descriptor.operations as readonly string[]).includes("list")) {
        await t.test("listing is bytewise sorted and truncates at the entry cap", async () => {
          const f = await fixture();
          assert.ok(f.listing);
          const cap = (descriptor.limits as CapabilityLimits["files"]).listEntries ?? 2000;
          const all = Array.from({ length: cap + 1 }, (_, index) => `z${String(index).padStart(6, "0")}`);
          all[all.length - 1] = "é";
          for (const names of [all.slice(1), all]) {
            const { seed, request } = f.listing([...names].reverse());
            await f.seed(seed);
            const result = await f.invoke("list" as Op, request, f.context());
            successful(result);
            const list = (result.receipt?.result ?? result.result) as FileListResult;
            const returned = list.entries.map(entry => entry.name);
            if (f.truncatesBeforeSorting && names.length > cap) {
              assert.equal(new Set(returned).size, cap);
              assert.ok(returned.every(name => names.includes(name)));
              assert.deepEqual(returned, [...list.entries].sort(compareNames).map(entry => entry.name));
            } else {
              assert.deepEqual(returned, names.map(name => ({ name })).sort(compareNames).slice(0, cap).map(entry => entry.name));
            }
            assert.equal(list.truncated, names.length > cap);
          }
        });
      }
      for (const denial of root.denials ?? []) {
        await assert.rejects(() => denial.legacy(), matches(denial.expected));
        await assert.rejects(() => denial.unified(), matches(denial.expected));
      }
    });
  });
}

export const filesConformance = (label: string, factory: FixtureFactory<"files">, skip?: string) => conformance("files", label, factory, skip);
export const terminalConformance = (label: string, factory: FixtureFactory<"terminal">) => conformance("terminal", label, factory);
export const commandsConformance = (label: string, factory: FixtureFactory<"commands">) => conformance("commands", label, factory);
export const displayConformance = (label: string, factory: FixtureFactory<"display">) => conformance("display", label, factory);
export const inputConformance = (label: string, factory: FixtureFactory<"input">) => conformance("input", label, factory);
export const accessibilityConformance = (label: string, factory: FixtureFactory<"accessibility">) => conformance("accessibility", label, factory);
export const appsConformance = (label: string, factory: FixtureFactory<"apps">) => conformance("apps", label, factory);
export const networkConformance = (label: string, factory: FixtureFactory<"network">) => conformance("network", label, factory);
export const lifecycleConformance = (label: string, factory: FixtureFactory<"lifecycle">) => conformance("lifecycle", label, factory);
