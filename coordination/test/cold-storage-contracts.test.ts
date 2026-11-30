import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import { readFileSync } from "node:fs";
import test from "node:test";
import { gunzipSync } from "node:zlib";
import { ServiceError } from "../src/errors.ts";
import {
  APPLE_LINUX_COLD_FILES, classifyColdAppleSourceEntry, type ColdAppleSourceDirectory,
  COLD_CHUNK_BYTES, COLD_DATA_EXTENT_BYTES, COLD_ENCODED_CHUNK_BYTES, COLD_HEARTBEAT_BATCH, COLD_LOGICAL_BYTES,
  COLD_MANIFEST_BYTES, COLD_MAX_ARCHIVE_BYTES, COLD_MAX_DISK_GIB, COLD_MAX_FILES, COLD_MAX_OBJECTS, coldStorageErrors,
  parseColdAbandonRequest, parseColdAbortRequest, parseColdActionRequest, parseColdActionStatus,
  parseColdArchiveFile, parseColdArchiveManifest, parseColdAssignmentFence,
  parseColdArchiveObject, parseColdArchivePin, parseColdCapability, parseColdControllerHeartbeat,
  parseColdDiscovery, parseColdHostHeartbeat, parseColdMachineIdentity, parseColdMachineStorage,
  parseColdParkedRecord, parseColdS3Credentials, parseColdStoreConfig, parseColdStoreKey, parseColdWorkAcknowledgement,
  parseColdWorkReport, parseColdWorkTask, validateColdRestoreManifestBinding,
} from "../src/cold-storage/contracts.ts";

const bytes = readFileSync(new URL("../../../fixtures/cold-storage/manifest-v1.json", import.meta.url));
const manifest = parseColdArchiveManifest(JSON.parse(bytes.toString("utf8")));
const { machine, archiveId, storeId } = manifest;
const file = manifest.files[0]!;
const entry = file.objects[0]!;
const digest = (bytes: Uint8Array) => createHash("sha256").update(bytes).digest("hex");
const archive = {
  formatVersion: 1, manifestSha256: digest(bytes), manifestBytes: bytes.length,
  logicalBytes: file.logicalBytes, archiveBytes: bytes.length + entry.storedBytes,
} as const;
const parked = { machine, archiveId, storeId, archive, parkedAt: manifest.createdAt, localRemoval: "complete" };
const requestId = "993204e3-7ae4-4943-90e6-e1ad6b8bf003";
const { machineId, hostId, assignmentSha256 } = machine;
const park = { machineId, hostId, assignmentSha256, requestId: archiveId, generation: 1, archiveId, storeId };
const restore = { ...park, requestId, generation: 2 };
const abortId = "1763ab70-24a4-4bfc-a0fb-0060c92b6bf5";
const parkAbort = { ...park, phase: "park-abort", abortId };
const restoreAbort = { ...restore, phase: "restore-abort", abortId };
const parkAbortProof = { ...parkAbort, state: "complete", localStorageVerified: true, fenceReleased: true, uploadDisposition: "tombstoned" };
const manifestProof = { manifestSha256: archive.manifestSha256 };
const restoreAbortProof = { ...restoreAbort, state: "complete", ...manifestProof, stagingRemoved: true, nothingPublished: true };
const tasks = [
  { ...park, phase: "park-upload", machine, formatVersion: 1 },
  { ...park, phase: "park-remove", archive },
  { ...restore, phase: "restore-publish", archive },
  { ...restore, phase: "restore-delete", archive },
  { ...restore, phase: "parked-delete", archive },
];
const receipts = [
  { ...park, phase: "park-upload", state: "complete", archive, readBackVerified: true },
  { ...park, phase: "park-remove", state: "complete", ...manifestProof, storageRemoved: true },
  { ...restore, phase: "restore-publish", state: "complete", ...manifestProof, storagePublished: true, executionStopped: true },
  { ...restore, phase: "restore-delete", state: "complete", ...manifestProof, archiveDeleted: true },
  { ...restore, phase: "parked-delete", state: "complete", ...manifestProof, archiveDeleted: true },
];

