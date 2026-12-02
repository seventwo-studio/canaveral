import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import { test } from "node:test";
import { ServiceError } from "../../src/errors.ts";
import type { SessionChannel, SessionMessage } from "../../src/protocol/session-protocol.ts";
import type { PinnedDirectory } from "../../src/protocol/transfers.ts";
import { boundedList, compareNames } from "../../src/protocol/capabilities/bounded-list.ts";
import {
  TRANSFER_CHUNK_BYTES, copyTransferDownload, copyTransferUpload, nextUploadOffset, publishReplacementUpload, verifyUploadFinish,
} from "../../src/protocol/capabilities/chunked-transfer.ts";
import { pinnedPathPolicy, validateCapabilityPath } from "../../src/protocol/capabilities/pinned-path.ts";
import { MemoryReceiptStore } from "../../src/protocol/capabilities/receipts.ts";
import { StreamSession } from "../../src/protocol/capabilities/stream-session.ts";

const id = "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa";
const target = `machine:${id}`;
const invalid = { status: 400, code: "invalid_request" };
const checksum = (data: Uint8Array) => createHash("sha256").update(data).digest("hex");

test("list caps apply to bytewise sorted entries and the actual JSON envelope", () => {
  const items = [{ name: "é" }, { name: "z" }, { name: "a" }];
  const first = { entries: [{ name: "a" }], truncated: true };
  assert.deepEqual(boundedList(items, 1, compareNames), first);
  assert.deepEqual(boundedList(items, 3, compareNames, Buffer.byteLength(JSON.stringify(first))), first);
  assert.deepEqual(boundedList(items, 0, compareNames), { entries: [], truncated: true });
  const result = { entries: [{ name: "a" }, { name: "z" }, { name: "é" }], truncated: false };
  assert.deepEqual(boundedList(items, 3, compareNames, Buffer.byteLength(JSON.stringify(result))), result);
});

test("pinned paths validate the namespace before handing components to a pinned backend", async () => {
  const dir: PinnedDirectory = { exists: () => false, createExclusive: () => { throw Error("not used"); }, sync: () => {} };
  const path = pinnedPathPolicy("container", async (parts, app) => {
    assert.equal(app, "com.example.app");
    if (parts.includes("link")) throw new ServiceError("Link leaves the root.", 400);
    return { ...dir, name: parts.at(-1) ?? "." };
  });
  assert.equal((await path.open(".", "com.example.app")).name, ".");
  assert.equal((await path.open("cache/data", "com.example.app")).name, "data");
  for (const attempt of ["../escape", "/absolute", "cache\\escape", "link/out", "end\0"]) {
    await assert.rejects(() => path.open(attempt, "com.example.app"), invalid);
  }
  await assert.rejects(() => path.open("file"), invalid);
  for (const attempt of ["./file", "dir//file", ".canaveral/owned", "file\ud800"]) {
    assert.throws(() => validateCapabilityPath("workspace", attempt), invalid);
  }
  assert.equal(validateCapabilityPath("workspace", "dir/data"), "dir/data");
  assert.equal(validateCapabilityPath("absolute", "/file"), "/file");
  assert.throws(() => validateCapabilityPath("absolute", "/file", "app"), invalid);
});

test("receipts honor each ledger's statuses and conflict codes and first terminal report", () => {
  for (const [createdStatus, code] of [[200, "conflict"], [201, "conflict"], [201, "idempotency_conflict"]] as const) {
    let now = 100;
    const store = new MemoryReceiptStore({ createdStatus, replayStatus: 200, conflict: { code, status: 409 } }, () => now);
    const intent = { id, target, capability: "lifecycle", operation: "park", body: { z: 1, a: [true] } } as const;
    assert.equal(store.read(id), undefined);
    assert.throws(() => store.admit({ ...intent, operation: "start" }), invalid);
    const first = store.admit(intent);
    assert.equal(first.status, createdStatus);
    assert.equal(first.created, true);
    assert.equal(first.receipt.state, "queued");
    const repeated = store.admit({ ...intent, body: { a: [true], z: 1 } });
    assert.deepEqual(repeated, { status: 200, created: false, receipt: first.receipt });
    assert.throws(() => store.admit({ ...intent, body: { z: 2, a: [true] } }), { status: 409, code });
    assert.throws(() => store.admit({ ...intent, operation: "restore" }), { status: 409, code });
    assert.throws(() => store.admit({ ...intent, target: "machine:bbbbbbbb-bbbb-bbbb-bbbb-bbbbbbbbbbbb" }), { status: 409, code });
    now += 1;
    const final = store.settle(id, "unknown", { code: "operation_outcome_unknown" });
    assert.equal(final.updatedAt, new Date(now).toISOString());
    final.state = "failed";
    assert.equal(store.settle(id, "succeeded", {}).state, "unknown");
    assert.equal(store.admit(intent).receipt.state, "unknown");
  }
});

