/** Capped exponential backoff with jitter, shared by watch and mutation recovery. */
export function retryDelay(failures: number) {
  const base = 250 * 2 ** Math.min(failures, 7);
  return Math.min(30_000, Math.round(base * (0.75 + Math.random() * 0.5)));
}

export function retryAfterDelay(header: string | null) {
  if (!header) return 0;
  const milliseconds = /^\d+$/.test(header) ? Number(header) * 1000 : Date.parse(header) - Date.now();
  return Number.isNaN(milliseconds) ? 0 : Math.max(0, milliseconds);
}

export async function waitForRetry(delay: number, signal?: AbortSignal | null) {
  signal?.throwIfAborted();
  if (delay <= 0) return;
  await new Promise<void>((resolve, reject) => {
    const timer = setTimeout(() => {
      signal?.removeEventListener("abort", cancel);
      resolve();
    }, delay);
    function cancel() {
      clearTimeout(timer);
      reject(signal?.reason);
    }
    signal?.addEventListener("abort", cancel, { once: true });
  });
}
