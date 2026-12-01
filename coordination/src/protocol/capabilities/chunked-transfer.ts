import { ServiceError } from "../../errors.ts";
import { MAX_BINARY_BYTES, UploadReader } from "../session-protocol.ts";
import type { SessionChannel } from "../session-protocol.ts";
import { atomicUpload, copyDownload, copyUpload, transferSize, uuid, WIRE_CHUNK } from "../transfers.ts";
import type { ByteReader, ByteWriter, PinnedDirectory, TransferGuard, VerifiedDownload } from "../transfers.ts";

export type TransferIntent =
  | { id: string; direction: "upload"; path: string; bytes: number; sha256: string; replace: boolean }
  | { id: string; direction: "download"; path: string };

export interface ChunkedUpload {
  begin(intent: Extract<TransferIntent, { direction: "upload" }>): Promise<void>;
  write(offset: number, data: Uint8Array): Promise<number>;
  finish(bytes: number, sha256: string): Promise<{ durable: true }>;
  abort(): Promise<"removed" | "unknown">;
}
export type ChunkedDownload = VerifiedDownload;

export const TRANSFER_CHUNK_BYTES = Math.min(MAX_BINARY_BYTES, WIRE_CHUNK);

export function nextUploadOffset(offset: number, cursor: number, data: Uint8Array, size: number, cap = TRANSFER_CHUNK_BYTES): number {
  transferSize(offset);
  transferSize(cursor);
  transferSize(size);
  if (!Number.isSafeInteger(cap) || cap < 1 || cap > TRANSFER_CHUNK_BYTES ||
      offset !== cursor || !(data instanceof Uint8Array) || !data.byteLength || data.byteLength > cap || data.byteLength > size - cursor) {
    throw new ServiceError("Invalid upload offset or chunk length.", 400);
  }
  return cursor + data.byteLength;
}

export function verifyUploadFinish(bytes: number, sha256: string, expectedBytes: number, expectedDigest: string): void {
  if (transferSize(bytes) !== transferSize(expectedBytes) ||
      typeof sha256 !== "string" || sha256.length !== 64 || !/^[a-f0-9]{64}$/.test(sha256) || sha256 !== expectedDigest) {
    throw new ServiceError("Upload byte count or digest did not match.", 400);
  }
}

export function copyTransferUpload(reader: ByteReader, writer: ByteWriter, size: number, guard: TransferGuard): Promise<void> {
  return copyUpload(reader, writer, size, guard, TRANSFER_CHUNK_BYTES);
}

export function copyTransferDownload(source: ChunkedDownload, writer: ByteWriter, guard: TransferGuard): Promise<{ bytes: number; sha256: string }> {
  return copyDownload(source, writer, guard);
}

/** Reference for replacement on a pinned destination. A no-replace transfer
 * requires a provider that implements atomic no-replace publication. */
export async function publishReplacementUpload(
  directory: PinnedDirectory, name: string, channel: SessionChannel, intent: Extract<TransferIntent, { direction: "upload" }>, guard: TransferGuard,
): Promise<{ uploaded: number; durable: true }> {
  if (intent.replace !== true) throw new ServiceError("Replacement must be explicit.", 400);
  uuid(intent.id);
  verifyUploadFinish(intent.bytes, intent.sha256, intent.bytes, intent.sha256);
  const reader = new UploadReader(channel, intent.bytes);
  if (!intent.bytes) {
    // copyUpload does not request any bytes for an empty source.
    if (guard.signal?.aborted || !guard.authorized()) throw new ServiceError("Transfer authorization ended.", 401);
    await reader.finish();
    verifyUploadFinish(0, reader.checksum(), intent.bytes, intent.sha256);
  }
  return atomicUpload(directory, name, {
    async read(maximum) {
      const data = await reader.read(Math.min(maximum, TRANSFER_CHUNK_BYTES));
      if (reader.finished) verifyUploadFinish(intent.bytes, reader.checksum(), intent.bytes, intent.sha256);
      return data;
    },
  }, intent.bytes, guard);
}
