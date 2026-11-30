import { test } from 'node:test';
import assert from 'node:assert/strict';
import { createServer } from 'node:http';
import { once } from 'node:events';
import { randomBytes, randomUUID } from 'node:crypto';
import { mkdtempSync, realpathSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import type { AddressInfo } from 'node:net';
import { setImmediate } from 'node:timers/promises';
import { CliClient } from '../../src/account-cli.ts';
import { startController } from '../../src/main.ts';
import { startDashboard } from '../../src/dashboard.ts';
import { createGuestServer } from '../../src/guest/server.ts';
import { createLinuxServices } from '../../src/guest/linux-services.ts';
import { GuestAccess } from '../../src/guest/access.ts';
import { HostRunner } from '../../src/host.ts';
import { AndroidProvider } from '../../src/providers/android.ts';
import { androidFixture } from './mobile-provider-fixture.ts';
import type { ShellAdapter, RunOptions } from '../../src/providers/mobile.ts';

const key = () => randomBytes(32).toString('base64url');
const protocol = 'canaveral-session-v1';

function viewer(url: string, headers: Record<string, string>) {
  const socket = new WebSocket(url, { headers, protocols: [protocol] } as unknown as string[]);
  socket.binaryType = 'arraybuffer';
  const pending: Array<string | Buffer> = [];
  let signal = Promise.withResolvers<void>(), closed = false;
  socket.addEventListener('message', event => {
    pending.push(typeof event.data === 'string' ? event.data : Buffer.from(event.data as ArrayBuffer));
    signal.resolve();
  });
  const ended = new Promise<void>(resolve => socket.addEventListener('close', () => { closed = true; signal.resolve(); resolve(); }, { once: true }));
  return {
    socket, ended,
    opened: new Promise<boolean>(resolve => {
      socket.addEventListener('open', () => resolve(true), { once: true });
      socket.addEventListener('error', () => resolve(false), { once: true });
    }),
    async next() {
      while (!pending.length && !closed) { await signal.promise; signal = Promise.withResolvers(); }
      return pending.shift() ?? null;
    },
    send(action: string, args: Record<string, unknown>) { socket.send(JSON.stringify({ action, arguments: args })); },
  };
}

for (const os of ['linux', 'android'] as const) {
  test(`standalone dashboard attaches to an owned ${os} PTY, reconnects and revokes it`, { timeout: 20000 }, async (t) => {
    const root = realpathSync(mkdtempSync(join(tmpdir(), 'dashboard-terminals-'))), admin = key(), enroll = key();
    writeFileSync(join(root, 'admin'), admin, { mode: 0o600 });
    writeFileSync(join(root, 'enroll'), enroll, { mode: 0o600 });
    const controller = await startController({ statePath: join(root, 'controller.sqlite'), adminTokenFile: join(root, 'admin'),
      enrollmentTokenFile: join(root, 'enroll'), controllerId: randomUUID(), listen: { host: '127.0.0.1', port: 0 } });
    const origin = `http://127.0.0.1:${controller.address.port}`;
    const dashboard = await startDashboard({ orchestratorUrl: origin, listen: { host: '127.0.0.1', port: 0 } });
    const home = `http://127.0.0.1:${dashboard.address.port}`;
    const native = androidFixture({ after: cleanup => t.after(cleanup) }), machine = randomUUID();
    const resources = { cpu: 1, memoryMiB: 1024, diskGiB: 8 };
    const image = os === 'android' ? { ...native.image, minimum: resources } :
      { id: 'linux-guest', revision: '1', os, arch: 'arm64', mode: 'headless', minimum: resources, guestAccess: true, image: '/fixture/linux.img' };
    const opens: string[][] = [], texts: string[] = [], dimensions: number[][] = [];
    let closeCount = 0;
    const shells: ShellAdapter = { async open(argv) {
      opens.push([...argv]);
      let output = Buffer.alloc(0), exiting = false;
      return {
        async write(text) {
          texts.push(text);
          if (text === 'exit 7\n') exiting = true;
          else output = Buffer.concat([output, Buffer.from('result:' + text)]);
          return { written: Buffer.byteLength(text) };
        },
        async resize(rows, cols) { dimensions.push([rows, cols]); return { rows, cols }; },
        async read(offset) { return { offset: output.length, data: output.subarray(offset).toString('base64'), truncated: false, exited: exiting, exitCode: exiting ? 7 : null }; },
        async close() { closeCount++; },
      };
    } };

    const secret = key();
    const services = createLinuxServices({ stateDirectory: join(root, 'guest'), mode: 'headless', clock: () => 100,
      files: { openRoot: async () => assert.fail('files are not used') }, transport: { run: async () => assert.fail('no native commands') }, shells });
    const guest = createGuestServer({ token: secret, mode: 'headless', services });
    guest.listen(0, '127.0.0.1');
    await once(guest, 'listening');
    const access = new GuestAccess(async () => ({ port: (guest.address() as AddressInfo).port, credential: secret, authorized: () => true, close: async () => {} }));
    native.setName(`cvm-${machine}`);
    let executionChecks = 0;
    const runner = new HostRunner({ url: origin, name: 'terminal-test', stateDir: join(root, 'runner'), enrollmentToken: enroll,
      provider: os === 'android' ? 'android' : 'apple', storage: join(root, 'storage'), templates: [image], hostArch: 'arm64',
      ...(os === "android" ? { androidSDK: "/fixture/sdk" } : {}),

      capacity: { cpu: 4, memoryMiB: 8192, diskGiB: 32 }, pressure: { enabled: false } }, {
      platform: 'darwin', ...(os === 'linux' ? { guest: access } : {}),
      providerFactory: (config, state) => {
        if (os === 'linux') return {
          kind: 'apple', async check() { return {}; }, executionAllowed() { executionChecks++; },
          async reconcile(m) { return { state: m.desired, accessReady: true }; },
        };
        const provider = new AndroidProvider({ ...config, transport: { ...native.transport, shells, async spawn(argv: readonly string[], options: RunOptions & { log: string }) {
          const process = await native.transport.spawn!(argv, options);
          native.setDevices({ 'emulator-5554': 'device' });
          return process;
        } } }, state);
        const check = provider.executionAllowed.bind(provider);
        return Object.assign(provider, { check: async () => ({}), executionAllowed(m: Record<string, unknown>) { executionChecks++; check(m); } });
      },
    });
    t.after(async () => {
      try { await runner.close(); } finally {
        await new Promise<void>((resolve, reject) => guest.close(error => error ? reject(error) : resolve()));
        await services.close?.(); await dashboard.close(); await controller.close();
        rmSync(root, { recursive: true, force: true });
      }
    });
    await runner.initializeProviders(); await runner.connect(); await runner.checkEnvironment();
    const manager = new CliClient(origin, String((await new CliClient(origin, admin).request('POST', '/v1/auth/setup', { username: 'admin', password: key() })).token));
    const ownerId = randomUUID(), otherId = randomUUID();
    async function account(id: string, username: string) {
      await manager.request('POST', '/v1/users', { id, username });
      const invite = await manager.request('POST', `/v1/users/${id}/invite`, {});
      return String((await new CliClient(origin, '').request('POST', '/v1/auth/claim', { token: invite.token, password: key() })).token);
    }
    const owner = await account(ownerId, 'owner'), other = await account(otherId, 'other');
    const client = new CliClient(origin, owner), path = `machines/${machine}`;
    const cookie = { Cookie: 'canaveral_session=' + owner, Origin: home };
    const post = (suffix: string, body: unknown) => fetch(`${home}/api/v1/${path}/${suffix}`, {
      method: 'POST', headers: { ...cookie, 'Content-Type': 'application/json' }, body: JSON.stringify(body),
    });
    const pump = async () => { await runner.poll(); await runner.step(); await setImmediate(); };
    await client.request('POST', '/v1/machines', { id: machine, name: 'terminal-test', templateId: image.id, resources });
    while (!t.signal.aborted) {
      await pump();
      const inventory = await client.request('GET', '/v1/' + path);
      if ((inventory.capabilities as Record<string, unknown>).remoteTerminal) break;
    }
    const inventory = await (await fetch(`${home}/api/v1/${path}`, { headers: cookie })).json() as { capabilities: Record<string, unknown>; attachedFiles: boolean; attachedShell: boolean };
    assert.equal(inventory.attachedFiles, false);
    assert.equal(inventory.attachedShell, false);
    assert.equal(inventory.capabilities.remoteTerminal, true);
    delete runner.offer.remoteTerminal;
    await runner.poll();
    const unsupported = await post('terminal-sessions', { id: randomUUID() });
    assert.equal(unsupported.status, 409);
    assert.equal((await unsupported.json() as { code: string }).code, 'capability_unsupported');
    runner.offer.remoteTerminal = [os];
    await runner.poll();

    const id = randomUUID(), secondId = randomUUID();
    const streamURL = (id: string) => home.replace('http:', 'ws:') + `/api/v1/${path}/shells/${id}/stream`;
    async function attach(id: string) {
      const stream = viewer(streamURL(id), cookie);
      assert.equal(await stream.opened, true);
      while (!t.signal.aborted) {
        await pump();
        if ((await client.request('GET', `/v1/${path}/terminal-sessions/${id}`)).state === 'ready') break;
      }
      const ready = JSON.parse(String(await stream.next()));
      assert.equal(ready.capability, 'pty'); assert.equal(ready.sessionId, id);
      return stream;
    }
    assert.equal((await post('terminal-sessions', { id })).status, 201);
    for (const headers of [
      { Cookie: 'canaveral_session=' + other, Origin: home },
      { Cookie: cookie.Cookie, Origin: 'http://example.invalid' },
      { Cookie: cookie.Cookie },
      { Authorization: 'Bearer ' + owner, Origin: home },
    ]) {
      const refused = viewer(streamURL(id), headers);
      assert.equal(await refused.opened, false);
      await refused.ended;
    }
    assert.equal(opens.length, 0);
    const a = await attach(id);
    const beforeChecks = executionChecks;
    a.send('shell-resize', { rows: 40, cols: 100 });
    a.send('shell-write', { text: 'echo fixture\n' });
    assert.deepEqual(await a.next(), Buffer.from('result:echo fixture\n'));
    assert.deepEqual(dimensions.at(-1), [40, 100]);
    assert.ok(executionChecks > beforeChecks);
    assert.equal(opens.length, 1);

    const previous = await client.request('GET', `/v1/${path}/terminal-sessions/${id}`);
    a.socket.close(); await a.ended;
    while (!t.signal.aborted) {
      const info = await client.request('GET', `/v1/${path}/terminal-sessions/${id}`);
      if (info.state === 'detached') break;
      await setImmediate();
    }
    const resumed = await post(`terminal-sessions/${id}/reconnect`, {});
    assert.equal(resumed.status, 200);
    assert.notEqual((await resumed.json() as { generation: string }).generation, previous.generation);
    const b = await attach(id);
    assert.deepEqual(await b.next(), Buffer.from('result:echo fixture\n'));
    assert.deepEqual(texts, ['echo fixture\n']);
    assert.equal(opens.length, 1, 'reconnect addresses the still-running PTY');

    assert.equal((await post('terminal-sessions', { id: secondId })).status, 201);
    const c = await attach(secondId);
    c.send('shell-write', { text: 'exit 7\n' });
    assert.deepEqual(JSON.parse(String(await c.next())), { type: 'exited', exitCode: 7 });
    c.socket.close(); await c.ended;
    assert.equal(opens.length, 2);
    if (os === 'android') await manager.request('POST', `/v1/users/${ownerId}/update`, { status: 'disabled' });
    else assert.equal((await fetch(home + '/api/v1/auth/logout', { method: 'POST', headers: { ...cookie, 'Content-Type': 'application/json' }, body: '{}' })).status, 200);
    await b.ended;
    while (closeCount < 2 && !t.signal.aborted) await pump();
    assert.equal(b.socket.readyState, WebSocket.CLOSED);
    assert.deepEqual(texts, ['echo fixture\n', 'exit 7\n']);
  });
}

test('a controller without terminal routes returns the stable capability refusal', { timeout: 10000 }, async t => {
  const machineId = randomUUID();
  let terminalRequests = 0;
  const controller = createServer((request, response) => {
    response.setHeader('Content-Type', 'application/json');
    if (request.url === '/v1/machines/' + machineId + '/authorize') {
      response.end(JSON.stringify({ authorized: true, machineId, action: 'access' }));
    } else if (request.url === '/v1/machines/' + machineId) {
      response.end(JSON.stringify({ id: machineId, template: { mode: 'headless' }, capabilities: { shell: true } }));
    } else {
      terminalRequests++;
      response.statusCode = 404;
      response.end(JSON.stringify({ error: 'Unknown endpoint.', code: 'not_found' }));
    }
  });
  controller.listen(0, '127.0.0.1'); await once(controller, 'listening');
  const origin = 'http://127.0.0.1:' + (controller.address() as AddressInfo).port;
  const dashboard = await startDashboard({ orchestratorUrl: origin, listen: { host: '127.0.0.1', port: 0 } });
  t.after(async () => { await dashboard.close(); await new Promise<void>(resolve => controller.close(() => resolve())); });
  const home = 'http://127.0.0.1:' + dashboard.address.port;
  const response = await fetch(`${home}/api/v1/machines/${machineId}/terminal-sessions`, {
    method: 'POST',
    headers: { Cookie: 'canaveral_session=' + key(), Origin: home, 'Content-Type': 'application/json' },
    body: JSON.stringify({ id: randomUUID() }),
  });
  assert.equal(response.status, 409);
  assert.equal((await response.json() as { code: string }).code, 'capability_unsupported');
  assert.equal(terminalRequests, 1);
});
