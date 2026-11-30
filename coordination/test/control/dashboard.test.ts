import assert from "node:assert/strict";
import { test } from "node:test";
import { createServer, request as httpRequest } from "node:http";
import type { IncomingHttpHeaders, Server } from "node:http";
import { connect } from "node:net";
import type { AddressInfo } from "node:net";
import { randomBytes, randomUUID } from "node:crypto";
import { AuthorizedChannel, AuthorizedReader, AuthorizedRemote, createDashboardServer, startDashboard } from "../../src/dashboard.ts";
import type { DashboardConnectors } from "../../src/dashboard.ts";

const operator = randomBytes(32).toString("base64url"), session = randomBytes(32).toString("base64url");
const machine = randomUUID(), foreignMachine = randomUUID(), host = randomUUID();
type Reply = { status: number; headers: IncomingHttpHeaders; data: Buffer; json(): Record<string, unknown> };
async function listen(server: Server): Promise<string> {
  await new Promise<void>(resolve => server.listen(0, "127.0.0.1", resolve));
  return `http://127.0.0.1:${(server.address() as AddressInfo).port}`;
}
async function close(server: Server): Promise<void> {
  await new Promise<void>((resolve, reject) => { server.close(error => error ? reject(error) : resolve()); server.closeAllConnections(); });
}
function fetch(url: string, path: string, options: { method?: string; token?: string; body?: unknown; raw?: Buffer; headers?: Record<string, string>; omitBody?: boolean } = {}): Promise<Reply> {
  const data = options.raw ?? (options.body === undefined ? undefined : Buffer.from(JSON.stringify(options.body)));
  return new Promise((resolve, reject) => {
    const request = httpRequest(new URL(path, url), {
      method: options.method ?? (data ? "POST" : "GET"), headers: {
        ...(data ? { "Content-Type": "application/json", "Content-Length": String(data.length) } : {}),
        ...(options.token === undefined ? {} : { Authorization: `Bearer ${options.token}` }), ...options.headers,
      },
    }, response => {
      const chunks: Buffer[] = [];
      response.on("data", (chunk: Buffer) => chunks.push(chunk));
      response.on("error", reject);
      response.on("end", () => { const data = Buffer.concat(chunks); resolve({ status: response.statusCode!, headers: response.headers, data, json: () => JSON.parse(data.toString()) as Record<string, unknown> }); });
    });
    request.on("error", reject); request.end(options.omitBody ? undefined : data);
  });
}
async function fixture(connectors: DashboardConnectors = {}, intervalMs = 1000) {
  const calls: { method: string; path: string; token: string; body: Record<string, unknown>; origin: string | undefined; cookie: string | undefined }[] = [];
  const state = { revoked: false, mismatch: false, authorization: true, brokenMutation: false, admin: true };
  const mutations = new Map<string, Record<string, unknown>>();
  const upstream = createServer((request, response) => {
    void (async () => {
      const chunks: Buffer[] = []; for await (const chunk of request) chunks.push(Buffer.from(chunk));
      const body = chunks.length ? JSON.parse(Buffer.concat(chunks).toString()) as Record<string, unknown> : {};
      const token = request.headers.authorization?.slice(7) ?? "";
      calls.push({ method: request.method!, path: request.url!, token, body, origin: request.headers.origin, cookie: request.headers.cookie });
      function send(status: number, value: unknown) { response.writeHead(status, { "Content-Type": "application/json" }); response.end(JSON.stringify(value)); }
      if (request.url === "/v1/auth/status") { send(200, { setupRequired: true }); return; }
      if (["/v1/auth/login", "/v1/auth/claim", "/v1/auth/setup"].includes(request.url!)) { send(200, { token: session, user: { id: "alice", role: "user" } }); return; }
      if (request.url === "/v1/auth/claim/info") { send(200, { kind: "invite" }); return; }
      if (![operator, session].includes(token) || state.revoked) { send(401, { error: "Credential rejected." }); return; }
      if (request.url === "/v1/auth/session") { send(200, { user: { id: "alice", role: "user" } }); return; }
      if (request.url === "/v1/hosts" && !state.admin) { send(403, { error: "Admin required." }); return; }
      if (request.url?.endsWith("/authorize")) {
        if (request.url.includes(foreignMachine)) { send(404, { error: "Unknown machine." }); return; }
        if (!state.authorization) { send(403, { error: "Scope rejected." }); return; }
        send(200, { authorized: true, machineId: state.mismatch ? foreignMachine : machine, action: "access" }); return;
      }
      if (request.method === "POST" && request.url === "/v1/machines") {
        if (state.brokenMutation) { response.destroy(); return; }
        const id = String(body.id), existing = mutations.get(id);
        if (existing && JSON.stringify(existing) !== JSON.stringify(body)) { send(409, { error: "Conflicting intent." }); return; }
        mutations.set(id, body); send(200, { ...body, observed: "pending", ready: false }); return;
      }
      if (request.url === "/v1/auth/logout") state.revoked = true;
      send(200, request.url === "/v1/machines" ? { machines: [...mutations.values()] } : { ok: true });
    })().catch(() => response.destroy());
  });
  const upstreamUrl = await listen(upstream);
  const dashboard = await startDashboard({ orchestratorUrl: upstreamUrl, listen: { host: "127.0.0.1", port: 0 }, bootstrapToken: operator, connectors, reauthorizeMs: intervalMs });
  const url = `http://127.0.0.1:${dashboard.address.port}`;
  return { url, calls, state, mutations, async close() { await dashboard.close(); await close(upstream); } };
}

