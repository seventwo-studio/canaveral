import { coldStorageErrors, parseColdArchivePin, parseColdStoreKey } from "../protocol/cold-storage.ts";
import type { ColdArchivePin, ColdStore, ColdWorkBinding } from "../protocol/cold-storage.ts";
import { ServiceError } from "../errors.ts";
import { ArchiveJournal, archivePrefix, checkedBinding, deleteKey, failure, inStore, journalOperation } from "./archive-io.ts";
import type { ColdArchiveBinding } from "./archive-io.ts";
import { verifyColdSources } from "./archive-writer.ts";
import type { ColdPinnedSource } from "./archive-writer.ts";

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

function retirement(journal: ArchiveJournal, options: CleanupOptions, manifestSha256: string | null, abortId?: string) {
  const identity = checkedBinding(options.binding);
  const upload = journal.read<{ binding: ColdArchiveBinding; sources: ColdPinnedSource[] }>("upload.json", 64 * 1024 ** 2);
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
  if (existing && JSON.stringify(existing) !== JSON.stringify(record)) throw failure("uncertain", "Cold archive retirement binding differs.");
  return { record, existing, upload, uploaded };
}

function prefixKey(prefix: string, key: string): boolean {
  try { return parseColdStoreKey(key).startsWith(prefix); }
  catch { return false; }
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
  signal: AbortSignal | undefined, previous?: SealedKeys): Promise<SealedKeys | undefined> {
  const manifestKey = prefix + "manifest.json";
  const seal = { pages: previous?.pages ?? 0, manifestPresent: false };
  let found = false;
  await walkKeys(store, binding, prefix, signal, keys => {
    if (keys.length) found = true;
    if (keys.includes(manifestKey)) seal.manifestPresent = true;
    const data = keys.filter(key => key !== manifestKey);
    if (!data.length) return;
    const value = { keys: data };
    if (Buffer.byteLength(JSON.stringify(value)) > MAX_PAGE_BYTES) {
      throw failure("uncertain", "Cold store listing page exceeds the journal limit.");
    }
    journal.write(`delete-page-${seal.pages++}.json`, value);
  });
  if (previous && !found) return undefined;
  journal.write("delete-keys.json", seal);
  return seal;
}

async function erase(store: ColdStore, binding: ColdWorkBinding, prefix: string, journal: ArchiveJournal,
  signal?: AbortSignal): Promise<void> {
  let seal = journal.read<SealedKeys>("delete-keys.json") ?? await sealKeys(store, binding, prefix, journal, signal);
  const manifestKey = prefix + "manifest.json";
  if (!seal || !Number.isSafeInteger(seal.pages) || seal.pages < 0 || typeof seal.manifestPresent !== "boolean") {
    throw failure("uncertain", "Invalid cold archive deletion seal.");
  }
  // On replay, start from the first sealed page. Confirmed absences make old
  // pages safe to replay. New rounds append pages before deleting their keys.
  let index = 0;
  for (let round = 0; round < 3; round++) {
    for (; index < seal.pages; index++) {
      const page = journal.read<{ keys: string[] }>(`delete-page-${index}.json`, MAX_PAGE_BYTES);
      if (!page || !Array.isArray(page.keys) || page.keys.some(key => key === manifestKey || !prefixKey(prefix, key))) {
        throw failure("uncertain", "Invalid page in cold archive deletion journal.");
      }
      for (const key of page.keys) await deleteKey(store, binding, key, signal);
    }
    if (seal.manifestPresent) await deleteKey(store, binding, manifestKey, signal);
    seal = await sealKeys(store, binding, prefix, journal, signal, seal);
    if (!seal) return;
  }
  throw failure("uncertain", "Cold archive namespace is not empty after sealed deletion.");
}

/** Run only under an exclusive archive fence and a controller deletion directive. */
export function deleteColdArchive(options: ColdDeleteOptions): Promise<ColdArchiveDeletion> {
  return journalOperation(options.journalDirectory, options.signal, false, async () => {
    const { store, binding, signal } = options;
    const prefix = archivePrefix(binding);
    const { manifestSha256 } = parseColdArchivePin(options.pin, true);
    const journal = new ArchiveJournal(options.journalDirectory, signal);
    const { record, existing } = retirement(journal, options, manifestSha256);
    if (!existing) journal.write("retired.json", record);
    if (!journal.read("deleted.json")) {
      await erase(store, record.binding, prefix, journal, signal);
      journal.write("deleted.json", { archiveDeleted: true });
    }
    return { archiveDeleted: true, manifestSha256 };
  });
}

/** Run after excluding the writer and verifying intact local custody. The host records fence release separately. */
export function abortColdUpload(options: ColdUploadAbortOptions): Promise<ColdUploadDisposition> {
  return journalOperation(options.journalDirectory, options.signal, false, async () => {
    const { store, binding, signal } = options;
    const prefix = archivePrefix(binding);
    const manifestSha256 = options.pin === null ? null : parseColdArchivePin(options.pin, true).manifestSha256;
    const journal = new ArchiveJournal(options.journalDirectory, signal);
    const { record, existing, upload, uploaded } = retirement(journal, options, manifestSha256, options.abortId);
    const saved = journal.read<ColdUploadDisposition>("aborted.json");
    if (saved) return saved;
    let uploadDisposition: ColdUploadDisposition["uploadDisposition"] = "tombstoned";
    let canDelete = store !== null && options.writesSettled && (upload !== undefined || uploaded === undefined);
    if (canDelete && upload) {
      if (!Array.isArray(upload.sources) || !upload.sources.length) throw failure("uncertain", "Cold upload source pins are missing.");
      try {
        await verifyColdSources(upload.sources, signal);
      } catch (error) {
        signal?.throwIfAborted();
        if (!(error instanceof ServiceError) || error.code !== coldStorageErrors.sourceLayout.code) throw error;
        canDelete = false;
      }
    }
    if (!existing) journal.write("retired.json", record);
    if (store && canDelete) {
      try {
        await erase(store, record.binding, prefix, journal, signal);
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
