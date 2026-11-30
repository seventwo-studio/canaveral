import { mkdirSync, readdirSync, renameSync } from "node:fs";
import { dirname, join } from "node:path";
import { assignmentFingerprint, present, privateDirectory, StateLock, syncDirectory } from "../runtime-process.ts";
import type { RecordValue } from "../runtime-process.ts";
import { AppleProvider } from "../providers/apple.ts";
import { appleColdSources, coldDirectory, coldOwner, requireAppleCold, validateAppleColdManifest, validateAppleColdPayload } from "../providers/apple-cold.ts";
import type { AppleColdIdentity, AppleColdPaths, AppleColdRoot } from "../providers/apple-cold.ts";
import { object } from "../errors.ts";
import { abortColdUpload, archivePrefix, deleteColdArchive, readColdArchiveManifest, stageColdArchive, verifyColdArchive, verifyColdSources, writeColdArchive } from "./archive.ts";
import type { ColdPinnedSource, ColdStagingResult } from "./archive.ts";
import { ArchiveJournal, failure } from "./archive-io.ts";
import type { ColdStore, ColdWorkBinding, ColdWorkTask } from "./contracts.ts";

export interface ColdHostTarget {
  provider: AppleProvider;
  machine: RecordValue;
  image: RecordValue;
  paths: AppleColdPaths;
}

type RootKey = keyof AppleColdPaths;
const roots: RootKey[] = ["storage", "assignment"];
const marker = { storage: "canaveral-owner.json", assignment: "assignment.json" };

interface RemovalRoot extends AppleColdRoot {
  phase: "planned" | "moving" | "erasing" | "absent";
}
type Removal = Record<RootKey, RemovalRoot>;
interface StageRoot {
  parent: AppleColdIdentity;
  directory?: AppleColdIdentity;
  phase: "creating" | "staged" | "publishing" | "published" | "erasing";
}
type Staging = Partial<Record<RootKey, StageRoot>>;

function equalIdentity(path: string, pin: AppleColdIdentity): void {
  const identity = coldDirectory(path);
  if (identity.dev !== pin.dev || identity.ino !== pin.ino) throw failure("uncertain", "Cold directory identity changed.");
}

function verifyPaths(paths: AppleColdPaths): void {
  if (dirname(paths.storage) === dirname(paths.assignment)) throw failure("uncertain", "Cold payload roots must be distinct.");
  for (const key of roots) coldDirectory(dirname(paths[key]));
}

export function workBinding(task: ColdWorkBinding): ColdWorkBinding {
  const { machineId, hostId, requestId, generation, archiveId, storeId, assignmentSha256 } = task;
  return { machineId, hostId, requestId, generation, archiveId, storeId, assignmentSha256 };
}

function stagePath(path: string, task: ColdWorkTask): string {
  return join(dirname(path), `.cold-restore-${task.machineId}-${task.generation}`);
}

function quarantinePath(path: string, task: ColdWorkTask): string {
  return join(dirname(path), `.removing-${task.machineId}-${task.requestId}`);
}

export class ColdHostWork {
  constructor(readonly task: ColdWorkTask, readonly target: ColdHostTarget, readonly journal: ArchiveJournal,
    readonly store: (ColdStore & { settleWrites?: (signal: AbortSignal) => Promise<void> }) | undefined, readonly signal: AbortSignal, readonly version: string,
    private readonly archiveVerification?: { current(): boolean; verified(): void }) {}

  private get archiveDirectory(): string { return join(dirname(this.journal.directory), `archive-${this.task.archiveId}`); }
  private needStore(): ColdStore {
    if (!this.store || this.store.storeId !== this.task.storeId) throw failure("unavailable", "Matching cold store preflight is required.");
    return this.store;
  }

  async run(): Promise<RecordValue> {
    const { task, target, signal } = this;
    const abort = task.phase === "park-abort" || task.phase === "restore-abort";
    requireAppleCold(target.machine, target.image);
    if (!abort && assignmentFingerprint(target.machine) !== task.assignmentSha256) {
      throw failure("assignment", "Cold task assignment fingerprint differs.");
    }
    const lock = new StateLock(join(dirname(this.journal.directory), "work.sqlite"));
    try {
      signal.throwIfAborted();
      verifyPaths(target.paths);
      switch (task.phase) {
        case "park-upload": return await this.upload(task);
        case "park-remove": return await this.remove(task);
        case "park-abort": return await this.abortPark(task);
        case "restore-publish": return await this.publish(task);
        case "restore-abort": return await this.abortRestore(task);
        case "restore-delete":
        case "parked-delete": return await this.deleteArchive(task);
      }
    } finally { lock.close(); }
  }