test("maintenance gateway forwards null status and blocked resume details only on their routes", async t => {
  const status = { readyToResume: false, blockers: [{ kind: "acknowledgement" }] }, drain = randomUUID();
  const path = `/v1/hosts/${host}/maintenance`;
  const remote = createServer((request, response) => {
    const blocked = request.url?.endsWith("/resume") || request.url?.endsWith("/accepting");
    response.writeHead(blocked ? 409 : 200, { "Content-Type": "application/json" });
    response.end(JSON.stringify(blocked ? { error: "Blocked", code: "maintenance_blocked", status } : null));
  });
  const upstream = await listen(remote);
  const dashboard = await startDashboard({ orchestratorUrl: upstream, listen: { host: "127.0.0.1", port: 0 } });
  t.after(async () => { await dashboard.close(); await close(remote); });
  const url = `http://127.0.0.1:${dashboard.address.port}`, token = operator;
  await t.test("null is accepted only for GET maintenance status", async () => {
    const empty = await fetch(url, "/api" + path, { token });
    assert.equal(empty.status, 200);
    assert.equal(empty.json(), null);
    assert.equal((await fetch(url, "/api/v1/hosts", { token })).status, 502);
    assert.equal((await fetch(url, "/api" + path, { token, body: { id: drain } })).status, 502);
  });
  await t.test("only a blocked resume forwards the status object", async () => {
    const blocked = await fetch(url, `/api${path}/${drain}/resume`, { token, body: { requestId: randomUUID() } });
    assert.equal(blocked.status, 409);
    assert.equal(blocked.json().code, "maintenance_blocked");
    assert.deepEqual(blocked.json().status, status);
    assert.equal((await fetch(url, `/api/v1/hosts/${host}/accepting`, { token, body: { enabled: true } })).json().status, undefined);
  });
});

test("exact static assets use fresh CSP nonces and never contain bootstrap credentials", async () => {
  const f = await fixture();
  try {
    const nonces = [];
    for (let i = 0; i < 2; i++) {
      const reply = await fetch(f.url, "/"); assert.equal(reply.status, 200);
      const nonce = /name="csp-nonce" content="([^"]+)"/.exec(reply.data.toString())?.[1];
      assert.ok(nonce); assert.notEqual(nonce, "CANAVERAL_CSP_NONCE"); nonces.push(nonce);
      assert.ok(reply.headers["content-security-policy"]?.includes(`'nonce-${nonce}'`));
      assert.ok(reply.headers["content-security-policy"]?.includes("script-src 'self';"));
      assert.ok(reply.headers["content-security-policy"]?.includes("media-src 'self' blob:;"), "verified recordings play from local blob URLs only");
    }
    assert.notEqual(nonces[0], nonces[1]);
    for (const path of ["/", "/app.js", "/style.css", "/favicon.svg", "/launch.jpg", "/geist-mono.woff2", "/licenses.txt", "/appearance.js"]) {
      const reply = await fetch(f.url, path); assert.equal(reply.status, 200); assert.equal(reply.headers["cache-control"], "no-store");
      assert.equal(reply.headers["x-content-type-options"], "nosniff"); assert.equal(reply.headers["set-cookie"], undefined);
      assert.equal(reply.data.includes(operator), false); assert.ok(reply.headers["content-security-policy"]?.includes("frame-ancestors 'none'"));
    }
    for (const path of ["/../package.json", "/%2e%2e/package.json", "/api/v1/hosts/enroll", `/api/v1/machines/${machine}/prepared`]) assert.equal((await fetch(f.url, path, { token: operator })).status, 404);
    assert.equal((await fetch(f.url, "/api/v1/hosts?url=https://example.com", { token: operator })).status, 400);
    assert.equal((await fetch(f.url, "/healthz")).status, 200);
  } finally { await f.close(); }
});

test("cookie login/claim credentials remain server side, current authorization and same-origin writes", async () => {
  const f = await fixture();
  try {
    for (const route of ["/api/v1/auth/login", "/api/v1/auth/claim", "/api/v1/auth/setup"]) {
      const reply = await fetch(f.url, route, { body: { username: "alice", password: "private fixture password" } });
      assert.equal(reply.status, 200); assert.equal(reply.json().token, undefined);
      assert.ok(reply.headers["set-cookie"]?.[0]?.includes(`canaveral_session=${session}`));
      assert.ok(reply.headers["set-cookie"]?.[0]?.includes("HttpOnly; SameSite=Strict; Max-Age=2592000"));
    }
    assert.equal(f.calls.find(call => call.path === "/v1/auth/setup")?.token, operator);
    assert.ok(f.calls.every(call => call.origin === undefined && call.cookie === undefined));
    const cookie = { Cookie: `canaveral_session=${session}` };
    assert.equal((await fetch(f.url, "/api/v1/machines", { body: {}, headers: cookie })).status, 403);
    assert.equal((await fetch(f.url, "/api/v1/machines", { token: operator, headers: cookie })).status, 400);
    assert.equal((await fetch(f.url, "/api/v1/machines", { headers: cookie })).status, 200);
    for (const route of ["/api/v1/blueprints", "/api/v1/image-library"]) assert.equal((await fetch(f.url, route, { headers: cookie })).status, 200);
    assert.equal((await fetch(f.url, "/api/v1/blueprints", { body: { id: machine }, headers: { ...cookie, Origin: f.url } })).status, 200);
    assert.ok(f.calls.some(call => call.method === "POST" && call.path === "/v1/blueprints" && call.token === session));
    const status = await fetch(f.url, "/api/v1/auth/status", { headers: cookie });
    assert.equal(status.json().setupAllowed, true); assert.deepEqual(status.json().user, { id: "alice", role: "user" });
    const logout = await fetch(f.url, "/api/v1/auth/logout", { body: {}, headers: { ...cookie, Origin: f.url } });
    assert.equal(logout.status, 200); assert.ok(logout.headers["set-cookie"]?.[0]?.includes("Max-Age=0"));
    assert.equal((await fetch(f.url, "/api/v1/machines", { headers: cookie })).status, 401);
    const expired = await fetch(f.url, "/api/v1/auth/status", { headers: cookie });
    assert.equal(expired.status, 200); assert.ok(expired.headers["set-cookie"]?.[0]?.includes("Max-Age=0"));
  } finally { await f.close(); }
});

