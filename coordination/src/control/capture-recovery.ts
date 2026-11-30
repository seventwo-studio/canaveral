import { randomUUID } from 'node:crypto';
import type { DatabaseSync } from 'node:sqlite';
import { identifier } from '../consumers.ts';
import { captureJournalRefusal, ServiceError } from '../errors.ts';
import type { Principal } from './contracts.ts';

type Issue = { id: string; reason: string };
type RecoveryRow = { id: string; issues: string; marked_at: number; cleared_at: number | null; cleared_by: string | null };
const iso = (seconds: number) => new Date(seconds * 1000).toISOString();

const tableExists = (db: DatabaseSync, name: string) => !!db.prepare("SELECT 1 FROM sqlite_master WHERE type='table' AND name=?").get(name);

export function initializeCaptureRecovery(db: DatabaseSync, now: number): void {
  const upgrading = !tableExists(db, 'host_capture_recovery') && tableExists(db, 'host_health');
  db.exec(`CREATE TABLE IF NOT EXISTS host_capture_recovery (
    id TEXT PRIMARY KEY, host TEXT NOT NULL, issues TEXT NOT NULL, marked_at REAL NOT NULL,
    cleared_at REAL, cleared_by TEXT, closed_at REAL, close_reason TEXT);
    CREATE TABLE IF NOT EXISTS host_capture_reporters (host TEXT PRIMARY KEY);
    CREATE UNIQUE INDEX IF NOT EXISTS host_capture_recovery_open ON host_capture_recovery(host) WHERE closed_at IS NULL;`);
  if (upgrading) {
    // Preserve a refusal the previous controller had already received.
    const reported = db.prepare("SELECT host FROM host_health WHERE json_valid(report) AND json_extract(report,'$.capabilities.captureJournalsReady')=0").all();
    const insert = db.prepare('INSERT INTO host_capture_recovery (id,host,issues,marked_at) VALUES (?,?,?,?)');
    for (const { host } of reported) insert.run(randomUUID(), host!, JSON.stringify([
      { id: host, reason: 'Runner reported uncertain capture journals before the controller upgrade.' },
    ]), now);
  }
}

function openRecovery(db: DatabaseSync, host: string): RecoveryRow | undefined {
  return db.prepare('SELECT * FROM host_capture_recovery WHERE host=? AND closed_at IS NULL').get(host) as RecoveryRow | undefined;
}

export function captureRecoveryStatus(db: DatabaseSync, host: string) {
  const row = tableExists(db, 'host_capture_recovery') ? openRecovery(db, host) : undefined;
  if (!row) return null;
  return { id: row.id, state: row.cleared_at === null ? 'needs_recovery' : 'awaiting_report',
    issues: JSON.parse(row.issues) as Issue[], markedAt: iso(row.marked_at),
    ...(row.cleared_at === null ? {} : { clearedAt: iso(row.cleared_at), clearedBy: row.cleared_by! }) };
}

// An empty capture-recovery table is installed before any capture-specific SQL is used.
export const captureRecoveryBlockedSql = (host: string) =>
  `EXISTS (SELECT 1 FROM host_capture_recovery cr WHERE cr.host=${host} AND cr.closed_at IS NULL)`;

export function captureRecoveryBlocked(db: DatabaseSync, host: string): boolean {
  return !!db.prepare('SELECT 1 FROM host_capture_recovery WHERE host=? AND closed_at IS NULL').get(host);
}

export function requireCaptureAllowed(db: DatabaseSync, host: string): void {
  if (captureRecoveryBlocked(db, host)) throw captureJournalRefusal();
}

export function clearCaptureRecovery(db: DatabaseSync, host: string, recoveryId: string, principal: Principal, now: number) {
  const current = openRecovery(db, host);
  if (current?.id !== recoveryId) {
    // A retry of a completed clearance must never clear a newer mark.
    if (!db.prepare('SELECT 1 FROM host_capture_recovery WHERE id=? AND host=? AND cleared_at IS NOT NULL').get(recoveryId, host)) {
      throw new ServiceError('Capture recovery status changed. Inspect the host before clearing recovery.', 409);
    }
    return captureRecoveryStatus(db, host);
  }
  if (current.cleared_at === null) {
    db.prepare('UPDATE host_capture_recovery SET cleared_at=?,cleared_by=? WHERE id=?')
      .run(now, principal.user?.id ?? 'operator', current.id);
  }
  return captureRecoveryStatus(db, host);
}

function canonicalUuid(value: unknown): value is string {
  try { return identifier(value) === value; } catch { return false; }
}

/** Only a host's authenticated report can supply evidence for that host. Compare
 * the report with attached assignments, including ones whose journals are optional. */
