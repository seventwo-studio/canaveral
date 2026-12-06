import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import type { ChildProcess } from "node:child_process";
import { randomBytes, randomUUID } from "node:crypto";
import { once } from "node:events";
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import http from "node:http";
import net from "node:net";
import type { AddressInfo } from "node:net";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { DatabaseSync } from "node:sqlite";
import test from "node:test";
import { ConsumerClient, ConsumerServiceError, LeaseClient } from "../src/sdk/consumer-client.ts";
import { DashboardPreviews } from "../src/dashboard-previews.ts";
import { setTimeout as delay } from "node:timers/promises";
import { openLiveStateDb } from "./live-state-db.ts";
import type { AcquireRequest, Lease } from "../src/sdk/consumer-client.ts";

type Body = Record<string, unknown>;
type Reply = { status: number; body: Body };
type Binding = { controllerId: string; runnerId: string; generation: number; incarnationId: string };
type Runner = { binding: Binding; credential: string };
type Assignment = { id: string; claimId: string; leaseId: string; memberId: string; sequence: number; closed: boolean; stopRequested: boolean;
  image: { backend: string; digest: string }; lease: { state: string; revision: number; expiresAt: number; controllerNow: number } };
const main = new URL("../src/main.js", import.meta.url).pathname;
const clockModule = new URL("./fixture-clock.js", import.meta.url).pathname;
const key = () => randomBytes(32).toString("base64url");
const T0 = 1_800_000_000;
const DIGEST = "sha256:" + "cd".repeat(32), OTHER_DIGEST = "sha256:" + "ef".repeat(32);
const VM = { cpu: 4, memoryMiB: 8192, diskGiB: 20 };
const IMAGE = { id: "linux-dev", revision: "1", arch: "amd64", os: "linux", mode: "headless", backend: "appleVirtualization", digest: DIGEST, resources: VM, capabilities: ["command", "files", "pty"] };
const APPLE = { ...IMAGE, id: "linux-dev-apple", arch: "arm64", backend: "appleVirtualization", digest: OTHER_DIGEST };
const MODEL = "fixture-model:1", MODEL_DIGEST = "sha256:" + "ab".repeat(32);

function call(port: number, method: "GET" | "POST", route: string, body?: unknown, token?: string, dispatch?: (send: () => void) => void): Promise<Reply> {
  const data = body === undefined ? undefined : Buffer.from(JSON.stringify(body));
  return new Promise((resolve, reject) => {
    const request = http.request({ host: "127.0.0.1", port, method, path: route, agent: false, timeout: 10_000, headers: {
      ...(data ? { "Content-Type": "application/json", "Content-Length": data.length } : {}),
      ...(token ? { Authorization: "Bearer " + token } : {}),
    } }, response => {
      const chunks: Buffer[] = [];
      response.on("data", chunk => chunks.push(chunk as Buffer));
      response.on("error", reject);
      response.on("end", () => {
        try { resolve({ status: response.statusCode!, body: JSON.parse(Buffer.concat(chunks).toString()) as Body }); } catch (error) { reject(error); }
      });
    });
    request.once("error", reject);
    request.once("timeout", () => request.destroy(new Error("fixture timeout")));
    if (dispatch) { request.flushHeaders(); dispatch(() => request.end(data)); } else request.end(data);
  });
}

/** Forwards a request, lets the controller commit, then drops the whole reply. */
async function lossyProxy(target: () => number) {
  let forwarded = 0;
  const server = net.createServer(client => {
    const upstream = net.connect(target(), "127.0.0.1");
    client.pipe(upstream);
    upstream.on("data", () => {});
    upstream.on("end", () => { forwarded++; client.destroy(); });
    upstream.on("error", () => client.destroy());
    client.on("error", () => upstream.destroy());
  });
  await new Promise<void>(resolve => server.listen(0, "127.0.0.1", resolve));
  return { port: (server.address() as AddressInfo).port, get forwarded() { return forwarded; },
    close: () => new Promise<void>(resolve => server.close(() => resolve())) };
}

class Controller {
  constructor(readonly child: ChildProcess, readonly port: number) {}
  static async start(config: string, clockFile: string): Promise<Controller> {
    const child = spawn(process.execPath, ["--import", clockModule, main, config], {
      stdio: ["ignore", "pipe", "pipe"], env: { ...process.env, CANAVERAL_FIXTURE_CLOCK_FILE: clockFile } });
    let output = "", errors = "";
    child.stderr!.on("data", chunk => { errors += String(chunk); });
    const port = await new Promise<number>((resolve, reject) => {
      child.stdout!.on("data", chunk => {
        output += String(chunk);
        if (output.includes("\n")) resolve((JSON.parse(output.split("\n")[0]!) as { listening: { port: number } }).listening.port);
      });
      child.once("exit", code => reject(new Error(`controller exited ${code}: ${errors}`)));
    });
    return new Controller(child, port);
  }
  async kill(): Promise<void> {
    if (this.child.exitCode !== null || this.child.signalCode !== null) return;
    const exited = once(this.child, "exit");
    this.child.kill("SIGKILL");
    await exited;
  }
}

async function rejectsWith(promise: Promise<unknown>, status: number, code?: string): Promise<ConsumerServiceError> {
  try { await promise; } catch (error) {
    assert.ok(error instanceof ConsumerServiceError, String(error));
    assert.equal(error.status, status, error.message);
    if (code) assert.equal(error.code, code);
    return error;
  }
  assert.fail(`expected ${status}`);
}

async function fixture(t: { after: (fn: () => Promise<void>) => void }, workspace = false, beforeCleanup?: () => Promise<void>) {
  const dir = mkdtempSync(join(tmpdir(), "canaveral-linux-lease-"));
  const statePath = join(dir, "controller.sqlite"), clockFile = join(dir, "clock"), admin = key(), controllerId = randomUUID();
  writeFileSync(join(dir, "admin.token"), admin + "\n", { mode: 0o600 });
  writeFileSync(clockFile, String(T0));
  const config = join(dir, "config.json");
  writeFileSync(config, JSON.stringify({ statePath, adminTokenFile: join(dir, "admin.token"), controllerId, listen: { host: "127.0.0.1", port: 0 } }));
  // Retained Python lease rows that this slice must neither adopt nor alter.
  const legacy = new DatabaseSync(statePath);
  legacy.exec(`CREATE TABLE leases (id TEXT PRIMARY KEY, consumer TEXT, request TEXT, state TEXT, revision INTEGER, created REAL, expires REAL, provision_deadline REAL, credential TEXT, cleanup TEXT);
    INSERT INTO leases VALUES ('legacy-lease','legacy-app','{}','ready',3,1,2,2,'legacy-hash','notRequested');`);
  legacy.close();
  const controllers: Controller[] = [];
  const start = async () => { const c = await Controller.start(config, clockFile); controllers.push(c); return c; };
  t.after(async () => {
    try { await beforeCleanup?.(); }
    finally {
      await Promise.all(controllers.map(c => c.kill()));
      rmSync(dir, { recursive: true, force: true });
    }
  });
  let primary = await start();
  const port = () => primary.port;
  const post = (route: string, body: unknown, token?: string, via = port()) => call(via, "POST", route, body, token);
  const get = (route: string, token?: string, via = port()) => call(via, "GET", route, undefined, token);
  const ok = async (reply: Promise<Reply>) => { const r = await reply; assert.equal(r.status, 200, JSON.stringify(r.body)); return r.body; };

  async function application(limits: Body = {}) {
    const id = randomUUID();
    const created = await ok(post("/v1/consumers", { id, name: "fixture", templates: [], ...(workspace ? {linuxEgress:{enabled:true}} : {}),
      limits: { resources: { cpu: 64, memoryMiB: 131072, diskGiB: 1000 }, activeLeases: 8, defaultTTLSeconds: 100, maxTTLSeconds: 300, maxLifetimeSeconds: 300, provisioningTimeoutSeconds: 250, ...limits } }, admin));
    const credential = created.credential as string;
    const client = (via = port()) => new ConsumerClient({ baseUrl: `http://127.0.0.1:${via}`, applicationKey: credential, allowLoopbackHttp: true });
    return { id, credential, client };
  }
  async function enroll(runnerId: string = randomUUID(), generation = 1): Promise<Runner> {
    const binding = { controllerId, runnerId, generation, incarnationId: randomUUID() }, id = randomUUID(), credential = key();
    const issued = await ok(post("/v1/runner-enrollments", { id, ...binding, ttlSeconds: 60 }, admin));
    await ok(post("/v1/runner-enrollments/consume", { id, ...binding, credential }, issued.enrollmentToken as string));
    return { binding, credential };
  }
  async function domain(capacity: Body): Promise<string> {
    const id = randomUUID();
    await ok(post("/v1/resource-domains", { id, name: "physical host", capacity }, admin));
    return id;
  }
  const grant = (applicationId: string, image = IMAGE) => ok(post("/v1/linux-lease-grants", { applicationId, imageId: image.id, revision: image.revision, arch: image.arch, digest: image.digest }, admin));
  const approve = (runner: Runner, domainId: string, image = IMAGE) => post("/v1/linux-lease-runner-approvals",
    { binding: runner.binding, domainId, backend: image.backend, images: [{ id: image.id, revision: image.revision, arch: image.arch, digest: image.digest }], ...(workspace ? {workspaceIOVersion:1} : {}) }, admin);
  const claim = async (runner: Runner, claimId: string = randomUUID(), via = port()) => {
    const r = await post("/v1/runners/linux-leases/claim", { binding: runner.binding, claimId }, runner.credential, via);
    return { ...r, assignment: r.body.assignment as Assignment | null };
  };
  const receipt = (a: Assignment, extra: Body = {}) => ({ leaseId: a.leaseId, memberId: a.memberId, backend: a.image.backend, imageDigest: a.image.digest,
    observedRevision: a.lease.revision, runtimeState: "starting", ready: { command: false, pty: false, files: false }, failure: null,
    ...(workspace ? {workspaceRemoved:false,dataPlaneClosed:false} : {}),
    executionStopped: false, storageRemoved: false, credentialsErased: false, cleanup: "pending", ...extra });
  const report = (runner: Runner, assignmentId: string, sequence: number, value: unknown, via = port()) =>
    post("/v1/runners/linux-leases/report", { binding: runner.binding, assignmentId, sequence, receipt: value }, runner.credential, via);
  const running = { runtimeState: "running", ready: { command: true, pty: true, files: true } };
  const stoppedClean = { runtimeState: "stopped", executionStopped: true, storageRemoved: true, credentialsErased: true, cleanup: "complete" };
  const inspectDomain = async (id: string) => (await ok(get(`/v1/resource-domains/${id}`, admin))) as { reserved: { cpu: number }; reservations: number };
  const acquire = (extra: Partial<AcquireRequest> = {}): AcquireRequest => ({ id: randomUUID(), templateId: IMAGE.id, templateRevision: IMAGE.revision, arch: "amd64", ...extra });
  function rows(sql: string): Body[] {
    const db = openLiveStateDb(statePath);
    try { return db.prepare(sql).all().map(row => ({ ...row })) as Body[]; } finally { db.close(); }
  }
  await ok(post("/v1/linux-lease-images", {...IMAGE,...(workspace ? {workspaceIOVersion:1} : {})}, admin));
  return {
    admin, controllerId, statePath, start, port, post, get, ok, application, enroll, domain, grant, approve, claim, receipt, report, running, stoppedClean,
    inspectDomain, acquire, rows,
    clock(seconds: number) { writeFileSync(clockFile, String(seconds)); },
    leaseClient(leaseId: string, leaseKey: string) { return new LeaseClient({ baseUrl: `http://127.0.0.1:${port()}`, leaseId, leaseKey, allowLoopbackHttp: true }); },
    async restart() { await primary.kill(); primary = await start(); },
  };
}

