import assert from "node:assert/strict";
import { createHash, randomBytes, randomUUID } from "node:crypto";
import { mkdtempSync, rmSync, writeFileSync } from "node:fs";
import http from "node:http";
import type { RequestOptions } from "node:http";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { test } from "node:test";
import type { TestContext } from "node:test";
import { tokenHash } from "../src/accounts.ts";
import { machineDigest } from "../src/control/machines.ts";
import { ConsumerIdentities } from "../src/consumers.ts";
import { startController } from "../src/main.ts";
import { SqliteStore } from "../src/sqlite.ts";
import { TargetClient, formatTarget } from "../src/sdk/capabilities/index.ts";
import type { TargetClientOptions, TargetRef } from "../src/sdk/capabilities/index.ts";
import { accessibility } from "../src/sdk/capabilities/accessibility.ts";
import { apps } from "../src/sdk/capabilities/apps.ts";
import { commands } from "../src/sdk/capabilities/commands.ts";
import { display } from "../src/sdk/capabilities/display.ts";
import { files } from "../src/sdk/capabilities/files.ts";
import { input } from "../src/sdk/capabilities/input.ts";
import { lifecycle } from "../src/sdk/capabilities/lifecycle.ts";
import { network } from "../src/sdk/capabilities/network.ts";
import { terminal } from "../src/sdk/capabilities/terminal.ts";
import { Client, LeaseClient, ConsumerServiceError } from "../src/sdk/index.ts";
import { LeaseTunnelClient } from "../src/sdk/tunnel.ts";
import { LeaseLiveClient } from "../src/sdk/video.ts";

const key = () => randomBytes(32).toString("base64url");
const resources = { cpu: 1, memoryMiB: 1024, diskGiB: 8 };
const baseImage = { revision: "1", arch: "arm64", minimum: resources };
const android = { ...baseImage, id: "phone", os: "android", mode: "device",
  device: { systemImage: "system-images;android-35;google_apis;arm64-v8a", profile: "pixel_8" } };
const ios = { ...baseImage, id: "sim", os: "ios", mode: "device", device: {
  runtime: "com.apple.CoreSimulator.SimRuntime.iOS-27-0", deviceType: "com.apple.CoreSimulator.SimDeviceType.iPhone-17",
} };
const linux = { ...baseImage, id: "guest", os: "linux", mode: "desktop", image: "/fixture/guest.img", guestAccess: true };
type Image = typeof android | typeof ios | typeof linux;
type Body = Record<string, unknown>;
type Reply = { status: number; body: Body; text: string };

// Same controller, platform offers and ledger state as the unified-route parity fixtures.
async function fixture(t: TestContext) {
  const dir = mkdtempSync(join(tmpdir(), "canaveral-target-routes-"));
  const statePath = join(dir, "controller.sqlite");
  const admin = key(), enrollment = key(), adminTokenFile = join(dir, "admin"), enrollmentTokenFile = join(dir, "enroll");
  writeFileSync(adminTokenFile, admin, { mode: 0o600 });
  writeFileSync(enrollmentTokenFile, enrollment, { mode: 0o600 });
  let controller: Awaited<ReturnType<typeof startController>> | undefined;
  t.after(async () => {
    try { await controller?.close(); }
    finally { rmSync(dir, { recursive: true, force: true }); }
  });
  controller = await startController({ statePath, adminTokenFile, enrollmentTokenFile, controllerId: randomUUID(), listen: { host: "127.0.0.1", port: 0 } });
  const port = controller.address.port, store = new SqliteStore(statePath);
  const api = async (method: string, route: string, token: string, body?: Body): Promise<Reply> => {
    const response = await fetch(`http://127.0.0.1:${port}${route}`, { method, headers: { Authorization: `Bearer ${token}`,
      ...(body === undefined ? {} : { "Content-Type": "application/json" }) }, ...(body === undefined ? {} : { body: JSON.stringify(body) }) });
    const text = await response.text();
    return { status: response.status, text, body: JSON.parse(text) as Body };
  };
  function account(scopes: string[]) {
    const id = randomUUID(), token = key();
    store.transaction(db => {
      db.prepare("INSERT INTO users (id,username,role,status,created) VALUES (?,?,'user','active',?)").run(id, id, store.clock());
      db.prepare("INSERT INTO api_tokens (id,user,name,scopes,created,expires,prefix,token_hash) VALUES (?,?,?,?,?,?,?,?)")
        .run(randomUUID(), id, "fixture", JSON.stringify(scopes), store.clock(), store.clock() + 600, token.slice(0, 6), tokenHash(token));
    });
    return { id, token };
  }
  const owner = account(["machines:read", "machines:write", "machines:access"]);
  const applications = new ConsumerIdentities(store);
  const application = applications.create({ id: randomUUID(), name: "target fixture",
    templates: [],
    limits: { resources: { cpu: 16, memoryMiB: 16384, diskGiB: 128 }, activeLeases: 8, defaultTTLSeconds: 60,
      maxTTLSeconds: 600, maxLifetimeSeconds: 600, provisioningTimeoutSeconds: 120, tunnelsPerLease: 2 } });
  async function seed(image: Image, leased = false) {
    const host = randomUUID(), hostToken = key(), machine = randomUUID(), lease = randomUUID(), leaseToken = key();
    const provider = image.os === "linux" ? "apple" : image.os;
    const enrolled = await api("POST", "/v1/hosts/enroll", enrollment, { id: host, credential: hostToken, offer: {
      name: "target fixture", provider, capacity: { cpu: 16, memoryMiB: 16384, diskGiB: 128 }, templates: [image],
      ...(image.os === "android" ? { remoteTerminal: ["android"], mobileDisplay: ["android"] } : {}),
      ...(leased ? { leaseProtocol: 1, leaseImages: [{ id: image.id, revision: image.revision, arch: image.arch, runtime: provider }],
        ...(image.os === "android" ? { leaseTunnelProtocol: 1 } : {}) } : {}),
    } });
    assert.equal(enrolled.status, 200, enrolled.text);
    store.transaction(db => {
      const now = store.clock();
      const template = db.prepare("SELECT definition FROM templates WHERE id=? AND revision=? AND arch=?").get(image.id, image.revision, image.arch)!.definition!;
      db.prepare("INSERT INTO machines (id,request,host,template,desired,observed,detail,updated,owner,access_ready) VALUES (?,?,?,?,'running','running','',?,?,1)")
        .run(machine, JSON.stringify({ id: machine, resources, name: image.id }), host, template, now, leased ? null : owner.id);
      if (leased) {
        db.prepare("INSERT INTO leases VALUES (?,?,?,'ready',1,?,?,?,?, 'notRequested')")
          .run(lease, application.id, "{}", now, now + 300, now + 150, machineDigest(leaseToken));
        db.prepare("INSERT INTO lease_members VALUES (?,'primary',?)").run(lease, machine);
      }
    });
    return { machine, lease, leaseToken, old: leased ? `/v1/leases/${lease}` : `/v1/machines/${machine}`,
      target: leased ? `/v1/targets/lease:${lease}:primary` : `/v1/targets/machine:${machine}`, token: leased ? leaseToken : owner.token };
  }
  return { api, seed, port, application };
}

