import { createHash, randomUUID } from "node:crypto";
import { constants } from "node:fs";
import type { BigIntStats } from "node:fs";
import { link, lstat, mkdir, open, readdir, rename, stat, unlink } from "node:fs/promises";
import type { FileHandle } from "node:fs/promises";
import { dirname, join } from "node:path";
import { COLD_MANIFEST_BYTES } from "../protocol/cold-storage.ts";
import type { ColdObjectHead, ColdObjectPage, ColdObjectPut, ColdObjectRange, ColdObjectRead, ColdStore, ColdStoreConfig } from "../protocol/cold-storage.ts";
import { directoryQueue } from "./directory-queue.ts";
import {
  checkKey, checkPrefix, checkPut, codeIs, mapStoreError, markerKey, pageSize, rangeEnd,
  readSmallFile, storeError, syncColdDirectory, tempPrefix, uuidPattern, validKey, verifiedBody, verifyMarker,
} from "./store-common.ts";

type Config = Extract<ColdStoreConfig, { kind: "directory" }>;
type SameDevice = (root: bigint, working: bigint) => boolean;
export type ProbeStore = Pick<ColdStore, "storeId" | "get" | "put" | "delete">;
interface Publication { id: string; key: string; inode?: string }
const readFlags = constants.O_RDONLY | constants.O_NOFOLLOW | constants.O_NONBLOCK;
const publicationCleanupMs = 5_000;

function sameFile(a: BigIntStats, b: BigIntStats): boolean {
  return a.dev === b.dev && a.ino === b.ino;
}

async function entry(path: string): Promise<BigIntStats | null> {
  try { return await lstat(path, { bigint: true }); }
  catch (error) {
    if (codeIs(error, "ENOENT")) return null;
    throw error;
  }
}

async function removeIfPresent(path: string): Promise<void> {
  try { await unlink(path); }
  catch (error) { if (!codeIs(error, "ENOENT")) throw error; }
}

async function withCleanup<T>(work: () => Promise<T>, cleanup: () => Promise<void>): Promise<T> {
  let failed = false;
  try { return await work(); }
  catch (error) { failed = true; throw error; }
  finally {
    try { await cleanup(); }
    catch (error) { if (!failed) throw error; }
  }
}

function objectBytes(identity: BigIntStats): number {
  const bytes = Number(identity.size);
  if (!Number.isSafeInteger(bytes) || bytes > COLD_MANIFEST_BYTES) {
    throw storeError("integrity", "Invalid cold storage file length.");
  }
  return bytes;
}

async function writeChunk(file: FileHandle, chunk: Uint8Array): Promise<void> {
  for (let offset = 0; offset < chunk.byteLength;) {
    const { bytesWritten } = await file.write(chunk, offset, chunk.byteLength - offset);
    if (!bytesWritten) throw storeError("unavailable", "Cold storage file write made no progress.");
    offset += bytesWritten;
  }
}

export class DirectoryColdStore implements ColdStore {
  readonly storeId: string;
  private readonly publications = new Map<string, Publication>();
  private closed = false;

  private constructor(private readonly root: string, storeId: string, private readonly rootHandle: FileHandle,
    private readonly rootIdentity: BigIntStats, private readonly stateDirectory: string,
    private readonly probe: (store: ProbeStore, signal: AbortSignal) => Promise<void>) {
    this.storeId = storeId;
  }

  static open(config: Config, workingStorage: string, stateDirectory: string,
    probe: (store: ProbeStore, signal: AbortSignal) => Promise<void>,
    sameDevice: SameDevice = (root, working) => root === working): Promise<DirectoryColdStore> {
    return directoryQueue.run(undefined, async signal => {
      const root = await open(config.root, constants.O_RDONLY | constants.O_DIRECTORY | constants.O_NOFOLLOW);
      let retained = false;
      return withCleanup(async () => {
        signal.throwIfAborted();
        const identity = await root.stat({ bigint: true });
        signal.throwIfAborted();
        const working = await stat(workingStorage, { bigint: true });
        if (!working.isDirectory() || sameDevice(identity.dev, working.dev)) {
          throw storeError("unavailable", "Cold storage must be on a filesystem separate from working storage.");
        }
        const store = new DirectoryColdStore(config.root, config.storeId, root, identity, stateDirectory, probe);
        await store.verifyIdentity(signal);
        await store.probeLinks(signal);
        await store.loadPublications(signal);
        await store.verifyIdentity(signal);
        retained = true;
        return store;
      }, async () => { if (!retained) await root.close(); });
    });
  }