function rejects(parse: (input: unknown) => unknown, invalidValues: unknown[], expected = "invalid_request"): void {
  for (const [index, value] of invalidValues.entries()) {
    assert.throws(() => parse(value), (error: unknown) => error instanceof ServiceError && error.code === expected,
      `invalid input ${index} must be rejected with ${expected}`);
  }
}

test("store config requires a private named directory or HTTPS S3 settings", () => {
  const directory = { kind: "directory", storeId, root: "/mnt/cold" };
  const s3 = { kind: "s3", storeId, endpoint: "https://objects.example.net:9443/", region: "us-east-1",
    bucket: "vm-archives", prefix: "cold/production", pathStyle: true, credentialsFile: "/etc/cold/credentials.json", caFile: "/etc/cold/ca.pem" };
  assert.deepEqual(parseColdStoreConfig(directory), directory);
  assert.deepEqual(parseColdStoreConfig({ ...s3, prefix: "", pathStyle: false }), { ...s3, prefix: "", pathStyle: false });
  const { caFile: _caFile, ...withoutCA } = s3;
  assert.deepEqual(parseColdStoreConfig(withoutCA), withoutCA);
  rejects(parseColdStoreConfig, [
    null, {}, { ...directory, storeId: "fleet" }, { ...directory, kind: "ftp" }, { ...directory, prefix: "" },
    ...["vol/cold", "/", "/mnt/root/../cold", "/mnt/cold/", "/mnt/cold\0"].map(root => ({ ...directory, root })),
    ...["http://example.net", "https://example.net/objects", "https://example.net/a/..", "https://@example.net", "https://user:pw@example.net", "https://example.net/?x", "https://example.net/#x"].map(endpoint => ({ ...s3, endpoint })),
    { ...s3, region: "" }, { ...s3, bucket: "wrong/bucket" }, { ...s3, prefix: "other/../cold" },
    { ...s3, prefix: "Cold/production" },
    { ...s3, pathStyle: 1 }, { ...s3, credentialsFile: "credentials.json" }, { ...s3, caFile: null }, { ...s3, insecure: true },
  ]);
});

test("store keys accept the lowercase alphabet without traversal or XML entities", () => {
  const key = "canaveral-cold/v1/objects/0_1.json";
  assert.equal(parseColdStoreKey(key), key);
  assert.equal(parseColdStoreKey(".canaveral-cold-store.json"), ".canaveral-cold-store.json");
  rejects(parseColdStoreKey, ["", "/leading", "outer//inner", "parent/../key", "dot/./key",
    "upper/Key", "a&b", "encoded%2fkey", "back\\slash", "trailing/", "a\n"]);
});

test("S3 credentials are strictly shaped and never echoed in validation errors", () => {
  const credentials = { accessKeyId: "fixture-access", secretAccessKey: "fixture-secret" };
  const temporary = { ...credentials, sessionToken: "fixture-session" };
  assert.deepEqual(parseColdS3Credentials(credentials), credentials);
  assert.deepEqual(parseColdS3Credentials(temporary), temporary);
  rejects(parseColdS3Credentials, [
    { accessKeyId: credentials.accessKeyId }, { ...credentials, secretAccessKey: "" }, { ...credentials, secretAccessKey: "bad\nvalue" },
    { ...temporary, sessionToken: 1 }, { ...credentials, account: "wrong" },
  ]);
  assert.throws(() => parseColdS3Credentials({ ...credentials, extra: true }), { message: "Invalid cold storage credential fields." });
});

test("a machine identity uses the pinned template, canonical IDs and bounded logical disk GiB", () => {
  assert.deepEqual(parseColdMachineIdentity(machine), machine);
  assert.deepEqual(parseColdMachineIdentity({ ...machine, ownerId: requestId }).ownerId, requestId);
  rejects(parseColdMachineIdentity, [
    { ...machine, ownerId: "owner" }, { ...machine, machineId: machineId.toUpperCase() },
    { ...machine, hostId: hostId + "\n" }, { ...machine, name: " " }, { ...machine, diskGiB: 0 },
    { ...machine, diskGiB: COLD_MAX_DISK_GIB + 1 }, { ...machine, assignmentSha256: "wrong" },
    { ...machine, template: { ...machine.template, arch: "riscv" } },
    { ...machine, template: { ...machine.template, privatePath: "/bad" } }, { ...machine, extra: true },
  ]);
});

