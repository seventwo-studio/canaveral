import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import test from 'node:test';
import { carryCandidates, carryForward, carryTitle, carryVerdict, freshnessErrors, gateProof, proofVerdict, gateErrors, jobCheckpoint, proofJobs, readFreshness, requiredCoreJobs, requiredJobs, shards } from './ci-gate.mjs';

const success = outputs => ({ result: 'success', outputs });
function fixture(scope = true) {
  const plan = { validate: { validate: true, 'workflow-lint': true, core: scope, ...Object.fromEntries(shards.map(id => [id, scope])) }, core: { foundation: scope } };
  const results = {
    detect: success(),
    validate: success({ 'core-coverage': 'true' }),
    'workflow-lint': success(),
    core: scope ? success({ results: JSON.stringify({ foundation: success() }) }) : { result: 'skipped' },
    ...Object.fromEntries(shards.map(id => [id, scope ? success({ completed: 'true' }) : { result: 'skipped' }])),
  };
  return { plan, results };
}

for (const [label, change, expected] of [
  ['all selected proofs exist', () => {}, false],
  ['selected shard skips', ({ results }) => { results[shards[0]].result = 'skipped'; }, true],
  ['selected shard fails', ({ results }) => { results[shards[0]].result = 'failure'; }, true],
  ['selected shard cancelled', ({ results }) => { results[shards[0]].result = 'cancelled'; }, true],
  ['unselected job failure', ({ plan, results }) => { plan.validate[shards[0]] = false; results[shards[0]].result = 'failure'; }, true],
  ['missing proof', ({ results }) => { delete results[shards[0]].outputs.completed; }, true],
  ['missing coverage proof', ({ results }) => { delete results.validate.outputs['core-coverage']; }, true],
  ['missing job', ({ results }) => { delete results[shards[0]]; }, true],
  ['unknown job', ({ results }) => { results.extra = { result: 'skipped' }; }, true],
  ['bad plan flag', ({ plan }) => { plan.validate[shards[0]] = 'false'; }, true],
  ['missing selection', ({ plan }) => { delete plan.validate[shards[0]]; }, true],
  ['detector fails', ({ results }) => { results.detect.result = 'failure'; }, true],
  ['detector cancelled', ({ results }) => { results.detect.result = 'cancelled'; }, true],
  ['unexpected nested skip', ({ results }) => { results.core.outputs.results = '{"foundation":{"result":"skipped"}}'; }, true],
  ['missing nested result', ({ results }) => { results.core.outputs.results = '{}'; }, true],
]) test(label, () => {
  const input = fixture();
  change(input);
  input.results.detect.outputs = { plan: JSON.stringify(input.plan) };
  assert.equal(gateErrors(input.results).length > 0, expected);
});

test('unselected skips require a successful detector and cancellation cannot pass', () => {
  const { plan, results } = fixture(false);
  results.detect.outputs = { plan: JSON.stringify(plan) };
  assert.deepEqual(gateErrors(results), []);
  assert.notDeepEqual(gateErrors(results, true), []);
  results.detect.result = 'skipped';
  assert.notDeepEqual(gateErrors(results), []);
});

test('a core job can skip while another core job succeeds', () => {
  const { plan, results } = fixture();
  plan.core.followup = false;
  results.core.outputs.results = '{"foundation":{"result":"success"},"followup":{"result":"skipped"}}';
  results.detect.outputs = { plan: JSON.stringify(plan) };
  assert.deepEqual(gateErrors(results), []);
});

test('a reusable browser image job needs its completion proof', () => {
  const { plan, results } = fixture();
  plan.validate['browser-vm-image'] = true;
  results['browser-vm-image'] = success({});
  results.detect.outputs = { plan: JSON.stringify(plan) };
  assert.deepEqual(gateErrors(results), ['browser-vm-image has no completion proof.']);
  results['browser-vm-image'].outputs.completed = 'true';
  assert.deepEqual(gateErrors(results), []);
});

