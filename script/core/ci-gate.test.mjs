import assert from 'node:assert/strict';
import test from 'node:test';
import { gateErrors, shards } from './ci-gate.mjs';

const success = outputs => ({ result: 'success', outputs });
function fixture(scope = true) {
  const plan = { validate: { validate: true, 'workflow-lint': true, core: scope, ...Object.fromEntries(shards.map(id => [id, scope])) }, core: { foundation: scope } };
  const results = {
    detect: success(),
    validate: success({ 'core-coverage': 'true' }),
    'workflow-lint': success(),
    core: scope ? success({ results: JSON.stringify({ foundation: success() }) }) : { result: 'skipped' },
    ...Object.fromEntries(shards.map(id => [id, scope ? success({ completed: 'true' }) : { result: 'skipped' }])),
  };
  return { plan, results };
}

for (const [label, change, expected] of [
  ['all selected proofs exist', () => {}, false],
  ['selected shard skips', ({ results }) => { results[shards[0]].result = 'skipped'; }, true],
  ['selected shard fails', ({ results }) => { results[shards[0]].result = 'failure'; }, true],
  ['selected shard cancelled', ({ results }) => { results[shards[0]].result = 'cancelled'; }, true],
  ['unselected job failure', ({ plan, results }) => { plan.validate[shards[0]] = false; results[shards[0]].result = 'failure'; }, true],
  ['missing proof', ({ results }) => { delete results[shards[0]].outputs.completed; }, true],
  ['missing coverage proof', ({ results }) => { delete results.validate.outputs['core-coverage']; }, true],
  ['missing job', ({ results }) => { delete results[shards[0]]; }, true],
  ['unknown job', ({ results }) => { results.extra = { result: 'skipped' }; }, true],
  ['bad plan flag', ({ plan }) => { plan.validate[shards[0]] = 'false'; }, true],
  ['missing selection', ({ plan }) => { delete plan.validate[shards[0]]; }, true],
  ['detector fails', ({ results }) => { results.detect.result = 'failure'; }, true],
  ['detector cancelled', ({ results }) => { results.detect.result = 'cancelled'; }, true],
  ['unexpected nested skip', ({ results }) => { results.core.outputs.results = '{"foundation":{"result":"skipped"}}'; }, true],
  ['missing nested result', ({ results }) => { results.core.outputs.results = '{}'; }, true],
]) test(label, () => {
  const input = fixture();
  change(input);
  input.results.detect.outputs = { plan: JSON.stringify(input.plan) };
  assert.equal(gateErrors(input.results).length > 0, expected);
});

test('unselected skips require a successful detector and cancellation cannot pass', () => {
  const { plan, results } = fixture(false);
  results.detect.outputs = { plan: JSON.stringify(plan) };
  assert.deepEqual(gateErrors(results), []);
  assert.notDeepEqual(gateErrors(results, true), []);
  results.detect.result = 'skipped';
  assert.notDeepEqual(gateErrors(results), []);
});

test('a core job can skip while another core job succeeds', () => {
  const { plan, results } = fixture();
  plan.core.followup = false;
  results.core.outputs.results = '{"foundation":{"result":"success"},"followup":{"result":"skipped"}}';
  results.detect.outputs = { plan: JSON.stringify(plan) };
  assert.deepEqual(gateErrors(results), []);
});
