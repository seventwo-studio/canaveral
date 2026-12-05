import { validateWatchMessage, validateWatchUpgrade } from "./contract.js";
import type { WatchFactory } from "../src/index.js";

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
  message(frame: unknown) {
    validateWatchMessage(frame);
    this.events.dispatchEvent(Object.assign(new Event("message"), { data: JSON.stringify(frame) }));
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