export function observeCaptureRecovery(db: DatabaseSync, host: string, body: Record<string, unknown>,
  expected: { id: string; generation: string; machine: string; kind: string; state: string; journal_required: number;
    journal_state: string | null; finish_prepared: number; journal_host_cleaned: number }[], now: number) {
  const current = openRecovery(db, host);
  const report = body.captureJournals as Record<string, unknown> | undefined;
  const legacyRefusal = (body.health as { capabilities?: { captureJournalsReady?: boolean } } | undefined)?.capabilities?.captureJournalsReady === false;
  // Older runners have no inventory contract. They cannot verify an operator clear.
  if (report === undefined && !legacyRefusal && !current &&
      !db.prepare('SELECT 1 FROM host_capture_reporters WHERE host=?').get(host)) return {};
  const issues: Issue[] = [];
  const found = new Map<string, Record<string, unknown>>();
  if (legacyRefusal && (!Array.isArray(report?.issues) || report.issues.length === 0)) issues.push({ id: host, reason: 'Runner reported uncertain capture journals.' });
  if (report?.version !== 1 || !Array.isArray(report.entries) || !Array.isArray(report.issues) ||
      report.entries.length > 32768 || report.issues.length > 64) {
    issues.push({ id: host, reason: 'Missing or invalid capture journal report.' });
  } else {
    db.prepare('INSERT OR IGNORE INTO host_capture_reporters VALUES (?)').run(host);
    for (const issue of report.issues) {
      if (typeof issue?.id === 'string' && issue.id.length <= 300 && typeof issue.reason === 'string' && issue.reason.length <= 600) {
        issues.push({ id: issue.id, reason: issue.reason });
      } else issues.push({ id: host, reason: 'Invalid capture journal issue.' });
    }
    for (const entry of report.entries) {
      if (!canonicalUuid(entry?.id) || !canonicalUuid(entry.generation) || !canonicalUuid(entry.machineId) ||
          !['live', 'record'].includes(entry.kind) || !['attaching', 'started', 'finished', 'unknown'].includes(entry.state) ||
          typeof entry.restored !== 'boolean' || typeof entry.hostCleaned !== 'boolean') {
        issues.push({ id: typeof entry?.id === 'string' ? entry.id.slice(0, 300) : host, reason: 'Invalid capture journal entry.' });
        continue;
      }
      if (found.has(entry.id)) {
        issues.push({ id: entry.id, reason: 'Duplicate capture journal entry.' });
        continue;
      }
      found.set(entry.id, entry);
    }
  }
  const observations: { id: string; state: string; hostCleaned: number }[] = [];
  for (const capture of expected) {
    const { id } = capture, entry = found.get(id);
    if (!entry) {
      if (capture.journal_required) issues.push({ id, reason: 'A held capture is missing its journal.' });
      continue;
    }
    let reason: string | undefined;
    if (entry.generation !== capture.generation || entry.machineId !== capture.machine || entry.kind !== capture.kind) {
      reason = 'Capture journal disagrees with the controller assignment.';
    } else if (entry.restored && entry.state === 'attaching') {
      // Admission reconciles this device's interrupted attachment from its own history.
      // Do not let the restored file replace the controller's stronger dispatch evidence.
      continue;
    } else if (
      (entry.restored && entry.state === 'started') ||
      (entry.state === 'attaching' && capture.journal_state !== null && capture.journal_state !== 'attaching') ||
      ((capture.state === 'finished' || capture.finish_prepared === 1 || capture.journal_state === 'finished') && entry.state !== 'finished') ||
      (capture.state !== 'finished' && capture.journal_state === 'unknown' && entry.state !== 'unknown') ||
      (capture.journal_host_cleaned === 1 && entry.hostCleaned !== true)
    ) {
      reason = 'Capture journal regressed or was restored without stop proof.';
    } else {
      // An attributable journal can accurately record an unproven native stop.
      // That reservation stays held under the ordinary device cleanup rules.
      observations.push({ id, state: String(entry.state), hostCleaned: Number(entry.hostCleaned) });
    }
    if (reason) issues.push({ id, reason });
  }
  if (!issues.length && observations.length) {
    const update = db.prepare(`UPDATE mobile_video_sessions SET journal_state=?,journal_host_cleaned=? WHERE id=?
      AND (journal_state IS NOT ? OR journal_host_cleaned<>?)`);
    for (const { id, state, hostCleaned } of observations) update.run(state, hostCleaned, id, state, hostCleaned);
  }

  // An in-flight report sent before the operator action cannot verify recovery.
  const challenge = current && current.cleared_at !== null ? current.id : undefined;
  if (issues.length) {
    if (challenge) db.prepare('UPDATE host_capture_recovery SET closed_at=?,close_reason=? WHERE id=?').run(now, 'reported_uncertain', challenge);
    if (!current || challenge) {
      db.prepare('INSERT INTO host_capture_recovery (id,host,issues,marked_at) VALUES (?,?,?,?)')
        .run(randomUUID(), host, JSON.stringify(issues.slice(0, 64)), now);
    } else {
      const combined = [...new Map([...JSON.parse(current.issues) as Issue[], ...issues]
        .map(issue => [JSON.stringify(issue), issue])).values()].slice(0, 64);
      db.prepare('UPDATE host_capture_recovery SET issues=? WHERE id=? AND issues IS NOT ?')
        .run(JSON.stringify(combined), current.id, JSON.stringify(combined));
    }
  } else if (challenge && report?.challenge === challenge) {
    db.prepare('UPDATE host_capture_recovery SET closed_at=?,close_reason=? WHERE id=?').run(now, 'reported_clean', challenge);
  }
  const open = openRecovery(db, host);
  return { captureRecovery: { blocked: !!open, ...(open && open.cleared_at !== null ? { challenge: open.id } : {}) } };
}