async function ready(t: Parameters<typeof fixture>[0], ttlSeconds = 300) {
  const f = await fixture(t), app = await f.application();
  await f.grant(app.id);
  const domain = await f.domain({ cpu: 32, memoryMiB: 65536, diskGiB: 200 }), runner = await f.enroll();
  await f.ok(f.approve(runner, domain));
  const { lease } = await app.client().acquireLease(f.acquire({ ttlSeconds, requiredCapabilities: ["command"] }));
  const a = (await f.claim(runner)).assignment!;
  await f.ok(f.report(runner, a.id, 1, f.receipt(a, f.running)));
  const credential = (await app.client().rotateLeaseCredential(lease.id)).credential;
  const client = f.leaseClient(lease.id, credential), route = `/v1/leases/${lease.id}/operations`;
  const boot = { binding: runner.binding, assignmentId: a.id, bootAttempt: randomUUID(), bundleDigest: DIGEST.slice(7) };
  const pollBody = { ...boot, pollId: randomUUID() };
  const poll = (body: Body = pollBody, who = runner) => f.post("/v1/runners/linux-leases/operations/poll", body, who.credential);
  const reportOp = (id: string, receipt: Body, extra: Body = {}, who = runner) => f.post("/v1/runners/linux-leases/operations/report", { ...boot, operationId: id, receipt, ...extra }, who.credential);
  return { f, app, domain, runner, lease, a, credential, client, route, boot, pollBody, poll, reportOp };
}
const intent = () => ({ id: randomUUID(), member: "primary" as const, action: "shell" as const, arguments: { argv: ["printf", "private argument"] } });
const success = { stdoutBase64: "b2s=", stderrBase64: "", exitCode: 0, signal: null, timedOut: false, durationMs: 1, stdoutBytes: 2, stderrBytes: 0, truncated: false, terminationConfirmed: true };

test("operation roles, canonical replay, bound handoff, terminal replay and result checks", async t => {
  const x = await ready(t), { f, client, app, runner, route, credential } = x;
  const req = intent();
  for (const key of [f.admin, app.credential, runner.credential]) {
    assert.equal((await f.post(route, req, key)).status, 401);
    assert.equal((await f.get(`${route}/${req.id}`, key)).status, 401);
  }
  const first = await client.createOperation(req);
  assert.equal(first.created, true); assert.equal(first.operation.state, "queued");
  assert.equal((await client.createOperation({ arguments: req.arguments, action: "shell", member: "primary", id: req.id })).created, false);
  await rejectsWith(client.createOperation({ ...req, arguments: { argv: ["false"] } }), 409);
  await rejectsWith(client.createOperation(intent()), 429);
  await rejectsWith(client.operation(randomUUID()), 404);
  assert.equal((await f.post(route, { ...req, id: randomUUID(), extra: true }, credential)).status, 400);
  assert.equal((await client.operation(req.id)).dispatchedAt, undefined);
  const handoff = await f.ok(x.poll());
  assert.equal((await client.operation(req.id)).dispatchedAt, new Date(T0 * 1000).toISOString());
  assert.deepEqual(Object.keys(handoff).sort(), ["cancelRequested", "command", "lease", "stopRequested"]);
  assert.deepEqual(handoff.command, { id: req.id, leaseId: x.lease.id, memberId: x.a.memberId, assignmentId: x.a.id, bootAttempt: x.boot.bootAttempt,
    bundleDigest: x.boot.bundleDigest, arguments: req.arguments, startBefore: T0 + 120, timeoutMs: 30000, state: "queued" });
  assert.equal((await f.ok(x.poll({ ...x.pollBody, pollId: randomUUID() }))).command, null);
  assert.equal((await x.poll({ ...x.pollBody, bootAttempt: randomUUID() })).status, 409);
  assert.equal((await x.poll({ ...x.pollBody, bundleDigest: "00".repeat(32) })).status, 409);
  const other = await f.enroll();
  assert.equal((await x.poll({ ...x.pollBody, binding: other.binding }, other)).status, 403);
  assert.equal((await x.reportOp(req.id, { state: "succeeded", result: success }, { binding: other.binding }, other)).status, 403);
  for (const receipt of [
    { state: "unknown", result: success }, { state: "succeeded" },
    ...[{ stdoutBase64: "b2s" }, { stdoutBytes: 1 }, { stderrBytes: 1 }, { timedOut: true }, { terminationConfirmed: false },
      { extra: 1 }, { durationMs: -1 }, { stdoutBase64: Buffer.alloc(262145).toString("base64"), stdoutBytes: 262145 }].map(change => ({ state: "succeeded", result: { ...success, ...change } })),
    { state: "failed", result: success },
  ]) assert.equal((await x.reportOp(req.id, receipt)).status, 400);
  assert.equal((await f.ok(x.reportOp(req.id, { state: "succeeded", result: success }))).state, "succeeded");
  assert.equal((await f.ok(x.reportOp(req.id, { state: "failed" }))).state, "succeeded");
  assert.equal((await client.operation(req.id)).result?.stdoutBase64, "b2s=");
  const next = intent(); await client.createOperation(next);
  const replay = await f.ok(x.poll());
  assert.equal((replay.command as Body).id, req.id); assert.equal((replay.command as Body).state, "succeeded");
  assert.equal((await f.ok(x.poll({ ...x.pollBody, pollId: randomUUID() }))).command !== null, true);
  assert.equal((await f.inspectDomain(x.domain)).reservations, 1);
});

test("lost submit, poll and terminal report replies survive controller restart without redispatch", async t => {
  const x = await ready(t), { f } = x, proxy = await lossyProxy(f.port); t.after(proxy.close);
  const req = intent();
  const via = new LeaseClient({ baseUrl: `http://127.0.0.1:${proxy.port}`, leaseId: x.lease.id, leaseKey: x.credential, allowLoopbackHttp: true });
  await assert.rejects(via.createOperation(req), (e: unknown) => (e as { outcome: string }).outcome === "unknown");
  await f.restart(); assert.equal((await f.leaseClient(x.lease.id, x.credential).createOperation(req)).created, false);
  await assert.rejects(f.post("/v1/runners/linux-leases/operations/poll", x.pollBody, x.runner.credential, proxy.port));
  await f.restart(); const command = (await f.ok(x.poll())).command;
  assert.equal((command as Body).id, req.id);
  await assert.rejects(f.post("/v1/runners/linux-leases/operations/report", { ...x.boot, operationId: req.id, receipt: { state: "succeeded", result: success } }, x.runner.credential, proxy.port));
  await f.restart(); assert.equal((await f.ok(x.reportOp(req.id, { state: "succeeded", result: success }))).state, "succeeded");
  assert.equal(((await f.ok(x.poll())).command as Body).state, "succeeded");
  assert.equal(f.rows("SELECT count(*) AS n FROM linux_operations")[0]!.n, 1);
  assert.equal(f.rows("SELECT count(*) AS n FROM linux_operation_polls")[0]!.n, 1);
});

