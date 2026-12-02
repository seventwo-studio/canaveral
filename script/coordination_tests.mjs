#!/usr/bin/env node
/** Run the compiled coordination suites. Timing-sensitive files run serially on
 * their own runner in CI and run last when testing both groups locally. */
import { spawnSync } from 'node:child_process';
import { readdirSync } from 'node:fs';
import { resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import durations from './coordination_test_durations.json' with { type: 'json' };

const root = fileURLToPath(new URL('../coordination/', import.meta.url));
const testDirectories = ['dist/test', 'dist/test/control', 'dist/test/capabilities', 'dist/test/host-modules', 'dist/test/standalone-host'];
const timedFiles = ['lease-tunnels', 'mobile-live-leases', 'mobile-live', 'mobile-live-android', 'mobile-live-owned', 'requests-visibility', 'android-warm-pool']
  .map(name => `dist/test/control/${name}.test.js`);

function discoverFiles() {
  return testDirectories.flatMap(dir => readdirSync(resolve(root, dir))
    .filter(name => name.endsWith('.test.js'))
    .map(name => `${dir}/${name}`)).sort();
}

export const CI_SHARD_COUNT = 2;

export function planShards(files, count = CI_SHARD_COUNT, milliseconds = durations.milliseconds) {
  for (const file of timedFiles) {
    if (!files.includes(file)) throw new Error(`Timed test file ${file} is missing. Build coordination or update the timed suite list.`);
  }
  if (files.length !== new Set(files).size) throw new Error('Duplicate coordination test files.');
  const groups = { parallel: files.filter(file => !timedFiles.includes(file)), timed: timedFiles };
  for (const [group, members] of Object.entries(groups)) {
    if (members.length < count) throw new Error(`Cannot split ${group} into ${count} nonempty shards.`);
  }

  return Object.fromEntries(Object.entries(groups).map(([group, members]) => {
    const knownWeights = members.map(file => milliseconds[file]).filter(ms => ms > 0).sort((a, b) => a - b);
    const fallback = knownWeights[Math.floor(knownWeights.length / 2)] ?? 1000;
    const weight = file => milliseconds[file] ?? fallback;
    const shards = Array.from({ length: count }, () => ({ milliseconds: 0, files: [] }));
    // Place the longest remaining file on the lightest shard. Break ties by
    // filename and shard index so new suites also get a stable assignment.
    const longestFirst = [...members].sort((a, b) => weight(b) - weight(a) || (a < b ? -1 : 1));
    const assignments = new Map();
    for (const file of longestFirst) {
      const lightest = shards.reduce((a, b) => b.milliseconds < a.milliseconds ? b : a);
      lightest.milliseconds += weight(file);
      assignments.set(file, lightest);
    }
    for (const file of members) assignments.get(file).files.push(file);
    return [group, shards];
  }));
}

function main(args) {
  const group = args.find(arg => arg.startsWith('--group='))?.slice('--group='.length) ?? 'all';
  if (!['all', 'parallel', 'timed'].includes(group)) throw new Error(`Unknown test group ${group}. Choose all, parallel or timed.`);

  const shardOption = args.find(arg => arg.startsWith('--shard='));
  const match = shardOption?.match(/^--shard=([1-9]\d*)\/([1-9]\d*)$/);
  const index = match ? Number(match[1]) : 1;
  const count = match ? Number(match[2]) : 1;
  if (shardOption && (!match || index > count)) throw new Error('Use --shard=INDEX/COUNT with a one-based index.');

  const groups = planShards(discoverFiles(), count);
  const selected = group === 'all' ? Object.keys(groups) : [group];
  const dryRun = args.includes('--dry-run');
  const extra = args.filter(arg => arg !== '--dry-run' && !arg.startsWith('--group=') && !arg.startsWith('--shard='));
  let status = 0;
  for (const name of selected) {
    const { files, milliseconds } = groups[name][index - 1];
    console.log(`# coordination tests: ${name} shard ${index}/${count}, ${files.length} files, ${(milliseconds / 1000).toFixed(1)}s estimated total file time`);
    if (dryRun) {
      console.log(files.join('\n'));
      continue;
    }
    const concurrency = name === 'timed' ? ['--test-concurrency=1'] : [];
    const result = spawnSync(process.execPath, ['--test', '--test-force-exit', ...extra, ...concurrency, ...files], { cwd: root, stdio: 'inherit' });
    status ||= result.status ?? 1;
  }
  return status;
}

if (process.argv[1] && resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  try {
    process.exitCode = main(process.argv.slice(2));
  } catch (error) {
    console.error(error.message);
    process.exitCode = 2;
  }
}
