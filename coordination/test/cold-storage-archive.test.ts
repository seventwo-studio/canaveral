import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import fsPromises, { chmod, mkdtemp, mkdir, open, readFile, realpath, readdir, rm, stat, writeFile, link, symlink } from "node:fs/promises";
import type { FileHandle } from "node:fs/promises";
import { syncBuiltinESMExports } from "node:module";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { test } from "node:test";
import type { TestContext } from "node:test";
import { gzipSync } from "node:zlib";
import { ServiceError } from "../src/errors.ts";
import {
  abortColdUpload, archivePrefix, deleteColdArchive, readColdArchiveManifest, stageColdArchive,
  verifyColdArchive, verifyColdSources, writeColdArchive,
} from "../src/cold-storage/archive.ts";
import type { ColdArchiveBinding, ColdUploadOptions } from "../src/cold-storage/archive.ts";
import { ArchiveJournal } from "../src/cold-storage/archive-io.ts";
import {
  COLD_CHUNK_BYTES, COLD_ENCODED_CHUNK_BYTES, COLD_LOGICAL_BYTES, COLD_MANIFEST_BYTES, COLD_MAX_FILES, COLD_MAX_OBJECTS,
  parseColdArchiveManifest,
} from "../src/cold-storage/contracts.ts";
import type {
  ColdArchiveManifest, ColdArchivePin, ColdMachineIdentity, ColdObjectPut, ColdStore, ColdWorkBinding,
} from "../src/cold-storage/contracts.ts";

const uuid = (suffix: string) => "00000000-0000-4000-8000-00000000000" + suffix;
const binding: ColdArchiveBinding = { hostId: uuid("1"), machineId: uuid("2"), archiveId: uuid("3"), storeId: uuid("4") };
const work = (requestId: string): ColdWorkBinding => ({ ...binding, requestId, generation: 1, assignmentSha256: "0".repeat(64) });
const prefix = archivePrefix(binding);
const manifestKey = prefix + "manifest.json";
const objectKey = (ordinal: number) => prefix + "objects/" + ordinal.toString(16).padStart(8, "0");
const machine: ColdMachineIdentity = {
  machineId: binding.machineId, hostId: binding.hostId, ownerId: null, name: "Archive fixture",
  template: { id: "fixture", revision: "1", arch: "arm64" }, diskGiB: 1, assignmentSha256: work(uuid("3")).assignmentSha256,
};
const sha = (bytes: Uint8Array) => createHash("sha256").update(bytes).digest("hex");
const isCode = (code: string) => (error: unknown) => error instanceof ServiceError && error.code === code;
const integrity = isCode("cold_archive_integrity");
const unavailable = isCode("cold_storage_unavailable");
const uncertain = isCode("cold_operation_uncertain");
const sourceLayout = isCode("cold_source_layout_unsupported");

class MemoryStore implements ColdStore {
  readonly storeId = binding.storeId;
  readonly objects = new Map<string, Buffer>();
  readonly calls: { method: string; key?: string }[] = [];
  failAt = 0;
  afterEffect?: (method: string, key: string) => void | Promise<void>;
  beforeGet?: (key: string) => void | Promise<void>;
  shortBody?: string;
  declaredBytes?: number;

  private call(method: string, key?: string): void {
    this.calls.push({ method, ...(key !== undefined ? { key } : {}) });
    if (this.calls.length === this.failAt) throw new Error("Store disconnected before the effect");
  }
  async put(key: string, value: ColdObjectPut): Promise<void> {
    this.call("put", key);
    const chunks: Buffer[] = [];
    for await (const chunk of value.body) chunks.push(Buffer.from(chunk));
    const data = Buffer.concat(chunks);
    assert.equal(data.length, value.bytes);
    assert.equal(sha(data), value.sha256);
    assert.ok(!this.objects.has(key), "PUT cannot replace an existing object");
    this.objects.set(key, data);
    await this.afterEffect?.("put", key);
  }
  async get(key: string) {
    this.call("get", key);
    await this.beforeGet?.(key);
    const bytes = this.objects.get(key);
    if (!bytes) return null;
    const body = key === this.shortBody ? bytes.subarray(0, -1) : bytes;
    return {
      bytes: this.declaredBytes ?? bytes.length,
      body: (async function* () { yield body.subarray(0, 7); yield body.subarray(7); })(),
    };
  }
  async head(key: string) {
    this.call("head", key);
    const bytes = this.objects.get(key);
    return bytes ? { bytes: bytes.length } : null;
  }
  async delete(key: string) {
    this.call("delete", key);
    this.objects.delete(key);
    await this.afterEffect?.("delete", key);
  }
  async list(under: string, cursor?: string) {
    this.call("list", under);
    const keys = [...this.objects.keys()].filter(key => key.startsWith(under)).sort();
    const start = Number(cursor ?? "0");
    return { keys: keys.slice(start, start + 1), cursor: start + 1 < keys.length ? String(start + 1) : null };
  }
  async preflight() {
    this.call("preflight");
  }
}