test("remote Host blocks local setup and marks cookies Secure; cross origins and bad credentials are denied", async () => {
  const f = await fixture();
  try {
    for (const token of [undefined, "bad", randomBytes(32).toString("base64url")]) assert.equal((await fetch(f.url, "/api/v1/hosts", token === undefined ? {} : { token })).status, 401);
    for (const origin of ["null", "https://example.com", f.url + ".example.com"]) assert.equal((await fetch(f.url, "/api/v1/hosts", { token: operator, headers: { Origin: origin } })).status, 403);
    for (const site of ["same-site", "cross-site"]) assert.equal((await fetch(f.url, "/api/v1/hosts", { token: operator, headers: { "Sec-Fetch-Site": site } })).status, 403);
    assert.equal((await fetch(f.url, "/api/v1/hosts", { token: operator, headers: { Origin: f.url } })).status, 200);
    const headers = { Host: "dashboard.example", "X-Forwarded-Host": "localhost", "X-Forwarded-For": "127.0.0.1" };
    assert.equal((await fetch(f.url, "/api/v1/auth/setup", { headers, body: {} })).status, 403);
    assert.equal((await fetch(f.url, "/api/v1/auth/status", { headers })).json().setupAllowed, false);
    const login = await fetch(f.url, "/api/v1/auth/login", { headers, body: {} });
    assert.ok(login.headers["set-cookie"]?.[0]?.endsWith("; Secure"));
    assert.equal((await fetch(f.url, "/api/v1/auth/claim/info", { body: {} })).headers["set-cookie"], undefined);
  } finally { await f.close(); }
});

test("dashboard browser routes forward the caller and require same-origin cookie mutations", async t => {
  const f = await fixture();
  t.after(f.close);
  const path = `/api/v1/hosts/${host}/browsers`, item = `${path}/${machine}`;
  const cookie = { Cookie: `canaveral_session=${session}` };
  assert.equal((await fetch(f.url, path, { body: {}, headers: cookie })).status, 403);
  assert.equal((await fetch(f.url, item, { method: "DELETE", headers: cookie })).status, 403);
  assert.equal((await fetch(f.url, item, { headers: { ...cookie, Origin: "https://other.example" } })).status, 403);
  assert.equal(f.calls.length, 0);
  const headers = { ...cookie, Origin: f.url };
  const intent = { id: machine, engine: "chromium", ttlSeconds: 60 };
  assert.equal((await fetch(f.url, path, { headers, body: intent })).status, 200);
  assert.equal((await fetch(f.url, item, { headers })).status, 200);
  assert.equal((await fetch(f.url, item, { method: "DELETE", headers })).status, 200);
  const controller = `/v1/admin/hosts/${host}/browsers`;
  assert.deepEqual(f.calls.map(call => [call.method, call.path, call.token, call.body]), [
    ["POST", controller, session, intent], ["GET", controller + "/" + machine, session, {}],
    ["DELETE", controller + "/" + machine, session, {}],
  ]);
});

test("mobile upload and install routes forward the owner's session and JSON intent", async t => {
  const f = await fixture();
  t.after(f.close);
  const artifact = randomUUID(), operation = randomUUID();
  const item = `/v1/app-artifacts/${artifact}`, operations = `/v1/machines/${machine}/operations`;
  const reserve = `/v1/machines/${machine}/app-artifacts`;
  const requests: [string, Record<string, unknown>?][] = [
    [reserve, { id: artifact, format: "apk", bytes: 524288, sha256: "0".repeat(64) }],
    [item + "/chunks", { offset: 0, data: Buffer.alloc(524288).toString("base64") }],
    [item + "/complete", {}], [item],
    [operations, { id: operation, action: "install-uploaded", arguments: { artifact } }],
    [`/v1/operations/${operation}`],
  ];
  const cookie = { Cookie: `canaveral_session=${session}` };
  for (const [path, body] of requests) {
    if (body) {
      for (const headers of [cookie, { ...cookie, Origin: "https://other.example" }]) {
        assert.equal((await fetch(f.url, "/api" + path, { body, headers })).status, 403);
      }
    }
    const reply = await fetch(f.url, "/api" + path, { body, headers: { ...cookie, Origin: f.url } });
    assert.equal(reply.status, 200);
  }
  assert.deepEqual(f.calls.map(call => [call.method, call.path, call.token, call.body]),
    requests.map(([path, body]) => [body ? "POST" : "GET", path, session, body ?? {}]));
});

