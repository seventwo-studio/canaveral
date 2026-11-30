#!/usr/bin/env node
import { createHash, randomBytes, randomUUID } from 'node:crypto';
import { readFileSync } from 'node:fs';
import { request as httpRequest } from 'node:http';
import { request as httpsRequest } from 'node:https';
import { setTimeout as delay } from 'node:timers/promises';
import { getCACertificates } from 'node:tls';
import { parseArgs } from 'node:util';

const usage = 'node script/smoke.mjs --url <controller URL> --token-file <path> --template <id> [--ca-file <path>] [--name <prefix>] [--timeout-seconds N] [--keep-on-failure] [--json]';
const help = `${usage}

Use a personal API token with machines:read, machines:write and machines:access.
An administrator's personal token works. The admin scope is unnecessary.

The controller's operator credential is not intended for this command. It
creates an unowned, administrator-only machine. With --keep-on-failure, the
command leaves that machine for an administrator to remove.`;
const protocol = 'canaveral-session-v1';
const uuid = /^[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}$/i;
class SmokeError extends Error {}
class SmokeTimeout extends SmokeError {
  code = 'timeout';
  constructor(operation, outcome) {
    super('Timed out waiting for ' + operation + '.');
    this.operation = operation;
    this.outcome = outcome;
  }
}

