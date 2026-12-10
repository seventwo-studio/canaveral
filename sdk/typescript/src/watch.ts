/*
 * Watch invariant
 *
 * - At most one callback (`onChange`, `onCheckpoint` or `relist`) runs at a time.
 * - Recovery (a reconnect or a relist) never starts while a callback from an earlier
 *   connection is in flight: it waits for that callback to settle and reports a rejection
 *   even if the socket has closed meanwhile.
 * - Nothing from an earlier connection touches the view after recovery starts: each socket
 *   belongs to a numbered connection generation, its frames are dropped when it closes and
 *   a callback result counts only for the latest generation.
 * - Memory is bounded: a connection queues at most `maxPendingFrames` frames while a
 *   callback is pending; on overflow the SDK closes it and resumes from the cursor.
 *
 * The cursor advances only when a callback for that frame completes.
 */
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
  /**
   * Frames a connection may queue while a callback is pending (default 1024). On overflow
   * the SDK closes the stream and resumes from the last completed frame.
   */
  maxPendingFrames?: number;
};

type Frame = Schemas["WatchUpsert"] | Schemas["WatchDelete"] | Schemas["WatchCheckpoint"];

/** Frames one connection may hold while a callback is pending before the SDK closes and resumes it. */
const defaultMaxPendingFrames = 1024;

/** One socket and the frames it delivered that no callback has started yet. */
interface Connection {
  readonly generation: number;
  readonly socket: WatchSocket;
  readonly frames: Frame[];
  open: boolean;
}

export function startWatch(
  base: URL, options: WatchOptions,
  factory: WatchFactory = (url, subprotocol) => new WebSocket(url, subprotocol),
  authorization?: string,
): () => void {
  const maxPending = options.maxPendingFrames ?? defaultMaxPendingFrames;
  if (!Number.isSafeInteger(maxPending) || maxPending < 1) throw new TypeError("Expected a positive maxPendingFrames.");
  let connection: Connection | undefined;
  let generation = 0;
  // The settled form of the one callback that may be running. Recovery awaits it.
  let inFlight: Promise<void> | undefined;
  let timer: ReturnType<typeof setTimeout> | undefined;
  let cursor = options.cursor ?? null;
  let failures = 0;
  let needsRelist = options.cursor === undefined;
  const controller = new AbortController();
  const stopped = () => controller.signal.aborted;
  const state = (value: WatchState) => options.onState?.(value);

  /** Close a connection and drop the frames it queued; its in-flight callback still settles. */
  function release(conn: Connection) {
    if (!conn.open) return;
    conn.open = false;
    conn.frames.length = 0;
    conn.socket.close();
  }
  const destroy = () => {
    controller.abort();
    clearTimeout(timer);
    if (connection) release(connection);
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

  /** Run queued frames of the current open connection, one callback at a time. */
  function pump() {
    while (!inFlight && !stopped() && connection?.open && connection.frames.length) {
      const conn = connection;
      const frame = conn.frames.shift()!;
      let result: void | PromiseLike<void>;
      try {
        result = frame.type === "checkpoint" ? options.onCheckpoint?.(frame.cursor) : options.onChange(frame);
      } catch (error) {
        failed(conn, error);
        return;
      }
      if (result && typeof result.then === "function") {
        inFlight = Promise.resolve(result).then(() => undefined, (error: unknown) => ({ error })).then(failure => {
          inFlight = undefined;
          if (failure) failed(conn, failure.error);
          else completed(conn, frame);
          pump();
        });
        return;
      }
      completed(conn, frame);
    }
  }

  /**
   * A callback finished applying a frame. Recovery waits for in-flight callbacks, so this
   * connection is still the latest one even if its socket closed meanwhile.
   */
  function completed(conn: Connection, frame: Frame) {
    if (stopped() || conn.generation !== generation) return;
    if (conn.open) failures = 0;
    cursor = frame.cursor;
  }

  /** A callback threw or rejected, possibly after its socket closed: report it and relist. */
  function failed(conn: Connection, error: unknown) {
    if (stopped() || conn.generation !== generation) return;
    needsRelist = true;
    options.onError?.(error);
    if (!conn.open) return; // Its close already scheduled recovery, which waits for this callback.
    release(conn);
    later();
  }

  async function connect() {
    // Recovery never overlaps a callback from an earlier connection.
    while (inFlight) await inFlight;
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
    let socket: WatchSocket;
    try {
      socket = factory(url, protocol, authorization ? { Authorization: authorization } : {});
    } catch {
      later();
      return;
    }
    const conn: Connection = { generation: ++generation, socket, frames: [], open: true };
    connection = conn;
    let live = false;
    const active = () => conn.open && connection === conn && !stopped();
    socket.addEventListener("open", () => {
      if (!active()) return;
      if (socket.protocol !== protocol) terminate("incompatible");
    });
    socket.addEventListener("message", event => {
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
      if (conn.frames.length >= maxPending) {
        // A callback is holding the stream too long: resume from the last completed frame.
        release(conn);
        later();
        return;
      }
      conn.frames.push(message);
      pump();
    });
    socket.addEventListener("close", event => {
      if (!active()) return;
      conn.open = false;
      conn.frames.length = 0;
      if (event.code === 4401) terminate("signed-out");
      else if (event.code === 4403) terminate("access-lost");
      else {
        needsRelist ||= event.code === 4409;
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