  private async upload(task: Extract<ColdWorkTask, { phase: "park-upload" }>): Promise<RecordValue> {
    const { target: { provider, machine, image, paths }, signal, journal } = this;
    const template = object(machine.template);
    if (task.machine.template.id !== template.id || task.machine.template.revision !== template.revision ||
        task.machine.template.arch !== template.arch || task.machine.diskGiB !== object(machine.resources).diskGiB) {
      throw failure("assignment", "Cold archive metadata differs from the assignment.");
    }
    const store = this.needStore();
    return provider.withColdStop(machine, image, paths, signal, async sources => {
      const result = await writeColdArchive({ store, binding: task, machine: task.machine, sources,
        journalDirectory: this.archiveDirectory, producerVersion: this.version, signal });
      if (JSON.stringify(appleColdSources(paths, task.machineId)) !== JSON.stringify(sources)) {
        throw failure("sourceLayout", "Apple archive source file set changed while uploading.");
      }
      journal.write("source.json", { sources: result.sources, parents: {
        storage: coldDirectory(dirname(paths.storage)), assignment: coldDirectory(dirname(paths.assignment)),
      } });
      return { archive: result.archive, readBackVerified: true };
    });
  }

  private async remove(task: Extract<ColdWorkTask, { phase: "park-remove" }>): Promise<RecordValue> {
    const { target: { provider, machine, image, paths }, signal, journal } = this;
    const store = this.needStore();
    if (this.archiveVerification?.current()) {
      // Recheck the store identity and exact manifest without rereading every chunk.
      await readColdArchiveManifest(store, task, task.archive, signal);
    } else {
      await verifyColdArchive(store, task, task.archive, signal);
      this.archiveVerification?.verified();
    }
    const proof = { manifestSha256: task.archive.manifestSha256, storageRemoved: true };
    const source = journal.read<{ sources: ColdPinnedSource[]; parents: Record<RootKey, AppleColdIdentity> }>("source.json");
    if (!source) throw failure("uncertain", "Cold removal lacks pinned source evidence.");
    for (const key of roots) equalIdentity(dirname(paths[key]), source.parents[key]);
    const exists = roots.map(key => present(paths[key]));
    const quarantines = roots.map(key => present(quarantinePath(paths[key], task)));
    if (!exists.some(Boolean) && !quarantines.some(Boolean)) {
      for (const key of roots) syncDirectory(dirname(paths[key]));
      signal.throwIfAborted();
      return proof;
    }
    let removal = journal.read<Removal>("removal.json");
    if (!removal) {
      if (quarantines.some(Boolean)) {
        throw failure("uncertain", "An unowned cold removal quarantine occupies the destination.");
      }
      if (!exists.every(Boolean)) throw failure("uncertain", "A cold payload disappeared without removal evidence.");
      await provider.withColdStop(machine, image, paths, signal, async sources => {
        if (sources.length !== source.sources.length ||
            sources.some((file, i) => file.path !== source.sources[i]?.path || file.sourcePath !== source.sources[i]?.sourcePath)) {
          throw failure("sourceLayout", "Apple payload file set differs from the pinned source.");
        }
        await verifyColdSources(source.sources, signal);
        const pin = (key: RootKey): RemovalRoot => ({
          parent: coldDirectory(dirname(paths[key])), directory: coldDirectory(paths[key]),
          marker: coldOwner(join(paths[key], marker[key])), phase: "planned",
        });
        removal = { storage: pin("storage"), assignment: pin("assignment") };
        journal.write("removal.json", removal);
        await this.quarantine(task, removal);
      });
    } else if (present(paths.storage)) {
      // A crash before storage quarantine must reacquire the original stop locks.
      if (!present(paths.assignment)) throw failure("uncertain", "Pinned removal source is incomplete.");
      const pending = removal;
      await provider.withColdStop(machine, image, paths, signal, async sources => {
        if (sources.length !== source.sources.length || sources.some((file, i) => file.path !== source.sources[i]?.path)) {
          throw failure("sourceLayout", "Apple removal source differs from the pinned archive.");
        }
        await verifyColdSources(source.sources, signal);
        await this.quarantine(task, pending);
      });
    } else {
      const pending = removal;
      if (present(paths.assignment)) {
        equalIdentity(paths.assignment, pending.assignment.directory);
        const quarantined = quarantinePath(paths.storage, task);
        equalIdentity(quarantined, pending.storage.directory);
        await provider.withColdLocks({ storage: quarantined, assignment: paths.assignment }, task.machineId, signal, async () => {
          await verifyColdSources(source.sources.filter(file => file.path.startsWith("assignment/")), signal);
          await this.quarantine(task, pending);
        });
      } else await this.quarantine(task, pending);
    }
    if (!removal) throw failure("uncertain", "Cold removal lacks a quarantine journal.");
    for (const key of roots) {
      const item = removal[key], quarantine = quarantinePath(paths[key], task);
      equalIdentity(dirname(paths[key]), item.parent);
      if (present(paths[key])) throw failure("uncertain", "Removed cold payload reappeared.");
      if (present(quarantine)) {
        if (item.phase !== "erasing") throw failure("uncertain", "Cold erasure has no matching intent.");
        equalIdentity(quarantine, item.directory);
        await provider.coldRemove(quarantine, { ...item, marker: "" }, signal);
      }
      syncDirectory(dirname(paths[key]));
      item.phase = "absent";
      journal.write("removal.json", removal);
    }
    return proof;
  }

