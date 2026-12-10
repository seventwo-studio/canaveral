import { retryDelay } from "./backoff.js";
import { ApiError } from "./client.js";
import type { Schemas } from "./client.js";

const protocol = "canaveral.watch.v1";

export type WatchScope =
  | { scope: "installation" }
  | { scope: "organisation"; organisationId: string }
  | { scope: "project"; organisationId: string; projectId: string };

export type WatchState = "connecting" | "live" | "reconnecting" | "relisting" | "signed-out" | "access-lost" | "incompatible";
export interface WatchSocket {
  readonly protocol: string;
  addEventListener(type: "open", handler: () => void): void;
  addEventListener(type: "close", handler: (event: { code: number }) => void): void;
  addEventListener(type: "message", handler: (event: { data: unknown }) => void): void;
  close(): void;
}
export type WatchFactory = (url: URL, protocol: string, headers: Readonly<Record<string, string>>) => WatchSocket;

export type WatchOptions = WatchScope & {
  cursor?: string | null;
  /** Reload the scoped view and return the checkpoint from its first page. */
  relist(signal: AbortSignal): Promise<string | null>;
  /**
   * Apply one change. Frames are delivered one at a time: a returned promise holds later
   * frames until it settles. The cursor advances only after the callback completes.
   */
  onChange(message: Schemas["WatchUpsert"] | Schemas["WatchDelete"]): void | PromiseLike<void>;
  onState?(state: WatchState): void;
  onCheckpoint?(cursor: string): void | PromiseLike<void>;
  /**
   * A change or checkpoint callback threw or rejected. The SDK closes the stream without
   * advancing the cursor past that frame, then relists before accepting another frame.
   */
  onError?(error: unknown): void;
};

type Frame = Schemas["WatchUpsert"] | Schemas["WatchDelete"] | Schemas["WatchCheckpoint"];

export function startWatch(
  base: URL, options: WatchOptions,
  factory: WatchFactory = (url, subprotocol) => new WebSocket(url, subprotocol),
  authorization?: string,
): () => void {
  let socket: WatchSocket | undefined;
  let timer: ReturnType<typeof setTimeout> | undefined;
  let cursor = options.cursor ?? null;
  let failures = 0;
  let needsRelist = options.cursor === undefined;
  // Frames wait here while a callback is pending, so the cursor never passes an unfinished one.
  const queue: { from: WatchSocket; message: Frame }[] = [];
  let busy = false;
  const controller = new AbortController();
  const stopped = () => controller.signal.aborted;
  const state = (value: WatchState) => options.onState?.(value);
  const destroy = () => {
    controller.abort();
    clearTimeout(timer);
    const previous = socket;
    socket = undefined;
    previous?.close();
  };
  const terminate = (value: "signed-out" | "access-lost" | "incompatible") => {
    destroy();
    state(value);
  };

  function later() {
    if (stopped()) return;
    state("reconnecting");
    // Delay even after a successful upgrade unless the stream delivered a valid frame.
    const delay = retryDelay(failures++);
    timer = setTimeout(() => void connect(), delay);
  }

  const isCurrent = (from: WatchSocket) => socket === from && !stopped();

  function drain() {
    while (!busy && queue.length) {
      const { from, message } = queue.shift()!;
      if (!isCurrent(from)) continue;
      let result: void | PromiseLike<void>;
      try {
        result = message.type === "checkpoint" ? options.onCheckpoint?.(message.cursor) : options.onChange(message);
      } catch (error) {
        failed(from, error);
        continue;
      }
      if (result && typeof result.then === "function") {
        busy = true;
        result.then(() => {
          busy = false;
          accept(from, message);
          drain();
        }, (error: unknown) => {
          busy = false;
          failed(from, error);
          drain();
        });
        return;
      }
      accept(from, message);
    }
  }

  function accept(from: WatchSocket, message: Frame) {
    // A stream closed while its callback ran resumes from the last completed frame.
    if (!isCurrent(from)) return;
    failures = 0;
    cursor = message.cursor;
  }

  function failed(from: WatchSocket, error: unknown) {
    if (!isCurrent(from)) return;
    socket = undefined;
    from.close();
    needsRelist = true;
    options.onError?.(error);
    later();
  }

  async function connect() {
    if (stopped()) return;
    if (needsRelist) {
      state("relisting");
      try {
        cursor = await options.relist(controller.signal);
        needsRelist = false;
      } catch (error) {
        if (stopped()) return;
        if (error instanceof ApiError && error.status === 401) terminate("signed-out");
        else if (error instanceof ApiError && [403, 404].includes(error.status)) terminate("access-lost");
        else later();
        return;
      }
    }
    if (stopped()) return;
    const url = new URL(base);
    url.searchParams.set("scope", options.scope);
    if ("organisationId" in options) url.searchParams.set("organisationId", options.organisationId);
    if ("projectId" in options) url.searchParams.set("projectId", options.projectId);
    if (cursor) url.searchParams.set("cursor", cursor);
    let current: WatchSocket;
    try {
      current = factory(url, protocol, authorization ? { Authorization: authorization } : {});
    } catch {
      later();
      return;
    }
    socket = current;
    let live = false;
    const active = () => socket === current && !stopped();
    current.addEventListener("open", () => {
      if (!active()) return;
      if (current.protocol !== protocol) terminate("incompatible");
    });
    current.addEventListener("message", event => {
      if (!active()) return;
      const message = parseFrame(event.data);
      if (!message) {
        terminate("incompatible");
        return;
      }
      // The server sends the refusal before closing. The close code drives recovery.
      if (message.type === "problem") return;
      if (!live) {
        live = true;
        state("live");
      }
      queue.push({ from: current, message });
      drain();
    });
    current.addEventListener("close", event => {
      if (!active()) return;
      socket = undefined;
      if (event.code === 4401) terminate("signed-out");
      else if (event.code === 4403) terminate("access-lost");
      else {
        needsRelist = event.code === 4409;
        later();
      }
    });
  }

  state("connecting");
  void connect();
  return destroy;
}

function parseFrame(data: unknown): Schemas["WatchMessage"] | undefined {
  if (typeof data !== "string") return;
  try {
    const message = JSON.parse(data);
    if (message?.version !== 1) return;
    if (message.type === "problem" && typeof message.problem?.code === "string" &&
        typeof message.problem.status === "number") return message;
    if (typeof message.cursor !== "string" || message.cursor.length === 0) return;
    if (message.type === "checkpoint") return message;
    if ((message.type === "upsert" || message.type === "delete") &&
        typeof message.subject?.kind === "string" && typeof message.subject.id === "string" &&
        Number.isSafeInteger(message.resourceVersion) && message.resourceVersion > 0 &&
        (message.type === "delete" || (message.resource && typeof message.resource === "object"))) {
      return message;
    }
  } catch {
    return;
  }
}
