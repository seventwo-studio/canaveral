import assert from 'node:assert/strict';
import test from 'node:test';
import { checkPlatformInventory, checkRegistry, checkSkippedTests, deriveCapabilities } from './check-coverage.mjs';

function fixture() {
  const command = 'cargo test --locked';
  return {
    map: { coverage: [{ capabilities: ['api:list'], checks: [{ job: 'core/foundation', tests: ['http::verified'] }] }] },
    sources: { api: ['api:list'] },
    inventories: { 'core/foundation': { commands: [command], tests: new Set(['http::verified']) } },
    validate: {
      on: { pull_request: null },
      jobs: { core: { uses: './.github/workflows/core.yaml' }, 'ci-required': { needs: ['core'] } },
    },
    core: { on: { workflow_call: null }, jobs: { foundation: { steps: [{ run: command }] } } },
  };
}

test('complete registry passes', () => {
  assert.doesNotThrow(() => checkRegistry(fixture()));
});

test('missing derived capability fails', () => {
  const data = fixture();
  data.map.coverage.pop();
  assert.throws(() => checkRegistry(data), /Missing capability api:list/);
});

test('missing or ignored test fails', () => {
  const data = fixture();
  data.map.coverage[0].checks[0].tests = ['http::unlisted'];
  assert.throws(() => checkRegistry(data), /Unknown or ignored test http::unlisted/);
});

test('nonexistent hosted job fails', () => {
  const data = fixture();
  data.map.coverage[0].checks[0].job = 'core/unknown';
  assert.throws(() => checkRegistry(data), /Unknown hosted job core\/unknown/);
});

test('job missing from ci-required fails', () => {
  const data = fixture();
  data.validate.jobs['ci-required'].needs.pop();
  assert.throws(() => checkRegistry(data), /core\/foundation is missing from the mandatory ci-required set/);
});

test('job skipped on pull requests fails', () => {
  const data = fixture();
  data.core.jobs.foundation.if = "github.event_name == 'workflow_dispatch'";
  assert.throws(() => checkRegistry(data), /core\/foundation is missing from the mandatory ci-required set/);
});

test('test command removed from the workflow fails', () => {
  const data = fixture();
  data.core.jobs.foundation.steps.pop();
  assert.throws(() => checkRegistry(data), /A test command is absent or conditional/);
});

test('installer public surface is derived from Rust and CLI inventory', () => {
  const sources = deriveCapabilities({
    paths: { '/test': { get: { operationId: 'test' } } },
    components: { schemas: { ErrorCode: { enum: ['test'] }, TestState: { enum: ['ready'] } } },
  }, ['install'], ['install --allow-state-format-change']);
  assert.ok(sources.cli.includes('cli:install'));
  assert.ok(sources['installer-cli'].includes('installer-cli:install --allow-state-format-change'));
  assert.ok(sources.trait.includes('trait:Host.run_as'));
  assert.ok(sources['installer-phase'].includes('installer-phase:RestoreStart'));
  assert.ok(sources['installer-error'].includes('installer-error:StateFormatChange'));
});

test('platform-only installer evidence requires a test on the named runner', () => {
  const map = { coverage: [{ checks: [
    { job: 'core/installer', tests: ['portable'] },
    { job: 'core/installer', platform: 'darwin', tests: ['mac-only'] },
  ] }] };
  assert.doesNotThrow(() => checkPlatformInventory(map, 'core/installer', 'linux', new Set(['portable'])));
  assert.throws(() => checkPlatformInventory(map, 'core/installer', 'darwin', new Set(['portable'])),
    /Unknown or ignored test mac-only in hosted job core\/installer on darwin/);
  assert.doesNotThrow(() => checkPlatformInventory(map, 'core/installer', 'darwin', new Set(['portable', 'mac-only'])));
});

test('installer job cannot exclude a required matrix platform', () => {
  const data = fixture();
  data.platformJobs = { 'core/installer': { linux: 'ubuntu-24.04', darwin: 'macos-15' } };
  data.core.jobs.installer = {
    'runs-on': '${{ matrix.os }}',
    strategy: { matrix: {
      os: ['ubuntu-24.04', 'macos-15'],
      exclude: [{ os: 'macos-15' }],
    } },
  };
  assert.throws(() => checkRegistry(data), /Incorrect hosted platform matrix in core\/installer/);
});

test('not-hosted evidence cannot replace a required or covered capability', () => {
  const data = fixture();
  data.map.notHosted = [{ capability: 'api:list', reason: 'needs a device' }];
  assert.throws(() => checkRegistry(data), /Invalid or duplicated not-hosted capability/);
  data.map.notHosted = [{ capability: 'feature:real-boot', reason: 'needs a device' }];
  assert.doesNotThrow(() => checkRegistry(data));
});

test('undeclared skipped test fails', () => {
  const declared = { quarantine: [], extended: [] };
  assert.throws(() => checkSkippedTests(declared, new Set(['http::hidden_skip']), '2026-12-01'),
    /Undeclared skipped test http::hidden_skip/);
});

test('expired quarantine fails', () => {
  const declared = {
    quarantine: [{ test: 'http::quarantined', owner: 'core', expires: '2026-12-01', issue: '#1' }],
    extended: [],
  };
  assert.throws(() => checkSkippedTests(declared, new Set(['http::quarantined']), '2026-12-01'),
    /Invalid or expired quarantine for http::quarantined/);
});