test("objects bound offsets and encoded and logical lengths", () => {
  assert.deepEqual(parseColdArchiveObject(entry), entry);
  rejects(parseColdArchiveObject, [
    { ...entry, path: "replacement" }, { ...entry, objectId: "0000000G" }, { ...entry, sha256: entry.sha256.toUpperCase() },
    { ...entry, logicalSha256: "wrong" },
    { ...entry, offset: -1 }, { ...entry, offset: COLD_LOGICAL_BYTES }, { ...entry, offset: 0.1 },
    { ...entry, logicalBytes: 0 }, { ...entry, logicalBytes: COLD_CHUNK_BYTES + 1 },
    { ...entry, storedBytes: 0 }, { ...entry, storedBytes: COLD_ENCODED_CHUNK_BYTES + 1 },
    { ...entry, storedBytes: Number.MAX_SAFE_INTEGER + 1 },
  ]);
});

test("archive files reject traversal, invalid permissions and impossible sparse layouts", () => {
  assert.deepEqual(parseColdArchiveFile(file), file);
  assert.equal(parseColdArchiveFile({ ...file, objects: [] }).objects.length, 0);
  rejects(parseColdArchiveFile, [
    ...["", "/etc/passwd", "a/../b", "a/./b", "a//b", "c:\\disk", "a/%2e%2e/b", "a/..\\b", "a/\0b", "a/b\n", "a/b.", "a/ä", "a/" + "f".repeat(256)]
      .map(path => ({ ...file, path })),
    { ...file, mode: 0o4600 }, { ...file, mode: 0o666 }, { ...file, sha256: undefined },
    { ...file, logicalBytes: COLD_LOGICAL_BYTES + 1 }, { ...file, logicalBytes: 1 },
    { ...file, objects: [entry, { ...entry, objectId: "00000001", offset: entry.offset + 1 }] },
    { ...file, objects: [entry, { ...entry, offset: entry.offset + entry.logicalBytes }] },
    { ...file, objects: Array(COLD_MAX_OBJECTS + 1).fill(entry) }, { ...file, flags: [] },
  ]);
});

test("Apple Linux source mapping classifies known files and fails closed before upload", () => {
  const regular = { isFile: () => true, isDirectory: () => false, nlink: 1 };
  const directory = { isFile: () => false, isDirectory: () => true, nlink: 2 };
  const special = { isFile: () => false, isDirectory: () => false, nlink: 1 };
  const nativeName = machineId.toUpperCase();
  const error = { code: coldStorageErrors.sourceLayout.code };
  assert.equal(classifyColdAppleSourceEntry("storage", machineId, nativeName, directory), "native-directory");
  assert.equal(classifyColdAppleSourceEntry("storage/native", machineId, `legacy-power-off-${requestId}.json`, regular), "excluded");
  for (const root of Object.keys(APPLE_LINUX_COLD_FILES) as ColdAppleSourceDirectory[]) {
    const rules = APPLE_LINUX_COLD_FILES[root];
    for (const kind of ["required", "optional", "excluded"] as const) {
      for (const name of rules[kind]) {
        assert.equal(classifyColdAppleSourceEntry(root, machineId, name, regular), kind);
        for (const stat of [directory, special, { ...regular, nlink: 2 }]) {
          assert.throws(() => classifyColdAppleSourceEntry(root, machineId, name, stat), error);
        }
      }
    }
    assert.throws(() => classifyColdAppleSourceEntry(root, machineId, "unexpected-file", regular), error);
    assert.throws(() => classifyColdAppleSourceEntry(root, machineId, "unexpected-directory", directory), error);
  }
  assert.throws(() => classifyColdAppleSourceEntry("storage", machineId, nativeName, special), error);
  assert.throws(() => classifyColdAppleSourceEntry("storage", machineId, machineId, directory), error);
  assert.throws(() => classifyColdAppleSourceEntry("storage/native", machineId, "legacy-power-off-other.json", regular), error);
  assert.throws(() => classifyColdAppleSourceEntry("assignment", machineId, "deletion.json", regular), error);
  assert.throws(() => classifyColdAppleSourceEntry("storage/native", machineId, "lease-fenced.json", regular), error);
  for (const name of ["installer.iso", "installer.RAW8"]) {
    assert.equal(classifyColdAppleSourceEntry("storage/native", machineId, name, regular), "optional");
  }
  for (const name of ["installer.", "installer.tar.gz", "installer.tooLong99", "installer.a-b"]) {
    assert.throws(() => classifyColdAppleSourceEntry("storage/native", machineId, name, regular), error);
  }
  const layoutFailure = { ...park, phase: "park-upload", state: "blocked", code: coldStorageErrors.sourceLayout.code };
  assert.deepEqual(parseColdWorkReport(layoutFailure), layoutFailure);
  assert.equal(parseColdWorkReport({ ...layoutFailure, phase: "park-remove" }).phase, "park-remove");
  rejects(parseColdWorkReport, [{ ...layoutFailure, ...restore, phase: "restore-publish" }]);
});

