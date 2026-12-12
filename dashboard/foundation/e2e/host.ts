// Loopback-only test origin for the independently built dashboard and API.
import { createHash } from "node:crypto";
import { once } from "node:events";
import { readFile } from "node:fs/promises";
import { createServer, request } from "node:http";
import { connect } from "node:net";
import { join } from "node:path";
import { gzipSync } from "node:zlib";

const types: Record<string, string> = {
  html: "text/html", css: "text/css", js: "text/javascript", woff2: "font/woff2",
  svg: "image/svg+xml", png: "image/png", ico: "image/x-icon",
};

export async function hostDashboard(dist: string) {
  let upstream: URL | undefined;
  const server = createServer(async (req, res) => {
    const path = req.url?.split("?")[0] ?? "/";
    if (path.startsWith("/api/")) {
      if (!upstream) return res.writeHead(503).end();
      const proxy = request(upstream, { method: req.method, path: req.url, headers: req.headers }, response => {
        res.writeHead(response.statusCode ?? 502, response.headers);
        response.pipe(res);
      });
      proxy.on("error", () => res.destroy());
      req.pipe(proxy);
      return;
    }
    const asset = /^\/assets\/[\w.-]+\.[a-z0-9]+$/.test(path);
    const file = asset || /^\/[\w-]+\.(js|svg|ico|png)$/.test(path) ? path.slice(1) : "index.html";
    try {
      const bytes = await readFile(join(dist, file));
      const tag = '"sha256-' + createHash("sha256").update(bytes).digest("hex") + '"';
      res.setHeader("Content-Type", types[file.split(".").pop()!] ?? "application/octet-stream");
      res.setHeader("Cache-Control", asset ? "public, max-age=31536000, immutable" : "no-cache");
      res.setHeader("X-Content-Type-Options", "nosniff");
      res.setHeader("Referrer-Policy", "no-referrer");
      res.setHeader("Cross-Origin-Opener-Policy", "same-origin");
      res.setHeader("Content-Security-Policy", [
        "default-src 'none'", "script-src 'self'", "style-src 'self'", "style-src-elem 'self' 'unsafe-inline'",
        "style-src-attr 'none'", "font-src 'self'", "img-src 'self'", "base-uri 'none'", "form-action 'self'",
        "frame-ancestors 'none'", "connect-src 'self' " + origin.replace(/^http:/, "ws:"),
      ].join("; "));
      res.setHeader("ETag", tag);
      res.setHeader("Vary", "Accept-Encoding");
      if (req.headers["if-none-match"] === tag) return res.writeHead(304).end();
      if (req.headers["accept-encoding"]?.includes("gzip")) {
        res.setHeader("Content-Encoding", "gzip");
        return res.end(gzipSync(bytes));
      }
      res.end(bytes);
    } catch { res.writeHead(404).end(); }
  });
  server.on("upgrade", (req, socket, head) => {
    if (!upstream || !req.url?.startsWith("/api/")) return socket.destroy();
    const peer = connect(Number(upstream.port), "127.0.0.1");
    peer.on("error", () => socket.destroy());
    socket.on("error", () => peer.destroy());
    socket.on("close", () => peer.destroy());
    peer.on("close", () => socket.destroy());
    peer.write(req.method + " " + req.url + " HTTP/1.1\r\n");
    for (let i = 0; i < req.rawHeaders.length; i += 2) {
      peer.write(req.rawHeaders[i] + ": " + req.rawHeaders[i + 1] + "\r\n");
    }
    peer.write("\r\n");
    peer.write(head);
    socket.pipe(peer).pipe(socket);
  });
  server.listen(0, "127.0.0.1");
  await once(server, "listening");
  const address = server.address();
  if (!address || typeof address === "string") throw new Error("Missing browser test address");
  const origin = "http://127.0.0.1:" + address.port;
  return { origin, route(api: string) { upstream = new URL(api); },
    close() { server.close(); server.closeAllConnections(); } };
}
