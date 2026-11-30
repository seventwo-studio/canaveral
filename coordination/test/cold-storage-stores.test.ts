import assert from "node:assert/strict";
import { createHash, createHmac, randomUUID } from "node:crypto";
import fsPromises from "node:fs/promises";
import { chmod, link, lstat, mkdir, mkdtemp, open, readFile, readdir, realpath, rename, rm, symlink, writeFile } from "node:fs/promises";
import { ClientRequest } from "node:http";
import type { IncomingMessage, ServerResponse } from "node:http";
import https, { createServer } from "node:https";
import type { RequestOptions } from "node:https";
import { syncBuiltinESMExports } from "node:module";
import type { AddressInfo } from "node:net";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { once } from "node:events";
import { test } from "node:test";
import type { TestContext } from "node:test";
import { abortColdUpload, archivePrefix, writeColdArchive } from "../src/cold-storage/archive.ts";
import { COLD_MANIFEST_BYTES, coldStorageErrors } from "../src/cold-storage/contracts.ts";
import type { ColdMachineIdentity, ColdObjectPut, ColdObjectRead, ColdStore, ColdStoreConfig } from "../src/cold-storage/contracts.ts";
import { s3RequestTarget, signS3Request } from "../src/cold-storage/sigv4.ts";
import { openColdStore } from "../src/cold-storage/store.ts";

const storeId = "9c47dd9d-e601-42c3-85b3-1d7048438ca4";
const hostId = "4ea1bcda-d448-48ba-90ee-c3bc39e2aef9";
const marker = ".canaveral-cold-store.json";
const markerBody = Buffer.from(JSON.stringify({ version: 1, storeId }));
const probePrefix = `canaveral-cold/v1/probes/${hostId}/`;
const integrity = { code: coldStorageErrors.integrity.code };
const unavailable = { code: coldStorageErrors.unavailable.code };
const uncertain = { code: coldStorageErrors.uncertain.code };
const hash = (bytes: Uint8Array | string) => createHash("sha256").update(bytes).digest("hex");

function objectBody(value: string): ColdObjectPut {
  const bytes = Buffer.from(value);
  return { bytes: bytes.length, sha256: hash(bytes), body: (async function* () { yield bytes; })() };
}

async function bodyText(read: ColdObjectRead | null): Promise<string> {
  assert.ok(read);
  const chunks = [];
  for await (const chunk of read.body) chunks.push(chunk);
  const bytes = Buffer.concat(chunks);
  assert.equal(bytes.length, read.bytes);
  return bytes.toString();
}

test("SigV4 matches the published AWS GET, PUT and list signatures", () => {
  // https://docs.aws.amazon.com/AmazonS3/latest/developerguide/sig-v4-header-based-auth.html#examples-signature-calculations
  const credentials = {
    accessKeyId: "AKIAIOSFODNN7EXAMPLE",
    secretAccessKey: "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY",
  };
  const common = { host: "examplebucket.s3.amazonaws.com", "x-amz-date": "20130524T000000Z",
    "x-amz-content-sha256": hash("") };
  const verify = (method: string, target: ReturnType<typeof s3RequestTarget>, headers: Record<string, string>, signature: string) => {
    assert.equal(signS3Request(method, target, headers, "us-east-1", credentials).split("Signature=")[1], signature);
  };
  verify("GET", s3RequestTarget("/test.txt"), { ...common, range: "bytes=0-9" },
    "f0e8bdb87c964420e857bd35b5d6ed310bd44f0170aba48dd91039c6036bdb41");
  verify("PUT", s3RequestTarget("/test$file.text"), { ...common, date: "Fri, 24 May 2013 00:00:00 GMT",
    "x-amz-content-sha256": hash("Welcome to Amazon S3."), "x-amz-storage-class": "REDUCED_REDUNDANCY" },
    "98ad721746da40c64f1a55b78f14c238d841ea1380cd77a1b5971af0ece108bd");
  verify("GET", s3RequestTarget("/", { prefix: "J", "max-keys": "2" }), common,
    "34b48302e7b5fa45bde8084f4b7868a86f0a534bc59db6670ed5711ef69dc6f7");
  // Derived vectors use literal canonical query and host lines with the same AWS example key.
  verify("GET", s3RequestTarget("/", { "list-type": "2", "continuation-token": "a/+= b" }), common,
    "b64746cb111511848d60be366cf76c8feccc18d450d5f82f4a7b9c63c9bcf538");
  verify("GET", s3RequestTarget("/test.txt"), { ...common, host: "examplebucket.s3.amazonaws.com:9443" },
    "1ee8802949c45883918dffa5ed17e3cc2ed7d7270728eba5b10ebc9a1b676d35");
  assert.equal(s3RequestTarget("/", { "x-a": "2", x: "1" }).query, "x=1&x-a=2");
});

async function hostFixture(t: TestContext) {
  const directory = await mkdtemp(join(tmpdir(), "canaveral-cold-store-"));
  const stateDirectory = join(directory, "state");
  const workingStorage = join(directory, "working");
  t.after(() => rm(directory, { recursive: true, force: true }));
  await Promise.all([mkdir(stateDirectory), mkdir(workingStorage)]);
  return { directory, context: { hostId, stateDirectory, workingStorage } };
}

async function directoryFixture(t: TestContext) {
  const { directory, context } = await hostFixture(t);
  const root = join(directory, "store");
  await mkdir(root);
  await writeFile(join(root, marker), markerBody);
  const config = { kind: "directory", storeId, root } as const;
  const store = await openColdStore(config, { ...context, sameDevice: () => false });
  t.after(() => store.close?.());
  return { root, config, context, store };
}

