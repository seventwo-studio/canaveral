import { createHash, randomUUID } from "node:crypto";
import { addAbortListener } from "node:events";
import { readdir, unlink, writeFile } from "node:fs/promises";
import type { ClientRequest, IncomingMessage } from "node:http";
import { request } from "node:https";
import { isIP } from "node:net";
import { join } from "node:path";
import { getCACertificates } from "node:tls";
import { parseColdS3Credentials } from "../protocol/cold-storage.ts";
import type { ColdObjectHead, ColdObjectPage, ColdObjectPut, ColdObjectRange, ColdObjectRead, ColdStore, ColdStoreConfig } from "../protocol/cold-storage.ts";
import { emptyPayloadHash, s3RequestTarget, signS3Request } from "./sigv4.ts";
import { parseS3Page, s3ErrorCode } from "./s3-xml.ts";
import {
  checkKey, checkPrefix, checkPut, codeIs, digest, mapStoreError, markerKey, pageSize,
  rangeEnd, readSmallFile, storeError, syncColdDirectory, verifiedBody, verifyMarker,
} from "./store-common.ts";

type Config = Extract<ColdStoreConfig, { kind: "s3" }>;
const idleTimeoutMs = 30_000;
const overallTimeoutMs = 30 * 60_000;
const identityTtlMs = 30_000;
const archiveKey = /^canaveral-cold\/v1\/hosts\/[^/]+\/machines\/[^/]+\/archives\/[^/]+\//;
type ObjectIdentity = Pick<ColdObjectPut, "bytes" | "sha256">;

function lengthHeader(response: IncomingMessage): number {
  const raw = response.headers["content-length"];
  if (typeof raw !== "string" || !/^\d+$/.test(raw) || !Number.isSafeInteger(Number(raw))) {
    throw storeError("unavailable", "Invalid cold storage response length.");
  }
  return Number(raw);
}

async function smallResponse(response: IncomingMessage, limit: number): Promise<Buffer> {
  const chunks: Buffer[] = [];
  let bytes = 0;
  try {
    for await (const chunk of response) {
      bytes += chunk.length;
      if (bytes > limit) throw storeError("unavailable", "Cold storage response exceeds its limit.");
      chunks.push(chunk);
    }
    if (!response.complete) throw storeError("unavailable", "Incomplete cold storage response.");
    return Buffer.concat(chunks, bytes);
  } finally { response.destroy(); }
}

function writeChunk(req: ClientRequest, chunk: Uint8Array): Promise<void> {
  return new Promise((resolve, reject) => {
    req.write(chunk, error => error ? reject(error) : resolve());
  });
}

async function removePutMarker(path: string): Promise<void> {
  try { await unlink(path); }
  catch (error) { if (!codeIs(error, "ENOENT")) throw error; }
}

async function upload(req: ClientRequest, value: ColdObjectPut, signal: AbortSignal,
  finish: (last: Uint8Array | undefined) => Promise<void>): Promise<void> {
  // Hold the final byte until verification so a compliant server cannot commit a mismatched body.
  let remaining = value.bytes;
  let last: Uint8Array | undefined;
  for await (const chunk of verifiedBody(value, signal)) {
    if (!chunk.byteLength) continue;
    remaining -= chunk.byteLength;
    if (remaining === 0) last = Uint8Array.of(chunk[chunk.byteLength - 1]!);
    const part = remaining === 0 ? chunk.subarray(0, -1) : chunk;
    if (part.byteLength) await writeChunk(req, part);
  }
  signal.throwIfAborted();
  await finish(last);
}

export class S3ColdStore implements ColdStore {
  readonly storeId: string;
  private readonly origin: URL;
  private readonly bucketPath: string;
  private readonly namespace: string;
  private verifiedUntil = 0;
  private identityEpoch = 0;
  private readonly puts = new Set<{ key: string; done: Promise<void> }>();