test("server deadline marks unknown and permanently retains the lane; expiry cancels without release", async t => {
  const x = await ready(t), req = intent(); await x.client.createOperation(req); await x.f.ok(x.poll());
  x.f.clock(T0 + 35);
  assert.equal((await x.client.operation(req.id)).state, "unknown");
  await rejectsWith(x.client.createOperation(intent()), 429);
  assert.equal((await x.f.ok(x.poll())).cancelRequested, true);
  assert.equal((await x.f.ok(x.reportOp(req.id, { state: "succeeded", result: success }))).state, "unknown");
  await rejectsWith(x.client.createOperation(intent()), 429);
  x.f.clock(T0 + 300);
  const ended = await x.f.ok(x.poll()); assert.equal(ended.cancelRequested, true);
  assert.equal((ended.lease as Body).state, "expired");
  assert.equal((await x.f.inspectDomain(x.domain)).reservations, 1);
  assert.equal((await x.f.ok(x.poll({ ...x.pollBody, pollId: randomUUID() }))).command, null);
});

test("start window is persisted across renewal and queued expiry is definite failure", async t => {
  const x = await ready(t, 100), req = intent(); await x.client.createOperation(req);
  x.f.clock(T0 + 50); await x.client.renew({ id: randomUUID(), expectedRevision: 2, ttlSeconds: 250 });
  assert.equal(x.f.rows("SELECT start_before FROM linux_operations")[0]!.start_before, T0 + 100);
  x.f.clock(T0 + 100); assert.equal((await x.client.operation(req.id)).state, "failed");
  assert.equal((await x.f.ok(x.poll())).command, null);
  await x.client.createOperation(intent());
});

for (const dispatched of [false, true]) for (const invalidation of ["rotation", "readiness", "approval", "application", "runner", "release"] as const) {
  test(`${dispatched ? "dispatched" : "queued"} work is invalidated by ${invalidation}`, async t => {
    const x = await ready(t), req = intent(); await x.client.createOperation(req);
    if (dispatched) await x.f.ok(x.poll());
    let current = x.client;
    switch (invalidation) {
      case "rotation": current = x.f.leaseClient(x.lease.id, (await x.app.client().rotateLeaseCredential(x.lease.id)).credential); await rejectsWith(x.client.operation(req.id), 401); break;
      case "readiness": await x.f.ok(x.f.report(x.runner, x.a.id, 2, x.f.receipt(x.a, { runtimeState: "running" }))); break;
      case "approval": await x.f.ok(x.f.post("/v1/linux-lease-runner-approvals/revoke", { binding: x.runner.binding }, x.f.admin)); break;
      case "application": await x.f.ok(x.f.post(`/v1/consumers/${x.app.id}/revoke`, {}, x.f.admin)); await rejectsWith(current.operation(req.id), 401); break;
      case "runner": await x.f.ok(x.f.post("/v1/runners/revoke", x.runner.binding, x.f.admin)); assert.equal((await x.poll()).status, 401); break;
      case "release": await x.client.release({ id: randomUUID() }); break;
    }
    if (invalidation !== "application") assert.equal((await current.operation(req.id)).state, dispatched ? "unknown" : "failed");
    if (invalidation !== "runner") {
      const poll = await x.f.ok(x.poll());
      assert.equal(poll.cancelRequested, dispatched || invalidation !== "rotation");
      assert.equal(poll.stopRequested, invalidation !== "rotation");
    }
    assert.equal((await x.f.inspectDomain(x.domain)).reservations, 1);
    if (invalidation === "readiness") {
      await x.f.ok(x.f.report(x.runner, x.a.id, 3, x.f.receipt(x.a, x.f.running)));
      if (dispatched) await rejectsWith(current.createOperation(intent()), 429);
      else assert.equal((await current.createOperation(intent())).created, true);
    }
  });
}

test("foreign lease operation IDs and poll IDs never cross assignments, even after closing", async t => {
  const x = await ready(t), req = intent(); await x.client.createOperation(req); await x.f.ok(x.poll());
  const second = await x.app.client().acquireLease(x.f.acquire({ ttlSeconds: 300 }));
  const a = (await x.f.claim(x.runner)).assignment!;
  await x.f.ok(x.f.report(x.runner, a.id, 1, x.f.receipt(a, x.f.running)));
  const c = x.f.leaseClient(second.lease.id, (await x.app.client().rotateLeaseCredential(second.lease.id)).credential);
  await rejectsWith(c.operation(req.id), 404); await rejectsWith(c.createOperation(req), 404);
  assert.equal((await x.poll({ ...x.pollBody, assignmentId: a.id })).status, 409);
  assert.equal((await x.reportOp(req.id, { state: "failed" }, { assignmentId: a.id })).status, 404);
  await x.client.release({ id: randomUUID() });
  await x.f.ok(x.f.report(x.runner, x.a.id, 2, x.f.receipt(x.a, { ...x.f.stoppedClean, ready: { command: false, files: false, pty: false } })));
  assert.equal((await x.f.ok(x.poll())).cancelRequested, true);
  assert.equal((await x.f.ok(x.reportOp(req.id, { state: "failed" }))).state, "unknown");
  await x.f.ok(x.f.post("/v1/runners/revoke", x.runner.binding, x.f.admin));
  const newer = await x.f.enroll(x.runner.binding.runnerId, 2);
  assert.equal((await x.reportOp(req.id, { state: "failed" }, { binding: newer.binding }, newer)).status, 403);
});

test("null polls can claim later; terminal reports are ownership checked and never release reservations", async t => {
  const x = await ready(t);
  assert.equal((await x.f.ok(x.poll())).command, null);
  assert.equal(x.f.rows("SELECT count(*) AS n FROM linux_operation_polls")[0]!.n, 0);
  const req = intent(); await x.client.createOperation(req);
  assert.equal((await x.reportOp(req.id, { state: "failed" })).status, 409);
  assert.equal(((await x.f.ok(x.poll())).command as Body).id, req.id);
  assert.equal((await x.f.ok(x.reportOp(req.id, { state: "failed" }))).state, "failed");
  assert.equal((await x.f.ok(x.poll())).cancelRequested, true);
  assert.equal((await x.f.ok(x.reportOp(req.id, { state: "succeeded", result: success }))).state, "failed");
  assert.equal((await x.f.inspectDomain(x.domain)).reservations, 1);
  assert.equal((await x.client.createOperation(intent())).created, true);
});

test("SDK validates local intent, response binding and unknown mutation outcomes without retries", async t => {
  let count = 0;
  const id = randomUUID(), req = intent();
  let reply: Body = { id: req.id, leaseId: id, member: "primary", state: "queued", updatedAt: new Date(T0 * 1000).toISOString() };
  const server = http.createServer((request, response) => {
    count++; request.resume();
    assert.equal(request.headers.authorization, "Bearer " + credential);
    response.writeHead(201, { "Content-Type": "application/json" }); response.end(JSON.stringify(reply));
  });
  const credential = key();
  await new Promise<void>(resolve => server.listen(0, "127.0.0.1", resolve));
  t.after(() => new Promise<void>(resolve => server.close(() => resolve())));
  const client = new LeaseClient({ baseUrl: `http://127.0.0.1:${(server.address() as AddressInfo).port}`, leaseId: id, leaseKey: credential, allowLoopbackHttp: true });
  await assert.rejects(client.createOperation({ ...req, arguments: { argv: [] } })); assert.equal(count, 0);
  assert.equal((await client.createOperation(req)).created, true); assert.equal(count, 1);
  for (const change of [{ leaseId: randomUUID() }, { id: randomUUID() }, { member: "other" }, { state: "unknown", result: success }, { state: "succeeded" }]) {
    const previous = reply; reply = { ...reply, ...change };
    await assert.rejects(client.createOperation(req), (e: unknown) => (e as { code: string; outcome: string }).code === "response_invalid" && (e as { outcome: string }).outcome === "unknown");
    reply = previous;
  }
  assert.equal(count, 6);
});

test("dispatch readiness is explicit and expiry bounds the server deadline", async t => {
  const x = await ready(t, 30);
  await x.f.ok(x.f.report(x.runner, x.a.id, 2, x.f.receipt(x.a, { runtimeState: "running" })));
  await rejectsWith(x.client.createOperation(intent()), 409);
  assert.equal((await x.f.ok(x.poll())).command, null);
  await x.f.ok(x.f.report(x.runner, x.a.id, 3, x.f.receipt(x.a, x.f.running)));
  const req = intent(); await x.client.createOperation(req); await x.f.ok(x.poll());
  const stored = x.f.rows("SELECT start_before,deadline FROM linux_operations")[0]!;
  assert.deepEqual([stored.start_before, stored.deadline], [T0 + 30, T0 + 30]);
  const other = await x.f.enroll();
  assert.equal((await x.reportOp(req.id, { state: "bogus" }, { binding: other.binding }, other)).status, 403);
  x.f.clock(T0 + 30);
  assert.equal((await x.client.operation(req.id)).state, "unknown");
  assert.equal((await x.f.ok(x.poll())).cancelRequested, true);
});

