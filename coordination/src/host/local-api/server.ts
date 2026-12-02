import { randomUUID } from "node:crypto";
import { chmodSync, renameSync } from "node:fs";
import { createServer, type IncomingMessage, type ServerResponse } from "node:http";
import type { Socket } from "node:net";
import { dirname } from "node:path";
import type { Duplex } from "node:stream";
import { object, ServiceError } from "../../errors.ts";
import { present, syncDirectory } from "../../runtime-process.ts";
import { lockSocket, rememberSocket, removeRememberedSocket, stageSocket, type LocalApiConfig } from "./config.ts";
import { LocalCredentials, unauthenticated, type LocalPrincipal, type Scope } from "./credentials.ts";

export const notFound = () => new ServiceError("Unknown host-local resource.", 404);
export interface Authority {
  principal: LocalPrincipal;
  current(scope?: Scope): LocalPrincipal;
  authorized(scope?: Scope): boolean;
}

export interface LocalReply { status?: number; body: unknown }
export interface LocalApi {
  host(): Promise<unknown>;
  inventory(): Promise<unknown>;
  modules(): Promise<unknown>;
  route?(method: string, path: string, authority: Authority, body: () => Promise<Record<string, unknown>>, signal: AbortSignal): Promise<LocalReply | undefined>;
  upgrade?(path: string, authority: Authority, request: IncomingMessage, socket: Duplex, head: Buffer): void;
}

export function countHeader(request: IncomingMessage, header: string): number {
  return request.headersDistinct[header]?.length ?? 0;
}

