import { randomBytes } from 'node:crypto';
import { appendFileSync, mkdtempSync, readdirSync, readFileSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { isAbsolute, join, relative, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';

// Web coverage evidence invariant: a (test, runner) pair earns credit only from the results
// the required test invocation itself wrote, on that runner, in that job run. The job's
// evidence step creates a fresh directory under the runner's temporary directory and a
// random nonce, and passes both to the test steps and the check step through step outputs.
// The reporters write their results there with the nonce, and the check reads them back,
// rejecting any file without the matching nonce or outside a fresh per-job directory. It
// never runs the tests again.
//
// Each suite runs once per nonce. Before any test runs, an invocation records an attempt
// under its own random identity and then creates the suite's start record exclusively; it
// writes its result exclusively, with the same identity, and nothing ever replaces or
// removes a record. A second invocation (for example `vitest run || vitest run` inside a
// package script) cannot create the start record, and its attempt record makes the check
// reject the suite, so a rerun can neither replace failed results nor be credited.

export const evidenceDirVariable = 'CANAVERAL_EVIDENCE_DIR';
export const evidenceNonceVariable = 'CANAVERAL_EVIDENCE_NONCE';
export const evidenceCommand = 'node script/core/web-evidence.mjs';
export const evidenceVersion = 2;
const prefix = 'canaveral-evidence-';

// Whether `path` lies outside `base` (a path equal to `base` is inside it).
const outsideOf = (base, path) => {
  const offset = relative(resolve(base), resolve(path));
  return offset.startsWith('..') || isAbsolute(offset);
};

/** Create this job's fresh evidence directory and nonce. */
export function createEvidence(env = process.env) {
  const base = env.RUNNER_TEMP || tmpdir();
  const dir = mkdtempSync(join(base, prefix));
  const nonce = randomBytes(32).toString('hex');
  return { dir, nonce };
}

/**
 * Where this job's evidence lives, from the environment the workflow passed to this step.
 * The directory must be a fresh evidence directory outside the checkout and, on a hosted
 * runner, inside the runner's temporary directory, which is neither checked out nor cached.
 */
export function evidenceLocation({ env = process.env, checkout }) {
  const dir = env[evidenceDirVariable];
  const nonce = env[evidenceNonceVariable];
  if (!dir || !nonce || !/^[0-9a-f]{64}$/.test(nonce)) {
    throw new Error(`Set ${evidenceDirVariable} and ${evidenceNonceVariable} from the job's evidence step`);
  }
  const name = resolve(dir).split(/[\\/]/).at(-1);
  if (!isAbsolute(dir) || !name.startsWith(prefix) || !outsideOf(checkout, dir)
      || (env.GITHUB_ACTIONS === 'true' && (!env.RUNNER_TEMP || outsideOf(env.RUNNER_TEMP, dir)))) {
    throw new Error(`The evidence directory ${dir} is not a fresh per-job directory outside the checkout`);
  }
  return { dir, nonce };
}

const invocationPattern = /^[0-9a-f]{32}$/;
const stemOf = file => file.replace(/\.json$/, '');
const startFile = file => `${stemOf(file)}.start.json`;
const attemptPrefix = file => `${stemOf(file)}.attempt-`;

/**
 * Begin this suite's one invocation for the job run, before any test runs. The attempt
 * record is written first under a fresh identity, so even a refused invocation leaves a
 * trace; the start record is then created exclusively and a second invocation throws.
 * Returns nothing when the job's evidence step passed no directory and nonce.
 */
export function beginInvocation({ file, format, env = process.env }) {
  const dir = env[evidenceDirVariable];
  const nonce = env[evidenceNonceVariable];
  if (!dir || !nonce) return undefined;
  const invocation = randomBytes(16).toString('hex');
  const record = JSON.stringify({ version: evidenceVersion, format, nonce, invocation });
  writeFileSync(join(dir, `${attemptPrefix(file)}${invocation}.json`), record, { flag: 'wx' });
  try {
    writeFileSync(join(dir, startFile(file)), record, { flag: 'wx' });
  } catch (error) {
    if (error?.code !== 'EEXIST') throw error;
    throw new Error(`${stemOf(file)} already ran with this job's evidence nonce; each suite runs once per job run`);
  }
  return { dir, file, format, nonce, invocation };
}

/** Record the result of the invocation `started`, never replacing an existing result. */
export function recordResult(started, result) {
  const { dir, file, format, nonce, invocation } = started;
  writeFileSync(join(dir, file), JSON.stringify({ ...result, version: evidenceVersion, format, nonce, invocation }), { flag: 'wx' });
}

/**
 * The report a registered web run wrote in this job run, bound by the nonce, from the one
 * invocation that started the suite.
 */
export function readEvidence({ file, format, env = process.env, checkout }) {
  const { dir, nonce } = evidenceLocation({ env, checkout });
  const read = name => {
    try {
      return JSON.parse(readFileSync(join(dir, name), 'utf8'));
    } catch {
      return undefined;
    }
  };
  const report = read(file);
  if (report === undefined) throw new Error(`No ${format} results at ${file} in this job's evidence directory`);
  const current = record => record?.version === evidenceVersion && record.format === format && record.nonce === nonce;
  if (!current(report)) {
    throw new Error(`The ${format} results in ${file} were not written by this job run`);
  }
  const start = read(startFile(file));
  if (!current(start) || typeof start.invocation !== 'string' || !invocationPattern.test(start.invocation)
      || report.invocation !== start.invocation) {
    throw new Error(`The ${format} results in ${file} do not come from the invocation that started the suite`);
  }
  const attempts = readdirSync(dir).filter(name => name.startsWith(attemptPrefix(file)));
  if (attempts.length !== 1 || attempts[0] !== `${attemptPrefix(file)}${start.invocation}.json`) {
    throw new Error(`The ${format} suite for ${file} was invoked ${attempts.length} times with this job's nonce; it must run once`);
  }
  return report;
}

/**
 * Credit only an ordinary first-attempt pass. Anything else listed in the report (skipped,
 * todo, an expected failure, a retried or repeated test) is returned as skipped, which the
 * check rejects unless it is declared in the quarantine. Configured retries fail the check.
 */
export function evidenceInventory(report, format, target) {
  const names = new Set();
  const skipped = new Set();
  if (report?.status !== 'passed' || !Array.isArray(report.tests)) {
    throw new Error(`The ${format} run for ${target ?? 'the browser'} did not record a passing result`);
  }
  if (format === 'vitest') {
    if (report.retry !== 0) throw new Error(`Vitest retries are configured for ${target}`);
    for (const test of report.tests) {
      const ordinary = test.state === 'passed' && test.mode === 'run' && test.fails === false
        && test.retryCount === 0 && test.repeatCount === 0;
      (ordinary ? names : skipped).add(`${target}::${test.name}`);
    }
  } else if (format === 'playwright') {
    if (!Array.isArray(report.projects) || report.projects.some(project => project.retries !== 0)) {
      throw new Error('Playwright retries are configured for the acceptance projects');
    }
    for (const { project, title, expectedStatus, attempts } of report.tests) {
      const ordinary = expectedStatus === 'passed' && Array.isArray(attempts) && attempts.length === 1
        && attempts[0].status === 'passed' && attempts[0].retry === 0;
      (ordinary ? names : skipped).add(`browser-${project}::${title}`);
    }
  } else {
    throw new Error(`Unknown web format ${format}`);
  }
  if (!names.size) throw new Error(`Empty ${format} inventory`);
  return { names, skipped };
}

const expression = value => typeof value === 'string' ? value.replace(/\s+/g, '') : value;

/**
 * Workflow wiring for a job whose suites write evidence: one unconditional evidence step
 * with an `id`, then each test step and finally the check step, each passed the evidence
 * step's `dir` and `nonce` outputs. `positions(command, cwd)` returns the indexes of the
 * steps that run a command as evidence (unconditional, failing shell, whole step).
 */
export function evidenceWiringIssues({ job, label, commands, check, positions }) {
  const issues = [];
  const steps = job?.steps ?? [];
  const sources = steps.flatMap((step, index) => step.run?.trim() === evidenceCommand ? [index] : []);
  const source = sources.length === 1 ? steps[sources[0]] : undefined;
  if (!source || !source.id || Object.hasOwn(source, 'if') || source['continue-on-error']
      || !positions(evidenceCommand, '.').includes(sources[0])) {
    issues.push(`Hosted job ${label} needs one unconditional ${evidenceCommand} step with an id`);
    return issues;
  }
  const wired = step => expression(step.env?.[evidenceDirVariable]) === `\${{steps.${source.id}.outputs.dir}}`
    && expression(step.env?.[evidenceNonceVariable]) === `\${{steps.${source.id}.outputs.nonce}}`;
  const checks = positions(check, '.').filter(index => wired(steps[index]));
  if (!checks.length) issues.push(`The check step of ${label} does not receive the job's evidence directory and nonce`);
  const last = Math.max(...checks);
  for (const { command, cwd } of commands) {
    const runs = positions(command, cwd).filter(index => wired(steps[index]) && index > sources[0]);
    if (!runs.length) {
      issues.push(`${command} in ${label} does not run after the evidence step with its directory and nonce`);
    } else if (!(Math.max(...runs) < last)) {
      issues.push(`The check step of ${label} must run after ${command}`);
    }
  }
  return issues;
}

/** The evidence step: create the directory and nonce and hand them to later steps. */
function main() {
  const { dir, nonce } = createEvidence();
  if (process.env.GITHUB_OUTPUT) {
    appendFileSync(process.env.GITHUB_OUTPUT, `dir=${dir}\nnonce=${nonce}\n`);
    console.log(`Coverage evidence for this job run goes to ${dir}`);
  } else {
    // Local use: eval "$(node script/core/web-evidence.mjs)"
    console.log(`export ${evidenceDirVariable}='${dir}' ${evidenceNonceVariable}='${nonce}'`);
  }
}

if (process.argv[1] && resolve(process.argv[1]) === fileURLToPath(import.meta.url)) main();
