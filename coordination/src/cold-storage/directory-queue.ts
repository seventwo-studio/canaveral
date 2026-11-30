import { mapStoreError, storeError } from "./store-common.ts";

type Work = (signal: AbortSignal) => Promise<unknown>;
interface Job {
  work: Work;
  signal: AbortSignal | undefined;
  resolve(value: unknown): void;
  reject(error: unknown): void;
  detachAbort(): void;
}

const deadlineMs = 30_000;
const stalled = () => storeError("unavailable", "Cold storage filesystem operation timed out.");

// A timed-out job keeps its slot until it settles, so a stale mount can hold at most one libuv filesystem thread.
class DirectoryQueue {
  private readonly waiting: Job[] = [];
  private running = false;
  private stalled = false;

  run<T>(signal: AbortSignal | undefined, work: (signal: AbortSignal) => Promise<T>): Promise<T> {
    if (this.stalled) return Promise.reject(stalled());
    if (signal?.aborted) return Promise.reject(mapStoreError(signal.reason));
    return new Promise<T>((resolve, reject) => {
      const job: Job = { work, signal, resolve: value => resolve(value as T), reject,
        detachAbort: () => signal?.removeEventListener("abort", abort) };
      const abort = () => {
        const index = this.waiting.indexOf(job);
        if (index >= 0) this.waiting.splice(index, 1);
        reject(mapStoreError(signal?.reason));
      };
      this.waiting.push(job);
      signal?.addEventListener("abort", abort, { once: true });
      this.dispatch();
    });
  }

  private dispatch(): void {
    if (this.running) return;
    const job = this.waiting.shift();
    if (!job) return;
    job.detachAbort();
    this.running = true;
    const controller = new AbortController();
    const signal = job.signal ? AbortSignal.any([job.signal, controller.signal]) : controller.signal;
    const timer = setTimeout(() => {
      this.stalled = true;
      const error = stalled();
      controller.abort(error);
      job.reject(error);
      for (const waiting of this.waiting.splice(0)) {
        waiting.detachAbort();
        waiting.reject(error);
      }
    }, deadlineMs);
    const aborted = () => job.reject(mapStoreError(signal.reason));
    signal.addEventListener("abort", aborted, { once: true });
    void Promise.resolve().then(() => {
      signal.throwIfAborted();
      return job.work(signal);
    }).then(job.resolve, error => job.reject(mapStoreError(error))).finally(() => {
      clearTimeout(timer);
      signal.removeEventListener("abort", aborted);
      this.running = false;
      this.stalled = false;
      this.dispatch();
    });
  }
}

export const directoryQueue = new DirectoryQueue();
