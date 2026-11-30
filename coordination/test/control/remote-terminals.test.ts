import { test } from 'node:test';
import { Duplex } from "node:stream";
import type { IncomingMessage } from "node:http";
import { createSessionUpgradeHandler } from "../../src/control/sessions.ts";

import assert from 'node:assert/strict';
import { randomUUID } from 'node:crypto';
import { mkdtempSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { setImmediate } from 'node:timers/promises';
import { SqliteStore } from '../../src/sqlite.ts';
import { ServiceError } from '../../src/errors.ts';
import { RemoteTerminals } from '../../src/guest/remote-terminals.ts';
import type { TerminalJob, TerminalTarget } from '../../src/guest/remote-terminals.ts';
import { terminalAttachments } from '../../src/guest/terminal-attachments.ts';
import type { SessionMessage } from '../../src/control/session-protocol.ts';

const until = async (predicate: () => boolean, signal: AbortSignal) => {
  while (!predicate()) { signal.throwIfAborted(); await setImmediate(); }
};

function fixture(t: { after(fn: () => void): void }) {
  const root = mkdtempSync(join(tmpdir(), 'remote-pty-')); t.after(() => rmSync(root, { recursive: true, force: true }));
  let now = 1000;
  const store = new SqliteStore(join(root, 'pty.db')), runner = {};
  const terminals = new RemoteTerminals(() => now, () => now, terminalAttachments(runner), store);
  const ownerId = randomUUID(), machine = randomUUID();
  const job = (machineId = machine): TerminalJob => ({
    id: randomUUID(), machineId, generation: randomUUID(), ownerId, state: 'pending', reconnect: false,
    attachBefore: new Date((now + 30) * 1000).toISOString(),
  });
  function channel(j: TerminalJob, allowed: () => boolean) {
    const end = Promise.withResolvers<null>();
    let ready = true, open = true;
    return {
      get open() { return open; },
      async receive(): Promise<SessionMessage | null> {
        if (ready) { ready = false; return { type: 'ready', capability: 'pty', sessionId: j.id, generation: j.generation }; }
        return end.promise;
      },
      async sendBytes() { assert.ok(allowed()); }, async sendControl() { assert.ok(allowed()); },
      close() { open = false; end.resolve(null); },
    };
  }
  return { get now() { return now; }, store, runner, terminals, channel, job, advance: (seconds: number) => { now += seconds; } };
}

for (const limit of ['machine', 'host'] as const) {
  test(`runner keeps the ${limit} limit held during abandoned opens and unconfirmed close`, { timeout: 5000 }, async t => {
    const f = fixture(t), attached = new Set<string>(), started = new Set<string>(), closing = new Set<string>();
    const open = Promise.withResolvers<void>(), close = Promise.withResolvers<void>();
    let released = 0;
    const target = (j: TerminalJob): TerminalTarget => ({
      fingerprint: 'fixture', canRetryClose: true,
      authorized: () => true, stopped: () => false, release() { released++; },
      async control(request) {
        if (request.action === 'shell-open') { started.add(j.id); await open.promise; return { session: request.arguments.session }; }
        assert.equal(request.action, 'shell-close'); closing.add(j.id); await close.promise; return { closed: true };
      },
    });
    const connect = async (j: TerminalJob, allowed: () => boolean) => { attached.add(j.id); return f.channel(j, allowed); };
    const step = (jobs: TerminalJob[]) => f.terminals.step(jobs, target, connect, () => undefined);
    const cap = limit === 'machine' ? 4 : 16;
    const jobs = Array.from({ length: cap }, () => f.job(limit === 'host' ? randomUUID() : undefined));
    const extra = f.job(limit === 'host' ? randomUUID() : undefined);
    step([...jobs, extra]); await until(() => started.size >= cap, t.signal);
    step([extra]); await setImmediate();
    assert.equal(attached.size, cap);
    open.resolve();
    await until(() => { step([extra]); return closing.size >= cap; }, t.signal);
    assert.equal(released, 0);
    assert.equal(attached.has(extra.id), false);
    close.resolve();
    await until(() => released >= cap, t.signal);
    step([extra]); await until(() => started.has(extra.id), t.signal);
    await f.terminals.close();
    assert.equal(released, cap + 1);
  });
}

test('terminal authority expires on idle and lost assignment, and attach retries use bounded backoff', { timeout: 5000 }, async t => {
  const f = fixture(t), one = f.job(), two = f.job(), opened = new Set<string>(), ended = new Set<string>();
  let authorized = true, attempts = 0;
  const target = (j: TerminalJob): TerminalTarget => ({
    fingerprint: 'fixture', canRetryClose: true, authorized: () => j === one || authorized, stopped: () => false, release() {},
    async control(request) {
      if (request.action === 'shell-open') { opened.add(j.id); return { session: request.arguments.session }; }
      assert.equal(request.action, 'shell-close'); ended.add(j.id); return { closed: true };
    },
  });
  const connect = async (j: TerminalJob, allowed: () => boolean) => {
    if (j === one && ++attempts === 1) throw new ServiceError('temporary', 503);
    return f.channel(j, allowed);
  };
  const step = () => f.terminals.step([one, two], target, connect, () => undefined);
  step(); await until(() => opened.has(two.id), t.signal);
  step(); await setImmediate(); assert.equal(attempts, 1);
  authorized = false; f.advance(.125); step();
  await until(() => { step(); return opened.has(one.id) && ended.has(two.id); }, t.signal);
  assert.equal(attempts, 2);
  f.advance(300);
  await until(() => { step(); return ended.has(one.id); }, t.signal);
  await f.terminals.close();
  assert.equal(opened.size, 2);
});

test('one runner yields one lock per terminal even across local and remote callers', () => {
  const runner = {}, first = terminalAttachments(runner), second = terminalAttachments(runner);
  const release = first.claim('machine', 'terminal');
  assert.throws(() => second.claim('machine', 'terminal'), { status: 409 });
  const independent = second.claim('machine', 'other'); independent();
  release();
  second.claim('machine', 'terminal')();
});

test('terminal relay rejects oversized input and disconnects a blocked output writer', async t => {
  t.mock.timers.enable({ apis: ['setTimeout'] });
  for (const scenario of ['input', 'output'] as const) {
    const id = randomUUID(), generation = randomUUID();
    const broker = createSessionUpgradeHandler({ async request(command) {
      if (command.type === 'terminal-sessions.attach') return { id, generation, capability: 'pty' };
      return { authorized: true };
    } }, { terminal: true });
    const blocked = Promise.withResolvers<void>();
    class Wire extends Duplex {
      readonly ready = Promise.withResolvers<void>();
      constructor(private readonly viewer: boolean) { super(); }
      override _read() {}
      override _write(chunk: Buffer, _encoding: BufferEncoding, done: (error?: Error | null) => void) {
        if (chunk[0] === 0x81) this.ready.resolve();
        if (this.viewer && chunk[0] === 0x82) blocked.resolve();
        else done();
      }
    }
    const attach = (side: 'hosts' | 'machines', socket: Wire) => {
      const headers = { host: 'fixture', upgrade: 'websocket', connection: 'upgrade', 'sec-websocket-version': '13',
        'sec-websocket-key': Buffer.alloc(16).toString('base64'), 'sec-websocket-protocol': 'canaveral-session-v1',
        authorization: 'Bearer ' + 'a'.repeat(43) };
      const request = { method: 'GET', url: `/v1/${side}/${randomUUID()}/terminal-sessions/${id}/${generation}`,
        headers, rawHeaders: Object.entries(headers).flat() };
      return broker.handle(request as IncomingMessage, socket, Buffer.alloc(0));
    };
    const host = new Wire(false), consumer = new Wire(true);
    const hostWork = attach('hosts', host), consumerWork = attach('machines', consumer);
    try {
      await Promise.all([host.ready.promise, consumer.ready.promise]);
      if (scenario === 'input') {
        // The parser must refuse the advertised length before reading a mask or payload.
        consumer.push(Buffer.from([0x81, 0xfe, 0x40, 0x01]));
      } else {
        host.push(Buffer.from([0x82, 0x81, 0, 0, 0, 0, 65]));
        await blocked.promise;
        t.mock.timers.tick(5_000);
      }
      await Promise.all([hostWork, consumerWork]);
      assert.ok(host.destroyed && consumer.destroyed);
    } finally { broker.close(); }
  }
});