test("transfer cursors, finish verification and copying honor bounds and authorization", async () => {
  const data = Buffer.alloc(TRANSFER_CHUNK_BYTES);
  const digest = checksum(data);
  assert.equal(nextUploadOffset(0, 0, data, data.length), data.length);
  assert.throws(() => nextUploadOffset(1, 0, data, data.length), invalid);
  assert.throws(() => nextUploadOffset(0, 0, Buffer.alloc(data.length + 1), data.length + 1), invalid);
  assert.throws(() => nextUploadOffset(0, 0, data, data.length - 1), invalid);
  verifyUploadFinish(data.length, digest, data.length, digest);
  assert.throws(() => verifyUploadFinish(data.length + 1, digest, data.length, digest), invalid);
  const chunks: number[] = [];
  await copyTransferUpload({ read: max => Buffer.alloc(max) }, { write: b => chunks.push(b.length) && b.length },
    data.length + 1, { authorized: () => true });
  assert.deepEqual(chunks, [data.length, 1]);
  let closed = false;
  await assert.rejects(() => copyTransferDownload({
    size: data.length, read: () => data, close: () => { closed = true; }, verify: () => true,
  }, { write: () => assert.fail("download is unauthorized") }, { authorized: () => false }), { status: 401 });
  assert.equal(closed, true);
});

test("replacement upload verifies before publication and never retries a lost acknowledgement", async () => {
  const data = Buffer.from("data");
  const intent = { id, direction: "upload", path: "/file", bytes: data.length, sha256: checksum(data), replace: true } as const;
  const channel = (messages: SessionMessage[]): SessionChannel => ({
    receive: async () => messages.shift() ?? null, sendBytes: async () => {}, sendControl: async () => {}, close() {},
  });
  let publications = 0;
  let fail = false;
  const directory: PinnedDirectory = { exists: () => false, sync: () => {}, createExclusive: () => ({
    write: bytes => bytes.length, sync() {}, close() {}, cleanup() {},
    publish() { publications++; if (fail) throw Error("lost acknowledgement"); },
  }) };
  const guard = { authorized: () => true };
  const finish = { type: "finish", bytes: data.length, sha256: checksum(data) };
  await assert.rejects(() => publishReplacementUpload(directory, "file", channel([data, finish]),
    { ...intent, sha256: "f".repeat(64) }, guard), invalid);
  assert.equal(publications, 0);
  assert.deepEqual(await publishReplacementUpload(directory, "file", channel([data, finish]), intent, guard),
    { uploaded: data.length, durable: true });
  fail = true;
  await assert.rejects(() => publishReplacementUpload(directory, "file", channel([data, finish]), intent, guard),
    { status: 409, code: "upload_publication_uncertain", outcome: "unknown", retryable: false });
  assert.equal(publications, 2);
});

test("terminal reconnect rotates the generation and discards queued messages", () => {
  const session = new StreamSession({ id, target, capability: "terminal", generation: "one",
    createdAt: new Date(0).toISOString(), authorizationDeadline: new Date(120_000).toISOString() }, "pty",
  { attachSeconds: 30, reconnectSeconds: 30, perTarget: 1, perHost: 1, perCredential: 1, authorized: () => true });
  session.attach("host", "one", 0);
  session.attach("consumer", "one", 0);
  session.enqueue("host", Buffer.from("old"), 1);
  assert.equal(session.disconnect(2).state, "detached");
  assert.equal(session.reconnect("two", 3).state, "pending");
  assert.throws(() => session.attach("host", "one", 3), { status: 409 });
  session.attach("host", "two", 4);
  session.attach("consumer", "two", 5);
  assert.equal(session.take("consumer", 5), undefined);
  assert.equal(session.close().state, "closed");
});
