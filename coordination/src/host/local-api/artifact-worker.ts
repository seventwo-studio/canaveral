import { createHash } from "node:crypto";
import { constants, createReadStream } from "node:fs";
import { open, unlink } from "node:fs/promises";
import { join } from "node:path";
import { APP_CHUNK_BYTES } from "../../app-artifact-contract.ts";
import { ServiceError } from "../../errors.ts";
import type { AdapterContext, ArtifactReceipt, ArtifactUpload, ArtifactUploadRequest } from "../../protocol/capabilities/adapters.ts";
import type { Download } from "../../protocol/native-file-types.ts";
import { formatTarget } from "../../protocol/capabilities/target.ts";
import { uuid } from "../../protocol/transfers.ts";
import { requireAuthority } from "../modules/adapters/authority.ts";
import { noLinks, syncDirectory } from "../../runtime-process.ts";
import { trustedPrivateDirectory } from "./private-path.ts";

const conflict = () => new ServiceError("Artifact bytes or state conflict with the admitted upload.", 409);

function artifactPath(ctx: AdapterContext, id: string): string {
  const directory = join(ctx.folder, "local-artifacts");
  trustedPrivateDirectory(directory);
  const path = join(directory, uuid(id));
  noLinks(path);
  return path;
}

export async function uploadLocalArtifact(ctx: AdapterContext, request: ArtifactUploadRequest & { id: string }): Promise<ArtifactUpload> {
  const path = artifactPath(ctx, request.id);
  requireAuthority(ctx);
  const created = await open(path, "wx", 0o600);
  try { await created.sync(); } finally { await created.close(); }
  syncDirectory(join(ctx.folder, "local-artifacts"));
  const target = formatTarget({ kind: "machine", machineId: uuid(ctx.machine.id) });
  let state: ArtifactReceipt["state"] = "uploading", received = 0;
  const receipt = () => ({ ...request, target, state, received, chunkBytes: APP_CHUNK_BYTES });
  const stat = await createIdentity(path);
  return {
    async read() { requireAuthority(ctx); return receipt(); },
    async write(offset, data) {
      requireAuthority(ctx);
      if (state !== "uploading" || offset > received || data.length !== Math.min(APP_CHUNK_BYTES, request.bytes - offset)) throw conflict();
      const file = await open(path, constants.O_RDWR | constants.O_NOFOLLOW);
      try {
        await verifyIdentity(file, stat, received);
        requireAuthority(ctx);
        if (offset < received) {
          const saved = Buffer.alloc(data.length);
          if ((await file.read(saved, 0, saved.length, offset)).bytesRead !== saved.length || !saved.equals(data)) throw conflict();
        } else {
          if ((await file.write(data, 0, data.length, offset)).bytesWritten !== data.length) throw new Error("Incomplete local artifact write.");
          await file.sync();
          received += data.length;
        }
        requireAuthority(ctx);
        return receipt();
      } finally { await file.close(); }
    },
    async complete() {
      if (state !== "uploading" || received !== request.bytes) throw conflict();
      requireAuthority(ctx);
      const file = await open(path, constants.O_RDONLY | constants.O_NOFOLLOW);
      try {
        await verifyIdentity(file, stat, received);
        const hash = createHash("sha256");
        for await (const chunk of createReadStream(path, { fd: file.fd, autoClose: false })) {
          requireAuthority(ctx);
          hash.update(chunk);
        }
        if (hash.digest("hex") !== request.sha256) throw conflict();
        requireAuthority(ctx);
        state = "ready";
        return receipt();
      } finally { await file.close(); }
    },
    async delete() {
      requireAuthority(ctx);
      const file = await open(path, constants.O_RDONLY | constants.O_NOFOLLOW);
      try { await verifyIdentity(file, stat, received); requireAuthority(ctx); await unlink(path); }
      finally { await file.close(); }
      syncDirectory(join(ctx.folder, "local-artifacts"));
      state = "deleted";
      return receipt();
    },
  };
}

type ArtifactFile = Awaited<ReturnType<typeof open>>;
async function createIdentity(path: string) {
  const file = await open(path, constants.O_RDONLY | constants.O_NOFOLLOW);
  try { return await file.stat({ bigint: true }); } finally { await file.close(); }
}
async function verifyIdentity(file: ArtifactFile, identity: Awaited<ReturnType<typeof createIdentity>>, bytes: number) {
  const stat = await file.stat({ bigint: true });
  if (!stat.isFile() || stat.nlink !== 1n || stat.mode & 0o077n ||
      (process.getuid && stat.uid !== BigInt(process.getuid())) ||
      stat.dev !== identity.dev || stat.ino !== identity.ino || stat.size !== BigInt(bytes)) throw conflict();
  return stat;
}

export async function localArtifactSource(ctx: AdapterContext, receipt: ArtifactReceipt): Promise<Download> {
  const path = artifactPath(ctx, receipt.id);
  requireAuthority(ctx);
  const file = await open(path, constants.O_RDONLY | constants.O_NOFOLLOW);
  try {
    const identity = await verifyIdentity(file, await file.stat({ bigint: true }), receipt.bytes);
    const hash = createHash("sha256");
    let offset = 0, digest: string | undefined;
    return {
      size: receipt.bytes,
      async read(count) {
        requireAuthority(ctx);
        const buffer = Buffer.alloc(Math.min(count, 65536, receipt.bytes - offset));
        const { bytesRead } = await file.read(buffer, 0, buffer.length, offset);
        requireAuthority(ctx);
        const chunk = buffer.subarray(0, bytesRead);
        hash.update(chunk);
        offset += bytesRead;
        return chunk;
      },
      async verify() {
        requireAuthority(ctx);
        const current = await verifyIdentity(file, identity, receipt.bytes);
        if (current.mtimeNs !== identity.mtimeNs || current.ctimeNs !== identity.ctimeNs) return false;
        if (offset === 0) return true;
        if (offset !== receipt.bytes) return false;
        digest ??= hash.digest("hex");
        return digest === receipt.sha256;
      },
      close: () => file.close(),
    };
  } catch (error) {
    await file.close();
    throw error;
  }
}