test("manifest fixture describes aligned chunks, a leading hole, and byte digests", () => {
  const encoded = Buffer.from("1f8b08000000000000134b4ecc4b2c4b2d4acc5148cbac28292d4a0500a361052911000000", "hex");
  assert.equal(digest(encoded), entry.sha256);
  assert.equal(encoded.length, entry.storedBytes);
  const payload = gunzipSync(encoded);
  assert.equal(payload.length, entry.logicalBytes);
  assert.equal(digest(payload), entry.logicalSha256);
  const disk = Buffer.alloc(file.logicalBytes);
  payload.copy(disk, entry.offset);
  assert.equal(digest(disk), file.sha256);
  assert.equal(entry.offset, COLD_CHUNK_BYTES);
});

test("manifest accepts unaligned short extents and rejects overlap and descending offsets", () => {
  const first = { ...entry, offset: 3, logicalBytes: 2 };
  const second = { ...entry, objectId: "00000001", offset: 9, logicalBytes: 1 };
  const withExtents = (objects: typeof file.objects) => ({
    ...manifest, files: [{ ...file, logicalBytes: 20, objects }],
  });
  const valid = withExtents([first, second]);
  assert.deepEqual(parseColdArchiveManifest(valid), valid);
  rejects(parseColdArchiveManifest, [
    withExtents([first, { ...second, offset: 4 }]),
    withExtents([{ ...first, offset: 9 }, { ...second, offset: 3 }]),
  ]);
});

test("manifest version, encryption, sizes, collisions and object sequence are strict", () => {
  assert.equal(COLD_DATA_EXTENT_BYTES, 2 * 1024 ** 4);
  assert.equal(COLD_DATA_EXTENT_BYTES, COLD_CHUNK_BYTES * COLD_MAX_OBJECTS);
  const withPaths = (...paths: string[]) => ({ ...manifest, files: paths.map(path => ({ ...file, path, objects: [] })) });
  const maxFile = { ...file, path: "a", logicalBytes: COLD_LOGICAL_BYTES, objects: [] };
  rejects(parseColdArchiveManifest, [
    { ...manifest, formatVersion: 0 }, { ...manifest, formatVersion: "1" }, { ...manifest, encryption: "aes-gcm" },
    { ...manifest, createdAt: "2026-02-29T00:00:00.000Z" }, { ...manifest, producerVersion: "" },
    { ...manifest, storeId: "other" }, { ...manifest, archiveId: "other" }, { ...manifest, extra: true },
    { ...manifest, files: [] }, { ...manifest, files: Array(COLD_MAX_FILES + 1).fill(file) },
    { ...manifest, files: [maxFile, { ...maxFile, path: "b" }] },
    { ...manifest, files: [{ ...file, objects: [{ ...entry, objectId: "00000001" }] }] },
    { ...manifest, files: [{ ...file, path: "a" }, { ...file, path: "b" }] },
    withPaths("b", "a"), withPaths("a", "a"), withPaths("A", "a"), withPaths("a", "a/b"),
    withPaths("A/b", "a"), withPaths("A/b", "a/c"),
  ]);
  rejects(parseColdArchiveManifest, [{ ...manifest, formatVersion: 2, unsupportedField: true }], coldStorageErrors.version.code);
  assert.deepEqual(parseColdArchiveManifest(withPaths("a/file", "a/next")).files.map(x => x.path), ["a/file", "a/next"]);
});