const access = "FixtureAccess";
const secret = "FixtureSigningSecret";
const session = "FixtureSession/+";
const region = "custom-fixture-1";
const bucket = "fixture-bucket";
const namespace = "cold/";
const cursor = "a+/= &b";
const xml = (value: string) => value.replaceAll("&", "&amp;").replaceAll("<", "&lt;");

function encodeFixture(value: string): string {
  let encoded = "";
  for (const byte of Buffer.from(value)) {
    const character = String.fromCharCode(byte);
    encoded += /[A-Za-z0-9._~-]/.test(character) ? character : "%" + byte.toString(16).padStart(2, "0").toUpperCase();
  }
  return encoded;
}

function verifyRequest(req: IncomingMessage, accessKey: string) {
  const auth = /^AWS4-HMAC-SHA256 Credential=([^/]+)\/(\d{8})\/custom-fixture-1\/s3\/aws4_request,SignedHeaders=([a-z0-9;-]+),Signature=([a-f0-9]{64})$/.exec(
    req.headers.authorization ?? "");
  assert.ok(auth);
  assert.equal(auth[1], accessKey);
  const signed = ["host", "x-amz-content-sha256", "x-amz-date", "x-amz-security-token"];
  if (req.method === "PUT") signed.push("content-length", "if-none-match");
  if (req.headers.range) signed.push("range");
  assert.equal(auth[3], signed.sort().join(";"));
  assert.equal(req.headers["x-amz-security-token"], session);
  const date = req.headers["x-amz-date"];
  assert.ok(typeof date === "string");
  assert.match(date, /^\d{8}T\d{6}Z$/);
  assert.equal(auth[2], date.slice(0, 8));
  const [path, query = ""] = req.url!.split("?");
  const segments = path!.split("/").map(decodeURIComponent);
  assert.ok(segments.every(segment => !segment.includes("/")));
  const decodedQuery = new Map<string, string>();
  const pairs = query ? query.split("&").map(pair => {
    const separator = pair.indexOf("=");
    assert.ok(separator > 0);
    const name = decodeURIComponent(pair.slice(0, separator));
    const value = decodeURIComponent(pair.slice(separator + 1));
    assert.ok(!decodedQuery.has(name));
    decodedQuery.set(name, value);
    return { name: encodeFixture(name), value: encodeFixture(value) };
  }) : [];
  const compare = (a: string, b: string) => a < b ? -1 : a > b ? 1 : 0;
  pairs.sort((a, b) => compare(a.name, b.name) || compare(a.value, b.value));
  const canonicalPath = segments.map(encodeFixture).join("/");
  const canonicalQuery = pairs.map(({ name, value }) => `${name}=${value}`).join("&");
  assert.equal(path, canonicalPath);
  assert.equal(query, canonicalQuery);
  const canonical = [req.method, canonicalPath, canonicalQuery, ...signed.map(name => `${name}:${req.headers[name]}`),
    "", auth[3], req.headers["x-amz-content-sha256"]].join("\n");
  const scope = `${auth[2]}/${region}/s3/aws4_request`;
  let key = Buffer.from("AWS4" + secret);
  for (const step of scope.split("/")) key = Buffer.from(createHmac("sha256", key).update(step).digest());
  assert.equal(auth[4], createHmac("sha256", key).update(`AWS4-HMAC-SHA256\n${date}\n${scope}\n${hash(canonical)}`).digest("hex"));
  return { path: segments.join("/"), query: decodedQuery };
}