async function setup(t: TestContext) {
  const root = await mkdtemp(join(await realpath(tmpdir()), "canaveral-archive-"));
  t.after(() => rm(root, { recursive: true, force: true }));
  const source = join(root, "source");
  const staging = join(root, "stage");
  await mkdir(source, { mode: 0o700 });
  await mkdir(staging, { mode: 0o700 });
  const disk = Buffer.concat([Buffer.alloc(4096), Buffer.alloc(8192, 0x41), Buffer.alloc(4096),
    Buffer.alloc(4096, 0x42), Buffer.alloc(8192)]);
  const diskPath = join(source, "disk");
  const metadataPath = join(source, "metadata");
  await writeFile(diskPath, disk);
  await writeFile(metadataPath, "owned");
  await chmod(diskPath, 0o640);
  await chmod(metadataPath, 0o600);
  const store = new MemoryStore();
  const upload: ColdUploadOptions = {
    store, binding, machine, journalDirectory: join(root, "upload"), producerVersion: "0.8.0",
    createdAt: "2026-11-30T00:00:00.000Z", chunkBytes: 4096,
    sources: [
      { path: "storage/native/disk.img", sourcePath: diskPath, mode: 0o640 },
      { path: "assignment/identity", sourcePath: metadataPath },
    ],
  };
  return {
    root, store, upload, disk, diskPath, metadataPath, staging,
    stage: { store, binding, stagingDirectories: { "": staging }, journalDirectory: join(root, "restore") },
  };
}

function manifestFrom(store: MemoryStore): ColdArchiveManifest {
  return JSON.parse(store.objects.get(manifestKey)!.toString()) as ColdArchiveManifest;
}

function installManifest(store: MemoryStore, manifest: ColdArchiveManifest, raw = Buffer.from(JSON.stringify(manifest))): ColdArchivePin {
  store.objects.set(manifestKey, raw);
  return {
    formatVersion: 1, manifestSha256: sha(raw), manifestBytes: raw.length,
    logicalBytes: manifest.files.reduce((n, file) => n + file.logicalBytes, 0),
    archiveBytes: raw.length + manifest.files.flatMap(file => file.objects).reduce((n, entry) => n + entry.storedBytes, 0),
  };
}

test("archive round trip preserves holes, modes, byte pins and deterministic ordering", async t => {
  const f = await setup(t);
  const chunk = 256 * 1024;
  f.upload.chunkBytes = chunk;
  const diskBytes = Buffer.concat([Buffer.alloc(chunk), Buffer.alloc(2 * chunk, 65), Buffer.alloc(chunk),
    Buffer.alloc(chunk, 66), Buffer.alloc(2 * chunk)]);
  await writeFile(f.diskPath, diskBytes);
  const upload = await writeColdArchive(f.upload);
  assert.equal(upload.readBackVerified, true);
  assert.equal(upload.sources.length, 2);
  assert.deepEqual(f.store.calls.filter(call => call.method === "put").map(call => call.key),
    [objectKey(0), objectKey(1), objectKey(2), objectKey(3), manifestKey]);
  const manifest = manifestFrom(f.store);
  assert.deepEqual(manifest.files[1]!.objects.map(entry => entry.offset), [chunk, 2 * chunk, 4 * chunk]);
  const raw = await readFile(join(f.upload.journalDirectory, "manifest.json"));
  assert.deepEqual(raw, f.store.objects.get(manifestKey));
  assert.equal(sha(raw), upload.archive.manifestSha256);
  const fresh = new MemoryStore();
  const second = await writeColdArchive({
    ...f.upload, store: fresh, journalDirectory: join(f.root, "second"), sources: [...f.upload.sources].reverse(),
  });
  assert.deepEqual(upload.archive, second.archive);
  assert.deepEqual(fresh.objects.get(manifestKey), raw);

  const sample = await open(f.diskPath, "r");
  await sample.close();
  const files = Object.getPrototypeOf(sample) as { write: PositionalWrite };
  const write = files.write;
  const writes: [number, number][] = [];
  const patched = t.mock.method(files, "write", async function (this: FileHandle, buffer: Buffer, offset: number, length: number, position: number) {
    const result = await write.call(this, buffer, offset, length, position);
    if (buffer.length === chunk) writes.push([position, result.bytesWritten]);
    return result;
  });
  const result = await stageColdArchive({ ...f.stage, pin: upload.archive });
  patched.mock.restore();
  assert.equal(result.files.length, 2);
  const disk = join(f.staging, "storage/native/disk.img");
  const info = await stat(disk);
  assert.deepEqual(await readFile(disk), diskBytes);
  assert.equal(info.mode & 0o777, 0o640);
  assert.deepEqual(writes, [[chunk, chunk], [2 * chunk, chunk], [4 * chunk, chunk]]);
  assert.equal(await readFile(join(f.staging, "assignment/identity"), "utf8"), "owned");
  assert.equal((await stat(join(f.staging, "assignment/identity"))).mode & 0o777, 0o600);
  assert.deepEqual(await stageColdArchive({ ...f.stage, pin: upload.archive }), result);

  f.store.failAt = f.store.calls.length + 1;
  assert.deepEqual(await writeColdArchive(f.upload), upload);
  await verifyColdSources(upload.sources);
});

