import { createHash } from "node:crypto";
import { addAbortListener } from "node:events";
import { constants, lstatSync, readFileSync } from "node:fs";
import type { BigIntStats } from "node:fs";
import { dirname, isAbsolute, join, resolve } from "node:path";
import { crc32, gzip, inflateRaw } from "node:zlib";
import { ServiceError } from "../errors.ts";
import { noLinks, present, privateDirectory, readRecord, saveRecord, saveRecordBytes, syncDirectory } from "../runtime-process.ts";
import {
  COLD_MANIFEST_BYTES, COLD_STORAGE_VERSION, coldStorageErrors,
  parseColdArchiveManifest, parseColdArchivePin, validateColdRestoreManifestBinding,
} from "../protocol/cold-storage.ts";
import type { ColdArchiveManifest, ColdArchiveObject, ColdArchivePin, ColdStore, ColdWorkBinding } from "../protocol/cold-storage.ts";

export type ColdArchiveBinding = Pick<ColdWorkBinding, "hostId" | "machineId" | "archiveId" | "storeId">;
export interface ColdFileIdentity {
  device: string;
  inode: string;
  bytes: string;
  mode: number;
  mtimeNs: string;
  ctimeNs: string;
}

export function fileIdentity(stat: BigIntStats): ColdFileIdentity {
  return {
    device: String(stat.dev), inode: String(stat.ino), bytes: String(stat.size), mode: Number(stat.mode & 0o777n),
    mtimeNs: String(stat.mtimeNs), ctimeNs: String(stat.ctimeNs),
  };
}

type ErrorKind = Exclude<keyof typeof coldStorageErrors, "invalidItem" | "staleReport">;
export function failure(kind: ErrorKind, message: string): ServiceError {
  const descriptor = coldStorageErrors[kind];
  return new ServiceError(message, descriptor.status, descriptor);
}

export function checkedBinding(binding: ColdArchiveBinding): ColdArchiveBinding {
  const { hostId, machineId, archiveId, storeId } = binding;
  for (const id of [hostId, machineId, archiveId, storeId]) {
    if (typeof id !== "string" || /^[a-f0-9]{8}(?:-[a-f0-9]{4}){3}-[a-f0-9]{12}$/.exec(id)?.[0] !== id) {
      throw failure("assignment", "Invalid cold archive binding.");
    }
  }
  return { hostId, machineId, archiveId, storeId };
}

export function archivePrefix(binding: ColdArchiveBinding): string {
  const { hostId, machineId, archiveId } = checkedBinding(binding);
  return `canaveral-cold/v1/hosts/${hostId}/machines/${machineId}/archives/${archiveId}/`;
}

export async function inStore<T>(store: ColdStore, binding: ColdArchiveBinding, signal: AbortSignal | undefined,
  operation: () => Promise<T>): Promise<T> {
  signal?.throwIfAborted();
  if (store.storeId !== binding.storeId) throw failure("unavailable", "Cold store identity differs from the archive binding.");
  try {
    if (!signal) return await operation();
    const pending = operation();
    const aborted = Promise.withResolvers<never>();
    using listener = addAbortListener(signal, () => aborted.reject(signal.reason));
    // The race observes late failures even after cancellation has released the journal.
    const result = await Promise.race([pending, aborted.promise]);
    signal?.throwIfAborted();
    return result;
  } catch (error) {
    signal?.throwIfAborted();
    if (error instanceof ServiceError && Object.values(coldStorageErrors).some(item => item.code === error.code)) throw error;
    if (["ENOSPC", "EDQUOT"].includes((error as NodeJS.ErrnoException)?.code ?? "")) {
      throw failure("full", "Cold store has insufficient space.");
    }
    throw failure("unavailable", "Cold store operation could not be confirmed.");
  }
}

export function digest(bytes: Uint8Array): string {
  return createHash("sha256").update(bytes).digest("hex");
}

export async function getBytes(store: ColdStore, binding: ColdArchiveBinding, key: string, maximum: number,
  signal?: AbortSignal): Promise<Buffer | null> {
  return inStore(store, binding, signal, async () => {
    const result = await store.get(key, undefined, signal);
    if (!result) return null;
    const validLength = Number.isSafeInteger(result.bytes) && result.bytes > 0 && result.bytes <= maximum;
    const bytes = Buffer.allocUnsafe(validLength ? result.bytes : 0);
    let offset = 0;
    for await (const part of result.body) {
      signal?.throwIfAborted();
      if (!validLength || part.byteLength > bytes.length - offset) {
        throw failure("integrity", "Cold object body exceeds its declared length or format limit.");
      }
      bytes.set(part, offset);
      offset += part.byteLength;
    }
    if (!validLength || offset !== bytes.length) throw failure("integrity", "Invalid or incomplete cold object body.");
    return bytes;
  });
}

export async function putBytes(store: ColdStore, binding: ColdArchiveBinding, key: string, bytes: Buffer,
  sha256: string, signal?: AbortSignal): Promise<void> {
  await inStore(store, binding, signal, () => store.put(key, {
    bytes: bytes.length, sha256, body: (async function* () { signal?.throwIfAborted(); yield bytes; })(),
  }, signal));
}