const sha = digit => digit.repeat(40);
for (const [label, change, expected] of [
  ['fresh merge commit', () => {}, []],
  ['base moved', ({ current }) => { current.base = sha('9'); }, [/moved from 1{40} to 9{40}/]],
  ['head moved', ({ current }) => { current.head = sha('9'); }, [/head is now 9{40}/]],
  ['base retargeted', ({ current }) => { current.ref = 'other'; current.base = sha('9'); }, [/now targets other/]],
  ['tested commit is not a merge', ({ tested }) => { tested.parents = 1; }, [/not a pull request merge commit/]],
  ['malformed live base', ({ current }) => { current.base = undefined; }, [/not a pull request merge commit/]],
]) test('gate freshness: ' + label, () => {
  const input = { tested: { parents: 2, base: sha('1'), head: sha('2'), ref: 'main' }, current: { ref: 'main', base: sha('1'), head: sha('2') } };
  change(input);
  const errors = freshnessErrors(input.tested, input.current);
  assert.equal(errors.length, expected.length);
  expected.forEach((pattern, index) => assert.match(errors[index], pattern));
});

test('gate freshness fails closed when the pull request cannot be re-read', async () => {
  assert.equal(freshnessErrors(undefined, undefined).length, 1);
  const paths = [];
  const answers = {
    [`commits/${sha('3')}`]: { parents: [{ sha: sha('1') }, { sha: sha('2') }] },
    'pulls/7': { base: { ref: 'feat/a b' }, head: { sha: sha('2') } },
    'git/ref/heads/feat/a%20b': { object: { sha: sha('1') } },
  };
  const request = async url => {
    const path = url.pathname.replace('/api/repos/owner/repo/', '');
    paths.push(path);
    return answers[path] ? { ok: true, json: async () => answers[path] } : { ok: false };
  };
  const context = { api: 'https://example.test/api', token: 'unused', repository: 'owner/repo', sha: sha('3'), pr: '7', ref: 'feat/a b', request, delays: [] };
  const read = await readFreshness(context);
  assert.deepEqual(paths, Object.keys(answers));
  assert.deepEqual(freshnessErrors(read.tested, read.current), []);
  delete answers['pulls/7'];
  const failed = await readFreshness(context);
  assert.deepEqual(failed, {});
  assert.equal(freshnessErrors(failed.tested, failed.current).length, 1);
  assert.deepEqual(await readFreshness({ ...context, pr: '' }), {});
  let attempts = 0;
  await readFreshness({ ...context, delays: [0, 0], request: async () => { attempts++; throw Error('network'); } });
  assert.equal(attempts, 3);
});

for (const [label, rules, expectedRequests] of [
  ['queue present', [{ type: 'merge_queue' }], 1],
  ['queue absent', [{ type: 'required_status_checks' }], 1],
  ['queue lookup failed', undefined, 3],
]) test('gate freshness with a moved base: ' + label, async () => {
  const ref = 'release/v1';
  const answers = {
    [`commits/${sha('3')}`]: { parents: [{ sha: sha('1') }, { sha: sha('2') }] },
    'pulls/7': { base: { ref }, head: { sha: sha('2') } },
    'git/ref/heads/release/v1': { object: { sha: sha('9') } },
  };
  const lookups = [];
  const request = async (url, options) => {
    const path = url.pathname.replace('/repos/owner/repo/', '');
    if (path.startsWith('rules/')) {
      lookups.push([path, options.headers.Authorization]);
      return rules ? { ok: true, json: async () => rules } : { ok: false };
    }
    return { ok: true, json: async () => answers[path] };
  };
  const { tested, current } = await readFreshness({
    api: 'https://example.test', token: 'fixture', repository: 'owner/repo',
    sha: sha('3'), pr: '7', ref, request, delays: [0, 0],
  });
  assert.deepEqual(lookups, Array.from({ length: expectedRequests }, () => ['rules/branches/release%2Fv1', 'Bearer fixture']));
  const errors = freshnessErrors(tested, current);
  if (label === 'queue present') {
    assert.deepEqual(errors, []);
    assert.match(freshnessErrors(tested, { ...current, head: sha('8') })[0], /head is now/);
    assert.match(freshnessErrors(tested, { ...current, ref: 'other' })[0], /now targets other/);
    assert.match(freshnessErrors({ ...tested, parents: 1 }, current)[0], /not a pull request merge commit/);
  } else {
    assert.equal(errors.length, 1);
    assert.match(errors[0], /Base branch release\/v1 moved/);
  }
});

