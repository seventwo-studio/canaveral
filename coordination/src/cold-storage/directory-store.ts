import { randomUUID } from "node:crypto";
import { constants } from "node:fs";
import type { BigIntStats } from "node:fs";
import { link, lstat, mkdir, open, readdir, rename, stat, unlink } from "node:fs/promises";
import type { FileHandle } from "node:fs/promises";
import { basename, dirname, join } from "node:path";
import type { ColdObjectHead, ColdObjectPage, ColdObjectPut, ColdObjectRange, ColdObjectRead, ColdStore, ColdStoreConfig } from "./contracts.ts";
import {
  checkKey, checkPrefix, checkPut, codeIs, digest, mapStoreError, markerKey, pageSize, rangeEnd,
  readSmallFile, storeError, syncColdDirectory, tempPrefix, uuidPattern, validKey, verifiedBody, verifyMarker,
} from "./store-common.ts";

type Config = Extract<ColdStoreConfig, { kind: "directory" }>;
type SameDevice = (root: bigint, working: bigint) => boolean;
const readFlags = constants.O_RDONLY | constants.O_NOFOLLOW | constants.O_NONBLOCK;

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

async function exactEntry(path: string): Promise<BigIntStats | null> {
  const identity = await entry(path);
  if (!identity) return null;
  const name = basename(path);
  const alternate = name.replace(/[A-Za-z]/, character =>
    character === character.toLowerCase() ? character.toUpperCase() : character.toLowerCase());
  if (alternate !== name) {
    const parent = dirname(path);
    const alias = await entry(join(parent, alternate));
    if (alias && sameFile(alias, identity) && !(await readdir(parent)).includes(name)) return null;
  }
  return identity;
}

function objectBytes(identity: BigIntStats): number {
  const bytes = Number(identity.size);
  if (!Number.isSafeInteger(bytes)) throw storeError("integrity", "Invalid cold storage file length.");
  return bytes;
}

async function writeChunk(file: FileHandle, chunk: Uint8Array): Promise<void> {
  let offset = 0;
  while (offset < chunk.byteLength) {
    const { bytesWritten } = await file.write(chunk, offset, chunk.byteLength - offset);
    if (!bytesWritten) throw storeError("unavailable", "Cold storage file write made no progress.");
    offset += bytesWritten;
  }
}

export class DirectoryColdStore implements ColdStore {
  readonly storeId: string;

  private constructor(private readonly root: string, storeId: string, private readonly rootIdentity: BigIntStats,
    private readonly stateDirectory: string,
    readonly preflight: ColdStore["preflight"]) {
    this.storeId = storeId;
  }

  static async open(config: Config, workingStorage: string, stateDirectory: string, preflight: ColdStore["preflight"],
    sameDevice: SameDevice = (root, working) => root === working): Promise<DirectoryColdStore> {
    try {
      const root = await open(config.root, constants.O_RDONLY | constants.O_DIRECTORY | constants.O_NOFOLLOW);
      try {
        const [identity, working] = await Promise.all([root.stat({ bigint: true }), stat(workingStorage, { bigint: true })]);
        if (!working.isDirectory() || sameDevice(identity.dev, working.dev)) {
          throw storeError("unavailable", "Cold storage must be on a filesystem separate from working storage.");
        }
        const store = new DirectoryColdStore(config.root, config.storeId, identity, stateDirectory, preflight);
        await store.verifyIdentity();
        await store.recoverPublications();
        return store;
      } finally { await root.close(); }
    } catch (error) { throw mapStoreError(error); }
  }

  private async checkRoot(): Promise<void> {
    const current = await lstat(this.root, { bigint: true });
    if (!current.isDirectory() || !sameFile(current, this.rootIdentity)) {
      throw storeError("unavailable", "Cold storage root identity changed.");
    }
  }

  private async verifyIdentity(signal?: AbortSignal): Promise<void> {
    signal?.throwIfAborted();
    await this.checkRoot();
    verifyMarker(await readSmallFile(join(this.root, markerKey), 4096), this.storeId);
    await this.checkRoot();
    signal?.throwIfAborted();
  }