test("archive pins validate lengths and parked inventory preserves pending local removal", () => {
  assert.deepEqual(parseColdArchivePin(archive), archive);
  rejects(parseColdArchivePin, [
    { ...archive, extra: true }, { ...archive, manifestBytes: 0 }, { ...archive, manifestBytes: COLD_MANIFEST_BYTES + 1 },
    { ...archive, archiveBytes: archive.manifestBytes - 1 }, { ...archive, archiveBytes: COLD_MAX_ARCHIVE_BYTES + 1 },
    { ...archive, manifestSha256: "wrong" }, { ...archive, logicalBytes: Number.POSITIVE_INFINITY },
  ]);
  rejects(parseColdArchivePin, [{ ...archive, formatVersion: 2 }], coldStorageErrors.version.code);
  const pending = { ...parked, localRemoval: "pending" };
  assert.deepEqual(parseColdParkedRecord(pending), pending);
  assert.deepEqual(parseColdParkedRecord(parked), parked);
  rejects(parseColdParkedRecord, [
    { ...parked, archiveId: "other" }, { ...parked, storeId: "other" },
    { ...parked, parkedAt: "yesterday" }, { ...parked, localRemoval: "unknown" }, { ...parked, archive: {} },
  ]);
  assert.deepEqual(parseColdMachineStorage({ state: "parking", parked: null }), { state: "parking", parked: null });
  assert.deepEqual(parseColdMachineStorage({ state: "stopped", parked: null }), { state: "stopped", parked: null });
  assert.deepEqual(parseColdMachineStorage({ state: "parked", parked: pending }), { state: "parked", parked: pending });
  for (const state of ["parked", "restoring", "stopped", "deleting"]) {
    assert.deepEqual(parseColdMachineStorage({ state, parked }), { state, parked });
  }
  rejects(parseColdMachineStorage, [
    { state: "parking", parked }, { state: "unknown", parked }, { state: "parked", parked: null },
    { state: "deleting", parked: pending },
  ]);
});

test("restore binds exact manifest bytes and namespace independently of display and owner metadata", () => {
  const renamedBinding = { ...restore, name: "Renamed", ownerId: abortId };
  validateColdRestoreManifestBinding(manifest, renamedBinding, archive, bytes.length, digest(bytes));
  const error = { code: coldStorageErrors.integrity.code };
  for (const binding of [{ ...restore, machineId: abortId }, { ...restore, archiveId: abortId }, { ...restore, storeId: abortId }]) {
    assert.throws(() => validateColdRestoreManifestBinding(manifest, binding, archive, bytes.length, digest(bytes)), error);
  }
  assert.throws(() => validateColdRestoreManifestBinding(manifest, restore, archive, bytes.length - 1, digest(bytes)), error);
  assert.throws(() => validateColdRestoreManifestBinding(manifest, restore, archive, bytes.length, entry.sha256), error);
});

test("work directives bind phases, abort requests and assignment fences to a generation", () => {
  for (const task of tasks) assert.deepEqual(parseColdWorkTask(task), task);
  for (const task of [{ ...parkAbort, archive: null }, { ...parkAbort, archive }, { ...restoreAbort, archive }]) {
    assert.deepEqual(parseColdWorkTask(task), task);
  }
  assert.deepEqual(parseColdAssignmentFence({ generation: 1, extra: true }), { generation: 1 });
  rejects(parseColdAssignmentFence, [{}, { generation: 0 }, { generation: Number.MAX_SAFE_INTEGER + 1 }]);
  rejects(parseColdWorkTask, [
    { ...tasks[0], machine: undefined }, { ...tasks[0], generation: 0 }, { ...tasks[0], phase: "unknown" },
    { ...tasks[0], generation: Number.MAX_SAFE_INTEGER + 1 }, { ...tasks[0], requestId },
    { ...tasks[0], machine: { ...machine, hostId: requestId } },
    { ...tasks[0], machine: { ...machine, assignmentSha256: archive.manifestSha256 } },
    { ...tasks[1], archive: null }, { ...tasks[2], requestId: archiveId },
    { ...parkAbort, archive, abortId: archiveId }, { ...parkAbort, archive, abortId: undefined },
    { ...restoreAbort, archive: null },
  ]);
});

