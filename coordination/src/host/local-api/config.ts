import { dirname, join, resolve } from "node:path";
import { lstatSync, unlinkSync } from "node:fs";
import { ServiceError } from "../../errors.ts";
import { exact } from "../../protocol/session-protocol.ts";
import { noLinks, present, privateDirectory, readRecord, saveRecord } from "../../runtime-process.ts";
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

export function socketInfo(path: string) {
  noLinks(path);
  const info = lstatSync(path, { bigint: true });
  if (!info.isSocket() || info.uid !== BigInt(process.getuid!()) || (info.mode & 0o7777n) & ~0o600n) {
    throw new ServiceError("The local API socket must be private and owned by the daemon.", 409);
  }
  return { path, device: String(info.dev), inode: String(info.ino) };
}

export function rememberSocket(state: string, path: string): void {
  saveRecord(socketRecord(state), socketInfo(path));
}

/** The host state lock is held, and the marker identifies only a socket created by this state. */
export function removeRememberedSocket(state: string): void {
  const marker = socketRecord(state);
  if (!present(marker)) return;
  const { path, device, inode } = readRecord(marker);
  if (typeof path !== "string" || !path.startsWith("/")) throw new ServiceError("Invalid local socket ownership record.", 409);
  noLinks(path);
  if (present(path)) {
    privateDirectory(dirname(path));
    const actual = socketInfo(path);
    if (actual.device !== device || actual.inode !== inode) throw new ServiceError("Local API socket ownership cannot be confirmed.", 409);
    unlinkSync(path);
  }
  unlinkSync(marker);
}