type PositionalWrite = (buffer: Buffer, offset: number, length: number, position: number) => ReturnType<FileHandle["write"]>;

test("committed version 1 fixture remains readable using its original manifest pin", async t => {
  const f = await setup(t);
  const directory = new URL("../../../fixtures/cold-storage/v1/", import.meta.url);
  const { binding: fixtureBinding, pin } = JSON.parse(await readFile(new URL("pin.json", directory), "utf8")) as {
    binding: ColdArchiveBinding; pin: ColdArchivePin;
  };
  f.store.objects.set(manifestKey, await readFile(new URL("manifest.json", directory)));
  for (const id of await readdir(new URL("objects/", directory))) {
    f.store.objects.set(prefix + "objects/" + id, await readFile(new URL("objects/" + id, directory)));
  }
  await stageColdArchive({ ...f.stage, binding: fixtureBinding, pin });
  assert.deepEqual(await readFile(join(f.staging, "storage/disk.img")),
    Buffer.concat([Buffer.alloc(8), Buffer.from("abcdefghi"), Buffer.alloc(15)]));
  assert.equal(await readFile(join(f.staging, "assignment/assignment.json"), "utf8"), '{"fixture":"v1"}');
  assert.equal((await stat(join(f.staging, "assignment/assignment.json"))).mode & 0o777, 0o600);
  assert.equal((await stat(join(f.staging, "storage/disk.img"))).mode & 0o777, 0o640);
});

test("a zero-length source has no objects and stages at its pinned mode", async t => {
  const f = await setup(t);
  await writeFile(f.metadataPath, "");
  const { archive: pin } = await writeColdArchive({ ...f.upload, sources: [f.upload.sources[1]!] });
  assert.deepEqual([...f.store.objects.keys()], [manifestKey]);
  const { files } = await stageColdArchive({ ...f.stage, pin });
  const info = await stat(files[0]!.stagingPath);
  assert.equal(info.size, 0);
  assert.equal(info.mode & 0o777, 0o600);
});

test("upload resumes after a crash on either side of every durable upload record", async t => {
  for (const file of ["upload.json", ...[0, 1, 2, 3].map(i => `chunk-${i.toString(16).padStart(8, "0")}.json`),
    "manifest.json", "uploaded.json"]) {
    for (const after of [false, true]) {
      await t.test(`${after ? "after" : "before"} ${file}`, async sub => {
        const f = await setup(sub);
        const write = ArchiveJournal.prototype.write;
        const writeManifest = ArchiveJournal.prototype.writeManifest;
        const patched = file === "manifest.json"
          ? sub.mock.method(ArchiveJournal.prototype, "writeManifest", function (this: ArchiveJournal, bytes: Buffer) {
            if (after) writeManifest.call(this, bytes);
            throw new Error("Journal interrupted");
          })
          : sub.mock.method(ArchiveJournal.prototype, "write", function (this: ArchiveJournal, name: string, value: unknown) {
            if (name !== file || after) write.call(this, name, value);
            if (name === file) throw new Error("Journal interrupted");
          });
        await assert.rejects(writeColdArchive(f.upload), uncertain);
        patched.mock.restore();
        const result = await writeColdArchive(f.upload);
        await verifyColdArchive(f.store, binding, result.archive);
        const puts = f.store.calls.filter(call => call.method === "put");
        assert.equal(puts.length, 5);
      });
    }
  }
});

test("upload reconciles lost PUT replies and replaces changed bytes after removing the manifest", async t => {
  const f = await setup(t);
  f.store.afterEffect = (method, key) => {
    if (method === "put" && key === manifestKey) throw new Error("Manifest PUT reply was lost");
  };
  await assert.rejects(writeColdArchive(f.upload), unavailable);
  delete f.store.afterEffect;
  // Alternate gzip output that still decodes to the same bytes must be replaced
  // if it does not match the stored digest recorded before the PUT.
  const changed = Buffer.from(f.store.objects.get(objectKey(1))!);
  changed[9] = (changed[9]! + 1) & 0xff;
  f.store.objects.set(objectKey(1), changed);
  f.store.calls.length = 0;
  const result = await writeColdArchive(f.upload);
  assert.deepEqual(f.store.calls.filter(call => ["put", "delete"].includes(call.method)), [
    { method: "delete", key: manifestKey }, { method: "delete", key: objectKey(1) },
    { method: "put", key: objectKey(1) }, { method: "put", key: manifestKey },
  ]);
  assert.equal(result.archive.manifestSha256, sha(f.store.objects.get(manifestKey)!));
});