  private async quarantine(task: ColdWorkTask, removal: Removal): Promise<void> {
    const { target: { provider, paths }, signal, journal } = this;
    for (const key of roots) {
      const live = paths[key], quarantine = quarantinePath(live, task), item = removal[key];
      equalIdentity(dirname(live), item.parent);
      if (present(live)) {
        if (present(quarantine) || !["planned", "moving"].includes(item.phase)) throw failure("uncertain", "Cold quarantine destination conflicts.");
        equalIdentity(live, item.directory);
        item.phase = "moving";
        journal.write("removal.json", removal);
        await provider.coldRemove(live, item, signal, quarantine, key === "assignment");
      }
      if (present(quarantine)) {
        if (item.phase === "planned" || item.phase === "absent") throw failure("uncertain", "Cold quarantine has no matching move intent.");
        equalIdentity(quarantine, item.directory);
        if (item.phase === "moving" && coldOwner(join(quarantine, marker[key])) !== item.marker) {
          throw failure("assignment", "Quarantined cold ownership differs.");
        }
        syncDirectory(dirname(live));
        item.phase = "erasing";
        journal.write("removal.json", removal);
      } else if (!["erasing", "absent"].includes(item.phase)) {
        throw failure("uncertain", "Cold quarantine is missing after an unproven move.");
      }
    }
  }

  private async abortPark(task: Extract<ColdWorkTask, { phase: "park-abort" }>): Promise<RecordValue> {
    const { target: { provider, machine, image, paths }, signal, journal } = this;
    if (journal.read("removal.json")) throw failure("abortTooLate", "Cold quarantine intent already exists.");
    return provider.withColdStop(machine, image, paths, signal, async sources => {
      const saved = journal.read<{ sources: ColdPinnedSource[] }>("source.json");
      const untouched = !present(this.archiveDirectory);
      let unchanged = !saved || saved.sources.length === sources.length;
      if (saved && unchanged) {
        try { await verifyColdSources(saved.sources, signal); }
        catch { signal.throwIfAborted(); unchanged = false; }
      }
      // Host work is serialized per machine. The directory queue additionally proves
      // any filesystem call abandoned when the writer was cancelled has left its slot.
      let writesSettled = untouched || !!saved;
      const store = unchanged ? this.store : undefined;
      if (!writesSettled && store?.settleWrites) {
        try {
          await store.settleWrites(AbortSignal.any([signal, AbortSignal.timeout(60_000)]));
          writesSettled = true;
        } catch { signal.throwIfAborted(); }
      }
      const result = await abortColdUpload({ store: store ?? null, writesSettled, binding: task,
        journalDirectory: this.archiveDirectory, pin: task.archive, abortId: task.abortId, signal });
      return { localStorageVerified: true, fenceReleased: true, uploadDisposition: result.uploadDisposition };
    }, true);
  }