function requestPath(request: IncomingMessage): string {
  if (request.headers.origin !== undefined) throw new ServiceError("Browser origins are not supported.", 403);
  const uri = request.url ?? "";
  if (request.headers.cookie !== undefined || countHeader(request, "host") !== 1 ||
      countHeader(request, "authorization") > 1 || uri.length > 8192 || !uri.startsWith("/") || uri.includes("//") ||
      /[?#\\\x00-\x20\x7f]|%(?![\da-f]{2})|%2f|%5c|%00/i.test(uri)) {
    throw new ServiceError("Invalid local API request target or headers.", 400);
  }
  try {
    if (decodeURIComponent(uri).split("/").some(part => part === "." || part === ".." || /[\x00-\x20\x7f]/.test(part))) throw new Error();
  } catch { throw new ServiceError("Invalid local API request target.", 400); }
  return uri.replace(/\/$/, "") || "/";
}

async function json(request: IncomingMessage): Promise<Record<string, unknown>> {
  const declared = request.headers["content-length"];
  if (countHeader(request, "content-length") !== 1 || !declared || !/^\d+$/.test(declared)) throw new ServiceError("A single Content-Length is required.", 400);
  const length = Number(declared), maximum = 1024 * 1024;
  if (length < 1 || length > maximum) throw new ServiceError("Request body exceeds the endpoint's size limit.", 413);
  const chunks: Buffer[] = [];
  let size = 0;
  for await (const chunk of request as AsyncIterable<Buffer>) {
    size += chunk.length;
    if (size > length) throw new ServiceError("Request body exceeds its declared size.", 413);
    chunks.push(chunk);
  }
  if (size !== length || !request.complete) throw new ServiceError("Incomplete request.", 400);
  try { return object(JSON.parse(new TextDecoder("utf-8", { fatal: true }).decode(Buffer.concat(chunks, size)))); }
  catch { throw new ServiceError("Malformed request.", 400); }
}

function failure(error: unknown, mutation = false): Required<LocalReply> {
  const known = error instanceof ServiceError ? error :
    new ServiceError("Host-local service unavailable.", 503, { retryable: false, ...(mutation ? { outcome: "unknown" } : {}) });
  const { message, retryable, outcome, status } = known;
  return { status, body: { error: message, message, code: known.code, requestId: randomUUID(), retryable, ...(outcome ? { outcome } : {}) } };
}

function respond(response: ServerResponse, { status = 200, body }: LocalReply): void {
  if (response.destroyed) return;
  const data = Buffer.from(JSON.stringify(body));
  response.writeHead(status, { "Content-Type": "application/json", "Content-Length": data.length,
    "Cache-Control": "no-store", "X-Content-Type-Options": "nosniff", "Connection": "close" });
  response.end(data);
}

export async function listenLocalApi(state: string, config: LocalApiConfig, api: LocalApi): Promise<{ close(): Promise<void> }> {
  const credentials = new LocalCredentials(state, config.credentialStore);
  credentials.list(); // Fail before listening if the chosen store cannot be read safely.
  let closed = false, started = false, pending = 0;
  const authority = (request: IncomingMessage): Authority => {
    const header = request.headers.authorization;
    const principal = credentials.authenticate(header);
    const current = (scope?: Scope) => {
      if (closed || !started) throw unauthenticated();
      const now = credentials.authenticate(header, scope);
      if (now.id !== principal.id || now.owner !== principal.owner) throw unauthenticated();
      return now;
    };
    return { principal, current, authorized: scope => { try { current(scope); return true; } catch { return false; } } };
  };
  const server = createServer({ headersTimeout: 5000, requestTimeout: 10000, maxHeaderSize: 16384, connectionsCheckingInterval: 1000 });
  server.maxConnections = 128;
  server.maxRequestsPerSocket = 1;
  const sockets = new Set<Socket>(), requests = new Set<Promise<void>>();
  server.on("connection", (socket: Socket) => { sockets.add(socket); socket.once("close", () => sockets.delete(socket)); });
  const handle = (request: IncomingMessage, response: ServerResponse) => {
    const cancel = new AbortController();
    response.once("close", () => { if (!response.writableFinished) cancel.abort(); });
    const work = (async () => {
      try {
        if (pending >= 64) throw new ServiceError("Host-local request admission is busy.", 429);
        pending++;
        try {
          const path = requestPath(request);
          const auth = authority(request);
          const watch = setInterval(() => { if (!auth.authorized()) cancel.abort(unauthenticated()); }, 100);
          watch.unref();
          const stopWatch = () => clearInterval(watch);
          cancel.signal.addEventListener("abort", stopWatch, { once: true });
          try {
            if (request.headers["transfer-encoding"] !== undefined || request.headers.expect !== undefined ||
                request.headers.trailer !== undefined || request.headers.upgrade !== undefined ||
                (request.method === "GET" && ![undefined, "0"].includes(request.headers["content-length"]))) {
              throw new ServiceError("Invalid request framing.", 400);
            }
            if (request.method === "GET" && ["/v1/host", "/v1/host/inventory", "/v1/host/modules"].includes(path)) {
              auth.current("host:read");
              const body = await (path === "/v1/host" ? api.host() : path === "/v1/host/inventory" ? api.inventory() : api.modules());
              auth.current("host:read");
              return respond(response, { body });
            }
            const result = await api.route?.(request.method ?? "", path, auth, () => json(request), cancel.signal);
            if (!result) throw notFound();
            auth.current();
            respond(response, result);
          } finally {
            stopWatch();
            cancel.signal.removeEventListener("abort", stopWatch);
          }
        } finally { pending--; }
      } catch (error) { respond(response, failure(cancel.signal.reason instanceof ServiceError ? cancel.signal.reason : error, request.method === "POST")); }
    })();
    requests.add(work);
    void work.then(() => requests.delete(work), () => { requests.delete(work); response.destroy(); });
  };
  server.on("request", handle);
  server.on("checkContinue", handle);
  server.on("checkExpectation", handle);
  server.on("upgrade", (request, socket, head) => {
    try {
      const path = requestPath(request), auth = authority(request);
      if (!api.upgrade) throw notFound();
      api.upgrade(path, auth, request, socket, head);
    } catch (error) {
      const { status, body } = failure(error), data = JSON.stringify(body);
      socket.end(`HTTP/1.1 ${status} Rejected\r\nContent-Type: application/json\r\nContent-Length: ${Buffer.byteLength(data)}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n${data}`);
    }
  });

  const endpoint = config.listen;
  const socketLock = "socket" in endpoint ? lockSocket(endpoint.socket) : undefined;
  let staged: string | undefined;
  try {
    if ("socket" in endpoint) staged = stageSocket(state, endpoint.socket);
    await new Promise<void>((ready, reject) => {
      server.once("error", reject);
      server.listen(staged ? { path: staged } : endpoint, () => {
        server.removeListener("error", reject);
        ready();
      });
    });
  } catch (error) {
    try { if (staged) removeRememberedSocket(state); } finally { socketLock?.close(); }
    throw error;
  }
  const close = async () => {
    closed = true;
    const stopped = new Promise<void>(resolve => server.close(() => resolve()));
    for (const socket of sockets) socket.destroy();
    await stopped;
    try { if ("socket" in endpoint) removeRememberedSocket(state); }
    finally { await Promise.allSettled(requests); socketLock?.close(); }
  };
  try {
    if ("socket" in endpoint && staged) {
      chmodSync(staged, 0o600);
      rememberSocket(state, endpoint.socket, staged);
      if (present(endpoint.socket)) throw new ServiceError("Local API socket already exists.", 409);
      renameSync(staged, endpoint.socket);
      syncDirectory(dirname(endpoint.socket));
    }
    started = true;
  } catch (error) { await close(); throw error; }
  let closing: Promise<void> | undefined;
  return { close: () => closing ??= close() };
}