test("upload can resume a lost object PUT reply followed by a failed replacement delete", async t => {
  const f = await setup(t);
  f.store.afterEffect = (_method, key) => {
    if (key === objectKey(0)) throw new Error("Lost effect reply");
  };
  await assert.rejects(writeColdArchive(f.upload), unavailable);
  f.store.objects.set(objectKey(0), Buffer.from("corrupt bytes"));
  await assert.rejects(writeColdArchive(f.upload), unavailable);
  assert.equal(f.store.objects.has(objectKey(0)), false);
  assert.equal(JSON.parse(await readFile(join(f.upload.journalDirectory, "replace-00000000.json"), "utf8")).key, objectKey(0));
  delete f.store.afterEffect;
  const result = await writeColdArchive(f.upload);
  assert.equal(result.readBackVerified, true);
});

test("upload reuses journaled gzip bytes even when local compression would differ", async t => {
  const f = await setup(t);
  f.store.afterEffect = (method, key) => {
    if (method === "put" && key === objectKey(0)) throw new Error("PUT reply was lost");
  };
  await assert.rejects(writeColdArchive(f.upload), unavailable);
  delete f.store.afterEffect;
  const alternate = gzipSync("owned", { level: 9 });
  assert.notDeepEqual(alternate, f.store.objects.get(objectKey(0)));
  f.store.objects.set(objectKey(0), alternate);
  const path = join(f.upload.journalDirectory, "chunk-00000000.json");
  const record = JSON.parse(await readFile(path, "utf8"));
  record.extent.sha256 = sha(alternate);
  record.extent.storedBytes = alternate.length;
  await writeFile(path, JSON.stringify(record));
  f.store.calls.length = 0;
  const { archive } = await writeColdArchive(f.upload);
  const manifest = await verifyColdArchive(f.store, binding, archive);
  assert.equal(manifest.files[0]!.objects[0]!.sha256, sha(alternate));
  assert.ok(f.store.calls.every(call => call.key !== objectKey(0) || call.method === "get"));
});

test("read-back mismatch and source changes prevent upload completion", async t => {
  const f = await setup(t);
  f.store.shortBody = objectKey(1);
  await assert.rejects(writeColdArchive(f.upload), integrity);
  await assert.rejects(readFile(join(f.upload.journalDirectory, "uploaded.json")), { code: "ENOENT" });
  delete f.store.shortBody;
  const again = await writeColdArchive(f.upload);
  assert.equal(again.readBackVerified, true);

  const changed = await setup(t);
  changed.store.afterEffect = async (method, key) => {
    if (method === "put" && key === manifestKey) await writeFile(changed.diskPath, "changed");
  };
  await assert.rejects(writeColdArchive(changed.upload), sourceLayout);
  await assert.rejects(readFile(join(changed.upload.journalDirectory, "uploaded.json")), { code: "ENOENT" });
  await rm(changed.diskPath);
  await assert.rejects(writeColdArchive(changed.upload), sourceLayout);
});

test("upload refuses an expected mode mismatch or an actual group-writable mode before PUT", async t => {
  const f = await setup(t);
  await assert.rejects(writeColdArchive({
    ...f.upload, sources: [{ ...f.upload.sources[0]!, mode: 0o400 }],
  }), sourceLayout);
  await chmod(f.metadataPath, 0o660);
  await assert.rejects(writeColdArchive(f.upload), sourceLayout);
  assert.deepEqual(f.store.calls, []);
});

test("chmod after pinning prevents upload completion and invalidates source pins", async t => {
  const f = await setup(t);
  f.store.afterEffect = async () => { await chmod(f.metadataPath, 0o400); };
  await assert.rejects(writeColdArchive(f.upload), sourceLayout);
  const { sources } = JSON.parse(await readFile(join(f.upload.journalDirectory, "upload.json"), "utf8"));
  await assert.rejects(verifyColdSources(sources), sourceLayout);
  await assert.rejects(readFile(join(f.upload.journalDirectory, "uploaded.json")), { code: "ENOENT" });
});

test("torn or misbound chunk journal entries block resume without store effects", async t => {
  const f = await setup(t);
  f.store.failAt = 1;
  await assert.rejects(writeColdArchive(f.upload), unavailable);
  const name = join(f.upload.journalDirectory, "chunk-00000000.json");
  const original = JSON.parse(await readFile(name, "utf8"));
  for (const bad of ['{"key":', JSON.stringify({ ...original, key: objectKey(1) })]) {
    await writeFile(name, bad);
    await assert.rejects(writeColdArchive(f.upload), uncertain);
    assert.equal(f.store.calls.length, 1);
  }
});