function fullRun() {
  const results = Object.fromEntries(['detect', ...requiredJobs].map(id => [id, success({})]));
  results.core.outputs.results = JSON.stringify(Object.fromEntries(requiredCoreJobs.map(id => [id, success()])));
  results.validate.outputs['core-coverage'] = 'true';
  for (const id of proofJobs) results[id].outputs.completed = 'true';
  results['remote-tls-acceptance'] = { result: 'skipped' };
  return results;
}

test('a full run requires requested remote TLS and the fixed core jobs', () => {
  const results = fullRun();
  assert.deepEqual(gateErrors(results, false, { full: true }), []);
  assert.notDeepEqual(gateErrors(results, false, { full: true, tls: true }), []);
  results['remote-tls-acceptance'] = success();
  assert.deepEqual(gateErrors(results, false, { full: true, tls: true }), []);
  for (const id of requiredCoreJobs) {
    const missing = fullRun();
    const reported = JSON.parse(missing.core.outputs.results);
    delete reported[id];
    missing.core.outputs.results = JSON.stringify(reported);
    assert.deepEqual(gateErrors(missing, false, { full: true }), [`core/${id} did not succeed (missing).`], id);
  }
});

test('the full gate requires every core job in the area map, including main\'s newer jobs', () => {
  for (const id of ['foundation', 'linux-capabilities', 'vm-driver', 'vm-linux', 'mesh-control', 'linux-mesh-wire', 'apple-helper', 'foundation-web', 'foundation-web-portable', 'foundation-browser', 'lease-proofs', 'lease-projection', 'lease-mutations', 'lease-witnesses']) {
    assert.ok(requiredCoreJobs.includes(id), id);
  }
  for (const result of ['failure', 'cancelled', 'skipped']) {
    const results = fullRun();
    const reported = JSON.parse(results.core.outputs.results);
    reported['linux-mesh-wire'] = { result };
    results.core.outputs.results = JSON.stringify(reported);
    assert.deepEqual(gateErrors(results, false, { full: true }), [`core/linux-mesh-wire did not succeed (${result}).`], result);
  }
});

for (const [label, change] of [
  ['shard missing from plan and results', ({ plan, results }) => { delete plan.validate[shards[0]]; delete results[shards[0]]; }],
  ['core flag missing from plan and results', ({ plan, results }) => { delete plan.validate.core; plan.core.foundation = false; delete results.core; }],
  ['validate unselected and skipped', ({ plan, results }) => { plan.validate.validate = false; results.validate = { result: 'skipped' }; }],
  ['workflow lint unselected and skipped', ({ plan, results }) => { plan.validate['workflow-lint'] = false; results['workflow-lint'] = { result: 'skipped' }; }],
  ['empty core plan', ({ plan, results }) => { plan.core = {}; plan.validate.core = false; results.core = { result: 'skipped' }; }],
  ['selected core job behind an unselected caller', ({ plan, results }) => { plan.validate.core = false; results.core = { result: 'skipped' }; }],
]) test('the plan must keep the always-run jobs: ' + label, () => {
  const input = fixture();
  change(input);
  input.results.detect.outputs = { plan: JSON.stringify(input.plan) };
  assert.deepEqual(gateErrors(input.results), ['Missing or invalid job plan.']);
});

test('a draft skip needs a proof that matches the current job fingerprint', () => {
  const { plan, results } = fixture();
  plan.validate[shards[0]] = false;
  results[shards[0]] = { result: 'skipped' };
  plan.checkpoint = { pr: 1 };
  plan.fingerprints = { [shards[0]]: 'b'.repeat(64) };
  plan.reused = { [shards[0]]: 'a'.repeat(64) };
  const errors = () => { results.detect.outputs = { plan: JSON.stringify(plan) }; return gateErrors(results, false, { requireCheckpoint: true }); };
  assert.deepEqual(errors(), [shards[0] + ' skipped without a matching input proof.']);
  plan.reused[shards[0]] = plan.fingerprints[shards[0]];
  assert.deepEqual(errors(), []);
  delete plan.reused[shards[0]];
  plan.unaffected = [shards[0]];
  assert.deepEqual(errors(), []);
  plan.fingerprints[shards[0]] = 'not a digest';
  assert.deepEqual(errors(), [shards[0] + ' skipped without a matching input proof.']);
  delete plan.checkpoint;
  assert.deepEqual(errors(), ['Missing or invalid job plan.']);
});

