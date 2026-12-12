const prefixes = { setup: "cnv_setup_", projectKey: "cnv_key_", join: "cnv_join_" } as const;

export function generateCredential(kind: keyof typeof prefixes): string {
  let bytes: Uint8Array;
  do {
    bytes = crypto.getRandomValues(new Uint8Array(32));
  } while (new Set(bytes).size < 16);
  const encoded = btoa(String.fromCharCode(...bytes)).replace(/\+/g, "-").replace(/\//g, "_").replace(/=+$/, "");
  return prefixes[kind] + encoded;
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
