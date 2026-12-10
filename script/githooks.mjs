#!/usr/bin/env node
// Local Git hooks, installed once per clone with `npm run hooks`.
// They reject locally, in well under a second, what CI or the PR message policy
// would otherwise reject after a push. Builds, lints and tests stay in CI.
import { execFileSync, spawnSync } from 'node:child_process';
import { existsSync, readFileSync } from 'node:fs';
import { homedir } from 'node:os';
import { delimiter, isAbsolute, join, resolve } from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';

// The rules that seventwo-studio/.github's pr-message action applies to every
// commit in a pull request (its policy.mjs). A message must pass both.
export const RULES = [
  /^(?:Merge [^\r\n]+|[a-z]+(?:\([^)\r\n]+\))?!?: [^\r\n]{1,72}|Revert "[^"\r\n]{1,72}")(?:\r?\n|$)/u,
  /^(?:[a-z]+(?:\([^)\r\n]+\))?!?: [^\r\n]{1,72}|Revert "[^"\r\n]{1,72}")(?:\r?\n\r?\n[\s\S]+)?\r?\n?$/u,
];
export const MAX_STAGED_BYTES = 5 * 1024 * 1024;

/** Why a commit message would fail the PR message policy, or undefined when it passes. */
export function commitMessageProblem(message) {
  if (!message.isWellFormed() || Buffer.byteLength(message, 'utf8') > 65536) return 'the message must be well-formed text within 64 KiB.';
  if (RULES.every(rule => rule.test(message))) return undefined;
  const [subject = '', second] = message.split(/\r?\n/u);
  if (/^Merge /u.test(subject)) return 'merge commits need a conventional message too: git merge -m "chore: merge main into <branch>" (or edit the message when you conclude the merge).';
  if (/^(?:fixup|squash|amend)! /u.test(subject)) return 'fixup! and squash! commits are pushed as they are here (no rebasing); write a conventional subject instead.';
  const match = /^([a-z]+(?:\([^)\r\n]+\))?!?: )(.*)$/u.exec(subject);
  if (!match) return 'the subject must read "type: summary" or "type(scope): summary" with a lowercase type, for example "fix: reject expired leases".';
  if (!match[2].trim()) return 'add a summary after the type and colon.';
  const length = [...match[2]].length;
  if (length > 72) return `the summary has ${length} characters; keep it to 72.`;
  if (second !== undefined && second !== '') return 'leave a blank line between the subject and the body.';
  return 'the message does not match the conventional commit rules.';
}

function git(root, args, options = {}) {
  return execFileSync('git', args, { cwd: root, encoding: 'utf8', maxBuffer: 256 * 1024 * 1024, ...options });
}

function findTool(name) {
  const dirs = [...(process.env.PATH ?? '').split(delimiter), join(homedir(), '.cargo', 'bin')];
  return dirs.map(dir => dir && join(dir, name)).find(path => path && existsSync(path));
}

/** Added, copied, modified or renamed staged files, with their blob ids. Submodules are skipped. */
export function stagedFiles(root) {
  const names = new Set(git(root, ['diff', '--cached', '--name-only', '--diff-filter=ACMR', '-z']).split('\0').filter(Boolean));
  if (!names.size) return [];
  return git(root, ['ls-files', '--stage', '-z']).split('\0').filter(Boolean).map(line => {
    const tab = line.indexOf('\t');
    const [mode, id] = line.slice(0, tab).split(' ');
    return { mode, id, path: line.slice(tab + 1) };
  }).filter(file => names.has(file.path) && file.mode !== '160000');
}

function blob(root, id) {
  return execFileSync('git', ['cat-file', 'blob', id], { cwd: root, maxBuffer: 256 * 1024 * 1024 });
}

function merging(root) {
  const path = git(root, ['rev-parse', '--git-path', 'MERGE_HEAD']).trim();
  return existsSync(isAbsolute(path) ? path : join(root, path));
}