test("all nine capability entry points use unified routes and preserve legacy SDK replies", async t => {
  const f = await fixture(t);
  const mobile = await f.seed(android, true), owned = await f.seed(android), sim = await f.seed(ios), guest = await f.seed(linux, true);
  const baseUrl = `http://127.0.0.1:${f.port}`;
  const options = (credential: string): TargetClientOptions => ({ baseUrl, credential, allowLoopbackHttp: true });
  const leaseOptions = (x: typeof mobile) => ({ baseUrl, allowLoopbackHttp: true, leaseKey: x.leaseToken, leaseId: x.lease });
  const leaseTarget = (x: typeof mobile): Extract<TargetRef, { kind: "lease" }> => ({ kind: "lease", leaseId: x.lease, member: "primary" });
  const machineTarget = (x: typeof mobile): Extract<TargetRef, { kind: "machine" }> => ({ kind: "machine", machineId: x.machine });
  const lease = new LeaseClient(leaseOptions(mobile));
  const guestLease = new LeaseClient(leaseOptions(guest));

  const actual = http.request;
  const paths: string[] = [];
  t.mock.method(http, "request", (options: RequestOptions) => {
    paths.push(`${options.method} ${options.path}`);
    return actual(options);
  });
  async function unified<T>(target: TargetRef, method: "GET" | "POST", suffix: string, call: () => Promise<T>) {
    const before = paths.length, result = await call();
    assert.deepEqual(paths.slice(before), [`${method} /v1/targets/${formatTarget(target)}/${suffix}`]);
    return result;
  }

  const mobileRef = leaseTarget(mobile), guestRef = leaseTarget(guest), ownedRef = machineTarget(owned), simRef = machineTarget(sim);
  const client = new TargetClient(options(mobile.token));

  await t.test("descriptor binds the target and reports capabilities", async () => {
    const descriptor = await unified(mobileRef, "GET", "capabilities", () => client.capabilities(mobileRef));
    assert.equal(descriptor.target, formatTarget(mobileRef));
    assert.equal(descriptor.capabilities.network?.limits.tunnelsPerTarget, 2);
    const before = paths.length;
    await assert.rejects(client.capabilities({ ...mobileRef, member: "../escape" }), { code: "invalid_request" });
    assert.equal(paths.length, before);
  });

  await t.test("files, with iOS container paths and Linux stream transfer", async () => {
    const request = { id: randomUUID(), app: "fixture.app", path: "." };
    const legacy = new Client(options(sim.token));
    const operation = await legacy.request("POST", sim.old + "/operations", { id: request.id, action: "list-files", arguments: { path: request.path, app: request.app } });
    assert.deepEqual((await unified(simRef, "POST", "files/list", () => files(options(sim.token)).list(simRef, request))).operation, operation);
    const id = randomUUID();
    const session = await guestLease.createSession({ id, member: "primary", capability: "download" });
    const create = () => files(options(guest.token)).stream.create(guestRef, { id, mode: "stream", direction: "download" });
    assert.deepEqual(await unified(guestRef, "POST", "files/transfers", create), session);
  });

  await t.test("terminal, including the verified unified upgrade", async () => {
    const id = randomUUID();
    const legacy = await guestLease.createSession({ id, member: "primary", capability: "pty" });
    const term = terminal(options(guest.token));
    const session = await unified(guestRef, "POST", "terminal/sessions", () => term.open(guestRef, { id }));
    assert.deepEqual(session, legacy);
    assert.deepEqual(await unified(guestRef, "GET", "terminal/sessions/" + id, () => term.inspect(guestRef, id)), legacy);
    const before = paths.length;
    const connection = await term.attach(guestRef, session);
    connection.close();
    assert.deepEqual(paths.slice(before), [`GET /v1/targets/${formatTarget(guestRef)}/terminal/sessions/${id}/${session.generation}`]);
  });

  await t.test("commands and operation reads", async () => {
    const id = randomUUID(), argv = ["pwd"];
    const { operation } = await lease.createOperation({ id, member: "primary", action: "shell", arguments: { argv } });
    const run = () => commands(options(mobile.token)).run(mobileRef, { id, argv });
    assert.deepEqual(await unified(mobileRef, "POST", "commands/run", run), { created: false, operation });
    assert.deepEqual(await unified(mobileRef, "GET", "operations/" + id, () => client.operation(mobileRef, id)), await lease.operation(id));
    await assert.rejects(commands(options(mobile.token)).run(mobileRef, { id, argv: ["id"] }),
      (error: unknown) => error instanceof ConsumerServiceError && error.status === 409 && error.code === "conflict" && error.outcome === undefined);
  });

  await t.test("display screenshot and live session", async () => {
    const id = randomUUID();
    const { operation } = await lease.createOperation({ id, member: "primary", action: "screenshot", arguments: {} });
    const screen = display(options(mobile.token));
    assert.deepEqual((await unified(mobileRef, "POST", "display/screenshot", () => screen.screenshot(mobileRef, { id }))).operation, operation);
    const request = { id: randomUUID() };
    const old = await new LeaseLiveClient(leaseOptions(mobile)).create({ ...request, member: "primary" });
    assert.deepEqual(await unified(mobileRef, "POST", "display/live", () => screen.live.create(mobileRef, request)), old);
  });

  await t.test("input", async () => {
    const id = randomUUID(), args = { x: 5, y: 7 };
    const { operation } = await lease.createOperation({ id, member: "primary", action: "tap", arguments: args });
    assert.deepEqual((await unified(mobileRef, "POST", "input/tap", () => input(options(mobile.token)).tap(mobileRef, { id, ...args }))).operation, operation);
  });

  await t.test("accessibility", async () => {
    const id = randomUUID();
    const { operation } = await lease.createOperation({ id, member: "primary", action: "accessibility", arguments: {} });
    assert.deepEqual((await unified(mobileRef, "POST", "accessibility/tree", () => accessibility(options(mobile.token)).tree(mobileRef, { id }))).operation, operation);
  });

  await t.test("apps and artifact creation", async () => {
    const id = randomUUID(), args = { app: "fixture.pkg/.Launch" };
    const { operation } = await lease.createOperation({ id, member: "primary", action: "launch", arguments: args });
    const leased = apps(options(mobile.token));
    assert.deepEqual((await unified(mobileRef, "POST", "apps/launch", () => leased.launch(mobileRef, { id, ...args }))).operation, operation);
    const upload = { id: randomUUID(), format: "apk" as const, bytes: 1, sha256: createHash("sha256").update("a").digest("hex") };
    const metadata = await unified(mobileRef, "POST", "apps/artifacts", () => leased.artifacts.create(mobileRef, upload));
    assert.deepEqual(metadata, await lease.appArtifact(upload.id));
  });

  await t.test("network tunnel", async () => {
    const request = { id: randomUUID(), direction: "forward" as const, devicePort: 8080 };
    const old = await new LeaseTunnelClient(leaseOptions(mobile)).create({ ...request, member: "primary" });
    const tunnels = network(options(mobile.token));
    assert.deepEqual(await unified(mobileRef, "POST", "network/tunnels", () => tunnels.create(mobileRef, request)), { ...old, created: false });
    assert.deepEqual(await unified(mobileRef, "GET", "network/tunnels", () => tunnels.list(mobileRef)), [old.tunnel]);
  });

  await t.test("lifecycle needs no UUID for desired state", async () => {
    const old = await new Client(options(owned.token)).request("POST", owned.old + "/desired", { state: "stopped" });
    assert.deepEqual(await unified(ownedRef, "POST", "lifecycle/stop", () => lifecycle(options(owned.token)).stop(ownedRef)), old);
  });
});