async function workspaceReady(t: Parameters<typeof fixture>[0], filesOnly=false) {
  const f=await fixture(t,true), app=await f.application(); await f.grant(app.id);
  const domain=await f.domain({cpu:32,memoryMiB:65536,diskGiB:200}), runner=await f.enroll(); await f.ok(f.approve(runner,domain));
  const {lease}=await app.client().acquireLease(f.acquire({ttlSeconds:300,requiredCapabilities:['files']}));
  const a=(await f.claim(runner)).assignment!;
  await f.ok(f.report(runner,a.id,1,f.receipt(a,{runtimeState:'running',ready:{command:!filesOnly,pty:true,files:true}})));
  const credential=(await app.client().rotateLeaseCredential(lease.id)).credential, client=f.leaseClient(lease.id,credential);
  const boot={binding:runner.binding,assignmentId:a.id,bootAttempt:randomUUID(),bundleDigest:DIGEST.slice(7)};
  const poll=(pollId=randomUUID())=>f.post('/v1/runners/linux-leases/transfers/poll',{...boot,pollId},runner.credential);
  const report=(id:string,step:number,receipt:Body)=>f.post('/v1/runners/linux-leases/transfers/report',{...boot,transferId:id,step,receipt},runner.credential);
  return {f,app,domain,runner,lease,a,credential,client,boot,poll,report};
}
const emptyHash='e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855';
test('workspace admission snapshots egress, explicit version, disk accounting and cleanup evidence',async t=>{
  const {f,app,domain,runner,lease,a,client}=await workspaceReady(t);
  const assignment=a as unknown as Body;
  assert.equal(assignment.workspaceIOVersion,1); assert.deepEqual(assignment.egress,{enabled:true,policy:'public-https-v1'});
  assert.deepEqual(assignment.workspace,{bytes:20*1073741824-67108864,overheadBytes:67108864});
  await client.renew({id:randomUUID(),expectedRevision:2,ttlSeconds:300});
  const replay=(await f.claim(runner,a.claimId)).assignment as unknown as Body; assert.deepEqual(replay.egress,assignment.egress);
  assert.equal((await f.post('/v1/leases',{...f.acquire(),linuxEgress:{enabled:true}},app.credential)).status,400);
  await client.release({id:randomUUID()});
  const clean=f.receipt(a,{...f.stoppedClean,observedRevision:4});
  assert.equal((await f.report(runner,a.id,2,clean)).status,409); assert.equal((await f.inspectDomain(domain)).reservations,1);
  await f.ok(f.report(runner,a.id,2,{...clean,workspaceRemoved:true,dataPlaneClosed:true})); assert.equal((await f.inspectDomain(domain)).reservations,0);
});
test('workspace command timeout normalization and frozen execution/receipt deadlines',async t=>{
  const {f,client,boot,runner,credential}=await workspaceReady(t),r=intent();
  await client.createOperation(r); assert.equal((await client.createOperation({...r,arguments:{...r.arguments,timeoutMs:30000}})).created,false);
  const result=await f.ok(f.post('/v1/runners/linux-leases/operations/poll',{...boot,pollId:randomUUID()},runner.credential));
  const c=result.command as Body; assert.equal(c.timeoutMs,30000);assert.equal(c.executionDeadlineAt,T0+30);
  const row=f.rows('SELECT deadline FROM linux_operations')[0]!; assert.equal(row.deadline,T0+35);
  for(const timeoutMs of [0,1800001,1.5]) assert.equal((await f.post(`/v1/leases/${(result.command as Body).leaseId}/operations`,{...intent(),arguments:{argv:['true'],timeoutMs}},credential)).status,400);
});
test('files-only boot registration, upload replay, changed intent and current-key enforcement',async t=>{
  const {f,app,lease,client,poll,report}=await workspaceReady(t,true),id=randomUUID();
  const intent={id,member:'primary' as const,direction:'upload' as const,path:'empty',bytes:0,sha256:emptyHash,replace:false};
  assert.equal((await client.createTransfer(intent)).state,'created'); await client.createTransfer(intent);
  await assert.rejects(client.createTransfer({...intent,path:'changed'}),e=>e instanceof ConsumerServiceError&&e.status===409);
  assert.equal((await f.get(`/v1/leases/${lease.id}/transfers/${id}`,app.credential)).status,403);
  await client.createTransferStep(id,1,{action:'beginUpload',path:'empty',bytes:0,sha256:emptyHash,replace:false});
  const pin=randomUUID(),p=await f.ok(poll(pin)); assert.equal((p.transfer as Body).id,id);assert.deepEqual(await f.ok(poll(pin)),p);
  assert.equal((await f.ok(poll())).transfer,null);
  await f.ok(report(id,1,{state:'writing',offset:0})); await f.ok(report(id,1,{state:'writing',offset:0}));
  assert.equal((await report(id,1,{state:'failed',code:'disk_full'})).status,409);
  assert.equal((await client.createTransferStep(id,1,{action:'beginUpload',path:'empty',bytes:0,sha256:emptyHash,replace:false})).state,'succeeded');
  await client.createTransferStep(id,2,{action:'finish',bytes:0,sha256:emptyHash});await f.ok(poll());await f.ok(report(id,2,{state:'committed',bytes:0,sha256:emptyHash,durable:true}));
  assert.equal((await client.transfer(id)).durable,true);
  await app.client().rotateLeaseCredential(lease.id); await assert.rejects(client.transfer(id));
});
test('download cursor checks, chunk eviction and verified empty/byte hashing',async t=>{
  const {f,client,poll,report}=await workspaceReady(t),id=randomUUID(),sha='ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad';
  await client.createTransfer({id,member:'primary',direction:'download',path:'file'});
  await client.createTransferStep(id,1,{action:'beginDownload',path:'file'});await f.ok(poll());await f.ok(report(id,1,{state:'reading',offset:0,bytes:3}));
  await assert.rejects(client.createTransferStep(id,2,{action:'read',offset:1,maxBytes:2}));
  await client.createTransferStep(id,2,{action:'read',offset:0,maxBytes:3});await f.ok(poll());
  assert.equal((await report(id,2,{state:'reading',offset:4,data:'YWJj'})).status,400);
  await f.ok(report(id,2,{state:'reading',offset:3,data:'YWJj'}));assert.equal((await client.transferStep(id,2)).receipt?.data,'YWJj');
  await assert.rejects(client.createTransferStep(id,3,{action:'finish',bytes:3,sha256:emptyHash}));
  await client.createTransferStep(id,3,{action:'finish',bytes:3,sha256:sha});
  await assert.rejects(client.transferStep(id,2),e=>e instanceof ConsumerServiceError&&e.code==='chunk_evicted');
  await f.ok(poll());await f.ok(report(id,3,{state:'verified',bytes:3,sha256:sha}));assert.equal((await client.transfer(id)).state,'verified');
});
for(const dispatched of [false,true]) test(`restart ${dispatched?'dispatched unknown':'queued failed'} and late receipt cannot replace terminal`,async t=>{
  const {f,client,poll,report,lease,credential}=await workspaceReady(t),id=randomUUID();
  await client.createTransfer({id,member:'primary',direction:'download',path:'file'});await client.createTransferStep(id,1,{action:'beginDownload',path:'file'});
  if(dispatched) await f.ok(poll());await f.restart();
  const reconnected=f.leaseClient(lease.id,credential);
  const s=await reconnected.transferStep(id,1);assert.equal(s.state,dispatched?'unknown':'failed');assert.equal(s.receipt?.code,'controller_restarted');
  if(dispatched) {await f.ok(report(id,1,{state:'reading',offset:0,bytes:0}));assert.equal((await reconnected.transferStep(id,1)).state,'unknown');}
});
for(const loss of ['rotation','release','expiry','revocation']) test(`transfer ${loss} invalidates publication authority`,async t=>{
  const {f,app,lease,client,poll,report}=await workspaceReady(t),id=randomUUID();
  await client.createTransfer({id,member:'primary',direction:'download',path:'file'});await client.createTransferStep(id,1,{action:'beginDownload',path:'file'});await f.ok(poll());
  let current=client;
  if(loss==='rotation') current=f.leaseClient(lease.id,(await app.client().rotateLeaseCredential(lease.id)).credential);
  if(loss==='release') await client.release({id:randomUUID()});if(loss==='expiry') f.clock(T0+301);
  if(loss==='revocation') await f.ok(f.post(`/v1/consumers/${app.id}/revoke`,{},f.admin));
  assert.equal((await f.ok(report(id,1,{state:'reading',offset:0,bytes:0}))).state,'unknown');
  if(loss!=='revocation') assert.equal((await current.transferStep(id,1)).state,'unknown');
});

test('files loss permanently closes file lane but commands remain available',async t=>{
  const {f,client,a,runner}=await workspaceReady(t);
  await f.ok(f.report(runner,a.id,2,f.receipt(a,{observedRevision:2,runtimeState:'running',ready:{command:true,pty:true,files:false}})));
  await assert.rejects(client.createTransfer({id:randomUUID(),member:'primary',direction:'download',path:'file'}),e=>e instanceof ConsumerServiceError&&e.code==='files_not_ready');
  assert.equal((await f.report(runner,a.id,3,f.receipt(a,{observedRevision:2,...f.running}))).status,409);
  assert.equal((await client.createOperation(intent())).operation.state,'queued');
});
test('transfer role, foreign lease, strict path and oversized chunk checks',async t=>{
  const {f,app,lease,client,runner}=await workspaceReady(t),id=randomUUID();
  const url=`/v1/leases/${lease.id}/transfers`;
  for(const token of [f.admin,app.credential,runner.credential]) assert.equal((await f.post(url,{id,member:'primary',direction:'download',path:'file'},token)).body.code,'credential_role');
  for(const path of ['../file','/etc/passwd','.canaveral/secret']) await assert.rejects(client.createTransfer({id,member:'primary',direction:'download',path}),e=>e instanceof ConsumerServiceError&&e.code==='invalid_path');
  await client.createTransfer({id,member:'primary',direction:'upload',path:'file',bytes:65537,sha256:emptyHash,replace:false});
  await assert.rejects(client.createTransferStep(id,1,{action:'write',offset:0,data:Buffer.alloc(65537).toString('base64')}),e=>e instanceof ConsumerServiceError&&e.code==='chunk_too_large');
});