async function s3Fixture(t: TestContext, virtual = false) {
  const { directory, context } = await hostFixture(t);
  // Static loopback TLS fixture avoids invoking openssl in the test runner.
  const cert = new URL("../../test/cold-storage-fixture.crt", import.meta.url);
  const key = new URL("../../test/cold-storage-fixture.key", import.meta.url);
  const objects = new Map<string, Buffer>([[namespace + marker, markerBody]]);
  const problems: unknown[] = [];
  const controls = {
    accessKey: access, faults: new Map<string, number>(), bucketMissing: false,
    listResponse: (body: string) => body, corruptProbe: false, truncate: "", wrongRange: "", ignoreRange: "",
    lastPut: "", putCount: 0, missingDelete: false, onRead: undefined as ((res: ServerResponse) => void) | undefined,
    onUpload: undefined as ((req: IncomingMessage) => void) | undefined,
    onPublished: undefined as ((res: ServerResponse) => void) | undefined,
    deleteCount: 0,
  };

  function sendError(res: ServerResponse, status: number, code: string) {
    res.writeHead(status, { "content-type": "application/xml" });
    res.end(`<Error><Code>${code}</Code><Message>A &amp; B</Message></Error>`);
  }

  async function handle(req: IncomingMessage, res: ServerResponse) {
    const { path, query } = verifyRequest(req, controls.accessKey);
    const port = (server.address() as AddressInfo).port;
    assert.equal(req.headers.host, `${virtual ? bucket + ".localhost" : "127.0.0.1"}:${port}`);
    const bucketPath = virtual ? "" : "/" + bucket;
    const key = path.slice(bucketPath.length + 1);
    if (req.method !== "PUT") assert.equal(req.headers["x-amz-content-sha256"], hash(""));
    if (controls.bucketMissing) {
      sendError(res, 404, "NoSuchBucket");
      return;
    }
    const fault = controls.faults.get(key);
    if (fault) {
      if (fault === 302) res.setHeader("Location", "https://localhost/redirect");
      sendError(res, fault, "FixtureError");
      return;
    }
    if (query.get("list-type") === "2") {
      assert.equal(req.method, "GET");
      assert.equal(path, bucketPath || "/");
      assert.equal(query.has("encoding-type"), false);
      assert.equal(query.get("max-keys"), "100");
      const prefix = query.get("prefix")!;
      const continuation = query.get("continuation-token");
      if (continuation) assert.equal(continuation, cursor);
      const keys = [...objects.keys()].filter(name => name.startsWith(prefix)).sort().slice(continuation ? 100 : 0);
      const page = keys.slice(0, 100);
      const more = keys.length > 100;
      const entries = page.map(name => `<Contents><Key>${xml(name)}</Key><Size>${objects.get(name)!.length}</Size></Contents>`);
      res.end(controls.listResponse(`<?xml version="1.0" encoding="UTF-8" standalone="yes"?><ListBucketResult xmlns="http://s3.amazonaws.com/doc/2006-03-01/">
        <Name>${bucket}</Name><Prefix>${xml(prefix)}</Prefix>
        <KeyCount>${page.length}</KeyCount><MaxKeys>100</MaxKeys><IsTruncated>${more}</IsTruncated>
        ${continuation ? `<ContinuationToken>${xml(continuation)}</ContinuationToken>` : ""}
        ${more ? `<NextContinuationToken>${xml(cursor)}</NextContinuationToken>` : ""}
        ${entries.join("")}</ListBucketResult>`));
      return;
    }
    assert.ok(path.startsWith(bucketPath + "/" + namespace));
    if (req.method === "PUT") {
      controls.putCount++;
      controls.lastPut = key;
      assert.equal(req.headers["if-none-match"], "*");
      const chunks = [];
      controls.onUpload?.(req);
      try { for await (const chunk of req) chunks.push(chunk); }
      catch (error) { if (!req.complete) return; throw error; }
      const bytes = Buffer.concat(chunks);
      assert.equal(req.headers["content-length"], String(bytes.length));
      assert.equal(req.headers["x-amz-content-sha256"], hash(bytes));
      if (objects.has(key)) return sendError(res, 412, "PreconditionFailed");
      objects.set(key, bytes);
      if (controls.onPublished) return controls.onPublished(res);
      res.setHeader("Content-Length", "0");
      res.end();
      return;
    }
    if (req.method === "DELETE") {
      controls.deleteCount++;
      if (controls.missingDelete && !objects.has(key)) return sendError(res, 404, "NoSuchKey");
      objects.delete(key);
      res.writeHead(204).end();
      return;
    }
    assert.ok(req.method === "GET" || req.method === "HEAD");
    const bytes = objects.get(key);
    if (!bytes) return sendError(res, 404, "NoSuchKey");
    if (req.method === "HEAD") {
      res.writeHead(200, { "Content-Length": bytes.length }).end();
    } else if (controls.onRead && key !== namespace + marker) {
      controls.onRead(res);
    } else if (controls.truncate === key) {
      res.writeHead(200, { "Content-Length": bytes.length + 10 });
      res.end(bytes);
    } else if (req.headers.range && controls.ignoreRange !== key) {
      const match = /^bytes=(\d+)-(\d+)$/.exec(req.headers.range);
      assert.ok(match);
      const start = Number(match[1]);
      const end = Number(match[2]);
      if (end >= bytes.length) return sendError(res, 416, "InvalidRange");
      const contentRange = controls.wrongRange === key ? `bytes ${start + 1}-${end + 1}/${bytes.length}` :
        `bytes ${start}-${end}/${bytes.length}`;
      res.writeHead(206, { "Content-Range": contentRange, "Content-Length": end - start + 1 });
      res.end(bytes.subarray(start, end + 1));
    } else {
      const body = controls.corruptProbe && key.startsWith(namespace + probePrefix) ? Buffer.alloc(bytes.length) : bytes;
      res.writeHead(200, { "Content-Length": body.length });
      res.end(body);
    }
  }

  const server = createServer({ cert: await readFile(cert), key: await readFile(key) }, (req, res) => {
    void handle(req, res).catch(error => { problems.push(error); res.destroy(); });
  });
  server.listen(0, "127.0.0.1");
  t.after(async () => {
    server.closeAllConnections();
    if (server.listening) await new Promise<void>(resolve => server.close(() => resolve()));
    assert.deepEqual(problems, []);
  });
  await once(server, "listening");
  const credentialsFile = join(directory, "credentials.json");
  const rotate = (accessKeyId: string) => writeFile(credentialsFile,
    JSON.stringify({ accessKeyId, secretAccessKey: secret, sessionToken: session }), { mode: 0o600 });
  await rotate(access);
  const caFile = join(directory, "fixture-ca.pem");
  await writeFile(caFile, await readFile(cert));
  const config = {
    kind: "s3", storeId, endpoint: `https://${virtual ? "localhost" : "127.0.0.1"}:${(server.address() as AddressInfo).port}`, region,
    bucket, prefix: "cold", pathStyle: !virtual, credentialsFile, caFile,
  } satisfies ColdStoreConfig;
  const store = await openColdStore(config, context);
  return { config, context, controls, store, objects, rotate };
}

async function roundTrip(store: ColdStore) {
  const key = "test/data.bin";
  assert.equal(await store.get(key), null);
  assert.equal(await store.head(key), null);
  await store.put(key, objectBody("abcdefgh"));
  assert.deepEqual(await store.head(key), { bytes: 8 });
  assert.equal(await bodyText(await store.get(key)), "abcdefgh");
  assert.equal(await bodyText(await store.get(key, { offset: 2, length: 3 })), "cde");
  await store.put(key, objectBody("abcdefgh"));
  await assert.rejects(store.put(key, objectBody("12345678")), integrity);
  assert.equal(await bodyText(await store.get(key)), "abcdefgh");
  assert.deepEqual(await store.list("test/"), { keys: [key], cursor: null });
  await store.delete(key);
  await store.delete(key);
  assert.equal(await store.get(key), null);
  await store.put("empty", objectBody(""));
  assert.equal(await bodyText(await store.get("empty")), "");
  for (const invalid of ["../escape", "/absolute", "a//b", "a/./b", "a/../b", "a%2fb", "a/B", marker]) {
    await assert.rejects(store.get(invalid), integrity);
  }
  await assert.rejects(store.put("too-large", { ...objectBody(""), bytes: COLD_MANIFEST_BYTES + 1 }), integrity);
}

