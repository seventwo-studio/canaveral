import { appendFileSync, writeFileSync } from 'node:fs';
import { resolve } from 'node:path';
import { fileURLToPath } from 'node:url';

export const shards = Object.freeze(['typescript-parallel-1', 'typescript-parallel-2', 'typescript-timed-1', 'typescript-timed-2']);
export const requiredJobs = Object.freeze([
  'browser-vm-image', ...shards, 'rust', 'core', 'validate', 'legacy-validation', 'dashboard',
  'model-conformance', 'runner-conformance', 'apple-satellite-conformance', 'native-compile',
  'remote-tls-acceptance', 'workflow-lint', 'container-images',
]);
const object = value => value !== null && typeof value === 'object' && !Array.isArray(value);
const decode = value => { try { return JSON.parse(value); } catch { return undefined; } };

function proof(id, job) {
  return job?.result === 'success'
    && (!shards.includes(id) || job.outputs?.completed === 'true')
    && (id !== 'validate' || job.outputs?.['core-coverage'] === 'true');
}

export function jobCheckpoint(results) {
  const plan = results?.detect?.result === 'success' ? decode(results.detect.outputs?.plan) : undefined;
  if (!plan?.checkpoint || !object(plan.validate) || !object(plan.core)) return undefined;
  const pending = new Set(plan.carried ?? []);
  const passed = { ...plan.reused };
  const check = (flags, jobs, prefix = '') => {
    for (const [id, selected] of Object.entries(flags)) {
      if (['core', 'remote-tls-acceptance'].includes(id)) continue;
      if (!selected && (!jobs?.[id] || jobs[id].result === 'skipped')) continue;
      const name = prefix + id;
      if (proof(name, jobs?.[id])) {
        pending.delete(name);
        if (plan.fingerprints?.[name]) passed[name] = plan.fingerprints[name];
      } else {
        pending.add(name);
        delete passed[name];
      }
    }
  };
  check(plan.validate, results);
  check(plan.core, decode(results.core?.outputs?.results), 'core/');
  return { version: 2, ...plan.checkpoint, fingerprints: plan.fingerprints ?? {}, passed, pending: [...pending].sort() };
}

export function gateErrors(results, cancelled = false, { full = false, tls = false, requireCheckpoint = false } = {}) {
  if (cancelled) return ['The validation run was cancelled.'];
  if (results?.detect?.result !== 'success') return ['Change detection did not succeed.'];
  const reportedCore = decode(results.core?.outputs?.results);
  const plan = full ? {
    validate: Object.fromEntries(requiredJobs.map(id => [id, id !== 'remote-tls-acceptance' || tls])),
    core: Object.fromEntries([...new Set(['foundation', 'linux-capabilities', ...Object.keys(reportedCore ?? {})])].map(id => [id, true])),
  } : decode(results.detect.outputs?.plan);
  if (!object(plan?.validate) || !object(plan?.core)
      || !['validate', 'workflow-lint', 'core', ...shards].every(id => Object.hasOwn(plan.validate, id))
      || plan.validate.validate !== true || plan.validate['workflow-lint'] !== true
      || requireCheckpoint && !object(plan.checkpoint)
      || !Object.keys(plan.core).length || plan.validate.core !== Object.values(plan.core).some(value => value === true)) {
    return ['Missing or invalid job plan.'];
  }
  const errors = [];
  function check(expected, actual, prefix = '') {
    if (!object(actual)) { errors.push(`Missing ${prefix || 'validation '}job results.`); return; }
    for (const id of new Set([...Object.keys(expected), ...Object.keys(actual)])) {
      if (!Object.hasOwn(expected, id) || typeof expected[id] !== 'boolean') {
        errors.push(`Invalid or missing selection for ${prefix}${id}.`);
        continue;
      }
      const job = actual[id];
      if (job?.result === 'skipped' && expected[id] === false) {
        const name = prefix + id;
        if (!plan.checkpoint || name === 'core' || name === 'remote-tls-acceptance'
                || plan.reused?.[name] && plan.reused[name] === plan.fingerprints?.[name]
            || Array.isArray(plan.unaffected) && plan.unaffected.includes(name)
              && /^[a-f0-9]{64}$/.test(plan.fingerprints?.[name] ?? '')) continue;
        errors.push(name + ' skipped without a matching input proof.');
        continue;
      }
      if (job?.result !== 'success') { errors.push(`${prefix}${id} did not succeed (${job?.result ?? 'missing'}).`); continue; }
      if (!prefix && shards.includes(id) && job.outputs?.completed !== 'true') errors.push(`${id} has no completion proof.`);
      if (!prefix && id === 'validate' && job.outputs?.['core-coverage'] !== 'true') errors.push('The core coverage check did not complete successfully.');
    }
  }
  const { detect, ...top } = results;
  check(plan.validate, top);
  if (top.core?.result === 'success') check(plan.core, reportedCore, 'core/');
  else if (!full && plan.checkpoint && top.core?.result === 'skipped') {
    const skipped = Object.fromEntries(Object.keys(plan.core).map(id => [id, { result: 'skipped' }]));
    check(plan.core, skipped, 'core/');
  }
  return errors;
}

if (process.argv[1] && resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  const results = decode(process.env.RESULTS);
  const full = process.env.DRAFT_FEEDBACK !== 'true';
  const errors = gateErrors(results, process.env.RUN_CANCELLED === 'true', {
    full, tls: process.env.TLS_REQUESTED === 'true', requireCheckpoint: !full,
  });
  if (!full && process.env.GITHUB_STEP_SUMMARY) {
    const plan = decode(results?.detect?.outputs?.plan);
    const nested = decode(results?.core?.outputs?.results) ?? {};
    const outcomes = [...Object.entries(results ?? {}).filter(([id]) => id !== 'core' || !Object.keys(nested).length),
      ...Object.entries(nested).map(([id, job]) => ['core/' + id, job])];
    const ran = outcomes.filter(([, job]) => job?.result && job.result !== 'skipped')
      .map(([id, job]) => id + ' (' + job.result + ')');
    appendFileSync(process.env.GITHUB_STEP_SUMMARY, [
      '## Draft validation',
      '- Ran: ' + (ran.join(', ') || 'none'),
      '- Reused success: ' + (Object.keys(plan?.reused ?? {}).join(', ') || 'none'),
      '- Skipped as unaffected: ' + (plan?.unaffected?.join(', ') || 'none'),
      '',
    ].join('\n'));
  }
  const checkpoint = full ? undefined : jobCheckpoint(results);
  if (checkpoint && process.env.GITHUB_EVENT_NAME === 'pull_request') {
    writeFileSync('ci-state.json', JSON.stringify(checkpoint));
  }
  for (const error of errors) console.error(error);
  if (errors.length) process.exitCode = 1;
}