test("work reports require phase-specific positive proof and bounded failure reasons", () => {
  for (const receipt of receipts) assert.deepEqual(parseColdWorkReport(receipt), receipt);
  const retry = { ...park, phase: "park-upload", state: "retrying", code: coldStorageErrors.unavailable.code };
  const capacity = { ...restore, phase: "restore-publish", state: "retrying", code: coldStorageErrors.capacity.code };
  const blocked = { ...restore, phase: "restore-publish", state: "blocked", code: coldStorageErrors.integrity.code };
  const tooLate = { ...restoreAbort, state: "blocked", code: coldStorageErrors.abortTooLate.code };
  const mismatch = { ...blocked, code: coldStorageErrors.assignment.code };
  const unsupported = { ...blocked, code: "capability_unsupported" };
  const released = { ...restoreAbort, state: "released" };
  for (const report of [retry, capacity, blocked, mismatch, unsupported, tooLate, released, parkAbortProof, restoreAbortProof,
    { ...parkAbortProof, uploadDisposition: "deleted" }, { ...parkAbort, state: "released" },
    { ...restore, phase: "restore-delete", state: "released" }, { ...restore, phase: "parked-delete", state: "released" }]) {
    assert.deepEqual(parseColdWorkReport(report), report);
  }
  rejects(parseColdWorkReport, [
    { ...receipts[0], readBackVerified: false }, { ...receipts[1], storageRemoved: 1 }, { ...receipts[1], manifestSha256: "wrong" },
    { ...receipts[2], executionStopped: undefined }, { ...receipts[2], storagePublished: false },
    { ...receipts[3], archiveDeleted: false }, { ...receipts[4], archiveDeleted: null },
    { ...retry, state: "done" }, { ...retry, code: coldStorageErrors.capacity.code }, { ...retry, code: "other" },
    { ...blocked, state: "retrying" }, { ...blocked, code: coldStorageErrors.unavailable.code },
    { ...parkAbortProof, localStorageVerified: false }, { ...parkAbortProof, fenceReleased: false },
    { ...parkAbortProof, uploadDisposition: "unknown" }, { ...restoreAbortProof, nothingPublished: false },
    { ...restoreAbortProof, stagingRemoved: false }, { ...released, abortId: undefined },
    { ...park, phase: "park-upload", state: "released" }, { ...park, phase: "park-upload", state: "aborted" },
    { ...blocked, code: coldStorageErrors.abortTooLate.code },
  ]);
});