test("directory store round trip and paged listing hide temporary files", async t => {
  const { store, root } = await directoryFixture(t);
  await roundTrip(store);
  await writeFile(join(root, ".canaveral-cold-tmp-leftover"), "partial");
  await mkdir(join(root, "page"));
  const keys = Array.from({ length: 103 }, (_, n) => `page/item-${String(n).padStart(3, "0")}`);
  await Promise.all(keys.map(key => writeFile(join(root, key), "")));
  const first = await store.list("page/");
  assert.deepEqual(first.keys, keys.slice(0, 100));
  assert.ok(first.cursor);
  assert.deepEqual(await store.list("page/", first.cursor), { keys: keys.slice(100), cursor: null });
  assert.deepEqual(await store.list(""), { keys: ["empty", ...keys.slice(0, 99)], cursor: keys[98] });
});

test("directory rejects same filesystem, symlink components, multi-link files and replaced roots", async t => {
  const { config, context, root, store } = await directoryFixture(t);
  await assert.rejects(openColdStore(config, context), unavailable);
  await symlink(context.workingStorage, join(root, "redirect"));
  await assert.rejects(store.get("redirect/absent"), integrity);
  await assert.rejects(store.put("redirect/write", objectBody("x")), integrity);
  await assert.rejects(store.list("redirect/"), integrity);
  await writeFile(join(root, "file"), "object");
  await assert.rejects(store.head("File"), integrity);
  await assert.rejects(store.delete("File"), integrity);
  assert.deepEqual(await store.head("file"), { bytes: 6 });
  await link(join(root, "file"), join(root, "second-link"));
  await assert.rejects(store.get("file"), integrity);
  await assert.rejects(store.delete("file"), integrity);
  await writeFile(join(root, marker), "{}");
  await assert.rejects(store.head("missing"), unavailable);
  await assert.rejects(openColdStore(config, { ...context, sameDevice: () => false }), unavailable);
  await rename(root, root + "-moved");
  await mkdir(root);
  await writeFile(join(root, marker), markerBody);
  await assert.rejects(store.head("missing"), unavailable);
  await assert.rejects(store.put("new", objectBody("x")), unavailable);
});

async function seedPublication(root: string, stateDirectory: string) {
  const id = "40dec844-54fb-4751-b199-a764d9dfbd63";
  const temp = join(root, ".canaveral-cold-tmp-" + id);
  const parent = join(root, "objects");
  const final = join(parent, "final");
  await mkdir(parent);
  await writeFile(temp, "published");
  await link(temp, final);
  const journal = join(stateDirectory, `cold-publish-${storeId}-${id}`);
  const inode = (await lstat(temp, { bigint: true })).ino.toString();
  const key = "objects/final";
  await writeFile(journal, JSON.stringify({ key, inode }), { mode: 0o600 });
  return { temp, parent, final, key };
}

test("directory reloads an untracked two-link publication on head", async t => {
  const { root, context, store } = await directoryFixture(t);
  const { key, temp } = await seedPublication(root, context.stateDirectory);
  assert.deepEqual(await store.head(key), { bytes: 9 });
  await assert.rejects(lstat(temp), { code: "ENOENT" });
  assert.deepEqual(await readdir(context.stateDirectory), []);
});

test("directory lists a proven publication pair and recovers it lazily", async t => {
  const { root, config, context, store } = await directoryFixture(t);
  const { key, temp } = await seedPublication(root, context.stateDirectory);
  assert.deepEqual(await store.list("objects/"), { keys: [key], cursor: null });
  assert.equal((await lstat(temp)).nlink, 2);
  await store.close?.();
  const reopened = await openColdStore(config, { ...context, sameDevice: () => false });
  t.after(() => reopened.close?.());
  assert.equal((await lstat(temp)).nlink, 2);
  assert.deepEqual(await reopened.head(key), { bytes: 9 });
  assert.equal(await bodyText(await reopened.get(key)), "published");
  await assert.rejects(lstat(temp), { code: "ENOENT" });
  assert.deepEqual(await readdir(context.stateDirectory), []);
});

test("directory flushes the final parent and rechecks the publication inode before unlink", async t => {
  const { root, context, store } = await directoryFixture(t);
  const { temp, parent, final, key } = await seedPublication(root, context.stateDirectory);
  const calls: string[] = [];
  let changed = true;
  const { open: realOpen, lstat: realLstat, unlink: realUnlink } = fsPromises;
  const opened = t.mock.method(fsPromises, "open", async (...args: Parameters<typeof realOpen>) => {
    const file = await realOpen(...args);
    if (args[0] === parent) {
      const sync = file.sync.bind(file);
      file.sync = async () => { await sync(); calls.push("sync parent"); };
    }
    return file;
  });
  const inspected = t.mock.method(fsPromises, "lstat", async (...args: Parameters<typeof realLstat>) => {
    const identity = await realLstat(...args);
    if (calls.includes("sync parent")) {
      if (args[0] === parent) calls.push("walk parent");
      if (args[0] === final) {
        calls.push("check final inode");
        assert.equal(typeof identity.ino, "bigint");
        if (changed) identity.ino = (identity.ino as bigint) + 1n;
      }
    }
    return identity;
  });
  const removed = t.mock.method(fsPromises, "unlink", async (path: Parameters<typeof realUnlink>[0]) => {
    if (path === temp) calls.push("unlink temporary");
    await realUnlink(path);
  });
  syncBuiltinESMExports();
  try {
    await assert.rejects(store.head(key), { ...unavailable, retryable: true, message: "Cold storage publication is pending." });
    assert.deepEqual(calls, ["sync parent", "walk parent", "check final inode"]);
    assert.equal((await realLstat(temp)).nlink, 2);
    assert.equal((await readdir(context.stateDirectory)).length, 1);
    calls.length = 0;
    changed = false;
    assert.deepEqual(await store.head(key), { bytes: 9 });
    assert.deepEqual(calls.slice(0, 4), ["sync parent", "walk parent", "check final inode", "unlink temporary"]);
  } finally { opened.mock.restore(); inspected.mock.restore(); removed.mock.restore(); syncBuiltinESMExports(); }
});

