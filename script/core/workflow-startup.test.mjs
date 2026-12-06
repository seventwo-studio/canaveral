import assert from 'node:assert/strict';
import { readFileSync, readdirSync } from 'node:fs';
import test from 'node:test';
import { parse } from 'yaml';

const directory = new URL('../../.github/workflows/', import.meta.url);
// https://docs.github.com/en/actions/reference/workflows-and-actions/reusing-workflow-configurations
const callKeys = new Set(['name', 'uses', 'with', 'secrets', 'strategy', 'needs', 'if', 'concurrency', 'permissions', 'cache-mode']);

function startupErrors(workflows) {
  const issues = [];
  for (const [file, workflow] of Object.entries(workflows)) {
    for (const [id, job] of Object.entries(workflow.jobs ?? {})) {
      const label = file + ' job ' + id;
      for (const { uses } of job.steps ?? []) {
        // The repository requires a full commit pin for repository actions.
        // Local actions and Docker images use different reference formats.
        if (uses && !uses.startsWith('./') && !uses.startsWith('docker://') && !/@[\da-f]{40}$/i.test(uses)) {
          issues.push(label + ' must pin ' + uses + ' to a full commit SHA');
        }
      }
      if (!job.uses) continue;
      for (const key of Object.keys(job).filter(key => !callKeys.has(key))) {
        issues.push(label + ' cannot use ' + key + ' when calling a workflow');
      }
      const target = /^\.\/\.github\/workflows\/([\w.-]+\.ya?ml)$/.exec(job.uses)?.[1];
      if (!target) continue;
      const events = workflows[target]?.on ?? {};
      if (!Object.hasOwn(events, 'workflow_call')) {
        issues.push(label + ' must call an existing workflow_call target');
        continue;
      }
      const inputs = events.workflow_call?.inputs ?? {};
      const values = job.with ?? {};
      for (const [name, value] of Object.entries(values)) {
        if (!Object.hasOwn(inputs, name)) issues.push(label + ' passes unknown input ' + name);
        else if (!(typeof value === 'string' && value.includes('$' + '{{')) && typeof value !== inputs[name].type) {
          issues.push(label + ' passes the wrong type for ' + name);
        }
      }
      for (const [name, definition] of Object.entries(inputs)) {
        if (definition.required && !Object.hasOwn(values, name)) issues.push(label + ' omits required input ' + name);
      }
    }
  }
  return issues;
}

test('repository workflows use full action pins and valid reusable calls', () => {
  const files = readdirSync(directory).filter(file => /\.ya?ml$/.test(file));
  const workflows = Object.fromEntries(files.map(file => [file, parse(readFileSync(new URL(file, directory), 'utf8'))]));
  assert.deepEqual(startupErrors(workflows), []);
});

test('action pins reject a truncated SHA before GitHub loads the workflow', () => {
  const fullPin = 'actions/setup-node@49933ea5288caeca8642d1e84afbd3f7d6820020';
  const shortPin = fullPin.replace('84afbd', '84bd');
  const step = { uses: shortPin };
  const workflow = { jobs: { detect: { steps: [step] } } };
  const check = () => startupErrors({ 'validate.yaml': workflow });
  assert.deepEqual(check(), ['validate.yaml job detect must pin ' + shortPin + ' to a full commit SHA']);
  step.uses = fullPin;
  assert.deepEqual(check(), []);
});

test('caller jobs reject step keys, missing inputs and wrong literal types', () => {
  const callee = { on: { workflow_call: { inputs: { jobs: { type: 'string', required: true } } } } };
  const caller = { jobs: { core: { uses: './.github/workflows/core.yaml', steps: [], with: { flag: true } } } };
  const check = () => startupErrors({ 'validate.yaml': caller, 'core.yaml': callee });
  assert.deepEqual(check(), [
    'validate.yaml job core cannot use steps when calling a workflow',
    'validate.yaml job core passes unknown input flag',
    'validate.yaml job core omits required input jobs',
  ]);
  delete caller.jobs.core.steps;
  caller.jobs.core.with = { jobs: false };
  assert.deepEqual(check(), ['validate.yaml job core passes the wrong type for jobs']);
});