  constructor(private readonly config: Config, private readonly stateDirectory: string, private readonly probe: ColdStore["preflight"]) {
    this.storeId = config.storeId;
    this.origin = new URL(config.endpoint);
    if (this.origin.protocol !== "https:" || !config.pathStyle &&
        (config.bucket.includes(".") || isIP(this.origin.hostname.replace(/^\[|\]$/g, "")))) {
      throw storeError("unavailable", "Invalid cold storage HTTPS endpoint.");
    }
    if (!config.pathStyle) this.origin.hostname = `${config.bucket}.${this.origin.hostname}`;
    this.bucketPath = config.pathStyle ? `/${config.bucket}` : "";
    this.namespace = config.prefix ? config.prefix + "/" : "";
  }

  preflight(signal?: AbortSignal): Promise<void> {
    return this.run(() => this.probe(signal));
  }

  private putMarkerPrefix(prefix: string): string {
    return `cold-s3-put-${this.storeId}-${createHash("sha256").update(prefix).digest("hex")}-`;
  }

  private objectMarkerPrefix(key: string, sha256: string): string | undefined {
    const prefix = archiveKey.exec(key)?.[0];
    if (prefix) return this.putMarkerPrefix(prefix) + createHash("sha256").update(`${key}\0${sha256}`).digest("hex") + "-";
  }

  private async putMarkers(key: string, sha256: string): Promise<string[]> {
    const prefix = this.objectMarkerPrefix(key, sha256);
    return prefix ? (await readdir(this.stateDirectory)).filter(name => name.startsWith(prefix)) : [];
  }

  async settleWrites(signal: AbortSignal, prefix: string): Promise<void> {
    signal.throwIfAborted();
    if (archiveKey.exec(prefix)?.[0] !== prefix) throw storeError("integrity", "Invalid cold archive prefix.");
    const aborted = Promise.withResolvers<never>();
    using listener = addAbortListener(signal, () => aborted.reject(signal.reason));
    const pending = [...this.puts].filter(put => put.key.startsWith(prefix)).map(put => put.done);
    await Promise.race([Promise.all(pending), aborted.promise]);
    const markerPrefix = this.putMarkerPrefix(prefix);
    const entries = await Promise.race([readdir(this.stateDirectory), aborted.promise]);
    signal.throwIfAborted();
    if (entries.some(name => name.startsWith(markerPrefix))) {
      throw storeError("uncertain", "A cold storage PUT has no confirmed response.");
    }
  }

  private invalidate(): void {
    this.verifiedUntil = 0;
    this.identityEpoch++;
  }

  private checkLength(key: string): void {
    if (this.namespace.length + key.length > 1024) {
      throw storeError("integrity", "Cold storage key exceeds the S3 namespace limit.");
    }
  }

  private async run<T>(operation: () => Promise<T>, mutation = false): Promise<T> {
    try { return await operation(); }
    catch (error) {
      this.invalidate();
      throw mapStoreError(error, mutation ? "uncertain" : "unavailable");
    }
  }

