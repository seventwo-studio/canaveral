import { ServiceError } from "../../errors.ts";

export type TargetKind = "machine" | "lease";
export type TargetRef =
  | { kind: "machine"; machineId: string }
  | { kind: "lease"; leaseId: string; member: string };

const maxTargetLength = "lease:".length + 36 + 1 + 63;
const invalid = () => new ServiceError("Invalid capability target.", 400);

function canonicalUuid(value: unknown): string {
  if (typeof value !== "string" || value.length !== 36 || !/^[a-f0-9]{8}(?:-[a-f0-9]{4}){3}-[a-f0-9]{12}$/.test(value)) throw invalid();
  return value;
}

function memberName(value: unknown): string {
  if (typeof value !== "string" || !/^[a-z][a-z0-9-]{0,62}$/.test(value) || /[^a-z0-9-]/.test(value)) throw invalid();
  return value;
}

/** Accepts the raw path segment. A surviving percent escape is never valid. */
export function parseTarget(segment: unknown): TargetRef {
  if (typeof segment !== "string" || segment.length > 3 * maxTargetLength) throw invalid();
  let decoded: string;
  try { decoded = decodeURIComponent(segment); } catch { throw invalid(); }
  if (decoded.length > maxTargetLength || decoded.includes("%")) throw invalid();
  const [kind, id, member, ...extra] = decoded.split(":");
  if (kind === "machine" && member === undefined) return { kind, machineId: canonicalUuid(id) };
  if (kind === "lease" && extra.length === 0) return { kind, leaseId: canonicalUuid(id), member: memberName(member) };
  throw invalid();
}

export function formatTarget(target: TargetRef): string {
  switch (target.kind) {
    case "machine": return `machine:${canonicalUuid(target.machineId)}`;
    case "lease": return `lease:${canonicalUuid(target.leaseId)}:${memberName(target.member)}`;
    default: throw invalid();
  }
}
