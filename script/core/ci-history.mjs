import { createHash } from 'node:crypto';
import { execFileSync } from 'node:child_process';
import { mkdtempSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';

export function chooseMode(eventName, event, prior, ancestor, attempt = 1, advancedBase = () => false) {
  const pr = event.pull_request;
  // Only a draft from a branch of this repository is scoped. Every other event,
  // including pull_request_target, and a draft from a fork run the full suite,
  // so neither the fork's files nor its earlier runs' artifacts shape the plan.
  const sameRepository = typeof pr?.head?.repo?.full_name === 'string'
    && pr.head.repo.full_name === pr?.base?.repo?.full_name;
  if (eventName !== 'pull_request' || pr?.draft !== true || !sameRepository) {
    return { mode: 'full', why: 'full event or fork' };
  }
  if (pr.labels?.some(label => label.name === 'ci:full') || attempt > 1) {
    return { mode: 'full', why: 'full label or rerun' };
  }
  if (event.action !== 'synchronize') return { mode: 'whole PR', why: 'review or first/event run' };
  if (!prior || !event.before || !event.after || event.after !== pr.head.sha || prior.head !== event.before) {
    return { mode: 'whole PR', why: 'no matching previous push checkpoint' };
  }
  if (prior.base !== pr.base.sha || prior.branch !== pr.base.ref) return { mode: 'whole PR', why: 'base changed' };
  if (!ancestor(event.before, event.after)) return { mode: 'whole PR', why: 'history rewritten' };
  if (advancedBase(event.before, event.after)) return { mode: 'whole PR', why: 'base merged into the draft' };
  return { mode: 'incremental', why: 'draft synchronize with matching checkpoint' };
}

export function hasHistoryGap(event, prior) {
  if (!prior) return event.action !== 'opened';
  const expected = event.action === 'synchronize' ? event.before : event.pull_request?.head?.sha;
  return !expected || expected !== prior.head;
}

export function selectPriorRun(runs, current, pr) {
  // Runs with absent PR associations are ambiguous (notably for forks). Never
  // trust an older green checkpoint across such a run on the same head branch.
  const possible = runs.filter(run => run.id !== current && run.id < current
    && (!run.head_repository || run.head_repository.full_name === pr.head.repo.full_name)
    && run.head_branch === pr.head.ref
    && (!run.pull_requests?.length || run.pull_requests.some(item => item.number === pr.number)));
  return possible.reduce((latest, run) => !latest || run.id > latest.id ? run : latest, undefined);
}

export async function previousCheckpoint({ pr, repository, run, token, api, request = fetch }) {
  if (!token || !api || !Number.isSafeInteger(run) || run <= 0) throw Error('Actions API context unavailable');
  const endpoint = new URL(`repos/${repository}/actions/`, api.endsWith('/') ? api : api + '/');
  async function get(path) {
    const response = await request(new URL(path, endpoint), {
      headers: { Authorization: `Bearer ${token}`, Accept: 'application/vnd.github+json' },
      signal: AbortSignal.timeout(15_000),
    });
    if (!response.ok) throw Error(`Actions API returned ${response.status}`);
    return response;
  }
  const query = new URLSearchParams({ event: 'pull_request', branch: pr.head.ref, per_page: '100' });
  const list = await (await get(`workflows/validate.yaml/runs?${query}`)).json();
  if (!Array.isArray(list.workflow_runs)) throw Error('Missing workflow run inventory');
  const previous = selectPriorRun(list.workflow_runs, run, pr);
  if (!previous) {
    if (list.total_count >= 100) throw Error('Prior run lies outside the history window');
    return undefined;
  }
  if (previous.head_repository?.full_name !== pr.head.repo.full_name
      || !previous.pull_requests?.some(item => item.number === pr.number)) throw Error('Ambiguous prior workflow run');
  const artifacts = await (await get(`runs/${previous.id}/artifacts?per_page=100`)).json();
  const attempt = previous.run_attempt;
  if (!Number.isSafeInteger(attempt) || attempt <= 0) throw Error('Invalid previous run attempt');
  const find = name => artifacts.artifacts?.find(item => item.name === `${name}-${attempt}` && !item.expired);
  const completed = previous.status === 'completed' && ['success', 'failure'].includes(previous.conclusion);
  const final = completed && find('ci-state');
  // Detection uploads the selected jobs before any scoped job can start. If a
  // run is superseded or never gets to the gate, its selected jobs remain due.
  const artifact = final || find('ci-selected');
  if (!Number.isSafeInteger(artifact?.id) || !Number.isSafeInteger(artifact.size_in_bytes) || artifact.size_in_bytes > 100_000) throw Error('Previous job checkpoint is unavailable');
  const directory = mkdtempSync(join(tmpdir(), 'canaveral-ci-state-'));
  try {
    const file = join(directory, 'state.zip');
    const zip = await get(`artifacts/${artifact.id}/zip`);
    writeFileSync(file, Buffer.from(await zip.arrayBuffer()));
    const state = JSON.parse(execFileSync('unzip', ['-p', file, final ? 'ci-state.json' : 'ci-selected.json'], { encoding: 'utf8', maxBuffer: 128_000, timeout: 5000 }));
    if (state.version !== 2 || state.repository !== repository || state.pr !== pr.number
        || state.run !== previous.id || state.attempt !== previous.run_attempt || state.head !== previous.head_sha
        || !/^[\da-f]{40}$/i.test(state.head ?? '') || !/^[\da-f]{40}$/i.test(state.base ?? '')
        || typeof state.branch !== 'string' || !Array.isArray(state.pending)
        || state.pending.some(id => !jobId(id))
        || !validFingerprints(state.fingerprints) || !validFingerprints(state.passed)
        || state.pending.some(id => !Object.hasOwn(state.fingerprints, id))
        || Object.entries(state.passed).some(([id, digest]) => state.fingerprints[id] !== digest || state.pending.includes(id))) {
      throw Error('Invalid previous job checkpoint');
    }
    return state;
  } finally { rmSync(directory, { recursive: true, force: true }); }
}

export async function readDraftHistory(options, event) {
  try {
    const prior = await previousCheckpoint(options);
    return { prior, uncertain: hasHistoryGap(event, prior) };
  } catch {
    // Network errors may include internal URLs. Do not copy them to logs.
    return { uncertain: true };
  }
}

const jobId = id => typeof id === 'string' && /^(?:core\/)?[\w-]+$/.test(id);
function validFingerprints(value) {
  return value && typeof value === 'object' && !Array.isArray(value)
    && Object.entries(value).every(([id, hash]) => jobId(id) && typeof hash === 'string' && /^[\da-f]{64}$/.test(hash));
}

export function fingerprintJobs(cwd, base, plan, inputJobs, revision = 'HEAD') {
  const rev = ref => execFileSync('git', ['rev-parse', '--verify', ref], { cwd, encoding: 'utf8' }).trim();
  const tree = rev(revision + '^{tree}'), workflows = rev(revision + ':.github/workflows');
  const entries = execFileSync('git', ['ls-tree', '-r', '-z', tree], { cwd, encoding: 'utf8' }).split('\0');
  if (entries.some(entry => /^(?:120000|160000) /.test(entry))) throw Error('Merge tree contains links without an input proof');
  const ids = [...Object.keys(plan.validate).filter(id => !['core', 'remote-tls-acceptance'].includes(id)),
    ...Object.keys(plan.core).map(id => 'core/' + id)];
  const policy = new Set(['ci-plan.mjs', 'ci-inputs.mjs', 'ci-discovery.mjs', 'ci-history.mjs', 'ci-gate.mjs', 'ci-areas.json', 'coverage.yaml']
    .map(file => 'script/core/' + file));
  const inputs = new Map(ids.map(id => [id, []]));
  const common = [];
  for (const entry of entries.filter(Boolean)) {
    const path = entry.slice(entry.indexOf('\t') + 1);
    if (policy.has(path)) common.push(entry);
    if (inputJobs) for (const id of inputJobs(path)) inputs.get(id)?.push(entry);
  }
  return Object.fromEntries(ids.map(id => [id, createHash('sha256')
    .update(JSON.stringify([id, base, workflows, common, inputJobs ? inputs.get(id) : tree])).digest('hex')]));
}

export function carryJobs(plan, prior, uncertain = false, fingerprints) {
  // A missing checkpoint cannot erase a known failure beyond the current diff.
  const carry = new Set(uncertain ? [
    ...Object.keys(plan.validate).filter(id => !['core', 'remote-tls-acceptance'].includes(id)),
    ...Object.keys(plan.core).map(id => `core/${id}`),
  ] : prior?.pending ?? []);
  const reused = {};
  const unaffected = [];
  const always = new Set(plan.always ?? ['validate', 'workflow-lint']);
  if (fingerprints) {
    for (const [id, digest] of Object.entries(fingerprints)) {
      const nested = id.startsWith('core/');
      const group = nested ? plan.core : plan.validate;
      const key = nested ? id.slice(5) : id;
      const previous = prior?.passed?.[id];
      if (uncertain || (previous !== undefined && previous !== digest)) carry.add(id);
      else if (!carry.has(id) && previous === digest && !always.has(id)) {
        group[key] = false;
        reused[id] = digest;
      } else if (!carry.has(id) && !group[key]) unaffected.push(id);
    }
  }
  const carried = [];
  for (const id of carry) {
    const nested = id.startsWith('core/');
    const group = nested ? plan.core : plan.validate;
    const key = nested ? id.slice(5) : id;
    if (!Object.hasOwn(group, key) || ['core', 'remote-tls-acceptance'].includes(id)) continue;
    group[key] = true;
    carried.push(id);
  }
  plan.validate.core = Object.values(plan.core).some(Boolean);
  return { ...plan, ...(fingerprints && { fingerprints, reused, unaffected: unaffected.sort() }), carried: carried.sort() };
}