test("heartbeat parsing retains additive siblings and indexes malformed and duplicate items", () => {
  const discovered = { protocolVersion: 1 };
  const capability = { ...discovered, storeId, ready: true, extra: true };
  const accepted = { reportIndex: 0, status: "accepted" };
  const rejected = { reportIndex: 1, status: "rejected", code: coldStorageErrors.staleReport.code };
  const malformed = { reportIndex: 2, status: "rejected", code: coldStorageErrors.invalidItem.code };
  assert.equal(parseColdDiscovery({ ...discovered, extra: true }).protocolVersion, 1);
  assert.equal(parseColdCapability(capability).storeId, storeId);
  assert.equal(parseColdCapability({ ...capability, ready: false }).ready, false);
  assert.deepEqual(parseColdWorkAcknowledgement({ ...accepted, extra: true }), accepted);
  for (const ack of [rejected, malformed]) assert.deepEqual(parseColdWorkAcknowledgement(ack), ack);

  const first = { ...receipts[0], archive: { ...archive, extra: true }, extra: true };
  const host = parseColdHostHeartbeat({ ...discovered, capability, reports: [first, null, receipts[1], receipts[1]], extra: true });
  assert.equal(host.capability?.ready, true);
  assert.deepEqual(host.reports.items, [{ index: 0, value: first }]);
  assert.deepEqual(host.reports.rejected, [1, 2, 3].map(index => ({ index, code: coldStorageErrors.invalidItem.code })));
  const badCapability = parseColdHostHeartbeat({ ...discovered, capability: {}, reports: [first] });
  assert.equal(badCapability.capability, null);
  assert.equal(badCapability.reports.items.length, 1);
  assert.equal(parseColdHostHeartbeat({ ...discovered, capability: { ...capability, protocolVersion: "1" }, reports: [first] }).reports.items.length, 1);
  assert.equal(parseColdHostHeartbeat({ ...discovered, capability: { ...capability, protocolVersion: 2 }, reports: [first] }).capability, null);
  assert.equal(parseColdHostHeartbeat({ ...discovered, capability: null, reports: [] }).capability, null);

  const nextTask = { ...tasks[0], machineId: abortId, machine: { ...machine, machineId: abortId, extra: true } };
  const controller = parseColdControllerHeartbeat({
    ...discovered, tasks: [tasks[0], tasks[2], nextTask, null], acknowledged: [accepted, null, rejected, rejected, malformed],
    extra: true,
  });
  assert.deepEqual(controller.tasks.items, [{ index: 2, value: nextTask }]);
  assert.deepEqual(controller.tasks.rejected, [0, 1, 3].map(index => ({ index, code: coldStorageErrors.invalidItem.code })));
  assert.deepEqual(controller.acknowledged.items, [{ index: 0, value: accepted }, { index: 4, value: malformed }]);
  assert.deepEqual(controller.acknowledged.rejected, [1, 2, 3].map(index => ({ index, code: coldStorageErrors.invalidItem.code })));
  for (const duplicate of [tasks[0], tasks[1], { machineId }]) {
    const result = parseColdControllerHeartbeat({ ...discovered, tasks: [tasks[0], duplicate], acknowledged: [] });
    assert.equal(result.tasks.items.length, 0);
    assert.deepEqual(result.tasks.rejected.map(entry => entry.index), [0, 1]);
  }
  const badDuplicateAck = parseColdControllerHeartbeat({ ...discovered, tasks: [], acknowledged: [accepted, { reportIndex: 0 }] });
  assert.deepEqual(badDuplicateAck.acknowledged.items, []);
  assert.deepEqual(badDuplicateAck.acknowledged.rejected.map(entry => entry.index), [0, 1]);

  rejects(parseColdDiscovery, [{}, { protocolVersion: "1" }]);
  rejects(parseColdDiscovery, [{ protocolVersion: 2, futureField: true }], "capability_unsupported");
  rejects(parseColdCapability, [{ ...capability, ready: "yes" }, { ...capability, storeId: null }]);
  rejects(parseColdWorkAcknowledgement, [
    { ...accepted, reportIndex: -1 }, { ...accepted, reportIndex: 64 }, { ...accepted, status: "unknown" },
    { ...rejected, code: coldStorageErrors.integrity.code },
  ]);
  rejects(parseColdHostHeartbeat, [
    { capability, reports: [] }, { ...discovered, capability, reports: {} },
    { ...discovered, capability, reports: Array(COLD_HEARTBEAT_BATCH + 1).fill(receipts[0]) },
  ]);
  rejects(parseColdControllerHeartbeat, [
    { ...discovered, tasks: {}, acknowledged: [] },
    { ...discovered, tasks: [], acknowledged: Array(COLD_HEARTBEAT_BATCH + 1).fill(accepted) },
  ]);
  rejects(parseColdControllerHeartbeat, [{ protocolVersion: 2, tasks: [], acknowledged: [] }], "capability_unsupported");
  const future = { ...archive, formatVersion: 2 };
  const badVersion = [{ index: 0, code: coldStorageErrors.invalidItem.code }];
  const mixedReports = parseColdHostHeartbeat({ ...discovered, capability, reports: [{ ...receipts[0], archive: future }, receipts[1]] });
  assert.deepEqual(mixedReports.reports.rejected, badVersion);
  assert.deepEqual(mixedReports.reports.items, [{ index: 1, value: receipts[1] }]);
  for (const task of [{ ...tasks[0], formatVersion: 2 }, { ...tasks[1], archive: future }]) {
    const mixedTasks = parseColdControllerHeartbeat({ ...discovered, tasks: [task, nextTask], acknowledged: [] });
    assert.deepEqual(mixedTasks.tasks.rejected, badVersion);
    assert.deepEqual(mixedTasks.tasks.items, [{ index: 1, value: nextTask }]);
  }
});