  /** The queue keeps an aborted filesystem job in its slot until the actual effect settles. */
  async settleWrites(signal: AbortSignal): Promise<void> {
    await directoryQueue.run(signal, async () => {});
  }

  async close(): Promise<void> {
    await directoryQueue.run(undefined, async () => {
      if (this.closed) return;
      this.closed = true;
      await this.rootHandle.close();
    });
  }

  private async checkRoot(): Promise<void> {
    const current = await lstat(this.root, { bigint: true });
    if (!current.isDirectory() || !sameFile(current, this.rootIdentity)) {
      throw storeError("unavailable", "Cold storage root identity changed.");
    }
  }

  private async verifyIdentity(signal: AbortSignal): Promise<void> {
    signal.throwIfAborted();
    if (this.closed) throw storeError("unavailable", "Cold storage directory is closed.");
    await this.checkRoot();
    signal.throwIfAborted();
    verifyMarker(await readSmallFile(join(this.root, markerKey), 4096), this.storeId);
    await this.checkRoot();
    signal.throwIfAborted();
  }

  private run<T>(signal: AbortSignal | undefined, operation: (deadline: AbortSignal) => Promise<T>): Promise<T> {
    return directoryQueue.run(signal, async deadline => {
      await this.verifyIdentity(deadline);
      const result = await operation(deadline);
      await this.verifyIdentity(deadline);
      return result;
    });
  }

  private async probeLinks(signal: AbortSignal): Promise<void> {
    const source = join(this.root, tempPrefix + randomUUID());
    const twin = source + "-probe";
    let created = false;
    let linked = false;
    try {
      await withCleanup(async () => {
        const file = await open(source, "wx", 0o600);
        created = true;
        await file.close();
        await this.verifyIdentity(signal);
        try { await link(source, twin); }
        catch (error) {
          const mapped = mapStoreError(error);
          if (mapped.code === "cold_storage_full") throw mapped;
          if (signal.aborted) throw mapStoreError(signal.reason);
          if (codeIs(error, "ABORT_ERR", "ETIMEDOUT") ||
              (error instanceof Error && (error.name === "AbortError" || error.name === "TimeoutError"))) throw mapped;
          throw storeError("unavailable", "Cold storage directory requires working hard links.");
        }
        linked = true;
        signal.throwIfAborted();
        const first = await entry(source);
        const second = await entry(twin);
        if (!first?.isFile() || !second?.isFile() || first.nlink !== 2n || second.nlink !== 2n ||
            first.dev !== this.rootIdentity.dev || !sameFile(first, second)) {
          throw storeError("unavailable", "Cold storage directory requires working hard links.");
        }
      }, async () => {
        if (!created) return;
        await this.checkRoot();
        await withCleanup(async () => { if (linked) await unlink(twin); }, () => unlink(source));
        await syncColdDirectory(this.root);
      });
    } catch (error) { throw mapStoreError(error); }
  }

  preflight(signal?: AbortSignal): Promise<void> {
    return this.run(signal, async deadline => {
      await this.probeLinks(deadline);
      await this.loadPublications(deadline);
      await this.probe({
        storeId: this.storeId,
        put: (key, value) => this.putObject(key, value, deadline),
        get: (key, range) => this.getObject(key, range, deadline),
        delete: key => this.deleteObject(key, deadline),
      }, deadline);
    });
  }

  private assertDirectory(identity: BigIntStats): void {
    if (!identity.isDirectory() || identity.dev !== this.rootIdentity.dev) {
      throw storeError("integrity", "Unsafe cold storage directory component.");
    }
  }

  private assertRegular(identity: BigIntStats): void {
    if (!identity.isFile() || identity.dev !== this.rootIdentity.dev) {
      throw storeError("integrity", "Unsafe cold storage object.");
    }
  }

  private async objectPath(key: string, signal: AbortSignal, createParents = false): Promise<string | null> {
    const components = key.split("/");
    const name = components.pop()!;
    let parent = this.root;
    for (const component of components) {
      signal.throwIfAborted();
      const path = join(parent, component);
      let identity = await entry(path);
      if (!identity && createParents) {
        try { await mkdir(path, { mode: 0o700 }); }
        catch (error) { if (!codeIs(error, "EEXIST")) throw error; }
        identity = await lstat(path, { bigint: true });
        await syncColdDirectory(parent);
      }
      if (!identity) return null;
      this.assertDirectory(identity);
      parent = path;
    }
    return join(parent, name);
  }

