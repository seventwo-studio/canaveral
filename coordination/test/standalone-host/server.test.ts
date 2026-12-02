import assert from "node:assert/strict";
import { mkdtempSync, readFileSync, realpathSync, rmSync, statSync, symlinkSync } from "node:fs";
import { request, type IncomingHttpHeaders } from "node:http";
import { join } from "node:path";
import { test, type TestContext } from "node:test";
import { HostRunner, type HostConfig } from "../../src/host.ts";
import { localApiConfig } from "../../src/host/local-api/config.ts";
import { LocalCredentials } from "../../src/host/local-api/credentials.ts";
import { listenLocalApi } from "../../src/host/local-api/server.ts";
import { main } from "../../src/cli.ts";

function fixture(t: TestContext) {
  const stateDir = mkdtempSync(join(realpathSync("/tmp"), "canaveral-local-"));
  const credentials = new LocalCredentials(stateDir);
  const authorization = (scopes: string[]) => {
    const path = join(stateDir, scopes.join("-") + ".token");
    credentials.create("fixture", "fixture", scopes, path);
    return "Bearer " + readFileSync(path, "utf8").trim();
  };
  const config: HostConfig = { stateDir, url: "http://localhost", provider: "libvirt", name: "fixture",
    capacity: { cpu: 4, memoryMiB: 4096, diskGiB: 32 }, templates: [], storage: join(stateDir, "disks") };
  return { stateDir, config, credentials, authorization, dispose: () => rmSync(stateDir, { recursive: true, force: true }) };
}

async function get(socketPath: string, path: string, headers: IncomingHttpHeaders = {}): Promise<{ status: number; body: any; headers: IncomingHttpHeaders }> {
  return new Promise((resolve, reject) => {
    const req = request({ socketPath, path, headers: { host: "localhost", ...headers } }, res => {
      let data = "";
      res.setEncoding("utf8").on("data", chunk => { data += chunk; }).on("end", () => {
        try { resolve({ status: res.statusCode!, headers: res.headers, body: JSON.parse(data) }); }
        catch (error) { reject(error); }
      });
    });
    req.once("error", reject).end();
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