test("early rejections read a bounded body first, so the client receives the error instead of a reset", async t => {
  const f = await fixture();
  t.after(f.close);
  const port = new URL(f.url).port, body = Buffer.alloc(524288, "x");
  const head = (length: number) => Buffer.from([`POST /api/v1/machines/${machine}/app-artifacts HTTP/1.1`, `Host: 127.0.0.1:${port}`,
    `Cookie: canaveral_session=${session}`, "Origin: https://other.example", "Content-Type: application/json", `Content-Length: ${length}`, "", ""].join("\r\n"));
  async function exchange(length: number, first: Buffer, rest?: Buffer) {
    const socket = connect(Number(port), "127.0.0.1");
    const chunks: Buffer[] = [];
    socket.on("data", chunk => chunks.push(chunk));
    const ended = new Promise<string>((resolve, reject) => { socket.once("end", () => resolve(Buffer.concat(chunks).toString())); socket.once("error", reject); });
    socket.write(Buffer.concat([head(length), first]));
    // A reply before the declared body is complete is the premature close that made clients see ECONNRESET.
    const early = await Promise.race([ended.then(() => true), new Promise<boolean>(resolve => setTimeout(resolve, 250, false))]);
    if (rest) socket.end(rest);
    try { return { early, reply: await ended }; } finally { socket.destroy(); }
  }
  const half = body.length / 2, bounded = await exchange(body.length, body.subarray(0, half), body.subarray(half));
  assert.equal(bounded.early, false);
  assert.match(bounded.reply, /^HTTP\/1\.1 403 /);
  // Bodies over the JSON cap are never drained; the rejection still arrives without waiting for them.
  const unbounded = await exchange(1048577, body.subarray(0, 1));
  assert.equal(unbounded.early, true);
  assert.match(unbounded.reply, /^HTTP\/1\.1 403 /);
  assert.equal(f.calls.length, 0);
});

test("malformed bodies never reach upstream; retries retain intent and unconfirmed mutations are uncertain", async () => {
  const f = await fixture();
  try {
    for (const raw of ["[]", "null", "{broken"]) assert.equal((await fetch(f.url, "/api/v1/machines", { token: operator, raw: Buffer.from(raw) })).status, 400);
    assert.equal((await fetch(f.url, "/api/v1/machines", { token: operator, body: {}, headers: { "Content-Type": "text/plain" } })).status, 415);
    assert.equal((await fetch(f.url, "/api/v1/machines", { method: "POST", token: operator, omitBody: true, headers: { "Content-Type": "application/json", "Content-Length": "1048577" } })).status, 413);
    assert.equal(f.calls.length, 0);
    const body = { id: randomUUID(), name: "Private machine" };
    for (let i = 0; i < 2; i++) { const made = await fetch(f.url, "/api/v1/machines", { token: operator, body }); assert.equal(made.status, 200); assert.equal(made.json().ready, false); }
    assert.equal(f.mutations.size, 1);
    assert.equal((await fetch(f.url, "/api/v1/machines", { token: operator, body: { ...body, name: "Changed" } })).status, 409);
    f.state.brokenMutation = true;
    const uncertain = await fetch(f.url, "/api/v1/machines", { token: operator, body: { id: randomUUID() } });
    assert.equal(uncertain.status, 503); assert.equal(uncertain.json().outcome, "unknown"); assert.equal(uncertain.json().retryable, false);
    assert.equal(f.calls.filter(call => call.body.id === uncertain.json().id).length, 0);
  } finally { await f.close(); }
});

test("all guest connectors authorize the exact machine before any side effect and refuse mismatched authorization", async () => {
  let touches = 0;
  const check = () => { touches++; return true; };
  const f = await fixture({
    upload: { check, write: () => { touches++; return {}; } },
    download: { check, open: () => { touches++; return { size: 0, read: () => Buffer.alloc(0), verify() {}, close() {} }; } },
    accessibility: () => { touches++; return {}; },
    desktop: { check, attach() { touches++; } }, shell: { check, attach() { touches++; } },
    imageImport: { check, write: () => { touches++; return {}; } },
  });
  const encoded = Buffer.from(JSON.stringify({ path: "/private" })).toString("base64url");
  try {
    for (const id of [foreignMachine, machine]) {
      if (id === machine) f.state.mismatch = true;
      for (const suffix of ["accessibility", `files/download/${encoded}`, "files/upload", "desktop", `shells/${randomUUID()}/stream`]) {
        const options = suffix === "files/upload" ? { token: session, body: {} } : { token: session };
        assert.equal((await fetch(f.url, `/api/v1/machines/${id}/${suffix}`, options)).status, id === foreignMachine ? 404 : 403);
      }
    }
    f.state.admin = false;
    assert.equal((await fetch(f.url, `/api/v1/hosts/${host}/images/import`, { token: session, body: {} })).status, 403);
    assert.equal(touches, 0);
    f.state.mismatch = false; f.state.authorization = false;
    assert.equal((await fetch(f.url, `/api/v1/machines/${machine}/accessibility`, { token: session })).status, 403);
    assert.equal(touches, 0);
  } finally { await f.close(); }
});

test("streaming upload bypasses the JSON cap and late publication never receives success", async () => {
  let captured = Buffer.alloc(0), revokeOnAck = false;
  let revoke: () => void = () => {};
  const f = await fixture({ upload: { check: () => true, async write({ reader, size, path, app }) {
    assert.equal(path, "/home/fixture.bin"); assert.equal(app, undefined);
    const chunks: Uint8Array[] = []; let received = 0;
    while (received < size) { const data = await reader.read(65536); received += data.length; chunks.push(data); }
    captured = Buffer.concat(chunks);
    if (revokeOnAck) revoke();
    return { uploaded: size };
  } } });
  revoke = () => { f.state.revoked = true; };
  try {
    const payload = Buffer.alloc(2 * 1048576 + 13, "x");
    const options = { token: operator, raw: payload, headers: { "Content-Type": "application/octet-stream", "X-Canaveral-Path": "%2Fhome%2Ffixture.bin" } };
    const reply = await fetch(f.url, `/api/v1/machines/${machine}/files/upload`, options);
    assert.equal(reply.status, 200); assert.equal(reply.json().uploaded, payload.length); assert.deepEqual(captured, payload);
    revokeOnAck = true;
    const uncertain = await fetch(f.url, `/api/v1/machines/${machine}/files/upload`, { ...options, raw: Buffer.from("late") });
    assert.equal(uncertain.status, 503); assert.equal(uncertain.json().outcome, "unknown"); assert.equal(uncertain.json().retryable, false);
  } finally { await f.close(); }
});

