/** JSON requests to a same-origin HTTP proxy using the browser's session cookies. */
export class BrowserClient {
  readonly #basePath: string;
  readonly #timeoutMs: number;

  constructor(options: { basePath: string; timeoutMs?: number }) {
    if (!/^\/[A-Za-z0-9_-]+(?:\/[A-Za-z0-9_-]+)*$/.test(options.basePath)) {
      throw new TypeError("Use a same-origin proxy path.");
    }
    const timeoutMs = options.timeoutMs ?? 25000;
    if (!Number.isSafeInteger(timeoutMs) || timeoutMs < 1 || timeoutMs > 300000) {
      throw new TypeError("timeoutMs must be 1 to 300000.");
    }
    this.#basePath = options.basePath;
    this.#timeoutMs = timeoutMs;
  }

  async request(path: string, value?: unknown, method?: "GET" | "POST" | "DELETE") {
    const controller = new AbortController();
    const timeout = setTimeout(() => controller.abort(), this.#timeoutMs);
    try {
      const body = value === undefined ? undefined : JSON.stringify(value);
      const response = await fetch(`${this.#basePath}/${path}`, {
        method: method ?? (value === undefined ? "GET" : "POST"),
        headers: value === undefined ? {} : { "Content-Type": "application/json" },
        ...(body === undefined ? {} : { body }),
        credentials: "same-origin",
        cache: "no-store",
        redirect: "error",
        signal: controller.signal,
      });
      const json: unknown = await response.json();
      return { json, ok: response.ok, status: response.status };
    } finally {
      clearTimeout(timeout);
    }
  }
}
