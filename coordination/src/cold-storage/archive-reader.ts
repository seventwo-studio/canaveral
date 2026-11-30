import { createHash } from "node:crypto";
import { constants } from "node:fs";
import { lstat, open, readdir, statfs, unlink } from "node:fs/promises";
import type { FileHandle } from "node:fs/promises";
import { dirname, isAbsolute, join, relative, resolve, sep } from "node:path";
import { setImmediate } from "node:timers/promises";
import { noLinks, present, privateDirectory, syncDirectory } from "../runtime-process.ts";
import { COLD_CHUNK_BYTES } from "./contracts.ts";
import type { ColdArchiveFile, ColdArchiveManifest, ColdArchivePin, ColdStore } from "./contracts.ts";
import { ArchiveJournal, archivePrefix, checkedBinding, failure, fileIdentity, journalOperation, readChunk, readColdArchiveManifest } from "./archive-io.ts";
import type { ColdArchiveBinding, ColdFileIdentity } from "./archive-io.ts";

async function verifyFile(store: ColdStore, binding: ColdArchiveBinding, prefix: string, file: ColdArchiveFile, zero: Buffer,
  signal?: AbortSignal, write?: (bytes: Buffer, offset: number) => Promise<void>): Promise<void> {
  const hash = createHash("sha256");
  let offset = 0;
  async function hole(end: number): Promise<void> {
    while (offset < end) {
      signal?.throwIfAborted();
      const length = Math.min(end - offset, zero.length);
      hash.update(zero.subarray(0, length));
      offset += length;
      if (offset < end) await setImmediate();
    }
  }
  for (const entry of file.objects) {
    await hole(entry.offset);
    const logical = await readChunk(store, binding, prefix, entry, signal);
    hash.update(logical);
    await write?.(logical, offset);
    offset += logical.length;
  }
  await hole(file.logicalBytes);
  if (hash.digest("hex") !== file.sha256) throw failure("integrity", "Cold archive file digest differs.");
}

/** Verify every pinned byte without staging. The host can rerun this before authorizing removal. */
export async function verifyColdArchive(store: ColdStore, binding: ColdArchiveBinding, pin: ColdArchivePin,
  signal?: AbortSignal): Promise<ColdArchiveManifest> {
  const manifest = await readColdArchiveManifest(store, binding, pin, signal);
  const prefix = archivePrefix(binding);
  const zero = Buffer.alloc(COLD_CHUNK_BYTES);
  for (const file of manifest.files) {
    signal?.throwIfAborted();
    await verifyFile(store, binding, prefix, file, zero, signal);
  }
  signal?.throwIfAborted();
  return manifest;
}

export interface ColdStageOptions {
  store: ColdStore;
  binding: ColdArchiveBinding;
  pin: ColdArchivePin;
  /** Existing private roots reserved for this restore. The deepest mapping wins. Use "" for the archive root. */
  stagingDirectories: Readonly<Record<string, string>>;
  /** An operation-specific private journal outside the staging roots. */
  journalDirectory: string;
  /** Leave this many bytes available on each filesystem after staging. */
  minimumFreeBytes?: bigint;
  signal?: AbortSignal;
}

interface StagingRoot { archiveDirectory: string; path: string; device: string; inode: string }
export interface ColdStagedFile { path: string; stagingPath: string; identity: ColdFileIdentity }
export interface ColdStagingResult {
  manifest: ColdArchiveManifest;
  directories: StagingRoot[];
  files: ColdStagedFile[];
}
interface Target { root: StagingRoot; path: string; file: ColdArchiveFile }
interface StageIntent { binding: ColdArchiveBinding; pin: ColdArchivePin; roots: StagingRoot[] }
type Capacity = Awaited<ReturnType<typeof filesystemCapacity>>;

function isInside(parent: string, path: string): boolean {
  const rel = relative(parent, path);
  return rel === "" || (!isAbsolute(rel) && rel !== ".." && !rel.startsWith(".." + sep));
}

async function stagingRoot(archiveDirectory: string, path: string): Promise<StagingRoot> {
  if ((archiveDirectory !== "" && archiveDirectory.split("/").some(part => !/^[\w.-]+$/.test(part) || part.endsWith("."))) ||
      !isAbsolute(path) || path !== resolve(path) || dirname(path) === path) {
    throw failure("uncertain", "Invalid cold staging directory mapping.");
  }
  noLinks(path);
  const info = await lstat(path, { bigint: true });
  const uid = process.getuid?.();
  if (!info.isDirectory() || (info.mode & 0o777n) !== 0o700n || (uid !== undefined && info.uid !== BigInt(uid))) {
    throw failure("uncertain", "Cold staging root is not a private owned directory.");
  }
  return { archiveDirectory, path, device: String(info.dev), inode: String(info.ino) };
}

async function checkRoot(root: StagingRoot): Promise<void> {
  const current = await stagingRoot(root.archiveDirectory, root.path);
  if (current.device !== root.device || current.inode !== root.inode) {
    throw failure("uncertain", "Cold staging directory identity changed.");
  }
}