/** Returns the problems with the staged change; an empty list means the commit may proceed. */
export async function preCommitProblems(root, { warn = console.error } = {}) {
  const problems = [];
  const check = spawnSync('git', ['diff', '--cached', '--check'], { cwd: root, encoding: 'utf8' });
  // A merge stages everything the other side changed, which was checked where it was
  // written, so a merge is checked only for conflict markers left by its resolution.
  const merge = merging(root);
  if (check.status !== 0) {
    const entries = check.stdout.split(/\n(?=\S[^\n]*:\d+: )/u).filter(entry => !merge || entry.includes('conflict marker'));
    if (entries.length) problems.push(`${merge ? 'conflict markers' : 'whitespace errors or conflict markers'}:\n${entries.join('\n').trim()}`);
  }
  if (merge) return problems;

  const files = stagedFiles(root);
  if (!files.length) return problems;
  const sizes = git(root, ['cat-file', '--batch-check=%(objectsize)'], { input: `${files.map(file => file.id).join('\n')}\n` }).trim().split('\n').map(Number);
  files.forEach((file, i) => {
    if (sizes[i] > MAX_STAGED_BYTES) problems.push(`${file.path} is ${(sizes[i] / 1048576).toFixed(1)} MiB; build output, disk images and other large artifacts do not belong in Git.`);
  });
  const text = files.filter((file, i) => sizes[i] <= MAX_STAGED_BYTES && file.mode !== '120000');

  const scanner = join(root, 'script', 'check_no_python.mjs');
  if (existsSync(scanner)) {
    const { violations } = await import(pathToFileURL(scanner).href);
    for (const file of typeof violations === 'function' ? text : []) {
      const content = blob(root, file.id);
      for (const reason of violations(file.path, content.includes(0) ? '' : content.toString('utf8'))) problems.push(`${file.path}: ${reason} (see npm run check:no-python)`);
    }
  }

  const rust = text.filter(file => file.path.endsWith('.rs'));
  const rustfmt = rust.length ? findTool('rustfmt') : undefined;
  if (rust.length && !rustfmt) warn('pre-commit: rustfmt not found, skipping the Rust format check (CI still runs it).');
  for (const file of rustfmt ? rust : []) {
    // Format the staged content through stdin, which neither reads the working tree nor
    // follows `mod` declarations. `--check` exits 0 on stdin, so compare the output instead.
    const staged = blob(root, file.id).toString('utf8');
    const result = spawnSync(rustfmt, ['--edition', '2021', '--color', 'never'], { cwd: root, input: staged, encoding: 'utf8' });
    if (result.status !== 0) problems.push(`${file.path} could not be formatted:\n${result.stderr.trim().split('\n').slice(0, 20).join('\n')}`);
    else if (result.stdout !== staged) problems.push(`${file.path} is not rustfmt-formatted; run cargo fmt and stage the result.`);
  }

  const workflows = text.filter(file => /^\.github\/workflows\/[^/]+\.ya?ml$/u.test(file.path)).map(file => file.path);
  const actionlint = workflows.length ? findTool('actionlint') : undefined;
  if (workflows.length && !actionlint) warn('pre-commit: actionlint not found, skipping the workflow check (CI still runs it).');
  if (actionlint) {
    const result = spawnSync(actionlint, ['-shellcheck=', '-pyflakes=', ...workflows], { cwd: root, encoding: 'utf8' });
    if (result.status !== 0) problems.push(`actionlint:\n${(result.stdout + result.stderr).trim()}`);
  }

  const boundaries = join(root, 'script', 'check_boundaries.mjs');
  if (existsSync(boundaries) && text.some(file => file.path.startsWith('coordination/src/') || file.path === 'script/boundary-allowlist.json')) {
    const result = spawnSync(process.execPath, [boundaries], { cwd: root, encoding: 'utf8' });
    if (result.status !== 0) problems.push(`component boundaries:\n${(result.stdout + result.stderr).trim()}`);
  }
  return problems;
}

export async function main(hook, args, { root = git(process.cwd(), ['rev-parse', '--show-toplevel']).trim(), log = console.error } = {}) {
  if (hook === 'commit-msg') {
    const problem = commitMessageProblem(readFileSync(resolve(root, args[0]), 'utf8'));
    if (problem) log(`commit-msg: ${problem}\nThe PR message policy checks every commit in a pull request against the same rules.`);
    return problem ? 1 : 0;
  }
  if (hook === 'pre-commit') {
    const problems = await preCommitProblems(root, { warn: log });
    for (const problem of problems) log(`pre-commit: ${problem}`);
    if (problems.length) log('pre-commit: fix these and commit again rather than bypassing the hook.');
    return problems.length ? 1 : 0;
  }
  throw new Error('Usage: node script/githooks.mjs commit-msg <message-file> | pre-commit');
}

if (process.argv[1] && resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  main(process.argv[2], process.argv.slice(3)).then(code => { process.exitCode = code; }, error => { console.error(error.message); process.exitCode = 1; });
}