test('additive workspace migration preserves legacy leases, assignments, credentials and operations',async t=>{
  const {f,client,lease,credential,a}=await ready(t);const op=intent();await client.createOperation(op);
  const db=openLiveStateDb(f.statePath);
  try {
    for(const [table,columns] of Object.entries({linux_lease_images:['workspace_version'],linux_lease_runner_approvals:['workspace_version'],linux_leases:['workspace_version','workspace','egress'],linux_lease_assignments:['workspace_version','workspace','egress','workspace_removed','data_plane_closed','files_lost'],linux_operations:['timeout_ms','execution_deadline']})) for(const column of columns) db.exec(`ALTER TABLE ${table} DROP COLUMN ${column}`);
    db.prepare('UPDATE linux_operations SET request=? WHERE id=?').run(JSON.stringify(op),op.id);
  } finally { db.close(); }
  await f.restart();
  const reconnected=f.leaseClient(lease.id,credential);assert.equal((await reconnected.inspect()).id,lease.id);
  assert.equal((await reconnected.createOperation(op)).created,false);
  assert.equal(f.rows(`SELECT workspace_version FROM linux_leases WHERE id='${lease.id}'`)[0]!.workspace_version,null);
  assert.equal(f.rows(`SELECT workspace_version FROM linux_lease_assignments WHERE id='${a.id}'`)[0]!.workspace_version,null);
});

test('queued admission entry snapshots current grant and replay never updates it',async t=>{
  const f=await fixture(t,true),app=await f.application();await f.grant(app.id);
  const domain=await f.domain({cpu:32,memoryMiB:65536,diskGiB:200}),runner=await f.enroll();await f.ok(f.approve(runner,domain));
  const {SqliteStore}=await import('../src/sqlite.ts'),{ConsumerIdentities}=await import('../src/consumers.ts'),{LinuxLeases}=await import('../src/linux-leases.ts'),{RunnerEnrollment}=await import('../src/enrollment.ts');
  const store=new SqliteStore(f.statePath,()=>T0),identities=new ConsumerIdentities(store),leases=new LinuxLeases(store,identities,new RunnerEnrollment(store,f.controllerId));
  const request=f.acquire();leases.acquireForApplication(app.id,request);
  // Simulate historical specification change without granting an in-place policy API.
  store.transaction(db=>{const row=db.prepare('SELECT specification FROM consumers WHERE id=?').get(app.id) as {specification:string};const spec=JSON.parse(row.specification);spec.linuxEgress.enabled=false;db.prepare('UPDATE consumers SET specification=? WHERE id=?').run(JSON.stringify(spec),app.id);});
  assert.equal(leases.acquireForApplication(app.id,request).created,false);
  assert.deepEqual(JSON.parse(f.rows(`SELECT egress FROM linux_leases WHERE id='${request.id}'`)[0]!.egress as string),{enabled:true,policy:'public-https-v1'});
  const second=f.acquire();leases.acquireForApplication(app.id,second);
  assert.deepEqual(JSON.parse(f.rows(`SELECT egress FROM linux_leases WHERE id='${second.id}'`)[0]!.egress as string),{enabled:false,policy:'public-https-v1'});
});

for (const reason of ["failed", "unknown", "rotation"] as const) {
  test(`operation-only ${reason} cancellation keeps a ready lease eligible`, async t => {
    const x = await ready(t), req = intent();
    await x.client.createOperation(req); await x.f.ok(x.poll());
    if (reason === "failed") await x.f.ok(x.reportOp(req.id, { state: "failed" }));
    else if (reason === "unknown") x.f.clock(T0 + 35);
    else await x.app.client().rotateLeaseCredential(x.lease.id);
    const poll = await x.f.ok(x.poll());
    assert.equal(poll.cancelRequested, true);
    assert.equal(poll.stopRequested, false);
    assert.equal((poll.lease as Body).state, "ready");
    assert.equal((await x.f.inspectDomain(x.domain)).reservations, 1);
  });
}

test("revoked approval requests a failure-bearing stop and releases only after cleanup", async t => {
  const x = await ready(t), req = intent();
  await x.client.createOperation(req); await x.f.ok(x.poll());
  await x.f.ok(x.f.post("/v1/linux-lease-runner-approvals/revoke", { binding: x.runner.binding }, x.f.admin));
  const poll = await x.f.ok(x.poll());
  assert.equal(poll.cancelRequested, true);
  assert.equal(poll.stopRequested, true);
  assert.equal((poll.lease as Body).state, "ready");
  const stopped = await x.f.ok(x.f.report(x.runner, x.a.id, 2, x.f.receipt(x.a, { runtimeState: "stopped", failure: "runtime" })));
  assert.equal((stopped.lease as Body).state, "failed");
  assert.equal(stopped.released, false);
  assert.equal((await x.f.inspectDomain(x.domain)).reservations, 1);
  const clean = await x.f.ok(x.f.report(x.runner, x.a.id, 3, x.f.receipt(x.a, { ...x.f.stoppedClean, failure: "runtime" })));
  assert.equal(clean.released, true);
  assert.equal((await x.f.inspectDomain(x.domain)).reservations, 0);
});

test('starting report replay before initial readiness never requests a stop', async t => {
  const f = await fixture(t), app = await f.application();
  await f.grant(app.id);
  const domain = await f.domain(VM), runner = await f.enroll();
  await f.ok(f.approve(runner, domain));
  await app.client().acquireLease(f.acquire({requiredCapabilities: ['command']}));
  const a = (await f.claim(runner)).assignment!;
  const body = {binding: runner.binding, assignmentId: a.id, bootAttempt: randomUUID(), bundleDigest: DIGEST.slice(7), pollId: randomUUID()};
  const poll = () => f.ok(f.post('/v1/runners/linux-leases/operations/poll', body, runner.credential));
  for (const replay of [false, true]) {
    if (replay) {
      const starting = f.receipt(a);
      await f.ok(f.report(runner, a.id, 1, starting));
      await f.ok(f.report(runner, a.id, 1, starting));
    }
    const reply = await poll();
    assert.equal(reply.command, null); assert.equal(reply.stopRequested, false);
  }
  await f.ok(f.report(runner, a.id, 2, f.receipt(a, f.running)));
  assert.equal((await poll()).stopRequested, false);
  await f.ok(f.report(runner, a.id, 3, f.receipt(a, {runtimeState: 'running'})));
  assert.equal((await poll()).stopRequested, true);
});

test('exit report after rotation acknowledges the stored terminal outcome', async t => {
  const x = await ready(t), req = intent();
  await x.client.createOperation(req); await x.f.ok(x.poll());
  await x.app.client().rotateLeaseCredential(x.lease.id);
  const ack = await x.f.ok(x.reportOp(req.id, {state: 'succeeded', result: success}));
  assert.equal(ack.state, 'unknown');
  assert.deepEqual(await x.f.ok(x.reportOp(req.id, {state: 'succeeded', result: success})), ack);
  assert.equal((await x.f.ok(x.poll())).stopRequested, false);
});

for (const loss of ['rotation','restart'] as const) test(`transfer ${loss} cancellation does not stop active lease`, async t => {
  const {f,app,lease,client,poll}=await workspaceReady(t);
  const id=randomUUID();
  await client.createTransfer({id,member:'primary',direction:'download',path:'file'});
  await client.createTransferStep(id,1,{action:'beginDownload',path:'file'}); await f.ok(poll());
  if(loss==='rotation') await app.client().rotateLeaseCredential(lease.id); else await f.restart();
  const reply=await f.ok(poll());
  assert.equal(reply.cancelRequested,true); assert.equal(reply.stopRequested,false);
  assert.equal((reply.lease as Body).state,'ready');
});

const boxIntent = () => ({ templateId: IMAGE.id, templateRevision: IMAGE.revision, arch: 'amd64', ttlSeconds: 100, requiredCapabilities: ['command'] });
async function submitBox(f: Awaited<ReturnType<typeof fixture>>, app: {credential:string}, extra: Body = {}, via?: number) {
  const r=await f.post('/v1/requests',{id:randomUUID(),kind:'linux-lease',intent:boxIntent(),...extra},app.credential,via);
  assert([200,201].includes(r.status),JSON.stringify(r.body));return r.body;
}