  private async run<T>(signal: AbortSignal | undefined, operation: () => Promise<T>): Promise<T> {
    try {
      await this.verifyIdentity(signal);
      const result = await operation();
      await this.verifyIdentity(signal);
      return result;
    } catch (error) { throw mapStoreError(error); }
  }

  private assertDirectory(identity: BigIntStats): void {
    if (!identity.isDirectory() || identity.dev !== this.rootIdentity.dev) {
      throw storeError("integrity", "Unsafe cold storage directory component.");
    }
  }

  private assertObject(identity: BigIntStats): void {
    if (!identity.isFile() || identity.nlink !== 1n || identity.dev !== this.rootIdentity.dev) {
      throw storeError("integrity", "Unsafe cold storage object.");
    }
  }

  private async objectPath(key: string, createParents = false): Promise<string | null> {
    const components = key.split("/");
    const name = components.pop()!;
    let parent = this.root;
    for (const component of components) {
      const path = join(parent, component);
      let identity = await exactEntry(path);
      if (!identity && createParents) {
        try { await mkdir(path, { mode: 0o700 }); }
        catch (error) { if (!codeIs(error, "EEXIST")) throw error; }
        identity = await exactEntry(path);
        if (!identity) throw storeError("integrity", "Cold storage directory name conflicts by case.");
        await syncColdDirectory(parent);
      }
      if (!identity) return null;
      this.assertDirectory(identity);
      parent = path;
    }
    return join(parent, name);
  }

  private async objectIdentity(key: string): Promise<BigIntStats | null> {
    const path = await this.objectPath(key);
    const identity = path && await exactEntry(path);
    if (!identity) return null;
    this.assertObject(identity);
    return identity;
  }

  private get journalPrefix(): string { return `cold-publish-${this.storeId}-`; }

  private async recordPublication(journal: string, key: string, inode: string): Promise<void> {
    const pending = journal + ".pending";
    const file = await open(pending, "wx", 0o600);
    try {
      try {
        await file.writeFile(JSON.stringify({ key, inode }));
        await file.sync();
      } finally { await file.close(); }
      await rename(pending, journal);
      await syncColdDirectory(this.stateDirectory);
    } finally { await this.removeIfPresent(pending); }
  }

  private async removeIfPresent(path: string): Promise<void> {
    try { await unlink(path); }
    catch (error) { if (!codeIs(error, "ENOENT")) throw error; }
  }

  private async recoverPublications(): Promise<void> {
    for (const name of await readdir(this.stateDirectory)) {
      if (!name.startsWith(this.journalPrefix)) continue;
      const id = name.slice(this.journalPrefix.length).replace(/\.pending$/, "");
      if (!uuidPattern.test(id)) throw storeError("unavailable", "Invalid cold storage publication journal name.");
      const journal = join(this.stateDirectory, name);
      if (!name.endsWith(".pending")) {
        await this.verifyIdentity();
        const { key, inode } = JSON.parse((await readSmallFile(journal, 4096, true)).toString("utf8"));
        if (!validKey(key) || typeof inode !== "string" || !/^\d+$/.test(inode)) {
          throw storeError("unavailable", "Invalid cold storage publication journal.");
        }
        const temp = join(this.root, tempPrefix + id);
        const path = await this.objectPath(key);
        const staged = await entry(temp);
        const final = path && await exactEntry(path);
        if (staged) {
          if (!staged.isFile() || staged.dev !== this.rootIdentity.dev ||
              staged.ino.toString() !== inode ||
              (staged.nlink !== 1n && (staged.nlink !== 2n || !final || !sameFile(staged, final)))) {
            throw storeError("uncertain", "Cannot verify a staged cold storage publication.");
          }
          await this.checkRoot();
          await unlink(temp);
        }
        if (path) await syncColdDirectory(dirname(path));
        await syncColdDirectory(this.root);
        await this.verifyIdentity();
      }
      await unlink(journal);
      await syncColdDirectory(this.stateDirectory);
    }
  }

