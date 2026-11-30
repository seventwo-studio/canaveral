import test from 'node:test';
import assert from 'node:assert/strict';
import { execFile } from 'node:child_process';
import { randomBytes, randomUUID } from 'node:crypto';
import { readFileSync, writeFileSync } from 'node:fs';
import { join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { promisify } from 'node:util';
import { CliClient } from '../../src/account-cli.ts';
import { encodePng } from '../../src/visual-sdk.ts';
import { harness, skip, until } from './android-fixture.ts';
import { desktopFixture } from './desktop-fixture.ts';

const exec = promisify(execFile);
const script = fileURLToPath(new URL('../../../../script/smoke.mjs', import.meta.url));

async function smoke(url: string, tokenFile: string, template: string, seconds = 30) {
  let code = 0, stdout: string, stderr: string;
  try {
    ({ stdout, stderr } = await exec(process.execPath, [script, '--url', url, '--token-file', tokenFile,
      '--template', template, '--timeout-seconds', String(seconds), '--json'], { timeout: 45_000 }));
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

test('deployment smoke proves Android and Apple desktop lifecycle through account credentials', { skip, timeout: 90_000 }, async t => {
  let closeDesktop: (() => Promise<void>) | undefined;
  t.after(async () => { await closeDesktop?.(); });
  const rgb = Buffer.alloc(96 * 128 * 3);
  rgb.fill(100, rgb.length / 2);
  const image = encodePng(96, 128, rgb);
  const android = await harness(t, 1, { screenshot: image });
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
  await owner.request('POST', '/v1/machines', { id: neighbor, name: 'existing workload', templateId: apple.headless.id });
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

  const desktop = await smoke(android.url, tokenFile, String(apple.image.id));
  assert.equal(desktop.code, 0, JSON.stringify(desktop.evidence));
  assert.equal(desktop.evidence.probe.kind, 'desktop');
  assert.deepEqual([desktop.evidence.probe.frame.width, desktop.evidence.probe.frame.height], [96, 80]);
  const keyEvents = apple.displays[0]!.input.filter(bytes => bytes[0] === 4);
  assert.deepEqual(keyEvents.map(bytes => [bytes[1], bytes.readUInt32BE(4)]), [[1, 0xffe1], [0, 0xffe1]]);
  assert.ok(apple.removed.has(desktop.evidence.machineId));
  await assertClean(desktop.evidence);

  const headless = await smoke(android.url, tokenFile, String(apple.headless.id));
  assert.equal(headless.code, 0, JSON.stringify(headless.evidence));
  assert.deepEqual(headless.evidence.probe, { kind: 'readiness', ready: true });
  await assertClean(headless.evidence);

  const failure = await smoke(android.url, tokenFile, String(apple.stalled.id), 3);
  assert.equal(failure.code, 1, JSON.stringify(failure.evidence));
  assert.equal(failure.evidence.failure.phase, 'ready');
  assert.match(failure.evidence.failure.message, /guest connection pending/);
  assert.ok(apple.removed.has(failure.evidence.machineId));
  await assertClean(failure.evidence);

  const adminRun = await smoke(android.url, join(android.root, 'admin'), String(apple.image.id));
  assert.equal(adminRun.code, 1, JSON.stringify(adminRun.evidence));
  assert.equal(adminRun.evidence.machineId, null);
  assert.match(adminRun.evidence.failure.message, /without administrator access/);
  assert.deepEqual(await reservations(), before);
});

test('deployment smoke distinguishes invalid arguments', async () => {
  await assert.rejects(exec(process.execPath, [script, '--unknown']), (error: unknown) => {
    const result = error as { code: number; stderr: string };
    assert.equal(result.code, 2);
    assert.match(result.stderr, /--token-file/);
    return true;
  });
});