test('the draft checkpoint records every job that ran without proof as pending', () => {
  const { plan, results } = fixture();
  plan.validate[shards[0]] = false;
  plan.checkpoint = { pr: 1 };
  plan.fingerprints = { [shards[0]]: 'a'.repeat(64), [shards[1]]: 'b'.repeat(64) };
  plan.reused = { [shards[0]]: 'a'.repeat(64) };
  results[shards[0]] = { result: 'failure' };
  results[shards[1]] = { result: 'failure' };
  results.detect.outputs = { plan: JSON.stringify(plan) };
  const state = jobCheckpoint(results);
  assert.ok(state.pending.includes(shards[0]) && state.pending.includes(shards[1]));
  assert.equal(state.passed[shards[0]], undefined);
  results[shards[0]] = { result: 'skipped' };
  results[shards[1]] = success({ completed: 'true' });
  const next = jobCheckpoint(results);
  assert.equal(next.pending.includes(shards[0]), false);
  assert.equal(next.passed[shards[0]], 'a'.repeat(64));
  assert.equal(next.passed[shards[1]], 'b'.repeat(64));
  assert.equal(Object.hasOwn(next.passed, shards[2]), false, 'a success without a fingerprint proves nothing');
  plan.fingerprints.validate = 'c'.repeat(64);
  results.detect.outputs = { plan: JSON.stringify(plan) };
  results.validate = success({});
  const uncovered = jobCheckpoint(results);
  assert.ok(uncovered.pending.includes('validate'));
  assert.equal(uncovered.passed.validate, undefined);
  results.detect.result = 'failure';
  assert.equal(jobCheckpoint(results), undefined);
});

// A carried run reports the ci-required conclusion of the newest full run of
// its own pull request for its head and current base. Candidates come from the
// same head repository and branch; the run's own proof says whose run it is.
// GitHub computes a run's pull_requests list live from open pull requests with
// the same head, so the fixtures give stacked and retargeted runs the list
// GitHub would show now, which the gate must not trust.
const scope = { self: 11, head: sha('2'), repo: 100, branch: 'feat/x' };
const live = { repository: 'owner/repo', pr: 7, head: sha('2'), base: 'main' };
const candidate = (id, extra = {}) => ({ id, run_attempt: 1, head_sha: sha('2'), event: 'pull_request', display_title: 'feat: x', status: 'completed',
  head_repository: { id: 100 }, head_branch: 'feat/x',
  pull_requests: [{ number: 7, base: { ref: 'main' } }, { number: 8, base: { ref: 'release' } }], ...extra });
const job = (name, conclusion = 'success', status = 'completed') => ({ name, status, conclusion });
const full = (gate = job('ci-required')) => [job('detect'), job('validate'), gate];
const proofOf = (run, extra = {}) => ({ ...gateProof({ repository: 'owner/repo', pr: 7, run: run.id, attempt: run.run_attempt,
  tested: { head: sha('2'), base: sha('1') }, ref: 'main', passed: true }), ...extra });

test('a carried run reads only the newest full run for its head', () => {
  const runs = [candidate(8), candidate(12, { display_title: carryTitle }), candidate(11), candidate(10, { head_sha: sha('4') }),
    candidate(9, { event: 'merge_group' }), null];
  assert.deepEqual(carryCandidates(runs, scope).map(item => item.id), [12, 8]);
  assert.deepEqual(carryCandidates(runs, { ...scope, self: 12 }).map(item => item.id), [11, 8]);
  assert.deepEqual(carryCandidates(undefined, scope), []);
  for (const [label, run] of [
    ['fork with the same commit', candidate(10, { head_repository: { id: 200 }, pull_requests: [] })],
    ['fork run without a repository', candidate(10, { head_repository: undefined, pull_requests: [] })],
    ['another branch with the same commit', candidate(10, { head_branch: 'feat/y' })],
  ]) assert.deepEqual(carryCandidates([run], scope), [], label);
  assert.deepEqual(carryCandidates([candidate(10)], { ...scope, repo: undefined }), []);
  for (const [label, verdictRun, jobs, state] of [
    ['full run', candidate(1), full(), 'proof'],
    ['failed', candidate(1), full(job('ci-required', 'failure')), 'proof'],
    ['draft', candidate(1), full(job('ci-draft')), 'fail'],
    ['two gates', candidate(1), [...full(), job('ci-required')], 'fail'],
    ['no validate job', candidate(1, { conclusion: 'cancelled' }), [job('detect'), job('ci-required', 'cancelled')], 'fail'],
    ['jobs unreadable', candidate(1), undefined, 'fail'],
    ['in progress', candidate(1, { status: 'in_progress' }), undefined, 'wait'],
    ['queued for concurrency', candidate(1, { status: 'pending' }), undefined, 'wait'],
    ['another carried run in progress', candidate(1, { status: 'in_progress', display_title: carryTitle }), undefined, 'wait'],
    ['finished carried run', candidate(1, { display_title: carryTitle }), [job('detect'), job('validate', 'skipped'), job('ci-required')], 'skip'],
    ['older ci-unchanged run', candidate(1), [job('detect'), job('validate', 'skipped'), job('ci-unchanged')], 'skip'],
    ['full run cancelled before any job', candidate(1, { conclusion: 'cancelled' }), [], 'fail'],
    ['carried run replaced while pending', candidate(1, { conclusion: 'cancelled', display_title: carryTitle }), [], 'skip'],
  ]) assert.equal(carryVerdict(verdictRun, jobs).state, state, label);
  assert.equal(carryVerdict(candidate(1), full(job('ci-required', 'failure'))).passed, false);
});

