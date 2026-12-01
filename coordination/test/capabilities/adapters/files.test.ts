import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import { existsSync, mkdirSync, readdirSync, readFileSync, rmSync, symlinkSync, writeFileSync } from "node:fs";
import { basename, dirname, join } from "node:path";
import { createLinuxServices } from "../../../src/guest/linux-services.ts";
import { GuestHelperAccess } from "../../../src/guest/helper-access.ts";
import type { FilesAdapter } from "../../../src/protocol/capabilities/adapters.ts";
import { filesConformance } from "../../../src/protocol/capabilities/conformance/index.ts";
import type { ConformanceFixture, ConformanceRequest } from "../../../src/protocol/capabilities/conformance/index.ts";
import { FILE_LIST_ENTRIES } from "../../../src/protocol/capabilities/file-list.ts";
import { capabilityUnsupported } from "../../../src/protocol/capabilities/errors.ts";
import { copyDownload, GUEST_CHUNK, WIRE_CHUNK } from "../../../src/protocol/transfers.ts";
import { GuestHelperBinding, validateRelayMessage } from "../../../src/protocol/session-protocol.ts";
import { mobileNativeHelper, nativeContainerFiles } from "../../../src/providers/mobile-native.ts";
import { confined } from "../../../src/providers/mobile.ts";
import { androidFiles } from "../../../src/host/modules/adapters/files/android.ts";
import { iosFiles } from "../../../src/host/modules/adapters/files/ios.ts";
import { linuxFiles } from "../../../src/host/modules/adapters/files/linux.ts";
import { macosFiles } from "../../../src/host/modules/adapters/files/macos.ts";
import { androidTransferExecutable, androidTransferFixture } from "./android-transfer-fixture.ts";
import { guestFixture } from "./guest-fixture.ts";
import { mobileProvider, mobileRecords } from "./mobile-fixture.ts";
import { identity, queuedFixture } from "./queued-fixture.ts";
import { fixtureStream } from "./streams.ts";

const native = mobileNativeHelper({});
const initial = Buffer.from("data"), update = Buffer.from("new!");
const hash = (bytes: Uint8Array) => createHash("sha256").update(bytes).digest("hex");

function macosHelper() {
  const sources = new Map<string, { bytes: Buffer }>();
  const binding = new GuestHelperBinding(async (route, request) => {
    const id = String(request?.id);
    switch (route) {
      case "/v1/files/list": {
        const path = String(request?.path);
        return confined(nativeContainerFiles(native), "/", path.slice(1), async () => {
          const entries = readdirSync(path, { withFileTypes: true });
          return { path, truncated: entries.length > FILE_LIST_ENTRIES, entries: entries.slice(0, FILE_LIST_ENTRIES).map(entry => ({
            name: entry.name, kind: entry.isSymbolicLink() ? "symlink" : entry.isDirectory() ? "directory" : "file",
          })) };
        }, true);
      }
      case "/v1/files/download/begin": {
        const path = String(request?.path), files = nativeContainerFiles(native);
        const bytes: Buffer[] = [];
        const source = await confined(files, "/", path.slice(1), (parent, name) => parent.download(name));
        await copyDownload(source, { write: part => { bytes.push(Buffer.from(part)); return part.length; } });
        const data = Buffer.concat(bytes);
        sources.set(id, { bytes: data });
        return { id, bytes: data.length, state: "reading" };
      }
      case "/v1/files/download/check": return { id, bytes: sources.get(id)!.bytes.length, state: "reading" };
      case "/v1/files/download/chunk": {
        const start = Number(request?.offset), bytes = sources.get(id)!.bytes.subarray(start, start + GUEST_CHUNK);
        return { id, data: bytes.toString("base64"), offset: start + bytes.length };
      }
      case "/v1/files/download/finish": {
        const { bytes } = sources.get(id)!;
        sources.delete(id);
        return { id, bytes: bytes.length, sha256: hash(bytes), state: "verified" };
      }
      case "/v1/files/abort": sources.delete(id); return { id };
      default: assert.fail(`Unexpected macOS helper request ${route}`);
    }
  }, () => true);
  return new GuestHelperAccess(() => binding);
}

