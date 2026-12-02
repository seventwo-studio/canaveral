import { createHash } from "node:crypto";
import { basename, dirname, join, resolve } from "node:path";
import { lstatSync, unlinkSync } from "node:fs";
import { ServiceError } from "../../errors.ts";
import { exact } from "../../protocol/session-protocol.ts";
import { noLinks, present, readRecord, saveRecord, StateLock, syncDirectory } from "../../runtime-process.ts";
import { trustedPrivateDirectory } from "./private-path.ts";
import { configuredCredentialPath } from "./credentials.ts";

export interface LocalApiConfig {
  listen: { socket: string } | { host: "127.0.0.1" | "::1"; port: number };
  credentialStore: string;
}

export function localApiConfig(state: string, value: unknown, platform = process.platform): LocalApiConfig {
  const section = exact(value === undefined ? {} : value, [], ["listen", "credentialStore"]);
  const listen = exact(section.listen === undefined ? { socket: "local-api/api.sock" } : section.listen, [], ["socket", "host", "port"]);
  const credentialStore = configuredCredentialPath(state, section);
  if (Object.hasOwn(listen, "socket")) {
    if (platform === "win32") throw new ServiceError("Windows local API requires an explicit loopback TCP listener.", 400);
    if (Object.keys(listen).length !== 1 || typeof listen.socket !== "string" || !listen.socket || listen.socket.includes("\0")) {
      throw new ServiceError("Invalid local API socket.", 400);
    }
    const socket = resolve(state, listen.socket);
    if (socket === credentialStore) throw new ServiceError("Local API socket and credential store must be distinct.", 400);
    if (Buffer.byteLength(socket) > (platform === "darwin" ? 103 : 107)) throw new ServiceError("Local API socket path is too long: " + socket, 400);
    return { listen: { socket }, credentialStore };
  }
  const { host, port } = listen;
  if ((host !== "127.0.0.1" && host !== "::1") || typeof port !== "number" || !Number.isInteger(port) || port < 1 || port > 65535) {
    throw new ServiceError("Local API TCP requires an explicit loopback address and port.", 400);
  }
  return { listen: { host, port }, credentialStore };
}

const socketRecord = (state: string) => join(state, "local-api", "socket-owner.json");

export function lockSocket(path: string): StateLock {
  const parent = dirname(path);
  trustedPrivateDirectory(parent);
  const key = createHash("sha256").update(path).digest("hex").slice(0, 24);
  return new StateLock(join(parent, ".socket-" + key + ".sqlite"));
}

export function socketInfo(path: string) {
  noLinks(path);
  const info = lstatSync(path, { bigint: true });
  if (!info.isSocket() || info.uid !== BigInt(process.getuid!()) || (info.mode & 0o7777n) & ~0o600n) {
    throw new ServiceError("The local API socket must be private and owned by the daemon.", 409);
  }
  return { path, device: String(info.dev), inode: String(info.ino) };
}

export function stageSocket(state: string, path: string): string {
  const parent = dirname(path);
  trustedPrivateDirectory(parent);
  noLinks(path);
  if (present(path)) throw new ServiceError("Local API socket already exists.", 409);
  // Keep the staging name within the platform's socket path budget.
  const length = Math.min(20, Buffer.byteLength(basename(path)));
  const digest = createHash("sha256").update(state).update("\0").update(path).digest("hex");
  let name = digest.slice(0, length);
  if (name === basename(path)) name = (name[0] === "a" ? "b" : "a") + name.slice(1);
  const temporary = join(parent, name);
  if (present(temporary)) throw new ServiceError("Local API socket staging name is occupied.", 409);
  const marker = socketRecord(state);
  trustedPrivateDirectory(dirname(marker));
  saveRecord(marker, { path, temporary });
  return temporary;
}

export function rememberSocket(state: string, path: string, temporary: string): void {
  const { device, inode } = socketInfo(temporary);
  saveRecord(socketRecord(state), { path, temporary, device, inode });
}

/** The state lock is held. Remove only the published inode or a reserved private staging socket. */
export function removeRememberedSocket(state: string): void {
  const marker = socketRecord(state);
  if (!present(marker)) return;
  const { path, temporary, device, inode } = readRecord(marker);
  if (typeof path !== "string" || !path.startsWith("/") || (temporary !== undefined &&
      (typeof temporary !== "string" || dirname(temporary) !== dirname(path) || path === temporary))) {
    throw new ServiceError("Invalid local socket ownership record.", 409);
  }
  for (const candidate of [path, temporary]) {
    if (typeof candidate !== "string" || !present(candidate)) continue;
    trustedPrivateDirectory(dirname(candidate));
    noLinks(candidate);
    const info = lstatSync(candidate, { bigint: true });
    const identified = String(info.dev) === device && String(info.ino) === inode;
    const unpublished = candidate === temporary && device === undefined && inode === undefined;
    if (!info.isSocket() || info.uid !== BigInt(process.getuid!()) || (!identified && !unpublished) ||
        (identified && ((info.mode & 0o7777n) & ~0o600n) !== 0n)) {
      throw new ServiceError("Local API socket ownership cannot be confirmed.", 409);
    }
    unlinkSync(candidate);
    syncDirectory(dirname(candidate));
  }
  unlinkSync(marker);
  syncDirectory(dirname(marker));
}
