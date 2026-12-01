import { createHash } from "node:crypto";
import { constants } from "node:fs";
import type { BigIntStats } from "node:fs";
import { lstat, open } from "node:fs/promises";
import type { FileHandle } from "node:fs/promises";
import { dirname, isAbsolute, relative, resolve, sep } from "node:path";
import { ServiceError } from "../errors.ts";
import { noLinks } from "../runtime-process.ts";
import {
  COLD_CHUNK_BYTES, COLD_DATA_EXTENT_BYTES, COLD_ENCODED_CHUNK_BYTES, COLD_LOGICAL_BYTES, COLD_MANIFEST_BYTES,
  COLD_MAX_FILES, COLD_MAX_OBJECTS, COLD_STORAGE_VERSION, coldStorageErrors, parseColdArchiveObject, parseColdArchivePin,
} from "../protocol/cold-storage.ts";
import type { ColdArchiveFile, ColdArchiveManifest, ColdArchiveObject, ColdArchivePin, ColdMachineIdentity } from "../protocol/cold-storage.ts";
import {
  ArchiveJournal, archivePrefix, checkedBinding, checkedManifest, deleteKey, digest, encodeChunk, failure,
  fileIdentity, getBytes, inStore, journalOperation, manifestPin, putBytes, verifyChunk,
} from "./archive-io.ts";
import type { ColdArchiveBinding, ColdFileIdentity } from "./archive-io.ts";
import { verifyColdArchive } from "./archive-reader.ts";
import type { OpenedColdStore } from "./store.ts";

export interface ColdSourceFile {
  path: string;
  sourcePath: string;
  /** Optional expectation checked against the pinned descriptor. */
  mode?: number;
}

export interface ColdPinnedSource extends ColdSourceFile { mode: number; identity: ColdFileIdentity }
interface OpenSource extends ColdPinnedSource { handle: FileHandle }

export interface ColdUploadOptions {
  store: OpenedColdStore;
  binding: ColdArchiveBinding;
  machine: ColdMachineIdentity;
  sources: readonly ColdSourceFile[];
  /** A private per-archive directory outside every source tree. */
  journalDirectory: string;
  producerVersion: string;
  /** Used when creating the journal. Resuming uses the original time. */
  createdAt?: string;
  chunkBytes?: number;
  signal?: AbortSignal;
}

export interface ColdUploadResult {
  archive: ColdArchivePin;
  readBackVerified: true;
  sources: ColdPinnedSource[];
}

interface UploadIntent {
  binding: ColdArchiveBinding;
  manifest: Omit<ColdArchiveManifest, "files">;
  sources: ColdPinnedSource[];
  chunkBytes: number;
}

const INTENT_BYTES = 64 * 1024 ** 2;
const EMPTY_DIGEST = digest(Buffer.alloc(0));

function unsupported(message: string): never {
  throw new ServiceError(message, 409, { code: "capability_unsupported", retryable: false });
}

function sameIdentity(left: ColdFileIdentity, right: ColdFileIdentity): boolean {
  return left.device === right.device && left.inode === right.inode && left.bytes === right.bytes && left.mode === right.mode &&
    left.mtimeNs === right.mtimeNs && left.ctimeNs === right.ctimeNs;
}

function safeSource(stat: BigIntStats): boolean {
  const uid = process.getuid?.();
  return stat.isFile() && stat.nlink === 1n && !(stat.mode & 0o022n) && (uid === undefined || stat.uid === BigInt(uid));
}

function sourceFailure(error: unknown): ServiceError {
  if (error instanceof ServiceError && [coldStorageErrors.sourceLayout.code, coldStorageErrors.unavailable.code].some(
    code => code === error.code,
  )) return error;
  if (["EMFILE", "ENFILE", "EAGAIN", "EINTR"].includes((error as NodeJS.ErrnoException)?.code ?? "")) {
    return failure("unavailable", "Cold archive source could not be inspected temporarily.");
  }
  return failure("sourceLayout", "Cold archive source changed or could not be opened safely.");
}

async function verifySource(source: ColdPinnedSource, handle?: FileHandle): Promise<void> {
  try {
    noLinks(source.sourcePath);
    const path = await lstat(source.sourcePath, { bigint: true });
    const descriptor = handle ? await handle.stat({ bigint: true }) : path;
    if (safeSource(path) && safeSource(descriptor) && sameIdentity(fileIdentity(path), source.identity) &&
        sameIdentity(fileIdentity(descriptor), source.identity)) return;
  } catch (error) {
    throw sourceFailure(error);
  }
  throw failure("sourceLayout", "Cold archive source changed after it was pinned.");
}

