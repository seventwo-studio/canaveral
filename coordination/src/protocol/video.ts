import { ServiceError } from "../errors.ts";

export interface VideoOptions { fps: number; durationSeconds: number; bitRate: number }
export const MAX_VIDEO_BYTES = 512 * 1024 * 1024;
export const MAX_VIDEO_SECONDS = 180;
/** Longest single read: the whole capture plus its exit grace. Android emits no frames
 * while the screen is static, so a quiet stretch can last until the time limit. */
export const MAX_VIDEO_READ_MS = (MAX_VIDEO_SECONDS + 10) * 1000;
export function validateVideoOptions(value: VideoOptions): VideoOptions {
  if (value.fps !== 30 || !Number.isSafeInteger(value.durationSeconds) || value.durationSeconds < 1 || value.durationSeconds > MAX_VIDEO_SECONDS ||
      !Number.isSafeInteger(value.bitRate) || value.bitRate < 100000 || value.bitRate > 20000000) throw new ServiceError('Video requires 30 fps, 1–180 seconds and 100000–20000000 bits per second.', 400);
  return { fps: 30, durationSeconds: value.durationSeconds, bitRate: value.bitRate };
}

/** Checks the streamed MP4 box envelope without buffering box bodies or decoding video. */
export class Mp4Envelope {
  private header = Buffer.alloc(0);
  private remaining = 0;
  private boxes = 0;
  private movie = false;
  private fragment = false;
  private media = false;
  push(data: Uint8Array): void {
    let offset = 0;
    while (offset < data.length) {
      if (this.remaining) { const count = Math.min(this.remaining, data.length - offset); this.remaining -= count; offset += count; continue; }
      const target = this.header.length >= 8 && this.header.readUInt32BE(0) === 1 ? 16 : 8;
      const count = Math.min(target - this.header.length, data.length - offset);
      this.header = Buffer.concat([this.header, data.subarray(offset, offset + count)]); offset += count;
      if (this.header.length < target) continue;
      if (target === 8 && this.header.readUInt32BE(0) === 1) continue;
      const size = target === 16 ? Number(this.header.readBigUInt64BE(8)) : this.header.readUInt32BE(0), type = this.header.toString('ascii', 4, 8);
      if (!Number.isSafeInteger(size) || size < target || size > MAX_VIDEO_BYTES || !/^[A-Za-z0-9 ]{4}$/.test(type) || (!this.boxes && type !== 'ftyp')) throw new ServiceError('Video did not contain a bounded MP4 stream.', 409);
      if (type === 'moov') this.movie = true;
      if (type === 'moof') { if (!this.movie) throw new ServiceError('MP4 fragment preceded initialization.', 409); this.fragment = true; }
      if (type === 'mdat') { if (!this.fragment) throw new ServiceError('MP4 media preceded a fragment.', 409); this.media = true; }
      this.boxes++; this.remaining = size - target; this.header = Buffer.alloc(0);
    }
  }
  complete(): boolean { return this.boxes > 0 && this.movie && this.fragment && this.media && !this.remaining && !this.header.length; }
}