test('a carried run never carries another pull request\'s or an earlier base\'s run for the same commit', () => {
  const run = candidate(10);
  const gate = carryVerdict(run, full());
  for (const [label, proof, state] of [
    ['this pull request and base', proofOf(run), 'pass'],
    // GitHub lists #7 on #8's run too; only the proof tells them apart.
    ['stacked pull request from the same branch', proofOf(run, { pr: 8, baseRef: 'release' }), 'skip'],
    // An old-base run now lists the current base; its proof keeps the old one.
    ['this pull request before a retarget', proofOf(run, { baseRef: 'old' }), 'skip'],
    ['failed gate', proofOf(run, { passed: false }), 'fail'],
    ['another head', proofOf(run, { head: sha('3') }), 'fail'],
    ['proof of another run', proofOf(run, { run: 9 }), 'fail'],
    ['proof of an earlier attempt', proofOf(run, { attempt: 2 }), 'fail'],
    ['proof of another repository', proofOf(run, { repository: 'other/repo' }), 'fail'],
    ['unknown proof version', proofOf(run, { version: 2 }), 'fail'],
    // A merged or closed same-branch pull request leaves the live list empty; a missing proof fails closed.
    ['no proof', undefined, 'fail'],
  ]) assert.equal(proofVerdict(run, gate, proof, live).state, state, label);
  assert.equal(proofVerdict(run, carryVerdict(run, full(job('ci-required', 'failure'))), proofOf(run), live).state, 'fail');
});

test('a finished run is judged by its jobs, not by an author-controlled title', () => {
  // A pull request titled like a carried run: its finished full run still counts, and a carried run never does.
  assert.equal(carryVerdict(candidate(1, { display_title: carryTitle }), full()).state, 'proof');
  assert.equal(carryVerdict(candidate(1), [job('detect'), job('validate', 'skipped'), job('ci-required')]).state, 'skip');
  // A spoofed title on a run cancelled before it started can only pass it over to an older run, which still needs its own proof.
  assert.equal(carryVerdict(candidate(1, { display_title: carryTitle, conclusion: 'cancelled' }), []).state, 'skip');
});

