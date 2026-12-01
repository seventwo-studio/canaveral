import test from 'node:test';
import { DatabaseSync } from 'node:sqlite';
import type { TestContext } from 'node:test';
import assert from 'node:assert/strict';
import { createHash, randomBytes, randomUUID } from 'node:crypto';
import { existsSync, mkdirSync, mkdtempSync, realpathSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { CliClient } from '../../src/account-cli.ts';
import { startController } from '../../src/main.ts';
import { HostRunner } from '../../src/host.ts';
import type { HostConfig } from '../../src/host.ts';
import { MobileProvider, markCaptureNotRunning } from '../../src/providers/mobile.ts';
import type { Authorized, DeviceRequest, NativePipe, RecordValue } from '../../src/providers/mobile.ts';
import { MachineLiveClient, MobileVideoClient } from '../../src/sdk/video.ts';
import { object, ServiceError } from '../../src/errors.ts';
import { ControlClient } from '../../src/control/client.ts';
import type { ControlCommand } from '../../src/control/client.ts';
import { SessionConnection } from '../../src/host/session-connection.ts';
import { CaptureJournals } from '../../src/capture-journals.ts';
import { readRecord, saveRecord } from '../../src/runtime-process.ts';

function box(type: string, body = Buffer.alloc(0)): Buffer { const header = Buffer.alloc(8); header.writeUInt32BE(8 + body.length); header.write(type, 4); return Buffer.concat([header, body]); }
// Container envelopes prove transport/accounting only; these are not decodable video frames.
const mp4 = Buffer.concat([box('ftyp', Buffer.from('isom0000')), box('moov'), box('moof'), box('mdat', Buffer.from('fixture encoded video'))]);

/** Real controller, broker, HostRunner and SDK; no installed mobile or encoder executable runs. */
async function fixture(t: TestContext, preflight?: () => Promise<void>, peer?: 'legacy-controller' | 'legacy-runner') {
  const root = realpathSync(mkdtempSync(join(tmpdir(), 'mobile-video-runner-'))), admin = randomBytes(32).toString('base64url'), enrollment = randomBytes(32).toString('base64url');
  const adminFile = join(root, 'admin.token'), enrollmentFile = join(root, 'enrollment.token');
  writeFileSync(adminFile, admin, { mode: 0o600 }); writeFileSync(enrollmentFile, enrollment, { mode: 0o600 });
  const controllerConfig = { statePath: join(root, 'controller.sqlite'), adminTokenFile: adminFile, enrollmentTokenFile: enrollmentFile,
    controllerId: randomUUID(), listen: { host: '127.0.0.1', port: 0 } };
  let controller = await startController(controllerConfig);
  let runner: HostRunner | undefined, release!: () => void;
  const gate = new Promise<void>(resolve => { release = resolve; });
  const opened = Promise.withResolvers<void>();
  t.after(async () => { release(); await runner?.close(); await controller.close(); rmSync(root, { recursive: true, force: true }); });
  const url = `http://127.0.0.1:${controller.address.port}`, client = new CliClient(url, admin), videoApi = new MobileVideoClient({ baseUrl: url, credential: admin, allowLoopbackHttp: true });
  const image: RecordValue = { id: 'android-video-fixture', revision: '1', os: 'android', arch: 'arm64', mode: 'device', minimum: { cpu: 1, memoryMiB: 1024, diskGiB: 4 },
    device: { systemImage: 'system-images;android-35;google_apis;arm64-v8a', profile: 'pixel_8' } };
  const config: HostConfig = { url, stateDir: join(root, 'runner'), enrollmentToken: enrollment, name: 'portable-video-runner', provider: 'android',
    storage: join(root, 'devices'), videoEncoder: '/fixture/ffmpeg', templates: [image], capacity: { cpu: 4, memoryMiB: 8192, diskGiB: 32 }, pollIntervalSeconds: .25, concurrency: 3 };
  const raw = Buffer.from([0, 0, 0, 1, 0x65, 4, 5, 6]), encoderInput: Buffer[] = [];
  let captures = 0, taps = 0, sourceClosed = 0, encoderClosed = 0;
  class FixtureMobile extends MobileProvider {
    override readonly kind = 'android';
    async check() { return { ready: true, nativeAcceptance: false }; }
    async reconcile(machine: RecordValue) { return { state: machine.desired }; }
    override async control(_machine: RecordValue, _image: RecordValue, _folder: string, request: DeviceRequest) {
      assert.equal(request.action, 'tap'); taps++; return { output: 'tap dispatched' };
    }
    async openVideo(_machine: RecordValue, _image: RecordValue, _folder: string, options: { fps: number; durationSeconds: number; bitRate: number }, check: Authorized, _cleanupCheck?: Authorized, beforeDispatch?: () => Promise<void>): Promise<NativePipe> {
      assert.deepEqual(options, { fps: 30, durationSeconds: 1, bitRate: 4_000_000 });
      await preflight?.();
      await beforeDispatch?.().catch(error => { throw markCaptureNotRunning(error); });
      assert.ok(await check()); captures++; opened.resolve();
      let read = false, closed = false;
      return { async read() { await gate; if (read) return Buffer.alloc(0); read = true; return raw; }, async wait() { return 0; },
        async write() { throw new Error('No video source input'); }, async end() { throw new Error('No source EOF injection'); },
        async close() { if (!closed) { closed = true; sourceClosed++; } release(); } };
    }
    override async pipe(argv: readonly string[]): Promise<NativePipe> {
      assert.equal(argv[0], '/fixture/ffmpeg'); assert.ok(argv.includes('libx264')); assert.deepEqual(argv.slice(-3), ['-f', 'mp4', 'pipe:1']);
      let end!: () => void, cursor = 0, closed = false;
      const ended = new Promise<void>(resolve => { end = resolve; });
      return { async read(maximum) { await ended; const bytes = mp4.subarray(cursor, cursor + Math.min(maximum, 7)); cursor += bytes.length; return bytes; },
        async write(data) { const count = Math.min(data.length, 3); encoderInput.push(Buffer.from(data.subarray(0, count))); return count; },
        async end() { end(); }, async wait() { return 0; }, async close() { if (!closed) { closed = true; encoderClosed++; } end(); } };
    }
  }
  const legacyClock = peer === 'legacy-controller';
  let wall = Date.now() / 1000;
  const clock = { suspendAware: true, now: () => performance.now() / 1000, wall: () => legacyClock ? wall : Date.now() / 1000 };
  const makeRunner = () => {
    const configured = new HostRunner(config, { clock, providerFactory: (settings, state) => new FixtureMobile({ ...settings,
      transport: { run: async () => { throw new Error('Native SDK execution is forbidden in this fixture.'); }, elapsed: clock.now } }, state) });
    if (peer) {
      const send = configured.transport.request.bind(configured.transport);
      t.mock.method(configured.transport, 'request', async (...args: Parameters<typeof send>) => {
        if (args[1].endsWith('/heartbeat')) {
          // v0.7.1 host.ts sends no inventory; its controller ignores the new field
          // and sends neither a recovery response nor a dispatch capability.
          const { captureJournals: _inventory, ...legacyBody } = args[2];
          const reply = await send(args[0], args[1], legacyBody, args[3], args[4]);
          if (peer === 'legacy-runner') return reply;
          const { captureDispatch: _dispatch, captureRecovery: _recovery, captureJournalAcknowledged: _acknowledged,
            videoSessions, liveViews, ...legacyReply } = reply;
          return { ...legacyReply,
            videoSessions: (videoSessions as RecordValue[]).map(({ hostAttached: _attached, ...session }) => session),
            liveViews: (liveViews as RecordValue[]).map(({ captureHostAttached: _attached, ...view }) => view),
          };
        }
        if (peer === 'legacy-controller') {
          if (args[1].endsWith('/dispatch')) throw new ServiceError('Unknown endpoint.', 404);
          if (args[1].endsWith('/finish') && Object.hasOwn(args[2], 'prepareFinish')) {
            throw new ServiceError('Mobile video session rejected.', 400);
          }
        }
        return send(...args);
      });
    }
    return configured;
  };
  runner = makeRunner();
  await runner.initializeProviders(); await runner.connect(); await runner.checkEnvironment(); await runner.poll();
  const hostId = runner.identity!.id, machineId = randomUUID();
  await client.request('POST', '/v1/machines', { id: machineId, name: 'video-phone', templateId: image.id, resources: image.minimum });
  async function eventually(predicate: () => boolean | Promise<boolean>) {
    const deadline = performance.now() + 5000;
    while (!await predicate() && performance.now() < deadline) await new Promise(resolve => setTimeout(resolve, 10));
    assert.ok(await predicate(), 'fixture work did not complete');
  }
  await runner.poll(); await runner.step(); await eventually(() => runner!.reports.get(machineId)?.state === 'running'); await runner.poll();
  const status = async () => ((await client.request('GET', '/v1/hosts')).hosts as RecordValue[]).find(host => host.id === hostId)!;
  const reservedCpu = async () => Number(object((await status()).reserved).cpu);
  const clear = `/v1/hosts/${hostId}/capture-recovery/clear`;
  const mark = (path: string) => {
    const directory = join(config.stateDir, 'work', 'video');
    mkdirSync(directory, { recursive: true });
    writeFileSync(join(directory, path), '{');
  };
  const request = { fps: 30, durationSeconds: 1, bitRate: 4_000_000 };
  return { url, admin, controllerConfig, hostId, config, client, videoApi, machineId, status, clear, mark, request, eventually, reservedCpu, encoderInput, release, raw, opened: opened.promise,
    advanceWall(seconds: number) { wall += seconds; },
    useCurrentController() { peer = undefined; },
    get runner() { return runner!; }, get captures() { return captures; }, get taps() { return taps; },
    get sourceClosed() { return sourceClosed; }, get encoderClosed() { return encoderClosed; },
    async restartController() {
      const port = controller.address.port;
      await controller.close();
      controller = await startController({ ...controllerConfig, listen: { host: '127.0.0.1', port } });
    },
    async restart(afterClose?: () => void) { await runner!.close(); afterClose?.(); runner = makeRunner(); await runner.initializeProviders(); await runner.connect(); await runner.poll(); await runner.step(); },
  };
}

test('runner streams owned video through the real broker without blocking input or replaying capture', { timeout: 30000 }, async t => {
  const f = await fixture(t), { client, videoApi, machineId, config, eventually, reservedCpu, release, encoderInput, raw } = f;
  let runner = f.runner;
  const request = { ...f.request, id: randomUUID() }, initialCpu = await reservedCpu(), session = await videoApi.create(machineId, request);
  assert.equal(await reservedCpu(), initialCpu + 1);
  const connecting = videoApi.connect(session, { timeoutMs: 5000 });
  await runner.poll(); await runner.step(); const video = await connecting;
  await eventually(() => f.captures === 1);
  assert.equal(readRecord(join(config.stateDir, 'work', 'video', `${machineId}.${session.id}.json`)).state, 'started');
  const acknowledge = video.connection.sendControl.bind(video.connection);
  t.mock.method(video.connection, 'sendControl', async (value: Record<string, unknown>) => {
    if (value.type === 'ack') {
      // A heartbeat between finish and ACK must keep the live broker assignment visible.
      await runner.poll();
      assert.equal(await reservedCpu(), initialCpu + 1);
    }
    await acknowledge(value);
  });
  const received: Buffer[] = [], recording = video.record({ write(bytes) { const count = Math.min(5, bytes.length); received.push(Buffer.from(bytes.subarray(0, count))); return count; } });
  const operationId = randomUUID();
  await client.request('POST', `/v1/machines/${machineId}/operations`, { id: operationId, action: 'tap', arguments: { x: 12, y: 34 } });
  await runner.poll(); await runner.step(); await eventually(() => runner!.deviceReports.get(operationId)?.state === 'succeeded');
  assert.equal(f.taps, 1, 'a paused capture must leave discrete input available'); assert.equal(f.sourceClosed, 0);
  release();
  const finish = await recording;
  assert.deepEqual(Buffer.concat(received), mp4); assert.deepEqual(Buffer.concat(encoderInput), raw);
  assert.deepEqual(finish, { type: 'finish', bytes: mp4.length, sha256: createHash('sha256').update(mp4).digest('hex'), cleaned: true });
  assert.equal((await videoApi.inspect(machineId, session.id)).ackReceived, true);
  assert.equal(f.sourceClosed, 1); assert.equal(f.encoderClosed, 1); assert.equal(await reservedCpu(), initialCpu);
  const replay = await videoApi.create(machineId, request); assert.equal(replay.id, session.id); assert.equal(replay.generation, session.generation); assert.equal(replay.state, 'finished');
  await runner.poll(); await runner.step(); assert.equal(f.captures, 1);
  await f.restart(); runner = f.runner;
  assert.equal(f.captures, 1, 'persisted session identity cannot replay native capture after runner restart');

  const dropped = await videoApi.create(machineId, { ...request, id: randomUUID() });
  const next = videoApi.connect(dropped, { timeoutMs: 5000 });
  await runner.poll(); await runner.step();
  const interrupted = await next;
  t.mock.method(interrupted.connection, 'sendControl', async (value: Record<string, unknown>) => {
    assert.deepEqual(value, { type: 'ack' });
    interrupted.connection.close();
  });
  await assert.rejects(interrupted.record({ write: bytes => bytes.length }), { code: 'video_incomplete' });
  const receipt = await videoApi.inspect(machineId, dropped.id);
  assert.equal(receipt.cleaned, true);
  assert.equal(receipt.ackReceived, undefined);

  const legacy = await videoApi.create(machineId, { ...request, id: randomUUID() });
  const send = runner.transport.request.bind(runner.transport), reports: RecordValue[] = [];
  t.mock.method(runner.transport, 'request', async (...args: Parameters<typeof send>) => {
    if (args[1].endsWith(`/video-sessions/${legacy.id}/finish`)) {
      reports.push(args[2]);
      if (args[2].ackReceived) throw new ServiceError('Mobile video session rejected.', 400);
    }
    return send(...args);
  });
  const legacyConnection = videoApi.connect(legacy, { timeoutMs: 5000 });
  await runner.poll(); await runner.step();
  const legacyVideo = await legacyConnection;
  await assert.rejects(legacyVideo.record({ write: bytes => bytes.length }), { code: 'video_incomplete' });
  const cleanup = { generation: legacy.generation, cleaned: true };
  assert.deepEqual(reports, [{ ...cleanup, prepareFinish: true }, { ...cleanup, ackReceived: true }, cleanup]);
  const journal = readRecord(join(config.stateDir, 'work', 'video', `${machineId}.${legacy.id}.json`));
  assert.equal(journal.ackReceived, true);
  assert.equal(journal.legacyReceipt, true);
  assert.equal((await videoApi.inspect(machineId, legacy.id)).ackReceived, undefined);
  assert.equal(await reservedCpu(), initialCpu);
});

test('a new runner records against the v0.7.1 controller wire contract', { timeout: 15000 }, async t => {
  const f = await fixture(t, undefined, 'legacy-controller'), baseline = await f.reservedCpu();
  const session = await f.videoApi.create(f.machineId, { ...f.request, id: randomUUID() });
  const pending = f.videoApi.connect(session, { timeoutMs: 5000 });
  await f.runner.poll(); await f.runner.step();
  const video = await pending;
  const chunks: Buffer[] = [];
  f.release();
  const finish = await video.record({ write(bytes) { chunks.push(Buffer.from(bytes)); return bytes.length; } });
  assert.equal(finish.sha256, createHash('sha256').update(mp4).digest('hex'));
  assert.deepEqual(Buffer.concat(chunks), mp4);
  assert.equal((await f.videoApi.inspect(f.machineId, session.id)).ackReceived, true);
  assert.equal(await f.reservedCpu(), baseline);
});

test('a new broker acknowledges a standalone recording from the v0.7.1 runner', { timeout: 15000 }, async t => {
  const f = await fixture(t, undefined, 'legacy-runner'), baseline = await f.reservedCpu();
  const session = await f.videoApi.create(f.machineId, { ...f.request, id: randomUUID() });
  const identity = f.runner.identity!;
  const host = await SessionConnection.connect(f.url, `/v1/hosts/${identity.id}/video-sessions/${session.id}/${session.generation}`, identity.credential);
  t.after(() => host.close());
  const pending = f.videoApi.connect(session, { timeoutMs: 5000 });
  assert.equal(object(await host.receive()).type, 'ready');
  // v0.7.1 serveMobileVideo sends finish directly, then runVideo reports
  // the positive cleanup and ACK through the exact-body finish endpoint.
  await host.sendControl({ type: 'video', mediaType: 'video/mp4', codec: 'avc1', fps: 30 });
  const video = await pending;
  const recording = video.record({ write: bytes => bytes.length });
  await host.sendBytes(mp4);
  const finish = { type: 'finish', bytes: mp4.length, sha256: createHash('sha256').update(mp4).digest('hex'), cleaned: true };
  await host.sendControl(finish);
  assert.deepEqual(await host.receive(5), { type: 'ack' });
  host.close();
  await f.runner.transport.request('POST', `/v1/hosts/${identity.id}/video-sessions/${session.id}/finish`,
    { generation: session.generation, cleaned: true, ackReceived: true }, identity.credential);
  assert.deepEqual(await recording, finish);
  assert.equal(await f.reservedCpu(), baseline);
});

for (const peer of ['current', 'legacy-controller'] as const) {
  test(`retire only acknowledged terminal capture journals with a ${peer} peer`, { timeout: 15000 }, async t => {
    const f = await fixture(t, undefined, peer === 'current' ? undefined : peer);
    const unknown = join(f.config.stateDir, 'work', 'video', `${randomUUID()}.json`);
    saveRecord(unknown, { state: 'unknown', cleaned: false, generation: randomUUID(), machineId: randomUUID() });
    const session = await f.videoApi.create(f.machineId, { ...f.request, id: randomUUID() });
    const finished = join(f.config.stateDir, 'work', 'video', `${f.machineId}.${session.id}.json`);
    const pending = f.videoApi.connect(session, { timeoutMs: 5000 });
    await f.runner.poll(); await f.runner.step();
    const video = await pending;
    await f.opened;
    await f.runner.poll();
    assert.equal(readRecord(finished).state, 'started', 'a held journal must survive heartbeat');
    f.release();
    await video.record({ write: bytes => bytes.length });
    assert.equal(readRecord(finished).state, 'finished');
    // The worker receipt and heartbeat can cross. Poll until the acknowledged
    // terminal journal has retired, including the case of an active receipt send.
    for (let polls = 0; polls < 25 && existsSync(finished); polls++) await f.runner.poll();
    assert.equal(existsSync(finished), false);
    assert.equal(readRecord(unknown).state, 'unknown');
    await f.runner.poll();
    assert.equal((await f.status()).captureRecovery, null);
  });
}

const drainCaptureWork = (runner: HostRunner, key: string) =>
  (runner as unknown as { active: Map<string, { promise: Promise<void> }> }).active.get(key)?.promise;

test('a v0.7.1 pre-claim refusal retires the journal without a finish receipt', { timeout: 15000 }, async t => {
  const f = await fixture(t, undefined, 'legacy-controller'), baseline = await f.reservedCpu();
  const capture = await f.videoApi.create(f.machineId, { ...f.request, id: randomUUID() });
  const path = join(f.config.stateDir, 'work', 'video', `${f.machineId}.${capture.id}.json`);
  const request = ControlClient.prototype.request;
  let attempts = 0, receipts = 0;
  t.mock.method(ControlClient.prototype, 'request', async function (this: ControlClient, command: ControlCommand) {
    if (command.type === 'video-sessions.attach' && command.side === 'host' && command.sessionId === capture.id) {
      attempts++;
      throw new ServiceError('Mobile video session rejected.', 403);
    }
    if (command.type === 'http' && command.path.endsWith(`/${capture.id}/finish`)) receipts++;
    return Reflect.apply(request, this, [command]) as Promise<unknown>;
  });
  await f.runner.poll(); await f.runner.step();
  await drainCaptureWork(f.runner, `video:${capture.id}`);
  assert.equal(readRecord(path).unclaimed, true);
  assert.equal(attempts, 1);
  assert.equal(receipts, 0);
  assert.equal(f.captures, 0);
  await f.videoApi.close(f.machineId, capture.id);
  await f.restart();
  assert.equal(existsSync(path), false);
  assert.equal(await f.reservedCpu(), baseline);
});

test('a v0.7.1 live pre-claim refusal retires its journal without a finish receipt', { timeout: 15000 }, async t => {
  const f = await fixture(t, undefined, 'legacy-controller'), baseline = await f.reservedCpu();
  using db = new DatabaseSync(f.controllerConfig.statePath);
  db.exec('PRAGMA busy_timeout=5000');
  db.prepare('UPDATE machines SET owner=? WHERE id=?').run(randomUUID(), f.machineId);
  const live = new MachineLiveClient({ baseUrl: f.url, credential: f.admin, allowLoopbackHttp: true });
  const view = await live.create(f.machineId, { id: randomUUID() });
  const path = join(f.config.stateDir, 'work', 'live', `${f.machineId}.${view.captureId}.json`);
  const request = ControlClient.prototype.request;
  let attempts = 0, receipts = 0;
  t.mock.method(ControlClient.prototype, 'request', async function (this: ControlClient, command: ControlCommand) {
    if (command.type === 'live-views.attach' && command.side === 'host' && command.sessionId === view.id) {
      attempts++;
      throw new ServiceError('Live view rejected.', 403);
    }
    if (command.type === 'http' && command.path.endsWith(`/${view.captureId}/finish`)) receipts++;
    return Reflect.apply(request, this, [command]) as Promise<unknown>;
  });
  const saved = Promise.withResolvers<void>(), save = CaptureJournals.prototype.save;
  t.mock.method(CaptureJournals.prototype, 'save', function (this: CaptureJournals, ...args: Parameters<typeof save>) {
    save.apply(this, args);
    if (args[1] === view.captureId && args[2].state === 'finished') saved.resolve();
  });
  await f.runner.poll(); await f.runner.step();
  await saved.promise;
  assert.equal(readRecord(path).unclaimed, true);
  assert.equal(attempts, 1);
  assert.equal(receipts, 0);
  await live.close(f.machineId, view.id);
  await f.restart();
  assert.equal(existsSync(path), false);
  assert.equal(await f.reservedCpu(), baseline);
  assert.equal(f.captures, 0);
});

test('a v0.7.1 cleanup receipt is replayed after a committed response is lost and the queue drops it', { timeout: 15000 }, async t => {
  const f = await fixture(t, undefined, 'legacy-controller'), baseline = await f.reservedCpu();
  const capture = await f.videoApi.create(f.machineId, { ...f.request, id: randomUUID() });
  const path = join(f.config.stateDir, 'work', 'video', `${f.machineId}.${capture.id}.json`);
  const unresolved = join(f.config.stateDir, 'work', 'video', `${randomUUID()}.json`);
  saveRecord(unresolved, { state: 'unknown', cleaned: false, machineId: randomUUID(), generation: randomUUID() });
  const request = ControlClient.prototype.request;
  let receipts = 0;
  t.mock.method(ControlClient.prototype, 'request', async function (this: ControlClient, command: ControlCommand) {
    const result: unknown = await Reflect.apply(request, this, [command]);
    if (command.type === 'http' && command.path.endsWith(`/${capture.id}/finish`) && ++receipts === 1) {
      throw new ServiceError('Controller response was lost.', 503, { outcome: 'unknown' });
    }
    return result;
  });
  const connected = f.videoApi.connect(capture, { timeoutMs: 5000 });
  await f.runner.poll(); await f.runner.step();
  const video = await connected;
  f.release();
  await video.record({ write: bytes => bytes.length });
  await drainCaptureWork(f.runner, `video:${capture.id}`);
  assert.equal(readRecord(path).cleanupAcknowledged, undefined);
  assert.equal((await f.videoApi.inspect(f.machineId, capture.id)).cleaned, true);
  assert.equal(await f.reservedCpu(), baseline);
  f.advanceWall(1);
  await f.restart();
  await drainCaptureWork(f.runner, 'legacy-capture-receipts');
  assert.equal(receipts, 2);
  assert.equal(readRecord(path).cleanupAcknowledged, true);
  await f.runner.poll();
  assert.equal(existsSync(path), false);
  assert.equal(readRecord(unresolved).state, 'unknown');
  assert.equal(f.captures, 1);
});

test('off-queue legacy receipt replay is bounded per heartbeat and retains refused receipts', { timeout: 15000 }, async t => {
  const f = await fixture(t, undefined, 'legacy-controller');
  const ids = Array.from({ length: 5 }, () => randomUUID()), attempted: string[] = [];
  for (const id of ids) saveRecord(join(f.config.stateDir, 'work', 'video', `${id}.json`),
    { state: 'finished', cleaned: true, machineId: f.machineId, generation: randomUUID() });
  const request = ControlClient.prototype.request;
  t.mock.method(ControlClient.prototype, 'request', async function (this: ControlClient, command: ControlCommand) {
    if (command.type === 'http' && command.path.endsWith('/finish')) attempted.push(command.path.split('/').at(-2)!);
    return Reflect.apply(request, this, [command]) as Promise<unknown>;
  });
  await f.runner.poll(); await f.runner.step();
  await drainCaptureWork(f.runner, 'legacy-capture-receipts');
  assert.equal(attempted.length, 4);
  await f.runner.step();
  assert.equal(attempted.length, 4, 'another step without a heartbeat cannot retry');
  f.advanceWall(1);
  await f.runner.poll(); await f.runner.step();
  await drainCaptureWork(f.runner, 'legacy-capture-receipts');
  assert.equal(attempted.length, 8);
  assert.deepEqual(new Set(attempted), new Set(ids));
  for (const id of ids) assert.equal(readRecord(join(f.config.stateDir, 'work', 'video', `${id}.json`)).cleanupAcknowledged, undefined);
});

test('a closed v0.7.1 offer exhausts its durable cleanup budget and retires after upgrade', { timeout: 15000 }, async t => {
  const f = await fixture(t, undefined, 'legacy-controller'), baseline = await f.reservedCpu();
  const session = await f.videoApi.create(f.machineId, { ...f.request, id: randomUUID() });
  const path = join(f.config.stateDir, 'work', 'video', `${f.machineId}.${session.id}.json`);
  const request = ControlClient.prototype.request, refusals: number[] = [];
  t.mock.method(ControlClient.prototype, 'request', async function (this: ControlClient, command: ControlCommand) {
    try { return await Reflect.apply(request, this, [command]); }
    catch (error) {
      if (error instanceof ServiceError && (
        command.type === 'video-sessions.attach' && command.sessionId === session.id ||
        command.type === 'http' && command.path.endsWith(`/${session.id}/finish`))) refusals.push(error.status);
      throw error;
    }
  });
  await f.runner.poll();
  assert.equal((await f.videoApi.close(f.machineId, session.id)).cleaned, true);
  await f.runner.step();
  await drainCaptureWork(f.runner, `video:${session.id}`);
  assert.deepEqual(refusals, [410, 403]);
  assert.equal(readRecord(path).unclaimed, undefined);
  const poll = async () => { await f.runner.poll(); await f.runner.step(); await drainCaptureWork(f.runner, 'legacy-capture-receipts'); };
  await poll();
  assert.equal(refusals.length, 2);
  f.advanceWall(1); await poll();
  assert.equal(refusals.length, 3);
  f.advanceWall(1); await poll();
  assert.equal(refusals.length, 3);
  f.advanceWall(1); await poll();
  assert.deepEqual(refusals, [410, 403, 403, 403]);
  await f.restart();
  f.advanceWall(10); await poll();
  assert.equal(refusals.length, 4);
  assert.equal(readRecord(path).legacyCleanupAttempts, 3);
  assert.equal(await f.reservedCpu(), baseline);
  const next = await f.videoApi.create(f.machineId, { ...f.request, id: randomUUID() });
  const connected = f.videoApi.connect(next, { timeoutMs: 5000 });
  await poll();
  const video = await connected;
  f.release();
  await video.record({ write: bytes => bytes.length });
  await drainCaptureWork(f.runner, `video:${next.id}`);
  assert.equal(f.captures, 1, 'the retained journal does not block this device');
  f.useCurrentController();
  await f.restartController();
  await f.restart();
  assert.equal(existsSync(path), false);
  assert.equal((await f.status()).captureRecovery, null);
  assert.equal(refusals.length, 4);
});

test('an older capture heartbeat cannot overtake a reconciliation snapshot', { timeout: 15000 }, async t => {
  const f = await fixture(t), recording = await f.videoApi.create(f.machineId, { ...f.request, id: randomUUID() });
  const sent = Promise.withResolvers<void>(), proceed = Promise.withResolvers<void>();
  const send = f.runner.transport.request.bind(f.runner.transport);
  let heartbeats = 0;
  t.mock.method(f.runner.transport, 'request', async (...args: Parameters<typeof send>) => {
    if (args[1].endsWith('/heartbeat') && ++heartbeats === 1) {
      sent.resolve();
      await proceed.promise;
    }
    return send(...args);
  });
  const older = f.runner.poll();
  await sent.promise;
  try {
    await f.videoApi.close(f.machineId, recording.id);
    const path = join(f.config.stateDir, 'work', 'video', `${f.machineId}.${recording.id}.json`);
    saveRecord(path, { state: 'finished', cleaned: true, machineId: f.machineId, generation: recording.generation });
    const newer = f.runner.poll();
    await Promise.resolve();
    assert.equal(heartbeats, 1);
    proceed.resolve();
    await Promise.all([older, newer]);
    assert.equal(heartbeats, 2);
    assert.equal(existsSync(path), false);
    assert.equal((await f.status()).captureRecovery, null);
  } finally { proceed.resolve(); }
});

test('a broker close observed after ready prevents recording dispatch despite cached runner authority', { timeout: 15000 }, async t => {
  const f = await fixture(t), recording = await f.videoApi.create(f.machineId, { ...f.request, id: randomUUID() });
  const connect = SessionConnection.connect.bind(SessionConnection);
  const received = Promise.withResolvers<void>(), resume = Promise.withResolvers<void>();
  let host: SessionConnection | undefined;
  t.mock.method(SessionConnection, 'connect', async (...args: Parameters<typeof connect>) => {
    host = await connect(...args);
    const receive = host.receive.bind(host);
    t.mock.method(host, 'receive', async (seconds?: number) => {
      const ready = await receive(seconds);
      received.resolve();
      await resume.promise;
      return ready;
    });
    return host;
  });
  const consumer = await connect(f.url, `/v1/machines/${f.machineId}/video-sessions/${recording.id}/${recording.generation}`, f.admin);
  try {
    await f.runner.poll(); await f.runner.step();
    await received.promise;
    consumer.close();
    await f.eventually(() => host?.open === false);
    assert.equal(host?.authorized(), true, 'the runner heartbeat still authorizes this assignment');
    resume.resolve();
    await f.eventually(async () => (await f.videoApi.inspect(f.machineId, recording.id)).cleaned === true);
    assert.equal(f.captures, 0);
  } finally { consumer.close(); resume.resolve(); }
});

test('broker closure vetoes an in-flight dispatch despite delayed EOF and a lost disconnect', { timeout: 15000 }, async t => {
  const f = await fixture(t);
  const recording = await f.videoApi.create(f.machineId, { ...f.request, id: randomUUID() });
  const request = ControlClient.prototype.request;
  const checked = Promise.withResolvers<void>(), closed = Promise.withResolvers<void>();
  const reply = Promise.withResolvers<void>(), cleaned = Promise.withResolvers<void>();
  t.mock.method(ControlClient.prototype, 'request', async function (this: ControlClient, command: ControlCommand) {
    if (command.type === 'video-sessions.disconnect' && command.sessionId === recording.id) {
      closed.resolve();
      throw new ServiceError('Controller service is busy.', 429);
    }
    const result: unknown = await Reflect.apply(request, this, [command]);
    if (command.type === 'http' && command.path.endsWith(`/${recording.id}/dispatch`)) {
      assert.deepEqual(object(result).body, { authorized: true });
      checked.resolve();
      await reply.promise;
    }
    if (command.type === 'http' && command.path.endsWith(`/${recording.id}/finish`)) cleaned.resolve();
    return result;
  });
  const connect = SessionConnection.connect.bind(SessionConnection);
  t.mock.method(SessionConnection, 'connect', async (...args: Parameters<typeof connect>) => {
    const channel = await connect(...args);
    if (args[1].startsWith('/v1/hosts/')) t.mock.getter(channel, 'open', () => true);
    return channel;
  });
  const consumer = await connect(f.url, `/v1/machines/${f.machineId}/video-sessions/${recording.id}/${recording.generation}`, f.admin);
  try {
    await f.runner.poll(); await f.runner.step();
    await checked.promise;
    consumer.close();
    await closed.promise;
    assert.equal((await f.videoApi.inspect(f.machineId, recording.id)).state, 'ready');
    reply.resolve();
    await cleaned.promise;
    assert.equal(f.captures, 0, 'dispatch cannot rely on the worker or runner observing broker closure');
  } finally { consumer.close(); reply.resolve(); }
});

test('a broker close during recording stops the started source and proves cleanup', { timeout: 15000 }, async t => {
  const f = await fixture(t), recording = await f.videoApi.create(f.machineId, { ...f.request, id: randomUUID() });
  const connecting = f.videoApi.connect(recording, { timeoutMs: 5000 });
  await f.runner.poll(); await f.runner.step();
  const consumer = await connecting;
  try {
    await f.opened;
    assert.equal(f.sourceClosed, 0);
    consumer.close();
    await f.eventually(async () => (await f.videoApi.inspect(f.machineId, recording.id)).cleaned === true);
    assert.equal(f.sourceClosed, 1);
    assert.equal(f.encoderClosed, 1);
  } finally { consumer.close(); }
});

for (const scenario of ['finished', 'rolled_back', 'disappeared'] as const) {
  test(`recording journal replay with state or fault: ${scenario}`, { timeout: 15000 }, async t => {
    const f = await fixture(t), baseline = await f.reservedCpu();
    const recording = await f.videoApi.create(f.machineId, { ...f.request, id: randomUUID() });
    const identity = f.runner.identity!;
    const host = await SessionConnection.connect(f.url, `/v1/hosts/${identity.id}/video-sessions/${recording.id}/${recording.generation}`, identity.credential);
    await f.videoApi.close(f.machineId, recording.id);
    host.close();
    const path = join(f.config.stateDir, 'work', 'video', `${f.machineId}.${recording.id}.json`);
    const intent = { generation: recording.generation, machineId: f.machineId };
    const cleaned = async () => (await f.videoApi.inspect(f.machineId, recording.id)).cleaned;
    const refused = { code: 'capture_journal_uncertain', retryable: false };
    const create = () => f.videoApi.create(f.machineId, { ...f.request, id: randomUUID() });
    if (scenario !== 'disappeared') {
      const state = scenario === 'rolled_back' ? 'started' : scenario;
      saveRecord(path, { ...intent, state, ...(state === 'finished' ? { cleaned: true } : {}) });
    }
    if (scenario === 'rolled_back') {
      // Durable dispatch history is still present after this runner's journal is restored.
      using db = new DatabaseSync(f.controllerConfig.statePath);
      db.exec('PRAGMA busy_timeout=5000');
      db.prepare("UPDATE mobile_video_sessions SET journal_state='finished' WHERE id=?").run(recording.id);
    }
    await f.restart();
    if (scenario === 'finished') {
      await f.eventually(async () => await cleaned() === true);
      assert.equal(await f.reservedCpu(), baseline);
    } else {
      assert.equal(object((await f.status()).captureRecovery).state, 'needs_recovery');
      await assert.rejects(create(), refused);
      assert.equal(await cleaned(), false);
      assert.equal(await f.reservedCpu(), baseline + 1);
    }
    assert.equal(f.captures, 0);
  });
}

test('a restored attachment retires only on acknowledgement of its exact drained snapshot', t => {
  const state = realpathSync(mkdtempSync(join(tmpdir(), 'capture-journal-proof-')));
  t.after(() => rmSync(state, { recursive: true, force: true }));
  const id = randomUUID(), machineId = randomUUID(), generation = randomUUID();
  const path = join(state, 'work', 'video', `${machineId}.${id}.json`);
  saveRecord(path, { machineId, generation, state: 'attaching' });
  const journals = new CaptureJournals(state, () => {});
  const report = journals.report(), acknowledged = new Set([id]);
  journals.retire({ ...report, entries: [{ ...report.entries[0]!, machineId: randomUUID() }] }, acknowledged, () => false, false);
  assert.equal(existsSync(path), true);
  journals.retire(report, acknowledged, () => true, false);
  assert.equal(existsSync(path), true);
  journals.retire(report, acknowledged, () => false, false);
  assert.equal(existsSync(path), false);
});

for (const kind of ['video', 'live'] as const) {
  for (const [state, phase] of [
    ['attaching', 'unattached'], ['attaching', 'attached'], ['started', 'attached'],
    ['attaching', 'dispatch-granted'], ['started', 'dispatch-granted'],
  ] as const) {
    test(`reconcile a restored ${kind} ${state} journal: ${phase}`, { timeout: 15000 }, async t => {
      const f = await fixture(t), baseline = await f.reservedCpu(), identity = f.runner.identity!;
      const other = randomUUID();
      await f.client.request('POST', '/v1/machines', {
        id: other, name: 'unaffected-phone', templateId: 'android-video-fixture', resources: { cpu: 1, memoryMiB: 1024, diskGiB: 4 },
      });
      using db = new DatabaseSync(f.controllerConfig.statePath);
      db.exec('PRAGMA busy_timeout=5000');
      db.prepare("UPDATE machines SET observed='running' WHERE id=?").run(other);
      // Live views require an account-owned device even with the operator token.
      db.prepare('UPDATE machines SET owner=? WHERE id=?').run(randomUUID(), f.machineId);
      const live = new MachineLiveClient({ baseUrl: f.url, credential: f.admin, allowLoopbackHttp: true });
      const session = kind === 'live' ? await live.create(f.machineId, { id: randomUUID() }) :
        await f.videoApi.create(f.machineId, { ...f.request, id: randomUUID() });
      const capture = 'captureId' in session ? await f.videoApi.inspect(f.machineId, session.captureId) : session;
      const route = kind === 'live' ? 'live-views' : 'video-sessions';
      const path = join(f.config.stateDir, 'work', kind, `${f.machineId}.${capture.id}.json`);
      if (phase !== 'unattached') {
        const host = await SessionConnection.connect(f.url, `/v1/hosts/${identity.id}/${route}/${session.id}/${session.generation}`, identity.credential);
        t.after(() => host.close());
        if (phase === 'dispatch-granted') {
          const consumer = await SessionConnection.connect(f.url, `/v1/machines/${f.machineId}/${route}/${session.id}/${session.generation}`, f.admin);
          t.after(() => consumer.close());
          assert.equal(object(await host.receive()).type, 'ready');
          assert.deepEqual(await f.runner.transport.request('POST', `/v1/hosts/${identity.id}/video-sessions/${capture.id}/dispatch`,
            { generation: capture.generation }, identity.credential), { authorized: true });
        }
      }
      if (state === 'started') await f.restartController();
      await f.restart(() => saveRecord(path, { generation: capture.generation, machineId: f.machineId, state }));
      assert.equal((await f.status()).captureRecovery, null);
      const current = await f.videoApi.inspect(f.machineId, capture.id);
      const uncertain = phase === 'dispatch-granted';
      assert.deepEqual([current.state, current.cleaned, existsSync(path)], ['disconnected', !uncertain, uncertain]);
      assert.equal(await f.reservedCpu(), baseline + 1 + Number(uncertain));
      const makeRecording = (machine: string) => f.videoApi.create(machine, { ...f.request, id: randomUUID() });
      assert.equal((await makeRecording(other)).state, 'pending');
      if (uncertain) await assert.rejects(makeRecording(f.machineId), { status: 409 });
      else assert.equal((await makeRecording(f.machineId)).state, 'pending');
      assert.equal(f.captures, 0);
    });
  }
}

test('a restart without journals retains an already attached recording', { timeout: 15000 }, async t => {
  const f = await fixture(t), baseline = await f.reservedCpu();
  const recording = await f.videoApi.create(f.machineId, { ...f.request, id: randomUUID() });
  const identity = f.runner.identity!;
  const host = await SessionConnection.connect(f.url, `/v1/hosts/${identity.id}/video-sessions/${recording.id}/${recording.generation}`, identity.credential);
  try {
    await f.restart();
    assert.equal(existsSync(join(f.config.stateDir, 'work', 'video', `${f.machineId}.${recording.id}.json`)), false);
    assert.equal(f.captures, 0);
    const current = await f.videoApi.close(f.machineId, recording.id);
    assert.equal(current.cleaned, false);
    assert.equal(await f.reservedCpu(), baseline + 1);
    const recovery = object((await f.status()).captureRecovery);
    assert.deepEqual(recovery.issues, [{ id: recording.id, reason: 'A held capture is missing its journal.' }]);
  } finally { host.close(); }
});

test('a queued recording refused after queue delivery never attaches and releases after recovery', { timeout: 15000 }, async t => {
  const f = await fixture(t), baseline = await f.reservedCpu(), fault = `${randomUUID()}.json`;
  const recording = await f.videoApi.create(f.machineId, { ...f.request, id: randomUUID() });
  await f.runner.poll();
  const refused = assert.rejects(f.videoApi.connect(recording, { timeoutMs: 5000 }), { code: 'capture_journal_uncertain', retryable: false });
  f.mark(fault);
  await f.runner.step();
  await refused;
  assert.equal(f.captures, 0);
  assert.equal((await f.videoApi.inspect(f.machineId, recording.id)).cleaned, false);
  assert.equal(await f.reservedCpu(), baseline + 1);
  using db = new DatabaseSync(f.controllerConfig.statePath);
  db.exec('PRAGMA busy_timeout=5000');
  const session = db.prepare('SELECT state,host_attached,journal_state FROM mobile_video_sessions WHERE id=?');
  assert.deepEqual({ ...session.get(recording.id) }, { state: 'disconnected', host_attached: 0, journal_state: null });
  const recovery = object((await f.status()).captureRecovery);
  assert.deepEqual((recovery.issues as RecordValue[]).map(issue => issue.id), [fault]);
  await f.restart(() => rmSync(join(f.config.stateDir, 'work', 'video', fault)));
  await f.client.request('POST', f.clear, { recoveryId: recovery.id });
  await f.runner.poll();
  await f.runner.poll();
  assert.equal((await f.status()).captureRecovery, null);
  assert.equal((await f.videoApi.inspect(f.machineId, recording.id)).cleaned, true);
  assert.equal(await f.reservedCpu(), baseline);
});

test('a completed recording journal is optional but cannot roll back to started', { timeout: 15000 }, async t => {
  const f = await fixture(t);
  const recording = await f.videoApi.create(f.machineId, { ...f.request, id: randomUUID() });
  const { credential } = f.runner.identity!;
  const path = join(f.config.stateDir, 'work', 'video', `${f.machineId}.${recording.id}.json`);
  const intent = { generation: recording.generation, machineId: f.machineId };
  const host = await SessionConnection.connect(f.url, `/v1/hosts/${f.hostId}/video-sessions/${recording.id}/${recording.generation}`, credential);
  try {
    await f.runner.transport.request('POST', `/v1/hosts/${f.hostId}/video-sessions/${recording.id}/finish`,
      { generation: recording.generation, cleaned: true }, credential);
  } finally { host.close(); }
  assert.equal((await f.videoApi.inspect(f.machineId, recording.id)).cleaned, true);
  await f.restart();
  assert.equal((await f.status()).captureRecovery, null);
  await f.restart(() => saveRecord(path, { ...intent, state: 'started' }));
  const recovery = object((await f.status()).captureRecovery);
  assert.equal(recovery.state, 'needs_recovery');
  assert.deepEqual((recovery.issues as RecordValue[]).map(issue => issue.id), [recording.id]);
  assert.equal(f.captures, 0);
});

test('a conflicting journal report cannot advance capture history', { timeout: 15000 }, async t => {
  const f = await fixture(t);
  const recording = await f.videoApi.create(f.machineId, { ...f.request, id: randomUUID() });
  const { credential } = f.runner.identity!;
  const host = await SessionConnection.connect(f.url, `/v1/hosts/${f.hostId}/video-sessions/${recording.id}/${recording.generation}`, credential);
  const path = join(f.config.stateDir, 'work', 'video', `${f.machineId}.${recording.id}.json`);
  try {
    // This capture has an attributable journal, but no positive stop proof.
    saveRecord(path, { generation: recording.generation, machineId: f.machineId, state: 'unknown', cleaned: false });
    const send = f.runner.transport.request.bind(f.runner.transport);
    let duplicate = true;
    t.mock.method(f.runner.transport, 'request', async (...args: Parameters<typeof send>) => {
      if (duplicate && args[1].endsWith('/heartbeat')) {
        const report = object(args[2].captureJournals), entries = report.entries as RecordValue[];
        assert.equal(entries.length, 1);
        args[2] = { ...args[2], captureJournals: { ...report, entries: [...entries, { ...entries[0], state: 'finished' }] } };
      }
      return send(...args);
    });
    await f.runner.poll();
    const recovery = object((await f.status()).captureRecovery);
    assert.equal(recovery.state, 'needs_recovery');
    assert.ok((recovery.issues as RecordValue[]).some(issue => issue.reason === 'Duplicate capture journal entry.'));
    using db = new DatabaseSync(f.controllerConfig.statePath);
    db.exec('PRAGMA busy_timeout=5000');
    const state = db.prepare('SELECT journal_state FROM mobile_video_sessions WHERE id=?');
    assert.equal(state.get(recording.id)?.journal_state, null);
    duplicate = false;
    await f.client.request('POST', f.clear, { recoveryId: recovery.id });
    await f.runner.poll();
    await f.runner.poll();
    assert.equal((await f.status()).captureRecovery, null);
    assert.equal(state.get(recording.id)?.journal_state, 'unknown');
    assert.equal((await f.videoApi.inspect(f.machineId, recording.id)).cleaned, false);
  } finally { host.close(); }
});

test('the runner refuses a recording when an old controller queues an overlapping live capture', { timeout: 15000 }, async t => {
  const f = await fixture(t), runner = f.runner;
  const send = runner.transport.request.bind(runner.transport);
  const capture = { id: randomUUID(), generation: randomUUID(), machineId: f.machineId, state: 'ready' };
  t.mock.method(runner.transport, 'request', async (...args: Parameters<typeof send>) => {
    const response = await send(...args);
    return args[1].endsWith('/heartbeat') ? { ...response, liveCaptures: [capture] } : response;
  });
  const recording = await f.videoApi.create(f.machineId, { ...f.request, id: randomUUID() });
  const connecting = assert.rejects(f.videoApi.connect(recording, { timeoutMs: 5000 }), { code: 'device_live_view_active' });
  await runner.poll(); await runner.step();
  await connecting;
  await f.eventually(async () => (await f.videoApi.inspect(f.machineId, recording.id)).cleaned === true);
  assert.equal(f.captures, 0);
});

const liveOwner = randomUUID();
const ownedAssignments = (response: RecordValue) => (response.machines as RecordValue[]).map(machine => ({ ...machine, ownerId: liveOwner }));

test('the runner refuses a live view after a heartbeat delivers a recording while the view waits', { timeout: 15000 }, async t => {
  const f = await fixture(t), runner = f.runner;
  const recording = await f.videoApi.create(f.machineId, { ...f.request, id: randomUUID() });
  // Model an older controller delivering both families. Its view broker is represented by
  // the fixture channel, which consumes the runner's reply without opening a native source.
  const view = { id: randomUUID(), generation: randomUUID(), captureId: randomUUID(), captureGeneration: randomUUID(), machineId: f.machineId, state: 'pending' };
  const connect = SessionConnection.connect.bind(SessionConnection);
  const control = Promise.withResolvers<RecordValue>(), waiting = Promise.withResolvers<void>(), ready = Promise.withResolvers<void>();
  t.after(() => ready.resolve());
  t.mock.method(SessionConnection, 'connect', async (...args: Parameters<typeof connect>) => {
    if (!args[1].includes('/live-views/')) return connect(...args);
    let received = false;
    return {
      open: true,
      receive: async () => {
        if (received) return null;
        received = true;
        waiting.resolve();
        await ready.promise;
        return { type: 'ready', sessionId: view.id, generation: view.generation, capability: 'live' };
      },
      sendControl: async (message: RecordValue) => { control.resolve(message); },
      close: () => {},
    } as unknown as SessionConnection;
  });
  let deliverRecording = false;
  const send = runner.transport.request.bind(runner.transport);
  t.mock.method(runner.transport, 'request', async (...args: Parameters<typeof send>) => {
    const response = await send(...args);
    if (!args[1].endsWith('/heartbeat')) return response;
    return { ...response, machines: ownedAssignments(response), liveViews: [view],
      videoSessions: deliverRecording ? response.videoSessions : [] };
  });
  await runner.poll(); await runner.step();
  await waiting.promise;
  deliverRecording = true;
  await runner.poll();
  ready.resolve();
  assert.deepEqual(await control.promise, {
    type: 'error', code: 'device_recording_active',
    message: 'A recording still holds this device. Retry the live view after the recording ends and cleanup is confirmed.', outcome: 'unknown',
  });
  assert.equal(f.captures, 0, 'the queued recording is still waiting for its consumer');
  await f.videoApi.close(f.machineId, recording.id);
});

test('an admitted recording still refuses a forgotten live capture with unproven cleanup', { timeout: 15000 }, async t => {
  const f = await fixture(t);
  const recording = await f.videoApi.create(f.machineId, { ...f.request, id: randomUUID() });
  const ready = Promise.withResolvers<void>(), proceed = Promise.withResolvers<void>();
  const connect = SessionConnection.connect;
  t.mock.method(SessionConnection, 'connect', async (...args: Parameters<typeof connect>) => {
    const channel = await connect(...args), receive = channel.receive.bind(channel);
    if (args[1].startsWith('/v1/hosts/')) t.mock.method(channel, 'receive', async (seconds?: number) => {
      const message = await receive(seconds);
      ready.resolve();
      await proceed.promise;
      return message;
    });
    return channel;
  });
  const refused = assert.rejects(f.videoApi.connect(recording, { timeoutMs: 5000 }), { code: 'capture_cleanup_unproven' });
  try {
    await f.runner.poll(); await f.runner.step();
    await ready.promise;
    // Simulate a forgotten live attempt after recording admission. Its controller
    // queues and in-memory hub entry are absent, but its stop is still unproven.
    saveRecord(join(f.config.stateDir, 'work', 'live', `${randomUUID()}.json`),
      { generation: randomUUID(), machineId: f.machineId, state: 'unknown', cleaned: false });
  } finally { proceed.resolve(); }
  await refused;
  assert.equal(f.captures, 0);
});

for (const kind of ['live', 'video'] as const) {
  test(`an unlisted unproven ${kind} journal blocks native dispatch after runner restart`, { timeout: 15000 }, async t => {
    const f = await fixture(t), capture = { id: randomUUID(), generation: randomUUID(), machineId: f.machineId, state: 'unknown', cleaned: false };
    saveRecord(join(f.config.stateDir, 'work', kind, capture.id + '.json'), capture);
    await f.restart();
    if (kind === 'live') {
      const recording = await f.videoApi.create(f.machineId, { ...f.request, id: randomUUID() });
      const refused = assert.rejects(f.videoApi.connect(recording, { timeoutMs: 5000 }), { code: 'capture_cleanup_unproven' });
      await f.runner.poll(); await f.runner.step();
      await refused;
      await f.eventually(async () => (await f.videoApi.inspect(f.machineId, recording.id)).cleaned === true);
    } else {
      const connect = SessionConnection.connect.bind(SessionConnection);
      const view = { id: randomUUID(), generation: randomUUID(), captureId: randomUUID(), captureGeneration: randomUUID(), machineId: f.machineId, state: 'pending' };
      const reply = Promise.withResolvers<unknown>();
      t.mock.method(SessionConnection, 'connect', async (...args: Parameters<typeof connect>) => {
        if (!args[1].includes('/live-views/')) return connect(...args);
        return {
          open: true, receive: async () => ({ ...view, sessionId: view.id, type: 'ready', capability: 'live' }),
          sendControl: async (message: unknown) => { reply.resolve(message); }, close: () => {},
        } as unknown as SessionConnection;
      });
      const send = f.runner.transport.request.bind(f.runner.transport);
      t.mock.method(f.runner.transport, 'request', async (...args: Parameters<typeof send>) => {
        const response = await send(...args);
        return args[1].endsWith('/heartbeat') ? { ...response, machines: ownedAssignments(response), liveViews: [view] } : response;
      });
      await f.runner.poll(); await f.runner.step();
      assert.equal(object(await reply.promise).code, 'device_recording_active');
    }
    assert.equal(f.captures, 0);
  });
}

test('capture recovery survives controller and runner restart and needs an operator plus a clean report', { timeout: 15000 }, async t => {
  const f = await fixture(t), name = `${randomUUID()}.json`, refused = { code: 'capture_journal_uncertain', retryable: false };
  const refuseRecording = () => assert.rejects(f.videoApi.create(f.machineId, { ...f.request, id: randomUUID() }), refused);
  f.mark(name);
  await f.runner.poll();
  const initial = object((await f.status()).captureRecovery);
  assert.equal(initial.state, 'needs_recovery');
  assert.ok((initial.issues as RecordValue[]).some(issue => issue.id === name));
  await f.restartController();
  assert.deepEqual((await f.status()).captureRecovery, initial);
  await assert.rejects(new CliClient(f.url, f.runner.identity!.credential).request('POST', f.clear, {}), /HTTP 401/);
  await assert.rejects(new CliClient(f.url, f.config.enrollmentToken!).request('POST', f.clear, {}), /HTTP 401/);
  const firstClear = { recoveryId: initial.id };
  const awaiting = object((await f.client.request('POST', f.clear, firstClear)).captureRecovery);
  assert.equal(awaiting.state, 'awaiting_report');
  assert.equal(awaiting.clearedBy, 'operator');
  await refuseRecording();
  await f.runner.poll();
  assert.equal(object((await f.status()).captureRecovery).state, 'needs_recovery', 'uncertain report re-marks the host');
  await f.restart(() => rmSync(join(f.config.stateDir, 'work', 'video', name)));
  await refuseRecording();
  const remarked = object((await f.status()).captureRecovery);
  assert.notEqual(remarked.id, initial.id);
  assert.deepEqual((await f.client.request('POST', f.clear, firstClear)).captureRecovery, remarked, 'retry cannot clear a newer mark');
  await f.client.request('POST', f.clear, { recoveryId: remarked.id });
  await f.runner.poll();
  await refuseRecording();
  await f.runner.poll();
  assert.equal((await f.status()).captureRecovery, null);
  assert.equal((await f.videoApi.create(f.machineId, { ...f.request, id: randomUUID() })).state, 'pending');
  using db = new DatabaseSync(f.controllerConfig.statePath);
  assert.deepEqual(db.prepare('SELECT cleared_by,close_reason FROM host_capture_recovery ORDER BY rowid').all().map(row => [row.cleared_by, row.close_reason]),
    [['operator', 'reported_uncertain'], ['operator', 'reported_clean']]);
});

test('a controller mark during provider preflight prevents native dispatch', { timeout: 15000 }, async t => {
  const entered = Promise.withResolvers<void>(), resume = Promise.withResolvers<void>();
  const f = await fixture(t, async () => { entered.resolve(); await resume.promise; });
  const session = await f.videoApi.create(f.machineId, { ...f.request, id: randomUUID() });
  const send = f.runner.transport.request.bind(f.runner.transport);
  const refused = Promise.withResolvers<unknown>();
  let heartbeat: RecordValue | undefined, preflightEnded = false;
  t.mock.method(f.runner.transport, 'request', async (...args: Parameters<typeof send>) => {
    if (args[1].endsWith('/heartbeat')) heartbeat = args[2];
    if (preflightEnded && args[1].endsWith('/dispatch')) {
      await send('POST', `/v1/hosts/${f.hostId}/heartbeat`, { ...heartbeat, captureJournals: { version: 1, entries: [],
        issues: [{ id: session.id, reason: 'Fixture report cannot vouch for the capture.' }] } }, f.runner.identity!.credential);
      return send(...args).then(value => { refused.resolve(value); return value; }, error => { refused.resolve(error); throw error; });
    }
    return send(...args);
  });
  const connecting = assert.rejects(f.videoApi.connect(session, { timeoutMs: 5000 }),
    (error: { code?: string }) => ['capture_journal_uncertain', 'session_disconnected'].includes(error.code ?? ''));
  try {
    await f.runner.poll(); await f.runner.step(); await entered.promise;
    preflightEnded = true;
    resume.resolve();
    const refusal = await refused.promise;
    assert.ok(refusal instanceof ServiceError);
    assert.equal(refusal.code, 'capture_journal_uncertain');
    await connecting;
    assert.equal(f.captures, 0);
    assert.equal((await f.videoApi.inspect(f.machineId, session.id)).cleaned, false);
  } finally { resume.resolve(); }
});

test('a recording whose journal becomes unreadable cannot send a clean finish before the next heartbeat', { timeout: 15000 }, async t => {
  const f = await fixture(t), session = await f.videoApi.create(f.machineId, { ...f.request, id: randomUUID() });
  const connecting = f.videoApi.connect(session, { timeoutMs: 5000 });
  await f.runner.poll(); await f.runner.step();
  const consumer = await connecting;
  await f.opened;
  const done = assert.rejects(consumer.record({ write: bytes => bytes.length }), { code: 'capture_journal_uncertain' });
  f.mark(`${f.machineId}.${session.id}.json`);
  f.release();
  await done;
  assert.equal((await f.videoApi.inspect(f.machineId, session.id)).cleaned, false);
  await f.runner.poll();
  assert.equal(object((await f.status()).captureRecovery).state, 'needs_recovery');
});

test('the broker refuses an already staged finish if the host is marked before relay', { timeout: 15000 }, async t => {
  const f = await fixture(t), session = await f.videoApi.create(f.machineId, { ...f.request, id: randomUUID() });
  const prepared = Promise.withResolvers<void>(), resume = Promise.withResolvers<void>();
  const send = f.runner.transport.request.bind(f.runner.transport);
  let heartbeat: RecordValue | undefined;
  t.mock.method(f.runner.transport, 'request', async (...args: Parameters<typeof send>) => {
    if (args[1].endsWith('/heartbeat')) heartbeat = args[2];
    const result = await send(...args);
    if (args[2].prepareFinish) { prepared.resolve(); await resume.promise; }
    return result;
  });
  const connecting = f.videoApi.connect(session, { timeoutMs: 5000 });
  try {
    await f.runner.poll(); await f.runner.step();
    const consumer = await connecting;
    const done = assert.rejects(consumer.record({ write: bytes => bytes.length }), { code: 'capture_journal_uncertain' });
    await f.opened; f.release(); await prepared.promise;
    await send('POST', `/v1/hosts/${f.hostId}/heartbeat`, { ...heartbeat, captureJournals: { version: 1, entries: [],
      issues: [{ id: session.id, reason: 'Fixture report cannot vouch for the capture.' }] } }, f.runner.identity!.credential);
    resume.resolve();
    await done;
    assert.equal(consumer.finish, undefined);
    assert.equal((await f.videoApi.inspect(f.machineId, session.id)).cleaned, false);
  } finally { resume.resolve(); }
});

test('a stalled recording finish does not delay the runner heartbeat', { timeout: 15000 }, async t => {
  const f = await fixture(t), session = await f.videoApi.create(f.machineId, { ...f.request, id: randomUUID() });
  const preparing = Promise.withResolvers<void>(), resume = Promise.withResolvers<void>();
  const send = f.runner.transport.request.bind(f.runner.transport);
  t.mock.method(f.runner.transport, 'request', async (...args: Parameters<typeof send>) => {
    if (args[2].prepareFinish) { preparing.resolve(); await resume.promise; }
    return send(...args);
  });
  const connecting = f.videoApi.connect(session, { timeoutMs: 5000 });
  try {
    await f.runner.poll(); await f.runner.step();
    const consumer = await connecting;
    const done = consumer.record({ write: bytes => bytes.length });
    void done.catch(() => {});
    await f.opened; f.release(); await preparing.promise;
    let polled = false;
    const heartbeat = f.runner.poll().then(() => { polled = true; });
    await f.eventually(() => polled);
    await heartbeat;
    assert.equal((await f.status()).captureRecovery, null);
    assert.equal(consumer.finish, undefined);
    resume.resolve();
    await done;
    await f.eventually(async () => (await f.videoApi.inspect(f.machineId, session.id)).cleaned === true);
  } finally { resume.resolve(); }
});

test('recovery migration preserves an earlier controller’s cached runner refusal', { timeout: 15000 }, async t => {
  const f = await fixture(t);
  using db = new DatabaseSync(f.controllerConfig.statePath);
  db.exec('PRAGMA busy_timeout=5000');
  db.prepare(`UPDATE host_health SET report=json_set(report,'$.capabilities.captureJournalsReady',json('false')) WHERE host=?`).run(f.hostId);
  db.exec(`DROP TABLE host_capture_recovery;
    DROP TABLE host_capture_reporters;
    ALTER TABLE mobile_video_sessions DROP COLUMN journal_state;
    ALTER TABLE mobile_video_sessions DROP COLUMN finish_prepared;
    ALTER TABLE mobile_video_sessions DROP COLUMN finish_accepted;
    ALTER TABLE mobile_video_sessions DROP COLUMN journal_host_cleaned;
    ALTER TABLE mobile_video_sessions DROP COLUMN recovery_held`);
  await f.restartController();
  const status = object((await f.status()).captureRecovery);
  assert.equal(status.state, 'needs_recovery');
  await f.runner.poll();
  assert.equal(object((await f.status()).captureRecovery).state, 'needs_recovery');
  await assert.rejects(f.videoApi.create(f.machineId, { ...f.request, id: randomUUID() }),
    { code: 'capture_journal_uncertain', retryable: false });
});