test("source links and unsafe path layouts fail before any archive write", async t => {
  const f = await setup(t);
  const alias = join(f.root, "alias");
  await link(f.diskPath, alias);
  await assert.rejects(writeColdArchive(f.upload), isCode("cold_source_layout_unsupported"));
  await rm(alias);
  await symlink(f.diskPath, alias);
  await assert.rejects(writeColdArchive({
    ...f.upload, sources: [{ ...f.upload.sources[0]!, sourcePath: alias }],
  }), isCode("cold_source_layout_unsupported"));
  await assert.rejects(writeColdArchive({
    ...f.upload, sources: [{ ...f.upload.sources[0]!, path: "storage/../disk" }],
  }), isCode("cold_source_layout_unsupported"));
  assert.deepEqual(f.store.calls, []);
});

test("file, logical size, object and invalid chunk limits fail before PUT", async t => {
  const f = await setup(t);
  const unsupported = isCode("capability_unsupported");
  await assert.rejects(writeColdArchive({ ...f.upload, sources: Array(COLD_MAX_FILES + 1).fill(f.upload.sources[0]) }), unsupported);
  await assert.rejects(writeColdArchive({ ...f.upload, chunkBytes: COLD_CHUNK_BYTES + 1 }), unsupported);
  for (const [path, bytes] of [[f.diskPath, COLD_LOGICAL_BYTES / 2], [f.metadataPath, COLD_LOGICAL_BYTES / 2 + 1]] as const) {
    const oversized = await open(path, "r+");
    try { await oversized.truncate(bytes); } finally { await oversized.close(); }
  }
  await assert.rejects(writeColdArchive(f.upload), unsupported);
  await writeFile(f.diskPath, Buffer.alloc(COLD_MAX_OBJECTS + 1, 65));
  await writeFile(f.metadataPath, "owned");
  await assert.rejects(writeColdArchive({ ...f.upload, chunkBytes: 1 }), unsupported);
  assert.deepEqual(f.store.calls, []);
});

test("sparse preflight scans when the dense upper bound exceeds the object cap", async t => {
  const f = await setup(t);
  const data = Buffer.alloc(COLD_MAX_OBJECTS + 1);
  data[COLD_MAX_OBJECTS] = 2;
  await writeFile(f.diskPath, data);
  const result = await writeColdArchive({ ...f.upload, chunkBytes: 1 });
  const manifest = await verifyColdArchive(f.store, binding, result.archive);
  assert.deepEqual(manifest.files[1]!.objects.map(entry => entry.offset), [COLD_MAX_OBJECTS]);
});

test("archive bounds reject oversized encoded chunks, manifests and logical extents", async t => {
  const f = await setup(t);
  const result = await writeColdArchive(f.upload);
  f.store.declaredBytes = COLD_MANIFEST_BYTES + 1;
  await assert.rejects(readColdArchiveManifest(f.store, binding, result.archive), integrity);
  delete f.store.declaredBytes;
  for (const change of [{ storedBytes: COLD_ENCODED_CHUNK_BYTES + 1 }, { logicalBytes: COLD_CHUNK_BYTES + 1 }]) {
    const manifest = manifestFrom(f.store);
    Object.assign(manifest.files[0]!.objects[0]!, change);
    assert.throws(() => parseColdArchiveManifest(manifest));
    // Keep the original stored manifest for the next assertion.
  }
});

test("restore rejects wrong binding, bad pin, traversal, collisions and duplicate JSON before any local write", async t => {
  const f = await setup(t);
  const result = await writeColdArchive(f.upload);
  const original = manifestFrom(f.store);
  await assert.rejects(stageColdArchive({ ...f.stage, pin: { ...result.archive, manifestSha256: "0".repeat(64) } }), integrity);
  await assert.rejects(stageColdArchive({ ...f.stage, pin: { ...result.archive, manifestBytes: result.archive.manifestBytes + 1 } }), integrity);
  for (const change of [{ machineId: uuid("5") }, { archiveId: uuid("5") }, { storeId: uuid("5") }]) {
    const manifest = structuredClone(original);
    if ("machineId" in change) manifest.machine.machineId = change.machineId!;
    else Object.assign(manifest, change);
    await assert.rejects(stageColdArchive({ ...f.stage, pin: installManifest(f.store, manifest) }), integrity);
  }
  for (const paths of [["../escape", "storage/disk"], ["/escape", "storage/disk"], ["Storage/a", "storage/disk"], ["storage", "storage/disk"]]) {
    const manifest = structuredClone(original);
    manifest.files[0]!.path = paths[0]!;
    manifest.files[1]!.path = paths[1]!;
    await assert.rejects(stageColdArchive({ ...f.stage, pin: installManifest(f.store, manifest) }), integrity);
  }
  const bytes = Buffer.from(JSON.stringify(original).replace('"archiveId":', '"archi\\u0076eId":"discard","archiveId":'));
  await assert.rejects(stageColdArchive({ ...f.stage, pin: installManifest(f.store, original, bytes) }), integrity);
  assert.deepEqual(await readdir(f.staging), []);
  await assert.rejects(stat(f.stage.journalDirectory), { code: "ENOENT" });
});