/** Call under the original source fences just before quarantine. */
export async function verifyColdSources(sources: readonly ColdPinnedSource[], signal?: AbortSignal): Promise<void> {
  for (const source of sources) {
    signal?.throwIfAborted();
    await verifySource(source);
  }
  signal?.throwIfAborted();
}

async function openSource(source: ColdSourceFile): Promise<OpenSource> {
  let handle: FileHandle | undefined;
  try {
    noLinks(source.sourcePath);
    const before = await lstat(source.sourcePath, { bigint: true });
    if (!safeSource(before)) throw failure("sourceLayout", "Cold archive source type, ownership or permissions are unsupported.");
    handle = await open(source.sourcePath, constants.O_RDONLY | constants.O_NOFOLLOW | constants.O_NONBLOCK);
    const stat = await handle.stat({ bigint: true });
    const identity = fileIdentity(stat);
    if (!safeSource(stat) || !sameIdentity(fileIdentity(before), identity)) {
      throw failure("sourceLayout", "Cold archive source changed while it was being opened.");
    }
    if (source.mode !== undefined && source.mode !== identity.mode) {
      throw failure("sourceLayout", "Cold archive source permissions differ from the expected mode.");
    }
    const pinned = { path: source.path, sourcePath: source.sourcePath, mode: identity.mode, identity, handle };
    await verifySource(pinned, handle);
    return pinned;
  } catch (error) {
    await handle?.close();
    throw sourceFailure(error);
  }
}

function fileShapes(sources: readonly ColdPinnedSource[]): ColdArchiveFile[] {
  return sources.map(({ path, mode }) => ({ path, mode, logicalBytes: 0, sha256: EMPTY_DIGEST, objects: [] }));
}

function pinSources(sources: OpenSource[]): ColdPinnedSource[] {
  return sources.map(({ handle: _handle, ...source }) => source);
}

function contains(parent: string, child: string): boolean {
  const from = relative(parent, child);
  return from === "" || (from !== ".." && !from.startsWith(".." + sep) && !isAbsolute(from));
}

async function readSource(source: OpenSource, buffer: Buffer, offset: number, signal?: AbortSignal): Promise<void> {
  let end = 0;
  while (end < buffer.length) {
    signal?.throwIfAborted();
    const { bytesRead } = await source.handle.read(buffer, end, buffer.length - end, offset + end);
    if (!bytesRead) throw failure("sourceLayout", "Cold archive source ended before its pinned length.");
    end += bytesRead;
  }
}

function countLimit(count: number, extentBytes: number, manifestBytes: number): void {
  if (count > COLD_MAX_OBJECTS || extentBytes > COLD_DATA_EXTENT_BYTES) {
    unsupported("Cold archive layout exceeds the object or data extent limit.");
  }
  if (manifestBytes > COLD_MANIFEST_BYTES) unsupported("Cold archive layout exceeds the manifest limit.");
}

/** Count exact data chunks only when the dense upper bound cannot establish that the layout fits. */
async function preflightLayout(sources: OpenSource[], manifest: ColdArchiveManifest, buffer: Buffer, zero: Buffer,
  signal?: AbortSignal): Promise<void> {
  let logical = 0n;
  let denseCount = 0;
  for (const [index, source] of sources.entries()) {
    logical += BigInt(source.identity.bytes);
    if (logical > BigInt(COLD_LOGICAL_BYTES)) unsupported("Cold archive exceeds the logical byte limit.");
    const size = Number(source.identity.bytes);
    manifest.files[index]!.logicalBytes = size;
    denseCount += Math.ceil(size / buffer.length);
  }

  const baseBytes = Buffer.byteLength(JSON.stringify(manifest));
  const objectBytes = (offset: number, logicalBytes: number) => JSON.stringify({
    objectId: "00000000", offset, logicalBytes, storedBytes: COLD_ENCODED_CHUNK_BYTES,
    logicalSha256: EMPTY_DIGEST, sha256: EMPTY_DIGEST,
  }).length;
  const denseManifestBytes = baseBytes + denseCount * (1 + objectBytes(COLD_LOGICAL_BYTES, buffer.length));
  if (denseCount <= COLD_MAX_OBJECTS && logical <= BigInt(COLD_DATA_EXTENT_BYTES) && denseManifestBytes <= COLD_MANIFEST_BYTES) return;

  let count = 0, extentBytes = 0, manifestBytes = baseBytes;
  for (const source of sources) {
    let first = true;
    const size = Number(source.identity.bytes);
    for (let offset = 0; offset < size; offset += buffer.length) {
      const length = Math.min(buffer.length, size - offset);
      const data = buffer.subarray(0, length);
      await readSource(source, data, offset, signal);
      if (data.equals(zero.subarray(0, length))) continue;
      manifestBytes += objectBytes(offset, length) + (first ? 0 : 1);
      first = false;
      count++;
      extentBytes += length;
      countLimit(count, extentBytes, manifestBytes);
    }
    await verifySource(source, source.handle);
  }
}