test("directory refuses filesystems without working hard links at open and preflight", async t => {
  const { store, config, context, root } = await directoryFixture(t);
  let linkError = "ENOTSUP";
  const unsupported = t.mock.method(fsPromises, "link", async () => {
    throw Object.assign(new Error("Fixture filesystem cannot hard-link."), { code: linkError });
  });
  syncBuiltinESMExports();
  try {
    await assert.rejects(openColdStore(config, { ...context, sameDevice: () => false }), unavailable);
    await assert.rejects(store.preflight(), unavailable);
    await assert.rejects(store.put("fallback", objectBody("existing")), unavailable);
    assert.equal(await store.head("fallback"), null);
    for (const code of ["ENOSPC", "EDQUOT"]) {
      linkError = code;
      await assert.rejects(store.preflight(), { code: coldStorageErrors.full.code });
    }
    linkError = "ETIMEDOUT";
    await assert.rejects(store.preflight(), { ...unavailable, message: "Cold storage is unavailable." });
    assert.deepEqual(await readdir(root), [marker]);
    assert.deepEqual(await readdir(context.stateDirectory), []);
  } finally { unsupported.mock.restore(); syncBuiltinESMExports(); }
});

test("directory cleans staging after caller abort while retaining the queue slot", async t => {
  const { store, root, context } = await directoryFixture(t);
  const controller = new AbortController();
  const staged = Promise.withResolvers<void>();
  const continueBody = Promise.withResolvers<void>();
  const body = (async function* () {
    staged.resolve();
    await continueBody.promise;
    yield Buffer.from("data");
  })();
  const put = assert.rejects(store.put("aborted", { ...objectBody("data"), body }, controller.signal), unavailable);
  await staged.promise;
  assert.equal((await readdir(context.stateDirectory)).length, 1);
  controller.abort();
  continueBody.resolve();
  await put;
  assert.equal(await store.head("unrelated"), null);
  assert.deepEqual(await readdir(context.stateDirectory), []);
  assert.deepEqual(await readdir(root), [marker]);
});

test("directory records staging before writing and keeps the primary error if cleanup fails", async t => {
  const { store, root, context } = await directoryFixture(t);
  const realUnlink = fsPromises.unlink;
  const blocked = t.mock.method(fsPromises, "unlink", async (path: Parameters<typeof realUnlink>[0]) => {
    if (typeof path === "string" && path.startsWith(join(root, ".canaveral-cold-tmp-"))) throw new Error("Fixture unlink failed.");
    await realUnlink(path);
  });
  syncBuiltinESMExports();
  const body = (async function* () {
    const [journal] = await readdir(context.stateDirectory);
    assert.ok(journal && journal.startsWith("cold-publish-"));
    assert.deepEqual(JSON.parse(await readFile(join(context.stateDirectory, journal), "utf8")), { key: "staged" });
    yield Buffer.from("wrong");
  })();
  try { await assert.rejects(store.put("staged", { ...objectBody("right"), body }), integrity); }
  finally { blocked.mock.restore(); syncBuiltinESMExports(); }
  assert.equal((await readdir(context.stateDirectory)).length, 1);
  assert.equal(await store.head("staged"), null);
  assert.deepEqual(await readdir(context.stateDirectory), []);
  assert.deepEqual(await readdir(root), [marker]);
});

test("directory timeout rejects queued and new work until the blocked call settles", async t => {
  const { store, root } = await directoryFixture(t);
  const realLstat = fsPromises.lstat;
  const identity = await realLstat(root, { bigint: true });
  const entered = Promise.withResolvers<void>();
  const release = Promise.withResolvers<void>();
  const blocked = t.mock.method(fsPromises, "lstat", async (...args: Parameters<typeof realLstat>) => {
    if (args[0] === root) {
      entered.resolve();
      await release.promise;
      return identity;
    }
    return realLstat(...args);
  });
  syncBuiltinESMExports();
  t.mock.timers.enable({ apis: ["setTimeout"] });
  try {
    const first = assert.rejects(store.head("first"), unavailable);
    await entered.promise;
    const second = assert.rejects(store.head("second"), unavailable);
    const queued = new AbortController();
    const cancelled = assert.rejects(store.head("cancelled", queued.signal), unavailable);
    queued.abort();
    await cancelled;
    t.mock.timers.tick(30_000);
    await Promise.all([first, second]);
    await assert.rejects(store.list(""), unavailable);
    assert.equal(blocked.mock.callCount(), 1);
  } finally {
    blocked.mock.restore();
    syncBuiltinESMExports();
    t.mock.timers.reset();
    release.resolve();
  }
  await new Promise<void>(resolve => setImmediate(resolve));
  assert.equal(await store.head("missing"), null);
});