function rejectDiagnostics() {
  const network = ['http', 'http2', 'https', 'tls', 'net'];
  const debug = (process.env.NODE_DEBUG ?? '').split(',').some(selector => {
    const pattern = selector.trim().replace(/[|\\{}()[\]^$+?.]/g, '\\$&').replaceAll('*', '.*');
    return network.some(category => new RegExp('^' + pattern + '$', 'i').test(category));
  });
  const flags = [process.env.NODE_OPTIONS, ...process.execArgv].join(' ');
  if (debug || process.env.NODE_DEBUG_NATIVE || process.env.SSLKEYLOGFILE ||
      /(?:^|[\s"'])--(?:trace[-_]tls|tls[-_]keylog)(?=$|[\s"'=])/.test(flags)) {
    throw new SmokeError('Disable Node HTTP or TLS diagnostics before running the smoke check.');
  }
}

function options() {
  rejectDiagnostics();
  const { values } = parseArgs({ options: {
    url: { type: 'string' }, 'token-file': { type: 'string' }, template: { type: 'string' },
    'ca-file': { type: 'string' }, name: { type: 'string', default: 'smoke' },
    'timeout-seconds': { type: 'string', default: '120' }, 'keep-on-failure': { type: 'boolean' },
    json: { type: 'boolean' },
  } });
  const seconds = Number(values['timeout-seconds']);
  if (!values.url || !values['token-file'] || !values.template || values.template.length > 100 ||
      !values.name.trim() || values.name.length > 91 || /[\x00-\x1f\x7f]/.test(values.name) ||
      !/^\d+$/.test(values['timeout-seconds']) || seconds < 1 || seconds > 3600) {
    throw new SmokeError('Supply the controller URL, token file and template, a short name prefix, and a timeout of 1–3600 seconds.');
  }
  const url = new URL(values.url);
  if (url.pathname !== '/' || url.search || url.hash || url.username || url.password) {
    throw new SmokeError('Use the controller origin.');
  }
  let token, extraCa;
  try {
    token = readFileSync(values['token-file'], 'utf8').trim();
    extraCa = values['ca-file'] ? readFileSync(values['ca-file'], 'utf8') : undefined;
  } catch { throw new SmokeError('Could not read the token or CA file.'); }
  if (extraCa !== undefined && !/-----BEGIN CERTIFICATE-----[^-]+-----END CERTIFICATE-----/.test(extraCa)) {
    throw new SmokeError('The CA file must contain a PEM certificate.');
  }
  const ca = extraCa === undefined ? undefined : [...getCACertificates('default'), extraCa].join('\n');
  return { url, token, ca, template: values.template, prefix: values.name, timeout: seconds * 1000,
    keep: values['keep-on-failure'], json: values.json };
}

function context(timeout, signal) {
  const deadline = performance.now() + timeout;
  const active = signal ?? new AbortController().signal;
  return label => {
    if (active.aborted) throw new SmokeError('Interrupted by ' + active.reason + '.');
    const ms = Math.ceil(deadline - performance.now());
    if (ms < 1) throw new SmokeTimeout(label);
    return { timeoutMs: ms, signal: active };
  };
}

async function poll(remaining, label, check) {
  for (;;) {
    const result = await check();
    if (result) return result;
    const { timeoutMs, signal } = remaining(label());
    await delay(Math.min(250, timeoutMs), undefined, { signal });
  }
}

function record(value) {
  if (!value || typeof value !== 'object' || Array.isArray(value)) throw new SmokeError('Expected a controller JSON object.');
  return value;
}

function list(value, key) {
  if (!Array.isArray(value[key])) throw new SmokeError('Controller response omitted ' + key + '.');
  return value[key].map(record);
}

function phaseOf(machine) {
  const observed = ['pending', 'starting', 'running', 'stopping', 'stopped', 'error', 'unknown'].includes(machine.observed)
    ? machine.observed : 'unrecognized';
  if (observed !== 'running') return observed;
  if (['pending', 'failed'].includes(machine.preparation?.state)) return 'preparation ' + machine.preparation.state;
  if (machine.template?.guestAccess && machine.guestConnectionReady !== true) return 'guest connection pending';
  return machine.ready === true ? 'ready' : 'running without readiness';
}

function pngInfo(bytes, decodePng) {
  const width = bytes.length >= 24 ? bytes.readUInt32BE(16) : 0;
  const height = bytes.length >= 24 ? bytes.readUInt32BE(20) : 0;
  if (width < 64 || height < 64 || width > 8192 || height > 8192 || width * height > 16_777_216) {
    throw new SmokeError('Screenshot dimensions are outside the smoke check limits.');
  }
  let image;
  try { image = decodePng(bytes, width, height); } catch { throw new SmokeError('Screenshot is not a supported, decodable PNG.'); }
  if (!image.rgb.some((value, index, rgb) => value !== rgb[index % 3])) return null;
  return { width, height, bytes: bytes.length };
}

// The SDK's upgrade allowlist covers lease, live-view and video paths. Owner
// displays use the same session protocol on their own controller attachment path.
function openOwnerDisplay(config, path, signal) {
  const secure = config.url.protocol === 'https:';
  const key = randomBytes(16).toString('base64');
  const expected = createHash('sha1').update(key + '258EAFA5-E914-47DA-95CA-C5AB0DC85B11').digest('base64');
  return new Promise((resolve, reject) => {
    const fail = () => reject(signal.reason?.name === 'TimeoutError'
      ? new SmokeTimeout('owner display attachment')
      : new SmokeError('Owner display attachment failed.'));
    const request = (secure ? httpsRequest : httpRequest)(new URL(path, config.url), {
      agent: false, signal,
      ...(secure ? { ca: config.ca, minVersion: 'TLSv1.2', rejectUnauthorized: true } : {}),
      headers: { Authorization: 'Bearer ' + config.token, Connection: 'Upgrade', Upgrade: 'websocket',
        'Sec-WebSocket-Key': key, 'Sec-WebSocket-Version': '13', 'Sec-WebSocket-Protocol': protocol },
    });
    request.once('error', fail);
    request.once('response', response => { response.destroy(); fail(); });
    request.once('upgrade', (response, socket, head) => {
      if (response.statusCode !== 101 || response.headers['sec-websocket-accept'] !== expected ||
          response.headers['sec-websocket-protocol'] !== protocol || response.headers['sec-websocket-extensions'] !== undefined) {
        socket.destroy();
        fail();
        return;
      }
      socket.pause();
      resolve({ socket, head });
    });
    request.end();
  });
}

async function probeDesktop(config, sdk, visual, api, machinePath, remaining, probe) {
  const id = randomUUID();
  const path = machinePath + '/display-sessions';
  const machineId = machinePath.split('/').at(-1);
  const session = await api(remaining, 'open owner display', 'POST', path, { id });
  if (session.id !== id || session.machineId !== machineId || !uuid.test(session.generation)) {
    throw new SmokeError('Controller returned a mismatched display session.');
  }
  const limits = remaining('owner display attachment');
  const signal = AbortSignal.any([limits.signal, AbortSignal.timeout(limits.timeoutMs)]);
  const connection = await sdk.SessionConnection.connect({
    openSession: () => openOwnerDisplay(config, path + '/' + id + '/' + session.generation, signal),
  }, path, id);
  const disconnect = () => connection.close();
  signal.addEventListener('abort', disconnect, { once: true });
  const step = async (operation, work) => {
    const budget = Math.min(30_000, remaining(operation).timeoutMs);
    try { return await work(budget); }
    catch (error) {
      if (signal.reason?.name === 'TimeoutError' ||
          (error.code === 'session_incomplete' && error.message.startsWith('Display response timed out'))) {
        throw new SmokeTimeout(operation);
      }
      throw error;
    }
  };
  try {
    if (signal.reason?.name === 'TimeoutError') throw new SmokeTimeout('owner display attachment');
    if (signal.aborted) throw new SmokeError('Owner display attachment was interrupted.');
    const ready = await step('owner display broker', ms => connection.receive(ms));
    if (ready === null) throw new SmokeTimeout('owner display broker');
    if (ready?.type !== 'ready' || ready.capability !== 'display' || ready.sessionId !== id ||
        ready.generation !== session.generation) throw new SmokeError('Owner display broker did not confirm readiness.');
    const display = await step('desktop handshake', timeoutMs => visual.DisplayClient.connect(connection, { timeoutMs, decodeImage: visual.decodePng }));
    const frame = 'non-blank desktop frame';
    probe.frame = await poll(remaining, () => frame,
      async () => pngInfo(await step(frame, ms => display.screenshot(ms)), visual.decodePng));
    if (await step('desktop input ownership', ms => display.takeControl(ms)) !== 'owned') {
      throw new SmokeError('Owner display did not grant input control.');
    }
    await step('desktop key', () => display.pressKey(0xffe1)); // Tap Shift without typing into the guest.
    if (await step('desktop input release', ms => display.releaseControl(ms)) !== 'view-only') {
      throw new SmokeError('Owner display did not confirm input release.');
    }
    probe.key = 'Shift';
  } finally {
    disconnect();
    signal.removeEventListener('abort', disconnect);
  }
  // The broker closes the session when the attachment disconnects.
}

async function probeDevice(visual, api, path, remaining, probe, os) {
  async function operation(action, args = {}) {
    const id = randomUUID();
    const machineId = path.split('/').at(-1);
    const pending = receipt => {
      if (receipt.id !== id || receipt.machineId !== machineId) {
        throw new SmokeError('Controller returned a mismatched device operation.');
      }
      return ['queued', 'running'].includes(receipt.state);
    };
    let receipt = await api(remaining, action, 'POST', path + '/operations', { id, action, arguments: args });
    if (pending(receipt)) {
      receipt = await poll(remaining, () => action + ' receipt', async () => {
        const current = await api(remaining, action + ' receipt', 'GET', '/v1/operations/' + id);
        return pending(current) ? false : current;
      });
    }
    if (receipt.state !== 'succeeded') throw new SmokeError('Device operation did not succeed (' + action + ').');
    return receipt.result;
  }
  async function capture() {
    const screenshot = await operation('screenshot');
    if (screenshot?.mediaType !== 'image/png' || typeof screenshot.data !== 'string') {
      throw new SmokeError('Device screenshot receipt did not contain PNG data.');
    }
    const bytes = Buffer.from(screenshot.data, 'base64');
    if (bytes.length > 4 * 1024 * 1024 || bytes.toString('base64') !== screenshot.data) {
      throw new SmokeError('Device screenshot receipt contains invalid PNG data.');
    }
    const image = pngInfo(bytes, visual.decodePng);
    if (!image) throw new SmokeError('Screenshot contains only one color.');
    return image;
  }
  probe.before = await capture();
  const key = os === 'android' ? 'KEYCODE_HOME' : 'HOME';
  await operation('key', { key });
  probe.key = key;
  probe.after = await capture();
}

const definiteRefusal = error => error.status >= 400 && error.status < 500 && error.outcome !== 'unknown';

function describe(error) {
  if (error instanceof SmokeError) return error.message;
  if (Number.isInteger(error.status)) {
    const code = /^[a-z][a-z_]{0,63}$/.test(error.code) ? ', ' + error.code : '';
    return 'Controller request failed (HTTP ' + error.status + code + ').';
  }
  if (error.code === 'tls_verification_failed') return 'Controller TLS verification failed.';
  return 'Request or session could not be confirmed.';
}

function failureDetails(phase, error) {
  return { phase, ...(error instanceof SmokeTimeout ? { operation: error.operation, code: error.code } : {}),
    message: describe(error) };
}

async function smoke(config, sdk, visual, transport) {
  const abort = new AbortController();
  const interrupt = { SIGINT: () => abort.abort('SIGINT'), SIGTERM: () => abort.abort('SIGTERM') };
  for (const [signal, handler] of Object.entries(interrupt)) process.on(signal, handler);

  const requestId = randomUUID();
  const create = { id: requestId, name: config.prefix + '-' + requestId.slice(0, 8), templateId: config.template };
  const evidence = { template: config.template, requestId, machineId: null, host: null, timingsMs: {},
    probe: null, cleanup: { state: 'not-needed', reservations: 'unavailable-to-account' } };
  let attemptedCreate = false;
  let phase;
  const timed = async (name, work) => {
    phase = name;
    const start = performance.now();
    try { return await work(); }
    finally { evidence.timingsMs[name] = Math.round(performance.now() - start); }
  };
  const api = async (remaining, label, method, path, body) => {
    const limits = remaining(label);
    try {
      const { json } = await transport.call(method, path, body, [200, 201], method === 'POST', body?.id, limits);
      return record(json);
    } catch (error) {
      if (error.code === 'timeout') throw new SmokeTimeout(label, error.outcome);
      throw error;
    }
  };
  const adopt = machine => {
    if (machine.id !== requestId || machine.name !== create.name || machine.template?.id !== config.template ||
        !uuid.test(machine.hostId)) {
      throw new SmokeError('Controller returned a mismatched machine. Inspect the original request ID.');
    }
    evidence.machineId = machine.id;
    evidence.host = machine.hostId;
    return machine;
  };
  const remaining = context(config.timeout, abort.signal);
  try {
    await timed('preflight', async () => {
      const health = await api(remaining, 'controller health', 'GET', '/healthz');
      if (typeof health.version === 'string') evidence.controllerVersion = health.version;
      const templates = list(await api(remaining, 'template catalogue', 'GET', '/v1/templates'), 'templates');
      if (!templates.some(template => template.id === config.template && template.online && template.accepting)) {
        throw new SmokeError('The requested template is not offered by an online, accepting host.');
      }
      const inventory = list(await api(remaining, 'owned inventory', 'GET', '/v1/machines'), 'machines');
      if (inventory.some(machine => machine.id === requestId)) throw new SmokeError('The generated request ID already exists.');
    });
    let machine = await timed('create', async () => {
      remaining('machine creation');
      attemptedCreate = true;
      try {
        const created = adopt(await api(remaining, 'machine creation', 'POST', '/v1/machines', create));
        if (!uuid.test(created.ownerId)) throw new SmokeError('The created machine has no account owner. Use an account credential.');
        return created;
      }
      catch (error) { if (definiteRefusal(error)) attemptedCreate = false; throw error; }
    });
    const path = '/v1/machines/' + evidence.machineId;
    machine = await timed('ready', () => poll(remaining, () => 'ready (' + phaseOf(machine) + ')', async () => {
      machine = await api(remaining, 'ready (' + phaseOf(machine) + ')', 'GET', path);
      if (machine.observed === 'error' || machine.preparation?.state === 'failed') {
        throw new SmokeError('Machine failed during ' + phaseOf(machine) + '.');
      }
      return machine.observed === 'running' && machine.ready === true ? machine : false;
    }));
    await timed('probe', async () => {
      const { os, mode, guestAccess } = record(machine.template);
      if (['android', 'ios'].includes(os) && mode === 'device') {
        evidence.probe = { kind: os };
        await probeDevice(visual, api, path, remaining, evidence.probe, os);
      } else if (mode === 'desktop' && guestAccess === true) {
        evidence.probe = { kind: 'desktop' };
        await probeDesktop(config, sdk, visual, api, path, remaining, evidence.probe);
      } else if (mode === 'headless') {
        evidence.probe = { kind: 'readiness', ready: true };
      } else {
        throw new SmokeError('This template does not expose a supported screen probe.');
      }
      remaining('probe completion');
    });
  } catch (error) {
    evidence.failure = failureDetails(phase, abort.signal.aborted ? new SmokeError('Interrupted by ' + abort.signal.reason + '.') : error);
  }

  try {
    if (attemptedCreate && evidence.failure && config.keep) {
      evidence.cleanup.state = evidence.machineId ? 'kept' : 'create-unconfirmed';
    } else if (attemptedCreate) {
      // Workload timeout or SIGINT/SIGTERM cannot consume the cleanup budget.
      const cleanup = context(Math.max(config.timeout, 30_000));
      if (!evidence.machineId) {
        await timed('recoverCreate', () => poll(cleanup, () => 'original create receipt', async () => {
          try { return adopt(await api(cleanup, 'original create receipt', 'POST', '/v1/machines', create)); }
          catch (error) { if (error.outcome === 'unknown') return false; throw error; }
        }));
      }
      const path = '/v1/machines/' + evidence.machineId;
      async function retry(label, method, route, body, check) {
        return poll(cleanup, () => label, async () => {
          try { return check(await api(cleanup, label, method, route, body)); }
          catch (error) { if (error.outcome === 'unknown') return false; throw error; }
        });
      }
      await timed('stop', async () => {
        await retry('stop request', 'POST', path + '/desired', { state: 'stopped' }, reply => reply);
        await retry('confirmed stop', 'GET', path, undefined, machine => machine.desired === 'stopped' && machine.observed === 'stopped');
        evidence.cleanup.stopped = true;
      });
      await timed('delete', async () => {
        const id = randomUUID();
        evidence.cleanup.deleteRequestId = id;
        let deletionState = 'queued';
        await poll(cleanup, () => 'owned removal (' + deletionState + ')', async () => {
          let receipt;
          try { receipt = await api(cleanup, 'owned removal (' + deletionState + ')', 'POST', path + '/delete', { id }); }
          catch (error) { if (error.outcome === 'unknown') return false; throw error; }
          if (receipt.id !== id || receipt.machineId !== evidence.machineId ||
              !['queued', 'running', 'blocked', 'complete'].includes(receipt.state)) {
            throw new SmokeError('Controller returned a mismatched deletion receipt.');
          }
          deletionState = receipt.state;
          return deletionState === 'complete';
        });
        const inventory = list(await api(cleanup, 'owned inventory after deletion', 'GET', '/v1/machines'), 'machines');
        if (inventory.some(machine => machine.id === evidence.machineId)) throw new SmokeError('Deleted machine is still listed.');
        evidence.cleanup.state = 'confirmed';
      });
    }
  } catch (error) {
    evidence.cleanup.state = 'unproven';
    evidence.cleanup.failure = failureDetails(phase, error);
  } finally {
    for (const [signal, handler] of Object.entries(interrupt)) process.off(signal, handler);
  }
  if (abort.signal.aborted && !evidence.failure) evidence.failure = { phase, message: 'Interrupted by ' + abort.signal.reason + '.' };
  return evidence;
}

if (process.argv.length === 3 && process.argv[2] === '--help') {
  console.log(help);
  process.exit(0);
}

let config, sdk, visual, transport;
try {
  config = options();
  sdk = await import('canaveral-machines/sdk');
  visual = await import('canaveral-machines/visual-sdk');
  transport = new sdk.Transport({ baseUrl: config.url.href, allowLoopbackHttp: true, ca: config.ca,
    timeoutMs: 10_000, maxResponseBytes: 8 * 1024 * 1024 }, config.token);
} catch (error) {
  const message = error.code === 'ERR_MODULE_NOT_FOUND' ? 'Build the coordination SDK first with npm --prefix coordination run build.'
    : error instanceof SmokeError || (sdk && error instanceof sdk.ConsumerConfigurationError) ? error.message : 'Invalid smoke check arguments.';
  console.error(config?.token ? message.replaceAll(config.token, '[redacted]') : message);
  console.error(usage);
  process.exitCode = 2;
}
if (transport) {
  const evidence = await smoke(config, sdk, visual, transport);
  const { failure, cleanup } = evidence;
  process.exitCode = ['unproven', 'create-unconfirmed'].includes(cleanup.state) ? 3 : failure ? 1 : 0;
  const summary = [`Smoke ${process.exitCode === 0 ? 'passed' : 'failed'} for ${JSON.stringify(evidence.template)}.`,
    `Request ${evidence.requestId}${evidence.machineId ? ', machine ' + evidence.machineId + ' on host ' + evidence.host : ''}.`,
    failure ? `${failure.phase}: ${failure.message}` : `Probe: ${evidence.probe.kind}.`,
    `Cleanup: ${cleanup.state}.`,
    cleanup.failure ? `${cleanup.failure.phase}: ${cleanup.failure.message}` : '',
    cleanup.failure && cleanup.deleteRequestId ? `Deletion request ${cleanup.deleteRequestId}.` : '',
  ].filter(Boolean).join('\n');
  console.log((config.json ? JSON.stringify(evidence) : summary).replaceAll(config.token, '[redacted]'));
}
