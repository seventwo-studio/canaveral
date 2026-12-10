const webJobs = ['core/foundation-web', 'core/foundation-web-portable'];

// The runners each job's matrix must expand to. A job inventories its own results on
// every one of them, so a test skipped or excluded on one platform is never credited
// there from another, and dropping a runner from a matrix fails the registry check.
const runners = {
  'core/foundation-web': ['ubuntu-24.04'],
  'core/foundation-web-portable': ['macos-15', 'windows-2025'],
  'core/foundation-browser': ['ubuntu-24.04', 'macos-15'],
};

// Each suite is credited only from the results its own required step records with the
// job's nonce in the job's evidence directory (web-evidence.mjs), never from listing or
// rerunning the tests. `results` names that file.
export const webRuns = [
  {
    jobs: webJobs, runners, command: 'npm --prefix sdk/typescript test', target: 'sdk-unit', format: 'vitest',
    results: 'sdk-unit.json', platformJob: true,
  },
  {
    jobs: webJobs, runners, command: 'npm --prefix dashboard/foundation test', target: 'dashboard-unit', format: 'vitest',
    results: 'dashboard-unit.json', platformJob: true,
  },
  {
    jobs: ['core/foundation-browser'], runners, command: 'npm --prefix dashboard/foundation run test:browser',
    format: 'playwright', results: 'browser.json', platformJob: true,
  },
];

// Source files of these suites, scanned for expected-failure and retry markers.
export const webTestSources = [
  'sdk/typescript/test',
  'sdk/typescript/vitest.config.mjs',
  'dashboard/foundation/src',
  'dashboard/foundation/scripts',
  'dashboard/foundation/e2e',
  'dashboard/foundation/vite.config.ts',
  'dashboard/foundation/playwright.config.ts',
];

function operations(contract) {
  return Object.values(contract.paths).flatMap(path => Object.entries(path)
    .filter(([method]) => /^(get|put|post|patch|delete|options|head|trace)$/.test(method))
    .map(([, operation]) => operation.operationId));
}

// Every OpenAPI operation needs its own SDK method evidence, separate from
// the daemon's route coverage.
export function sdkCapabilities(contract) {
  return operations(contract).map(name => `sdk-method:${name}`);
}

export function derive(add, _rustMembers, _read, contract) {
  add('sdk-method', operations(contract));
}