  private stageRoots(task: ColdWorkTask, staging: Staging): Record<RootKey, string> {
    const { journal, signal, target: { paths } } = this;
    const stages = { storage: stagePath(paths.storage, task), assignment: stagePath(paths.assignment, task) };
    for (const key of roots) {
      const stage = stages[key], parent = dirname(stage);
      signal.throwIfAborted();
      let item = staging[key];
      if (!item) {
        if (present(stage)) throw failure("uncertain", "Restore staging destination is occupied.");
        item = staging[key] = { phase: "creating", parent: coldDirectory(parent) };
        journal.write("staging.json", staging);
      }
      equalIdentity(parent, item.parent);
      if (item.directory) equalIdentity(stage, item.directory);
      else {
        // The empty private name was reserved before mkdir under the assignment fence.
        if (!present(stage)) mkdirSync(stage, { mode: 0o700 });
        const identity = coldDirectory(stage);
        if (readdirSync(stage).length) throw failure("uncertain", "Unpinned restore staging contains unexpected entries.");
        syncDirectory(parent);
        item.directory = identity;
        item.phase = "staged";
        journal.write("staging.json", staging);
      }
    }
    return stages;
  }

  private publication(task: ColdWorkTask, staging: Staging, key: RootKey): boolean {
    const live = this.target.paths[key], stage = stagePath(live, task), item = staging[key];
    if (!item) return false;
    equalIdentity(dirname(live), item.parent);
    if (item.phase !== "publishing" && item.phase !== "published") return false;
    if (!item.directory) throw failure("uncertain", "Restore publication lacks a directory identity.");
    if (!present(live) && present(stage) && item.phase === "publishing") {
      equalIdentity(stage, item.directory);
      return false;
    }
    if (!present(live) || present(stage)) throw failure("uncertain", "Restore publish outcome is ambiguous.");
    equalIdentity(live, item.directory);
    return true;
  }

  private async publish(task: Extract<ColdWorkTask, { phase: "restore-publish" }>): Promise<RecordValue> {
    const { journal, signal, target: { provider, machine, image, paths } } = this;
    const staging = journal.read<Staging>("staging.json") ?? {};
    const published = roots.map(key => this.publication(task, staging, key));
    for (const [index, key] of roots.entries()) {
      if (!published[index] && present(paths[key])) throw failure("uncertain", "Restore publication destination is occupied.");
    }

    let verified = journal.read<Pick<ColdStagingResult, "files">>("verified-staging.json")?.files;
    if (!verified) {
      if (published.some(Boolean)) throw failure("uncertain", "Published restore lacks verified staging evidence.");
      const store = this.needStore();
      const manifest = await readColdArchiveManifest(store, task, task.archive, signal);
      try { validateAppleColdManifest(manifest); }
      catch { throw failure("integrity", "Apple archive contains an unsupported file layout."); }
      const stages = this.stageRoots(task, staging);
      const nativeStage = join(stages.storage, task.machineId.toUpperCase());
      if (!present(nativeStage)) {
        signal.throwIfAborted();
        mkdirSync(nativeStage, { mode: 0o700 });
        syncDirectory(stages.storage);
      }
      const archive = await stageColdArchive({ store, binding: task, pin: task.archive, signal,
        journalDirectory: join(this.journal.directory, "stage"),
        stagingDirectories: { storage: stages.storage, "storage/native": nativeStage, assignment: stages.assignment } });
      await validateAppleColdPayload(machine, image, stages, paths.storage, signal);
      verified = archive.files;
      journal.write("verified-staging.json", { files: verified });
    }
    await this.verifyRestoredFiles(task, verified, published);
    for (const [index, key] of roots.entries()) {
      const item = staging[key], live = paths[key], stage = stagePath(live, task);
      if (!item?.directory) throw failure("uncertain", "Verified staging directory is unpinned.");
      signal.throwIfAborted();
      equalIdentity(dirname(live), item.parent);
      if (!published[index]) {
        equalIdentity(stage, item.directory);
        item.phase = "publishing";
        journal.write("staging.json", staging);
        if (present(live)) throw failure("uncertain", "Restore destination appeared before publication.");
        renameSync(stage, live);
      }
      equalIdentity(live, item.directory);
      syncDirectory(dirname(live));
      item.phase = "published";
      journal.write("staging.json", staging);
    }
    return provider.withColdStop(machine, image, paths, signal, async () => ({
      manifestSha256: task.archive.manifestSha256, storagePublished: true, executionStopped: true,
    }), false, true);
  }