export async function deleteKey(store: ColdStore, binding: ColdArchiveBinding, key: string, signal?: AbortSignal): Promise<void> {
  const head = await inStore(store, binding, signal, () => store.head(key, signal));
  if (head === null) return;
  await inStore(store, binding, signal, () => store.delete(key, signal));
  if (await inStore(store, binding, signal, () => store.head(key, signal)) !== null) {
    throw failure("uncertain", "Cold object remained present after deletion.");
  }
}

export async function encodeChunk(bytes: Buffer): Promise<Buffer> {
  return new Promise((resolve, reject) => {
    gzip(bytes, { level: 1 }, (error, result) => error ? reject(error) : resolve(result));
  });
}

/** Inflate raw deflate to measure exactly how much of the member zlib consumed. */
async function decodeChunk(bytes: Buffer, length: number): Promise<Buffer> {
  const end = bytes.length - 8;
  const flags = bytes[3] ?? 0;
  if (end < 10 || bytes[0] !== 0x1f || bytes[1] !== 0x8b || bytes[2] !== 8 || flags & 0xe0) {
    throw failure("integrity", "Invalid cold gzip header.");
  }
  let start = 10;
  if (flags & 4) {
    if (start + 2 > end) throw failure("integrity", "Incomplete cold gzip extra field.");
    start += 2 + bytes.readUInt16LE(start);
  }
  for (const flag of [8, 16]) {
    if (!(flags & flag)) continue;
    const nul = bytes.indexOf(0, start);
    if (nul === -1 || nul >= end) throw failure("integrity", "Incomplete cold gzip string field.");
    start = nul + 1;
  }
  if (flags & 2) {
    if (start + 2 > end || (crc32(bytes.subarray(0, start)) & 0xffff) !== bytes.readUInt16LE(start)) {
      throw failure("integrity", "Invalid cold gzip header checksum.");
    }
    start += 2;
  }
  if (start >= end) throw failure("integrity", "Incomplete cold gzip member.");
  const { buffer, engine } = await new Promise<{ buffer: Buffer; engine: { bytesWritten: number } }>((resolve, reject) => {
    inflateRaw(bytes.subarray(start, end), { info: true, maxOutputLength: length }, (error, result) => {
      if (error) reject(failure("integrity", "Invalid or oversized cold gzip member."));
      else resolve(result as unknown as { buffer: Buffer; engine: { bytesWritten: number } });
    });
  });
  if (buffer.length !== length || engine.bytesWritten !== end - start || bytes.readUInt32LE(end + 4) !== length ||
      bytes.readUInt32LE(end) !== crc32(buffer)) {
    throw failure("integrity", "Cold gzip member length, boundary or checksum differs.");
  }
  return buffer;
}

export async function verifyChunk(bytes: Buffer | null, entry: ColdArchiveObject, signal?: AbortSignal): Promise<Buffer> {
  signal?.throwIfAborted();
  if (bytes === null || bytes.length !== entry.storedBytes || digest(bytes) !== entry.sha256) {
    throw failure("integrity", "Cold archive object is missing or its stored digest differs.");
  }
  const logical = await decodeChunk(bytes, entry.logicalBytes);
  signal?.throwIfAborted();
  if (digest(logical) !== entry.logicalSha256) throw failure("integrity", "Cold archive chunk digest differs.");
  return logical;
}

/** Track member names in the original text so escaped aliases count too. */
function rejectDuplicateMembers(json: string): void {
  const stack: (Set<string> | null)[] = [];
  for (let i = 0; i < json.length; i++) {
    switch (json[i]) {
      case "{": stack.push(new Set()); break;
      case "[": stack.push(null); break;
      case "}": case "]": stack.pop(); break;
      case '"': {
        const start = i;
        let escaped = false;
        while (++i < json.length && json[i] !== '"') {
          if (json[i] === "\\") {
            escaped = true;
            i++;
          }
        }
        if (i >= json.length) throw failure("integrity", "Unterminated cold archive JSON string.");
        const names = stack.at(-1);
        if (!names) break;
        let next = i + 1;
        while (json[next] === " " || json[next] === "\n" || json[next] === "\r" || json[next] === "\t") next++;
        if (json[next] !== ":") break;
        const name = escaped ? JSON.parse(json.slice(start, i + 1)) as string : json.slice(start + 1, i);
        if (names.has(name)) throw failure("integrity", "Duplicate member in cold archive manifest.");
        names.add(name);
      }
    }
    if (stack.length > 5) throw failure("integrity", "Cold archive JSON exceeds the format depth.");
  }
}

export function checkedManifest(value: unknown): ColdArchiveManifest {
  try {
    return parseColdArchiveManifest(value);
  } catch (error) {
    if (error instanceof ServiceError && error.code === coldStorageErrors.version.code) throw error;
    throw failure("integrity", "Invalid cold archive manifest.");
  }
}