  private async send(method: string, key: string, signal?: AbortSignal, options: {
    query?: Record<string, string>; headers?: Record<string, string>; put?: ColdObjectPut;
  } = {}): Promise<IncomingMessage> {
    const timeout = AbortSignal.timeout(overallTimeoutMs);
    const deadline = signal ? AbortSignal.any([signal, timeout]) : timeout;
    deadline.throwIfAborted();
    let credentials;
    let ca;
    try {
      credentials = parseColdS3Credentials(JSON.parse(await readSmallFile(this.config.credentialsFile, 32 * 1024, "private").then(
        bytes => new TextDecoder("utf-8", { fatal: true }).decode(bytes))));
      // Credential IDs appear in a delimited Authorization field and cannot contain its separators.
      if (/[,/=]/.test(credentials.accessKeyId)) throw new Error();
      if (this.config.caFile) ca = [...getCACertificates("default"), await readSmallFile(this.config.caFile, 1024 * 1024, "ca")];
    } catch { throw storeError("unavailable", "Cannot read cold storage credentials or CA configuration."); }
    deadline.throwIfAborted();
    const target = s3RequestTarget(key ? `${this.bucketPath}/${this.namespace}${key}` :
      this.bucketPath || "/", options.query);
    const headers: Record<string, string> = {
      host: this.origin.host,
      "x-amz-date": new Date().toISOString().replace(/[:-]|\.\d{3}/g, ""),
      "x-amz-content-sha256": options.put?.sha256 ?? emptyPayloadHash,
      ...options.headers,
    };
    if (credentials.sessionToken) headers["x-amz-security-token"] = credentials.sessionToken;
    const authorization = signS3Request(method, target, headers, this.config.region, credentials);
    const req = request(this.origin, {
      method, path: target.path + (target.query ? "?" + target.query : ""), headers: { ...headers, authorization },
      ...(ca ? { ca } : {}), signal: options.put ? timeout : deadline, rejectUnauthorized: true, agent: false,
    });
    const timedOut = () => req.destroy(new Error("Cold storage HTTPS connection was idle."));
    const connectTimer = setTimeout(timedOut, idleTimeoutMs);
    connectTimer.unref();
    req.once("socket", socket => socket.once("secureConnect", () => clearTimeout(connectTimer)));
    req.once("close", () => clearTimeout(connectTimer));
    req.setTimeout(idleTimeoutMs, timedOut);
    const closed = new Promise<void>(resolve => req.once("close", resolve));
    const sending = new AbortController();
    let released = false;
    let marker: string | undefined;
    let transmitted: Promise<void> | undefined;
    const sendSignal = AbortSignal.any([deadline, sending.signal]);
    using cancelPut = options.put ? addAbortListener(deadline, () => {
      if (!released) req.destroy(deadline.reason);
    }) : undefined;
    let response: IncomingMessage | undefined;
    const received = new Promise<IncomingMessage>((resolve, reject) => {
      req.once("response", incoming => {
        response = incoming;
        incoming.on("error", () => this.invalidate());
        resolve(incoming);
      });
      req.on("error", error => {
        reject(error);
        sending.abort(error);
      });
    });
    try {
      if (!options.put) {
        req.end();
        return await received;
      }
      const markerPrefix = this.objectMarkerPrefix(key, options.put.sha256);
      transmitted = upload(req, options.put, sendSignal, async last => {
        if (markerPrefix) {
          // A restarted host must still know about a final byte sent without a reply.
          const path = join(this.stateDirectory, markerPrefix + randomUUID());
          await writeFile(path, "", { flag: "wx", mode: 0o600 });
          marker = path;
          await syncColdDirectory(this.stateDirectory);
        }
        sendSignal.throwIfAborted();
        released = true;
        req.end(last);
      });
      const [incoming] = await Promise.all([received, transmitted]);
      return incoming;
    } catch (error) {
      sending.abort();
      req.destroy();
      response?.destroy();
      if (options.put) await Promise.allSettled([closed, transmitted]);
      throw error;
    } finally {
      if (marker && (!released || response)) await removePutMarker(marker);
    }
  }

  private async verifyIdentity(signal?: AbortSignal, fresh = false): Promise<void> {
    signal?.throwIfAborted();
    if (!fresh && Date.now() < this.verifiedUntil) return;
    const epoch = this.identityEpoch;
    const response = await this.send("GET", markerKey, signal);
    if (response.statusCode !== 200) {
      response.destroy();
      throw storeError("unavailable", "Cannot verify the cold storage identity.");
    }
    verifyMarker(await smallResponse(response, 4096), this.storeId);
    if (epoch === this.identityEpoch) this.verifiedUntil = Date.now() + identityTtlMs;
  }

