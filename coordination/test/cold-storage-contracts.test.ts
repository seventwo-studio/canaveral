import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import { readFileSync } from "node:fs";
import test from "node:test";
import { gunzipSync } from "node:zlib";
import { ServiceError } from "../src/errors.ts";
import {
  COLD_CHUNK_BYTES, COLD_ENCODED_CHUNK_BYTES, COLD_HEARTBEAT_BATCH, COLD_LOGICAL_BYTES,
  COLD_MANIFEST_BYTES, COLD_MAX_ARCHIVE_BYTES, COLD_MAX_FILES, COLD_MAX_OBJECTS, coldStorageErrors,
  parseColdActionRequest, parseColdActionStatus, parseColdArchiveFile, parseColdArchiveManifest,
  parseColdArchiveObject, parseColdArchivePin, parseColdCapability, parseColdControllerHeartbeat,
  parseColdDiscovery, parseColdHostHeartbeat, parseColdMachineIdentity, parseColdMachineStorage,
  parseColdParkedRecord, parseColdS3Credentials, parseColdStoreConfig, parseColdWorkAcknowledgement,
  parseColdWorkReport, parseColdWorkTask,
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
const manifestProof = { manifestSha256: archive.manifestSha256 };
const tasks = [
  { ...park, phase: "park-upload", machine },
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
    { ...s3, pathStyle: 1 }, { ...s3, credentialsFile: "credentials.json" }, { ...s3, caFile: null }, { ...s3, insecure: true },
  ]);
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
    { ...machine, diskGiB: COLD_LOGICAL_BYTES / 1024 ** 3 + 1 }, { ...machine, assignmentSha256: "wrong" },
    { ...machine, template: { ...machine.template, arch: "riscv" } },
    { ...machine, template: { ...machine.template, privatePath: "/bad" } }, { ...machine, extra: true },
  ]);
});

