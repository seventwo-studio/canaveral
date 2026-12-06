import { copyFileSync, mkdirSync, readFileSync, writeFileSync } from 'node:fs';
import { join } from 'node:path';
import { fileURLToPath } from 'node:url';

const root = fileURLToPath(new URL('.', import.meta.url));
const [mode, directory, argument] = process.argv.slice(2);
const actions = new Set([
  'SendRequest', 'Request', 'Open', 'Propose', 'Vote', 'Ack', 'Release', 'Commit',
  'Grant', 'ShutDown', 'Minority', 'Promise', 'ReceivePromise', 'Retry',
  'Campaign', 'Ballot', 'HearBallot', 'Install', 'Supply', 'CatchUp', 'Start',
  'HostEvent', 'Crash', 'Restart', 'Network', 'Flip', 'Watch', 'Tick',
  'FenceLost', 'Approve', 'Surrender', 'ReceiveSurrender', 'Recover',
  'OfferJoin', 'Join', 'ConfirmCleanup', 'SendCommand', 'ReceiveCommand', 'Drain',
]);

function completeGuard(expression) {
  if (expression.includes("'") || /\b(?:LET|IF|CASE|UNCHANGED)\b/.test(expression)) return false;
  if (/(?:\\\/|\/\\|=>|=|:|\bTHEN|\bELSE)\s*$/.test(expression)) return false;
  // Only wrap standalone clauses. The full TLC report retains coverage
  // for multiline clauses and inner expressions that are left alone.
  const unquoted = expression.replace(/"[^"]*"/g, '');
  return [...'([{'].every((open, i) =>
    unquoted.split(open).length === unquoted.split(')]}'[i]).length);
}

function prepare(config) {
  mkdirSync(directory, { recursive: true });
  for (const file of ['LeaseSchedules.tla', `${config}.cfg`]) {
    copyFileSync(join(root, file), join(directory, file));
  }
  const lines = readFileSync(join(root, 'Lease.tla'), 'utf8').split('\n');
  const output = [];
  const guards = [];
  const writes = Object.fromEntries([...actions].map(action => [action, []]));
  let operator = '';
  for (const [index, line] of lines.entries()) {
    const definition = /^([A-Za-z]\w*)(?:\([^)]*\))? ==/.exec(line);
    if (definition) operator = definition[1];
    if (actions.has(operator) && /\b[a-zA-Z]+'\s*=/.test(line)) {
      writes[operator].push(output.length + 1);
    }
    const clause = /^(\s*(?:IN\s+)?\/\\\s+)(.+)$/.exec(line);
    if (!actions.has(operator) || !clause || !completeGuard(clause[2])) {
      output.push(line);
      continue;
    }
    const indent = ' '.repeat(clause[1].length + 2);
    output.push(`${clause[1]}(IF (${clause[2]})`);
    const yes = output.length + 1;
    output.push(`${indent}THEN step = step`);
    const no = output.length + 1;
    output.push(`${indent}ELSE step # step)`);
    guards.push({ operator, sourceLine: index + 1, guard: clause[2], yes, no });
  }
  writeFileSync(join(directory, 'Lease.tla'), output.join('\n'));
  writeFileSync(join(directory, 'coverage-map.json'), JSON.stringify({ guards, writes }));
}

function report(logPath) {
  const { guards, writes } = JSON.parse(readFileSync(join(directory, 'coverage-map.json'), 'utf8'));
  const log = readFileSync(logPath, 'utf8');
  const reportStart = log.lastIndexOf('The coverage statistics at');
  const report = reportStart < 0 ? log : log.slice(reportStart);
  const hits = new Map();
  for (const match of report.matchAll(/^\s*\|*line (\d+), [^\n]+? of module Lease: ([0-9]+)/gm)) {
    const line = Number(match[1]);
    hits.set(line, Math.max(hits.get(line) ?? 0, Number(match[2])));
  }
  console.log('action\tmaximum evaluations at any state-write source line');
  for (const [action, lines] of Object.entries(writes)) {
    console.log(`${action}\t${Math.max(0, ...lines.map(line => hits.get(line) ?? 0))}`);
  }
  console.log('\noperator\tsource line\ttrue evaluations\tfalse evaluations\tguard');
  for (const { operator, sourceLine, guard, yes, no } of guards) {
    console.log([operator, sourceLine, hits.get(yes) ?? 0, hits.get(no) ?? 0, guard].join('\t'));
  }
}

if (mode === 'prepare' && directory && argument) prepare(argument);
else if (mode === 'report' && directory && argument) report(argument);
else {
  console.error('Usage: coverage.mjs prepare DIRECTORY CONFIG | report DIRECTORY TLC_LOG');
  process.exitCode = 2;
}