test("S3 round trip and opaque ListObjectsV2 pagination", async t => {
  const { store, objects, controls } = await s3Fixture(t);
  await roundTrip(store);
  assert.equal(controls.putCount, 2);
  controls.onUpload = () => objects.set(namespace + "competing", Buffer.from("identical"));
  await store.put("competing", objectBody("identical"));
  assert.equal(await bodyText(await store.get("competing")), "identical");
  controls.onUpload = undefined;
  const keys = Array.from({ length: 103 }, (_, n) => `page/item-${String(n).padStart(3, "0")}`);
  for (const key of keys) objects.set(namespace + key, Buffer.from("a"));
  const first = await store.list("page/");
  assert.deepEqual(first, { keys: keys.slice(0, 100), cursor });
  assert.deepEqual(await store.list("page/", first.cursor!), { keys: keys.slice(100), cursor: null });
  controls.listResponse = body => body.replace(/<KeyCount>\d+<\/KeyCount>/, "");
  assert.deepEqual(await store.list("page/", first.cursor!), { keys: keys.slice(100), cursor: null });
  for (const corrupt of [
    (body: string) => body + "<unclosed>",
    (body: string) => body.replace(`<Name>${bucket}</Name>`, "<Name>wrong-bucket</Name>"),
    (body: string) => body.replace("<KeyCount>100</KeyCount>", "<KeyCount>99</KeyCount>"),
    (body: string) => body.replace(/<NextContinuationToken>.*?<\/NextContinuationToken>/, ""),
    (body: string) => body.replace("cold/page/item-000", "cold/outside"),
    (body: string) => body.replace("cold/page/item-000", "cold/page/UPPER"),
  ]) {
    controls.listResponse = corrupt;
    await assert.rejects(store.list("page/"), unavailable);
  }
});

test("S3 distinguished absence and refused incomplete or unexpected responses", async t => {
  const { store, objects, controls } = await s3Fixture(t);
  assert.equal(await store.head("missing"), null);
  assert.equal(await store.get("missing"), null);
  controls.missingDelete = true;
  await store.delete("missing");
  controls.faults.set(namespace + "other-404", 404);
  await assert.rejects(store.delete("other-404"), uncertain);
  controls.bucketMissing = true;
  await assert.rejects(store.head("missing"), unavailable);
  await assert.rejects(store.get("missing"), unavailable);
  controls.bucketMissing = false;
  for (const status of [403, 500, 302]) {
    controls.faults.set(namespace + "fault", status);
    await assert.rejects(store.get("fault"), unavailable);
    await assert.rejects(store.head("fault"), unavailable);
  }
  objects.set(namespace + "object", Buffer.from("abcdef"));
  controls.truncate = namespace + "object";
  await assert.rejects(bodyText(await store.get("object")), unavailable);
  controls.truncate = "";
  controls.ignoreRange = namespace + "object";
  await assert.rejects(store.get("object", { offset: 1, length: 2 }), unavailable);
  controls.ignoreRange = "";
  controls.wrongRange = namespace + "object";
  await assert.rejects(store.get("object", { offset: 1, length: 2 }), integrity);
  objects.set(namespace + marker, Buffer.from("{}"));
  await assert.rejects(store.head("missing"), unavailable);
  objects.delete(namespace + marker);
  await assert.rejects(store.get("missing"), unavailable);
});

test("S3 requires trusted TLS and safe credentials and rereads rotation", async t => {
  const { store, config, context, controls, rotate } = await s3Fixture(t);
  assert.equal(await store.head("missing"), null);
  await chmod(config.credentialsFile, 0o644);
  await assert.rejects(store.head("missing"), unavailable);
  await chmod(config.credentialsFile, 0o600);
  const file = await open(config.credentialsFile);
  const stat = file.stat;
  const owner = t.mock.method(Object.getPrototypeOf(file) as typeof file, "stat", async function (this: typeof file) {
    const result = await stat.call(this);
    assert.ok(result);
    result.uid++;
    return result;
  });
  try {
    await assert.rejects(store.head("missing"), unavailable);
  } finally { owner.mock.restore(); await file.close(); }
  const real = config.credentialsFile + ".real";
  await rename(config.credentialsFile, real);
  await symlink(real, config.credentialsFile);
  await assert.rejects(store.head("missing"), unavailable);
  await rm(config.credentialsFile);
  await rename(real, config.credentialsFile);
  await link(config.credentialsFile, real);
  await assert.rejects(store.head("missing"), unavailable);
  await rm(real);
  await rotate("FixtureRotated");
  controls.accessKey = "FixtureRotated";
  assert.equal(await store.head("missing"), null);
  await assert.rejects(openColdStore({ ...config, endpoint: config.endpoint.replace("https:", "http:") }, context), unavailable);
  const { caFile: _caFile, ...untrusted } = config;
  await assert.rejects((await openColdStore(untrusted, context)).head("missing"), unavailable);
  await chmod(config.caFile, 0o666);
  await assert.rejects(store.head("missing"), unavailable);
  await chmod(config.caFile, 0o644);
  const actualCa = config.caFile + ".real";
  await rename(config.caFile, actualCa);
  await symlink(actualCa, config.caFile);
  await assert.rejects(store.head("missing"), unavailable);
});

test("S3 virtual hosting verifies the bucket hostname and signs its non-default port", async t => {
  const { store, config, context } = await s3Fixture(t, true);
  await assert.rejects(openColdStore({ ...config, bucket: "part.bucket" }, context), unavailable);
  const realRequest = https.request;
  const resolved = t.mock.method(https, "request", (origin: URL, options: RequestOptions) => {
    assert.equal(origin.hostname, bucket + ".localhost");
    return realRequest(origin, {
      ...options, family: 4,
      lookup(hostname, _options, callback) {
        assert.equal(hostname, bucket + ".localhost");
        callback(null, "127.0.0.1", 4);
      },
    });
  });
  syncBuiltinESMExports();
  try { await roundTrip(store); }
  finally { resolved.mock.restore(); syncBuiltinESMExports(); }
});

