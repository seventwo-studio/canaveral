import { randomBytes, randomUUID } from "node:crypto";
import { once } from "node:events";
import { SocketPeer } from "../../src/protocol/session-socket.ts";
import { SESSION_PROTOCOL } from "../../src/protocol/session-protocol.ts";
import { normalizeTemplate } from "../../src/protocol/templates.ts";
import assert from "node:assert/strict";
import { existsSync, mkdtempSync, readFileSync, realpathSync, rmSync, statSync, symlinkSync } from "node:fs";
import { request, type IncomingHttpHeaders } from "node:http";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { test, type TestContext } from "node:test";
import { checkHost, HostRunner, type HostConfig } from "../../src/host.ts";
import { localApiConfig } from "../../src/host/local-api/config.ts";
import { LocalCredentials } from "../../src/host/local-api/credentials.ts";
import { listenLocalApi } from "../../src/host/local-api/server.ts";
import { main } from "../../src/cli.ts";

function fixture(t: TestContext) {
  const stateDir = mkdtempSync(join(realpathSync(process.platform === "win32" ? tmpdir() : "/tmp"), "canaveral-local-"));
  const credentials = new LocalCredentials(stateDir);
  const authorization = (scopes: string[]) => {
    const path = join(stateDir, scopes.join("-").replaceAll(":", "-") + ".token");
    credentials.create("fixture", "fixture", scopes, path);
    return "Bearer " + readFileSync(path, "utf8").trim();
  };
  const config: HostConfig = { stateDir, url: "http://localhost", provider: "libvirt", name: "fixture",
    capacity: { cpu: 4, memoryMiB: 4096, diskGiB: 32 }, templates: [], storage: join(stateDir, "disks") };
  return { stateDir, config, credentials, authorization, dispose: () => rmSync(stateDir, { recursive: true, force: true }) };
}

async function get(socketPath: string, path: string, headers: IncomingHttpHeaders = {}, value?: unknown): Promise<{ status: number; body: any; headers: IncomingHttpHeaders }> {
  return new Promise((resolve, reject) => {
    const data = value === undefined ? undefined : JSON.stringify(value);
    const req = request({ socketPath, path, method: data ? "POST" : "GET",
      headers: { host: "localhost", ...headers, ...(data ? { "content-length": Buffer.byteLength(data), "content-type": "application/json" } : {}) } }, res => {
      let data = "";
      res.setEncoding("utf8").on("data", chunk => { data += chunk; }).on("end", () => {
        try { resolve({ status: res.statusCode!, headers: res.headers, body: JSON.parse(data) }); }
        catch (error) { reject(error); }
      });
    });
    req.once("error", reject).end(data);
  });
}

test("standalone startup skips enrollment and serves owner-only host reads", { skip: !process.getuid }, async t => {
  const f = fixture(t);
  const authorization = f.authorization(["host:read"]);
  const write = f.authorization(["host:write"]);
  const socket = join(f.stateDir, "local-api/api.sock");
  let checks = 0, contacts = 0;
  const runner = new HostRunner({ ...f.config, standalone: true }, {
    providerFactory: () => ({ kind: "libvirt", check: async () => { checks++; }, reconcile: async () => ({}) }),
    transport: { request: async () => { contacts++; throw new Error("Unexpected controller contact"); } },
  });
  t.after(async () => { await runner.close(); f.dispose(); });
  await runner.start();
  assert.equal(contacts, 0);
  assert.equal(statSync(socket).mode & 0o777, 0o600);
  assert.equal(statSync(join(f.stateDir, "local-api")).mode & 0o777, 0o700);
  const host = await get(socket, "/v1/host", { authorization });
  assert.equal(host.status, 200);
  assert.equal(host.body.mode, "standalone");
  assert.equal(host.headers["cache-control"], "no-store");
  assert.deepEqual(host.body.modules.map((m: { name: string }) => m.name), ["libvirt"]);
  assert.equal((await get(socket, "/v1/host/inventory", { authorization })).body.machine.scope, "host");
  assert.equal((await get(socket, "/v1/host/modules", { authorization })).body[0].state, "ready");
  assert.equal(checks, 1, "inventory and module reads must not run a second module check");
  await runner.checkEnvironment();
  assert.equal(checks, 2, "one provider check per check cycle");
  assert.equal((await get(socket, "/v1/host", { authorization: write })).status, 403);
  assert.equal((await get(socket, "/v1/host", { authorization: "Bearer " + "x".repeat(43) })).status, 401);
  assert.equal((await get(socket, "/v1/host", { authorization, origin: "http://localhost" })).status, 403);
  assert.equal((await get(socket, "/v1/host?token=invalid", { authorization })).status, 400);
  assert.equal((await get(socket, "/v1/leases", { authorization })).status, 404);
  f.credentials.revoke(f.credentials.authenticate(authorization).id);
  assert.equal((await get(socket, "/v1/host", { authorization })).status, 401);
});