function stagingTargets(manifest: ColdArchiveManifest, roots: StagingRoot[]): Target[] {
  const paths = new Map<string, "file" | "directory">();
  const spellings = new Map<string, string>();
  function track(path: string, kind: "file" | "directory"): void {
    const key = path.toLowerCase();
    const previous = paths.get(key);
    if ((previous && (previous !== "directory" || kind !== "directory")) ||
        (spellings.has(key) && spellings.get(key) !== path)) {
      throw failure("integrity", "Cold restore mappings collide.");
    }
    paths.set(key, kind);
    spellings.set(key, path);
  }
  for (const root of roots) track(root.path, "directory");
  return manifest.files.map(file => {
    const root = roots.find(candidate => !candidate.archiveDirectory || file.path.startsWith(candidate.archiveDirectory + "/"));
    if (!root) throw failure("integrity", "Cold archive file has no staging directory.");
    const path = join(root.path, root.archiveDirectory ? file.path.slice(root.archiveDirectory.length + 1) : file.path);
    if (roots.some(other => other !== root && isInside(root.path, other.path) && isInside(other.path, path))) {
      throw failure("integrity", "Cold restore mappings overlap a different staging root.");
    }
    track(path, "file");
    for (let parent = dirname(path); parent !== root.path; parent = dirname(parent)) track(parent, "directory");
    return { root, path, file };
  });
}

/** Allow explicitly mapped nested roots in an otherwise empty staging tree. */
async function verifyEmptyRoots(roots: StagingRoot[], signal?: AbortSignal): Promise<void> {
  const allowed = new Set(roots.map(root => root.path));
  for (const root of roots) {
    signal?.throwIfAborted();
    for (const item of await readdir(root.path, { withFileTypes: true })) {
      if (!item.isDirectory() || !allowed.has(join(root.path, item.name))) {
        throw failure("uncertain", "Cold staging directory is occupied before staging.");
      }
    }
  }
}

async function filesystemCapacity(path: string) {
  const info = await statfs(path, { bigint: true });
  if (info.bsize <= 0n || info.bavail < 0n) throw failure("uncertain", "Cold staging filesystem capacity is unavailable.");
  return { block: info.bsize, free: info.bavail * info.bsize };
}

function fileAllocation(file: ColdArchiveFile, block: bigint): bigint {
  let blocks = 0n, end = 0n;
  for (const entry of file.objects) {
    const start = BigInt(entry.offset) / block;
    const next = (BigInt(entry.offset + entry.logicalBytes) + block - 1n) / block;
    blocks += next - (start > end ? start : end);
    end = next;
  }
  return blocks * block;
}

async function fileStat(path: string) {
  noLinks(path);
  const info = await lstat(path, { bigint: true });
  const uid = process.getuid?.();
  if (!info.isFile() || info.nlink !== 1n || (uid !== undefined && info.uid !== BigInt(uid))) {
    throw failure("uncertain", "Cold staging entry is not an owned single-link file.");
  }
  return info;
}

async function checkStagedFiles(targets: Target[], files: ColdStagedFile[], signal?: AbortSignal): Promise<void> {
  if (files.length !== targets.length) throw failure("uncertain", "Cold stage receipt is incomplete.");
  for (const [index, target] of targets.entries()) {
    signal?.throwIfAborted();
    const file = files[index];
    const info = await fileStat(target.path);
    if (!file || file.path !== target.file.path || file.stagingPath !== target.path ||
        Number(info.mode & 0o777n) !== target.file.mode || JSON.stringify(fileIdentity(info)) !== JSON.stringify(file.identity)) {
      throw failure("uncertain", "Cold staged file differs from its receipt.");
    }
  }
}

async function writePositionally(handle: FileHandle, data: Buffer, offset: number, signal?: AbortSignal): Promise<void> {
  let written = 0;
  while (written < data.length) {
    signal?.throwIfAborted();
    const result = await handle.write(data, written, data.length - written, offset + written);
    if (!result.bytesWritten) throw failure("capacity", "Cold staging write made no progress.");
    written += result.bytesWritten;
  }
}

