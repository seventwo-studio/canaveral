import assert from "node:assert/strict";
import { createHash, createHmac } from "node:crypto";
import fsPromises from "node:fs/promises";
import { chmod, link, lstat, mkdir, mkdtemp, open, readFile, readdir, rename, rm, symlink, writeFile } from "node:fs/promises";
import type { IncomingMessage, ServerResponse } from "node:http";
import { createServer } from "node:https";
import { syncBuiltinESMExports } from "node:module";
import type { AddressInfo } from "node:net";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { once } from "node:events";
import { test } from "node:test";
import type { TestContext } from "node:test";
import { COLD_MANIFEST_BYTES, coldStorageErrors } from "../src/cold-storage/contracts.ts";
import type { ColdObjectPut, ColdObjectRead, ColdStore, ColdStoreConfig } from "../src/cold-storage/contracts.ts";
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

function verifyRequest(req: IncomingMessage, accessKey: string): void {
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
  assert.ok(path!.startsWith("/" + bucket));
  assert.equal(query.split("&").sort().join("&"), query);
  const canonical = [req.method, path, query, ...signed.map(name => `${name}:${req.headers[name]}`),
    "", auth[3], req.headers["x-amz-content-sha256"]].join("\n");
  const scope = `${auth[2]}/${region}/s3/aws4_request`;
  let key = Buffer.from("AWS4" + secret);
  for (const step of scope.split("/")) key = Buffer.from(createHmac("sha256", key).update(step).digest());
  assert.equal(auth[4], createHmac("sha256", key).update(`AWS4-HMAC-SHA256\n${date}\n${scope}\n${hash(canonical)}`).digest("hex"));
}

