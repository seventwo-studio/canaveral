import { retryDelay } from "./backoff.js";
import { ApiError } from "./client.js";
import type { Schemas } from "./client.js";

const protocol = "canaveral.watch.v1";

export type WatchScope =
  | { scope: "installation" }
  | { scope: "organisation"; organisationId: string }
  | { scope: "project"; organisationId: string; projectId: string };

export type WatchState = "connecting" | "live" | "reconnecting" | "relisting" | "revoked" | "incompatible";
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
  onChange(message: Schemas["WatchUpsert"] | Schemas["WatchDelete"]): void;
  onState?(state: WatchState): void;
  onCheckpoint?(cursor: string): void;
};

export function startWatch(
  base: URL, options: WatchOptions,
  factory: WatchFactory = (url, subprotocol) => new WebSocket(url, subprotocol),
  authorization?: string,
): () => void {
  let socket: WatchSocket | undefined;
  let timer: ReturnType<typeof setTimeout> | undefined;
  let cursor = options.cursor ?? null;
  let failures = 0;
  let needsRelist = false;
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
  const terminate = (value: "revoked" | "incompatible") => {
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

  async function connect() {
    if (stopped()) return;
    if (needsRelist) {
      state("relisting");
      try {
        cursor = await options.relist(controller.signal);
        needsRelist = false;
      } catch (error) {
        if (stopped()) return;
        if (error instanceof ApiError && [401, 403, 404].includes(error.status)) terminate("revoked");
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
    let opened = false;
    const active = () => socket === current && !stopped();
    current.addEventListener("open", () => {
      if (!active()) return;
      opened = true;
      if (current.protocol !== protocol) terminate("incompatible");
      else state("live");
    });
    current.addEventListener("message", event => {
      if (!active()) return;
      const message = parseFrame(event.data);
      if (!message) {
        terminate("incompatible");
        return;
      }
      if (message.type === "problem") {
        if (message.problem.code === "cursor_expired") needsRelist = true;
        else if ([401, 403, 404].includes(message.problem.status)) {
          terminate("revoked");
          return;
        }
        // A terminal problem frame is followed by a close. Retire this socket now.
        socket = undefined;
        current.close();
        later();
        return;
      }
      failures = 0;
      if (message.type === "checkpoint") options.onCheckpoint?.(message.cursor);
      else options.onChange(message);
      cursor = message.cursor;
    });
    current.addEventListener("close", event => {
      if (!active()) return;
      socket = undefined;
      if (event.code === 4403) terminate("revoked");
      else {
        // Browsers hide HTTP handshake status (including 410). Relist on a failed
        // upgrade with a cursor and let the authenticated read distinguish lost access.
        needsRelist = event.code === 4409 || !opened;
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