  private get journalPrefix(): string { return `cold-publish-${this.storeId}-`; }
  private journal(id: string): string { return join(this.stateDirectory, this.journalPrefix + id); }
  private temp(id: string): string { return join(this.root, tempPrefix + id); }

  private async recordPublication(publication: Publication): Promise<void> {
    const journal = this.journal(publication.id);
    const pending = journal + ".pending";
    const file = await open(pending, "wx", 0o600);
    await withCleanup(async () => {
      await withCleanup(async () => {
        const { key, inode } = publication;
        await file.writeFile(JSON.stringify({ key, inode }));
        await file.sync();
      }, () => file.close());
      await rename(pending, journal);
      this.publications.set(publication.key, publication);
      await syncColdDirectory(this.stateDirectory);
    }, () => removeIfPresent(pending));
  }

  private async loadPublications(signal: AbortSignal): Promise<void> {
    const found = new Map<string, Publication>();
    for (const name of await readdir(this.stateDirectory)) {
      signal.throwIfAborted();
      if (!name.startsWith(this.journalPrefix)) continue;
      const pending = name.endsWith(".pending");
      const id = name.slice(this.journalPrefix.length).replace(/\.pending$/, "");
      if (!uuidPattern.test(id)) throw storeError("unavailable", "Invalid cold storage publication journal name.");
      const journal = join(this.stateDirectory, name);
      if (pending) {
        await unlink(journal);
        await syncColdDirectory(this.stateDirectory);
        continue;
      }
      const { key, inode } = JSON.parse((await readSmallFile(journal, 4096, "private")).toString("utf8"));
      if (!validKey(key) || found.has(key) || (inode !== undefined && (typeof inode !== "string" || !/^\d+$/.test(inode)))) {
        throw storeError("unavailable", "Invalid cold storage publication journal.");
      }
      found.set(key, inode === undefined ? { id, key } : { id, key, inode });
    }
    this.publications.clear();
    for (const [key, publication] of found) this.publications.set(key, publication);
  }

  private async removePublication(publication: Publication, signal: AbortSignal, requireLinked = false): Promise<void> {
    await this.verifyIdentity(signal);
    const path = await this.objectPath(publication.key, signal);
    const staged = await entry(this.temp(publication.id));
    const final = path && await entry(path);
    if (staged) {
      this.assertRegular(staged);
      const pair = staged.nlink === 2n && final && sameFile(staged, final);
      if ((publication.inode !== undefined && staged.ino.toString() !== publication.inode) ||
          (staged.nlink !== 1n && (!pair || publication.inode === undefined)) ||
          (requireLinked && !pair)) {
        throw storeError("integrity", "Cannot verify a staged cold storage publication.");
      }
      if (pair) {
        await syncColdDirectory(dirname(path!));
        const rechecked = await this.objectPath(publication.key, signal);
        const current = rechecked && await entry(rechecked);
        if (!current || !sameFile(staged, current)) {
          throw storeError("uncertain", "Cold storage publication changed before cleanup.");
        }
      }
      await this.verifyIdentity(signal);
      const currentTemp = await entry(this.temp(publication.id));
      if (!currentTemp || !sameFile(staged, currentTemp) || staged.nlink !== currentTemp.nlink) {
        throw storeError("uncertain", "Cold storage temporary file changed before cleanup.");
      }
      signal.throwIfAborted();
      await unlink(this.temp(publication.id));
    } else if (requireLinked) {
      throw storeError("uncertain", "Cold storage temporary file disappeared before cleanup.");
    }
    await syncColdDirectory(this.root);
    await this.verifyIdentity(signal);
    await removeIfPresent(this.journal(publication.id));
    this.publications.delete(publication.key);
    await syncColdDirectory(this.stateDirectory);
  }