test('a carried run waits for the full run and fails closed', async t => {
  const directory = mkdtempSync(join(tmpdir(), 'canaveral-proof-test-'));
  t.after(() => rmSync(directory, { recursive: true, force: true }));
  const zip = proof => {
    writeFileSync(join(directory, 'ci-required-proof.json'), JSON.stringify(proof));
    rmSync(join(directory, 'proof.zip'), { force: true });
    execFileSync('zip', ['-q', 'proof.zip', 'ci-required-proof.json'], { cwd: directory });
    return readFileSync(join(directory, 'proof.zip'));
  };
  const head = sha('2');
  const state = { head, base: 'main', runs: [], jobs: {}, proofs: {}, paths: [] };
  const request = async url => {
    const path = url.pathname.replace('/repos/owner/repo/', '');
    state.paths.push(path);
    const jobs = /^actions\/runs\/(\d+)\/jobs$/.exec(path);
    const artifacts = /^actions\/runs\/(\d+)\/artifacts$/.exec(path);
    const download = /^actions\/artifacts\/(\d+)\/zip$/.exec(path);
    if (download && state.proofs[download[1]]) return { ok: true, arrayBuffer: async () => zip(state.proofs[download[1]]) };
    const body = path === 'actions/runs/11' ? { id: 11, head_sha: head, workflow_id: 5, head_repository: { id: 100 }, head_branch: 'feat/x' }
      : path === 'pulls/7' ? { head: { sha: state.head }, base: { ref: state.base } }
        : path === 'actions/workflows/5/runs' ? { workflow_runs: state.runs }
          : jobs && state.jobs[jobs[1]] ? { total_count: state.jobs[jobs[1]].length, jobs: state.jobs[jobs[1]] }
            : artifacts ? { artifacts: state.proofs[artifacts[1]] && url.searchParams.get('name') === 'ci-required-proof-1'
              ? [{ id: Number(artifacts[1]), name: 'ci-required-proof-1', expired: false, size_in_bytes: 200 }] : [] } : undefined;
    return body ? { ok: true, json: async () => body } : { ok: false };
  };
  const logs = [];
  const context = { api: 'https://example.test', token: 'fixture', repository: 'owner/repo', run: '11', pr: '7', request,
    delays: [], interval: 0, polls: 3, wait: async () => {}, log: line => logs.push(line) };
  const running = candidate(10, { status: 'in_progress' });
  state.runs = [candidate(11, { display_title: carryTitle, status: 'in_progress' }), running];
  state.jobs[10] = full();
  state.proofs[10] = proofOf(running);
  // The full run finishes on the third poll, and its jobs and proof are read only then.
  let polls = 0;
  const waits = [];
  const wait = async ms => { waits.push(ms); if (++polls === 2) running.status = 'completed'; };
  assert.deepEqual(await carryForward({ ...context, wait }), []);
  assert.equal(waits.length, 2);
  assert.deepEqual(logs, ['Waiting for run 10 to finish.', 'Full run 10 for this head and base passed ci-required.']);
  assert.equal(state.paths.filter(path => path === 'actions/runs/10/jobs').length, 1);
  assert.equal(state.paths.filter(path => path === 'actions/artifacts/10/zip').length, 1);
  running.status = 'in_progress';
  assert.match((await carryForward(context))[0], /Gave up waiting/);
  running.status = 'completed';
  // A stacked pull request's newer passing run for the same commit is passed over by its proof.
  state.runs = [candidate(14), running];
  state.jobs[14] = full();
  state.proofs[14] = proofOf(state.runs[0], { pr: 8, baseRef: 'release' });
  state.jobs[10] = full(job('ci-required', 'failure'));
  state.proofs[10] = proofOf(running, { passed: false });
  assert.match((await carryForward(context))[0], /full run 10 for this head concluded failure/);
  // After a retarget to release, the old-base run is passed over, so only a run against release counts.
  state.base = 'release';
  state.runs = [running];
  assert.match((await carryForward(context))[0], /No full validation run of this pull request against release/);
  state.base = 'main';
  // A full run without a proof (from before proofs, or expired) fails closed.
  delete state.proofs[10];
  state.jobs[10] = full();
  assert.match((await carryForward(context))[0], /no readable ci-required-proof artifact/);
  // A full run listed late is found within the grace polls; none at all fails closed after them.
  state.proofs[10] = proofOf(running);
  state.runs = [];
  let listed = 0;
  const late = async () => { if (++listed === 2) state.runs = [running]; };
  assert.deepEqual(await carryForward({ ...context, wait: late, polls: 5 }), []);
  state.runs = [];
  let graceWaits = 0;
  assert.match((await carryForward({ ...context, polls: 10, wait: async () => { graceWaits++; } }))[0], /No full validation run of this pull request/);
  assert.equal(graceWaits, 2);
  state.runs = undefined;
  assert.match((await carryForward(context))[0], /Could not list the runs/);
  state.runs = [];
  state.head = sha('3');
  assert.match((await carryForward(context))[0], /head is now 3{40}/);
  assert.match((await carryForward({ ...context, request: async () => { throw Error('https://internal.test'); } }))[0], /^Could not read this pull request's runs/);
  for (const missing of ['token', 'run', 'pr', 'repository']) {
    assert.match((await carryForward({ ...context, [missing]: '' }))[0], /Missing the run context/);
  }
});