test("inspection checks again after provider return; absent native transports fail closed", async () => {
  let inspect: () => void = () => {};
  const f = await fixture({ accessibility: () => { inspect(); return { nodes: [], source: "fixture" }; } });
  try {
    assert.equal((await fetch(f.url, `/api/v1/machines/${machine}/accessibility`, { token: operator })).status, 200);
    assert.equal((await fetch(f.url, `/api/v1/machines/${machine}/shells/${randomUUID()}/stream`, { token: operator })).status, 409);
    // Without a local display the desktop relays through the controller, and only for a same-origin cookie WebSocket.
    assert.equal((await fetch(f.url, `/api/v1/machines/${machine}/desktop`, { token: operator })).status, 403);
    inspect = () => { f.state.revoked = true; };
    const denied = await fetch(f.url, `/api/v1/machines/${machine}/accessibility`, { token: operator });
    assert.equal(denied.status, 401); assert.equal(denied.data.includes("nodes"), false);
  } finally { await f.close(); }
});

test("I/O wrappers fence late bytes and prevent display writes after revocation", async () => {
  let allowed = true, sends = 0;
  const authorized = async () => allowed;
  const reader = new AuthorizedReader({ read() { allowed = false; return Buffer.from("private"); } }, authorized);
  await assert.rejects(reader.read(10), /authorization ended/);
  allowed = true;
  const remote = new AuthorizedRemote({ recv() { allowed = false; return Buffer.from("private"); }, sendall() { sends++; } }, authorized);
  await assert.rejects(remote.recv(10), /authorization ended/); await assert.rejects(remote.sendall(Buffer.from("private")), /authorization ended/);
  const channel = new AuthorizedChannel({ sendBytes() { sends++; }, sendControl() { sends++; }, receive() { sends++; } }, authorized);
  await assert.rejects(channel.sendBytes(Buffer.from("private")), /authorization ended/);
  await assert.rejects(channel.sendControl({ private: true }), /authorization ended/);
  await assert.rejects(channel.receive(), /authorization ended/); assert.equal(sends, 0);
});

test("invalid upstream origins are rejected before reading assets", () => {
  for (const orchestratorUrl of ["http://remote-host:8765", "https://user:pass@example.com", "https://example.com/path", "https://example.com?", "file:///tmp/controller"]) {
    assert.throws(() => createDashboardServer({ orchestratorUrl }));
  }
});

test("download verifies before headers, holds the final block, and closes sources once", async () => {
  let verifyCount = 0, closes = 0, revokeAfterRead = false, changed = false;
  let revoke: () => void = () => {};
  const f = await fixture({ download: { check: () => true, open: () => ({
    size: 7,
    read() { if (revokeAfterRead) revoke(); return Buffer.from("private"); },
    verify() { verifyCount++; if (changed && verifyCount % 2 === 0) throw new Error("Source changed."); },
    close() { closes++; },
  }) } });
  revoke = () => { f.state.revoked = true; };
  const path = `/api/v1/machines/${machine}/files/download/` + Buffer.from(JSON.stringify({ path: "/home/fixture name.txt" })).toString("base64url");
  try {
    const ok = await fetch(f.url, path, { token: operator });
    assert.equal(ok.status, 200); assert.equal(ok.data.toString(), "private"); assert.equal(verifyCount, 2); assert.equal(closes, 1);
    assert.equal(ok.headers["content-disposition"], "attachment; filename*=UTF-8''fixture%20name.txt");
    changed = true;
    await assert.rejects(fetch(f.url, path, { token: operator }));
    assert.equal(verifyCount, 4); assert.equal(closes, 2);
    changed = false; revokeAfterRead = true;
    await assert.rejects(fetch(f.url, path, { token: operator }));
    assert.equal(closes, 3);
  } finally { await f.close(); }
});

test("empty downloads verify and reauthorize before delivering success headers", async () => {
  let opens = 0, verifies = 0, closes = 0;
  let revoke: () => void = () => {};
  const f = await fixture({ download: { check: () => true, open: () => {
    opens++; return { size: 0, read: () => { throw new Error("Empty source cannot be read."); }, verify() { verifies++; revoke(); }, close() { closes++; } };
  } } });
  const path = `/api/v1/machines/${machine}/files/download/` + Buffer.from(JSON.stringify({ path: "/empty" })).toString("base64url");
  try {
    assert.equal((await fetch(f.url, path, { token: operator })).status, 200);
    revoke = () => { f.state.revoked = true; };
    assert.equal((await fetch(f.url, path, { token: operator })).status, 401);
    assert.equal(opens, 2); assert.equal(verifies, 2); assert.equal(closes, 2);
  } finally { await f.close(); }
});