async function uploadChunk(options: ColdUploadOptions, journal: ArchiveJournal, prefix: string, source: OpenSource,
  objectId: string, offset: number, data: Buffer): Promise<ColdArchiveObject> {
  const { store, binding, signal } = options;
  const key = prefix + "objects/" + objectId;
  const name = `chunk-${objectId}.json`;
  const logicalSha256 = digest(data);
  const recorded = journal.read<{ key: string; path: string; extent: ColdArchiveObject }>(name);
  if (recorded) {
    const extent = parseColdArchiveObject(recorded.extent);
    if (recorded.key !== key || recorded.path !== source.path || extent.objectId !== objectId || extent.offset !== offset ||
        extent.logicalBytes !== data.length || extent.logicalSha256 !== logicalSha256) {
      throw failure("uncertain", "Cold source extent differs from the upload journal.");
    }
    let verified = false;
    try {
      await verifyChunk(await getBytes(store, binding, key, COLD_ENCODED_CHUNK_BYTES, signal), extent, signal);
      verified = true;
    } catch (error) {
      if (!(error instanceof ServiceError) || error.code !== coldStorageErrors.integrity.code) throw error;
    }
    if (verified) {
      if (store.reconcileWrite) {
        await inStore(store, binding, signal, () => store.reconcileWrite!(key, { bytes: extent.storedBytes, sha256: extent.sha256 }, signal));
      }
      return extent;
    }
  }

  const compressed = await encodeChunk(data);
  const entry: ColdArchiveObject = {
    objectId, offset, logicalBytes: data.length, storedBytes: compressed.length, logicalSha256, sha256: digest(compressed),
  };
  if (entry.storedBytes > COLD_ENCODED_CHUNK_BYTES) unsupported("Cold archive chunk exceeds the encoded byte limit.");
  if (recorded) {
    await verifySource(source, source.handle);
    // The existing per-chunk intent proves custody. Persist replacement intent
    // before removing a published manifest or touching the chunk key.
    journal.write(`replace-${objectId}.json`, { key, path: source.path, extent: entry });
    await deleteKey(store, binding, prefix + "manifest.json", signal);
    await deleteKey(store, binding, key, signal);
  }
  journal.write(name, { key, path: source.path, extent: entry });
  await putBytes(store, binding, key, compressed, entry.sha256, signal);
  return entry;
}