async function s3Fixture(t: TestContext) {
  const { directory, context } = await hostFixture(t);
  // Static loopback TLS fixture avoids invoking openssl in the test runner.
  const cert = new URL("../../test/cold-storage-fixture.crt", import.meta.url);
  const key = new URL("../../test/cold-storage-fixture.key", import.meta.url);
  const objects = new Map<string, Buffer>([[namespace + marker, markerBody]]);
  const problems: unknown[] = [];
  const controls = {
    accessKey: access, faults: new Map<string, number>(), bucketMissing: false, malformedList: false,
    corruptProbe: false, truncate: "", ignoreRange: "", lastPut: "", putCount: 0,
    onUpload: undefined as ((req: IncomingMessage) => void) | undefined,
  };

  function sendError(res: ServerResponse, status: number, code: string) {
    res.writeHead(status, { "content-type": "application/xml" });
    res.end(`<Error><Code>${code}</Code><Message>A &amp; B</Message></Error>`);
  }

  async function handle(req: IncomingMessage, res: ServerResponse) {
    verifyRequest(req, controls.accessKey);
    const url = new URL(req.url!, "https://localhost");
    const key = url.pathname.slice(bucket.length + 2);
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
    if (url.searchParams.get("list-type") === "2") {
      assert.equal(req.method, "GET");
      assert.equal(url.pathname, "/" + bucket);
      assert.equal(url.searchParams.get("encoding-type"), "url");
      assert.equal(url.searchParams.get("max-keys"), "100");
      const prefix = url.searchParams.get("prefix")!;
      const continuation = url.searchParams.get("continuation-token");
      if (continuation) assert.equal(continuation, cursor);
      const keys = [...objects.keys()].filter(name => name.startsWith(prefix)).sort().slice(continuation ? 100 : 0);
      const page = keys.slice(0, 100);
      const more = keys.length > 100;
      const entries = page.map(name => `<Contents><Key>${encodeURIComponent(name).replaceAll(".", "%2E")}</Key><Size>${objects.get(name)!.length}</Size></Contents>`);
      res.end(`<?xml version="1.0" encoding="UTF-8"?><ListBucketResult xmlns="http://s3.amazonaws.com/doc/2006-03-01/">
        <Name>${bucket}</Name><EncodingType>url</EncodingType><Prefix>${encodeURIComponent(prefix)}</Prefix>
        <KeyCount>${page.length}</KeyCount><MaxKeys>100</MaxKeys><IsTruncated>${more}</IsTruncated>
        ${continuation ? `<ContinuationToken>${xml(continuation)}</ContinuationToken>` : ""}
        ${more ? `<NextContinuationToken>${xml(cursor)}</NextContinuationToken>` : ""}
        ${entries.join("")}</ListBucketResult>${controls.malformedList ? "<unclosed>" : ""}`);
      return;
    }
    assert.ok(key.startsWith(namespace));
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
      res.setHeader("Content-Length", "0");
      res.end();
      return;
    }
    if (req.method === "DELETE") {
      objects.delete(key);
      res.writeHead(204).end();
      return;
    }
    assert.ok(req.method === "GET" || req.method === "HEAD");
    const bytes = objects.get(key);
    if (!bytes) return sendError(res, 404, "NoSuchKey");
    if (req.method === "HEAD") {
      res.writeHead(200, { "Content-Length": bytes.length }).end();
    } else if (controls.truncate === key) {
      res.writeHead(200, { "Content-Length": bytes.length + 10 });
      res.end(bytes);
    } else if (req.headers.range && controls.ignoreRange !== key) {
      const match = /^bytes=(\d+)-(\d+)$/.exec(req.headers.range);
      assert.ok(match);
      const start = Number(match[1]);
      const end = Number(match[2]);
      if (end >= bytes.length) return sendError(res, 416, "InvalidRange");
      res.writeHead(206, { "Content-Range": `bytes ${start}-${end}/${bytes.length}`, "Content-Length": end - start + 1 });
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
  const config = {
    kind: "s3", storeId, endpoint: `https://127.0.0.1:${(server.address() as AddressInfo).port}`, region,
    bucket, prefix: "cold", pathStyle: true, credentialsFile, caFile: cert.pathname,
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
  for (const invalid of ["../escape", "/absolute", "a//b", "a/./b", "a/../b", "a%2fb", marker]) {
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
  assert.equal(await store.head("File"), null);
  await store.delete("File");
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

test("directory reopen recovers an exact journaled publication pair", async t => {
  const { root, config, context, store } = await directoryFixture(t);
  const id = "40dec844-54fb-4751-b199-a764d9dfbd63";
  const temp = join(root, ".canaveral-cold-tmp-" + id);
  await writeFile(temp, "published");
  await link(temp, join(root, "final"));
  const journal = join(context.stateDirectory, `cold-publish-${storeId}-${id}`);
  const inode = (await lstat(temp, { bigint: true })).ino.toString();
  await writeFile(journal, JSON.stringify({ key: "final", inode }), { mode: 0o600 });
  await assert.rejects(store.head("final"), integrity);
  const reopened = await openColdStore(config, { ...context, sameDevice: () => false });
  assert.equal(await bodyText(await reopened.get("final")), "published");
  await assert.rejects(lstat(temp), { code: "ENOENT" });
  assert.deepEqual(await readdir(context.stateDirectory), []);
});

test("directory fallback uses exclusive creation when hard links are unsupported", async t => {
  const { store, context } = await directoryFixture(t);
  const unsupported = t.mock.method(fsPromises, "link", async () => {
    throw Object.assign(new Error("Fixture filesystem cannot hard-link."), { code: "ENOTSUP" });
  });
  syncBuiltinESMExports();
  try {
    await store.put("fallback", objectBody("existing"));
    await store.put("fallback", objectBody("existing"));
    await assert.rejects(store.put("fallback", objectBody("different")), integrity);
    assert.equal(await bodyText(await store.get("fallback")), "existing");
    assert.deepEqual(await readdir(context.stateDirectory), []);
  } finally { unsupported.mock.restore(); syncBuiltinESMExports(); }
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
  controls.malformedList = true;
  await assert.rejects(store.list("page/"), unavailable);
});

test("S3 distinguished absence and refused incomplete or unexpected responses", async t => {
  const { store, objects, controls } = await s3Fixture(t);
  assert.equal(await store.head("missing"), null);
  assert.equal(await store.get("missing"), null);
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
  await assert.rejects(store.put("partial", { ...wrong, body: corrupt }), integrity);
  assert.ok(!objects.has(namespace + "partial"));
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