test("enrolled default still requires enrollment and creates no local API files", { skip: !process.getuid }, async t => {
  const f = fixture(t);
  const runner = new HostRunner(f.config, {
    transport: { request: async () => { throw new Error("no enrollment"); } },
    providerFactory: () => ({ kind: "libvirt", check: async () => {}, reconcile: async () => ({}) }),
  });
  t.after(async () => { await runner.close(); f.dispose(); });
  await assert.rejects(runner.start(), /needs an enrollment credential/);
  assert.throws(() => statSync(join(f.stateDir, "local-api")), { code: "ENOENT" });
});

test("listener configuration rejects unsafe paths, wildcard TCP and implicit Windows sockets", { skip: !process.getuid }, async t => {
  const f = fixture(t);
  t.after(f.dispose);
  const { stateDir } = f;
  assert.throws(() => localApiConfig(stateDir, { listen: { host: "0.0.0.0", port: 8877 } }));
  assert.throws(() => localApiConfig(stateDir, undefined, "win32"));
  assert.deepEqual(localApiConfig(stateDir, { listen: { host: "::1", port: 8877 } }, "win32").listen, { host: "::1", port: 8877 });
  assert.throws(() => localApiConfig(stateDir, { listen: { socket: "x".repeat(108) } }));
  const config = localApiConfig(stateDir, { listen: { socket: "api.sock" } });
  symlinkSync("/does-not-exist", join(stateDir, "api.sock"));
  await assert.rejects(listenLocalApi(stateDir, config, { host: async () => ({}), inventory: async () => ({}), modules: async () => [] }), /symbolic links/);
});

test("daemon refuses standalone enrollment flags before reading credentials", async t => {
  const f = fixture(t);
  t.after(f.dispose);
  const error: string[] = [];
  const args = ["--standalone", "--state", f.stateDir];
  for (const extra of [["--setup-file", "/missing"], ["--config", "/missing", "--url", "http://localhost"],
    ["--config", "/missing", "--enrollment-token-file", "/missing"]]) {
    assert.equal(await main([...args, ...extra], { stdout: () => {}, stderr: line => error.push(line) }, "canaverald"), 1);
  }
  assert.equal(error.length, 3);
});

test("local WebSocket revocation closes an idle stream while its adapter is awaiting work", { skip: !process.getuid }, async t => {
  const f = fixture(t);
  const authorization = f.authorization(["host:read", "host:write", "host:access"]);
  const socketPath = join(f.stateDir, "local-api/api.sock"), id = randomUUID();
  const image = { id: "fixture", revision: "1", os: "linux", arch: "amd64", mode: "headless",
    minimum: { cpu: 1, memoryMiB: 1024, diskGiB: 8 }, image: "/fixture/base.img" };
  let adapterEntered!: () => void, endAdapter!: () => void, adapterSignal: AbortSignal | undefined;
  const entered = new Promise<void>(resolve => { adapterEntered = resolve; });
  const blocked = new Promise<void>(resolve => { endAdapter = resolve; });
  const runner = new HostRunner({ ...f.config, standalone: true, templates: [image] }, {
    providerFactory: () => ({ kind: "libvirt", check: async () => {}, reconcile: async m => ({ state: m.desired }) }),
    localCapabilityAdapters: () => ({ terminal: {
      descriptor: () => ({ version: 1, ready: true, operations: ["open"], limits: {} }),
      async open(context) { adapterSignal = context.signal; adapterEntered(); await blocked; },
    } }),
  });
  t.after(async () => { endAdapter(); await runner.close(); f.dispose(); });
  await runner.start();
  const intent = { id, name: "fixture", templateId: "fixture" }, headers = { authorization };
  const creation = await get(socketPath, "/v1/machines", headers, intent);
  assert.equal(creation.status, 201);
  assert.equal(creation.body.observed, "running");
  assert.equal((await get(socketPath, "/v1/machines", headers, intent)).status, 200);
  assert.equal((await get(socketPath, "/v1/machines", headers, { ...intent, name: "changed" })).status, 409);
  const path = `/v1/targets/machine:${id}/terminal/sessions`;
  const created = await get(socketPath, path, headers, { id: randomUUID() });
  assert.equal(created.status, 201);
  const attach = request({ socketPath, path: `${path}/${created.body.id}/${created.body.generation}`, headers: {
    host: "localhost", authorization, connection: "Upgrade", upgrade: "websocket",
    "sec-websocket-key": randomBytes(16).toString("base64"), "sec-websocket-version": "13", "sec-websocket-protocol": SESSION_PROTOCOL,
  } });
  const timeout = AbortSignal.timeout(2000);
  const upgraded = once(attach, "upgrade", { signal: timeout });
  attach.on("response", res => attach.destroy(new Error("Upgrade refused: " + res.statusCode)));
  attach.end();
  const [response, socket, head] = await upgraded;
  assert.equal(response.statusCode, 101);
  const peer = new SocketPeer(socket, false);
  if (head.length) socket.unshift(head);
  const ready = await peer.message();
  assert.equal(Buffer.from(ready!.data).toString(), '{"type":"ready"}');
  await entered;
  const closed = once(socket, "close", { signal: timeout });
  const before = performance.now();
  f.credentials.revoke(f.credentials.authenticate(authorization).id);
  await closed;
  assert.ok(performance.now() - before <= 250, "the monitor must run even while the adapter is blocked");
  assert.ok(adapterSignal?.aborted);
  endAdapter();
});

