import { randomBytes, randomUUID } from "node:crypto";
import { once } from "node:events";
import { SocketPeer } from "../../src/protocol/session-socket.ts";
import { SESSION_PROTOCOL } from "../../src/protocol/session-protocol.ts";
import { normalizeTemplate } from "../../src/protocol/templates.ts";
import assert from "node:assert/strict";
import { chmodSync, existsSync, mkdirSync, mkdtempSync, readFileSync, realpathSync, rmSync, rmdirSync, statSync, symlinkSync, writeFileSync } from "node:fs";
import { request, type IncomingHttpHeaders } from "node:http";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { test, type TestContext } from "node:test";
import { checkHost, HostRunner, type HostConfig } from "../../src/host.ts";
import { localApiConfig, rememberSocket, removeRememberedSocket, stageSocket } from "../../src/host/local-api/config.ts";
import { LocalCredentials } from "../../src/host/local-api/credentials.ts";
import { listenLocalApi } from "../../src/host/local-api/server.ts";
import { main, type CliRuntime } from "../../src/cli.ts";
import { AppleProvider } from "../../src/providers/apple.ts";
import { LibvirtProvider } from "../../src/providers/libvirt.ts";
import { readRecord } from "../../src/runtime-process.ts";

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

test("standalone Apple checks and machine operations require the storage helper", { skip: !process.getuid }, async t => {
  const f = fixture(t);
  t.after(f.dispose);
  const nativeHelper = join(f.stateDir, "apple-native-helper"), base = join(f.stateDir, "base.raw");
  writeFileSync(base, "fixture");
  const image = { id: "fixture", revision: "1", os: "linux", arch: "arm64", mode: "headless", image: base,
    minimum: { cpu: 1, memoryMiB: 1024, diskGiB: 8 } };
  const enrolled = { ...f.config, provider: "apple", templates: [image], arch: "arm64", platform: "darwin",
    runner: join(f.stateDir, "runner"), nativeHelper };
  const config = { ...enrolled, standalone: true as const };
  const configFile = join(f.stateDir, "host.json");
  writeFileSync(configFile, JSON.stringify(enrolled), { mode: 0o600 });
  let starts = 0;
  const dependencies = {
    providerFactory: (options: Record<string, unknown>, state: string) => {
      const apple = new AppleProvider({ ...options, command: async () => "" }, state);
      apple.reconcile = async () => { starts++; return { state: "running" }; };
      return apple;
    },
  };
  const check = async () => {
    const output: string[] = [], errors: string[] = [];
    const exit = await main(["--standalone", "--state", f.stateDir, "--config", configFile, "--check"], {
      stdout: line => output.push(line),
      stderr: line => errors.push(line),
      runtime: { checkHost: options => {
        assert.equal(options.standalone, true);
        return checkHost(config, dependencies);
      } } as CliRuntime,
    }, "canaverald");
    assert.deepEqual(errors, []);
    const report = JSON.parse(output.join(""));
    return { exit, helper: report.checks.find((entry: { id: string }) => entry.id === "apple-native-helper")?.status };
  };
  assert.deepEqual(await check(), { exit: 1, helper: "failed" });
  const enrolledCheck = await checkHost(enrolled, dependencies);
  assert.equal(enrolledCheck.status, "passed");
  assert.deepEqual((enrolledCheck.checks as { id: string }[]).map(entry => entry.id), ["apple"]);
  writeFileSync(nativeHelper, "fixture", { mode: 0o600 });
  assert.deepEqual(await check(), { exit: 1, helper: "failed" });
  chmodSync(nativeHelper, 0o700);
  assert.deepEqual(await check(), { exit: 0, helper: "passed" });

  const headers = { authorization: f.authorization(["host:read", "host:write"]) };
  const socket = join(f.stateDir, "local-api/api.sock"), id = randomUUID();
  const create = (machineId: string) => get(socket, "/v1/machines", headers, { id: machineId, name: "fixture", templateId: image.id });
  const target = `/v1/targets/machine:${id}`;
  const host = new HostRunner(config, dependencies);
  try {
    await host.start();
    assert.equal((await create(id)).status, 201);
    assert.ok((await get(socket, target + "/capabilities", headers)).body.capabilities.lifecycle.operations.includes("delete"));
    rmSync(nativeHelper);
    const denied = await create(randomUUID());
    assert.equal(denied.status, 409);
    assert.equal(denied.body.code, "capability_unsupported");
    const descriptor = (await get(socket, target + "/capabilities", headers)).body;
    assert.deepEqual(descriptor.capabilities.lifecycle.operations, ["start", "stop"]);
    const deletion = await get(socket, target + "/lifecycle/delete", headers, {});
    assert.equal(deletion.status, 409);
    assert.equal(deletion.body.code, "capability_unsupported");
    assert.equal(starts, 1);
  } finally { await host.close(); }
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
      async open(context, _request, channel) {
        adapterSignal = context.signal;
        assert.equal(await channel.receive(0.02), null);
        adapterEntered();
        await blocked;
      },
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
  const nativeId = String(effects[0]);
  assert.notEqual(nativeId, id);
  assignments = [nativeId, large].map(id => ({ id, template: normalizeTemplate(image), templateId: image.id, desired: "running",
    resources: image.minimum }));
  await runner.poll();
  assert.deepEqual(last?.localReservation, f.config.capacity);
  assert.deepEqual(runner.assignments, []);
  await runner.poll();
  const statuses = last?.reports as Record<string, { state: string }>;
  assert.equal(statuses[nativeId]?.state, "error");
  assert.equal(statuses[large]?.state, "error");
  assert.deepEqual(effects, [nativeId]);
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

test("socket publication rejects a writable ancestor and accepts an owned child of a sticky directory", { skip: !process.getuid }, async t => {
  const f = fixture(t);
  t.after(f.dispose);
  const ancestor = join(f.stateDir, "shared"), parent = join(ancestor, "owned"), socket = join(parent, "api.sock");
  mkdirSync(ancestor, { mode: 0o700 });
  chmodSync(ancestor, 0o777);
  const config = localApiConfig(f.stateDir, { listen: { socket } });
  const api = { host: async () => ({}), inventory: async () => ({}), modules: async () => [] };
  await assert.rejects(listenLocalApi(f.stateDir, config, api), /untrusted directory ancestor/);
  assert.equal(existsSync(parent), false);
  chmodSync(ancestor, 0o1777);
  const listener = await listenLocalApi(f.stateDir, config, api);
  try { assert.equal(statSync(socket).mode & 0o777, 0o600); }
  finally { await listener.close(); }
});

test("staged socket survives a pre-publication process exit and disabled startup tolerates a replacement", { skip: !process.getuid }, async t => {
  const f = fixture(t);
  t.after(f.dispose);
  const socket = join(f.stateDir, "local-api/api.sock"), staged = stageSocket(f.stateDir, socket);
  const { spawn } = await import("node:child_process");
  const child = spawn(process.execPath, ["--input-type=module", "-e",
    'import {createServer} from "node:net"; createServer().listen(process.argv[1], () => process.stdout.write("ready"));', staged], { stdio: ["ignore", "pipe", "ignore"] });
  try {
    await once(child.stdout, "data", { signal: AbortSignal.timeout(3000) });
  } finally {
    if (child.exitCode === null && child.signalCode === null) {
      const exited = once(child, "exit");
      child.kill("SIGKILL");
      await exited;
    }
  }
  assert.equal(existsSync(staged), true);
  removeRememberedSocket(f.stateDir);
  assert.equal(existsSync(staged), false);

  const marker = join(f.stateDir, "local-api/socket-owner.json");
  writeFileSync(socket, "foreign entry", { mode: 0o600 });
  writeFileSync(marker, JSON.stringify({ path: socket, device: "0", inode: "0" }), { mode: 0o600 });
  const messages: string[] = [];
  const runner = new HostRunner({ ...f.config, enrollmentToken: "a".repeat(43) }, {
    providerFactory: () => ({ kind: "libvirt", check: async () => {}, reconcile: async () => ({}) }),
    transport: { request: async () => ({ machines: [] }) },
    log: message => messages.push(message),
  });
  try {
    await runner.start();
    assert.equal(readFileSync(socket, "utf8"), "foreign entry");
    assert.ok(messages.some(message => message.includes("socket could not be removed")));
  } finally { await runner.close(); }
});

test("HTTP revocation aborts each blocked command, file step, and artifact adapter", { skip: !process.getuid }, async t => {
  const { LocalAdmission } = await import("../../src/host/local-api/admission.ts");
  const { LocalMachines } = await import("../../src/host/local-api/machines.ts");
  const { setTimeout: delay } = await import("node:timers/promises");
  for (const kind of ["command", "step", "artifact"]) await t.test(kind, async t => {
    const f = fixture(t), token = f.authorization(["host:access"]), socket = join(f.stateDir, "local-api/api.sock");
    const id = randomUUID(), target = "machine:" + id, path = "/v1/targets/" + target;
    const ledger = new LocalAdmission(f.stateDir, { cpu: 4, memoryMiB: 4096, diskGiB: 32 });
    const template = { os: "ios", mode: "device", arch: "arm64", revision: "1" };
    const entry = ledger.create(id, "fixture", {}, () => ({ id, template, desired: "running", resources: { cpu: 1, memoryMiB: 1024, diskGiB: 8 } }), () => {}).entry;
    ledger.update({ ...entry, observed: "running" });
    let entered!: () => void, aborted = false;
    const started = new Promise<void>(resolve => { entered = resolve; });
    const block = async (signal: AbortSignal): Promise<never> => {
      entered();
      try { await delay(3000, undefined, { signal }); }
      catch (error) { aborted = signal.aborted; throw error; }
      throw new Error("Request revocation missed the adapter");
    };
    const machines = new LocalMachines(ledger, {
      prepare: () => ({}), lifecycle: async () => "running", gate() {},
      runtime: row => ({
        context: { image: template, machine: row.machine, folder: f.stateDir }, canDelete: false,
        adapters: {
          commands: { descriptor: () => ({ version: 1, ready: true, operations: ["run"], limits: {} }), run: ctx => block(ctx.signal) },
          files: { descriptor: () => ({ version: 1, ready: true, operations: ["transfer"], paths: "workspace", limits: { transferModes: ["steps"] } }),
            async uploadSteps(ctx) { return { begin: () => block(ctx.signal), async write() { return 0; },
              async finish() { return { durable: true }; }, async abort() { return "removed"; } }; } },
          apps: { descriptor: () => ({ version: 1, ready: true, operations: ["upload"], limits: {} }), upload: ctx => block(ctx.signal) },
        },
      }),
    });
    const listener = await listenLocalApi(f.stateDir, localApiConfig(f.stateDir, undefined), {
      host: async () => ({}), modules: async () => [], inventory: async () => ({}), route: machines.route.bind(machines),
    });
    t.after(async () => { await listener.close(); await machines.close(); ledger.close(); f.dispose(); });
    const post = (url: string, value: unknown) => get(socket, path + url, { authorization: token }, value);
    const requestId = randomUUID(), sha256 = "a".repeat(64);
    let response: ReturnType<typeof post>;
    if (kind === "command") response = post("/commands/run", { id: requestId, argv: ["fixture"] });
    else if (kind === "artifact") response = post("/apps/artifacts", { id: requestId, bytes: 1, sha256, format: "ios-app-tar" });
    else {
      const transfer = { path: "fixture", bytes: 1, sha256, replace: false };
      assert.equal((await post("/files/transfers", { id: requestId, direction: "upload", ...transfer })).status, 201);
      response = post("/files/transfers/" + requestId + "/steps", { step: 1, request: { action: "beginUpload", ...transfer } });
    }
    await started;
    const start = performance.now();
    f.credentials.revoke(f.credentials.authenticate(token).id);
    assert.equal((await response).status, 401);
    assert.ok(aborted);
    assert.ok(performance.now() - start <= 250);
  });
});

test("graceful restart drains a blocked native observation before closing its state", { skip: !process.getuid }, async t => {
  const { LocalAdmission } = await import("../../src/host/local-api/admission.ts");
  const f = fixture(t);
  t.after(f.dispose);
  const authorization = f.authorization(["host:read"]), socket = join(f.stateDir, "local-api/api.sock"), id = randomUUID();
  const minimum = { cpu: 1, memoryMiB: 1024, diskGiB: 8 };
  const image = { id: "fixture", revision: "1", os: "linux", arch: "amd64", mode: "headless", minimum, image: "/fixture/base.img" };
  const config = { ...f.config, standalone: true as const, templates: [image] };
  const db = new LocalAdmission(f.stateDir, { cpu: 4, memoryMiB: 4096, diskGiB: 32 });
  const entry = db.create(id, "fixture", {}, () => ({ id, template: normalizeTemplate(image), templateId: image.id,
    desired: "running", resources: minimum }), () => {}).entry;
  db.update({ ...entry, observed: "running" });
  db.close();
  let unblock!: () => void, entered!: () => void, stillAuthorized: (() => boolean) | undefined;
  const blocked = new Promise<void>(resolve => { unblock = resolve; });
  const observed = new Promise<void>(resolve => { entered = resolve; });
  const providerFactory = () => ({ kind: "libvirt", async check() {}, async reconcile() { throw new Error("Observation cannot start a VM"); },
    async observeLocal(_machine: unknown, _image: unknown, _folder: string, authorized: () => boolean) {
      stillAuthorized = authorized; entered(); await blocked; return "stopped" as const;
    },
  });
  const first = new HostRunner(config, { providerFactory });
  try {
    await first.start();
    await observed;
    const closed = first.close();
    assert.equal(stillAuthorized?.(), false);
    unblock();
    await closed;
  } finally { unblock(); await first.close(); }
  const second = new HostRunner(config, { providerFactory: () => ({
    kind: "libvirt", async check() {}, async reconcile() { throw new Error("Unexpected native dispatch"); },
  }) });
  try {
    await second.start();
    const response = await get(socket, "/v1/machines/" + id, { authorization });
    assert.equal(response.body.observed, "running");
    assert.equal(response.body.recoveryRequired, undefined);
  } finally { await second.close(); }
});

test("in-flight controller inference blocks native local allocation", { skip: !process.getuid }, async t => {
  const f = fixture(t);
  const authorization = f.authorization(["host:write"]), socket = join(f.stateDir, "local-api/api.sock");
  const image = { id: "fixture", revision: "1", os: "linux", arch: "amd64", mode: "headless",
    minimum: { cpu: 1, memoryMiB: 1024, diskGiB: 8 }, image: "/fixture/base.img" };
  let release!: () => void, entered!: () => void, starts = 0;
  const blocked = new Promise<void>(resolve => { release = resolve; });
  const dispatched = new Promise<void>(resolve => { entered = resolve; });
  const inferenceJob = { id: randomUUID() };
  const runner = new HostRunner({ ...f.config, localApi: {}, enrollmentToken: "a".repeat(43), templates: [image] }, {
    providerFactory: () => ({ kind: "libvirt", async check() {}, async reconcile() { starts++; return { state: "running" }; } }),
    transport: { request: async () => ({ machines: [], inferenceJobs: [inferenceJob] }) },
    inference: { async execute() { entered(); await blocked; return { state: "succeeded" }; } },
  });
  t.after(async () => { release(); await runner.close(); f.dispose(); });
  await runner.start();
  await dispatched;
  const result = await get(socket, "/v1/machines", { authorization }, { id: randomUUID(), name: "fixture", templateId: "fixture" });
  assert.equal(result.status, 409);
  assert.match(result.body.message, /Controller work holds/);
  assert.equal(starts, 0);
});

test("an interrupted image upload releases capacity after its scratch is removed", { skip: !process.getuid }, async t => {
  const { readdirSync } = await import("node:fs");
  const { LocalAdmission } = await import("../../src/host/local-api/admission.ts");
  const f = fixture(t), credential = f.authorization(["host:write"]);
  const image = { id: "fixture", revision: "1", os: "linux", arch: "amd64", mode: "headless",
    minimum: { cpu: 1, memoryMiB: 1024, diskGiB: 8 }, image: "/fixture/base.img" };
  const host = new HostRunner({ ...f.config, standalone: true, templates: [image] }, {
    providerFactory: () => ({ kind: "libvirt", async check() {}, async reconcile(m) { return { state: m.desired }; } }),
  });
  t.after(async () => { await host.close(); f.dispose(); });
  await host.start();
  let reads = 0;
  const id = randomUUID();
  const arch = process.arch === "arm64" ? "arm64" : "amd64";
  const upload = { id, name: "fixture", os: "linux", arch, mode: "headless",
    mediaType: "disk", format: "raw", minimum: image.minimum };
  const stale = join(host.library.root, id + ".upload.lock");
  mkdirSync(stale, { mode: 0o700 });
  await assert.rejects(host.importImage(upload, { read: () => assert.fail("stale lock must prevent staging") },
    512, () => true), /operation is locked/);
  assert.deepEqual(LocalAdmission.listMissing(f.stateDir), []);
  assert.deepEqual(readdirSync(host.library.root), [id + ".upload.lock"]);
  rmdirSync(stale);
  await assert.rejects(host.importImage(upload, {
    async read() {
      if (++reads === 1) return Buffer.alloc(128, 1);
      assert.deepEqual(LocalAdmission.listMissing(f.stateDir), ["upload:" + id]);
      throw new Error("upload interrupted");
    },
  }, 512, () => true), /upload interrupted/);
  assert.equal(reads, 2);
  assert.deepEqual(readdirSync(host.library.root), []);
  assert.deepEqual(LocalAdmission.listMissing(f.stateDir), []);
  assert.equal((await get(join(f.stateDir, "local-api/api.sock"), "/v1/machines", { authorization: credential },
    { id: randomUUID(), name: "fixture", templateId: image.id })).status, 201);
});

test("local libvirt deletion keeps capacity until the native domain and owned disk are gone", { skip: !process.getuid }, async t => {
  const f = fixture(t), credential = f.authorization(["host:write"]);
  const socket = join(f.stateDir, "local-api/api.sock"), storage = f.config.storage as string;
  const base = join(storage, "base.raw"), vmGroupId = process.getgid!() || 1;
  const { chownSync } = await import("node:fs");
  mkdirSync(storage, { mode: 0o700 });
  writeFileSync(base, "fixture", { mode: 0o600 });
  chownSync(storage, process.getuid!(), vmGroupId);
  chownSync(base, process.getuid!(), vmGroupId);
  chmodSync(storage, 0o2750);
  chmodSync(base, 0o640);
  const template = { id: "fixture", revision: "1", os: "linux", arch: "amd64", mode: "headless", firmware: "bios",
    minimum: f.config.capacity, image: base };
  let nativeId: string | undefined, xml = "", present = false, undefines = 0;
  const host = new HostRunner({ ...f.config, standalone: true, templates: [template], vmGroupId, unfilteredDomainInventory: true }, {
    providerFactory: (config, state) => new LibvirtProvider({ ...config, adapters: {
      fixture: true, platform: "linux", arch: "amd64", effectiveUid: () => 0, hostBoot: randomUUID,
      run: async (argv: readonly string[]) => {
        if (argv[0] === "qemu-img") return argv[1] === "info" ? '{"format":"raw","virtual-size":512}' : "";
        switch (argv[3]) {
          case "uri": return "qemu:///system";
          case "list": return !present ? "" : argv[5] === "--uuid" ? nativeId : "cvm-" + nativeId;
          case "define":
            xml = readFileSync(argv[4]!, "utf8");
            nativeId = /<uuid>([^<]+)<\/uuid>/.exec(xml)![1]!;
            present = true;
            return "";
          case "domuuid": return nativeId;
          case "dumpxml": return xml;
          case "domstate": return "shut off";
          case "undefine":
            assert.equal(argv[4], nativeId);
            undefines++;
            throw new Error("lost undefine acknowledgement");
          default: return "";
        }
      },
    } }, state),
  });
  t.after(async () => { await host.close(); f.dispose(); });
  await host.start();
  const id = randomUUID(), headers = { authorization: credential }, create = "/v1/machines";
  const action = (verb: string) => get(socket, `/v1/targets/machine:${id}/lifecycle/${verb}`, headers, {});
  const made = await get(socket, create, headers, { id, name: "fixture", templateId: template.id });
  assert.equal(made.status, 201);
  assert.equal(made.body.observed, "starting");
  const ownedId = nativeId!;
  assert.notEqual(ownedId, id);
  assert.equal((await action("stop")).body.observed, "stopped");
  assert.equal((await action("delete")).status, 409);
  assert.ok(existsSync(join(storage, ownedId, "disk.qcow2")));
  const next = { id: randomUUID(), name: "next", templateId: template.id };
  assert.equal((await get(socket, create, headers, next)).status, 409);
  present = false;
  assert.equal((await action("delete")).body.observed, "deleted");
  assert.equal(undefines, 1);
  assert.equal(existsSync(join(storage, ownedId)), false);
  assert.equal(readRecord(join(f.stateDir, "machines", ownedId, "deletion.json")).storageRemoved, true);
  assert.equal((await get(socket, create, headers, next)).status, 201);
});

test("two owners can create the same public UUID even when the controller uses that UUID", { skip: !process.getuid }, async t => {
  const f = fixture(t), scopes = ["host:write", "host:read"], first = f.authorization(scopes);
  const output = join(f.stateDir, "second.token");
  f.credentials.create("other", "other fixture", scopes, output);
  const second = "Bearer " + readFileSync(output, "utf8").trim();
  const id = randomUUID(), socket = join(f.stateDir, "local-api/api.sock");
  const image = { id: "fixture", revision: "1", os: "linux", arch: "amd64", mode: "headless",
    minimum: { cpu: 1, memoryMiB: 1024, diskGiB: 8 }, image: "/fixture/base.img" };
  const controller = { id, template: normalizeTemplate(image), templateId: image.id, desired: "stopped", resources: image.minimum };
  const allocations = new Map<string, unknown>();
  const host = new HostRunner({ ...f.config, templates: [image], localApi: {}, enrollmentToken: "a".repeat(43) }, {
    providerFactory: () => ({ kind: "libvirt", async check() {}, async reconcile(machine) {
      if (typeof machine.ownerId === "string") allocations.set(machine.ownerId, machine.id);
      return { state: machine.desired };
    } }),
    transport: { request: async () => ({ machines: [controller] }) },
  });
  t.after(async () => { await host.close(); f.dispose(); });
  await host.start();
  await host.poll();
  const create = (authorization: string, name: string) => get(socket, "/v1/machines", { authorization }, { id, name, templateId: image.id });
  assert.equal((await create(first, "one")).status, 201);
  assert.equal((await get(socket, "/v1/machines/" + id, { authorization: second })).status, 404);
  assert.equal((await create(second, "two")).status, 201);
  assert.equal((await create(first, "one")).status, 200);
  assert.equal((await create(second, "two")).status, 200);
  for (const [authorization, name] of [[first, "one"], [second, "two"]] as const) {
    const view = (await get(socket, "/v1/machines/" + id, { authorization })).body;
    assert.equal(view.id, id);
    assert.equal(view.name, name);
    const descriptor = await get(socket, "/v1/targets/machine:" + id + "/capabilities", { authorization });
    assert.equal(descriptor.body.target, "machine:" + id);
  }
  assert.equal(new Set([id, allocations.get("fixture"), allocations.get("other")]).size, 3);
});

test("a revoked HTTP request stops polling even while its adapter ignores abort", { skip: !process.getuid }, async t => {
  const f = fixture(t), authorization = f.authorization(["host:access"]);
  const id = f.credentials.authenticate(authorization).id;
  const { setTimeout: delay } = await import("node:timers/promises");
  const original = LocalCredentials.prototype.authenticate;
  let checks = 0;
  LocalCredentials.prototype.authenticate = function (...args) { checks++; return original.apply(this, args); };
  let release!: () => void, entered!: () => void, aborted!: () => void;
  const waiting = new Promise<void>(resolve => { release = resolve; });
  const called = new Promise<void>(resolve => { entered = resolve; });
  const cancelled = new Promise<void>(resolve => { aborted = resolve; });
  let listener: Awaited<ReturnType<typeof listenLocalApi>> | undefined;
  try {
    listener = await listenLocalApi(f.stateDir, localApiConfig(f.stateDir, undefined), {
      host: async () => ({}), modules: async () => [], inventory: async () => ({}),
      async route(_method, _url, _auth, getBody, signal) {
        await getBody();
        signal.addEventListener("abort", aborted, { once: true });
        entered();
        await waiting;
        return { body: {} };
      },
    });
    const http = get(join(f.stateDir, "local-api/api.sock"), "/v1/effect", { authorization }, {});
    await Promise.race([called, delay(2500, undefined, { ref: false }).then(() => assert.fail("request did not enter the adapter"))]);
    f.credentials.revoke(id);
    await Promise.race([cancelled, delay(2500, undefined, { ref: false }).then(() => assert.fail("request did not abort"))]);
    const afterAbort = checks;
    await delay(350);
    assert.equal(checks, afterAbort);
    release();
    assert.equal((await http).status, 401);
  } finally { release(); await listener?.close(); LocalCredentials.prototype.authenticate = original; f.dispose(); }
});