  private async objectIdentity(key: string, signal: AbortSignal): Promise<BigIntStats | null> {
    let publication = this.publications.get(key);
    if (!publication) {
      const path = await this.objectPath(key, signal);
      const identity = path && await entry(path);
      if (!identity) return null;
      this.assertRegular(identity);
      if (identity.nlink === 1n) return identity;
      if (identity.nlink === 2n) {
        await this.loadPublications(signal);
        publication = this.publications.get(key);
      }
      if (!publication) throw storeError("integrity", "Unsafe cold storage object link count.");
    }
    try { await this.removePublication(publication, signal); }
    catch (error) {
      if (codeIs(error, "cold_operation_uncertain")) throw storeError("unavailable", "Cold storage publication is pending.");
      throw error;
    }
    const path = await this.objectPath(key, signal);
    const identity = path && await entry(path);
    if (!identity) return null;
    this.assertRegular(identity);
    if (identity.nlink !== 1n) throw storeError("integrity", "Unsafe cold storage object link count.");
    return identity;
  }

  private async readBytes(key: string, expected: BigIntStats, start: number, bytes: number, signal: AbortSignal): Promise<Buffer> {
    const path = await this.objectPath(key, signal);
    if (!path) throw storeError("unavailable", "Cold storage object disappeared before reading.");
    const file = await open(path, readFlags);
    return withCleanup(async () => {
      const identity = await file.stat({ bigint: true });
      this.assertRegular(identity);
      if (identity.nlink !== 1n || !sameFile(identity, expected) || identity.size !== expected.size) {
        throw storeError("integrity", "Cold storage object changed before reading.");
      }
      const buffer = Buffer.allocUnsafe(bytes);
      for (let count = 0; count < bytes;) {
        signal.throwIfAborted();
        const { bytesRead } = await file.read(buffer, count, Math.min(64 * 1024, bytes - count), start + count);
        if (!bytesRead) throw storeError("integrity", "Truncated cold storage object.");
        count += bytesRead;
      }
      const current = await this.objectIdentity(key, signal);
      if (!current || !sameFile(current, expected) || current.size !== expected.size ||
          current.mtimeNs !== expected.mtimeNs || current.ctimeNs !== expected.ctimeNs) {
        throw storeError("integrity", "Cold storage object changed while reading.");
      }
      return buffer;
    }, () => file.close());
  }

  private async getObject(key: string, range: ColdObjectRange | undefined, signal: AbortSignal): Promise<ColdObjectRead | null> {
    const identity = await this.objectIdentity(key, signal);
    if (!identity) return null;
    const size = objectBytes(identity);
    if (range && rangeEnd(range) >= size) throw storeError("integrity", "Cold storage byte range exceeds the object.");
    const bytes = range?.length ?? size;
    const buffer = await this.readBytes(key, identity, range?.offset ?? 0, bytes, signal);
    return { bytes, body: (async function* () {
      for (let offset = 0; offset < bytes; offset += 64 * 1024) {
        if (signal.aborted) throw mapStoreError(signal.reason);
        yield buffer.subarray(offset, offset + 64 * 1024);
      }
    })() };
  }

  async get(key: string, range?: ColdObjectRange, signal?: AbortSignal): Promise<ColdObjectRead | null> {
    checkKey(key);
    if (range) rangeEnd(range);
    return this.run(signal, deadline => this.getObject(key, range, deadline));
  }

  async head(key: string, signal?: AbortSignal): Promise<ColdObjectHead | null> {
    checkKey(key);
    return this.run(signal, async deadline => {
      const identity = await this.objectIdentity(key, deadline);
      return identity && { bytes: objectBytes(identity) };
    });
  }

  private async putObject(key: string, value: ColdObjectPut, signal: AbortSignal): Promise<void> {
    await this.objectIdentity(key, signal);
    let publication: Publication = { id: randomUUID(), key };
    let linked = false;
    await withCleanup(async () => {
      await this.recordPublication(publication);
      await this.verifyIdentity(signal);
      const staged = await open(this.temp(publication.id), "wx", 0o600);
      const inode = await withCleanup(async () => {
        for await (const chunk of verifiedBody(value, signal)) await writeChunk(staged, chunk);
        await staged.sync();
        return (await staged.stat({ bigint: true })).ino.toString();
      }, () => staged.close());
      await syncColdDirectory(this.root);
      publication = { ...publication, inode };
      await this.recordPublication(publication);
      await this.verifyIdentity(signal);
      const path = (await this.objectPath(key, signal, true))!;
      const currentTemp = await entry(this.temp(publication.id));
      if (!currentTemp || currentTemp.nlink !== 1n || currentTemp.ino.toString() !== inode) {
        throw storeError("integrity", "Cold storage temporary file changed before publication.");
      }
      this.assertRegular(currentTemp);
      signal.throwIfAborted();
      try {
        await link(this.temp(publication.id), path);
        linked = true;
      } catch (error) {
        if (!codeIs(error, "EEXIST")) throw error;
      }
    }, async () => {
      const recorded = this.publications.get(key);
      if (recorded) await this.removePublication(recorded, AbortSignal.timeout(publicationCleanupMs), linked);
    });
    // Reopen and verify the bytes because Node cannot guarantee that F_FULLFSYNC succeeded.
    const identity = await this.objectIdentity(key, signal);
    if (!identity || objectBytes(identity) !== value.bytes) {
      throw storeError("integrity", "Cold storage publication length differs.");
    }
    const bytes = await this.readBytes(key, identity, 0, value.bytes, signal);
    if (createHash("sha256").update(bytes).digest("hex") !== value.sha256) {
      throw storeError("integrity", "Cold storage publication digest differs.");
    }
  }