test("periodic reauthorization terminates a blocked upload without acknowledging success", async () => {
  let revoke: () => void = () => {};
  const f = await fixture({ upload: { check: () => true, write() {
    revoke(); return new Promise<never>(() => {});
  } } }, 5);
  revoke = () => { f.state.revoked = true; };
  try {
    const reply = await fetch(f.url, `/api/v1/machines/${machine}/files/upload`, { token: operator, raw: Buffer.from("private"), headers: { "X-Canaveral-Path": "/private" } });
    assert.equal(reply.status, 503); assert.equal(reply.json().outcome, "unknown");
    assert.ok(f.calls.filter(call => call.path.endsWith("/authorize")).length >= 3);
  } finally { await f.close(); }
});

test("image imports enforce admin checks and bounded metadata while streaming the raw file", async () => {
  let received = 0;
  const f = await fixture({ imageImport: { check: () => true, async write({ reader, size, metadata, hostId }) {
    assert.equal(hostId, host); assert.equal(metadata.name, "fixture");
    while (received < size) received += (await reader.read(65536)).length;
    return { imported: received };
  } } });
  try {
    const reply = await fetch(f.url, `/api/v1/hosts/${host}/images/import`, {
      token: operator, raw: Buffer.alloc(1024), headers: { "Content-Type": "application/octet-stream", "X-Canaveral-Image": encodeURIComponent(JSON.stringify({ name: "fixture" })) },
    });
    assert.equal(reply.status, 200); assert.equal(reply.json().imported, 1024);
    assert.equal((await fetch(f.url, `/api/v1/hosts/${host}/images/import`, { token: operator, raw: Buffer.alloc(1024), headers: { "Content-Type": "application/octet-stream", "X-Canaveral-Image": "%bad" } })).status, 400);
  } finally { await f.close(); }
});

test("idle attached WebSockets reauthorize and terminate on revocation; native transport remains injected", async () => {
  let attached = 0, cancellations = 0;
  const f = await fixture({ desktop: { check: () => true, attach({ socket, signal }) {
    attached++;
    socket.write("HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\r\n");
    return new Promise<void>(resolve => signal.addEventListener("abort", () => { cancellations++; resolve(); }, { once: true }));
  } } }, 5);
  try {
    await new Promise<void>((resolve, reject) => {
      const request = httpRequest(`${f.url}/api/v1/machines/${machine}/desktop`, { headers: {
        Authorization: `Bearer ${operator}`, Origin: f.url, Connection: "Upgrade", Upgrade: "websocket",
        "Sec-WebSocket-Version": "13", "Sec-WebSocket-Key": randomBytes(16).toString("base64"),
      } });
      request.on("error", reject);
      request.on("response", response => { response.resume(); reject(new Error(`Unexpected upgrade refusal: ${response.statusCode}`)); });
      request.on("upgrade", (_response, socket) => {
        f.state.revoked = true;
        socket.on("error", () => {}); socket.once("close", () => resolve()); socket.resume();
      });
      request.end();
    });
    assert.equal(attached, 1); assert.equal(cancellations, 1);
    assert.ok(f.calls.filter(call => call.path.endsWith("/authorize")).length >= 3);
  } finally { await f.close(); }
});

test("operational admin gateway keeps exact routes, cookie origin checks and upstream authority",async()=>{
  const f=await fixture();
  try {
    const cookie={Cookie:`canaveral_session=${session}`};
    for(const path of ["/api/v1/admin/system","/api/v1/admin/system/pages/1","/api/v1/admin/configuration","/api/v1/admin/configuration/pages/2","/api/v1/consumers",`/api/v1/resource-domains/${machine}`])assert.equal((await fetch(f.url,path,{headers:cookie})).status,200);
    for(const path of [`/api/v1/admin/leases/${machine}/release`,`/api/v1/admin/sessions/${machine}/close`,`/api/v1/admin/jobs/${machine}/cancel`,`/api/v1/admin/requests/${machine}/cancel`,`/api/v1/admin/applications/${machine}/revoke`]){
      assert.equal((await fetch(f.url,path,{body:{id:randomUUID()},headers:cookie})).status,403);
      assert.equal((await fetch(f.url,path,{body:{id:randomUUID()},headers:{...cookie,Origin:f.url}})).status,200);
    }
    for(const path of ["/api/v1/admin/arbitrary",`/api/v1/admin/leases/${machine}/renew`,`/api/v1/admin/operations/${machine}/cancel`])assert.equal((await fetch(f.url,path,{body:{},headers:{...cookie,Origin:f.url}})).status,404);
    assert.ok(f.calls.every(c=>c.origin===undefined&&c.cookie===undefined));
    f.state.revoked=true;assert.equal((await fetch(f.url,"/api/v1/admin/system",{headers:cookie})).status,401);
  }finally{await f.close();}
});

test("every API workspace action resolves to an allowed gateway route",async()=>{
  // Dynamic source import keeps the independent frontend catalog out of this
  // package's compilation while checking the shipped descriptor paths directly.
  const {apiActions,actionPath}=await import(new URL("../../../../dashboard/src/lib/api-workspace.ts",import.meta.url).href);
  const f=await fixture();
  try{
    for(const action of apiActions){
      const route="/api/v1/"+actionPath(action,action.identifier==="SHA-256" ? "a".repeat(64) : machine,foreignMachine);
      const response=await fetch(f.url,route,{...(action.method==="POST" ? {body:{id:randomUUID()}} : {}),token:operator});
      assert.notEqual(response.status,404,`${action.id}: ${action.method} ${route}`);
      assert.ok(f.calls.some(call=>call.path===route.slice(4)&&call.method===action.method),`forwarded ${action.id}`);
    }
  }finally{await f.close();}
});