test('workspace queue retains ended boxes until both cleanup proofs, snapshots admission and survives restart/replay',async t=>{
  const f=await fixture(t,true),app=await f.application({maxConcurrentBoxes:1});await f.grant(app.id);
  const d=await f.domain({cpu:32,memoryMiB:65536,diskGiB:200}),runner=await f.enroll();await f.ok(f.approve(runner,d));
  const first=await submitBox(f,app);assert.equal(first.state,'admitted');
  const a=(await f.claim(runner)).assignment!;await f.ok(f.report(runner,a.id,1,f.receipt(a,f.running)));
  const waiting=await submitBox(f,app);assert.equal(waiting.state,'waiting');
  assert.equal(f.rows(`SELECT * FROM linux_leases WHERE id='${waiting.id}'`).length,0);
  await f.restart();assert.equal((await f.ok(f.get(`/v1/requests/${waiting.id}`,app.credential))).state,'waiting');
  assert.equal((await f.ok(f.get(`/v1/requests/${first.id}`,app.credential))).target,first.id);
  const key=(await app.client().rotateLeaseCredential(first.id as string)).credential;
  assert.equal((await f.leaseClient(first.id as string,key).inspect()).state,'ready');
  await app.client().cancelRequest(first.id as string);
  await rejectsWith(app.client().acquireLease(f.acquire()),429);
  for(const [workspaceRemoved,dataPlaneClosed] of [[false,true],[true,false]]) {
    assert.equal((await f.report(runner,a.id,2,f.receipt(a,{observedRevision:3,...f.stoppedClean,workspaceRemoved,dataPlaneClosed}))).status,409);
    assert.equal((await f.ok(f.get(`/v1/requests/${waiting.id}`,app.credential))).state,'waiting');
  }
  const db=openLiveStateDb(f.statePath);
  try {
    const row=db.prepare('SELECT specification FROM consumers WHERE id=?').get(app.id)!;
    const spec=JSON.parse(row.specification as string);spec.linuxEgress.enabled=false;
    db.prepare('UPDATE consumers SET specification=? WHERE id=?').run(JSON.stringify(spec),app.id);
  } finally { db.close(); }
  await f.ok(f.report(runner,a.id,2,f.receipt(a,{observedRevision:3,...f.stoppedClean,workspaceRemoved:true,dataPlaneClosed:true})));
  assert.equal((await f.ok(f.get(`/v1/requests/${waiting.id}`,app.credential))).state,'admitted');
  assert.deepEqual(JSON.parse(f.rows(`SELECT egress FROM linux_leases WHERE id='${waiting.id}'`)[0]!.egress as string),{enabled:false,policy:'public-https-v1'});
  const replay=await f.post('/v1/requests',{id:waiting.id,kind:'linux-lease',intent:boxIntent()},app.credential);assert.equal(replay.status,200);assert.equal(replay.body.target,waiting.id);
  assert.equal(f.rows(`SELECT * FROM linux_leases WHERE id='${waiting.id}'`).length,1);
});

test('workspace waiting cancellation and deadline do not start lease TTL; admitted cancellation releases',async t=>{
  const f=await fixture(t,true),app=await f.application({maxConcurrentBoxes:1});await f.grant(app.id);
  const d=await f.domain(VM),runner=await f.enroll();await f.ok(f.approve(runner,d));
  const first=await submitBox(f,app),cancel=await submitBox(f,app),expires=await submitBox(f,app,{deadline:new Date((T0+20)*1000).toISOString()}),next=await submitBox(f,app,{deadline:new Date((T0+25)*1000).toISOString()});
  assert.equal((await app.client().cancelRequest(cancel.id as string)).state,'cancelled');
  f.clock(T0+20);assert.equal((await app.client().inspectRequest(expires.id as string)).state,'expired');
  assert.equal(f.rows(`SELECT * FROM linux_leases WHERE id='${next.id}'`).length,0);
  await app.client().cancelRequest(first.id as string);
  assert.equal((await app.client().inspectRequest(next.id as string)).state,'admitted');
  assert.equal(f.rows(`SELECT expires FROM linux_leases WHERE id='${next.id}'`)[0]!.expires,T0+120);
  f.clock(T0+30);assert.equal((await app.client().inspectRequest(next.id as string)).state,'admitted');
  assert.equal((await app.client().inspectLease(next.id as string)).state,'provisioning');
  await app.client().cancelRequest(next.id as string);assert.equal((await f.inspectDomain(d)).reservations,0);
});

for(const mode of ['direct','queued','mixed']) for(const bound of ['quota','physical']) test(`two controller workspace writers serialize ${mode} ${bound} admission`,async t=>{
  const f=await fixture(t,true),app=await f.application({maxConcurrentBoxes:bound==='quota'?1:8});await f.grant(app.id);
  const d=await f.domain(bound==='physical'?VM:{cpu:32,memoryMiB:65536,diskGiB:200}),runner=await f.enroll();await f.ok(f.approve(runner,d));const second=await f.start();
  const sends: (()=>void)[]=[];
  const barrier=(send:()=>void)=>{sends.push(send);if(sends.length===2) for(const dispatch of sends) dispatch();};
  const requests=await Promise.all([0,1].map(i=>{
    const direct=mode==='direct'||(mode==='mixed'&&i===0);
    return call(i===0?f.port():second.port,'POST',direct?'/v1/leases':'/v1/requests',direct?f.acquire():{id:randomUUID(),kind:'linux-lease',intent:boxIntent()},app.credential,barrier);
  }));
  assert(requests.every(r=>[200,201,429,503].includes(r.status)));
  assert.equal(f.rows('SELECT * FROM linux_leases').length,1);assert.equal((await f.inspectDomain(d)).reservations,1);assert.equal((await f.inspectDomain(d)).reserved.cpu,VM.cpu);
});

test('workspace queue round robin gives both applications a turn',async t=>{
  const f=await fixture(t,true),a=await f.application({maxConcurrentBoxes:1}),b=await f.application({maxConcurrentBoxes:1});await f.grant(a.id);await f.grant(b.id);
  const d=await f.domain(VM),runner=await f.enroll();await f.ok(f.approve(runner,d));
  const head=await submitBox(f,a),own=await submitBox(f,a),other=await submitBox(f,b);
  await a.client().cancelRequest(head.id as string);
  assert.equal((await b.client().inspectRequest(other.id as string)).state,'admitted');
  assert.equal((await a.client().inspectRequest(own.id as string)).state,'waiting');
  await b.client().cancelRequest(other.id as string);assert.equal((await a.client().inspectRequest(own.id as string)).state,'admitted');
});

test('box limit validates safe positive integers and normalizes old stored application policies',async t=>{
  const f=await fixture(t,true),app=await f.application();
  const applications=(await f.ok(f.get('/v1/consumers',f.admin))).consumers as Body[];
  assert.equal(((applications.find(a=>a.id===app.id)!.limits) as Body).maxConcurrentBoxes,8);
  const spec=JSON.parse(f.rows(`SELECT specification FROM consumers WHERE id='${app.id}'`)[0]!.specification as string);
  assert.equal(Object.hasOwn(spec.limits,'maxConcurrentBoxes'),false);
  await f.restart();assert.equal((((await f.ok(f.get('/v1/consumers',f.admin))).consumers as Body[]).find(a=>a.id===app.id)!.limits as Body).maxConcurrentBoxes,8);
  for(const limit of [0,-1,1.1,Number.MAX_SAFE_INTEGER+1,'1',null]) {
    const r=await f.post('/v1/consumers',{...spec,id:randomUUID(),limits:{...spec.limits,maxConcurrentBoxes:limit}},f.admin);assert.equal(r.status,400);
  }
});

for(const ended of ['expired','failed']) test(`box count includes ${ended} workspace with held reservation`,async t=>{
  const f=await fixture(t,true),app=await f.application({maxConcurrentBoxes:1});await f.grant(app.id);
  const d=await f.domain({cpu:32,memoryMiB:65536,diskGiB:200}),runner=await f.enroll();await f.ok(f.approve(runner,d));
  const first=await submitBox(f,app),a=(await f.claim(runner)).assignment!;
  if(ended==='expired') f.clock(T0+100);
  else await f.ok(f.report(runner,a.id,1,f.receipt(a,{runtimeState:'stopped',executionStopped:true,failure:'runtime'})));
  assert.equal((await app.client().inspectLease(first.id as string)).state,ended);
  const waiting=await submitBox(f,app);assert.equal(waiting.state,'waiting');
  await rejectsWith(app.client().acquireLease(f.acquire()),429);
  assert.equal((await f.inspectDomain(d)).reservations,1);
});

test("preview dispatch binds the lease key, active operation, boot and one-use response", async t => {
  const abort = new AbortController(), requests: Promise<Response>[] = [];
  t.after(async () => {
    abort.abort();
    await Promise.allSettled(requests);
  });
  const { f, app, lease, client, runner, a, boot, credential } = await workspaceReady(t);
  const command = intent();
  command.arguments.argv = ["/sbin/canaveral-guest-agent","--preview-service","8080","node","app.js"];
  await client.createOperation(command);
  await f.ok(f.post("/v1/runners/linux-leases/operations/poll",{...boot,pollId:randomUUID()},runner.credential));
  const route = `http://127.0.0.1:${f.port()}/v1/leases/${lease.id}/previews/${command.id}/asset?q=x`;
  const get = (key: string, method = "GET") => {
    const response = fetch(route, { method, headers: { Authorization: "Bearer " + key }, signal: abort.signal });
    requests.push(response);
    // The test may fail a dispatch assertion before it reaches the fetch await.
    void response.catch(() => {});
    return response;
  };
  const tuple = {...boot,operationId:command.id};
  const prefix = "/v1/runners/linux-leases/previews/";
  const poll = () => f.post(prefix+"poll",tuple,runner.credential);
  assert.equal((await get(credential)).status,409);
  await f.ok(f.report(runner,a.id,2,f.receipt(a,{runtimeState:"running",ready:{command:true,pty:true,files:true,preview:true}})));
  assert.equal((await get(app.credential)).status,401);
  assert.equal((await f.ok(poll())).dispatch,null);
  assert.equal((await client.operation(command.id)).previewReady,true);
  const claimDispatch = async () => {
    let dispatch: Body | null;
    const until = performance.now() + 1500;
    do { dispatch = (await f.ok(poll())).dispatch as Body; } while (!dispatch && performance.now() < until);
    assert.ok(dispatch);
    return dispatch;
  };
  for (const method of ["GET","HEAD"]) {
    const waiting = get(credential,method);
    const dispatch = await claimDispatch();
    assert.equal(dispatch.operationId,command.id);
    assert.equal(dispatch.method,method);
    assert.equal(dispatch.target,"/asset?q=x");
    assert.equal((await f.ok(poll())).dispatch,null);
    const raw = "HTTP/1.0 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 2\r\nSet-Cookie: a=b\r\n\r\n"+(method==="GET" ? "ok" : "");
    const report = {...tuple,dispatchId:dispatch.id,responseBase64:Buffer.from(raw).toString("base64")};
    await f.ok(f.post(prefix+"report",report,runner.credential));
    const response = await waiting;
    assert.equal(response.status,200);
    assert.equal(response.headers.get("set-cookie"),null);
    assert.equal(await response.text(),method==="GET" ? "ok" : "");
    assert.equal((await f.post(prefix+"report",report,runner.credential)).status,409);
  }
  assert.equal((await get(credential)).status,504);
  const pending = get(credential);
  const claimed = await claimDispatch();
  await client.release({ id: randomUUID() });
  const lateReport = {
    ...tuple, dispatchId: claimed.id,
    responseBase64: Buffer.from("HTTP/1.0 200 OK\r\n\r\nreleased").toString("base64"),
  };
  assert.equal((await f.post(prefix+"report", lateReport, runner.credential)).status, 409);
  const expiredResponse = await pending;
  assert.equal(expiredResponse.status, 504);
  assert.doesNotMatch(await expiredResponse.text(), /released/);
});