test("pinned restore accepts changes to informational manifest metadata", async t => {
  const f = await setup(t);
  await writeColdArchive(f.upload);
  const manifest = manifestFrom(f.store);
  manifest.machine = { ...manifest.machine, hostId: uuid("5"), name: "Old name", ownerId: uuid("6"),
    assignmentSha256: "1".repeat(64), diskGiB: 2, template: { id: "other", revision: "2", arch: "amd64" } };
  const result = await stageColdArchive({ ...f.stage, pin: installManifest(f.store, manifest) });
  assert.equal(result.manifest.machine.name, "Old name");
});

test("restore refuses hostile gzip members and missing or corrupt objects", async t => {
  const checks: [string, (store: MemoryStore, manifest: ColdArchiveManifest) => void][] = [
    ["expansion above declared length", (store, manifest) => updatePayload(store, manifest, gzipSync(Buffer.alloc(1024)))],
    ["concatenated members", (store, manifest) => updatePayload(store, manifest, Buffer.concat([gzipSync("owned"), gzipSync("")]))],
    ["trailing data", (store, manifest) => updatePayload(store, manifest, Buffer.concat([gzipSync("owned"), Buffer.alloc(8)]))],
    ["logical digest mismatch", (store, manifest) => updatePayload(store, manifest, gzipSync("wrong"))],
    ["file digest mismatch", (_store, manifest) => { manifest.files[0]!.sha256 = "0".repeat(64); }],
    ["stored digest mismatch", store => { store.objects.set(objectKey(0), gzipSync("wrong")); }],
    ["missing object", store => { store.objects.delete(objectKey(2)); }],
    ["short body", store => { store.shortBody = objectKey(0); }],
  ];
  for (const [label, change] of checks) {
    await t.test(label, async sub => {
      const f = await setup(sub);
      await writeColdArchive(f.upload);
      const manifest = manifestFrom(f.store);
      change(f.store, manifest);
      await assert.rejects(stageColdArchive({ ...f.stage, pin: installManifest(f.store, manifest) }), integrity);
      await assert.rejects(stat(join(f.stage.journalDirectory, "staged.json")), { code: "ENOENT" });
    });
  }
});

function updatePayload(store: MemoryStore, manifest: ColdArchiveManifest, bytes: Buffer): void {
  store.objects.set(objectKey(0), bytes);
  Object.assign(manifest.files[0]!.objects[0]!, { sha256: sha(bytes), storedBytes: bytes.length });
}

test("restore checks filesystem headroom and restarts an interrupted staging write", async t => {
  const f = await setup(t);
  const { archive: pin } = await writeColdArchive(f.upload);
  await assert.rejects(stageColdArchive({ ...f.stage, pin, minimumFreeBytes: 1n << 70n }), isCode("cold_restore_capacity"));
  assert.deepEqual(await readdir(f.staging), []);
  f.store.failAt = f.store.calls.length + 4; // Manifest, assignment, first disk extent, second disk extent.
  await assert.rejects(stageColdArchive({ ...f.stage, pin }), unavailable);
  assert.deepEqual(await readFile(join(f.staging, "assignment/identity")), Buffer.from("owned"));
  const result = await stageColdArchive({ ...f.stage, pin });
  assert.equal(result.files.length, 2);
  assert.deepEqual(await readFile(join(f.staging, "storage/native/disk.img")), f.disk);
});

test("restore maps physical exhaustion during a write to its capacity code", async t => {
  const f = await setup(t);
  const { archive: pin } = await writeColdArchive(f.upload);
  const sample = await open(f.diskPath, "r");
  await sample.close();
  const files = Object.getPrototypeOf(sample) as { write: PositionalWrite };
  const patched = t.mock.method(files, "write", async () => {
    throw Object.assign(new Error("Working filesystem filled during staging"), { code: "ENOSPC" });
  });
  await assert.rejects(stageColdArchive({ ...f.stage, pin }), isCode("cold_restore_capacity"));
  patched.mock.restore();
  assert.equal((await stageColdArchive({ ...f.stage, pin })).files.length, 2);
});

