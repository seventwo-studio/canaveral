import { ApiError, retryDelay } from "@canaveral/sdk";
import type { CanaveralClient, WatchOptions } from "@canaveral/sdk";

/** Reauthorize a fresh stream after the SDK closes the previous grant's stream. */
export function watchView(client: CanaveralClient, options: WatchOptions) {
  const controller = new AbortController();
  const { signal } = controller;
  let stop: (() => void) | undefined;
  let timer: ReturnType<typeof setTimeout>;
  let failures = 0;

  async function recover() {
    try {
      const cursor = await options.relist(signal);
      if (!signal.aborted) subscribe(cursor);
    } catch (error) {
      if (!(error instanceof ApiError && error.status === 401)) later();
    }
  }

  function later() {
    if (!signal.aborted) timer = setTimeout(() => void recover(), retryDelay(failures++));
  }

  function subscribe(cursor: string | null | undefined) {
    stop = client.watchResources({
      ...options,
      cursor,
      // Return the callbacks' results so the SDK holds the cursor until they complete.
      onChange(message) {
        failures = 0;
        return options.onChange(message);
      },
      onCheckpoint(cursor) {
        failures = 0;
        return options.onCheckpoint?.(cursor);
      },
      onState(state) {
        options.onState?.(state);
        if (state === "access-lost") later();
      },
    });
  }

  subscribe(options.cursor);
  return () => {
    controller.abort();
    clearTimeout(timer);
    stop?.();
  };
}

