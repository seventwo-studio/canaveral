import { ServiceError } from "../../errors.ts";
import { jsonBytes, transferSize } from "../transfers.ts";

export interface BoundedList<T> { entries: T[]; truncated: boolean }

export function compareNames(a: { name: string }, b: { name: string }): number {
  return Buffer.compare(Buffer.from(a.name), Buffer.from(b.name));
}

/** The byte budget covers the encoded list, including its envelope. */
export function boundedList<T>(items: Iterable<T>, cap: number, compare: (a: T, b: T) => number, maxBytes?: number): BoundedList<T> {
  transferSize(cap);
  const emptyBytes = Buffer.byteLength(JSON.stringify({ entries: [], truncated: true }));
  if (maxBytes !== undefined && transferSize(maxBytes) < emptyBytes) {
    throw new ServiceError("Listing byte budget cannot hold its envelope.", 400);
  }
  const sorted = Array.from(items).sort(compare);
  const entries: T[] = [];
  let bytes = emptyBytes;
  for (const item of sorted) {
    if (entries.length === cap) break;
    if (maxBytes !== undefined) {
      bytes += jsonBytes(item, Number.MAX_SAFE_INTEGER).length + (entries.length ? 1 : 0);
      if (bytes > maxBytes) break;
    }
    entries.push(item);
  }
  // An untruncated envelope spells "false", which occupies one more byte.
  if (entries.length === sorted.length) {
    if (maxBytes === undefined || bytes < maxBytes) return { entries, truncated: false };
    if (!entries.length) throw new ServiceError("Listing byte budget cannot hold its envelope.", 400);
    entries.pop();
  }
  return { entries, truncated: true };
}