test("action requests and progress validate abort targeting and exact abandonment confirmation", () => {
  const request = { id: requestId };
  const status = { id: requestId, machineId, action: "restore", phase: "restore-publish", state: "pending", code: null };
  assert.deepEqual(parseColdActionRequest(request), request);
  const targetAbort = { id: abortId, operationId: requestId };
  assert.deepEqual(parseColdAbortRequest(targetAbort), targetAbort);
  const abandon = { id: abortId, confirmMachineId: machineId, loss: "store" };
  assert.deepEqual(parseColdAbandonRequest(abandon, machineId), abandon);
  assert.equal(parseColdAbandonRequest({ ...abandon, loss: "host" }, machineId).loss, "host");
  const done = { ...status, phase: "restore-delete", state: "complete", extra: true };
  const retry = { ...status, state: "retrying", code: coldStorageErrors.capacity.code };
  const blocked = { ...status, state: "blocked", code: coldStorageErrors.uncertain.code };
  const aborted = { ...status, action: "park", phase: "park-remove", state: "aborted" };
  const refusal = { ...status, id: abortId, action: "restore-abort", phase: "restore-abort", state: "refused", code: coldStorageErrors.abortTooLate.code };
  const abandoned = { ...status, state: "abandoned" };
  const archiveAbandoned = { ...status, id: abortId, action: "abandon", phase: "abandon", state: "complete" };
  for (const progress of [status, done, retry, blocked, aborted, refusal, abandoned, archiveAbandoned,
    { ...refusal, action: "park-abort", phase: "park-abort" }, { ...archiveAbandoned, state: "pending" },
    { ...status, id: abortId, action: "park-abort", phase: "park-abort", state: "complete" },
    { ...status, id: abortId, action: "restore-abort", phase: "restore-abort", state: "complete" }]) {
    assert.equal(parseColdActionStatus(progress).state, progress.state);
  }
  rejects(parseColdActionRequest, [{}, { ...request, reason: "extra" }, { id: "uuid" }]);
  rejects(parseColdAbortRequest, [request, { ...targetAbort, id: requestId }, { ...targetAbort, extra: true }]);
  rejects(value => parseColdAbandonRequest(value, machineId), [
    request, { ...abandon, confirmMachineId: requestId }, { ...abandon, loss: "temporary" }, { ...abandon, extra: true },
  ]);
  rejects(parseColdActionStatus, [
    { ...status, code: coldStorageErrors.capacity.code }, { ...status, state: "complete" },
    { ...status, action: "park" }, { ...status, state: "retrying" }, { ...status, state: "failed" },
    { ...done, code: coldStorageErrors.uncertain.code }, { ...aborted, code: "capability_unsupported" },
    { ...refusal, action: "park", phase: "park-remove" }, { ...archiveAbandoned, state: "pending", code: coldStorageErrors.uncertain.code },
  ]);
});

test("park abort accepts a quarantine refusal and restore cleanup has exactly one proof", () => {
  const tooLate = { ...parkAbort, state: "blocked", code: coldStorageErrors.abortTooLate.code };
  assert.deepEqual(parseColdWorkReport(tooLate), tooLate);
  const task = { ...tasks[3], abandonId: abortId };
  assert.deepEqual(parseColdWorkTask(task), task);
  rejects(parseColdWorkTask, [{ ...task, abandonId: requestId }, { ...task, abandonId: archiveId }, { ...task, abandonId: null },
    { ...tasks[0], formatVersion: undefined }]);
  const tombstone = { ...restore, phase: "restore-delete", state: "complete", ...manifestProof, archiveTombstoned: true };
  assert.deepEqual(parseColdWorkReport(tombstone), tombstone);
  rejects(parseColdWorkReport, [
    { ...tombstone, archiveDeleted: true }, { ...tombstone, archiveTombstoned: false },
    { ...tombstone, phase: "parked-delete" }, { ...tombstone, manifestSha256: "" },
  ]);
});