test("enrolled host advertises local capacity and refuses colliding or excessive assignments", { skip: !process.getuid }, async t => {
  const f = fixture(t), credential = f.authorization(["host:write"]);
  const socket = join(f.stateDir, "local-api/api.sock"), id = randomUUID(), large = randomUUID();
  const image = { id: "fixture", revision: "1", os: "linux", arch: "amd64", mode: "headless",
    minimum: { cpu: 1, memoryMiB: 1024, diskGiB: 8 }, image: "/fixture/base.img" };
  const effects: unknown[] = [];
  let assignments: Record<string, unknown>[] = [], last: Record<string, unknown> | undefined;
  const runner = new HostRunner({ ...f.config, localApi: {}, templates: [image], enrollmentToken: "a".repeat(43) }, {
    providerFactory: () => ({ kind: "libvirt", check: async () => {}, reconcile: async m => {
      effects.push(m.id); return { state: m.desired };
    } }),
    transport: { request: async (_method, path, body) => {
      if (path.endsWith("/heartbeat")) { last = body; return { machines: assignments }; }
      return {};
    } },
  });
  t.after(async () => { await runner.close(); f.dispose(); });
  await runner.start();
  await runner.poll();
  const intent = { id, name: "fixture", templateId: "fixture", resources: f.config.capacity };
  assert.equal((await get(socket, "/v1/machines", { authorization: credential }, intent)).status, 201);
  assignments = [id, large].map(id => ({ id, template: normalizeTemplate(image), templateId: image.id, desired: "running",
    resources: image.minimum }));
  await runner.poll();
  assert.deepEqual(last?.localReservation, f.config.capacity);
  assert.deepEqual(runner.assignments, []);
  await runner.poll();
  const statuses = last?.reports as Record<string, { state: string }>;
  assert.equal(statuses[id]?.state, "error");
  assert.equal(statuses[large]?.state, "error");
  assert.deepEqual(effects, [id]);
});

test("disabling the listener preserves machines and their retained heartbeat reservation", { skip: !process.getuid }, async t => {
  const f = fixture(t), credential = f.authorization(["host:write"]);
  t.after(f.dispose);
  const id = randomUUID(), socket = join(f.stateDir, "local-api/api.sock");
  const minimum = { cpu: 1, memoryMiB: 1024, diskGiB: 8 };
  const config = { ...f.config, templates: [{ id: "fixture", revision: "1", os: "linux", arch: "amd64", mode: "headless", minimum, image: "/fixture/base.img" }] };
  const providerFactory = () => ({ kind: "libvirt", check: async () => {}, reconcile: async (m: Record<string, unknown>) => ({ state: m.desired }) });
  const first = new HostRunner({ ...config, standalone: true }, { providerFactory });
  try {
    await first.start();
    assert.equal((await get(socket, "/v1/machines", { authorization: credential }, { id, name: "fixture", templateId: "fixture" })).status, 201);
  } finally { await first.close(); }
  assert.equal(existsSync(socket), false);
  assert.deepEqual((await checkHost(config, { providerFactory })).localApi, { enabled: false, retainedMachines: 1 });
  let reservation: unknown;
  const enrolled = new HostRunner({ ...config, enrollmentToken: "a".repeat(43) }, { providerFactory, transport: {
    async request(_method, path, body) {
      if (path.endsWith("heartbeat")) reservation = body.localReservation;
      return { machines: [] };
    },
  } });
  try {
    await enrolled.start();
    await enrolled.poll();
    assert.equal(existsSync(socket), false);
    assert.deepEqual(reservation, minimum);
  } finally { await enrolled.close(); }
});
