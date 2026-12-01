import { ServiceError } from '../../errors.ts';

export interface VideoOptions { fps: number; durationSeconds: number; bitRate: number }
export const MAX_VIDEO_SECONDS = 180;
export function validateVideoOptions(value: VideoOptions): VideoOptions {
  if (value.fps !== 30 || !Number.isSafeInteger(value.durationSeconds) || value.durationSeconds < 1 || value.durationSeconds > MAX_VIDEO_SECONDS ||
      !Number.isSafeInteger(value.bitRate) || value.bitRate < 100000 || value.bitRate > 20000000) throw new ServiceError('Video requires 30 fps, 1–180 seconds and 100000–20000000 bits per second.', 400);
  return { fps: 30, durationSeconds: value.durationSeconds, bitRate: value.bitRate };
}