// Queued dashboard previews: the real DashboardPreviews manager submits linux-lease requests to a real controller.
// No runner claims the admitted lease, so these tests end at admission; the post-admission service path is covered
// by dashboard-previews.test.ts and the native trials.
type PreviewView = { id: string; state: string; expiresAt: string; request?: { state: string; priority: number; deadline: string | null; reason: string | null; admittedAt: string | null } };
const iso = (seconds: number) => new Date(seconds * 1000).toISOString();
async function previewQueue(t: { after: (fn: () => Promise<void>) => void; mock: { method: typeof test.mock.method } }, limits: Body = {}) {
  let cleanupPreview: (() => Promise<void>) | undefined;
  const f = await fixture(t, true, async () => { await cleanupPreview?.(); });
  const app = await f.application({ maxRequestPriority: 10, ...limits }), filler = await f.application();
  await f.grant(app.id); await f.grant(filler.id);
  const domain = await f.domain(VM), runner = await f.enroll(); await f.ok(f.approve(runner, domain));
  let now = T0;
  t.mock.method(Date, "now", () => now * 1000);
  // A stable front port that follows controller restarts and can drop one reply after the controller commits it.
  let drop: RegExp | undefined, dropped = 0, cancels = 0;
  const proxy = http.createServer((req, res) => {
    if (req.method === "POST" && /^\/v1\/requests\/[^/]+\/cancel$/.test(req.url ?? "")) cancels++;
    const upstream = http.request({ host: "127.0.0.1", port: f.port(), method: req.method, path: req.url, headers: req.headers, agent: false }, reply => {
      if (drop && req.method === "POST" && drop.test(req.url ?? "")) { drop = undefined; dropped++; reply.resume(); reply.on("end", () => res.socket?.destroy()); return; }
      res.writeHead(reply.statusCode!, reply.headers); reply.pipe(res);
    });
    upstream.on("error", () => res.socket?.destroy());
    req.pipe(upstream);
  });
  await new Promise<void>(resolve => proxy.listen(0, "127.0.0.1", resolve));
  const tmp = mkdtempSync(join(tmpdir(), "queued-previews-"));
  writeFileSync(join(tmp, "key"), app.credential);
  const config = { applicationKeyFile: join(tmp, "key"), database: join(tmp, "previews.sqlite"), templateId: IMAGE.id, templateRevision: IMAGE.revision, arch: "amd64" as const, digest: DIGEST, ttlSeconds: 60, maxPreviewPriority: 10 };
  const open = () => {
    const dash = new DashboardPreviews(config, { baseUrl: `http://127.0.0.1:${(proxy.address() as AddressInfo).port}`, allowLoopbackHttp: true });
    // close() stops future ticks immediately. Existing advances still own the
    // database until their finally handlers remove the last active preview.
    const { db } = dash as unknown as { db: DatabaseSync };
    const closeDb = db.close.bind(db), drained = Promise.withResolvers<void>();
    t.mock.method(db, "close", () => { closeDb(); drained.resolve(); });
    let closing = false;
    return { dash, async close() {
      if (!closing) { closing = true; dash.close(); }
      await drained.promise;
    } };
  };
  let current: ReturnType<typeof open> | undefined;
  cleanupPreview = async () => {
    try { await current?.close(); }
    finally {
      await new Promise<void>(resolve => proxy.close(() => resolve()));
      rmSync(tmp, { recursive: true, force: true });
    }
  };
  current = open();
  const view = (id: string) => current!.dash.handle("owner", "GET", id) as PreviewView;
  return {
    f, app, filler, domain, runner,
    get dash() { return current!.dash; },
    get dropped() { return dropped; },
    get cancels() { return cancels; },
    dropNext(route: RegExp) { drop = route; },
    clock(seconds: number) { now = seconds; f.clock(seconds); },
    async reopen() { await current!.close(); current = open(); },
    view,
    submit: (extra: Body = {}, id: string = randomUUID()) => current!.dash.handle("owner", "POST", undefined, { id, mode: "static", files: [{ path: "index.html", data: "eA==" }], ...extra }) as PreviewView,
    async until(id: string, wanted: (v: PreviewView) => boolean, ms = 15000) {
      const end = performance.now() + ms;
      while (!wanted(view(id)) && performance.now() < end) await delay(100);
      assert.ok(wanted(view(id)), JSON.stringify(view(id)));
      return view(id);
    },
    leaseOf(id: string) {
      const db = new DatabaseSync(config.database, { readOnly: true });
      try { return String(db.prepare("SELECT lease FROM previews WHERE id=?").get(id)!.lease); } finally { db.close(); }
    },
    fill: async () => (await filler.client().acquireLease(f.acquire({ requiredCapabilities: ["command"] }))).lease.id,
    release: (leaseId: string) => f.ok(f.post(`/v1/leases/${leaseId}/release`, { id: randomUUID() }, filler.credential)),
  };
}

test("a dashboard preview waits while capacity is full, survives both restarts and starts its lifetime at admission without displacing running work", async t => {
  const q = await previewQueue(t), filler = await q.fill();
  const created = q.submit({ priority: 10 });
  assert.equal(created.state, "provisioning");
  assert.equal(created.expiresAt, iso(T0 + 60));
  const waiting = await q.until(created.id, v => v.request?.state === "waiting");
  assert.deepEqual({ ...waiting.request, reason: undefined }, { state: "waiting", priority: 10, deadline: iso(T0 + 60), reason: undefined, admittedAt: null });
  assert.equal(waiting.state, "provisioning");
  // Waiting at a higher priority neither releases nor shrinks the running lease.
  assert.equal((await q.filler.client().inspectLease(filler)).state, "provisioning");
  assert.deepEqual([(await q.f.inspectDomain(q.domain)).reservations, (await q.f.inspectDomain(q.domain)).reserved.cpu], [1, VM.cpu]);
  assert.equal(q.f.rows(`SELECT * FROM linux_leases WHERE id='${q.leaseOf(created.id)}'`).length, 0);
  // Park one completed controller inspection before the manager can publish it.
  // Reopening must wait for that write and the old database close.
  const manager = q.dash, { app } = manager as unknown as { app: ConsumerClient };
  const inspect = app.inspectRequest.bind(app), resume = Promise.withResolvers<void>();
  let parked = false;
  t.mock.method(app, "inspectRequest", async (...args: Parameters<typeof inspect>) => {
    const reply = await inspect(...args);
    parked = true;
    await resume.promise;
    return reply;
  });
  let reopening: Promise<void> | undefined;
  try {
    await q.until(created.id, () => parked);
    reopening = q.reopen();
    assert.equal(q.dash, manager, "the old manager still owns its pending inspection");
  } finally {
    resume.resolve();
    await reopening;
  }
  await delay(1500);
  assert.equal(q.view(created.id).state, "provisioning");
  await q.f.restart();
  await delay(1500);
  assert.equal((await q.until(created.id, v => v.request?.state === "waiting")).state, "provisioning");
  q.clock(T0 + 10);
  await q.release(filler);
  const admitted = await q.until(created.id, v => v.request?.state === "admitted");
  assert.equal(admitted.request!.admittedAt, iso(T0 + 10));
  assert.equal((await q.until(created.id, v => v.expiresAt === iso(T0 + 70))).state, "provisioning");
  assert.equal(q.f.rows(`SELECT domain FROM linux_leases WHERE id='${q.leaseOf(created.id)}'`)[0]!.domain, q.domain);
});

test("queued dashboard previews follow priority then FIFO, and applications take turns", async t => {
  const q = await previewQueue(t), filler = await q.fill();
  // A second dashboard process with its own application shares the pool.
  const other = await q.f.application(); await q.f.grant(other.id);
  // Submit one at a time so the controller's FIFO sequence is the submission order.
  const queued = async (priority: number) => { const p = q.submit({ priority }); await q.until(p.id, v => v.request?.state === "waiting"); return p; };
  const low = await queued(0), high = await queued(5), next = await queued(5);
  const otherLease = randomUUID();
  assert.equal((await q.f.post("/v1/requests", { id: otherLease, kind: "linux-lease", intent: boxIntent() }, other.credential)).status, 201);
  const order: string[] = [];
  const names = new Map([[q.leaseOf(low.id), "low"], [q.leaseOf(high.id), "high"], [q.leaseOf(next.id), "next"], [otherLease, "other"]]);
  let held = filler, holder = q.filler.credential;
  for (let i = 0; i < 4; i++) {
    await q.f.ok(q.f.post(`/v1/leases/${held}/release`, { id: randomUUID() }, holder));
    let admitted: Body[] = [];
    for (let tries = 0; tries < 50 && admitted.length !== 1; tries++) {
      admitted = q.f.rows(`SELECT id,application FROM linux_leases WHERE state='provisioning' AND id!='${held}'`);
      if (admitted.length !== 1) await delay(100);
    }
    assert.equal(admitted.length, 1);
    held = String(admitted[0]!.id); holder = admitted[0]!.application === other.id ? other.credential : q.app.credential;
    order.push(names.get(held)!);
  }
  // Neither application was admitted before, so the higher priority goes first; then the least recently
  // admitted application goes next, so the applications alternate.
  assert.deepEqual(order, ["high", "other", "next", "low"]);
});

