import assert from "node:assert/strict";
import { createHash, randomBytes, randomUUID } from "node:crypto";
import { mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { connect } from "node:net";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { test } from "node:test";
import type { TestContext } from "node:test";
import { tokenHash } from "../../src/accounts.ts";
import { machineDigest } from "../../src/control/machines.ts";
import { aliasHeaders } from "../../src/control/target-aliases.ts";
import { ConsumerIdentities } from "../../src/consumers.ts";
import { startController } from "../../src/main.ts";
import { validateTargetDescriptor } from "../../src/protocol/capabilities/descriptor.ts";
import { SqliteStore } from "../../src/sqlite.ts";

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

async function fixture(t: TestContext) {
  const dir = mkdtempSync(join(tmpdir(), "canaveral-target-routes-"));
  const statePath = join(dir, "controller.sqlite");
  const admin = key(), enrollment = key(), adminTokenFile = join(dir, "admin"), enrollmentTokenFile = join(dir, "enroll");
  writeFileSync(adminTokenFile, admin, { mode: 0o600 });
  writeFileSync(enrollmentTokenFile, enrollment, { mode: 0o600 });
  const controller = await startController({ statePath, adminTokenFile, enrollmentTokenFile, controllerId: randomUUID(), listen: { host: "127.0.0.1", port: 0 } });
  t.after(async () => { await controller.close(); rmSync(dir, { recursive: true, force: true }); });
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
  const foreign = account(["machines:read", "machines:write", "machines:access"]);
  const viewer = account(["machines:read"]);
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
  return { api, seed, port, owner, foreign, viewer, application };
}

function parity(old: Reply, unified: Reply, status = old.status) {
  assert.equal(old.status, status, old.text);
  assert.equal(unified.status, status, unified.text);
  if (status < 400) assert.equal(unified.text, old.text);
  else {
    const { requestId: _old, ...before } = old.body, { requestId: _new, ...after } = unified.body;
    assert.deepEqual(after, before);
  }
}

const actions = [
  ["commands/run", "shell", { argv: ["pwd"] }, { argv: ["id"] }],
  ["display/screenshot", "screenshot", {}, undefined],
  ["input/tap", "tap", { x: 5, y: 7 }, { x: 6, y: 7 }],
  ["accessibility/tree", "accessibility", {}, undefined],
  ["apps/launch", "launch", { app: "fixture.pkg/.Launch" }, { app: "fixture.pkg/.Other" }],
] as const;

test("machine and generic lease operations preserve denial order, replay and receipt bytes", async t => {
  const f = await fixture(t);
  for (const leased of [false, true]) {
    const x = await f.seed(android, leased), wrong = leased ? (await f.seed(android, true)).token : f.foreign.token;
    for (const [route, action, args, changed] of actions) {
      const id = randomUUID(), member = leased ? { member: "primary" } : {};
      const old = { id, action, arguments: args, ...member }, next = { id, ...args };
      for (const [token, expected] of [[key(), 401], [wrong, leased ? 401 : 404],
        [leased ? f.application.credential : f.viewer.token, leased ? 401 : 403]] as const) {
        parity(await f.api("POST", x.old + "/operations", token, old), await f.api("POST", x.target + "/" + route, token, next), expected);
      }
      const absent = randomUUID();
      parity(await f.api("POST", x.old.replace(leased ? x.lease : x.machine, absent) + "/operations", x.token, old),
        await f.api("POST", x.target.replace(leased ? x.lease : x.machine, absent) + "/" + route, x.token, next), leased ? action === "shell" ? 401 : 400 : 404);
      const created = await f.api("POST", x.target + "/" + route, x.token, next);
      assert.equal(created.status, leased ? 201 : 200, created.text);
      const replay = await f.api("POST", x.old + "/operations", x.token, old);
      assert.equal(replay.status, 200, replay.text);
      assert.equal(replay.text, created.text);
      parity(replay, await f.api("POST", x.target + "/" + route, x.token, next), 200);
      const read = leased ? x.old + "/operations/" + id : "/v1/operations/" + id;
      parity(await f.api("GET", read, x.token), await f.api("GET", x.target + "/operations/" + id, x.token), 200);
      if (changed) parity(await f.api("POST", x.old + "/operations", x.token, { ...old, arguments: changed }),
        await f.api("POST", x.target + "/" + route, x.token, { id, ...changed }), 409);
    }
    const file = randomUUID();
    const legacy = { id: file, action: "list-files", arguments: { path: "/data" }, ...(leased ? { member: "primary" } : {}) };
    assert.equal((await f.api("POST", x.old + "/operations", x.token, legacy)).status, leased ? 201 : 200);
    const blocked = await f.api("POST", x.target + "/files/list", x.token, { id: file, path: "/data" });
    assert.equal(blocked.body.code, "capability_unsupported");
    const caps = validateTargetDescriptor((await f.api("GET", x.target + "/capabilities", leased ? f.application.credential : x.token)).body);
    assert.equal(caps.capabilities.files, undefined);
    assert.deepEqual(caps.capabilities.commands?.operations, ["run"]);
    assert.equal(caps.capabilities.network?.limits.tunnelsPerTarget, leased ? 2 : undefined);
    assert.equal(!!caps.capabilities.lifecycle, !leased);
  }
});

test("file, terminal, display, app, network and lifecycle routes reuse existing resources", async t => {
  const f = await fixture(t), sim = await f.seed(ios), guest = await f.seed(linux, true);
  const machine = await f.seed(android), mobile = await f.seed(android, true);
  const args = { path: ".", app: "fixture.app" }, file = randomUUID();
  await f.api("POST", sim.old + "/operations", sim.token, { id: file, action: "list-files", arguments: args });
  parity(await f.api("POST", sim.old + "/operations", sim.token, { id: file, action: "list-files", arguments: args }),
    await f.api("POST", sim.target + "/files/list", sim.token, { id: file, ...args }), 200);
  const linuxFiles = { path: "/tmp" }, leaseFile = randomUUID();
  const firstFile = await f.api("POST", guest.old + "/operations", guest.token, { id: leaseFile, member: "primary", action: "list-files", arguments: linuxFiles });
  assert.equal(firstFile.status, 201, firstFile.text);
  parity(await f.api("POST", guest.old + "/operations", guest.token, { id: leaseFile, member: "primary", action: "list-files", arguments: linuxFiles }),
    await f.api("POST", guest.target + "/files/list", guest.token, { id: leaseFile, ...linuxFiles }), 200);
  const guestCaps = validateTargetDescriptor((await f.api("GET", guest.target + "/capabilities", guest.token)).body);
  assert.equal(guestCaps.capabilities.commands, undefined);
  const legacyView = await f.api("GET", guest.old, guest.token);
  assert.equal((legacyView.body.capabilities as Body).command, true);
  assert.equal((await f.api("POST", guest.target + "/commands/run", guest.token, { id: randomUUID(), argv: ["pwd"] })).body.code, "capability_unsupported");

  const cases = [
    { x: machine, old: "terminal-sessions", next: "terminal/sessions" },
    { x: machine, old: "display-sessions", next: "display/sessions" },
    { x: machine, old: "video-sessions", next: "display/recordings", extra: { fps: 30, durationSeconds: 1, bitRate: 1_000_000 } },
    { x: guest, old: "sessions", next: "terminal/sessions", legacy: { member: "primary", capability: "pty" } },
    { x: guest, old: "sessions", next: "files/transfers", legacy: { member: "primary", capability: "download" }, unified: { mode: "stream", direction: "download" } },
    { x: mobile, old: "live-views", next: "display/live", legacy: { member: "primary" } },
    { x: mobile, old: "tunnels", next: "network/tunnels", legacy: { member: "primary" }, extra: { direction: "forward", devicePort: 8080 } },
  ];
  for (const { x, old, next, legacy, unified, extra } of cases) {
    const id = randomUUID(), intent = { id, ...extra };
    for (const token of [key(), x === machine ? f.foreign.token : f.application.credential]) {
      parity(await f.api("POST", x.old + "/" + old, token, { ...intent, ...legacy }),
        await f.api("POST", x.target + "/" + next, token, { ...intent, ...unified }));
    }
    const first = await f.api("POST", x.target + "/" + next, x.token, { ...intent, ...unified });
    assert.equal(first.status, 201, first.text);
    parity(await f.api("POST", x.old + "/" + old, x.token, { ...intent, ...legacy }),
      await f.api("POST", x.target + "/" + next, x.token, { ...intent, ...unified }), 200);
    parity(await f.api("GET", x.old + "/" + old + "/" + id, x.token), await f.api("GET", x.target + "/" + next + "/" + id, x.token), 200);
  }

  for (const x of [machine, mobile]) {
    const id = randomUUID(), intent = { id, format: "apk", bytes: 1, sha256: createHash("sha256").update("a").digest("hex") };
    const oldBody = x === mobile ? { ...intent, member: "primary" } : intent;
    const oldRoute = x.old + "/app-artifacts", nextRoute = x.target + "/apps/artifacts";
    assert.equal((await f.api("POST", oldRoute, x.token, oldBody)).status, 201);
    parity(await f.api("POST", oldRoute, x.token, oldBody), await f.api("POST", nextRoute, x.token, intent), 200);
    const artifact = (x === machine ? "/v1/app-artifacts" : oldRoute) + "/" + id;
    const chunk = { offset: 0, data: "YQ==" };
    parity(await f.api("POST", artifact + "/chunks", x.token, chunk), await f.api("POST", nextRoute + "/" + id + "/chunks", x.token, chunk), 200);
  }
  for (const [action, state] of [["stop", "stopped"], ["start", "running"]] as const) {
    parity(await f.api("POST", machine.old + "/desired", machine.token, { state }),
      await f.api("POST", machine.target + "/lifecycle/" + action, machine.token, {}), 200);
  }
  for (const [url, x] of [["network/tunnels", machine], ["lifecycle/snapshot", machine], ["lifecycle/start", mobile]] as const) {
    assert.equal((await f.api("POST", x.target + "/" + url, x.token, {})).body.code, "capability_unsupported");
  }
});

function upgrade(port: number, path: string, token: string): Promise<string> {
  return new Promise((resolve, reject) => {
    const socket = connect(port, "127.0.0.1", () => socket.write([
      `GET ${path} HTTP/1.1`, "Host: localhost", `Authorization: Bearer ${token}`, "Upgrade: websocket",
      "Connection: Upgrade", "Sec-WebSocket-Version: 13", `Sec-WebSocket-Key: ${randomBytes(16).toString("base64")}`,
      "Sec-WebSocket-Protocol: canaveral-session-v1", "", "",
    ].join("\r\n")));
    let response = "";
    socket.setTimeout(5000, () => socket.destroy(new Error("Fixture upgrade timed out.")));
    socket.on("error", reject);
    socket.on("data", data => {
      response += String(data);
      if (response.startsWith("HTTP/1.1 101") && response.includes("\r\n\r\n")) { resolve(response); socket.destroy(); }
    });
    socket.on("end", () => resolve(response));
  });
}

test("HTTP and production WebSocket dispatch parse the raw target segment once", async t => {
  const f = await fixture(t), x = await f.seed(linux, true);
  const canonical = `lease:${x.lease}:primary`, encoded = encodeURIComponent(canonical);
  const { body } = await f.api("GET", `/v1/targets/${encoded}/capabilities`, x.token);
  assert.equal(validateTargetDescriptor(body).target, canonical);
  const session = await f.api("POST", x.target + "/terminal/sessions", x.token, { id: randomUUID() });
  assert.equal(session.status, 201, session.text);
  const suffix = `/terminal/sessions/${session.body.id}/${session.body.generation}`;
  for (const invalid of [encodeURIComponent(encoded), `lease:${x.lease.toUpperCase()}:primary`, `lease:${x.lease}:Primary`, `device:${x.machine}`]) {
    const base = `/v1/targets/${invalid}`;
    const refusal = await f.api("GET", base + "/capabilities", x.token);
    assert.equal(refusal.status, 400, refusal.text);
    assert.equal(refusal.body.code, "invalid_request");
    assert.match(await upgrade(f.port, base + suffix, x.token), /^HTTP\/1\.1 400 [\s\S]*"code":"invalid_request"/);
  }
  assert.match(await upgrade(f.port, `/v1/targets/lease:${x.lease}:other` + suffix, x.token), /^HTTP\/1\.1 404 /);
  assert.match(await upgrade(f.port, `/v1/targets/${encoded}` + suffix.replace("/terminal/", "/display/"), x.token), /^HTTP\/1\.1 404 /);
  assert.match(await upgrade(f.port, `/v1/targets/${encoded}` + suffix, x.token), /^HTTP\/1\.1 101 /);
});

test("only mapped aliases with a concrete target advertise the release date and successor", () => {
  const id = randomUUID(), path = `/v1/machines/${id}/operations`, date = "1800000000";
  assert.deepEqual(aliasHeaders(path, "POST", { action: "tap" }, undefined, date), { Deprecation: "@" + date,
    Link: `</v1/targets/machine:${id}/input/tap>; rel="successor-version"` });
  assert.equal(aliasHeaders(path, "POST", { action: "shell-open" }, undefined, date), undefined);
  assert.equal(aliasHeaders("/v1/operations/" + id + "/resolve", "POST", {}, { machineId: id }, date), undefined);
  assert.equal(aliasHeaders(path, "POST", { action: "tap" }, undefined, ""), undefined);
});
