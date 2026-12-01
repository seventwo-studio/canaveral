import assert from "node:assert/strict";
import { once } from "node:events";
import { mkdtempSync, realpathSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { createHash, randomUUID } from "node:crypto";
import { test } from "node:test";
import { ServiceError } from "../../src/errors.ts";
import { LocalAdmission } from "../../src/host/local-api/admission.ts";
import { LocalMachines } from "../../src/host/local-api/machines.ts";
import type { Authority } from "../../src/host/local-api/server.ts";
import type { AdapterContext, CapabilityAdapters, InputAdapter } from "../../src/protocol/capabilities/adapters.ts";
import { inputConformance } from "../../src/protocol/capabilities/conformance/index.ts";
import type { OperationReceipt } from "../../src/protocol/capabilities/receipts.ts";

const resources = { cpu: 1, memoryMiB: 1024, diskGiB: 8 };
const capacity = { ...resources, diskGiB: 32 };
const template = { os: "ios", mode: "device", arch: "arm64", revision: "1" };
const requestId = "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa";
const fixtureMachineId = "dddddddd-dddd-dddd-dddd-dddddddddddd";

async function fixture(adapter: InputAdapter, authorize: () => boolean, gate = () => {}, adapters: Partial<CapabilityAdapters> = {}) {
  const state = mkdtempSync(join(realpathSync(tmpdir()), "canaveral-local-caps-"));
  const ledger = new LocalAdmission(state, capacity);
  const local = new LocalMachines(ledger, {
    prepare: intent => ({ ...intent, template, resources, desired: "running" }),
    runtime: entry => ({ context: { image: template, machine: entry.machine, folder: state }, adapters: { input: adapter, ...adapters }, canDelete: true }),
    gate,
    async lifecycle(_entry, action, ctx) {
      assert.ok(ctx.authorized());
      return action === "start" ? "running" : action === "stop" ? "stopped" : "deleted";
    },
  });
  const principal = { id: randomUUID(), owner: "owner", scopes: ["host:read", "host:write", "host:access"] as const };
  const authorized = { ...principal, scopes: [...principal.scopes] };
  const auth: Authority = {
    principal: authorized,
    current: () => { if (!authorize()) throw new ServiceError("Revoked.", 401); return authorized; },
    authorized: authorize,
  };
  const signal = new AbortController().signal;
  const invoke = (method: string, path: string, data: Record<string, unknown> = {}, authority = auth) =>
    local.route(method, path, authority, async () => data, signal);
  const base = `/v1/targets/machine:${fixtureMachineId}`;
  ledger.create(fixtureMachineId, principal.owner, {}, () => ({ id: fixtureMachineId, template, resources, desired: "running" }), () => {});
  ledger.update({ ...ledger.read(fixtureMachineId, principal.owner)!, observed: "running" });
  return { ledger, local, invoke, base, auth, signal, async close() { await local.close(); ledger.close(); rmSync(state, { recursive: true, force: true }); } };
}

inputConformance("host-local routing and durable receipts", async () => {
  let allowed = true, failure = "", effectsAfterRevocation = 0;
  const effects: unknown[] = [];
  const adapter: InputAdapter = {
    descriptor: () => ({ version: 1, ready: true, operations: ["tap"], limits: { coordinateSpace: "screen-points" } }),
    async tap(context, input) {
      if (!context.authorized()) { effectsAfterRevocation++; throw new ServiceError("Revoked.", 401); }
      effects.push(input);
      if (failure === "after-dispatch") throw new Error("Lost fixture response");
    },
  };
  const f = await fixture(adapter, () => allowed, () => {
    if (failure === "before-dispatch") throw new ServiceError("Refused before dispatch.", 409);
  });
  const context = (): AdapterContext => ({ machine: { id: fixtureMachineId }, image: template, folder: "", authorized: () => allowed, signal: f.signal });
  return {
    adapter, context, revoke: () => { allowed = false; }, seed() {}, observe: () => ({ effects, effectsAfterRevocation }),
    failAt: point => { failure = point; }, limits: { coordinateSpace: "screen-points" }, boundaries: {},
    cases: { tap: [{
      request: { id: requestId, body: { x: 1, y: 1 } },
      changed: { request: { id: requestId, body: { x: 2, y: 1 } } },
      assertResult: reply => assert.deepEqual(reply.receipt?.result, {}),
    }] },
    async invoke(operation, request) {
      const result = await f.invoke("POST", f.base + "/input/" + operation, { id: request.id, ...request.body });
      return { status: result!.status ?? 200, receipt: result!.body as OperationReceipt };
    },
    close: f.close,
  };
});

test("foreign owners cannot list, invoke, or read operation receipts", async t => {
  let effects = 0;
  const f = await fixture({
    descriptor: () => ({ version: 1, ready: true, operations: ["tap"], limits: {} }),
    async tap() { effects++; },
  }, () => true);
  t.after(f.close);
  const foreign = { ...f.auth.principal, owner: "another" };
  const authority: Authority = { principal: foreign, current: () => foreign, authorized: () => true };
  const path = f.base + "/input/tap", body = { id: requestId, x: 1, y: 2 };
  assert.deepEqual((await f.invoke("GET", "/v1/machines", {}, authority))?.body, []);
  await assert.rejects(f.invoke("POST", path, body, authority), { status: 404 });
  assert.equal(effects, 0);
  await f.invoke("POST", path, body);
  assert.equal(effects, 1);
  assert.equal((await f.invoke("GET", f.base + "/operations/" + requestId))?.status ?? 200, 200);
  await assert.rejects(f.invoke("GET", f.base + "/operations/" + requestId, {}, authority), { status: 404 });
});

test("stepped upload publishes only the admitted digest and replays its exact finish", async t => {
  const data = Buffer.from("fixture data"), sha256 = createHash("sha256").update(data).digest("hex");
  let publications = 0;
  const f = await fixture({ descriptor: () => ({ version: 1, ready: true, operations: [], limits: {} }) }, () => true, undefined, {
    files: {
      descriptor: () => ({ version: 1, ready: true, operations: ["transfer"], paths: "workspace", limits: { transferModes: ["steps"] } }),
      async uploadSteps(ctx) {
        return {
          async begin(intent) { assert.ok(ctx.authorized()); assert.equal(intent.sha256, sha256); },
          async write(offset, chunk) { assert.ok(ctx.authorized()); assert.deepEqual(chunk, data); return offset + chunk.byteLength; },
          async finish() { assert.ok(ctx.authorized()); publications++; return { durable: true }; },
          async abort() { return "removed"; },
        };
      },
    },
  });
  t.after(f.close);
  const base = f.base + "/files/transfers";
  const request = { id: randomUUID(), mode: "steps", direction: "upload", path: "fixtures/result", bytes: data.length, sha256, replace: false };
  assert.equal((await f.invoke("POST", base, request))?.status, 201);
  const resource = base + "/" + request.id;
  assert.equal(((await f.invoke("GET", resource))!.body as { state: string }).state, "created");
  const submit = (step: number, request: Record<string, unknown>) => f.invoke("POST", resource + "/steps", { step, request });
  await submit(1, { action: "beginUpload", path: request.path, bytes: request.bytes, sha256, replace: false });
  await submit(2, { action: "write", offset: 0, data: data.toString("base64") });
  await assert.rejects(submit(3, { action: "finish", bytes: data.length, sha256: "a".repeat(64) }), { code: "digest_mismatch" });
  assert.equal(publications, 0);
  const finish = { action: "finish", bytes: data.length, sha256 };
  const result = await submit(3, finish);
  assert.deepEqual(await submit(3, finish), result);
  assert.equal(publications, 1);
  assert.equal(((await f.invoke("GET", resource))!.body as { state: string }).state, "committed");
});

test("app scratch stays reserved until owned cleanup is confirmed", async t => {
  const data = Buffer.from("fixture app"), sha256 = createHash("sha256").update(data).digest("hex");
  let written = 0;
  const f = await fixture({ descriptor: () => ({ version: 1, ready: true, operations: [], limits: {} }) }, () => true, undefined, {
    apps: {
      descriptor: () => ({ version: 1, ready: true, operations: ["upload"], limits: {} }),
      async upload(ctx, intent) {
        const receipt = { ...intent, target: "machine:" + ctx.machine.id, chunkBytes: 524288 };
        return {
          async read() { return { ...receipt, state: "uploading", received: written }; },
          async write(offset, bytes) { assert.ok(ctx.authorized()); assert.equal(offset, 0); written = bytes.byteLength; return { ...receipt, state: "uploading", received: written }; },
          async complete() { assert.ok(ctx.authorized()); return { ...receipt, state: "ready", received: written }; },
          async delete() { assert.ok(ctx.authorized()); return { ...receipt, state: "deleted", received: 0 }; },
        };
      },
    },
  });
  t.after(f.close);
  const id = randomUUID(), base = f.base + "/apps/artifacts", path = base + "/" + id;
  assert.equal((await f.invoke("POST", base, { id, format: "ios-app-tar", bytes: data.length, sha256 }))?.status, 201);
  assert.equal(f.ledger.localReservation().diskGiB, resources.diskGiB + 2);
  await f.invoke("POST", path + "/chunks", { offset: 0, data: data.toString("base64") });
  await f.invoke("POST", path + "/complete");
  const ready = (await f.invoke("GET", path))?.body as { state: string };
  assert.equal(ready.state, "ready");
  await f.invoke("POST", path + "/delete");
  assert.deepEqual(f.ledger.localReservation(), resources);
});

test("failed local allocation retains capacity and can start after the owner proves stop", async t => {
  const state = mkdtempSync(join(realpathSync(tmpdir()), "canaveral-local-recovery-"));
  const ledger = new LocalAdmission(state, capacity);
  const principal = { id: randomUUID(), owner: "owner", scopes: ["host:write"] as const };
  const authorized = { ...principal, scopes: [...principal.scopes] };
  const auth: Authority = { principal: authorized, current: () => authorized, authorized: () => true };
  const id = randomUUID(), signals = new AbortController().signal;
  let triedStart = 0, triedDelete = "";
  const logs: string[] = [];
  const local = new LocalMachines(ledger, {
    prepare: request => ({ ...request, template, resources, desired: "running" }),
    runtime: entry => ({ context: { image: template, machine: entry.machine, folder: state }, adapters: {}, canDelete: true }),
    gate() {},
    async lifecycle(entry, action) {
      if (action === "start") { if (++triedStart === 1) throw new Error("Uncertain allocation"); return "running"; }
      if (action === "stop") return "stopped";
      const request = String(entry.machine.localDeletionId);
      if (!triedDelete) { triedDelete = request; throw new ServiceError("Lost cleanup response at /home/owner/state token=secret-value", 503); }
      assert.equal(request, triedDelete);
      return "deleted";
    },
  }, message => logs.push(message));
  t.after(async () => { await local.close(); ledger.close(); rmSync(state, { recursive: true, force: true }); });
  const create = { id, name: "fixture", templateId: "fixture" };
  const post = (path: string, value: Record<string, unknown> = {}) => local.route("POST", path, auth, async () => value, signals);
  const target = `/v1/targets/machine:${id}/lifecycle`;
  assert.equal(((await post("/v1/machines", create))!.body as { observed: string }).observed, "unknown");
  assert.deepEqual(ledger.localReservation(), resources);
  await post(target + "/stop");
  await post(target + "/start");
  await post(target + "/stop");
  assert.equal(triedStart, 2);
  await assert.rejects(post(target + "/delete"), { code: "helper_cancellation_uncertain" });
  assert.deepEqual(logs, ["Host-local machine deletion failed (unavailable); see the deletion journal."]);
  assert.ok(logs.every(line => !line.includes("secret-value") && !line.includes("/home/owner")));
  assert.deepEqual(ledger.localReservation(), resources);
  await post(target + "/delete");
  assert.deepEqual(ledger.localReservation(), { cpu: 0, memoryMiB: 0, diskGiB: 0 });
  assert.equal((await post("/v1/machines", create))?.status ?? 200, 200);
  assert.equal(triedStart, 2);
});

test("starting transitions to running and a cancelled observation leaves a durable running state", async t => {
  const state = mkdtempSync(join(realpathSync(tmpdir()), "canaveral-local-observe-"));
  const id = randomUUID(), ledger = new LocalAdmission(state, capacity);
  const principal = { id: randomUUID(), owner: "owner", scopes: ["host:write"] as const };
  const authorized = { ...principal, scopes: [...principal.scopes] };
  const auth: Authority = { principal: authorized, current: () => authorized, authorized: () => true };
  const shutdown = new AbortController();
  let dispatches = 0, observing = false;
  const local = new LocalMachines(ledger, {
    prepare: request => ({ ...request, template, resources, desired: "running" }),
    runtime: entry => ({ context: { image: template, machine: entry.machine, folder: state }, adapters: {}, canDelete: false }),
    gate() {},
    async lifecycle() { dispatches++; return "starting"; },
    async observe(_entry, ctx) {
      if (!observing) return "running";
      await new Promise<void>(resolve => ctx.signal.addEventListener("abort", () => resolve(), { once: true }));
      return "stopped";
    },
  });
  t.after(async () => { await local.close(); ledger.close(); rmSync(state, { recursive: true, force: true }); });
  const result = await local.route("POST", "/v1/machines", auth, async () => ({ id, name: "fixture", templateId: "fixture" }), shutdown.signal);
  assert.equal((result!.body as { observed: string }).observed, "starting");
  await local.reconcile(shutdown.signal);
  assert.equal(ledger.read(id, "owner")?.observed, "running");
  observing = true;
  const reconcile = local.reconcile(shutdown.signal);
  shutdown.abort();
  await reconcile;
  assert.equal(dispatches, 1);
  const reopened = new LocalAdmission(state, capacity);
  try { assert.equal(reopened.read(id, "owner")?.observed, "running"); } finally { reopened.close(); }
});

test("a process crash during periodic observation preserves the last confirmed state", { skip: process.platform === "win32" }, async t => {
  const { spawn } = await import("node:child_process");
  const state = mkdtempSync(join(realpathSync(tmpdir()), "canaveral-crash-observe-"));
  t.after(() => rmSync(state, { recursive: true, force: true }));
  const db = new LocalAdmission(state, capacity);
  const id = randomUUID(), row = db.create(id, "owner", {}, () => ({ id, template, resources, desired: "running" }), () => {}).entry;
  db.update({ ...row, observed: "running" });
  db.close();
  const script = `
    import { LocalAdmission } from ${JSON.stringify(new URL("../../src/host/local-api/admission.js", import.meta.url).href)};
    import { LocalMachines } from ${JSON.stringify(new URL("../../src/host/local-api/machines.js", import.meta.url).href)};
    const ledger = new LocalAdmission(process.argv[1], ${JSON.stringify(capacity)});
    const machines = new LocalMachines(ledger, {
      gate() {},
      runtime: row => ({ context: { machine: row.machine, image: row.machine.template, folder: process.argv[1] }, adapters: {}, canDelete: false }),
      async observe() { process.stdout.write("observing"); return new Promise(() => {}); },
      async lifecycle() { throw new Error("Observation must never dispatch a mutation"); }
    });
    setInterval(() => {}, 1000);
    await machines.reconcile(new AbortController().signal);`;
  const child = spawn(process.execPath, ["--input-type=module", "-e", script, state], { stdio: ["ignore", "pipe", "ignore"] });
  try {
    const [chunk] = await once(child.stdout, "data", { signal: AbortSignal.timeout(3000) });
    assert.equal(String(chunk), "observing");
  } finally {
    if (child.exitCode === null && child.signalCode === null) {
      const exited = once(child, "exit");
      child.kill("SIGKILL");
      await exited;
    }
  }
  const recovered = new LocalAdmission(state, capacity);
  try {
    assert.equal(recovered.read(id, "owner")?.observed, "running");
    assert.equal(recovered.read(id, "owner")?.machine.localRecovery, undefined);
  } finally { recovered.close(); }
});
