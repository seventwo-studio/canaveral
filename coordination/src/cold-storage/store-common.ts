import { createHash } from "node:crypto";
import { constants } from "node:fs";
import { open } from "node:fs/promises";
import { ServiceError } from "../errors.ts";
import { COLD_MANIFEST_BYTES, coldStorageErrors, parseColdStoreKey } from "../protocol/cold-storage.ts";
import type { ColdObjectPut, ColdObjectRange } from "../protocol/cold-storage.ts";

export const markerKey = ".canaveral-cold-store.json";
export const pageSize = 100;
export const uuidPattern = /^[a-f0-9]{8}(?:-[a-f0-9]{4}){3}-[a-f0-9]{12}$/;
export const tempPrefix = ".canaveral-cold-tmp-";

export function storeError(kind: "unavailable" | "uncertain" | "integrity" | "full", message: string): ServiceError {
  const descriptor = coldStorageErrors[kind];
  return new ServiceError(message, descriptor.status, descriptor);
}

export function codeIs(error: unknown, ...codes: string[]): boolean {
  return typeof error === "object" && error !== null && "code" in error &&
    typeof error.code === "string" && codes.includes(error.code);
}

export function mapStoreError(error: unknown, fallback: "unavailable" | "uncertain" = "unavailable"): ServiceError {
  if (error instanceof ServiceError && Object.values(coldStorageErrors).some(item => item.code === error.code)) return error;
  if (codeIs(error, "ENOSPC", "EDQUOT")) return storeError("full", "Cold storage is full.");
  return storeError(fallback, fallback === "uncertain" ? "The cold storage mutation needs reconciliation." : "Cold storage is unavailable.");
}

export function validKey(key: string): boolean {
  try {
    return parseColdStoreKey(key) !== markerKey && !key.split("/").some(part => part.startsWith(tempPrefix));
  } catch { return false; }
}

export function checkKey(key: string): void {
  if (!validKey(key)) throw storeError("integrity", "Invalid cold storage key.");
}

export function checkPrefix(prefix: string): void {
  if (prefix !== "") checkKey(prefix.endsWith("/") ? prefix.slice(0, -1) : prefix);
}

export function checkPut(value: ColdObjectPut): void {
  if (!Number.isSafeInteger(value.bytes) || value.bytes < 0 || value.bytes > COLD_MANIFEST_BYTES ||
      !/^[0-9a-f]{64}$/.test(value.sha256)) {
    throw storeError("integrity", "Invalid cold storage object size or digest.");
  }
}

export function rangeEnd(range: ColdObjectRange): number {
  const end = range.offset + range.length - 1;
  if (!Number.isSafeInteger(range.offset) || !Number.isSafeInteger(range.length) ||
      range.offset < 0 || range.length < 1 || !Number.isSafeInteger(end)) {
    throw storeError("integrity", "Invalid cold storage byte range.");
  }
  return end;
}

export async function* abortable<T>(source: AsyncIterable<T>, signal?: AbortSignal): AsyncGenerator<T> {
  const iterator = source[Symbol.asyncIterator]();
  let finished = false;
  try {
    for (;;) {
      signal?.throwIfAborted();
      const next = iterator.next();
      let result: IteratorResult<T>;
      if (signal) {
        result = await new Promise<IteratorResult<T>>((resolve, reject) => {
          const abort = () => {
            signal.removeEventListener("abort", abort);
            reject(signal.reason);
          };
          signal.addEventListener("abort", abort, { once: true });
          if (signal.aborted) abort();
          void next.then(resolve, reject).finally(() => signal.removeEventListener("abort", abort));
        });
      } else {
        result = await next;
      }
      if (result.done) {
        finished = true;
        return;
      }
      yield result.value;
    }
  } finally {
    if (!finished) void Promise.resolve().then(() => iterator.return?.()).catch(() => {});
  }
}

export async function* verifiedBody(value: ColdObjectPut, signal?: AbortSignal): AsyncGenerator<Uint8Array> {
  let bytes = 0;
  const hash = createHash("sha256");
  for await (const chunk of abortable(value.body, signal)) {
    if (!(chunk instanceof Uint8Array) || (bytes += chunk.byteLength) > value.bytes) {
      throw storeError("integrity", "Cold storage upload size mismatch.");
    }
    hash.update(chunk);
    yield chunk;
  }
  if (bytes !== value.bytes || hash.digest("hex") !== value.sha256) {
    throw storeError("integrity", "Cold storage upload size or digest mismatch.");
  }
}

export async function digest(body: AsyncIterable<Uint8Array>): Promise<string> {
  const hash = createHash("sha256");
  for await (const chunk of body) hash.update(chunk);
  return hash.digest("hex");
}

export async function readSmallFile(path: string, limit: number, policy?: "private" | "ca"): Promise<Buffer> {
  const file = await open(path, constants.O_RDONLY | constants.O_NOFOLLOW | constants.O_NONBLOCK);
  try {
    const stat = await file.stat();
    const uid = process.getuid?.();
    if (!stat.isFile() || (policy !== "ca" && stat.nlink !== 1) ||
        (policy === "private" && (stat.uid !== uid || (stat.mode & 0o7777) !== 0o600)) ||
        (policy === "ca" && ((stat.uid !== uid && stat.uid !== 0) || (stat.mode & 0o022) !== 0))) {
      throw storeError("unavailable", "Cold storage metadata file has unsafe attributes.");
    }
    const buffer = Buffer.alloc(limit + 1);
    let count = 0;
    while (count < buffer.length) {
      const { bytesRead } = await file.read(buffer, count, buffer.length - count);
      if (bytesRead === 0) break;
      count += bytesRead;
    }
    if (count > limit) throw storeError("unavailable", "Cold storage metadata file exceeds its limit.");
    return buffer.subarray(0, count);
  } finally {
    await file.close();
  }
}

export function verifyMarker(body: Buffer, storeId: string): void {
  let marker;
  try { marker = JSON.parse(new TextDecoder("utf-8", { fatal: true }).decode(body)); }
  catch { throw storeError("unavailable", "Invalid cold storage identity marker."); }
  if (marker?.version !== 1 || marker.storeId !== storeId) {
    throw storeError("unavailable", "Cold storage identity mismatch.");
  }
}

export async function syncColdDirectory(path: string): Promise<void> {
  const handle = await open(path, constants.O_RDONLY | constants.O_DIRECTORY | constants.O_NOFOLLOW);
  try { await handle.sync(); } finally { await handle.close(); }
}
