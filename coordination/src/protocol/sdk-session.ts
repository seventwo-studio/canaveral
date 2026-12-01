import { ConsumerConfigurationError, ConsumerError } from './consumer-errors.ts';

export function record(value: unknown): value is Record<string, unknown> {
  return value !== null && typeof value === 'object' && !Array.isArray(value) && !Buffer.isBuffer(value);
}
export function identifier(value: unknown): string {
  if (typeof value !== 'string' || value.length !== 36 || !/^[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}$/i.test(value)) throw new ConsumerConfigurationError('A persisted UUID is required.', 'invalid_request');
  return value.toLowerCase();
}

export class SessionError extends ConsumerError {
  readonly status: number;
  constructor(message: string, code = 'session_protocol_error', requestId?: string, uncertain = true, status = 409) {
    super('SessionError', message, code, { ...(requestId ? { requestId } : {}), ...(uncertain ? { outcome: 'unknown' as const } : {}) });
    this.status = status;
  }
}

/** Serializes one direction without blocking the other direction. */
export class Serial {
  #tail: Promise<unknown> = Promise.resolve();
  run<T>(work: () => Promise<T>): Promise<T> {
    const next = this.#tail.then(work); this.#tail = next.catch(() => {}); return next;
  }
}
