import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import { withDaemon } from "../e2e/daemon.ts";

const dist = new URL("../dist/", import.meta.url);

await withDaemon(async ({ origin }) => {
  const index = await fetch(origin, { signal: AbortSignal.timeout(15_000) });
  assert.equal(index.status, 200);
  assert.match(index.headers.get("content-type") ?? "", /^text\/html\b/);
  assert.equal(index.headers.get("cache-control"), "no-cache");
  assert.equal(index.headers.get("x-content-type-options"), "nosniff");
  assert.equal(index.headers.get("referrer-policy"), "no-referrer");
  assert.equal(index.headers.get("cross-origin-opener-policy"), "same-origin");
  const policy = (index.headers.get("content-security-policy") ?? "").split("; ");
  for (const directive of [
    "default-src 'none'", "script-src 'self'", "style-src 'self'", "style-src-elem 'self' 'unsafe-inline'",
    "style-src-attr 'none'", "font-src 'self'", "img-src 'self'", "base-uri 'none'", "form-action 'self'",
    "frame-ancestors 'none'", `connect-src 'self' ${origin.replace(/^http:/, "ws:")}`,
  ]) {
    assert.ok(policy.includes(directive), `Missing CSP directive: ${directive}`);
  }
  const html = await index.text();
  assert.ok(html === await readFile(new URL("index.html", dist), "utf8"), "The index matches the production build");
  const script = html.match(/\bsrc="(\/assets\/[\w-]+-[\w-]{8,}\.js)"/)?.[1];
  assert.ok(script, "The production index refers to a hashed script");

  const acceptGzip = { "Accept-Encoding": "gzip" };
  const assetUrl = new URL(script, origin);
  const asset = await fetch(assetUrl, { headers: acceptGzip, signal: AbortSignal.timeout(15_000) });
  assert.equal(asset.status, 200);
  assert.match(asset.headers.get("content-type") ?? "", /^text\/javascript\b/);
  assert.equal(asset.headers.get("cache-control"), "public, max-age=31536000, immutable");
  assert.equal(asset.headers.get("content-encoding"), "gzip");
  assert.equal(asset.headers.get("vary"), "Accept-Encoding");
  assert.equal(asset.headers.get("x-content-type-options"), "nosniff");
  assert.equal(asset.headers.get("last-modified"), null, "Embedded assets have no filesystem modification time");
  const etag = asset.headers.get("etag") ?? "";
  assert.match(etag, /^"sha256-[a-f0-9]{64}"$/);
  assert.ok(Buffer.from(await asset.arrayBuffer()).equals(await readFile(new URL(script.slice(1), dist))),
    "The compressed script decodes to the production bundle");
  const cached = await fetch(assetUrl, {
    headers: { ...acceptGzip, "If-None-Match": etag },
    signal: AbortSignal.timeout(15_000),
  });
  assert.equal(cached.status, 304);
  assert.equal(cached.headers.get("etag"), etag);
  console.log("The embedded production index and hashed script passed their content and header checks.");
}, "embedded");
