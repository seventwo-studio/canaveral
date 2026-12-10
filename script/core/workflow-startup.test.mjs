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

// A called workflow may request only permissions its caller grants; GitHub
// otherwise rejects the whole run at startup, before any job reports.
// https://docs.github.com/en/actions/sharing-automations/reusing-workflows#access-and-permissions
const levels = { none: 0, read: 1, write: 2 };
const scopes = ['actions', 'attestations', 'checks', 'contents', 'deployments', 'discussions', 'id-token', 'issues',
  'models', 'packages', 'pages', 'pull-requests', 'repository-projects', 'security-events', 'statuses'];

function permissionSet(value, label, issues) {
  if (value === undefined) return undefined;
  if (value === 'read-all' || value === 'write-all') {
    return Object.fromEntries(scopes.map(scope => [scope, value === 'read-all' ? 1 : 2]));
  }
  if (value === null || typeof value !== 'object' || Array.isArray(value)) {
    issues.push(label + ' has unsupported permissions ' + JSON.stringify(value));
    return {};
  }
  const set = {};
  for (const [scope, level] of Object.entries(value)) {
    if (!Object.hasOwn(levels, level)) issues.push(label + ' has unsupported level ' + level + ' for ' + scope);
    else set[scope] = levels[level];
  }
  return set;
}

export function permissionErrors(workflows) {
  const issues = [];
  const name = level => Object.keys(levels).find(key => levels[key] === level);
  function within(requested, granted, label) {
    for (const [scope, level] of Object.entries(requested ?? {})) {
      if (level > (granted[scope] ?? 0)) {
        issues.push(`${label} requests ${scope}: ${name(level)} but its caller grants ${name(granted[scope] ?? 0)}`);
      }
    }
  }
  // Checks one call edge and every call the callee makes in turn, with the
  // permissions it can actually hold.
  function visit(target, granted, path) {
    const callee = workflows[target];
    if (!callee || path.includes(target)) return;
    const label = [...path, target].join(' -> ');
    const top = permissionSet(callee.permissions, label, issues);
    within(top, granted, label);
    for (const [id, job] of Object.entries(callee.jobs ?? {})) {
      const own = permissionSet(job.permissions, `${label} job ${id}`, issues);
      within(own, granted, `${label} job ${id}`);
      const nested = /^\.\/\.github\/workflows\/([\w.-]+\.ya?ml)$/.exec(job.uses ?? '')?.[1];
      if (nested) visit(nested, own ?? top ?? granted, [...path, target]);
    }
  }
  for (const [file, workflow] of Object.entries(workflows)) {
    if (Object.hasOwn(workflow.on ?? {}, 'workflow_call') && Object.keys(workflow.on).length === 1) continue;
    const top = permissionSet(workflow.permissions, file, issues);
    for (const [id, job] of Object.entries(workflow.jobs ?? {})) {
      const target = /^\.\/\.github\/workflows\/([\w.-]+\.ya?ml)$/.exec(job.uses ?? '')?.[1];
      if (!target) continue;
      const granted = permissionSet(job.permissions, `${file} job ${id}`, issues) ?? top;
      // The default token permissions are a repository setting this check cannot read.
      if (!granted) { issues.push(`${file} job ${id} must declare the permissions it grants ${target}`); continue; }
      visit(target, granted, [`${file} job ${id}`]);
    }
  }
  return issues;
}

test('every caller grants each permission its called workflows request', () => {
  const files = readdirSync(directory).filter(file => /\.ya?ml$/.test(file));
  const workflows = Object.fromEntries(files.map(file => [file, parse(readFileSync(new URL(file, directory), 'utf8'))]));
  assert.deepEqual(permissionErrors(workflows), []);
  // Nightly and release validation call the full validation workflow.
  const callers = Object.entries(workflows).flatMap(([file, workflow]) => Object.entries(workflow.jobs ?? {})
    .filter(([, job]) => job.uses === './.github/workflows/validate.yaml').map(([id]) => `${file}/${id}`));
  assert.deepEqual(callers.sort(), ['core-soak.yaml/validation', 'release.yaml/validation']);
});

test('the permission check rejects a callee that exceeds any caller, at any depth', () => {
  const caller = { on: { schedule: [] }, permissions: { contents: 'write' },
    jobs: { call: { uses: './.github/workflows/middle.yaml', permissions: { contents: 'read', actions: 'read' } } } };
  const middle = { on: { workflow_call: {} }, permissions: { contents: 'read' },
    jobs: { detect: { permissions: { actions: 'read' } }, inner: { uses: './.github/workflows/leaf.yaml' } } };
  const leaf = { on: { workflow_call: {} }, jobs: { gate: { permissions: { contents: 'read', 'pull-requests': 'read' } } } };
  const check = () => permissionErrors({ 'caller.yaml': caller, 'middle.yaml': middle, 'leaf.yaml': leaf });
  assert.deepEqual(check(), [
    'caller.yaml job call -> middle.yaml -> leaf.yaml job gate requests pull-requests: read but its caller grants none',
  ]);
  leaf.jobs.gate.permissions['pull-requests'] = 'none';
  assert.deepEqual(check(), []);
  // The inner call inherits the middle workflow's own set, not the outer grant.
  leaf.jobs.gate.permissions.actions = 'read';
  assert.deepEqual(check(), ['caller.yaml job call -> middle.yaml -> leaf.yaml job gate requests actions: read but its caller grants none']);
  delete leaf.jobs.gate.permissions.actions;
  middle.permissions = 'write-all';
  assert.match(check().join('\n'), /middle\.yaml requests actions: write but its caller grants read/);
  middle.permissions = { contents: 'read' };
  delete caller.jobs.call.permissions;
  caller.permissions = undefined;
  assert.deepEqual(check(), ['caller.yaml job call must declare the permissions it grants middle.yaml']);
});