  private async *readBody(key: string, expected: BigIntStats, start: number, bytes: number,
    signal?: AbortSignal): AsyncGenerator<Uint8Array> {
    let file: FileHandle | undefined;
    try {
      await this.verifyIdentity(signal);
      const path = await this.objectPath(key);
      if (!path) throw storeError("unavailable", "Cold storage object disappeared before reading.");
      file = await open(path, readFlags);
      const identity = await file.stat({ bigint: true });
      this.assertObject(identity);
      if (!sameFile(identity, expected) || identity.size !== expected.size) {
        throw storeError("integrity", "Cold storage object changed before reading.");
      }
      for (let count = 0; count < bytes;) {
        signal?.throwIfAborted();
        const buffer = Buffer.allocUnsafe(Math.min(64 * 1024, bytes - count));
        const { bytesRead } = await file.read(buffer, 0, buffer.length, start + count);
        if (!bytesRead) throw storeError("integrity", "Truncated cold storage object.");
        count += bytesRead;
        yield buffer.subarray(0, bytesRead);
      }
      const current = await this.objectIdentity(key);
      if (!current || !sameFile(current, expected) || current.size !== expected.size ||
          current.mtimeNs !== expected.mtimeNs || current.ctimeNs !== expected.ctimeNs) {
        throw storeError("integrity", "Cold storage object changed while reading.");
      }
      await this.verifyIdentity(signal);
    } catch (error) { throw mapStoreError(error); }
    finally { await file?.close().catch(error => { throw mapStoreError(error); }); }
  }

  async get(key: string, range?: ColdObjectRange, signal?: AbortSignal): Promise<ColdObjectRead | null> {
    checkKey(key);
    const end = range && rangeEnd(range);
    return this.run(signal, async () => {
      const identity = await this.objectIdentity(key);
      if (!identity) return null;
      const size = objectBytes(identity);
      if (end !== undefined && end >= size) throw storeError("integrity", "Cold storage byte range exceeds the object.");
      const bytes = range?.length ?? size;
      return { bytes, body: this.readBody(key, identity, range?.offset ?? 0, bytes, signal) };
    });
  }

  async head(key: string, signal?: AbortSignal): Promise<ColdObjectHead | null> {
    checkKey(key);
    return this.run(signal, async () => {
      const identity = await this.objectIdentity(key);
      return identity && { bytes: objectBytes(identity) };
    });
  }

  private async publishWithoutLink(temp: string, path: string, signal?: AbortSignal): Promise<void> {
    const input = await open(temp, readFlags);
    try {
      const output = await open(path, "wx", 0o600);
      try {
        // A crash during exclusive-create fallback can leave a partial object for journal reconciliation.
        const buffer = Buffer.allocUnsafe(64 * 1024);
        for (;;) {
          signal?.throwIfAborted();
          const { bytesRead } = await input.read(buffer);
          if (!bytesRead) break;
          await writeChunk(output, buffer.subarray(0, bytesRead));
        }
        await output.sync();
      } catch (error) {
        try {
          await this.verifyIdentity();
          const current = await entry(path);
          if (!current || !sameFile(current, await output.stat({ bigint: true }))) throw new Error();
          await unlink(path);
          await syncColdDirectory(dirname(path));
        } catch { throw storeError("uncertain", "Cannot reconcile an incomplete cold storage file."); }
        throw error;
      } finally { await output.close(); }
    } finally { await input.close(); }
  }