for (const runtime of ["android", "ios", "linux", "macos", "libvirt"] as const) {
  const os = runtime === "libvirt" ? "linux" : runtime;
  const skip = os === "android"
    ? (!androidTransferExecutable || !existsSync(androidTransferExecutable) ? "build the portable Android transfer helper first" : undefined)
    : (!existsSync(native) ? "build canaveral-mobile-native first" : undefined);
  filesConformance(runtime, async () => {
    const mobile = os === "android" || os === "ios";
    const { machine, image } = mobile ? mobileRecords(os) : {
      machine: { id: identity, ready: true, lease: { id: identity } }, image: { os, mode: "desktop", guestAccess: true },
    };
    const fixture = queuedFixture("files", machine, image);
    const { folder } = fixture.context();
    const base = join(folder, "container"), outside = join(folder, "outside"), pathname = join(base, "file");
    mkdirSync(base);
    mkdirSync(outside);
    writeFileSync(pathname, initial);
    writeFileSync(join(outside, "file"), initial);
    symlinkSync(outside, join(base, "escape"), "dir");
    let adapter: FilesAdapter;
    let closeGuest: (() => Promise<void>) | undefined;
    try {
      if (os === "android") {
        const adb = androidTransferFixture(folder, androidTransferExecutable!);
        adapter = androidFiles(mobileProvider("android", folder, machine, image, adb.run, { pipe: adb.pipe }, { transferHelperManifest: adb.manifest }));
      } else if (os === "ios") {
        adapter = iosFiles(mobileProvider("ios", folder, machine, image, () => assert.fail("Unexpected simctl command"), { files: nativeContainerFiles(native) }));
      } else if (os === "macos") {
        adapter = macosFiles(macosHelper());
      } else {
        const { guest, close } = await guestFixture(createLinuxServices({ mode: "headless", nativeHelper: native, stateDirectory: join(folder, "guest"), clock: () => 1 }));
        adapter = linuxFiles(guest);
        closeGuest = close;
      }
    } catch (error) { fixture.close(); throw error; }
    const descriptor = adapter.descriptor(fixture.context());
    const stream = fixtureStream("files", "download", { side: "host", message: { type: "begin", size: 4 } });
    const path = os === "ios" ? basename(pathname) : "/container/file";
    const location = { path, ...(os === "ios" ? { app: "fixture.app" } : {}) };
    const request = { body: location };
    const paths = {
      traversal: { body: { ...location, path: `${path}/../file` } },
      link: { body: { ...location, path: os === "ios" ? "escape/file" : join(dirname(path), "escape", "file") } },
      namespace: { body: { ...location, path: os === "ios" ? "/container/file" : "file" } },
    };
    const bytes = update.toString("base64");
    const listPath = os === "ios" ? "." : "/container";
    const listBody = { ...location, path: listPath };
    const listRequest = { body: listBody };
    const largeListing = (names: readonly string[]) => ({
      seed: names, request: { body: { ...listBody, path: os === "ios" ? "listing" : "/container/listing" } },
    });
    const cases: ConformanceFixture<"files">["cases"] = {
      list: [{
        request: listRequest,
        paths: {
          traversal: { body: { ...listBody, path: os === "ios" ? "../container" : "/container/../container" } },
          link: { body: { ...listBody, path: os === "ios" ? "escape" : "/container/escape" } },
          namespace: { body: { ...listBody, path: os === "ios" ? "/container" : "." } },
        },
        assertResult: reply => assert.deepEqual(reply.result, { path: listPath, entries: [
          { name: "escape", kind: "symlink" }, { name: "file", kind: "file" },
        ], truncated: false }),
      }],
      read: [{ request, paths, assertResult: reply => assert.deepEqual(reply.result, { data: initial, mediaType: "application/octet-stream" }) }],
      transfer: [{
        request: { id: identity, body: { ...location, direction: "download" } },
        changed: { request: { id: identity, body: { ...location, path: `${path}-other`, direction: "download" } } },
        paths: { traversal: { ...paths.traversal, id: identity }, link: { ...paths.link, id: identity }, namespace: { ...paths.namespace, id: identity } },
        transferKind: "stream", assertResult: reply => assert.equal((reply.result as { state: string }).state, "pending"),
      }],
      write: [{
        request: { id: identity, body: { ...location, data: bytes } },
        changed: { request: { id: identity, body: { ...location, data: Buffer.from("another").toString("base64") } } },
        paths: { traversal: paths.traversal, link: { body: { ...paths.link.body, data: bytes } }, namespace: paths.namespace },
        assertResult: reply => assert.deepEqual(reply.receipt?.result, { bytes: update.length, sha256: hash(update), durable: true }),
        publication: true,
      }],
    };
    let seeded = initial;
    const invoke: ConformanceFixture<"files">["invoke"] = (op, req, ctx) => {
      const { path: input, app, data } = req.body as { path?: string; app?: string; data?: string };
      const path = os !== "ios" && input?.startsWith("/") ? folder + input : input as string;
      const operations = adapter.descriptor(ctx).operations;
      if (op === "transfer" && operations.includes(op)) return stream.invoke(req, ctx, async () => {
        const source = await adapter.download!(ctx, path, app);
        const result = await copyDownload(source, { write: part => part.length });
        assert.equal(result.bytes, initial.length);
      });
      return fixture.invoke(op, req, ctx, operations, async opCtx => {
        if (op === "list") return { path: input, ...await adapter.list!(opCtx, path, app) };
        if (op === "read") return adapter.read!(opCtx, path, app);
        if (op === "write") return adapter.write!(opCtx, path, Buffer.from(data ?? "", "base64"), app);
        throw capabilityUnsupported();
      });
    };
    const write = (length: number): ConformanceRequest => ({ id: identity, body: { ...location, data: Buffer.alloc(length).toString("base64") } });
    return { ...fixture, adapter, cases, invoke, limits: descriptor.limits, stream: stream.stream,
      listing: largeListing,
      truncatesBeforeSorting: os === "macos",
      seed(value) {
        if (Array.isArray(value)) {
          const directory = join(base, "listing");
          rmSync(directory, { force: true, recursive: true });
          mkdirSync(directory);
          for (const name of value) writeFileSync(join(directory, name as string), "");
        } else {
          seeded = Buffer.alloc(Number(value));
          writeFileSync(pathname, seeded);
        }
      },
      observe() {
        const effects = [pathname, join(outside, "file")].flatMap((p, index) => {
          const content = readFileSync(p);
          return content.equals(index === 0 ? seeded : initial) ? [] : [hash(content)];
        });
        return { effects, effectsAfterRevocation: fixture.context().signal.aborted ? effects.length : 0 };
      },
      async close() { try { await closeGuest?.(); } finally { fixture.close(); } },
      boundaries: {
        listEntries: {
          async at(f) {
            const { seed, request } = largeListing(Array.from({ length: FILE_LIST_ENTRIES }, (_, n) => String(n)));
            await f.seed(seed);
            const { result } = await f.invoke("list", request, f.context());
            assert.equal((result as { truncated: boolean }).truncated, false);
          },
          async over(f) {
            const { seed, request } = largeListing(Array.from({ length: FILE_LIST_ENTRIES + 1 }, (_, n) => String(n)));
            await f.seed(seed);
            return (await f.invoke("list", request, f.context())).result;
          },
          assertTruncated: result => assert.equal((result as { truncated: boolean }).truncated, true),
        },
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
  }, skip);
}
