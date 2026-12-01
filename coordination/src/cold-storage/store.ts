import { randomBytes, randomUUID } from "node:crypto";
import { open, readdir, unlink } from "node:fs/promises";
import { join } from "node:path";
import { parseColdStoreConfig } from "../protocol/cold-storage.ts";
import type { ColdObjectPut, ColdStore, ColdStoreConfig } from "../protocol/cold-storage.ts";
import { DirectoryColdStore } from "./directory-store.ts";
import type { ProbeStore } from "./directory-store.ts";
import { S3ColdStore } from "./s3-store.ts";
import { digest, mapStoreError, storeError, syncColdDirectory, uuidPattern } from "./store-common.ts";

export interface ColdStoreContext {
  hostId: string;
  /** An existing private, persistent host state directory. */
  stateDirectory: string;
  workingStorage: string;
  /** Device comparison seam for portable directory tests. */
  sameDevice?: (root: bigint, working: bigint) => boolean;
}

async function probe(store: ProbeStore, context: ColdStoreContext, signal?: AbortSignal): Promise<void> {
  const { hostId, stateDirectory } = context;
  const prefix = `canaveral-cold/v1/probes/${hostId}/`;
  const journalPrefix = `cold-probe-${store.storeId}-${hostId}-`;
  async function cleanup(id: string): Promise<void> {
    signal?.throwIfAborted();
    await store.delete(prefix + id, signal);
    await unlink(join(stateDirectory, journalPrefix + id));
    await syncColdDirectory(stateDirectory);
  }

  for (const name of await readdir(stateDirectory)) {
    if (!name.startsWith(journalPrefix)) continue;
    const id = name.slice(journalPrefix.length);
    if (!uuidPattern.test(id)) throw storeError("unavailable", "Invalid cold storage probe journal.");
    await cleanup(id);
  }

  signal?.throwIfAborted();
  const id = randomUUID();
  const key = prefix + id;
  // The filename records the probe key and store identity in one exclusive create.
  const journal = await open(join(stateDirectory, journalPrefix + id), "wx", 0o600);
  try { await journal.sync(); } finally { await journal.close(); }
  await syncColdDirectory(stateDirectory);
  const bytes = randomBytes(32);
  const body = async function* () { yield bytes; };
  const sha256 = await digest(body());
  await store.put(key, { bytes: bytes.length, sha256, body: body() }, signal);
  const read = await store.get(key, undefined, signal);
  if (!read) throw storeError("integrity", "Cold storage probe disappeared.");
  const actual = await digest(read.body);
  if (read.bytes !== bytes.length || actual !== sha256) throw storeError("integrity", "Cold storage probe verification failed.");
  await cleanup(id);
}

export type OpenedColdStore = ColdStore & {
  close?: () => Promise<void>;
  reconcileWrite?: (key: string, value: Pick<ColdObjectPut, "bytes" | "sha256">, signal?: AbortSignal) => Promise<void>;
  settleWrites?: (signal: AbortSignal, prefix: string) => Promise<void>;
};

export async function openColdStore(config: ColdStoreConfig, context: ColdStoreContext): Promise<OpenedColdStore> {
  try {
    config = parseColdStoreConfig(config);
    context = { ...context };
    if (!uuidPattern.test(context.hostId)) throw storeError("unavailable", "Invalid cold storage probe host.");
    if (config.kind === "directory") {
      return await DirectoryColdStore.open(config, context.workingStorage, context.stateDirectory,
        (store, signal) => probe(store, context, signal), context.sameDevice);
    }
    let pending = Promise.resolve();
    const preflight: ColdStore["preflight"] = signal => {
      const next = pending.then(() => probe(store, context, signal)).catch(error => { throw mapStoreError(error); });
      pending = next.catch(() => {});
      return next;
    };
    const store = new S3ColdStore(config, context.stateDirectory, preflight);
    return store;
  } catch (error) { throw mapStoreError(error); }
}