async function stage(options: ColdStageOptions): Promise<ColdStagingResult> {
  const { store, pin, signal } = options;
  const binding = checkedBinding(options.binding);
  const prefix = archivePrefix(binding);
  const manifest = await readColdArchiveManifest(store, binding, pin, signal);
  const roots: StagingRoot[] = [];
  for (const [directory, path] of Object.entries(options.stagingDirectories)) {
    signal?.throwIfAborted();
    if (isInside(path, options.journalDirectory) || isInside(options.journalDirectory, path)) {
      throw failure("uncertain", "Cold staging and journal directories overlap.");
    }
    roots.push(await stagingRoot(directory, path));
  }
  roots.sort((a, b) => b.archiveDirectory.length - a.archiveDirectory.length ||
    (a.archiveDirectory < b.archiveDirectory ? -1 : 1));
  if (new Set(roots.map(root => root.device + "/" + root.inode)).size !== roots.length) {
    throw failure("uncertain", "Cold staging roots alias one another.");
  }
  const targets = stagingTargets(manifest, roots);
  const journal = new ArchiveJournal(options.journalDirectory, signal);
  const intent: StageIntent = {
    binding, pin: {
      formatVersion: pin.formatVersion, manifestSha256: pin.manifestSha256, manifestBytes: pin.manifestBytes,
      logicalBytes: pin.logicalBytes, archiveBytes: pin.archiveBytes,
    }, roots,
  };
  const existing = journal.read<StageIntent>("restore.json");
  if (existing && JSON.stringify(existing) !== JSON.stringify(intent)) {
    throw failure("uncertain", "Cold staging intent or directory identity changed.");
  }
  const done = journal.read<{ files: ColdStagedFile[] }>("staged.json", 64 * 1024 ** 2);
  if (done) {
    if (!existing) throw failure("uncertain", "Cold stage receipt has no matching intent.");
    await checkStagedFiles(targets, done.files, signal);
    return { manifest, directories: roots, files: done.files };
  }
  if (!existing) {
    await verifyEmptyRoots(roots, signal);
    journal.write("restore.json", intent);
  }

  // Every leaf started absent under private pinned roots. Under the host's
  // exclusive restore fence the intent owns these leaf names even if a crash
  // interrupted creation before their final identities could be recorded.
  for (const target of targets) {
    signal?.throwIfAborted();
    await checkRoot(target.root);
    if (present(target.path)) {
      await fileStat(target.path);
      signal?.throwIfAborted();
      await unlink(target.path);
      syncDirectory(dirname(target.path));
    }
  }

  const floor = options.minimumFreeBytes ?? 0n;
  if (floor < 0n) throw failure("uncertain", "Invalid cold staging headroom floor.");
  const byDevice = new Map<string, { capacity: Capacity; required: bigint }>();
  for (const target of targets) {
    signal?.throwIfAborted();
    let budget = byDevice.get(target.root.device);
    if (!budget) {
      budget = { capacity: await filesystemCapacity(target.root.path), required: floor };
      byDevice.set(target.root.device, budget);
    }
    budget.required += fileAllocation(target.file, budget.capacity.block);
    if (budget.required > budget.capacity.free) throw failure("capacity", "Working filesystem has insufficient restore headroom.");
  }

  const zero = Buffer.alloc(COLD_CHUNK_BYTES);
  const files: ColdStagedFile[] = [];
  for (const target of targets) {
    signal?.throwIfAborted();
    await checkRoot(target.root);
    const parent = dirname(target.path);
    privateDirectory(parent);
    const handle = await open(target.path, constants.O_WRONLY | constants.O_CREAT | constants.O_EXCL | constants.O_NOFOLLOW, 0o600);
    try {
      let writtenBlocks = 0n;
      await verifyFile(store, binding, prefix, target.file, zero, signal, async (bytes, offset) => {
        const granularity = 64 * 1024;
        let start = 0;
        while (start < bytes.length) {
          const end = Math.min(start + granularity, bytes.length);
          if (bytes.subarray(start, end).equals(zero.subarray(0, end - start))) {
            start = end;
            continue;
          }
          let runEnd = end;
          while (runEnd < bytes.length) {
            const next = Math.min(runEnd + granularity, bytes.length);
            if (bytes.subarray(runEnd, next).equals(zero.subarray(0, next - runEnd))) break;
            runEnd = next;
          }
          const { block, free } = await filesystemCapacity(parent);
          const first = BigInt(offset + start) / block;
          const last = (BigInt(offset + runEnd) + block - 1n) / block;
          const from = first > writtenBlocks ? first : writtenBlocks;
          if (free < floor + (last - from) * block) throw failure("capacity", "Working filesystem has insufficient restore headroom.");
          writtenBlocks = last;
          await writePositionally(handle, bytes.subarray(start, runEnd), offset + start, signal);
          start = runEnd;
        }
      });
      signal?.throwIfAborted();
      await handle.truncate(target.file.logicalBytes);
      signal?.throwIfAborted();
      await handle.chmod(target.file.mode);
      await handle.sync();
      const stat = await handle.stat({ bigint: true });
      const named = await fileStat(target.path);
      const identity = fileIdentity(stat);
      if (JSON.stringify(identity) !== JSON.stringify(fileIdentity(named))) throw failure("uncertain", "Cold staged file identity changed.");
      files.push({ path: target.file.path, stagingPath: target.path, identity });
    } finally {
      await handle.close();
    }
    for (let path = parent; path !== target.root.path; path = dirname(path)) syncDirectory(path);
    syncDirectory(target.root.path);
  }
  for (const root of roots) {
    signal?.throwIfAborted();
    await checkRoot(root);
    if ((await filesystemCapacity(root.path)).free < floor) throw failure("capacity", "Working filesystem has insufficient restore headroom.");
    syncDirectory(root.path);
    syncDirectory(dirname(root.path));
  }
  await checkStagedFiles(targets, files, signal);
  journal.write("staged.json", { files });
  return { manifest, directories: roots, files };
}

/** Verify and stage only. The host separately validates provider custody and journals publication. */
export function stageColdArchive(options: ColdStageOptions): Promise<ColdStagingResult> {
  return journalOperation(options.journalDirectory, options.signal, true, () => stage(options));
}