test("restore propagates abort and closes the staging handle on failure", async t => {
  const f = await setup(t);
  const { archive: pin } = await writeColdArchive(f.upload);
  const sample = await open(f.diskPath, "r");
  await sample.close();
  // FileHandle.close is installed on each handle. Capture the handle when its
  // first data extent is written and fail on the next extent.
  const proto = Object.getPrototypeOf(sample) as { write: PositionalWrite };
  const write = proto.write;
  for (const aborted of [false, true]) {
    let writing: FileHandle | undefined;
    const patched = t.mock.method(proto, "write", async function (this: FileHandle, buffer: Buffer, offset: number, length: number, position: number) {
      if (buffer.length === 4096) writing = this;
      return write.call(this, buffer, offset, length, position);
    });
    const controller = new AbortController();
    const reason = new Error("Restore authority withdrawn");
    f.store.beforeGet = key => {
      if (key !== objectKey(2)) return;
      if (aborted) controller.abort(reason);
      else throw new Error("Lost connection during staging");
    };
    try {
      await assert.rejects(stageColdArchive({ ...f.stage, pin, signal: controller.signal }), aborted ? reason : unavailable);
      assert.equal(writing?.fd, -1);
      assert.equal(f.store.calls.at(-1)?.key, objectKey(2));
      await assert.rejects(stat(join(f.stage.journalDirectory, "staged.json")), { code: "ENOENT" });
    } finally {
      patched.mock.restore();
    }
  }
  delete f.store.beforeGet;
  assert.equal((await stageColdArchive({ ...f.stage, pin })).files.length, 2);
});

test("deletion seals paginated keys and recovers a lost reply with a corrupt manifest", async t => {
  const f = await setup(t);
  const { archive: pin } = await writeColdArchive(f.upload);
  f.store.objects.set(manifestKey, Buffer.from("invalid JSON"));
  f.store.objects.set(prefix + "extra/uncommitted", Buffer.from("extra"));
  const sibling = archivePrefix({ ...binding, archiveId: uuid("9") }) + "manifest.json";
  f.store.objects.set(sibling, Buffer.from("another archive"));
  f.store.afterEffect = (method, key) => {
    if (method === "delete" && key === objectKey(0)) throw new Error("Deleted, reply lost");
  };
  const opts = { store: f.store, binding: work(uuid("5")), journalDirectory: f.upload.journalDirectory, pin };
  await assert.rejects(deleteColdArchive(opts), unavailable);
  assert.equal(f.store.objects.has(objectKey(0)), false);
  assert.equal(f.store.objects.has(manifestKey), true);
  assert.deepEqual(JSON.parse(await readFile(join(opts.journalDirectory, "delete-keys.json"), "utf8")),
    { pages: 5, manifestPresent: true });
  assert.deepEqual(JSON.parse(await readFile(join(opts.journalDirectory, "delete-page-1.json"), "utf8")).keys, [objectKey(0)]);
  const result = await deleteColdArchive(opts);
  assert.deepEqual(result, { archiveDeleted: true, manifestSha256: pin.manifestSha256 });
  assert.deepEqual([...f.store.objects.keys()], [sibling]);
  assert.equal(f.store.calls.filter(call => call.method === "delete").at(-1)?.key, manifestKey);
  assert.deepEqual(await deleteColdArchive(opts), result);
  await assert.rejects(writeColdArchive(f.upload), uncertain);
});

test("deletion also works after the manifest has disappeared", async t => {
  const f = await setup(t);
  const { archive: pin } = await writeColdArchive(f.upload);
  f.store.objects.delete(manifestKey);
  await deleteColdArchive({ store: f.store, binding: work(uuid("5")), journalDirectory: f.upload.journalDirectory, pin });
  assert.equal(f.store.objects.size, 0);
});

test("deletion seals an object published after the first list before removing it", async t => {
  const f = await setup(t);
  const { archive: pin } = await writeColdArchive(f.upload);
  const late = objectKey(20);
  f.store.afterEffect = (method, key) => {
    if (method === "delete" && key === manifestKey) f.store.objects.set(late, Buffer.from("late"));
  };
  await deleteColdArchive({ store: f.store, binding: work(uuid("5")), journalDirectory: f.upload.journalDirectory, pin });
  assert.equal(f.store.objects.size, 0);
  assert.deepEqual(JSON.parse(await readFile(join(f.upload.journalDirectory, "delete-page-4.json"), "utf8")).keys, [late]);
});

test("abort of a completed upload deletes only when the pinned sources are intact", async t => {
  for (const changed of [false, true]) {
    const f = await setup(t);
    const { archive: pin } = await writeColdArchive(f.upload);
    if (changed) await chmod(f.metadataPath, 0o400);
    f.store.calls.length = 0;
    const result = await abortColdUpload({
      store: f.store, binding: work(uuid("3")), abortId: uuid("8"), writesSettled: true,
      pin, journalDirectory: f.upload.journalDirectory,
    });
    assert.equal(result.uploadDisposition, changed ? "tombstoned" : "deleted");
    if (changed) assert.deepEqual(f.store.calls, []);
    assert.equal(f.store.objects.size, changed ? 5 : 0);
  }
});

test("a journal excludes a second writer and abort until the first writer settles", async t => {
  const f = await setup(t);
  const entered = Promise.withResolvers<void>();
  const release = Promise.withResolvers<void>();
  f.store.afterEffect = async () => { entered.resolve(); await release.promise; };
  const writing = writeColdArchive(f.upload);
  try {
    await entered.promise;
    await assert.rejects(writeColdArchive(f.upload), uncertain);
    await assert.rejects(abortColdUpload({
      store: f.store, binding: work(uuid("3")), abortId: uuid("8"), writesSettled: false,
      pin: null, journalDirectory: f.upload.journalDirectory,
    }), uncertain);
  } finally {
    release.resolve();
    await writing;
  }
});