export function manifestPin(manifest: ColdArchiveManifest, bytes: Buffer): ColdArchivePin {
  let logicalBytes = 0;
  let archiveBytes = bytes.length;
  for (const file of manifest.files) {
    logicalBytes += file.logicalBytes;
    for (const entry of file.objects) archiveBytes += entry.storedBytes;
  }
  return { formatVersion: COLD_STORAGE_VERSION, manifestSha256: digest(bytes), manifestBytes: bytes.length, logicalBytes, archiveBytes };
}

/** Verify the pinned manifest before creating staging roots or checking provider-specific file layouts. */
export async function readColdArchiveManifest(store: ColdStore, binding: ColdArchiveBinding, pin: ColdArchivePin,
  signal?: AbortSignal): Promise<ColdArchiveManifest> {
  try {
    parseColdArchivePin(pin, true);
  } catch (error) {
    if (error instanceof ServiceError && error.code === coldStorageErrors.version.code) throw error;
    throw failure("integrity", "Invalid cold archive pin.");
  }
  const bytes = await getBytes(store, binding, archivePrefix(binding) + "manifest.json", pin.manifestBytes, signal);
  if (!bytes || bytes.length !== pin.manifestBytes || digest(bytes) !== pin.manifestSha256) {
    throw failure("integrity", "Cold archive manifest is missing or differs from its pin.");
  }
  let value: unknown;
  try {
    // Preserve a BOM so JSON.parse rejects it.
    const json = new TextDecoder("utf-8", { fatal: true, ignoreBOM: true }).decode(bytes);
    rejectDuplicateMembers(json);
    value = JSON.parse(json);
  } catch {
    throw failure("integrity", "Invalid cold archive JSON.");
  }
  const manifest = checkedManifest(value);
  const actual = manifestPin(manifest, bytes);
  validateColdRestoreManifestBinding(manifest, binding, pin, actual.manifestBytes, actual.manifestSha256);
  if (actual.logicalBytes !== pin.logicalBytes || actual.archiveBytes !== pin.archiveBytes) {
    throw failure("integrity", "Cold archive totals differ from the pin.");
  }
  return manifest;
}

export async function readChunk(store: ColdStore, binding: ColdArchiveBinding, prefix: string, entry: ColdArchiveObject,
  signal?: AbortSignal): Promise<Buffer> {
  const bytes = await getBytes(store, binding, prefix + "objects/" + entry.objectId, entry.storedBytes, signal);
  return verifyChunk(bytes, entry, signal);
}

/** The host serializes archive operations and retains their private journal directory. */
export class ArchiveJournal {
  constructor(readonly directory: string, private readonly signal?: AbortSignal) {
    signal?.throwIfAborted();
    if (!isAbsolute(directory) || resolve(directory) !== directory || dirname(directory) === directory) {
      throw failure("uncertain", "Invalid cold archive journal directory.");
    }
    // Require a pre-existing parent so flush covers creation of the journal root.
    if (!present(dirname(directory))) throw failure("uncertain", "Cold archive journal parent is missing.");
    privateDirectory(directory);
    syncDirectory(dirname(directory));
  }

  read<T>(name: string, maximum?: number): T | undefined {
    this.signal?.throwIfAborted();
    const path = join(this.directory, name);
    return present(path) ? readRecord(path, maximum) as T : undefined;
  }

  write(name: string, value: unknown): void {
    this.signal?.throwIfAborted();
    saveRecord(join(this.directory, name), value);
  }

  readManifest(): Buffer | undefined {
    this.signal?.throwIfAborted();
    const path = join(this.directory, "manifest.json");
    if (!present(path)) return undefined;
    noLinks(path);
    const stat = lstatSync(path);
    if (!stat.isFile() || stat.nlink !== 1 || stat.size > COLD_MANIFEST_BYTES) throw failure("uncertain", "Invalid journaled cold manifest.");
    return readFileSync(path, { flag: constants.O_RDONLY | constants.O_NOFOLLOW | constants.O_NONBLOCK });
  }

  writeManifest(bytes: Buffer): void {
    this.signal?.throwIfAborted();
    saveRecordBytes(join(this.directory, "manifest.json"), bytes);
  }
}

const activeJournals = new Set<string>();

export async function journalOperation<T>(directory: string, signal: AbortSignal | undefined, restore: boolean,
  work: () => Promise<T>): Promise<T> {
  signal?.throwIfAborted();
  const key = resolve(directory);
  if (activeJournals.has(key)) throw failure("uncertain", "Cold archive journal already has active work.");
  activeJournals.add(key);
  try {
    return await work();
  } catch (error) {
    signal?.throwIfAborted();
    if (error instanceof ServiceError && (error.code === "capability_unsupported" ||
        Object.values(coldStorageErrors).some(item => item.code === error.code))) throw error;
    if (restore && ["ENOSPC", "EDQUOT"].includes((error as NodeJS.ErrnoException)?.code ?? "")) {
      throw failure("capacity", "Working filesystem has insufficient restore headroom.");
    }
    throw failure("uncertain", "Cold operation could not establish local state.");
  } finally {
    activeJournals.delete(key);
  }
}
