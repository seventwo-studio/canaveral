import { coldStorageErrors, parseColdArchivePin } from "./contracts.ts";
import type { ColdArchivePin, ColdStore, ColdWorkBinding } from "./contracts.ts";
import { ServiceError } from "../errors.ts";
import { ArchiveJournal, archivePrefix, checkedBinding, deleteKey, failure, inStore, localOperation } from "./archive-io.ts";
import type { ColdArchiveBinding } from "./archive-io.ts";

interface CleanupOptions {
  binding: ColdWorkBinding;
  /** The exclusive per-archive directory shared with the writer. */
  journalDirectory: string;
  signal?: AbortSignal;
}

export interface ColdDeleteOptions extends CleanupOptions {
  store: ColdStore;
  pin: ColdArchivePin;
}

export interface ColdUploadAbortOptions extends CleanupOptions {
  store: ColdStore | null;
  pin: ColdArchivePin | null;
  abortId: string;
  /** Positive proof from the host that no previously initiated PUT can still publish. */
  writesSettled: boolean;
}

export interface ColdArchiveDeletion { archiveDeleted: true; manifestSha256: string }
export interface ColdUploadDisposition { uploadDisposition: "deleted" | "tombstoned"; prefix: string }

type Retirement = {
  kind: "delete" | "abort";
  binding: ColdWorkBinding;
  manifestSha256: string | null;
  abortId?: string;
};

const MAX_PAGE_BYTES = 8 * 1024 ** 2;
interface SealedKeys { pages: number; manifestPresent: boolean }

function retire(journal: ArchiveJournal, options: CleanupOptions, manifestSha256: string | null,
  abortId?: string): Retirement {
  const identity = checkedBinding(options.binding);
  const upload = journal.read<{ binding: ColdArchiveBinding }>("upload.json", 64 * 1024 ** 2);
  const uploaded = journal.read<{ archive: ColdArchivePin }>("uploaded.json");
  if ((upload && JSON.stringify(upload.binding) !== JSON.stringify(identity)) ||
      (uploaded && manifestSha256 !== null && uploaded.archive.manifestSha256 !== manifestSha256)) {
    throw failure("uncertain", "Cold archive retirement differs from its upload journal.");
  }
  const { requestId, generation, assignmentSha256 } = options.binding;
  const record: Retirement = {
    kind: abortId === undefined ? "delete" : "abort",
    binding: { ...identity, requestId, generation, assignmentSha256 },
    manifestSha256,
    ...(abortId === undefined ? {} : { abortId }),
  };
  const existing = journal.read<Retirement>("retired.json");
  if (!existing) journal.write("retired.json", record);
  else if (JSON.stringify(existing) !== JSON.stringify(record)) throw failure("uncertain", "Cold archive retirement binding differs.");
  return record;
}

function prefixKey(prefix: string, key: string): boolean {
  if (typeof key !== "string" || !key.startsWith(prefix)) return false;
  const suffix = key.slice(prefix.length);
  return suffix.length > 0 && suffix.split("/").every(part =>
    part.length > 0 && part !== "." && part !== ".." && !/[\\\x00-\x1f\x7f]/.test(part));
}

async function walkKeys(store: ColdStore, binding: ColdWorkBinding, prefix: string, signal: AbortSignal | undefined,
  visit: (keys: string[]) => void): Promise<void> {
  const cursors = new Set<string>();
  let cursor: string | undefined;
  do {
    const page = await inStore(store, binding, signal, () => store.list(prefix, cursor, signal));
    if (page.keys.some(key => !prefixKey(prefix, key))) throw failure("uncertain", "Cold archive listing is outside its namespace.");
    visit(page.keys);
    if (page.cursor === null) break;
    if (typeof page.cursor !== "string" || cursors.has(page.cursor)) {
      throw failure("uncertain", "Cold archive listing did not provide a complete traversal.");
    }
    cursors.add(page.cursor);
    cursor = page.cursor;
  } while (true);
}