  async put(key: string, value: ColdObjectPut, signal?: AbortSignal): Promise<void> {
    checkKey(key);
    checkPut(value);
    return this.run(signal, deadline => this.putObject(key, value, deadline));
  }

  private async deleteObject(key: string, signal: AbortSignal): Promise<void> {
    const identity = await this.objectIdentity(key, signal);
    if (!identity) return;
    await this.verifyIdentity(signal);
    const path = await this.objectPath(key, signal);
    const current = path && await entry(path);
    if (!path || !current || !sameFile(identity, current) || current.nlink !== 1n) {
      throw storeError("unavailable", "Cold storage object changed before deletion.");
    }
    signal.throwIfAborted();
    try { await unlink(path); }
    catch (error) { if (!codeIs(error, "ENOENT")) throw mapStoreError(error, "uncertain"); }
    try { await syncColdDirectory(dirname(path)); }
    catch (error) { throw mapStoreError(error, "uncertain"); }
    if (await this.objectIdentity(key, signal)) throw storeError("uncertain", "Cannot confirm cold storage deletion.");
  }

  async delete(key: string, signal?: AbortSignal): Promise<void> {
    checkKey(key);
    return this.run(signal, deadline => this.deleteObject(key, deadline));
  }

  private async *keys(directory: string, base: string, prefix: string, cursor: string, signal: AbortSignal): AsyncGenerator<string> {
    const names = (await readdir(directory)).sort();
    const cursorOrder = cursor.replaceAll("/", "\0");
    for (const name of names) {
      signal.throwIfAborted();
      if (name.startsWith(tempPrefix) || !base && name === markerKey) continue;
      const key = base + name;
      const subtree = key + "/";
      const relevant = subtree.startsWith(prefix) || prefix.startsWith(subtree);
      const order = key.replaceAll("/", "\0");
      if ((!relevant && !key.startsWith(prefix)) || (order <= cursorOrder && !cursor.startsWith(subtree))) continue;
      if (!validKey(key)) throw storeError("integrity", "Invalid key in cold storage directory.");
      const path = join(directory, name);
      const identity = await lstat(path, { bigint: true });
      if (identity.isDirectory()) {
        this.assertDirectory(identity);
        if (relevant) yield* this.keys(path, subtree, prefix, cursor, signal);
      } else {
        this.assertRegular(identity);
        if (identity.nlink !== 1n) {
          if (identity.nlink !== 2n) throw storeError("integrity", "Unsafe cold storage object link count.");
          if (!this.publications.has(key)) await this.loadPublications(signal);
          const publication = this.publications.get(key);
          const twin = publication && await entry(this.temp(publication.id));
          if (!twin || twin.nlink !== 2n || !sameFile(twin, identity) || twin.ino.toString() !== publication?.inode) {
            throw storeError("integrity", "Unsafe cold storage object link count.");
          }
        }
        if (key.startsWith(prefix) && order > cursorOrder) yield key;
      }
    }
  }

  async list(prefix: string, cursor?: string, signal?: AbortSignal): Promise<ColdObjectPage> {
    checkPrefix(prefix);
    if (cursor !== undefined && (!validKey(cursor) || !cursor.startsWith(prefix))) {
      throw storeError("integrity", "Invalid cold storage cursor.");
    }
    return this.run(signal, async deadline => {
      const keys: string[] = [];
      for await (const key of this.keys(this.root, "", prefix, cursor ?? "", deadline)) {
        if (keys.length === pageSize) return { keys, cursor: keys.at(-1)! };
        keys.push(key);
      }
      return { keys, cursor: null };
    });
  }
}
