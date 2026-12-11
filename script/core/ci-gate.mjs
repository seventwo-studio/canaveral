import { execFileSync } from 'node:child_process';
import { appendFileSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';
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

// Reads JSON, or the raw bytes of a download, from the repository's REST
// API, retrying after each delay. The error names no URL: network errors may
// include internal addresses.
function repositoryReader({ api, token, repository, request, delays }) {
  const endpoint = new URL(`repos/${repository}/`, api.endsWith('/') ? api : api + '/');
  return async function get(path, binary = false) {
    for (let attempt = 0; ; attempt++) {
      try {
        const response = await request(new URL(path, endpoint), {
          headers: { Authorization: `Bearer ${token}`, Accept: 'application/vnd.github+json' },
          signal: AbortSignal.timeout(15_000),
        });
        if (response.ok) return binary ? Buffer.from(await response.arrayBuffer()) : await response.json();
      } catch {
        // Network errors may include internal URLs. Do not copy them to logs.
      }
      if (attempt >= delays.length) throw Error('GitHub API unavailable');
      await new Promise(done => setTimeout(done, delays[attempt]));
    }
  };
}

export async function readFreshness({ api, token, repository, sha, pr, ref, request = fetch, delays = [500, 1500] }) {
  if (!api || !token || !/^[\w.-]+\/[\w.-]+$/.test(repository ?? '') || !/^[\da-f]{40}$/i.test(sha ?? '')
      || !/^[1-9]\d*$/.test(String(pr ?? ''))) return {};
  const get = repositoryReader({ api, token, repository, request, delays });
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

// On a ready pull request, a label other than `ci:full` or a title or body
// edit changes no validation input, but it still starts a run of this
// workflow for the head commit. GitHub then reads `ci-required` from that
// newest run's check suite and ignores the one in the full run's older suite,
// so a run without its own `ci-required` leaves the pull request unmergeable.
// That run skips every job, and its gate reports the `ci-required`
// conclusion of the newest full run of the same pull request for the same
// head commit and base branch, waiting while that run is still in progress.
// carryTitle only labels the run for people; carryVerdict reads it in one
// case only, where selecting on it can only fail closed.
export const carryTitle = 'Carry forward ci-required (unchanged input)';

// Every full ready pull request run's gate records whose run it is, success
// or failure, in an artifact named for the run attempt. GitHub's own record of
// a run's pull requests is computed live from open pull requests that share
// its head, so it cannot tell a stacked pull request's run or a run against
// an earlier base from this pull request's run; the proof is fixed when the
// run's gate decides.
export const proofName = 'ci-required-proof';
export const proofFile = 'ci-required-proof.json';
export function gateProof({ repository, pr, run, attempt, tested, ref, passed }) {
  return { version: 1, repository, pr: Number(pr), run: Number(run), attempt: Number(attempt),
    head: tested?.head ?? null, baseRef: ref ?? null, baseSha: tested?.base ?? null, passed: passed === true };
}

// Runs that may hold the full result for this head: pull request runs of this
// workflow for the same head commit, head repository and head branch, other
// than this one, newest first. Which pull request and base a run belongs to is
// read from its proof (see proofVerdict), not from the run's live list.
export function carryCandidates(runs, { self, head, repo, branch }) {
  if (!Number.isSafeInteger(repo) || typeof branch !== 'string' || !branch) return [];
  return (Array.isArray(runs) ? runs : [])
    .filter(run => object(run) && Number.isSafeInteger(run.id) && run.id !== self && run.head_sha === head
      && run.event === 'pull_request' && run.head_repository?.id === repo && run.head_branch === branch)
    .sort((a, b) => b.id - a.id);
}

// What one candidate run's jobs say. Any run still in progress is waited for,
// a full run and another carried run alike: a newer carried run cancels an
// older one, which then finishes and is judged here. A finished run is judged
// by its jobs, not by its author-controlled title: every full run, draft or
// ready, runs `validate`, and a carried run or a run from before carried runs
// existed (`ci-unchanged`) skips it. A finished run with no jobs was cancelled
// before it started; it is passed over only if it is titled as a carried run
// (a newer edit replaced it while it was pending), and fails closed otherwise.
// A full run needs its proof; a draft run reports `ci-draft` and fails.
export function carryVerdict(run, jobs) {
  if (run?.status !== 'completed') return { state: 'wait', message: `Waiting for run ${run?.id} to finish.` };
  if (!Array.isArray(jobs)) return { state: 'fail', message: `Could not read the jobs of run ${run.id}.` };
  if (!jobs.length) {
    return run.display_title === carryTitle ? { state: 'skip' }
      : { state: 'fail', message: `Run ${run.id} for this head was cancelled before any job started. Push a commit or add the ci:full label.` };
  }
  const validate = jobs.filter(job => job?.name === 'validate');
  if (jobs.some(job => job?.name === 'ci-unchanged') || validate.length === 1 && validate[0].conclusion === 'skipped') return { state: 'skip' };
  if (validate.length !== 1) return { state: 'fail', message: `Run ${run.id} for this head did not run validate.` };
  const gates = jobs.filter(job => job?.name === 'ci-required');
  if (gates.length !== 1) return { state: 'fail', message: `Full run ${run.id} for this head reported no ci-required job.` };
  return { state: 'proof', passed: gates[0].status === 'completed' && gates[0].conclusion === 'success',
    conclusion: gates[0].conclusion ?? gates[0].status };
}

// What a full run's proof says about it. A proof for another pull request (a
// stacked pull request from the same branch) or for an earlier base of this
// one (before a retarget) passes the run over. A missing or inconsistent proof
// fails closed. The run passes only if its gate job and its proof both passed.
export function proofVerdict(run, gate, proof, { repository, pr, head, base }) {
  if (!object(proof)) {
    return { state: 'fail', message: `Full run ${run.id} for this head has no readable ${proofName} artifact. Push a commit or add the ci:full label.` };
  }
  if (proof.version !== 1 || proof.repository !== repository || proof.run !== run.id || proof.attempt !== run.run_attempt
      || !Number.isSafeInteger(proof.pr) || typeof proof.baseRef !== 'string' || typeof proof.passed !== 'boolean') {
    return { state: 'fail', message: `The ${proofName} artifact of run ${run.id} does not describe that run.` };
  }
  if (proof.pr !== pr || proof.baseRef !== base) return { state: 'skip' };
  if (!proof.passed || !gate.passed || proof.head !== head) {
    return { state: 'fail', message: `ci-required in full run ${run.id} for this head concluded ${gate.passed && !proof.passed ? 'failure' : gate.conclusion}. `
      + 'After a re-run of that run passes, re-run this job.' };
  }
  return { state: 'pass', message: `Full run ${run.id} for this head and base passed ci-required.` };
}

function unzip(bytes, file) {
  const directory = mkdtempSync(join(tmpdir(), 'canaveral-ci-proof-'));
  try {
    writeFileSync(join(directory, 'proof.zip'), bytes);
    return JSON.parse(execFileSync('unzip', ['-p', join(directory, 'proof.zip'), file], { encoding: 'utf8', maxBuffer: 64_000, timeout: 5000 }));
  } finally { rmSync(directory, { recursive: true, force: true }); }
}

// Reports the ci-required conclusion of the newest full run of this pull
// request for this run's head commit and the current base. Returns the errors
// that fail the gate; none means it passed. Fails closed on a moved head, an
// unreadable API or proof, a full run that is still running after the given
// number of polls, and no full run after `grace` polls (GitHub can list a
// just-created run late).
export async function carryForward({ api, token, repository, run, pr, request = fetch, delays = [1000, 5000, 15000],
  interval = 60_000, polls = Infinity, grace = 3, wait = ms => new Promise(done => setTimeout(done, ms)), log = console.log }) {
  if (!api || !token || !/^[\w.-]+\/[\w.-]+$/.test(repository ?? '') || !/^[1-9]\d*$/.test(String(run ?? ''))
      || !/^[1-9]\d*$/.test(String(pr ?? ''))) return ['Missing the run context needed to carry ci-required forward.'];
  const get = repositoryReader({ api, token, repository, request, delays });
  const self = Number(run);
  try {
    const own = await get(`actions/runs/${self}`);
    const head = own?.head_sha;
    if (!/^[\da-f]{40}$/i.test(head ?? '') || !Number.isSafeInteger(own?.workflow_id)
        || !Number.isSafeInteger(own?.head_repository?.id) || typeof own?.head_branch !== 'string' || !own.head_branch) {
      return ['Could not read this run\'s head commit, branch and workflow.'];
    }
    async function jobs(id) {
      const all = [];
      for (let page = 1; page <= 10; page++) {
        const list = await get(`actions/runs/${id}/jobs?filter=latest&per_page=100&page=${page}`);
        if (!Array.isArray(list?.jobs)) return undefined;
        all.push(...list.jobs);
        if (list.jobs.length < 100 || all.length >= list.total_count) return all;
      }
      return undefined;
    }
    async function proof(candidate) {
      if (!Number.isSafeInteger(candidate.run_attempt) || candidate.run_attempt < 1) return undefined;
      const name = `${proofName}-${candidate.run_attempt}`;
      const list = await get(`actions/runs/${candidate.id}/artifacts?${new URLSearchParams({ name, per_page: '10' })}`);
      const found = (Array.isArray(list?.artifacts) ? list.artifacts : [])
        .filter(item => item?.name === name && !item.expired && Number.isSafeInteger(item.id) && item.size_in_bytes <= 64_000);
      if (found.length !== 1) return undefined;
      try { return unzip(await get(`actions/artifacts/${found[0].id}/zip`, true), proofFile); } catch { return undefined; }
    }
    let reported;
    let missing = 0;
    for (let poll = 1; ; poll++) {
      const pull = await get(`pulls/${pr}`);
      if (pull?.head?.sha !== head) return [`The pull request head is now ${pull?.head?.sha}; this run is for ${head}.`];
      const base = pull?.base?.ref;
      if (typeof base !== 'string' || !base) return ['Could not read the pull request\'s base branch.'];
      const query = new URLSearchParams({ head_sha: head, event: 'pull_request', per_page: '100' });
      const list = await get(`actions/workflows/${own.workflow_id}/runs?${query}`);
      if (!Array.isArray(list?.workflow_runs)) return ['Could not list the runs for this head.'];
      let verdict = { state: 'skip' };
      for (const candidate of carryCandidates(list.workflow_runs, { self, head, repo: own.head_repository.id, branch: own.head_branch })) {
        // A run still in progress is not read job by job; its jobs can still change.
        verdict = carryVerdict(candidate, candidate.status === 'completed' ? await jobs(candidate.id) : undefined);
        if (verdict.state === 'proof') {
          verdict = proofVerdict(candidate, verdict, await proof(candidate), { repository, pr: Number(pr), head, base });
        }
        if (verdict.state !== 'skip') break;
      }
      if (verdict.state === 'skip') {
        if (++missing >= grace) {
          return [`No full validation run of this pull request against ${base} exists for head ${head}. Push a commit or add the ci:full label.`];
        }
        verdict = { state: 'wait', message: 'No full run of this pull request is listed for this head yet.' };
      } else {
        missing = 0;
      }
      if (verdict.state === 'pass') { log(verdict.message); return []; }
      if (verdict.state === 'fail') return [verdict.message];
      if (poll >= polls) return [`Gave up waiting for the full run for head ${head}. Re-run this job after it finishes.`];
      if (verdict.message !== reported) log(reported = verdict.message);
      await wait(interval);
    }
  } catch {
    return ['Could not read this pull request\'s runs from GitHub. Re-run this job.'];
  }
}

if (process.argv[1] && resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  if (process.env.UNCHANGED_INPUT === 'true') {
    // Label and title or body events on a ready pull request validate nothing
    // themselves. This run's suite is now the newest for the head, so it must
    // report the full run's ci-required conclusion. See carryTitle.
    console.log('No validation input changed. Carrying forward ci-required from the newest full run for this head.');
    const errors = await carryForward({
      api: process.env.GITHUB_API_URL, token: process.env.GATE_TOKEN, repository: process.env.GITHUB_REPOSITORY,
      run: process.env.GITHUB_RUN_ID, pr: process.env.PR_NUMBER,
    });
    for (const error of errors) console.error(error);
    process.exit(errors.length ? 1 : 0);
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
    // Record whose run this is for later carried runs; see proofName.
    writeFileSync(proofFile, JSON.stringify(gateProof({
      repository: process.env.GITHUB_REPOSITORY, pr: process.env.PR_NUMBER, run: process.env.GITHUB_RUN_ID,
      attempt: process.env.GITHUB_RUN_ATTEMPT, tested, ref: process.env.GITHUB_BASE_REF, passed: !errors.length,
    })));
  }
  for (const error of errors) console.error(error);
  if (errors.length) process.exitCode = 1;
}
