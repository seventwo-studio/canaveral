import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import { ServiceError } from "../../../src/errors.ts";
import type { FilesAdapter } from "../../../src/protocol/capabilities/adapters.ts";
import { filesConformance } from "../../../src/protocol/capabilities/conformance/index.ts";
import type { ConformanceFixture, ConformanceRequest } from "../../../src/protocol/capabilities/conformance/index.ts";
import { copyDownload, copyUpload, GUEST_CHUNK, WIRE_CHUNK } from "../../../src/protocol/transfers.ts";
import type { ByteReader } from "../../../src/protocol/transfers.ts";
import { androidFiles } from "../../../src/host/modules/adapters/files/android.ts";
import { iosFiles } from "../../../src/host/modules/adapters/files/ios.ts";
import { linuxFiles } from "../../../src/host/modules/adapters/files/linux.ts";
import { macosFiles } from "../../../src/host/modules/adapters/files/macos.ts";
import { validateRelayMessage } from "../../../src/protocol/session-protocol.ts";
import { capabilityUnsupported } from "../../../src/protocol/capabilities/errors.ts";
import { fixtureStream } from "./streams.ts";
import { identity, queuedFixture } from "./queued-fixture.ts";

for (const runtime of ["android", "ios", "linux", "macos", "libvirt"] as const) {
  const os = runtime === "libvirt" ? "linux" : runtime;
  filesConformance(runtime, () => {
    const mobile = os === "android" || os === "ios";
    const fixture = queuedFixture("files", { id: identity, ready: true, ...(os !== "android" ? { lease: { id: identity } } : {}) }, { os, mode: mobile ? "device" : "desktop", guestAccess: !mobile });
    const stream = fixtureStream("files", "download", { side: "host", message: { type: "begin", size: 4 } });
    let bytes = Buffer.from("data");
    const pin = (path: string) => {
      if (path.includes("escape/")) throw new ServiceError("Fixture refused a linked parent.", 409);
    };
    const download = async (_machine: unknown, _image: unknown, _folder: string, path: string) => {
      pin(path);
      let offset = 0;
      return { size: bytes.length, read(maximum: number) {
        const chunk = bytes.subarray(offset, offset + maximum);
        offset += chunk.length;
        return chunk;
      }, verify: () => true, close() {} };
    };
    const upload = async (_machine: unknown, _image: unknown, _folder: string, path: string, _app: unknown, reader: ByteReader, size: number) => {
      pin(path);
      const pieces: Uint8Array[] = [];
      await copyUpload(reader, { write: part => { pieces.push(part); return part.length; } }, size);
      fixture.effect(Buffer.concat(pieces).length);
      return { uploaded: size, durable: true };
    };
    const adapter: FilesAdapter = os === "linux" ? linuxFiles({ streamDownload: download, streamUpload: upload })
      : os === "macos" ? macosFiles({ streamDownload: download })
      : os === "android" ? androidFiles({
        config: { transferHelperManifest: "fixture" }, transport: { pipe: async () => assert.fail("fixture stages at the provider boundary") } as never,
        requireDurableUpload() {}, streamUpload: upload,
      }) : iosFiles({
        transport: { files: {} } as never,
        streamDownload: async (...args) => {
          const source = await download(args[0], args[1], args[2], args[3]);
          return { ...source, read: async count => source.read(count), verify: async () => source.verify(), close: async () => source.close() };
        },
        streamUpload: upload,
      });
    const descriptor = adapter.descriptor(fixture.context());
    const path = os === "ios" ? "file" : "/file";
    const location = { path, ...(os === "ios" ? { app: "fixture.app" } : {}) };
    const request = { body: location };
    const paths = {
      traversal: { body: { ...location, path: `${path}/../file` } },
      link: { body: { ...location, path: os === "ios" ? "escape/file" : "/escape/file" } },
      namespace: { body: { ...location, path: os === "ios" ? "/file" : "file" } },
    };
    const data = Buffer.from("data");
    const cases: ConformanceFixture<"files">["cases"] = {
      read: [{ request, paths, assertResult: reply => assert.deepEqual(reply.result, { data, mediaType: "application/octet-stream" }) }],
      transfer: [{
        request: { id: identity, body: { ...location, direction: "download" } },
        changed: { request: { id: identity, body: { ...location, path: `${path}-other`, direction: "download" } } },
        paths: { traversal: { ...paths.traversal, id: identity }, link: { ...paths.link, id: identity }, namespace: { ...paths.namespace, id: identity } }, transferKind: "stream", assertResult: reply => assert.equal((reply.result as { state: string }).state, "pending"),
      }],
      write: [{
        request: { id: identity, body: { ...location, data: data.toString("base64") } },
        changed: { request: { id: identity, body: { ...location, data: Buffer.from("new").toString("base64") } } },
        paths: { traversal: paths.traversal, link: paths.link, namespace: paths.namespace },
        assertResult: reply => assert.deepEqual(reply.receipt?.result, { bytes: 4, sha256: createHash("sha256").update(data).digest("hex"), durable: true }),
        publication: true,
      }],
    };
    const invoke: ConformanceFixture<"files">["invoke"] = (op, req, ctx) => {
      const { path, app, data } = req.body as { path: string; app?: string; data?: string };
      const operations = adapter.descriptor(ctx).operations;
      if (!operations.includes(op)) return Promise.reject(capabilityUnsupported());
      if (op === "transfer") return stream.invoke(req, ctx, async () => {
        const source = await adapter.download!(ctx, path, app);
        const result = await copyDownload(source, { write: part => part.length });
        assert.equal(result.bytes, 4);
      });
      return fixture.invoke(op, req, ctx, operations, () =>
        op === "read" ? adapter.read!(ctx, path, app) : adapter.write!(ctx, path, Buffer.from(data ?? "", "base64"), app));
    };
    const write = (length: number): ConformanceRequest => ({ id: identity, body: { ...location, data: Buffer.alloc(length).toString("base64") } });
    return { ...fixture, adapter, cases, invoke, limits: descriptor.limits, stream: stream.stream, seed(size) { bytes = Buffer.alloc(Number(size)); },
      boundaries: {
        transferChunkBytes: {
          async at() { validateRelayMessage("download", "host", Buffer.alloc(WIRE_CHUNK), true); },
          async over() { validateRelayMessage("download", "host", Buffer.alloc(WIRE_CHUNK + 1), true); },
        },
        readBytes: {
          async at(f) { await f.seed(4 * 1048576); await f.invoke("read", request, f.context()); },
          async over(f) { await f.seed(4 * 1048576 + 1); return f.invoke("read", request, f.context()); },
          refusal: { status: 413, code: "payload_too_large" },
        },
        writeBytes: {
          at: f => f.invoke("write", write(GUEST_CHUNK), f.context()),
          over: f => f.invoke("write", write(GUEST_CHUNK + 1), f.context()),
          refusal: { status: 413, code: "payload_too_large" },
        },
      },
    };
  });
}
