import { createHash, createHmac } from "node:crypto";
import type { ColdS3Credentials } from "../protocol/cold-storage.ts";

export const emptyPayloadHash = createHash("sha256").digest("hex");

function encode(value: string): string {
  return encodeURIComponent(value).replace(/[!'()*]/g, character => "%"+character.charCodeAt(0).toString(16).toUpperCase());
}

export function s3RequestTarget(path: string, query: Record<string, string> = {}): { path: string; query: string } {
  const pairs = Object.entries(query).map(([name, value]) => [encode(name), encode(value)] as const);
  pairs.sort(([nameA, valueA], [nameB, valueB]) =>
    nameA < nameB ? -1 : nameA > nameB ? 1 : valueA < valueB ? -1 : valueA > valueB ? 1 : 0);
  return {
    path: path.split("/").map(encode).join("/"),
    query: pairs.map(([name, value]) => `${name}=${value}`).join("&"),
  };
}

export function signS3Request(method: string, target: ReturnType<typeof s3RequestTarget>,
  headers: Record<string, string>, region: string, credentials: ColdS3Credentials): string {
  const names = Object.keys(headers).sort();
  const signedHeaders = names.join(";");
  const canonicalHeaders = names.map(name => `${name}:${headers[name]!.trim().replace(/\s+/g, " ")}\n`).join("");
  const request = [method, target.path, target.query, canonicalHeaders, signedHeaders, headers["x-amz-content-sha256"]].join("\n");
  const date = headers["x-amz-date"]!.slice(0, 8);
  const scope = `${date}/${region}/s3/aws4_request`;
  const signingKey = [date, region, "s3", "aws4_request"].reduce(
    (key, part) => createHmac("sha256", key).update(part).digest(), Buffer.from("AWS4" + credentials.secretAccessKey));
  const signature = createHmac("sha256", signingKey)
    .update(["AWS4-HMAC-SHA256", headers["x-amz-date"], scope, createHash("sha256").update(request).digest("hex")].join("\n"))
    .digest("hex");
  return `AWS4-HMAC-SHA256 Credential=${credentials.accessKeyId}/${scope},SignedHeaders=${signedHeaders},Signature=${signature}`;
}
