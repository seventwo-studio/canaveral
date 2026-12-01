import { createHash } from "node:crypto";
import { ServiceError } from "../../../../errors.ts";
import type { AdapterContext, FilesAdapter } from "../../../../protocol/capabilities/adapters.ts";
import type { CapabilityOperation } from "../../../../protocol/capabilities/descriptor.ts";
import { capabilityUnsupported } from "../../../../protocol/capabilities/errors.ts";
import { validateCapabilityPath } from "../../../../protocol/capabilities/pinned-path.ts";
import { copyDownload, GUEST_CHUNK, transferSize, WIRE_CHUNK } from "../../../../protocol/transfers.ts";
import type { ByteReader, VerifiedDownload } from "../../../../protocol/transfers.ts";
import { authorized, requireAuthority } from "../authority.ts";
import type { GuestAccess } from "../../runtime.ts";

const READ_BYTES = 4 * 1048576;

interface FileBackend {
  available(ctx: AdapterContext): boolean;
  download?: NonNullable<GuestAccess["streamDownload"]>;
  upload?: NonNullable<GuestAccess["streamUpload"]>;
  streamUpload?(ctx: AdapterContext, path: string, app: string | undefined, reader: ByteReader, size: number, replace: boolean): Promise<Record<string, unknown>>;
  canUpload?(ctx: AdapterContext): boolean;
}

export function pinnedFiles(paths: "container" | "absolute", backend: FileBackend, write: boolean): FilesAdapter {
  const descriptor: FilesAdapter["descriptor"] = ctx => {
    const operations: CapabilityOperation<"files">[] = [];
    const read = backend.available(ctx) && !!backend.download;
    const upload = backend.available(ctx) && !!backend.upload && (backend.canUpload?.(ctx) ?? true);
    if (read) operations.push("read");
    if (write && upload) operations.push("write");
    const stream = (read || upload && !!backend.streamUpload) && !!ctx.machine.lease;
    if (stream) operations.push("transfer");
    return { version: 1, ready: ctx.machine.ready === true, operations, paths,
      limits: { ...(read ? { readBytes: READ_BYTES } : {}), ...(write && upload ? { writeBytes: GUEST_CHUNK } : {}),
        ...(stream ? { transferChunkBytes: WIRE_CHUNK, transferModes: ["stream"] } : {}) },
      ...(paths === "container" ? { extensions: { "ios.appContainer": true } } : {}) };
  };
  const pathFor = (ctx: AdapterContext, operation: CapabilityOperation<"files">, path: string, app?: string) => {
    if (!descriptor(ctx).operations.includes(operation)) throw capabilityUnsupported();
    requireAuthority(ctx);
    return validateCapabilityPath(paths, path, app);
  };
  const openDownload = async (ctx: AdapterContext, path: string, app?: string): Promise<VerifiedDownload> => {
    if (!backend.download) throw capabilityUnsupported();
    const source = await backend.download(ctx.machine, ctx.image, ctx.folder, path, app, () => authorized(ctx));
    if (!authorized(ctx)) {
      await source.close();
      requireAuthority(ctx);
    }
    return source;
  };
  const publish = async (ctx: AdapterContext, size: number, work: Promise<Record<string, unknown>>) => {
    const { uploaded, durable } = await work;
    if (uploaded !== size || durable !== true || !authorized(ctx)) {
      throw new ServiceError("Upload publication was not confirmed.", 409, { code: "upload_publication_uncertain", outcome: "unknown" });
    }
    return { uploaded: size, durable: true as const };
  };
  return {
    descriptor,
    ...(backend.download ? {
      async read(ctx, path, app) {
        const source = await openDownload(ctx, pathFor(ctx, "read", path, app), app);
        if (!Number.isSafeInteger(source.size) || source.size < 0 || source.size > READ_BYTES) {
          await source.close();
          throw new ServiceError("Discrete download exceeds 4 MiB; use streaming.", 413);
        }
        const chunks: Uint8Array[] = [];
        await copyDownload(source, { write: bytes => { chunks.push(Buffer.from(bytes)); return bytes.length; } }, {
          authorized: () => authorized(ctx), signal: ctx.signal,
        });
        return { data: Buffer.concat(chunks), mediaType: "application/octet-stream" };
      },
      download: (ctx, path, app) => openDownload(ctx, pathFor(ctx, "transfer", path, app), app),
    } : {}),
    ...(backend.upload && write ? {
      async write(ctx, path, data, app) {
        const target = pathFor(ctx, "write", path, app);
        if (!(data instanceof Uint8Array) || data.byteLength > GUEST_CHUNK) throw new ServiceError("Discrete upload exceeds 512 KiB.", 413);
        const frozen = Buffer.from(data);
        let offset = 0;
        const reader: ByteReader = { read: maximum => {
          const chunk = frozen.subarray(offset, offset + maximum);
          offset += chunk.length;
          return chunk;
        } };
        await publish(ctx, frozen.length, backend.upload!(ctx.machine, ctx.image, ctx.folder, target, app, reader, frozen.length, () => authorized(ctx)));
        return { bytes: frozen.length, sha256: createHash("sha256").update(frozen).digest("hex"), durable: true };
      },
    } : {}),
    ...(backend.streamUpload ? {
      async upload(ctx, path, reader, size, replace, app) {
        const target = pathFor(ctx, "transfer", path, app);
        if (!(backend.canUpload?.(ctx) ?? true)) throw capabilityUnsupported();
        if (typeof replace !== "boolean") throw new ServiceError("Replacement must be explicit.", 400);
        return publish(ctx, transferSize(size), backend.streamUpload!(ctx, target, app, reader, size, replace));
      },
    } : {}),
  };
}
