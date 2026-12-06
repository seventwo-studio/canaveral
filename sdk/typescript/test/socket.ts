import { validateWatchHandshakeFailure, validateWatchMessage, validateWatchRefusal, validateWatchUpgrade } from "./contract.js";
import type { Schemas, WatchFactory } from "../src/index.js";
import type { FakeReply } from "./contract.js";

const refusals = {
  4401: { status: 401, code: "unauthenticated", title: "Unauthenticated" },
  4403: { status: 403, code: "forbidden", title: "Forbidden" },
  4409: { status: 410, code: "cursor_expired", title: "Cursor expired" },
  1013: { status: 503, code: "unavailable", title: "Unavailable" },
} as const;

export class ScriptedSocket {
  private readonly events = new EventTarget();

  addEventListener(type: "open", handler: () => void): void;
  addEventListener(type: "close", handler: (event: { code: number }) => void): void;
  addEventListener(type: "message", handler: (event: { data: unknown }) => void): void;
  addEventListener(type: string, handler: (() => void) | ((event: { code: number }) => void) | ((event: { data: unknown }) => void)): void {
    this.events.addEventListener(type, handler as EventListener);
  }
  readonly protocol = "canaveral.watch.v1";
  closed = false;

  open() { this.events.dispatchEvent(new Event("open")); }
  close(code = 1000) {
    this.closed = true;
    this.events.dispatchEvent(Object.assign(new Event("close"), { code }));
  }
  refuse(code: keyof typeof refusals) {
    const reason = refusals[code];
    const problem: Schemas["Problem"] = { ...reason, type: `urn:canaveral:problem:${reason.code}` };
    validateWatchRefusal(code, problem);
    this.message({ version: 1, type: "problem", problem });
    this.close(code);
  }

  failUpgrade(reply: FakeReply) {
    validateWatchHandshakeFailure(reply);
    this.close(1006); // Browsers hide the handshake response and its headers.
  }

  message(frame: unknown) {
    validateWatchMessage(frame);
    this.rawMessage(JSON.stringify(frame));
  }

  rawMessage(data: string) {
    this.events.dispatchEvent(Object.assign(new Event("message"), { data }));
  }
}

export function sockets() {
  const connections: { socket: ScriptedSocket; url: URL; headers: Readonly<Record<string, string>> }[] = [];
  const factory: WatchFactory = (url, protocol, headers) => {
    const requestUrl = new URL(url);
    requestUrl.protocol = requestUrl.protocol === "wss:" ? "https:" : "http:";
    validateWatchUpgrade(requestUrl, protocol);
    const socket = new ScriptedSocket();
    connections.push({ socket, url, headers });
    return socket;
  };
  return { connections, factory };
}