  async put(key: string, value: ColdObjectPut, signal?: AbortSignal): Promise<void> {
    checkKey(key);
    checkPut(value);
    await this.run(signal, async () => {
      const id = randomUUID();
      const temp = join(this.root, tempPrefix + id);
      const journal = join(this.stateDirectory, this.journalPrefix + id);
      const staged = await open(temp, "wx", 0o600);
      let published = false;
      let recorded = false;
      let path: string | undefined;
      try {
        let inode: string;
        try {
          for await (const chunk of verifiedBody(value, signal)) await writeChunk(staged, chunk);
          await staged.sync();
          inode = (await staged.stat({ bigint: true })).ino.toString();
        } finally { await staged.close(); }
        await this.verifyIdentity(signal);
        await syncColdDirectory(this.root);
        recorded = true;
        await this.recordPublication(journal, key, inode);
        await this.verifyIdentity(signal);
        path = (await this.objectPath(key, true))!;
        try {
          try { await link(temp, path); }
          catch (error) {
            if (!codeIs(error, "ENOTSUP", "EOPNOTSUPP", "ENOSYS", "EPERM")) throw error;
            await this.publishWithoutLink(temp, path, signal);
          }
          published = true;
        } catch (error) {
          if (!codeIs(error, "EEXIST")) throw error;
        }
      } finally {
        try {
          await this.checkRoot();
          await unlink(temp);
          await syncColdDirectory(this.root);
          if (path) await syncColdDirectory(dirname(path));
          if (recorded) {
            await this.removeIfPresent(journal);
            await syncColdDirectory(this.stateDirectory);
          }
        } catch (error) { throw mapStoreError(error, published ? "uncertain" : "unavailable"); }
      }
      // Reopen and verify the bytes because Node cannot guarantee that F_FULLFSYNC succeeded.
      const existing = await this.get(key, undefined, signal);
      if (!existing || existing.bytes !== value.bytes) {
        throw storeError("integrity", "Cold storage publication length differs.");
      }
      if (await digest(existing.body) !== value.sha256) {
        throw storeError("integrity", "Cold storage publication digest differs.");
      }
    });
  }

  async delete(key: string, signal?: AbortSignal): Promise<void> {
    checkKey(key);
    await this.run(signal, async () => {
      const path = await this.objectPath(key);
      if (!path) return;
      const identity = await exactEntry(path);
      if (identity) {
        this.assertObject(identity);
        signal?.throwIfAborted();
        try { await unlink(path); }
        catch (error) { if (!codeIs(error, "ENOENT")) throw mapStoreError(error, "uncertain"); }
        try { await syncColdDirectory(dirname(path)); }
        catch (error) { throw mapStoreError(error, "uncertain"); }
      }
      if (await this.objectIdentity(key)) throw storeError("uncertain", "Cannot confirm cold storage deletion.");
    });
  }

  private async *keys(directory: string, base: string, prefix: string, cursor: string, signal?: AbortSignal): AsyncGenerator<string> {
    const names = await readdir(directory, { withFileTypes: true });
    const sortKey = (name: typeof names[number]) => name.name + (name.isDirectory() ? "/" : "");
    names.sort((a, b) => sortKey(a) < sortKey(b) ? -1 : sortKey(a) > sortKey(b) ? 1 : 0);
    for (const name of names) {
      signal?.throwIfAborted();
      if (name.name.startsWith(tempPrefix) || !base && name.name === markerKey) continue;
      const key = base + name.name;
      const subtree = key + "/";
      const relevant = subtree.startsWith(prefix) || prefix.startsWith(subtree);
      if ((!relevant && !key.startsWith(prefix)) || (cursor >= subtree && !cursor.startsWith(subtree))) continue;
      if (!validKey(key)) throw storeError("integrity", "Invalid key in cold storage directory.");
      const path = join(directory, name.name);
      const identity = await lstat(path, { bigint: true });
      if (identity.isDirectory()) {
        this.assertDirectory(identity);
        if (relevant) yield* this.keys(path, subtree, prefix, cursor, signal);
      } else {
        this.assertObject(identity);
        if (key.startsWith(prefix) && key > cursor) yield key;
      }
    }
  }

  async list(prefix: string, cursor?: string, signal?: AbortSignal): Promise<ColdObjectPage> {
    checkPrefix(prefix);
    if (cursor !== undefined && (!validKey(cursor) || !cursor.startsWith(prefix))) {
      throw storeError("integrity", "Invalid cold storage cursor.");
    }
    return this.run(signal, async () => {
      const keys: string[] = [];
      for await (const key of this.keys(this.root, "", prefix, cursor ?? "", signal)) {
        if (keys.length === pageSize) return { keys, cursor: keys.at(-1)! };
        keys.push(key);
      }
      return { keys, cursor: null };
    });
  }
}