test("S3 closes an abandoned GET body with the socket idle timer disabled", { timeout: 5000 }, async t => {
  const { store, objects, controls } = await s3Fixture(t);
  objects.set(namespace + "paused", Buffer.from("data"));
  const closed = Promise.withResolvers<void>();
  controls.onRead = response => {
    response.socket?.once("close", closed.resolve);
    response.writeHead(200, { "Content-Length": 4 });
    response.write("d");
  };
  const idle = t.mock.method(ClientRequest.prototype, "setTimeout", function (this: ClientRequest) { return this; });
  t.mock.timers.enable({ apis: ["setTimeout"] });
  try {
    const read = await store.get("paused");
    assert.ok(read);
    t.mock.timers.tick(30_000);
    await closed.promise;
    await assert.rejects(bodyText(read), unavailable);
  } finally { idle.mock.restore(); t.mock.timers.reset(); }
});

test("S3 aborts a streaming PUT and reconciles a mismatched declared digest", async t => {
  const { store, controls, objects } = await s3Fixture(t);
  const abort = new AbortController();
  controls.onUpload = req => req.once("data", () => abort.abort());
  const aborted = once(abort.signal, "abort");
  const body = (async function* () {
    yield Buffer.from("first");
    await aborted;
    yield Buffer.from("second");
  })();
  await assert.rejects(store.put("aborted", { ...objectBody("firstsecond"), body }, abort.signal), uncertain);
  assert.ok(abort.signal.aborted);
  assert.equal(await store.head("aborted"), null);

  controls.onUpload = undefined;
  const wrong = { ...objectBody("some data"), sha256: hash("different") };
  await assert.rejects(store.put("mismatch", wrong), integrity);
  assert.equal(await store.get("mismatch"), null);
  assert.ok(!objects.has(namespace + "mismatch"));

  let exposed: () => void;
  const exposedPartial = new Promise<void>(resolve => { exposed = resolve; });
  controls.onUpload = req => req.once("data", () => {
    objects.set(namespace + "partial", Buffer.from("incorrect"));
    exposed();
  });
  const corrupt = (async function* () {
    yield Buffer.from("some");
    await exposedPartial;
    yield Buffer.from(" data");
  })();
  await assert.rejects(store.put("partial", { ...wrong, body: corrupt }), uncertain);
  assert.equal(objects.get(namespace + "partial")?.toString(), "incorrect");
});

for (const outcome of ["incomplete body", "late response", "lost response"] as const) {
  test(`S3 park abort with ${outcome}`, { timeout: 5000 }, async t => {
    const { store, controls, objects, context, config } = await s3Fixture(t);
    const binding = { hostId, storeId, machineId: randomUUID(), archiveId: randomUUID(), requestId: randomUUID(),
      generation: 1, assignmentSha256: hash("assignment") };
    const prefix = archivePrefix(binding);
    await store.put(prefix + "first", objectBody("stored"));
    const writer = new AbortController();
    const reading = Promise.withResolvers<void>();
    const response = Promise.withResolvers<ServerResponse>();
    const continueBody = Promise.withResolvers<void>();
    const object = objectBody("second");
    if (outcome === "incomplete body") {
      controls.onUpload = req => req.once("data", reading.resolve);
      object.body = (async function* () {
        yield Buffer.from("second");
        await continueBody.promise;
      })();
    } else controls.onPublished = response.resolve;

    const writing = assert.rejects(store.put(prefix + "second", object, writer.signal), uncertain);
    let incoming: ServerResponse | undefined;
    if (outcome === "incomplete body") await reading.promise;
    else incoming = await response.promise;
    writer.abort();
    continueBody.resolve();
    const settling = store.settleWrites!(t.signal, prefix).then(() => true, () => false);
    if (outcome === "late response") incoming!.writeHead(200, { "Content-Length": 0 }).end();
    if (outcome === "lost response") incoming!.destroy();
    const writesSettled = await settling;
    await writing;
    assert.equal(writesSettled, outcome !== "lost response");
    if (!writesSettled) {
      const reopened = await openColdStore(config, context);
      await assert.rejects(reopened.settleWrites!(t.signal, prefix), uncertain);
      await reopened.settleWrites!(t.signal, archivePrefix({ ...binding, archiveId: randomUUID() }));
    }
    const result = await abortColdUpload({ store, binding, writesSettled, pin: null, abortId: randomUUID(),
      journalDirectory: join(await realpath(context.stateDirectory), "archive"), signal: t.signal });
    assert.equal(result.uploadDisposition, writesSettled ? "deleted" : "tombstoned");
    assert.deepEqual((await store.list(prefix)).keys, writesSettled ? [] : [prefix + "first", prefix + "second"]);
    assert.equal(controls.deleteCount, outcome === "lost response" ? 0 : outcome === "late response" ? 2 : 1);
    assert.equal(objects.size, writesSettled ? 1 : 3);
  });
}

