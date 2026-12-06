import type { components } from "./schema.js";

const prefixes = { setup: "cnv_setup_", projectKey: "cnv_key_", join: "cnv_join_" } as const;

function base64Url(bytes: Uint8Array): string {
  let binary = "";
  for (let offset = 0; offset < bytes.length; offset += 8192) {
    binary += String.fromCharCode(...bytes.subarray(offset, offset + 8192));
  }
  return btoa(binary).replace(/\+/g, "-").replace(/\//g, "_").replace(/=+$/, "");
}

export function generateCredential(kind: keyof typeof prefixes): string {
  let bytes: Uint8Array;
  do {
    bytes = crypto.getRandomValues(new Uint8Array(32));
  } while (new Set(bytes).size < 16);
  return prefixes[kind] + base64Url(bytes);
}

export interface JoinMaterial {
  installationId: string;
  /** Advertised enrolment socket addresses in the server's canonical spelling. */
  endpoints: readonly string[];
  authorities: readonly components["schemas"]["PublicControlCa"][];
}

/** Encode trusted enrolment material in the CLI's cnv1 offer format. */
export function composeJoinString({ installationId, endpoints, authorities }: JoinMaterial, token: string): string {
  if (!/^[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}$/i.test(installationId)
      || endpoints.length === 0 || endpoints.length > 16 || authorities.length === 0
      || !/^cnv_join_[A-Za-z0-9_-]{42}[AEIMQUYcgkosw048]$/.test(token)) {
    throw new TypeError("Invalid node enrolment material.");
  }
  const bytes = new TextEncoder().encode(JSON.stringify({
    installationId: installationId.toLowerCase(), endpoints,
    authorities: authorities.map(({ fingerprint, certificate }) => ({ fingerprint, certificate })), token,
  }));
  if (bytes.length > 128 * 1024) throw new RangeError("Node enrolment material is too large.");
  return "cnv1." + base64Url(bytes);
}

export async function setupAccountId(token: string): Promise<string> {
  const utf8 = new TextEncoder();
  const verifier = await crypto.subtle.digest("SHA-256", utf8.encode(token));
  const prefix = utf8.encode("canaveral/account/v1\0");
  const input = new Uint8Array(prefix.length + verifier.byteLength);
  input.set(prefix);
  input.set(new Uint8Array(verifier), prefix.length);
  const bytes = new Uint8Array(await crypto.subtle.digest("SHA-256", input));
  bytes[6] = (bytes[6]! & 0x0f) | 0x80;
  bytes[8] = (bytes[8]! & 0x3f) | 0x80;
  const hex = Array.from(bytes.subarray(0, 16), n => n.toString(16).padStart(2, "0")).join("");
  return [hex.slice(0, 8), hex.slice(8, 12), hex.slice(12, 16), hex.slice(16, 20), hex.slice(20)].join("-");
}