test("preview routes require a live account and explicit application configuration", async () => {
  const f = await fixture();
  try {
    assert.equal((await fetch(f.url, "/api/v1/previews")).status, 401);
    assert.equal((await fetch(f.url, "/api/v1/previews", { token: session })).status, 503);
    assert.equal((await fetch(f.url, "/api/v1/previews", {body:{},headers:{Cookie:"canaveral_session="+session}})).status,403);
    for (const path of ["/api/v1/builds","/api/v1/builds/images","/api/v1/builds/"+machine,"/api/v1/builds/"+machine+"/artifact"]) {
      assert.equal((await fetch(f.url,path)).status,401);
      assert.equal((await fetch(f.url,path,{token:session})).status,503);
    }
    assert.equal((await fetch(f.url,"/api/v1/builds",{body:{},headers:{Cookie:"canaveral_session="+session}})).status,403);
    f.state.revoked = true;
    assert.equal((await fetch(f.url,"/api/v1/builds/"+machine+"/artifact",{token:session})).status,401);
    assert.equal((await fetch(f.url, "/api/v1/previews/"+randomUUID(), {method:"DELETE",token:session})).status,401);
    assert.ok(f.calls.every(c => c.path === "/v1/auth/session"));
  } finally { await f.close(); }
});

test("observability reads forward exactly their validated filters; every other query and route is refused", async t => {
  const seen: { method: string; path: string; token: string; origin: string | undefined; cookie: string | undefined }[] = [];
  const state = { csv: "text/csv; charset=utf-8", status: 200 };
  const remote = createServer((request, response) => {
    seen.push({ method: request.method!, path: request.url!, token: request.headers.authorization?.slice(7) ?? "", origin: request.headers.origin, cookie: request.headers.cookie });
    if (request.headers.authorization !== `Bearer ${session}`) { response.writeHead(401, { "Content-Type": "application/json" }); response.end(JSON.stringify({ error: "Credential rejected.", code: "unauthenticated" })); return; }
    if (state.status !== 200) { response.writeHead(state.status, { "Content-Type": "application/json" }); response.end(JSON.stringify({ error: "Credential scope does not permit this action.", code: "forbidden", retryable: false })); return; }
    if (new URL(request.url!, "http://upstream.invalid").searchParams.get("format") === "csv") { response.writeHead(200, { "Content-Type": state.csv }); response.end("group,key\r\napplication,=SUM(A1)\r\n"); return; }
    response.writeHead(200, { "Content-Type": "application/json" }); response.end(JSON.stringify({ ok: true }));
  });
  const upstream = await listen(remote);
  const dashboard = await startDashboard({ orchestratorUrl: upstream, listen: { host: "127.0.0.1", port: 0 } });
  t.after(async () => { await dashboard.close(); await close(remote); });
  const url = `http://127.0.0.1:${dashboard.address.port}`, cookie = { Cookie: `canaveral_session=${session}` };
  const get = (path: string, headers: Record<string, string> = cookie) => fetch(url, path, { headers });
  const forwarded = () => { const last = seen.at(-1)!, target = new URL(last.path, "http://upstream.invalid"); return { path: target.pathname, query: [...target.searchParams] }; };

  await t.test("the four read routes reach the controller with the session as a bearer credential", async () => {
    for (const path of ["/api/v1/admin/queue", "/api/v1/admin/events", "/api/v1/admin/events/kinds", "/api/v1/admin/usage"]) {
      seen.length = 0;
      assert.equal((await get(path)).status, 200, path);
      assert.deepEqual(seen.map(call => [call.method, call.path, call.token]), [["GET", path.slice(4), session]]);
    }
    assert.ok(seen.every(call => call.origin === undefined && call.cookie === undefined));
  });
  await t.test("event and usage filters are rebuilt from validated pairs", async () => {
    const application = randomUUID(), lease = randomUUID();
    assert.equal((await get(`/api/v1/admin/events?after=4812&limit=500&kind=lease.*&kind=host.offline&application=${application}&lease=${lease}&since=2026-11-21T09%3A14%3A03.512Z`)).status, 200);
    assert.deepEqual(forwarded(), { path: "/v1/admin/events", query: [["after", "4812"], ["limit", "500"], ["kind", "lease.*"], ["kind", "host.offline"], ["application", application], ["lease", lease], ["since", "2026-11-21T09:14:03.512Z"]] });
    assert.equal((await get(`/api/v1/admin/events?tail=100&host=${host}&machine=${machine}&request=${lease}`)).status, 200);
    assert.deepEqual(forwarded().query, [["tail", "100"], ["host", host], ["machine", machine], ["request", lease]]);
    assert.equal((await get(`/api/v1/admin/usage?from=2026-11-20T00%3A00%3A00Z&to=2026-11-21T00%3A00%3A00Z&groupBy=host&application=${application}`)).status, 200);
    assert.deepEqual(forwarded(), { path: "/v1/admin/usage", query: [["from", "2026-11-20T00:00:00Z"], ["to", "2026-11-21T00:00:00Z"], ["groupBy", "host"], ["application", application]] });
    const kinds = Array.from({ length: 32 }, (_, n) => `kind=lease.${"abcdefghijklmnopqrstuvwxyzabcdef"[n]}`).join("&");
    assert.equal((await get("/api/v1/admin/events?" + kinds)).status, 200);
    assert.equal(forwarded().query.length, 32);
  });
  await t.test("anything outside a route's list is refused before the controller is asked", async () => {
    seen.length = 0;
    const credential = randomBytes(32).toString("base64url"), id = randomUUID();
    for (const path of [
      // Unknown and credential-named parameters, and a credential in a known parameter.
      "/api/v1/admin/events?token=" + credential, "/api/v1/admin/events?access_token=" + credential, "/api/v1/admin/events?credential=" + credential,
      "/api/v1/admin/events?application=" + credential, "/api/v1/admin/events?lease=" + credential, "/api/v1/admin/usage?application=" + credential,
      "/api/v1/admin/events?kind=" + credential, "/api/v1/admin/events?follow=1", "/api/v1/admin/usage?own=1",
      // Repeats, malformed values and separators the controller would split.
      "/api/v1/admin/events?after=1&after=2", "/api/v1/admin/events?after=-1", "/api/v1/admin/events?after=1e3", "/api/v1/admin/events?limit=0", "/api/v1/admin/events?tail=1000",
      "/api/v1/admin/events?kind=lease.*,host.*", "/api/v1/admin/events?kind=lease", "/api/v1/admin/events?kind=Lease.Admitted", "/api/v1/admin/events?since=2026-11-21", "/api/v1/admin/events?since=yesterday",
      "/api/v1/admin/events?application=" + id.toUpperCase(), "/api/v1/admin/events?application=" + id + "&application=" + id, "/api/v1/admin/events?" + Array.from({ length: 33 }, () => "kind=lease.*").join("&"),
      "/api/v1/admin/usage?groupBy=owner", "/api/v1/admin/usage?format=xml", "/api/v1/admin/usage?from=2026-11-20", "/api/v1/admin/usage?from=2026-11-20T00%3A00%3A00%2B01%3A00", "/api/v1/admin/usage?groupBy=host&groupBy=application",
      "/api/v1/admin/events?after=1&" + "x".repeat(4096),
      // A query on a route that takes none, including the other new reads.
      "/api/v1/admin/queue?application=" + id, "/api/v1/admin/events/kinds?kind=lease.*", "/api/v1/admin/system?page=1", "/api/v1/machines?owner=" + id, "/api/v1/hosts?x", "/?after=1",
    ]) assert.equal((await get(path)).status, 400, path);
    // A query never rides on a mutation, including the cancel these pages use.
    assert.equal((await fetch(url, `/api/v1/admin/requests/${id}/cancel?applicationId=${id}`, { body: { id: randomUUID() }, headers: { ...cookie, Origin: url } })).status, 400);
    assert.equal((await fetch(url, "/api/v1/admin/events?after=1", { body: {}, headers: { ...cookie, Origin: url } })).status, 400);
    for (const path of [
      // The stream, alerts, diagnosis and the application views are not forwarded.
      "/api/v1/admin/events/stream", "/api/v1/admin/diagnosis", "/api/v1/admin/alerts/destinations", "/api/v1/admin/alerts/deliveries", "/api/v1/events", "/api/v1/events/stream", "/api/v1/usage",
      "/api/v1/admin/events/", "/api/v1/admin/events/kinds/lease", "/api/v1/admin/usage/csv", "/api/v1/admin/queue/0", "/api/v1/admin/events%3Fafter=1", `/api/v1/requests/${id}`, "/api/v1/requests", `/api/v1/leases/${id}`,
    ]) assert.equal((await get(path)).status, 404, path);
    for (const path of ["/api/v1/admin/queue", "/api/v1/admin/events", "/api/v1/admin/events/kinds", "/api/v1/admin/usage"]) {
      assert.equal((await fetch(url, path, { body: { id: randomUUID() }, headers: { ...cookie, Origin: url } })).status, 404, "POST " + path);
    }
    assert.deepEqual(seen, [], "no refused request reached the controller");
  });
  await t.test("the usage CSV is relayed as a download and only as CSV", async () => {
    const csv = await get("/api/v1/admin/usage?groupBy=application&format=csv");
    assert.equal(csv.status, 200);
    assert.equal(csv.headers["content-type"], "text/csv; charset=utf-8");
    assert.equal(csv.headers["content-disposition"], 'attachment; filename="canaveral-usage.csv"');
    assert.equal(csv.headers["x-content-type-options"], "nosniff"); assert.equal(csv.headers["cache-control"], "no-store");
    assert.equal(csv.data.toString(), "group,key\r\napplication,=SUM(A1)\r\n");
    assert.deepEqual(forwarded(), { path: "/v1/admin/usage", query: [["groupBy", "application"], ["format", "csv"]] });
    state.csv = "text/html";
    assert.equal((await get("/api/v1/admin/usage?format=csv")).status, 502);
    state.csv = "text/csv; charset=utf-8";
  });
  await t.test("a refusal by the controller is relayed without data, and no credential means no read", async () => {
    state.status = 403;
    for (const path of ["/api/v1/admin/queue", "/api/v1/admin/events?tail=10", "/api/v1/admin/events/kinds", "/api/v1/admin/usage", "/api/v1/admin/usage?format=csv"]) {
      const reply = await get(path);
      assert.equal(reply.status, 403, path);
      assert.deepEqual(reply.json(), { error: "Credential scope does not permit this action.", code: "forbidden", retryable: false });
    }
    state.status = 200; seen.length = 0;
    assert.equal((await get("/api/v1/admin/queue", {})).status, 401);
    assert.deepEqual(seen, []);
    const rejected = await get("/api/v1/admin/events?tail=10", { Cookie: `canaveral_session=${operator}` });
    assert.equal(rejected.status, 401);
    assert.match(String(rejected.headers["set-cookie"]), /Max-Age=0/);
    // A bearer credential and a session cookie together are refused, as on every route.
    assert.equal((await get("/api/v1/admin/usage", { ...cookie, Authorization: `Bearer ${session}` })).status, 400);
  });
});