  private async read(key: string, range?: ColdObjectRange, signal?: AbortSignal): Promise<ColdObjectRead | null> {
    const end = range && rangeEnd(range);
    const response = await this.send("GET", key, signal, range ? {
      headers: { range: `bytes=${range.offset}-${end}` },
    } : {});
    try {
      if (response.statusCode === 404) {
        if (s3ErrorCode(await smallResponse(response, 16 * 1024)) !== "NoSuchKey") {
          throw storeError("unavailable", "Cold storage namespace is unavailable.");
        }
        await this.verifyIdentity(signal, true);
        return null;
      }
      if (response.statusCode !== (range ? 206 : 200) || response.headers["content-encoding"] ||
          !range && response.headers["content-range"]) {
        throw storeError("unavailable", "Unexpected cold storage read response.");
      }
      const bytes = lengthHeader(response);
      if (range) {
        const match = /^bytes (\d+)-(\d+)\/(\d+)$/.exec(response.headers["content-range"] ?? "");
        const total = Number(match?.[3]);
        if (bytes !== range.length || match?.[1] !== String(range.offset) || match[2] !== String(end) ||
            !Number.isSafeInteger(total) || total <= end!) {
          throw storeError("integrity", "Cold storage returned a different byte range.");
        }
      }
      return { bytes, body: this.readBody(response, bytes, signal) };
    } catch (error) {
      response.destroy();
      throw error;
    }
  }

  private readBody(response: IncomingMessage, bytes: number, signal?: AbortSignal): AsyncIterable<Uint8Array> {
    const abandoned = setTimeout(() => response.destroy(new Error("Cold storage response body was abandoned.")), idleTimeoutMs);
    abandoned.unref();
    response.once("close", () => clearTimeout(abandoned));
    const store = this;
    return (async function* () {
      try {
        clearTimeout(abandoned);
        signal?.throwIfAborted();
        let count = 0;
        for await (const chunk of response) {
          count += chunk.length;
          if (count > bytes) throw storeError("integrity", "Cold storage response exceeded its declared length.");
          yield chunk;
        }
        signal?.throwIfAborted();
        if (!response.complete || count !== bytes) throw storeError("integrity", "Truncated cold storage object.");
      } catch (error) {
        store.invalidate();
        throw mapStoreError(error);
      } finally { response.destroy(); }
    })();
  }

  async get(key: string, range?: ColdObjectRange, signal?: AbortSignal): Promise<ColdObjectRead | null> {
    checkKey(key);
    this.checkLength(key);
    if (range) rangeEnd(range);
    return this.run(async () => {
      await this.verifyIdentity(signal);
      return this.read(key, range, signal);
    });
  }

  async head(key: string, signal?: AbortSignal): Promise<ColdObjectHead | null> {
    checkKey(key);
    this.checkLength(key);
    return this.run(async () => {
      await this.verifyIdentity(signal);
      const response = await this.send("HEAD", key, signal);
      try {
        if (response.statusCode === 404) {
          await smallResponse(response, 0);
          await this.verifyIdentity(signal, true);
          return null;
        }
        if (response.statusCode !== 200 || response.headers["content-range"] || response.headers["content-encoding"]) {
          throw storeError("unavailable", "Unexpected cold storage HEAD response.");
        }
        const bytes = lengthHeader(response);
        await smallResponse(response, 0);
        return { bytes };
      } finally { response.destroy(); }
    });
  }

  private async compare(key: string, value: ObjectIdentity, signal?: AbortSignal, markers?: string[]): Promise<boolean> {
    // Only reconcile attempts already recorded before this read-back.
    markers ??= await this.putMarkers(key, value.sha256);
    const existing = await this.read(key, undefined, signal);
    if (!existing) return false;
    const hash = await digest(existing.body);
    if (existing.bytes !== value.bytes || hash !== value.sha256) {
      throw storeError("integrity", "Cold storage key already contains a different object.");
    }
    signal?.throwIfAborted();
    if (markers.length) {
      for (const name of markers) {
        await removePutMarker(join(this.stateDirectory, name));
      }
      await syncColdDirectory(this.stateDirectory);
    }
    return true;
  }

  async reconcileWrite(key: string, value: ObjectIdentity, signal?: AbortSignal): Promise<void> {
    checkKey(key);
    this.checkLength(key);
    await this.run(async () => {
      signal?.throwIfAborted();
      const markers = await this.putMarkers(key, value.sha256);
      if (!markers.length) return;
      await this.verifyIdentity(signal);
      if (!await this.compare(key, value, signal, markers)) {
        throw storeError("uncertain", "Cold storage object disappeared before PUT reconciliation.");
      }
    }, true);
  }

