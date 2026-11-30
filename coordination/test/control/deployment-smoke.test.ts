import test, { type TestContext } from 'node:test';
import assert from 'node:assert/strict';
import { execFile, execFileSync } from 'node:child_process';
import { randomBytes, randomUUID } from 'node:crypto';
import { readFileSync, writeFileSync } from 'node:fs';
import { request } from 'node:http';
import { createServer } from 'node:https';
import { connect, type AddressInfo } from 'node:net';
import { join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { promisify } from 'node:util';
import type { Duplex } from 'node:stream';
import { CliClient } from '../../src/account-cli.ts';
import { encodePng } from '../../src/visual-sdk.ts';
import { harness, skip, until } from './android-fixture.ts';
import { desktopFixture } from './desktop-fixture.ts';

const exec = promisify(execFile);
const script = fileURLToPath(new URL('../../../../script/smoke.mjs', import.meta.url));

async function smoke(url: string, tokenFile: string, template: string, options: {
  seconds?: number; extraCa?: string; defaultCa?: string;
} = {}) {
  let code = 0, stdout: string, stderr: string;
  try {
    ({ stdout, stderr } = await exec(process.execPath, [script, '--url', url, '--token-file', tokenFile,
      '--template', template, '--timeout-seconds', String(options.seconds ?? 30), '--json',
      ...(options.extraCa ? ['--ca-file', options.extraCa] : []),
    ], { timeout: 60_000, env: { ...process.env, ...(options.defaultCa ? { NODE_EXTRA_CA_CERTS: options.defaultCa } : {}) } }));
  } catch (error) {
    const result = error as { code?: number; stdout: string; stderr: string };
    assert.equal(typeof result.code, 'number', 'expected a normal exit');
    code = result.code!;
    ({ stdout, stderr } = result);
  }
  const token = readFileSync(tokenFile, 'utf8').trim();
  assert.ok(!stdout.includes(token) && !stderr.includes(token), 'credential is absent from command output');
  assert.equal(stderr, '');
  return { code, evidence: JSON.parse(stdout) };
}

/** Terminate TLS in front of the real fixture controller. Faults are applied to
 * one reply only, so cleanup can replay the original mutation through the proxy. */
async function controllerProxy(t: TestContext, url: string, root: string) {
  function certificate(name: string) {
    const cert = join(root, name + '.crt'), key = join(root, name + '.key');
    execFileSync('openssl', ['req', '-x509', '-newkey', 'rsa:2048', '-nodes', '-days', '1',
      '-keyout', key, '-out', cert, '-subj', '/CN=' + name, '-addext', 'subjectAltName=IP:127.0.0.1'],
    { stdio: 'ignore' });
    return { cert, key };
  }
  const serverCert = certificate('controller-ca'), extra = certificate('unrelated-ca');
  const faults = { create: false, upgrade: false };
  const upgrades = new Set<Duplex>();
  const server = createServer({ cert: readFileSync(serverCert.cert), key: readFileSync(serverCert.key) }, (req, res) => {
    const stall = faults.create && req.method === 'POST' && req.url === '/v1/machines';
    if (stall) faults.create = false;
    const upstream = request(new URL(req.url!, url), { method: req.method, headers: req.headers }, response => {
      if (stall) {
        // Commit creation, but leave the response unconfirmed on the client.
        response.resume();
        return;
      }
      res.writeHead(response.statusCode!, response.headers);
      response.pipe(res);
    });
    upstream.on('error', () => res.destroy());
    req.pipe(upstream);
  });
  server.on('upgrade', (req, socket, head) => {
    upgrades.add(socket);
    socket.on('close', () => upgrades.delete(socket));
    socket.on('error', () => socket.destroy());
    if (faults.upgrade) { faults.upgrade = false; return; }
    const upstream = connect(Number(new URL(url).port), '127.0.0.1');
    upstream.on('error', () => socket.destroy());
    socket.on('close', () => upstream.destroy());
    const headers = [];
    for (let i = 0; i < req.rawHeaders.length; i += 2) headers.push(req.rawHeaders[i] + ': ' + req.rawHeaders[i + 1]);
    upstream.write(['GET ' + req.url + ' HTTP/1.1', ...headers, '', ''].join('\r\n'));
    upstream.write(head);
    socket.pipe(upstream).pipe(socket);
  });
  await new Promise<void>(resolve => server.listen(0, '127.0.0.1', resolve));
  t.after(() => {
    for (const socket of upgrades) socket.destroy();
    server.closeAllConnections();
    return new Promise<void>(resolve => server.close(() => resolve()));
  });
  return { url: 'https://127.0.0.1:' + (server.address() as AddressInfo).port, faults,
    ca: { defaultCa: serverCert.cert, extraCa: extra.cert } };
}

test('deployment smoke proves Android and Apple desktop lifecycle through account credentials', { skip, timeout: 90_000 }, async t => {
  let closeDesktop: (() => Promise<void>) | undefined;
  t.after(async () => { await closeDesktop?.(); });
  const rgb = Buffer.alloc(96 * 128 * 3);
  rgb.fill(100, rgb.length / 2);
  const image = encodePng(96, 128, rgb);
  const device = { screenshot: image };
  const android = await harness(t, 1, device);
  const apple = await desktopFixture(android.url, android.root, readFileSync(join(android.root, 'enroll'), 'utf8'), true);
  closeDesktop = apple.close;
  const password = randomBytes(20).toString('hex');
  const admin = new CliClient(android.url, android.admin);
  const manager = new CliClient(android.url, String((await admin.request('POST', '/v1/auth/setup', { username: 'admin', password })).token));
  const user = await manager.request('POST', '/v1/users', { id: randomUUID(), username: 'smoke-owner' });
  const invite = await manager.request('POST', '/v1/users/' + user.id + '/invite', {});
  const guest = new CliClient(android.url, '');
  const session = String((await guest.request('POST', '/v1/auth/claim', { token: invite.token, password })).token);
  const mint = await new CliClient(android.url, session).request('POST', '/v1/auth/tokens', {
    id: randomUUID(), name: 'smoke', scopes: ['machines:read', 'machines:write', 'machines:access'],
  });
  const tokenFile = join(android.root, 'smoke.token');
  writeFileSync(tokenFile, String(mint.token), { mode: 0o600 });
  const owner = new CliClient(android.url, String(mint.token));
  const neighbor = randomUUID();
  await owner.request('POST', '/v1/machines', { id: neighbor, name: 'smoke-existing-workload', templateId: apple.headless.id });
  await until(async () => (await owner.request('GET', '/v1/machines/' + neighbor)).ready === true, 'existing workload ready');
  const reservations = async () => ((await admin.request('GET', '/v1/hosts')).hosts as Array<{ id: string; reserved: unknown }>)
    .map(({ id, reserved }) => ({ id, reserved }));
  const before = await reservations();

  async function assertClean(evidence: { machineId: string; cleanup: Record<string, unknown> }) {
    assert.equal(evidence.cleanup.state, 'confirmed');
    assert.equal(evidence.cleanup.stopped, true);
    const machines = (await owner.request('GET', '/v1/machines')).machines as Array<{ id: string; observed: string }>;
    assert.deepEqual(machines.map(m => [m.id, m.observed]), [[neighbor, 'running']]);
    assert.deepEqual(await reservations(), before);
  }

  const phone = await smoke(android.url, tokenFile, String(android.image.id));
  assert.equal(phone.code, 0, JSON.stringify(phone.evidence));
  assert.deepEqual(phone.evidence.probe, {
    kind: 'android', before: { width: 96, height: 128, bytes: image.length },
    key: 'KEYCODE_HOME', after: { width: 96, height: 128, bytes: image.length },
  });
  const adb = [...android.counters.entries()].filter(([key]) => key.includes("'keyevent'"));
  assert.match(adb[0]?.[0] ?? '', /shell 'input' 'keyevent' 'KEYCODE_HOME'$/);
  assert.deepEqual(adb.map(([, count]) => count), [1]);
  await assertClean(phone.evidence);

  const proxy = await controllerProxy(t, android.url, android.root);
  const desktop = await smoke(proxy.url, tokenFile, String(apple.image.id), proxy.ca);
  assert.equal(desktop.code, 0, JSON.stringify(desktop.evidence));
  assert.equal(desktop.evidence.probe.kind, 'desktop');
  assert.deepEqual([desktop.evidence.probe.frame.width, desktop.evidence.probe.frame.height], [96, 80]);
  assert.equal(apple.displays[0]!.frames, 2, 'a uniform startup frame must be retried');
  const keyEvents = apple.displays[0]!.input.filter(bytes => bytes[0] === 4);
  assert.deepEqual(keyEvents.map(bytes => [bytes[1], bytes.readUInt32BE(4)]), [[1, 0xffe1], [0, 0xffe1]]);
  assert.ok(apple.removed.has(desktop.evidence.machineId));
  await assertClean(desktop.evidence);

  const headless = await smoke(android.url, tokenFile, String(apple.headless.id));
  assert.equal(headless.code, 0, JSON.stringify(headless.evidence));
  assert.deepEqual(headless.evidence.probe, { kind: 'readiness', ready: true });
  await assertClean(headless.evidence);

  device.screenshot = encodePng(96, 128, Buffer.alloc(rgb.length));
  const failure = await smoke(android.url, tokenFile, String(android.image.id));
  assert.equal(failure.code, 1, JSON.stringify(failure.evidence));
  assert.equal(failure.evidence.failure.phase, 'probe');
  assert.match(failure.evidence.failure.message, /only one color/);
  await assertClean(failure.evidence);

  const adminToken = await manager.request('POST', '/v1/auth/tokens', {
    id: randomUUID(), name: 'smoke-admin-account', scopes: ['machines:read', 'machines:write', 'machines:access'],
  });
  const adminFile = join(android.root, 'smoke-admin.token');
  writeFileSync(adminFile, String(adminToken.token), { mode: 0o600 });
  const adminRun = await smoke(android.url, adminFile, String(apple.headless.id));
  assert.equal(adminRun.code, 0, JSON.stringify(adminRun.evidence));
  await assertClean(adminRun.evidence);

  const operator = await smoke(android.url, join(android.root, 'admin'), String(apple.headless.id));
  assert.equal(operator.code, 1, JSON.stringify(operator.evidence));
  assert.match(operator.evidence.failure.message, /no account owner/);
  assert.ok(apple.removed.has(operator.evidence.machineId));
  await assertClean(operator.evidence);

  proxy.faults.create = true;
  const createTimeout = await smoke(proxy.url, tokenFile, String(apple.headless.id), proxy.ca);
  assert.equal(createTimeout.code, 1, JSON.stringify(createTimeout.evidence));
  assert.deepEqual(createTimeout.evidence.failure, {
    phase: 'create', operation: 'machine creation', code: 'timeout', message: 'Timed out waiting for machine creation.',
  });
  assert.equal(createTimeout.evidence.machineId, createTimeout.evidence.requestId);
  await assertClean(createTimeout.evidence);

  proxy.faults.upgrade = true;
  const attachTimeout = await smoke(proxy.url, tokenFile, String(apple.image.id), { ...proxy.ca, seconds: 12 });
  assert.equal(attachTimeout.code, 1, JSON.stringify(attachTimeout.evidence));
  assert.deepEqual(attachTimeout.evidence.failure, {
    phase: 'probe', operation: 'owner display attachment', code: 'timeout',
    message: 'Timed out waiting for owner display attachment.',
  });
  assert.equal(proxy.faults.upgrade, false, 'the proxy withheld the upgrade');
  await assertClean(attachTimeout.evidence);
});

test('deployment smoke rejects HTTP and TLS diagnostics before opening the credential file', async () => {
  for (const diagnostic of [{ NODE_DEBUG: 'http' }, { NODE_DEBUG: 'fs,TL*' }, { NODE_DEBUG_NATIVE: 'TLS' },
    { SSLKEYLOGFILE: '/unused' }, { NODE_OPTIONS: '--trace-tls' }]) {
    await assert.rejects(exec(process.execPath, [script, '--url', 'http://127.0.0.1:1',
      '--token-file', '/missing/smoke-credential', '--template', 'fixture'],
    { env: { ...process.env, ...diagnostic } }), (error: unknown) => {
      const result = error as { code: number; stdout: string; stderr: string };
      assert.equal(result.code, 2);
      assert.equal(result.stdout, '');
      assert.match(result.stderr, /Disable Node HTTP or TLS diagnostics/);
      return true;
    });
  }
});

test('deployment smoke help explains token scopes and operator cleanup', async () => {
  const { stdout, stderr } = await exec(process.execPath, [script, '--help']);
  assert.equal(stderr, '');
  assert.match(stdout, /machines:read, machines:write and machines:access/);
  assert.match(stdout, /administrator's personal token works/);
  assert.match(stdout, /unowned, administrator-only machine/);
  assert.match(stdout, /--keep-on-failure, the\s+command leaves that machine for an administrator to remove/);
});

test('deployment smoke distinguishes invalid arguments', async () => {
  await assert.rejects(exec(process.execPath, [script, '--unknown']), (error: unknown) => {
    const result = error as { code: number; stderr: string };
    assert.equal(result.code, 2);
    assert.match(result.stderr, /--token-file/);
    return true;
  });
});
