/** Compatibility transport for the operator and account commands. */
import http from "node:http";
import https from "node:https";
import { createSecureContext } from "node:tls";
import { serverSentEvents } from "../sse.ts";
import type { ServerSentEvent } from "../sse.ts";

export class CliError extends Error {
  readonly retryable = false;
  constructor(message: string, readonly status = 400, readonly requestId?: string, readonly outcome?: "unknown") { super(message); }
}
export function uuid(value: string): string {
  const compact = value.replace(/^urn:uuid:/i, "").replace(/^\{|\}$/g, "").replaceAll("-", "");
  if (!/^[a-f\d]{32}$/i.test(compact)) throw new CliError("Supply a valid UUID.");
  return `${compact.slice(0,8)}-${compact.slice(8,12)}-${compact.slice(12,16)}-${compact.slice(16,20)}-${compact.slice(20)}`.toLowerCase();
}
export function origin(value: string, allowHttp = false): string {
  let url: URL;
  try { url = new URL(value); } catch { throw new CliError("Use a controller origin URL."); }
  if (url.username || url.password || url.search || url.hash || !["", "/"].includes(url.pathname) || /[?#]/.test(value)) {
    throw new CliError("Use an origin URL without credentials, query or path.");
  }
  if (url.protocol !== "https:" && !(url.protocol === "http:" && (allowHttp || ["localhost", "127.0.0.1", "[::1]"].includes(url.hostname)))) {
    throw new CliError("Remote controllers require HTTPS; explicitly allow HTTP only on a trusted private network.");
  }
  return url.origin;
}
export interface RequestClient {
  request(method: "GET" | "POST", path: string, body?: Record<string, unknown>): Promise<Record<string, unknown>>;
  request(method: "GET", path: string, body: undefined, nullable: true): Promise<Record<string, unknown> | null>;
}

/** Bounded HTTP transport, no redirects and no retries. Error text cannot echo passwords or credentials. */
export class CliClient implements RequestClient {
  readonly url: string;
  readonly #ca: Buffer | undefined;
  constructor(url: string, readonly token: string, allowHttp = false, ca?: Buffer) {
    this.url = origin(url, allowHttp); this.#ca = ca;
    if (ca && !this.url.startsWith("https:")) throw new CliError("A CA file requires an HTTPS origin.");
    if (ca) { try { createSecureContext({ ca }); } catch { throw new CliError("Could not load the controller CA file."); } }
  }
  request(method: "GET" | "POST", path: string, body?: Record<string, unknown>): Promise<Record<string, unknown>>;
  request(method: "GET", path: string, body: undefined, nullable: true): Promise<Record<string, unknown> | null>;
  async request(method: "GET" | "POST", path: string, body?: Record<string, unknown>, nullable = false): Promise<Record<string, unknown> | null> {
    if (!path.startsWith("/v1/") || path.includes("#")) throw new CliError("Invalid controller route.");
    const payload = body === undefined ? undefined : Buffer.from(JSON.stringify(body));
    if (payload && payload.length > 1_048_576) throw new CliError("Request body exceeds 1 MiB.");
    const mutating = method === "POST";
    let id: string | undefined;
    try { const key = body?.id ?? body?.requestId; if (typeof key === "string") id = uuid(key); } catch { /* No invented identity for invalid requests. */ }
    const uncertain = (message: string, status = 503) => new CliError(message, status, id, mutating ? "unknown" : undefined);
    return new Promise((resolve, reject) => {
      let settled = false;
      const target = new URL(this.url + path);
      const request = (target.protocol === "https:" ? https : http).request(target, {
        method, agent: false, ...(this.#ca ? { ca: this.#ca } : {}), minVersion: "TLSv1.2", rejectUnauthorized: true,
        headers: { Accept: "application/json", "Content-Type": "application/json", Connection: "close",
          ...(this.token ? { Authorization: "Bearer " + this.token } : {}),
          ...(payload ? { "Content-Length": payload.length } : {}) },
      });
      const fail = (error: Error) => { if (!settled) { settled = true; clearTimeout(timer); request.destroy(); reject(error); } };
      const timer = setTimeout(() => fail(uncertain("Controller response was not confirmed. Inspect the original request before another mutation.")), 20_000);
      request.on("error", () => fail(uncertain("Controller response was not confirmed. Inspect the original request before another mutation.")));
      request.on("response", response => {
        const status = response.statusCode ?? 0;
        if (status >= 300 && status < 400) { response.resume(); fail(uncertain("Controller redirects are not followed.", status)); return; }
        const chunks: Buffer[] = []; let size = 0;
        response.on("data", (chunk: Buffer) => {
          size += chunk.length;
          if (size > 8 * 1_048_576) fail(uncertain("Controller response exceeds 8 MiB. Inspect state before retrying.", 502));
          else chunks.push(chunk);
        });
        response.on("error", () => fail(uncertain("Controller response was interrupted. Inspect state before retrying.")));
        response.on("close", () => { if (!response.complete) fail(uncertain("Controller response was incomplete. Inspect state before retrying.")); });
        response.on("end", () => {
          if (settled) return;
          let result: Record<string, unknown> | null;
          try {
            const value: unknown = JSON.parse(new TextDecoder("utf-8", { fatal: true }).decode(Buffer.concat(chunks)));
            result = nullable && value === null && status >= 200 && status < 300 ? null : record(value);
          }
          catch { fail(uncertain("Controller returned invalid JSON. Inspect state before another mutation.", 502)); return; }
          if (status < 200 || status >= 300) {
            // Provider diagnostics may contain user input. Only status, the stable code and safe correlation data leave this client.
            const definite = status >= 400 && status < 500 && status !== 408;
            fail(new CliError(`Controller request failed (HTTP ${status}${stableCode(result)}). Inspect state before retrying.`, status, id, mutating && !definite ? "unknown" : undefined)); return;
          }
          settled = true; clearTimeout(timer); resolve(result);
        });
      });
      request.end(payload);
    });
  }
  /** Opens a read-only server-sent event stream. The 20 s deadline covers the reply headers only; the
   * stream then lasts until the controller ends it, the signal aborts or the connection drops. No retry here. */
  async stream(path: string, signal: AbortSignal): Promise<AsyncIterable<ServerSentEvent>> {
    if (!path.startsWith("/v1/") || path.includes("#")) throw new CliError("Invalid controller route.");
    const target = new URL(this.url + path);
    const response = await new Promise<http.IncomingMessage>((resolve, reject) => {
      let settled = false;
      const request = (target.protocol === "https:" ? https : http).request(target, {
        method: "GET", agent: false, ...(this.#ca ? { ca: this.#ca } : {}), minVersion: "TLSv1.2", rejectUnauthorized: true,
        headers: { Accept: "text/event-stream", Connection: "close", ...(this.token ? { Authorization: "Bearer " + this.token } : {}) },
      });
      const fail = (error: Error) => { if (!settled) { settled = true; clearTimeout(timer); signal.removeEventListener("abort", abort); request.destroy(); reject(error); } };
      const abort = () => fail(new CliError("The event stream was closed.", 499));
      const timer = setTimeout(() => fail(new CliError("Controller response was not confirmed.", 503)), 20_000);
      if (signal.aborted) { abort(); return; }
      signal.addEventListener("abort", abort, { once: true });
      request.on("error", () => fail(new CliError("Controller response was not confirmed.", 503)));
      request.on("response", reply => {
        const status = reply.statusCode ?? 0;
        if (status !== 200 || !/^text\/event-stream\s*(;|$)/i.test(String(reply.headers["content-type"] ?? ""))) { reply.resume(); fail(status === 200 ? new CliError("Controller did not return an event stream.", 502) : refused(status)); return; }
        settled = true; clearTimeout(timer); signal.removeEventListener("abort", abort);
        const close = () => reply.destroy();
        signal.addEventListener("abort", close, { once: true });
        reply.once("close", () => signal.removeEventListener("abort", close));
        resolve(reply);
      });
      request.end();
    });
    return serverSentEvents(response);
  }
}
/** Shared failure text: provider diagnostics never leave this client. */
function refused(status: number): CliError { return new CliError(`Controller request failed (HTTP ${status}). Inspect state before retrying.`, status); }
/** A catalogued code is a bounded identifier chosen by the controller, never caller or provider text; see docs/error-codes.md. */
function stableCode(reply: Record<string, unknown> | null): string {
  return typeof reply?.code === "string" && /^[a-z][a-z0-9_]{0,63}$/.test(reply.code) ? ", " + reply.code : "";
}
export function record(value: unknown): Record<string, unknown> {
  if (!value || typeof value !== "object" || Array.isArray(value)) throw new CliError("Unexpected controller response. Inspect state before retrying.", 502);
  return value as Record<string, unknown>;
}