  private async verifyRestoredFiles(task: ColdWorkTask, files: ColdStagingResult["files"], published: boolean[]): Promise<void> {
    const { target: { paths }, signal } = this;
    const sources = files.map(file => {
      const [root, sub, leaf] = file.path.split("/");
      const key: RootKey = root === "storage" ? "storage" : "assignment";
      const directory = published[roots.indexOf(key)] ? paths[key] : stagePath(paths[key], task);
      return { path: file.path, sourcePath: leaf ? join(directory, task.machineId.toUpperCase(), leaf) : join(directory, sub!),
        mode: file.identity.mode, identity: file.identity };
    });
    try { await verifyColdSources(sources, signal); }
    catch (error) {
      signal.throwIfAborted();
      throw failure("integrity", "Verified cold restore files changed before receipt.");
    }
  }

  private async abortRestore(task: Extract<ColdWorkTask, { phase: "restore-abort" }>): Promise<RecordValue> {
    const { journal, target: { provider, paths }, signal } = this;
    const staging = journal.read<Staging>("staging.json") ?? {};
    if (roots.map(key => this.publication(task, staging, key)).some(Boolean)) {
      throw failure("abortTooLate", "Cold restore publication has begun.");
    }
    if (roots.some(key => present(paths[key]))) throw failure("uncertain", "Cold restore destination conflicts with abort.");
    for (const key of roots) {
      const stage = stagePath(paths[key], task), item = staging[key];
      signal.throwIfAborted();
      if (!present(stage)) {
        if (item?.directory && item.phase !== "erasing") throw failure("uncertain", "Pinned restore staging disappeared.");
        continue;
      }
      if (!item) throw failure("uncertain", "Unowned cold staging cannot be removed.");
      equalIdentity(dirname(stage), item.parent);
      if (!item.directory) {
        if (item.phase !== "creating" || readdirSync(stage).length) throw failure("uncertain", "Unpinned cold staging cannot be removed.");
        item.directory = coldDirectory(stage);
      }
      equalIdentity(stage, item.directory);
      item.phase = "erasing";
      journal.write("staging.json", staging);
      await provider.coldRemove(stage, { parent: item.parent, directory: item.directory, marker: "" }, signal);
    }
    if (roots.some(key => present(paths[key]) || present(stagePath(paths[key], task)))) throw failure("uncertain", "Restore abort could not prove absence.");
    return { manifestSha256: task.archive.manifestSha256, stagingRemoved: true, nothingPublished: true };
  }

  private async deleteArchive(task: Extract<ColdWorkTask, { phase: "restore-delete" | "parked-delete" }>): Promise<RecordValue> {
    const { journal, signal, target: { provider, machine, image, paths } } = this;
    if (task.phase === "parked-delete") {
      if (roots.some(key => present(paths[key]))) throw failure("uncertain", "Archive deletion needs confirmed absence of the parked payload.");
      return { ...await deleteColdArchive({ store: this.needStore(), binding: task, pin: task.archive,
        journalDirectory: this.archiveDirectory, signal }) };
    }

    const staging = journal.read<Staging>("staging.json");
    const verified = journal.read<Pick<ColdStagingResult, "files">>("verified-staging.json")?.files;
    if (!staging || !verified || !roots.every(key => this.publication(task, staging, key))) {
      throw failure("uncertain", "Archive cleanup requires both verified restored payloads.");
    }
    return provider.withColdStop(machine, image, paths, signal, async () => {
      await this.verifyRestoredFiles(task, verified, [true, true]);
      if (task.abandonId) {
        journal.write("archive-tombstone.json", { ...workBinding(task), abandonId: task.abandonId, prefix: archivePrefix(task),
          manifestSha256: task.archive.manifestSha256 });
        return { manifestSha256: task.archive.manifestSha256, archiveTombstoned: true };
      }
      return { ...await deleteColdArchive({ store: this.needStore(), binding: task, pin: task.archive,
        journalDirectory: this.archiveDirectory, signal }) };
    }, false, true);
  }
}

export function coldWorkJournal(directory: string, task: ColdWorkTask, signal: AbortSignal): ArchiveJournal {
  const operation = join(directory, `generation-${task.generation}`);
  privateDirectory(directory);
  return new ArchiveJournal(operation, signal);
}