  async put(key: string, value: ColdObjectPut, signal?: AbortSignal): Promise<void> {
    checkKey(key);
    this.checkLength(key);
    checkPut(value);
    const pending = this.run(async () => {
      const operation = AbortSignal.timeout(overallTimeoutMs);
      const deadline = signal ? AbortSignal.any([signal, operation]) : operation;
      await this.verifyIdentity(deadline);
      if (await this.compare(key, value, deadline)) {
        await digest(verifiedBody(value, deadline));
        return;
      }
      let response: IncomingMessage;
      try {
        response = await this.send("PUT", key, deadline, {
          headers: { "content-length": String(value.bytes), "if-none-match": "*" }, put: value,
        });
      } catch (error) {
        if (codeIs(error, "cold_archive_integrity")) {
          // Reconcile independently of the aborted PUT connection.
          const inspection = new AbortController();
          try {
            await this.verifyIdentity(inspection.signal, true);
            if (await this.read(key, undefined, inspection.signal)) throw new Error();
          } catch { throw storeError("uncertain", "Cannot confirm absence after a mismatched cold storage upload."); }
          finally { inspection.abort(); }
        }
        throw error;
      }
      const status = response.statusCode;
      if (status === 412) {
        await smallResponse(response, 16 * 1024);
        if (await this.compare(key, value, deadline)) return;
        throw storeError("uncertain", "Competing cold storage publication disappeared.");
      }
      if (status !== 200) {
        response.destroy();
        if (status === 507) throw storeError("full", "Cold storage is full.");
        throw storeError("uncertain", "Cold storage did not confirm the upload.");
      }
      await smallResponse(response, 0).catch(() => {
        throw storeError("uncertain", "Cold storage did not complete the upload response.");
      });
      if (!(await this.compare(key, value, deadline))) {
        throw storeError("uncertain", "Cold storage object was missing after upload.");
      }
    }, true);
    const entry = { key, done: pending.then(() => {}, () => {}) };
    this.puts.add(entry);
    try { await pending; }
    finally { this.puts.delete(entry); }
  }

  async delete(key: string, signal?: AbortSignal): Promise<void> {
    checkKey(key);
    this.checkLength(key);
    return this.run(async () => {
      await this.verifyIdentity(signal, true);
      const response = await this.send("DELETE", key, signal);
      try {
        if (response.statusCode === 404 &&
            s3ErrorCode(await smallResponse(response, 16 * 1024)) === "NoSuchKey") {
          await this.verifyIdentity(signal, true);
          return;
        }
        if (response.statusCode === 204) {
          await smallResponse(response, 0);
          if (await this.head(key, signal) === null) return;
        }
      } catch { /* The deletion still needs reconciliation. */ }
      finally { response.destroy(); }
      throw storeError("uncertain", "Cannot confirm cold storage deletion.");
    }, true);
  }

  async list(prefix: string, cursor?: string, signal?: AbortSignal): Promise<ColdObjectPage> {
    checkPrefix(prefix);
    this.checkLength(prefix);
    if (cursor !== undefined && (!cursor || cursor.length > 4096)) throw storeError("integrity", "Invalid cold storage cursor.");
    return this.run(async () => {
      await this.verifyIdentity(signal);
      const query: Record<string, string> = {
        "list-type": "2", "max-keys": String(pageSize), prefix: this.namespace + prefix,
      };
      if (cursor) query["continuation-token"] = cursor;
      const response = await this.send("GET", "", signal, { query });
      if (response.statusCode !== 200) {
        response.destroy();
        throw storeError("unavailable", "Cannot list cold storage objects.");
      }
      return parseS3Page(await smallResponse(response, 1024 * 1024), this.config.bucket, this.namespace, prefix, cursor);
    });
  }
}
