import assert from 'node:assert/strict';
import test from 'node:test';
import { carryJobs, chooseMode, hasHistoryGap, previousCheckpoint, readDraftHistory, selectPriorRun } from './ci-history.mjs';
import { jobCheckpoint } from './ci-gate.mjs';

const before = 'a'.repeat(40), after = 'b'.repeat(40), base = 'c'.repeat(40);
const pr = { number: 12, draft: true, base: { sha: base, ref: 'main', repo: { full_name: 'org/repo' } }, head: { sha: after, ref: 'feature', repo: { full_name: 'org/repo' } }, labels: [] };
const event = { action: 'synchronize', before, after, pull_request: pr };
const checkpoint = { base, branch: 'main', head: before, pending: ['dashboard'] };

for (const [label, eventName, input, prior, ancestor, expected] of [
  ['first push of a pull request', 'pull_request', { ...event, action: 'opened' }, undefined, true, 'whole PR'],
  ['ordinary draft push', 'pull_request', event, checkpoint, true, 'incremental'],
  ['force push', 'pull_request', event, checkpoint, false, 'whole PR'],
  ['missing before', 'pull_request', { ...event, before: undefined }, checkpoint, true, 'whole PR'],
  ['new base SHA requires whole PR scope', 'pull_request', event, { ...checkpoint, base: before }, true, 'whole PR'],
  ['base retarget with the same commit', 'pull_request', event, { ...checkpoint, branch: 'old-base' }, true, 'whole PR'],
  ['draft becomes ready', 'pull_request', { ...event, action: 'ready_for_review', pull_request: { ...pr, draft: false } }, checkpoint, true, 'full'],
  ['ci:full forces full in a draft', 'pull_request', { ...event, pull_request: { ...pr, labels: [{ name: 'ci:full' }] } }, checkpoint, true, 'full'],
  ['API lookup failing falls back to the whole PR', 'pull_request', event, undefined, true, 'whole PR'],
  ['manual run', 'workflow_dispatch', {}, undefined, true, 'full'],
  ['push to main', 'push', {}, undefined, true, 'full'],
  ['nightly schedule', 'schedule', {}, undefined, true, 'full'],
  ['merge queue', 'merge_group', {}, undefined, true, 'full'],
  ['a pull_request_target draft event runs the full suite', 'pull_request_target', event, checkpoint, true, 'full'],
  ['a draft from a fork runs the full suite', 'pull_request', { ...event, pull_request: { ...pr, head: { ...pr.head, repo: { full_name: 'fork/repo' } } } }, checkpoint, true, 'full'],
  ['a draft without a known head repository runs the full suite', 'pull_request', { ...event, pull_request: { ...pr, head: { ...pr.head, repo: null } } }, checkpoint, true, 'full'],
]) test(label, () => assert.equal(chooseMode(eventName, input, prior, () => ancestor).mode, expected));

function plan() {
  return { validate: { dashboard: false, rust: true, core: false, 'remote-tls-acceptance': false },
    core: { foundation: false }, checkpoint: { pr: 12 } };
}

test('previous failure in an untouched area remains selected until it passes', () => {
  const selected = carryJobs(plan(), checkpoint);
  assert.deepEqual(selected.carried, ['dashboard']);
  assert.ok(selected.validate.dashboard);
  const state = results => jobCheckpoint({ detect: { result: 'success', outputs: { plan: JSON.stringify(selected) } }, ...results });
  assert.deepEqual(state({ rust: { result: 'success' }, dashboard: { result: 'timed_out' } }).pending, ['dashboard']);
  assert.deepEqual(state({ rust: { result: 'success' }, dashboard: { result: 'success' } }).pending, []);
  assert.deepEqual(state({ dashboard: { result: 'skipped' } }).pending, ['dashboard', 'rust']);
});

test('missing history including cancellation carries uncertain jobs forward', async () => {
  const cancelled = { id: 8, run_attempt: 1, head_branch: 'feature', head_repository: pr.head.repo, status: 'completed', conclusion: 'cancelled', pull_requests: [{ number: pr.number }] };
  const ctx = { pr, repository: 'org/repo', run: 9, token: 'fixture', api: 'https://api.example.test',
    request: async url => Response.json(url.pathname.endsWith('/artifacts')
      ? { artifacts: [] } : { workflow_runs: [cancelled], total_count: 1 }) };
  await assert.rejects(previousCheckpoint(ctx), /checkpoint is unavailable/);
  const selected = carryJobs(plan(), undefined, true);
  assert.deepEqual(selected.carried, ['core/foundation', 'dashboard', 'rust']);
  assert.ok(selected.validate.core);
  assert.equal(selected.validate['remote-tls-acceptance'], false);
  await assert.rejects(previousCheckpoint({ ...ctx, request: async () => new Response(null, { status: 403 }) }), /403/);
});

test('an ambiguous newest run cannot be bypassed by an older known PR run', () => {
  const matching = { head_branch: 'feature', head_repository: pr.head.repo, pull_requests: [{ number: 12 }] };
  const runs = [{ ...matching, id: 1 }, { ...matching, id: 2, pull_requests: [] },
    { ...matching, id: 3, head_branch: 'another' },
    { ...matching, id: 4, head_repository: { full_name: 'fork/repo' } },
    { ...matching, id: 5, pull_requests: [{ number: pr.number + 1 }] }, { ...matching, id: 6 }];
  assert.equal(selectPriorRun(runs, 6, pr).id, 2);
});

