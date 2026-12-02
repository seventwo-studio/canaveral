/** Native snapshots: full verified transfer, preserved provider fields, no UI actions. */
import { createHash } from 'node:crypto';
import { readFileSync } from 'node:fs';
import { checked } from './index.ts';
import type { SessionChannel } from './index.ts';
import { MAX_SNAPSHOT_BYTES, SNAPSHOT_SCHEMA, validateSnapshot } from '../protocol/accessibility.ts';
import type { AccessibilitySnapshot } from '../protocol/accessibility.ts';
import { record, SessionError } from '../protocol/sdk-session.ts';

export { Inspections, inspectProvider, inspectionSupported, MAX_SNAPSHOT_BYTES, nativeInspector, SNAPSHOT_SCHEMA, snapshot, validateSnapshot } from '../protocol/accessibility.ts';
export type { AccessibilityNode, AccessibilitySnapshot, Bounds, InspectionBackend, InspectionProvider } from '../protocol/accessibility.ts';

/** Canonical artifact stays in canaveral/schemas; returns a fresh object. */
export function snapshotSchema(): Record<string, unknown> {
  // Both source and coordination/dist/src invocation layouts are supported.
  for (const relative of ['../../../canaveral/schemas/accessibility-snapshot.schema.json', '../../../../canaveral/schemas/accessibility-snapshot.schema.json']) {
    try { return JSON.parse(readFileSync(new URL(relative, import.meta.url), 'utf8')) as Record<string, unknown>; } catch {}
  }
  throw new SessionError('The canonical accessibility schema is unavailable.', 'capability_unsupported', undefined, false);
}

export async function receiveSnapshot(connection: SessionChannel, requestId: string, limit = MAX_SNAPSHOT_BYTES): Promise<AccessibilitySnapshot> {
  await connection.sendControl({ type: 'begin' });
  const meta = checked(await connection.receive(), requestId);
  if (!record(meta) || Object.keys(meta).sort().join(',') !== 'schema,size,type' || meta.type !== 'begin' || meta.schema !== SNAPSHOT_SCHEMA ||
      !Number.isInteger(meta.size) || Number(meta.size) < 1 || Number(meta.size) > limit) throw new SessionError('Accessibility metadata exceeds its envelope.', 'session_protocol_error', requestId);
  const size = Number(meta.size), chunks: Buffer[] = []; let received = 0; const hash = createHash('sha256');
  while (received < size) {
    const data = checked(await connection.receive(), requestId);
    if (!Buffer.isBuffer(data) || !data.length || data.length > Math.min(65536, size - received)) throw new SessionError('Accessibility snapshot is incomplete.', 'session_incomplete', requestId);
    chunks.push(data); received += data.length; hash.update(data);
  }
  const finish = checked(await connection.receive(), requestId);
  if (!record(finish) || Object.keys(finish).sort().join(',') !== 'bytes,sha256,type' || finish.type !== 'finish' || finish.bytes !== size || finish.sha256 !== hash.digest('hex')) throw new SessionError('Accessibility completion digest was not confirmed.', 'session_incomplete', requestId);
  let value: unknown;
  try { value = JSON.parse(new TextDecoder('utf-8', { fatal: true }).decode(Buffer.concat(chunks))); }
  catch { throw new SessionError('Accessibility snapshot is not valid UTF-8 JSON.', 'session_protocol_error', requestId); }
  return validateSnapshot(value);
}
