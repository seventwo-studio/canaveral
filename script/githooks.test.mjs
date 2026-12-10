import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { chmodSync, copyFileSync, mkdirSync, mkdtempSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import test from 'node:test';
import { fileURLToPath } from 'node:url';
import { commitMessageProblem } from './githooks.mjs';

const ROOT = fileURLToPath(new URL('..', import.meta.url));

test('commit messages follow the PR message policy', () => {
  for (const message of ['fix: valid', 'feat(api)!: change behavior\n\nExplain the change.\n', 'fix: valid\r\n\r\nBody\r\n', 'Revert "old change"', `fix: ${'🚀'.repeat(72)}`, 'chore: merge main into feat/x\n']) {
    assert.equal(commitMessageProblem(message), undefined, message);
  }
  const cases = {
    "Merge branch 'main' into feat/x\n": /merge commits/,
    'fixup! fix: valid\n': /fixup/,
    'Fix: capitalised type\n': /lowercase type/,
    'fix:missing space\n': /lowercase type/,
    'fix: \n': /add a summary/,
    [`fix: ${'x'.repeat(73)}\n`]: /73 characters/,
    'fix: valid\nbody without separator\n': /blank line/,
  };
  for (const [message, reason] of Object.entries(cases)) assert.match(commitMessageProblem(message) ?? '', reason, message);
});

function repository() {
  const dir = mkdtempSync(join(tmpdir(), 'canaveral-githooks-'));
  mkdirSync(join(dir, 'script'));
  mkdirSync(join(dir, '.githooks'));
  for (const file of ['script/githooks.mjs', 'script/check_no_python.mjs', '.githooks/pre-commit', '.githooks/commit-msg']) copyFileSync(join(ROOT, file), join(dir, file));
  for (const hook of ['pre-commit', 'commit-msg']) chmodSync(join(dir, '.githooks', hook), 0o755);
  const git = (...args) => spawnSync('git', ['-c', 'core.hooksPath=.githooks', '-c', 'user.name=Test', '-c', 'user.email=test@example.com', '-c', 'commit.gpgsign=false', ...args], { cwd: dir, encoding: 'utf8' });
  git('init', '-q', '-b', 'main');
  git('add', '.');
  assert.equal(git('commit', '-q', '-m', 'chore: start').status, 0);
  return { dir, git, cleanup: () => rmSync(dir, { recursive: true, force: true }) };
}

test('the installed hooks reject what the PR checks would reject', t => {
  const { dir, git, cleanup } = repository();
  t.after(cleanup);
  const commit = (file, content, message = 'feat: add a file') => {
    writeFileSync(join(dir, file), content);
    git('add', file);
    const result = git('commit', '-q', '-m', message);
    if (result.status !== 0) git('reset', '-q', 'HEAD', '--', file);
    return result;
  };

  let result = commit('notes.md', 'fine\n', 'Add notes');
  assert.notEqual(result.status, 0);
  assert.match(result.stderr, /commit-msg: the subject must read/);
  assert.equal(commit('notes.md', 'fine\n').status, 0);

  result = commit('trailing.md', 'trailing space \n');
  assert.notEqual(result.status, 0);
  assert.match(result.stderr, /whitespace errors/);

  result = commit('tool.py', 'print(1)\n');
  assert.notEqual(result.status, 0);
  assert.match(result.stderr, /forbidden source extension/);

  result = commit('disk.img', Buffer.alloc(5 * 1024 * 1024 + 1, 1));
  assert.notEqual(result.status, 0);
  assert.match(result.stderr, /5\.0 MiB/);

  // Merging main into a branch: the default message fails the policy, a conventional one passes.
  git('switch', '-q', '-c', 'feat/x');
  assert.equal(commit('branch.md', 'branch\n').status, 0);
  git('switch', '-q', 'main');
  assert.equal(commit('main.md', 'main\n').status, 0);
  git('switch', '-q', 'feat/x');
  result = git('merge', '--no-ff', '--no-edit', 'main');
  assert.notEqual(result.status, 0);
  assert.match(result.stderr, /merge commits need a conventional message/);
  git('merge', '--abort');
  assert.equal(git('merge', '--no-ff', '-m', 'chore: merge main into feat/x', 'main').status, 0);

  // A conflicted merge is checked for leftover markers only, not for the other side's whitespace.
  writeFileSync(join(dir, 'shared.md'), 'base\n');
  git('add', 'shared.md');
  assert.equal(git('commit', '-q', '-m', 'docs: add shared').status, 0);
  git('switch', '-q', 'main');
  writeFileSync(join(dir, 'shared.md'), 'from main \n');
  git('add', 'shared.md');
  assert.equal(git('commit', '-q', '--no-verify', '-m', 'docs: change shared on main').status, 0);
  git('switch', '-q', 'feat/x');
  writeFileSync(join(dir, 'shared.md'), 'from branch\n');
  git('add', 'shared.md');
  assert.equal(git('commit', '-q', '-m', 'docs: change shared on the branch').status, 0);
  assert.notEqual(git('merge', '-m', 'chore: merge main into feat/x', 'main').status, 0);
  git('add', 'shared.md');
  result = git('commit', '-q', '--no-edit');
  assert.notEqual(result.status, 0);
  assert.match(result.stderr, /pre-commit: conflict markers/);
  writeFileSync(join(dir, 'shared.md'), 'from main \nfrom branch\n');
  git('add', 'shared.md');
  result = git('commit', '-q', '--no-edit');
  assert.equal(result.status, 0, result.stderr);
});

test('unformatted Rust is rejected when rustfmt is installed', { skip: spawnSync('rustfmt', ['--version']).status !== 0 && 'rustfmt is not installed' }, t => {
  const { dir, git, cleanup } = repository();
  t.after(cleanup);
  writeFileSync(join(dir, 'lib.rs'), 'fn  main( ){}\n');
  git('add', 'lib.rs');
  const result = git('commit', '-q', '-m', 'feat: add rust');
  assert.notEqual(result.status, 0);
  assert.match(result.stderr, /lib\.rs is not rustfmt-formatted/);
  writeFileSync(join(dir, 'lib.rs'), 'fn main() {}\n');
  git('add', 'lib.rs');
  assert.equal(git('commit', '-q', '-m', 'feat: add rust').status, 0);
});
