import { appendFileSync, readFileSync, writeFileSync } from 'node:fs';
import { resolve } from 'node:path';
import { fileURLToPath } from 'node:url';

export const shards = Object.freeze(['typescript-parallel-1', 'typescript-parallel-2', 'typescript-timed-1', 'typescript-timed-2']);
// Jobs that call a reusable workflow must also return the completion output of
// its final step, so a skipped or truncated inner job cannot read as success.
export const proofJobs = Object.freeze(['browser-vm-image', ...shards]);
// The only step conditions a required job may use. Each runs a step on one
// platform of a matrix, once per shard group, or as an extra the operator
// requested; none can skip a test the job otherwise runs. Adding a form here
// is a policy change that needs review.
export const stepConditions = Object.freeze([
  "runner.os == 'Linux'",
  "runner.os == 'macOS'",
  "inputs.group == 'parallel' && startsWith(inputs.shard, '1/')",
  'inputs.verify_guest == true',
  "github.event_name == 'workflow_dispatch' && inputs.lease_helper_image != ''",
]);
// Diagnostics may upload after a failure; they cannot turn it into success.
export const failureUpload = 'failure()';
export const requiredJobs = Object.freeze([
  'browser-vm-image', ...shards, 'rust', 'core', 'validate', 'legacy-validation', 'dashboard',
  'model-conformance', 'runner-conformance', 'apple-satellite-conformance', 'native-compile',
  'remote-tls-acceptance', 'workflow-lint', 'container-images',
]);
// The only jobs a ready pull request may omit, and only when the planner finds
// that GitHub's merge tree leaves every input in their areas unchanged
// against the tested base. Each is a build-only lane or a self-contained suite
// whose inputs are closed within its areas: the browser VM disk, the macOS and
// Android native builds, the release container targets, and the lease TLC
// suites, which read only models/lease/ and a checksum-pinned TLC source archive.
// Every other job runs on every ready pull request. Main, merge queue groups,
// nightly and release validation and ci:full run all of them. Adding a job here
// is a policy change that needs review.
export const readyScoped = Object.freeze([
  'browser-vm-image', 'native-compile', 'container-images',
  'core/lease-proofs', 'core/lease-projection', 'core/lease-mutations', 'core/lease-witnesses',
]);

// Every core job the area map requires. A full run must report each one, so a
// core job cannot pass by being absent from the reusable workflow's results.
// The coverage check fails when a workflow job has no row in the area map.
const areas = JSON.parse(readFileSync(new URL('./ci-areas.json', import.meta.url), 'utf8'));
export const requiredCoreJobs = Object.freeze(Object.keys(areas.jobs)
  .filter(id => id.startsWith('core/')).map(id => id.slice('core/'.length)));
const object = value => value !== null && typeof value === 'object' && !Array.isArray(value);
const decode = value => { try { return JSON.parse(value); } catch { return undefined; } };

