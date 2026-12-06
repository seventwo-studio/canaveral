import assert from 'node:assert/strict';
import test from 'node:test';
import { checkRegistry, checkSkippedTests, sdkCapabilities, webInventory } from './check-coverage.mjs';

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

test('new OpenAPI operations also require independent SDK method coverage', () => {
  const data = fixture();
  data.sources.sdk = sdkCapabilities({ paths: {
    '/things': { parameters: [], get: { operationId: 'list' }, put: { operationId: 'create' } },
    '/watch': { get: { operationId: 'watchResources' } },
  } });
  assert.deepEqual(data.sources.sdk, ['sdk-method:list', 'sdk-method:create', 'sdk-method:watchResources']);
  assert.throws(() => checkRegistry(data), /Missing capability sdk-method:watchResources/);
});

test('web inventories qualify tests and separate skipped or expected failures', () => {
  const vitest = webInventory({ success: true, testResults: [{ assertionResults: [
    { fullName: 'contract methods list', status: 'passed' },
    { fullName: 'contract methods disabled', status: 'pending' },
  ] }] }, 'vitest', 'sdk-unit');
  assert.deepEqual([...vitest.names], ['sdk-unit::contract methods list']);
  assert.deepEqual([...vitest.skipped], ['sdk-unit::contract methods disabled']);
  const playwright = webInventory({ suites: [{ suites: [{ title: 'installation', specs: [
    { title: 'acceptance', tests: [
      { projectName: 'desktop-light', expectedStatus: 'passed' },
      { projectName: 'mobile-dark', expectedStatus: 'skipped' },
    ] },
  ] }] }] }, 'playwright');
  assert.deepEqual([...playwright.names], ['browser-desktop-light::installation acceptance']);
  assert.deepEqual([...playwright.skipped], ['browser-mobile-dark::installation acceptance']);
});

test('static proof commands must run in a mandatory job', () => {
  const data = fixture();
  data.map.coverage[0].checks = [{ job: 'core/foundation', commands: ['npm run check:generated'] }];
  assert.throws(() => checkRegistry(data), /Proof command npm run check:generated is absent/);
  data.core.jobs.foundation.steps.push({ run: 'npm run check:generated' });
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