async function upload(options: ColdUploadOptions): Promise<ColdUploadResult> {
  const { store, signal } = options;
  const binding = checkedBinding(options.binding);
  const prefix = archivePrefix(binding);
  if (options.machine.machineId !== binding.machineId || options.machine.hostId !== binding.hostId) {
    throw failure("assignment", "Cold source machine differs from the archive binding.");
  }
  if (options.sources.length > COLD_MAX_FILES) unsupported("Cold archive exceeds the file limit.");
  const sources = [...options.sources].sort((a, b) => a.path < b.path ? -1 : a.path > b.path ? 1 : 0);
  for (const source of sources) {
    if (!isAbsolute(source.sourcePath) || resolve(source.sourcePath) !== source.sourcePath ||
        contains(dirname(source.sourcePath), options.journalDirectory)) {
      throw failure("sourceLayout", "Cold source or journal path is outside its expected location.");
    }
  }

  const journal = new ArchiveJournal(options.journalDirectory, signal);
  if (journal.read("retired.json")) throw failure("uncertain", "Cold archive namespace is retired.");
  const saved = journal.read<UploadIntent>("upload.json", INTENT_BYTES);
  const completed = journal.read<{ archive: ColdArchivePin }>("uploaded.json");
  if (completed) {
    if (!saved || JSON.stringify(saved.binding) !== JSON.stringify(binding) ||
        saved.manifest.machine.assignmentSha256 !== options.machine.assignmentSha256) {
      throw failure("uncertain", "Cold upload receipt binding differs.");
    }
    return { archive: parseColdArchivePin(completed.archive), readBackVerified: true, sources: saved.sources };
  }

  const machine = {
    machineId: options.machine.machineId, hostId: options.machine.hostId, ownerId: options.machine.ownerId,
    name: options.machine.name, template: {
      id: options.machine.template.id, revision: options.machine.template.revision, arch: options.machine.template.arch,
    }, diskGiB: options.machine.diskGiB, assignmentSha256: options.machine.assignmentSha256,
  };
  const manifest: ColdArchiveManifest = {
    formatVersion: COLD_STORAGE_VERSION, machine, archiveId: binding.archiveId, storeId: binding.storeId,
    createdAt: saved?.manifest.createdAt ?? options.createdAt ?? new Date().toISOString(),
    producerVersion: saved?.manifest.producerVersion ?? options.producerVersion, encryption: "none", files: [],
  };
  const chunkBytes = saved?.chunkBytes ?? options.chunkBytes ?? COLD_CHUNK_BYTES;
  if (!Number.isSafeInteger(chunkBytes) || chunkBytes < 1 || chunkBytes > COLD_CHUNK_BYTES) unsupported("Invalid cold archive chunk size.");

  const opened: OpenSource[] = [];
  try {
    for (const source of sources) {
      signal?.throwIfAborted();
      opened.push(await openSource(source));
    }
    manifest.files = fileShapes(opened);
    try { checkedManifest(manifest); }
    catch { throw failure("sourceLayout", "Cold archive source paths, modes or metadata are invalid."); }
    const { files, ...header } = manifest;
    const intent: UploadIntent = { binding, manifest: header, sources: pinSources(opened), chunkBytes };
    if (saved && JSON.stringify(saved) !== JSON.stringify(intent)) {
      throw failure("sourceLayout", "Cold upload intent or pinned sources changed.");
    }
    const buffer = Buffer.allocUnsafe(chunkBytes);
    const zero = Buffer.alloc(chunkBytes);
    await preflightLayout(opened, manifest, buffer, zero, signal);
    if (!saved) journal.write("upload.json", intent);

    let count = 0;
    for (const [index, source] of opened.entries()) {
      const file = files[index]!;
      const hash = createHash("sha256");
      for (let offset = 0; offset < file.logicalBytes; offset += chunkBytes) {
        const length = Math.min(chunkBytes, file.logicalBytes - offset);
        const data = buffer.subarray(0, length);
        await readSource(source, data, offset, signal);
        const hole = data.equals(zero.subarray(0, length));
        hash.update(hole ? zero.subarray(0, length) : data);
        if (hole) continue;
        if (count === COLD_MAX_OBJECTS) throw failure("sourceLayout", "Cold source changed after counting its extents.");
        const objectId = (count++).toString(16).padStart(8, "0");
        file.objects.push(await uploadChunk(options, journal, prefix, source, objectId, offset, data));
      }
      file.sha256 = hash.digest("hex");
    }
    for (const source of opened) {
      signal?.throwIfAborted();
      await verifySource(source, source.handle);
    }

    checkedManifest(manifest);
    const bytes = Buffer.from(JSON.stringify(manifest));
    if (bytes.length > COLD_MANIFEST_BYTES) unsupported("Cold archive exceeds the manifest limit.");
    const pin = manifestPin(manifest, bytes);
    const previous = journal.readManifest();
    const key = prefix + "manifest.json";
    if (!previous?.equals(bytes)) journal.writeManifest(bytes);
    if (previous) {
      let existing: Buffer | null;
      try { existing = await getBytes(store, binding, key, COLD_MANIFEST_BYTES, signal); }
      catch (error) {
        if (!(error instanceof ServiceError) || error.code !== coldStorageErrors.integrity.code) throw error;
        existing = null;
      }
      if (!existing?.equals(bytes)) {
        await deleteKey(store, binding, key, signal);
        await putBytes(store, binding, key, bytes, pin.manifestSha256, signal);
      } else if (store.reconcileWrite) {
        await inStore(store, binding, signal, () => store.reconcileWrite!(key, { bytes: bytes.length, sha256: pin.manifestSha256 }, signal));
      }
    } else {
      await putBytes(store, binding, key, bytes, pin.manifestSha256, signal);
    }
    await verifyColdArchive(store, binding, pin, signal);
    for (const source of opened) {
      signal?.throwIfAborted();
      await verifySource(source, source.handle);
    }
    journal.write("uploaded.json", { archive: pin });
    return { archive: pin, readBackVerified: true, sources: intent.sources };
  } finally {
    await Promise.all(opened.map(source => source.handle.close()));
  }
}

/** Run under the source and archive fences. A successful replay returns the original immutable receipt. */
export function writeColdArchive(options: ColdUploadOptions): Promise<ColdUploadResult> {
  return journalOperation(options.journalDirectory, options.signal, false, () => upload(options));
}