function proof(id, job) {
  return job?.result === 'success'
    && (!proofJobs.includes(id) || job.outputs?.completed === 'true')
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

// The ready-scoped jobs a ready pull request's run may skip: those its plan
// omits, for the merge commit this run tested. A plan for another commit, a
// draft plan and a plan without an omission list excuse nothing.
export function readyOmissions(plan, sha) {
  if (!object(plan) || !/^[\da-f]{40}$/i.test(sha ?? '') || plan.ready?.tree !== sha || plan.checkpoint
      || !Array.isArray(plan.omitted) || !object(plan.validate) || !object(plan.core)) return [];
  return plan.omitted.filter(id => readyScoped.includes(id)
    && (id.startsWith('core/') ? plan.core[id.slice(5)] : plan.validate[id]) === false);
}

export function gateErrors(results, cancelled = false, { full = false, tls = false, requireCheckpoint = false, ready } = {}) {
  if (cancelled) return ['The validation run was cancelled.'];
  if (results?.detect?.result !== 'success') return ['Change detection did not succeed.'];
  const reportedCore = decode(results.core?.outputs?.results);
  const plan = full ? {
    validate: Object.fromEntries(requiredJobs.map(id => [id, id !== 'remote-tls-acceptance' || tls])),
    core: Object.fromEntries([...new Set([...requiredCoreJobs, ...Object.keys(reportedCore ?? {})])].map(id => [id, true])),
  } : decode(results.detect.outputs?.plan);
  if (full && ready) {
    for (const id of readyOmissions(decode(results.detect.outputs?.plan), ready.sha)) {
      if (id.startsWith('core/')) plan.core[id.slice(5)] = false;
      else plan.validate[id] = false;
    }
  }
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
      if (!prefix && proofJobs.includes(id) && job.outputs?.completed !== 'true') errors.push(`${id} has no completion proof.`);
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

// A ready pull request's run tests GitHub's merge commit of its head into the
// base tip at the time of the event. Re-read the pull request and its base at
// gate time. Reject an older head or another target branch. Reject an older
// base unless its merge queue is confirmed to revalidate against the current
// base. See the repository settings in docs/core/testing.md.
export function freshnessErrors(tested, current) {
  if (!tested || !current) return ['Could not re-read the pull request and its base branch. Re-run this job.'];
  if (tested.parents !== 2 || ![tested.base, tested.head, current.base, current.head].every(sha => /^[\da-f]{40}$/i.test(sha ?? ''))
      || typeof tested.ref !== 'string' || !tested.ref) {
    return ['The tested commit is not a pull request merge commit with a known base.'];
  }
  const errors = [];
  if (current.ref !== tested.ref) errors.push(`The pull request now targets ${current.ref}; this run tested ${tested.ref}.`);
  if (current.head !== tested.head) errors.push(`The pull request head is now ${current.head}; this run tested ${tested.head}.`);
  if (current.ref === tested.ref && current.base !== tested.base && current.mergeQueue !== true) {
    errors.push(`Base branch ${tested.ref} moved from ${tested.base} to ${current.base} after this run's merge commit was made. `
      + 'Push, update the branch, or close and reopen the pull request to validate against the current base.');
  }
  return errors;
}

export async function readFreshness({ api, token, repository, sha, pr, ref, request = fetch, delays = [500, 1500] }) {
  if (!api || !token || !/^[\w.-]+\/[\w.-]+$/.test(repository ?? '') || !/^[\da-f]{40}$/i.test(sha ?? '')
      || !/^[1-9]\d*$/.test(String(pr ?? ''))) return {};
  const endpoint = new URL(`repos/${repository}/`, api.endsWith('/') ? api : api + '/');
  async function get(path) {
    for (let attempt = 0; ; attempt++) {
      try {
        const response = await request(new URL(path, endpoint), {
          headers: { Authorization: `Bearer ${token}`, Accept: 'application/vnd.github+json' },
          signal: AbortSignal.timeout(15_000),
        });
        if (response.ok) return await response.json();
      } catch {
        // Network errors may include internal URLs. Do not copy them to logs.
      }
      if (attempt >= delays.length) throw Error('GitHub API unavailable');
      await new Promise(done => setTimeout(done, delays[attempt]));
    }
  }
  try {
    const commit = await get(`commits/${sha}`);
    const pull = await get(`pulls/${pr}`);
    const branch = String(pull?.base?.ref ?? '');
    const tip = branch && await get('git/ref/heads/' + branch.split('/').map(encodeURIComponent).join('/'));
    const parents = Array.isArray(commit?.parents) ? commit.parents.map(parent => parent?.sha) : [];
    const tested = { parents: parents.length, base: parents[0], head: parents[1], ref };
    const current = { ref: branch, head: pull?.head?.sha, base: tip?.object?.sha };
    if (branch && branch === ref && current.base !== tested.base) {
      try {
        const path = 'rules/branches/' + encodeURIComponent(branch);
        for (let page = 1; ; page++) {
          const rules = await get(`${path}?per_page=100&page=${page}`);
          if (!Array.isArray(rules)) break;
          if (rules.some(rule => rule?.type === 'merge_queue')) {
            current.mergeQueue = true;
            break;
          }
          if (rules.length < 100) break;
        }
      } catch {
        // Keep the base-moved error when the queue cannot be confirmed.
      }
    }
    return { tested, current };
  } catch {
    return {};
  }
}

if (process.argv[1] && resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  if (process.env.UNCHANGED_INPUT === 'true') {
    // Label and title or body events on a ready pull request: the full run for
    // this head and base reports ci-required; this run proves nothing.
    console.log('No validation input changed. The ci-required check from the full run for this head stands.');
    process.exit(0);
  }
  const results = decode(process.env.RESULTS);
  const full = process.env.DRAFT_FEEDBACK !== 'true';
  // BASE_CHECK marks a ready pull request, the one full event that may omit
  // ready-scoped jobs its plan found unaffected.
  const ready = full && process.env.BASE_CHECK === 'true' ? { sha: process.env.GITHUB_SHA } : undefined;
  const errors = gateErrors(results, process.env.RUN_CANCELLED === 'true', {
    full, tls: process.env.TLS_REQUESTED === 'true', requireCheckpoint: !full, ready,
  });
  if (ready && process.env.GITHUB_STEP_SUMMARY) {
    const omitted = readyOmissions(decode(results?.detect?.outputs?.plan), ready.sha);
    appendFileSync(process.env.GITHUB_STEP_SUMMARY, [
      '## Ready validation',
      '- Omitted as unaffected by the merge tree: ' + (omitted.join(', ') || 'none'),
      '- Every other required job must succeed.',
      '',
    ].join('\n'));
  }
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
  if (process.env.BASE_CHECK === 'true') {
    const { tested, current } = await readFreshness({
      api: process.env.GITHUB_API_URL, token: process.env.GATE_TOKEN, repository: process.env.GITHUB_REPOSITORY,
      sha: process.env.GITHUB_SHA, pr: process.env.PR_NUMBER, ref: process.env.GITHUB_BASE_REF,
    });
    errors.push(...freshnessErrors(tested, current));
    if (current?.mergeQueue === true) {
      console.log('The merge queue revalidates against the current base.');
    }
  }
  for (const error of errors) console.error(error);
  if (errors.length) process.exitCode = 1;
}
