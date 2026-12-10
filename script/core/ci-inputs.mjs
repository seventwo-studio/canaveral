import { mkdtempSync, realpathSync, rmSync } from 'node:fs';
import { execFileSync } from 'node:child_process';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { parse } from 'yaml';

export const packageKey = (name, version, source) => JSON.stringify([name, version, source ?? null]);

export function changedLockPackages(before, after) {
  function entries(lock) {
    const packages = new Map();
    for (const entry of lock.split(/^\[\[package\]\]\s*$/m).slice(1)) {
      const field = key => new RegExp(`^${key} = "([^"]+)"$`, 'm').exec(entry)?.[1];
      const name = field('name'), version = field('version');
      if (!name || !version) throw Error('Unsupported Cargo.lock package');
      const key = packageKey(name, version, field('source'));
      if (packages.has(key)) throw Error('Duplicate Cargo.lock package');
      packages.set(key, entry.trim());
    }
    if (!packages.size) throw Error('Cargo.lock contains no packages');
    return packages;
  }
  const old = entries(before), next = entries(after);
  return new Set([...old.keys(), ...next.keys()].filter(key => old.get(key) !== next.get(key)));
}

export function changedMembers(before, after) {
  const members = /^(members\s*=\s*)\[([^\]]*)\]/m;
  const old = members.exec(before), next = members.exec(after);
  if (!old || !next || !before.startsWith('[workspace]') || !after.startsWith('[workspace]')
      || before.replace(members, 'members=[]') !== after.replace(members, 'members=[]')) return null;
  function list(match) {
    const values = match[2].replace(/#.*$/gm, '');
    const strings = /"([^"\\]+)"|'([^']+)'/g;
    if (values.replace(strings, '').replace(/[\s,]/g, '')) return undefined;
    return new Set([...values.matchAll(strings)].map(entry => entry[1] ?? entry[2]));
  }
  const previous = list(old), current = list(next);
  if (!previous || !current) return null;
  return new Set([...previous, ...current].filter(member => previous.has(member) !== current.has(member)));
}

export function changedCoverageJobs(before, after) {
  function entries(source) {
    const rows = new Map();
    for (const group of parse(source).coverage) {
      const checks = group.checks.map(({ job, ...proof }) => {
        if (typeof job !== 'string') throw Error('Coverage check has no job');
        return [job, Object.fromEntries(Object.entries(proof).sort(([a], [b]) => a.localeCompare(b)))];
      }).sort((a, b) => JSON.stringify(a).localeCompare(JSON.stringify(b)));
      for (const id of group.capabilities) rows.set(id, checks);
    }
    return rows;
  }
  const old = entries(before), next = entries(after);
  const jobs = new Set();
  for (const id of new Set([...old.keys(), ...next.keys()])) {
    const was = old.get(id) ?? [], now = next.get(id) ?? [];
    const key = check => JSON.stringify(check);
    const oldKeys = new Set(was.map(key)), newKeys = new Set(now.map(key));
    for (const check of was) if (!newKeys.has(key(check))) jobs.add(check[0]);
    for (const check of now) if (!oldKeys.has(key(check))) jobs.add(check[0]);
  }
  return jobs;
}

export function coverageCheckerInput(path) {
  return /^script\/core\/(?:check-coverage(?:\.test)?|[\w.-]+\.coverage)\.mjs$/.test(path);
}

export function inventoryJobs(validate, core) {
  const jobs = (workflow, prefix) => Object.entries(workflow.jobs)
    .filter(([, job]) => job.steps?.some(step => /^\s*node\s+(?:\.\/)?script\/core\/check-coverage\.mjs(?:\s|$)/m.test(step.run ?? '')))
    .map(([id]) => prefix + id);
  return [...jobs(validate, ''), ...jobs(core, 'core/')];
}

export function workflowJobs(path, validate, core) {
  if (path === '.github/workflows/core.yaml') return Object.keys(core.jobs).map(id => `core/${id}`);
  const direct = (workflow, prefix) => Object.entries(workflow.jobs)
    .filter(([, job]) => job.uses === `./${path}`).map(([id]) => prefix + id);
  return [...direct(validate, ''), ...direct(core, 'core/')];
}

export function archivedMetadata(cwd, revision, readMetadata) {
  const directory = realpathSync(mkdtempSync(join(tmpdir(), 'canaveral-ci-cargo-')));
  try {
    const archive = execFileSync('git', ['archive', revision], { cwd, maxBuffer: 128 * 1024 * 1024, timeout: 120_000 });
    execFileSync('tar', ['-xf', '-', '-C', directory], { input: archive, timeout: 120_000 });
    return { metadata: readMetadata(directory), directory };
  } finally {
    rmSync(directory, { recursive: true, force: true });
  }
}
