const webJobs = ['core/foundation-web', 'core/foundation-web-portable'];

export const webRuns = [
  { jobs: webJobs, command: 'npm --prefix sdk/typescript test', target: 'sdk-unit', format: 'vitest' },
  { jobs: webJobs, command: 'npm --prefix dashboard/foundation test', target: 'dashboard-unit', format: 'vitest' },
  { jobs: ['core/foundation-browser'], command: 'npm --prefix dashboard/foundation run test:browser', format: 'playwright' },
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