test("park abort deletes a settled upload or permanently tombstones the exclusive prefix", async t => {
  for (const state of ["settled", "unavailable", "in-flight"] as const) {
    await t.test(state, async sub => {
      const f = await setup(sub);
      f.store.failAt = 3;
      await assert.rejects(writeColdArchive(f.upload), unavailable);
      if (state === "unavailable") f.store.failAt = f.store.calls.length + 1;
      const opts = {
        store: f.store, binding: work(uuid("3")), abortId: uuid("8"), writesSettled: state !== "in-flight",
        pin: null, journalDirectory: f.upload.journalDirectory,
      };
      const result = await abortColdUpload(opts);
      assert.deepEqual(result, { prefix, uploadDisposition: state === "settled" ? "deleted" : "tombstoned" });
      assert.equal(f.store.objects.size, state === "settled" ? 0 : 2);
      assert.deepEqual(await abortColdUpload(opts), result);
      await assert.rejects(writeColdArchive(f.upload), uncertain);
    });
  }
});

test("abort stops further store effects and keeps journaled work replayable", async t => {
  const f = await setup(t);
  const controller = new AbortController();
  f.store.afterEffect = () => controller.abort(new Error("Authority withdrawn"));
  await assert.rejects(writeColdArchive({ ...f.upload, signal: controller.signal }), /Authority withdrawn/);
  assert.equal(f.store.calls.length, 1);
  delete f.store.afterEffect;
  const { archive } = await writeColdArchive(f.upload);
  await verifyColdArchive(f.store, binding, archive);
});

test("a PUT that ignores cancellation cannot keep a park abort from tombstoning", { timeout: 5000 }, async t => {
  const f = await setup(t);
  const controller = new AbortController();
  const entered = Promise.withResolvers<void>();
  const pending = Promise.withResolvers<void>();
  f.store.afterEffect = async () => { entered.resolve(); await pending.promise; };
  const writing = writeColdArchive({ ...f.upload, signal: controller.signal });
  await entered.promise;
  const reason = new Error("Upload authority withdrawn");
  controller.abort(reason);
  await assert.rejects(writing, reason);
  assert.deepEqual(await abortColdUpload({
    store: null, binding: work(uuid("3")), abortId: uuid("8"), writesSettled: false,
    pin: null, journalDirectory: f.upload.journalDirectory,
  }), { prefix, uploadDisposition: "tombstoned" });
  pending.reject(new Error("Late store failure"));
  assert.equal(f.store.calls.length, 1);
});

test("a transient source-check error leaves abort retryable", async t => {
  const f = await setup(t);
  const { archive: pin } = await writeColdArchive(f.upload);
  const options = {
    store: f.store, binding: work(uuid("3")), abortId: uuid("8"), writesSettled: true,
    pin, journalDirectory: f.upload.journalDirectory,
  };
  const lstat = fsPromises.lstat;
  const patched = t.mock.method(fsPromises, "lstat", async (...args: Parameters<typeof lstat>) => {
    if (args[0] === f.diskPath) throw Object.assign(new Error("Too many open files"), { code: "EMFILE" });
    return lstat(...args);
  });
  syncBuiltinESMExports();
  try {
    await assert.rejects(abortColdUpload(options), unavailable);
    for (const name of ["retired.json", "aborted.json"]) {
      await assert.rejects(stat(join(f.upload.journalDirectory, name)), { code: "ENOENT" });
    }
    assert.equal(f.store.objects.size, 5);
  } finally {
    patched.mock.restore();
    syncBuiltinESMExports();
  }
  assert.deepEqual(await abortColdUpload(options), { prefix, uploadDisposition: "deleted" });
  assert.equal(f.store.objects.size, 0);
});

test("restore leaves zero blocks sparse within a nonempty archive chunk", async t => {
  const f = await setup(t);
  f.upload.chunkBytes = COLD_CHUNK_BYTES;
  // APFS may allocate small files on truncate. A second all-zero chunk
  // keeps this fixture sparse while the first chunk still tests partial writes.
  const bytes = Buffer.alloc(2 * COLD_CHUNK_BYTES);
  bytes.fill(0x5a, 4 * 65536, 5 * 65536);
  await writeFile(f.diskPath, bytes);
  const { archive } = await writeColdArchive(f.upload);
  const path = join(f.staging, "storage", "native", "disk.img");
  await stageColdArchive({ ...f.stage, pin: archive });
  assert.deepEqual(await readFile(path), bytes);
  const info = await stat(path);
  assert.ok(info.blocks * 512 < COLD_CHUNK_BYTES / 4, "zero blocks within the chunk remain unallocated");
});