async function sealKeys(store: ColdStore, binding: ColdWorkBinding, prefix: string, journal: ArchiveJournal,
  signal?: AbortSignal): Promise<SealedKeys> {
  const manifestKey = prefix + "manifest.json";
  const seal = { pages: 0, manifestPresent: false };
  await walkKeys(store, binding, prefix, signal, keys => {
    if (keys.includes(manifestKey)) seal.manifestPresent = true;
    const data = keys.filter(key => key !== manifestKey);
    if (!data.length) return;
    const value = { keys: data };
    if (Buffer.byteLength(JSON.stringify(value)) > MAX_PAGE_BYTES) {
      throw failure("uncertain", "Cold store listing page exceeds the journal limit.");
    }
    journal.write(`delete-page-${seal.pages++}.json`, value);
  });
  journal.write("delete-keys.json", seal);
  return seal;
}

async function erase(store: ColdStore, binding: ColdWorkBinding, prefix: string, journal: ArchiveJournal,
  signal?: AbortSignal): Promise<void> {
  const seal = journal.read<SealedKeys>("delete-keys.json") ?? await sealKeys(store, binding, prefix, journal, signal);
  const manifestKey = prefix + "manifest.json";
  if (!Number.isSafeInteger(seal.pages) || seal.pages < 0 || typeof seal.manifestPresent !== "boolean") {
    throw failure("uncertain", "Invalid cold archive deletion seal.");
  }
  for (let index = 0; index < seal.pages; index++) {
    const page = journal.read<{ keys: string[] }>(`delete-page-${index}.json`, MAX_PAGE_BYTES);
    if (!page || !Array.isArray(page.keys) || page.keys.some(key => key === manifestKey || !prefixKey(prefix, key))) {
      throw failure("uncertain", "Invalid page in cold archive deletion journal.");
    }
    for (const key of page.keys) await deleteKey(store, binding, key, signal);
  }
  if (seal.manifestPresent) await deleteKey(store, binding, manifestKey, signal);
  let empty = true;
  await walkKeys(store, binding, prefix, signal, keys => { if (keys.length) empty = false; });
  if (!empty) throw failure("uncertain", "Cold archive namespace is not empty after sealed deletion.");
}

/** Run only under an exclusive archive fence and a controller deletion directive. */
export function deleteColdArchive(options: ColdDeleteOptions): Promise<ColdArchiveDeletion> {
  return localOperation(options.signal, false, async () => {
    const { store, binding, signal } = options;
    const prefix = archivePrefix(binding);
    const { manifestSha256 } = parseColdArchivePin(options.pin, true);
    const journal = new ArchiveJournal(options.journalDirectory, signal);
    const intent = retire(journal, options, manifestSha256);
    if (!journal.read("deleted.json")) {
      await erase(store, intent.binding, prefix, journal, signal);
      journal.write("deleted.json", { archiveDeleted: true });
    }
    return { archiveDeleted: true, manifestSha256 };
  });
}

/** Run after excluding the writer and verifying intact local custody. The host records fence release separately. */
export function abortColdUpload(options: ColdUploadAbortOptions): Promise<ColdUploadDisposition> {
  return localOperation(options.signal, false, async () => {
    const { store, binding, signal } = options;
    const prefix = archivePrefix(binding);
    const manifestSha256 = options.pin === null ? null : parseColdArchivePin(options.pin, true).manifestSha256;
    const journal = new ArchiveJournal(options.journalDirectory, signal);
    const intent = retire(journal, options, manifestSha256, options.abortId);
    const saved = journal.read<ColdUploadDisposition>("aborted.json");
    if (saved) return saved;
    let uploadDisposition: ColdUploadDisposition["uploadDisposition"] = "tombstoned";
    if (store && options.writesSettled) {
      try {
        await erase(store, intent.binding, prefix, journal, signal);
        uploadDisposition = "deleted";
      } catch (error) {
        signal?.throwIfAborted();
        if (!(error instanceof ServiceError) || error.code !== coldStorageErrors.unavailable.code) throw error;
      }
    }
    const result = { uploadDisposition, prefix };
    journal.write("aborted.json", result);
    return result;
  });
}
