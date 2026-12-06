import { writeFileSync } from 'node:fs';
import { resolve } from 'node:path';
import { fileURLToPath } from 'node:url';

export const shards = Object.freeze(['typescript-parallel-1', 'typescript-parallel-2', 'typescript-timed-1', 'typescript-timed-2']);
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
  const check = (flags, jobs, prefix = '') => {
    for (const [id, selected] of Object.entries(flags)) {
      if (['core', 'remote-tls-acceptance'].includes(id)) continue;
      if (!selected && (!jobs?.[id] || jobs[id].result === 'skipped')) continue;
      const name = prefix + id;
      if (proof(name, jobs?.[id])) pending.delete(name);
      else pending.add(name);
    }
  };
  check(plan.validate, results);
  check(plan.core, decode(results.core?.outputs?.results), 'core/');
  return { version: 1, ...plan.checkpoint, pending: [...pending].sort() };
}

export function gateErrors(results, cancelled = false) {
  if (cancelled) return ['The validation run was cancelled.'];
  if (results?.detect?.result !== 'success') return ['Change detection did not succeed.'];
  const plan = decode(results.detect.outputs?.plan);
  if (!object(plan?.validate) || !object(plan?.core)
      || !['validate', 'workflow-lint', 'core', ...shards].every(id => Object.hasOwn(plan.validate, id))
      || plan.validate.validate !== true || plan.validate['workflow-lint'] !== true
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
      if (job?.result === 'skipped' && expected[id] === false) continue;
      if (job?.result !== 'success') { errors.push(`${prefix}${id} did not succeed (${job?.result ?? 'missing'}).`); continue; }
      if (!prefix && shards.includes(id) && job.outputs?.completed !== 'true') errors.push(`${id} has no completion proof.`);
      if (!prefix && id === 'validate' && job.outputs?.['core-coverage'] !== 'true') errors.push('The core coverage check did not complete successfully.');
    }
  }
  const { detect, ...top } = results;
  check(plan.validate, top);
  if (top.core?.result === 'success') check(plan.core, decode(top.core.outputs?.results), 'core/');
  return errors;
}

if (process.argv[1] && resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  const results = decode(process.env.RESULTS);
  const errors = gateErrors(results, process.env.RUN_CANCELLED === 'true');
  const checkpoint = jobCheckpoint(results);
  if (checkpoint && process.env.GITHUB_EVENT_NAME === 'pull_request') {
    writeFileSync('ci-state.json', JSON.stringify(checkpoint));
  }
  for (const error of errors) console.error(error);
  if (errors.length) process.exitCode = 1;
}
