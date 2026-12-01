import { ServiceError } from "../../errors.ts";
import type { FilesAdapter, TransferResource } from "../../protocol/capabilities/adapters.ts";
import type { CapabilityDescriptor } from "../../protocol/capabilities/descriptor.ts";
import { capabilityUnsupported } from "../../protocol/capabilities/errors.ts";
import type { StreamSessionView } from "../../protocol/capabilities/stream-session.ts";
import { exact, transferBegin, UploadReader } from "../../protocol/session-protocol.ts";
import { copyDownload, uuid } from "../../protocol/transfers.ts";
import { adapterMethod, boundedInteger, fileRequest } from "./requests.ts";
import type { SessionSpec } from "./sessions.ts";

export function transferIntent(descriptor: CapabilityDescriptor<"files">, body: Record<string, unknown>) {
  const { direction, mode } = body;
  if (direction !== "upload" && direction !== "download") throw new ServiceError("Invalid transfer direction.", 400);
  const optional = ["mode", "app"];
  const upload = direction === "upload";
  exact(body, upload ? ["id", "direction", "path", "bytes", "sha256", "replace"] : ["id", "direction", "path"], optional);
  if (mode !== undefined && mode !== "stream" && mode !== "steps") throw new ServiceError("Invalid transfer mode.", 400);
  const id = uuid(body.id), { path, app } = fileRequest(descriptor, body, "transfer");
  if (!upload) return { id, path, app, direction, mode } as const;
  const bytes = boundedInteger(body.bytes, 0, descriptor.limits.transferBytes ?? Number.MAX_SAFE_INTEGER);
  const { sha256, replace } = body;
  if (typeof sha256 !== "string" || sha256.length !== 64 || !/^[a-f0-9]{64}$/.test(sha256) || typeof replace !== "boolean") {
    throw new ServiceError("Invalid upload checksum or replacement intent.", 400);
  }
  return { id, path, app, direction, mode, bytes, sha256, replace } as const;
}

export function streamTransfer(adapter: FilesAdapter, descriptor: CapabilityDescriptor<"files">, body: Record<string, unknown>): SessionSpec {
  const intent = transferIntent(descriptor, body);
  if (intent.mode === "steps" || !descriptor.limits.transferModes?.includes("stream")) throw capabilityUnsupported();
  const upload = intent.direction === "upload" ? adapterMethod(adapter, "upload") : undefined;
  const download = intent.direction === "download" ? adapterMethod(adapter, "download") : undefined;
  let progress: Pick<TransferResource, "state" | "offset" | "bytes" | "sha256" | "durable" | "error"> = {
    state: "created", offset: 0, bytes: intent.bytes ?? null, sha256: intent.sha256 ?? null, durable: false, error: null,
  };
  return {
    capability: "files", operation: "transfer", relay: intent.direction, lifetime: 3600, idle: 300,
    resource: (session: StreamSessionView) => ({
      id: session.id, target: session.target, direction: intent.direction, mode: "stream", ...progress,
      generation: session.generation, attachBefore: session.attachBefore, updatedAt: new Date().toISOString(),
    }),
    onEnd() {
      if (progress.state === "created") progress = { ...progress, state: "aborted", error: null };
      if (progress.state === "writing" || progress.state === "reading") progress = { ...progress, state: "unknown",
        error: upload ? "upload_publication_uncertain" : "session_incomplete" };
    },
    async call(ctx, channel) {
      const begin = transferBegin(await channel.receive(30), !!upload);
      if (begin.path !== intent.path || begin.app !== intent.app || (upload && begin.size !== intent.bytes)) {
        throw new ServiceError("Transfer begin differs from the admitted intent.", 409);
      }
      const check = () => { if (!ctx.authorized()) throw new ServiceError("Transfer authorization ended.", 401); };
      check();
      if (upload && intent.direction === "upload") {
        const reader = new UploadReader(channel, intent.bytes);
        const verify = () => {
          if (reader.finished && reader.checksum() !== intent.sha256) throw new ServiceError("Upload checksum differs from the admitted intent.", 409);
          check();
        };
        if (!reader.size) { await reader.finish(); verify(); }
        progress = { ...progress, state: "writing" };
        const uploaded = await upload(ctx, intent.path, { async read(maximum) {
          check();
          const data = await reader.read(Math.min(maximum, descriptor.limits.transferChunkBytes ?? 65536));
          verify();
          progress = { ...progress, offset: progress.offset + data.byteLength };
          return data;
        } }, intent.bytes, intent.replace, intent.app);
        verify();
        if (!reader.finished || uploaded.uploaded !== intent.bytes || uploaded.durable !== true) throw new ServiceError("Upload publication is unconfirmed.", 409,
          { code: "upload_publication_uncertain", outcome: "unknown" });
        progress = { ...progress, state: "committed", durable: true };
        await channel.sendControl({ type: "finish", bytes: intent.bytes, sha256: intent.sha256, durable: true });
        return;
      }
      if (!download) throw capabilityUnsupported();
      const source = await download(ctx, intent.path, intent.app);
      try {
        check();
        const bytes = boundedInteger(source.size, 0, descriptor.limits.transferBytes ?? Number.MAX_SAFE_INTEGER);
        progress = { ...progress, state: "reading", bytes };
        await channel.sendControl({ type: "begin", size: bytes });
        const completed = await copyDownload({ ...source, size: bytes,
          read: maximum => source.read(Math.min(maximum, descriptor.limits.transferChunkBytes ?? 65536)),
          verify: () => source.verify(), close: async () => {},
        }, { async write(data) {
          await channel.sendBytes(data);
          progress = { ...progress, offset: progress.offset + data.byteLength };
          return data.byteLength;
        } }, ctx);
        await channel.sendControl({ type: "finish", ...completed });
        progress = { ...progress, state: "verified", sha256: completed.sha256 };
      } finally { await source.close(); }
    },
  };
}