test("S3 verifies a retried PUT before clearing only its marker", { timeout: 5000 }, async t => {
  const { store, controls, context, config } = await s3Fixture(t);
  const prefix = archivePrefix({ hostId, storeId, machineId: randomUUID(), archiveId: randomUUID() });
  controls.onPublished = response => response.destroy();
  await assert.rejects(store.put(prefix + "first", objectBody("stored first")), uncertain);
  await assert.rejects(store.put(prefix + "second", objectBody("stored second")), uncertain);
  const reopened = await openColdStore(config, context);
  await assert.rejects(reopened.put(prefix + "first", objectBody("wrong bytes!")), integrity);
  assert.equal((await readdir(context.stateDirectory)).length, 2);
  await reopened.put(prefix + "first", objectBody("stored first"));
  assert.equal((await readdir(context.stateDirectory)).length, 1);
  await assert.rejects(reopened.settleWrites!(t.signal, prefix), uncertain);
  await reopened.put(prefix + "second", objectBody("stored second"));
  await reopened.settleWrites!(t.signal, prefix);
  assert.deepEqual(await readdir(context.stateDirectory), []);
  assert.equal(controls.putCount, 2);
});

test("S3 resumes an archive after lost chunk and manifest replies and can delete it on park abort", { timeout: 5000 }, async t => {
  const { store, controls, context, config } = await s3Fixture(t);
  const state = await realpath(context.stateDirectory);
  const binding = { hostId, storeId, machineId: randomUUID(), archiveId: randomUUID(), requestId: randomUUID(),
    generation: 1, assignmentSha256: hash("assignment") };
  const prefix = archivePrefix(binding);
  const machine: ColdMachineIdentity = { ...binding, ownerId: null, name: "Fixture", diskGiB: 1,
    template: { id: "fixture", revision: "1", arch: "arm64" } };
  const sourcePath = join(await realpath(context.workingStorage), "disk.img");
  await writeFile(sourcePath, "disk bytes", { mode: 0o600 });
  const upload = { binding, machine, journalDirectory: join(state, "archive"), producerVersion: "0.8.0",
    sources: [{ path: "storage/native/disk.img", sourcePath }], signal: t.signal };
  controls.onPublished = response => response.destroy();
  await assert.rejects(writeColdArchive({ ...upload, store }), uncertain);
  await assert.rejects(store.settleWrites!(t.signal, prefix), uncertain);
  const reopened = await openColdStore(config, context);
  await assert.rejects(writeColdArchive({ ...upload, store: reopened }), uncertain);
  await assert.rejects(reopened.settleWrites!(t.signal, prefix), uncertain);
  const { archive } = await writeColdArchive({ ...upload, store: reopened });
  assert.equal(controls.putCount, 2);
  await reopened.settleWrites!(t.signal, prefix);
  assert.deepEqual(await abortColdUpload({ ...upload, store: reopened, pin: archive, abortId: randomUUID(), writesSettled: true }),
    { prefix, uploadDisposition: "deleted" });
  assert.deepEqual((await reopened.list(prefix)).keys, []);
});

test("S3 park abort ignores an in-flight PUT in another archive", { timeout: 5000 }, async t => {
  const { store, controls, context } = await s3Fixture(t);
  const binding = { hostId, storeId, machineId: randomUUID(), archiveId: randomUUID(), requestId: randomUUID(),
    generation: 1, assignmentSha256: hash("assignment") };
  const prefix = archivePrefix(binding);
  const otherPrefix = archivePrefix({ ...binding, archiveId: randomUUID() });
  await store.put(prefix + "first", objectBody("stored"));
  const otherResponse = Promise.withResolvers<ServerResponse>();
  controls.onPublished = otherResponse.resolve;
  const otherWrite = assert.rejects(store.put(otherPrefix + "first", objectBody("other archive")), uncertain);
  const pendingResponse = await otherResponse.promise;
  try {
    // Keep the other PUT open until the target archive has been erased.
    await store.settleWrites!(t.signal, prefix);
    assert.deepEqual(await abortColdUpload({ store, binding, writesSettled: true, pin: null, abortId: randomUUID(),
      journalDirectory: join(await realpath(context.stateDirectory), "archive"), signal: t.signal }),
    { prefix, uploadDisposition: "deleted" });
    assert.deepEqual((await store.list(prefix)).keys, []);
  } finally { pendingResponse.destroy(); }
  await otherWrite;
  await assert.rejects(store.settleWrites!(t.signal, otherPrefix), uncertain);
  assert.deepEqual((await store.list(otherPrefix)).keys, [otherPrefix + "first"]);
});

test("directory preflight leaves a journal on failure and cleans probes on rerun", async t => {
  const { store, root, context } = await directoryFixture(t);
  await store.preflight();
  assert.deepEqual(await readdir(context.stateDirectory), []);
  const probes = join(root, probePrefix.slice(0, -1));
  await rm(probes, { recursive: true });
  await symlink(context.workingStorage, probes);
  await assert.rejects(store.preflight(), integrity);
  assert.equal((await readdir(context.stateDirectory)).length, 1);
  await rm(probes);
  const journal = (await readdir(context.stateDirectory))[0]!;
  const leftover = probePrefix + journal.slice(-36);
  await store.put(leftover, objectBody("stale"));
  await store.preflight();
  assert.equal(await store.head(leftover), null);
  assert.deepEqual(await readdir(context.stateDirectory), []);
});

test("S3 preflight leaves a journal on failed verification and cleans probes on rerun", async t => {
  const { store, objects, controls, context } = await s3Fixture(t);
  await store.preflight();
  assert.deepEqual(await readdir(context.stateDirectory), []);
  controls.corruptProbe = true;
  await assert.rejects(store.preflight(), integrity);
  const leftover = controls.lastPut;
  assert.ok(objects.has(leftover));
  assert.equal((await readdir(context.stateDirectory)).length, 1);
  controls.corruptProbe = false;
  await store.preflight();
  assert.ok(!objects.has(leftover));
  assert.deepEqual([...objects.keys()], [namespace + marker]);
  assert.deepEqual(await readdir(context.stateDirectory), []);
});