test("objects bound offsets and encoded and logical lengths", () => {
  assert.deepEqual(parseColdArchiveObject(entry), entry);
  rejects(parseColdArchiveObject, [
    { ...entry, path: "replacement" }, { ...entry, objectId: "0000000G" }, { ...entry, sha256: entry.sha256.toUpperCase() },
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

test("manifest fixture describes a gzip object, leading and trailing holes, and byte digests", () => {
  const encoded = Buffer.from("1f8b08000000000000134b4ecc4b2c4b2d4acc5148cbac28292d4a0500a361052911000000", "hex");
  assert.equal(digest(encoded), entry.sha256);
  assert.equal(encoded.length, entry.storedBytes);
  const payload = gunzipSync(encoded);
  assert.equal(payload.length, entry.logicalBytes);
  const disk = Buffer.alloc(file.logicalBytes);
  payload.copy(disk, entry.offset);
  assert.equal(digest(disk), file.sha256);
});

test("manifest version, encryption, sizes, collisions and object sequence are strict", () => {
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
    { ...parked, key: "host-local" }, { ...parked, archiveId: "other" }, { ...parked, storeId: "other" },
    { ...parked, parkedAt: "yesterday" }, { ...parked, localRemoval: "unknown" }, { ...parked, archive: {} },
  ]);
  assert.deepEqual(parseColdMachineStorage({ state: "parking", parked: null }), { state: "parking", parked: null });
  assert.deepEqual(parseColdMachineStorage({ state: "parked", parked: pending }), { state: "parked", parked: pending });
  for (const state of ["parked", "restoring", "stopped", "deleting"]) {
    assert.deepEqual(parseColdMachineStorage({ state, parked }), { state, parked });
  }
  rejects(parseColdMachineStorage, [
    { state: "parking", parked }, { state: "unknown", parked }, { state: "parked", parked: null },
    { state: "deleting", parked: pending }, { state: "parked", parked, extra: true },
  ]);
});

test("work directives strictly bind each phase and pin to a generation", () => {
  for (const task of tasks) assert.deepEqual(parseColdWorkTask(task), task);
  rejects(parseColdWorkTask, [
    { ...tasks[0], archive }, { ...tasks[0], generation: 0 }, { ...tasks[0], phase: "unknown" },
    { ...tasks[0], generation: Number.MAX_SAFE_INTEGER + 1 }, { ...tasks[0], requestId },
    { ...tasks[0], machine: { ...machine, hostId: requestId } },
    { ...tasks[0], machine: { ...machine, assignmentSha256: archive.manifestSha256 } },
    { ...tasks[1], archive: null }, { ...tasks[2], requestId: archiveId }, { ...tasks[2], extra: true },
  ]);
});

test("work reports require phase-specific positive proof and bounded failure reasons", () => {
  for (const receipt of receipts) assert.deepEqual(parseColdWorkReport(receipt), receipt);
  const retry = { ...park, phase: "park-upload", state: "retrying", code: coldStorageErrors.unavailable.code };
  const capacity = { ...restore, phase: "restore-publish", state: "retrying", code: coldStorageErrors.capacity.code };
  const blocked = { ...restore, phase: "restore-publish", state: "blocked", code: coldStorageErrors.integrity.code };
  const abort = { ...park, phase: "park-upload", state: "aborted", code: "capability_unsupported",
    localStorageVerified: true, uncommittedArchiveAbsent: true };
  for (const report of [retry, capacity, blocked, abort]) assert.deepEqual(parseColdWorkReport(report), report);
  rejects(parseColdWorkReport, [
    { ...receipts[0], readBackVerified: false }, { ...receipts[1], storageRemoved: 1 }, { ...receipts[1], manifestSha256: "wrong" },
    { ...receipts[2], executionStopped: undefined }, { ...receipts[2], storagePublished: false },
    { ...receipts[3], archiveDeleted: false }, { ...receipts[4], archiveDeleted: null }, { ...receipts[4], extra: true },
    { ...retry, state: "done" }, { ...retry, code: coldStorageErrors.capacity.code }, { ...retry, code: "other" },
    { ...blocked, state: "retrying" }, { ...blocked, code: coldStorageErrors.unavailable.code }, { ...blocked, detail: "private" },
    { ...abort, localStorageVerified: false }, { ...abort, uncommittedArchiveAbsent: false },
    { ...abort, phase: "park-remove" }, { ...abort, code: coldStorageErrors.uncertain.code },
  ]);
});

test("capability, negotiation, acknowledgement and heartbeat batches are strict", () => {
  const discovered = { protocolVersion: 1 };
  const capability = { ...discovered, storeId, ready: true };
  const acknowledged = { ...park, phase: "park-upload" };
  const controller = { ...discovered, acknowledged: [acknowledged], tasks: [tasks[1]] };
  const host = { capability, reports: [receipts[0]] };
  assert.deepEqual(parseColdDiscovery(discovered), discovered);
  assert.deepEqual(parseColdCapability(capability), capability);
  assert.deepEqual(parseColdCapability({ ...capability, ready: false }).ready, false);
  assert.deepEqual(parseColdWorkAcknowledgement(acknowledged), acknowledged);
  assert.deepEqual(parseColdControllerHeartbeat(controller), controller);
  assert.deepEqual(parseColdHostHeartbeat(host), host);
  assert.deepEqual(parseColdHostHeartbeat({ capability: null, reports: [] }), { capability: null, reports: [] });
  rejects(parseColdDiscovery, [{ ...discovered, extra: true }, {}]);
  rejects(parseColdDiscovery, [{ protocolVersion: 2 }, { protocolVersion: 2, futureField: true }], "capability_unsupported");
  rejects(parseColdCapability, [
    { ...capability, protocolVersion: 2 }, { ...capability, storeId: null }, { ...capability, ready: "yes" }, { ...capability, extra: true },
  ]);
  rejects(parseColdWorkAcknowledgement, [
    { ...acknowledged, generation: 0 }, { ...acknowledged, phase: "not-a-phase" }, { ...acknowledged, proof: true },
  ]);
  rejects(parseColdHostHeartbeat, [
    { ...host, extra: true }, { ...host, capability: {} }, { ...host, reports: [null] },
    { ...host, reports: [receipts[0], receipts[0]] },
    { ...host, reports: Array(COLD_HEARTBEAT_BATCH + 1).fill(receipts[0]) },
  ]);
  rejects(parseColdControllerHeartbeat, [
    { ...controller, protocolVersion: 2 }, { ...controller, tasks: {} }, { ...controller, tasks: [tasks[1], tasks[1]] },
    { ...controller, acknowledged: [acknowledged, acknowledged] }, { ...controller, extra: true },
    { ...controller, acknowledged: Array(COLD_HEARTBEAT_BATCH + 1).fill(acknowledged) },
  ]);
});

test("action requests and progress reject unknown fields and mismatched terminal phases", () => {
  const request = { id: requestId };
  const status = { id: requestId, machineId, action: "restore", phase: "restore-publish", state: "pending", code: null };
  assert.deepEqual(parseColdActionRequest(request), request);
  assert.deepEqual(parseColdActionStatus(status), status);
  const done = { ...status, phase: "restore-delete", state: "complete" };
  const retry = { ...status, state: "retrying", code: coldStorageErrors.capacity.code };
  const blocked = { ...status, state: "blocked", code: coldStorageErrors.uncertain.code };
  const aborted = { ...status, action: "park", phase: "park-upload", state: "aborted", code: "capability_unsupported" };
  for (const progress of [done, retry, blocked, aborted]) assert.deepEqual(parseColdActionStatus(progress), progress);
  rejects(parseColdActionRequest, [{}, { ...request, reason: "extra" }, { id: "uuid" }]);
  rejects(parseColdActionStatus, [
    { ...status, code: coldStorageErrors.capacity.code }, { ...status, state: "complete" },
    { ...status, action: "park" }, { ...status, state: "retrying" }, { ...status, state: "failed" },
    { ...done, detail: "private" }, { ...done, code: coldStorageErrors.uncertain.code },
    { ...aborted, phase: "park-remove" }, { ...aborted, code: null },
  ]);
});