test("a waiting dashboard preview can be cancelled, expires at its deadline and replays only its exact specification", async t => {
  const q = await previewQueue(t); await q.fill();
  const body = { priority: 1, deadline: iso(T0 + 20) }, id = randomUUID();
  const created = q.submit(body, id);
  assert.deepEqual(q.submit(body, id), created);
  assert.throws(() => q.submit({ ...body, priority: 2 }, id), /another specification/);
  assert.throws(() => q.submit({ deadline: iso(T0 - 1) }), /waiting deadline/);
  assert.equal(created.expiresAt, iso(T0 + 20));
  const cancelled = q.submit();
  await q.until(cancelled.id, v => v.request?.state === "waiting");
  q.dash.handle("owner", "DELETE", cancelled.id);
  const stopped = await q.until(cancelled.id, v => v.state === "stopped");
  assert.deepEqual([stopped.request!.state, stopped.request!.reason], ["cancelled", "consumer_cancelled"]);
  await q.until(id, v => v.request?.state === "waiting");
  q.clock(T0 + 20);
  const expired = await q.until(id, v => v.state === "failed");
  assert.deepEqual([expired.request!.state, expired.request!.reason], ["expired", "deadline"]);
  assert.equal(q.f.rows("SELECT * FROM linux_leases WHERE state='provisioning'").length, 1);
});

test("a lost submission reply is resolved by replaying the same request, never by failing or duplicating it", async t => {
  const q = await previewQueue(t); await q.fill();
  q.dropNext(/^\/v1\/requests$/);
  const created = q.submit();
  const waiting = await q.until(created.id, v => v.request?.state === "waiting");
  assert.equal(q.dropped, 1);
  assert.equal(waiting.state, "provisioning");
  const requests = await q.app.client().listRequests();
  assert.deepEqual(requests.requests.map(r => r.id), [q.leaseOf(created.id)]);
});

test("revoking the dashboard application cancels a waiting preview, which then ends without a lease", async t => {
  const q = await previewQueue(t); await q.fill();
  const created = q.submit();
  await q.until(created.id, v => v.request?.state === "waiting");
  await q.f.ok(q.f.post(`/v1/consumers/${q.app.id}/revoke`, {}, q.f.admin));
  await q.until(created.id, v => v.state === "failed");
  assert.deepEqual(q.f.rows(`SELECT state,reason FROM requests WHERE id='${q.leaseOf(created.id)}'`), [{ state: "cancelled", reason: "application_revoked" }]);
  assert.equal(q.f.rows(`SELECT * FROM linux_leases WHERE id='${q.leaseOf(created.id)}'`).length, 0);
});

test("a preview whose submission the controller refuses fails at once instead of stopping until its deadline", async t => {
  // The dashboard allows priority 5 but the application's maximum is 0, so the controller refuses the request (400).
  const q = await previewQueue(t, { maxRequestPriority: 0 });
  const created = q.submit({ priority: 5 });
  const failed = await q.until(created.id, v => v.state === "failed", 5000);
  assert.equal(failed.request, undefined);
  assert.deepEqual((await q.app.client().listRequests()).requests, []);
  await delay(1500);
  assert.equal(q.cancels, 1);
});

test("unified workspace command, PTY and transfer routes preserve each identity ledger", async t => {
  const { f, app, lease, credential, runner, poll, report } = await workspaceReady(t);
  const old = `/v1/leases/${lease.id}`, target = `/v1/targets/lease:${lease.id}:primary`;
  const compare = (a: Reply, b: Reply, status: number) => {
    assert.equal(a.status, status, JSON.stringify(a.body));
    assert.equal(b.status, status, JSON.stringify(b.body));
    const { requestId: _old, ...original } = a.body, { requestId: _unified, ...unified } = b.body;
    assert.deepEqual(unified, original);
  };
  const id = randomUUID(), argv = ["pwd"], command = { id, argv };
  const legacyCommand = { id, member: "primary", action: "shell", arguments: { argv } };
  const transfer = { id: randomUUID(), direction: "download", path: "file" };
  const session = { id: randomUUID() };
  const oversized = { ...transfer, path: "x".repeat(160 * 1024) };
  compare(await f.post(old + "/transfers", { ...oversized, member: "primary" }, credential),
    await f.post(target + "/files/transfers", oversized, credential), 413);
  const unexpected = { extra: "x".repeat(160 * 1024) };
  const oldStream = await f.post(old + "/sessions", { ...session, member: "primary", capability: "download", ...unexpected }, credential);
  const newStream = await f.post(target + "/files/transfers", { ...session, mode: "stream", direction: "download", ...unexpected }, credential);
  assert.deepEqual([oldStream.status, oldStream.body.code], [400, "invalid_request"]);
  compare(oldStream, newStream, 400);
  const routes = [
    { before: "operations", after: "commands/run", oldBody: legacyCommand, newBody: command, appStatus: 401 },
    { before: "transfers", after: "files/transfers", oldBody: { ...transfer, member: "primary" }, newBody: transfer, appStatus: 403 },
    { before: "sessions", after: "terminal/sessions", oldBody: { ...session, member: "primary", capability: "pty" }, newBody: session, appStatus: 403 },
  ];
  for (const { before, after, oldBody, newBody, appStatus } of routes) {
    for (const [token, expected] of [[app.credential, appStatus], [key(), 401], [runner.credential, before === "transfers" ? 403 : 401]] as const) {
      compare(await f.post(`${old}/${before}`, oldBody, token), await f.post(`${target}/${after}`, newBody, token), expected);
    }
    const absent = randomUUID();
    compare(await f.post(`${old.replace(lease.id, absent)}/${before}`, oldBody, credential),
      await f.post(`${target.replace(lease.id, absent)}/${after}`, newBody, credential), before === "transfers" ? 404 : 401);
    const created = await f.post(`${target}/${after}`, newBody, credential);
    if (before === "sessions") {
      // Workspace reports currently exceed the legacy PTY readiness tuple length.
      compare(await f.post(`${old}/${before}`, oldBody, credential), created, 409);
      assert.equal(created.body.code, "member_not_ready");
    } else {
      assert.equal(created.status, 201, JSON.stringify(created.body));
      compare(await f.post(`${old}/${before}`, oldBody, credential), await f.post(`${target}/${after}`, newBody, credential), 200);
    }
  }
  compare(await f.get(`${old}/operations/${id}`, credential), await f.get(`${target}/operations/${id}`, credential), 200);
  const conflict = await f.post(`${target}/commands/run`, { id, argv: ["id"] }, credential);
  assert.deepEqual([conflict.status, conflict.body.code], [409, "conflict"]);
  const transferConflict = await f.post(`${target}/files/transfers`, { ...transfer, path: "other" }, credential);
  assert.deepEqual([transferConflict.status, transferConflict.body.code], [409, "idempotency_conflict"]);
  const step = { step: 1, request: { action: "beginDownload", path: "file" } };
  const before = `${old}/transfers/${transfer.id}/steps`, after = `${target}/files/transfers/${transfer.id}/steps`;
  assert.equal((await f.post(after, step, credential)).status, 202);
  compare(await f.post(before, step, credential), await f.post(after, step, credential), 202);
  await f.ok(poll());
  await f.ok(report(transfer.id, 1, { state: "reading", offset: 0, bytes: 1 }));
  compare(await f.post(before, step, credential), await f.post(after, step, credential), 200);
  compare(await f.get(before + "/1", credential), await f.get(after + "/1", credential), 200);
  const wrongMember = target.replace(":primary", ":other");
  assert.equal((await f.get(`${wrongMember}/files/transfers/${transfer.id}`, credential)).status, 404);

  const descriptor = await f.get(target + "/capabilities", app.credential);
  assert.equal(descriptor.status, 200, JSON.stringify(descriptor.body));
  assert.deepEqual(Object.keys(descriptor.body.capabilities as Body).sort(), ["commands", "files", "terminal"]);
  assert.equal(((descriptor.body.capabilities as Body).terminal as Body).ready, false);
  const display = { id: randomUUID() };
  assert.equal((await f.post(target + "/display/screenshot", display, credential)).body.code, "capability_unsupported");
  const owningApplication = await f.post(target + "/display/screenshot", display, app.credential);
  assert.deepEqual([owningApplication.status, owningApplication.body.code], [403, "lease_credential_required"]);

  const legacy = await ready(t);
  const legacySession = `/v1/leases/${legacy.lease.id}/sessions`;
  const unifiedSession = `/v1/targets/lease:${legacy.lease.id}:primary/terminal/sessions`;
  assert.equal((await legacy.f.post(unifiedSession, session, legacy.credential)).status, 201);
  compare(await legacy.f.post(legacySession, { ...session, member: "primary", capability: "pty" }, legacy.credential),
    await legacy.f.post(unifiedSession, session, legacy.credential), 200);
  assert.equal((await legacy.f.get(unifiedSession.replace(":primary", ":other") + "/" + session.id, legacy.credential)).status, 404);
});
