import { record } from '../protocol/sdk-session.ts';
import type { FileStep, FileTransfer } from './linux-transfer.ts';

export function fileReply<T extends FileTransfer | FileStep>(value: unknown, leaseId: string, id: string, step?: number): T {
  if (!record(value) || value.id !== id || typeof value.state !== 'string' || typeof value.updatedAt !== 'string' ||
      !Number.isFinite(Date.parse(value.updatedAt)) || (step !== undefined ? value.step !== step : value.leaseId !== leaseId)) {
    throw new TypeError('Transfer response');
  }
  return value as unknown as T;
}