test('an older checkpoint cannot clear jobs in an unobserved push', () => {
  const older = { ...checkpoint, head: 'd'.repeat(40), pending: [] };
  assert.equal(chooseMode('pull_request', event, older, () => true).mode, 'whole PR');
  assert.equal(hasHistoryGap(event, older), true);
  assert.equal(hasHistoryGap(event, checkpoint), false);
  assert.equal(hasHistoryGap({ ...event, action: 'opened' }, undefined), false);
  assert.equal(hasHistoryGap({ ...event, before: undefined }, checkpoint), true);
  assert.deepEqual(carryJobs(plan(), older, hasHistoryGap(event, older)).carried, ['core/foundation', 'dashboard', 'rust']);
});

test('a base-only merge with an unchanged base SHA uses whole PR scope', () => {
  const selection = chooseMode('pull_request', event, checkpoint, () => true, 1, () => true);
  assert.deepEqual(selection, { mode: 'whole PR', why: 'base merged into the draft' });
});

test('a detection checkpoint carries selected jobs on cancellation without widening scope', () => {
  const selected = carryJobs(plan(), checkpoint);
  const started = jobCheckpoint({ detect: { result: 'success', outputs: { plan: JSON.stringify(selected) } } });
  assert.deepEqual(started.pending, ['dashboard', 'rust']);
  assert.deepEqual(carryJobs(plan(), started).carried, ['dashboard', 'rust']);
});

test('the Actions API uses the final checkpoint when its run completed', async t => {
  const { execFileSync } = await import('node:child_process');
  const { mkdtempSync, readFileSync, rmSync, writeFileSync } = await import('node:fs');
  const { tmpdir } = await import('node:os');
  const { join } = await import('node:path');
  const dir = mkdtempSync(join(tmpdir(), 'ci-history-fixture-'));
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  const state = { version: 2, fingerprints: { dashboard: 'a'.repeat(64), rust: 'b'.repeat(64) }, passed: {}, repository: 'org/repo', pr: pr.number, run: 8, attempt: 2, ...checkpoint };
  const final = { ...state, pending: ['rust'] };
  writeFileSync(join(dir, 'ci-selected.json'), JSON.stringify(state));
  writeFileSync(join(dir, 'ci-state.json'), JSON.stringify(final));
  execFileSync('zip', ['-q', 'state.zip', 'ci-selected.json', 'ci-state.json'], { cwd: dir });
  const old = { id: 8, run_attempt: 2, head_sha: before, head_branch: 'feature', head_repository: pr.head.repo, status: 'completed',
    conclusion: 'cancelled', pull_requests: [{ number: pr.number }] };
  const ctx = { pr, repository: 'org/repo', run: 9, token: 'fixture', api: 'https://api.example.test',
    request: async url => {
      if (url.pathname.endsWith('/runs')) return Response.json({ workflow_runs: [old] });
      if (url.pathname.endsWith('/artifacts')) return Response.json({ artifacts: [
        { id: 1, name: 'ci-selected-2', size_in_bytes: 4096 },
        { id: 2, name: 'ci-state-2', size_in_bytes: 4096 },
      ] });
      assert.ok(url.pathname.endsWith(old.conclusion === 'cancelled' ? '/artifacts/1/zip' : '/artifacts/2/zip'));
      return new Response(readFileSync(join(dir, 'state.zip')));
    },
  };
  assert.deepEqual(await previousCheckpoint(ctx), state);
  old.conclusion = 'failure';
  assert.deepEqual(await previousCheckpoint(ctx), final);
  const publish = body => {
    writeFileSync(join(dir, 'ci-state.json'), JSON.stringify(body));
    execFileSync('zip', ['-q', 'state.zip', 'ci-state.json'], { cwd: dir });
  };
  for (const change of [{ run: 7 }, { attempt: 9 }, { repository: 'other/repo' }, { pr: 11 },
    { head: after }, { base: 'bad' }, { pending: {} }, { pending: ['unknown'] },
    { passed: { dashboard: 'x' } }, { passed: { dashboard: 'b'.repeat(64) } }, { pending: [], fingerprints: [] }]) {
    publish({ ...final, ...change });
    await assert.rejects(previousCheckpoint(ctx), /Invalid previous job checkpoint/);
  }
  publish(final);
  assert.equal((await readDraftHistory(ctx, event)).uncertain, false);
  assert.equal((await readDraftHistory(ctx, { ...event, before: after })).uncertain, true);
  old.run_attempt = 0;
  await assert.rejects(previousCheckpoint(ctx), /Invalid previous run attempt/);
});

test('unavailable Actions history and capped inventories are cache misses', async () => {
  const options = { pr, repository: 'org/repo', run: 9, token: 'fixture', api: 'https://api.example.test' };
  const denial = { ...options, request: async () => new Response(null, { status: 403 }) };
  assert.deepEqual(await readDraftHistory(denial, { ...event, action: 'opened' }), { uncertain: true });
  const capped = { ...options, request: async () => Response.json({ workflow_runs: [], total_count: 100 }) };
  await assert.rejects(previousCheckpoint(capped), /outside the history window/);
  const empty = { ...options, request: async () => Response.json({ workflow_runs: [], total_count: 0 }) };
  assert.deepEqual(await readDraftHistory(empty, event), { prior: undefined, uncertain: true });
});
