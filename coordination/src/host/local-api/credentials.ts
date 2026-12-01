import { createHash, randomBytes, randomUUID, timingSafeEqual } from "node:crypto";
import { closeSync, constants, fstatSync, fsyncSync, lstatSync, openSync, readFileSync, unlinkSync, writeFileSync } from "node:fs";
import { dirname, resolve } from "node:path";
import { object, ServiceError } from "../../errors.ts";
import { exact } from "../../protocol/session-protocol.ts";
import { uuid } from "../../protocol/transfers.ts";
import { localHostIdentity } from "./startup.ts";
import { trustedPrivateDirectory } from "./private-path.ts";
import { noLinks, present, saveRecord, StateLock, syncDirectory } from "../../runtime-process.ts";

export const scopes = ["host:read", "host:access", "host:write"] as const;
export type Scope = typeof scopes[number];
export interface LocalPrincipal {
  id: string;
  owner: string;
  scopes: Scope[];
}
interface Credential extends LocalPrincipal {
  name: string;
  createdAt: string;
  revokedAt: string | null;
  hash: string;
}

const storeLimit = 1024 * 1024;
const hash = (secret: string) => createHash("sha256").update("canaveral-host-local:").update(secret).digest();
export const unauthenticated = () => new ServiceError("A current host-local credential is required.", 401);

function identity(owner: unknown, name: unknown, values: unknown): Pick<Credential, "owner" | "name" | "scopes"> {
  if (typeof owner !== "string" || !/^[a-z0-9][a-z0-9-]{0,62}$/.test(owner) || /\s/.test(owner) ||
      typeof name !== "string" || !name.trim() || name.length > 128 ||
      !Array.isArray(values) || !values.length || values.length !== new Set(values).size ||
      values.some(s => !scopes.includes(s))) throw new ServiceError("Invalid local credential owner, name or scopes.", 400);
  return { owner, name, scopes: values as Scope[] };
}

export function credentialPath(state: string, value: unknown = "local-api/credentials.json"): string {
  if (typeof value !== "string" || !value || value.includes("\0")) throw new ServiceError("Invalid local credential store path.", 400);
  return resolve(state, value);
}

function checkFile(path: string): void {
  const info = lstatSync(path);
  if (!info.isFile() || info.nlink !== 1 || (process.getuid && (info.uid !== process.getuid() || (info.mode & 0o7777) !== 0o600))) {
    throw new ServiceError("Host-local credential files must be owned private regular files.", 409);
  }
}

function metadata({ hash: _hash, ...value }: Credential): Omit<Credential, "hash"> { return value; }

export class LocalCredentials {
  private cached?: { identity: string; rows: Credential[]; digests: Map<string, { row: Credential; digest: Buffer }> };
  constructor(readonly state: string, readonly path = credentialPath(state)) {}

  private rows(migrate = false): Credential[] {
    noLinks(this.path);
    if (!present(this.path)) { delete this.cached; return []; }
    const parent = lstatSync(dirname(this.path));
    if (!parent.isDirectory() || (process.getuid && (parent.uid !== process.getuid() || (parent.mode & 0o077)))) {
      throw new ServiceError("The host-local credential store needs a private owned directory.", 409);
    }
    const fd = openSync(this.path, constants.O_RDONLY | constants.O_NOFOLLOW | constants.O_NONBLOCK);
    try {
      const info = fstatSync(fd, { bigint: true });
      if (!info.isFile() || info.nlink !== 1n || info.size > BigInt(storeLimit) ||
          (process.getuid && (info.uid !== BigInt(process.getuid()) || (info.mode & 0o7777n) !== 0o600n))) {
        throw new ServiceError("The host-local credential store must be a private owned regular file.", 409);
      }
      // Reopen the store at every authorization. Atomic replacement changes its
      // inode and in-place changes invalidate the cache via nanosecond ctime.
      const identity = `${info.dev}:${info.ino}:${info.ctimeNs}:${info.mtimeNs}:${info.size}`;
      if (this.cached?.identity === identity) return this.cached.rows;
      const data = readFileSync(fd);
      if (data.length > storeLimit) throw new ServiceError("Host-local credential store exceeds its size limit.", 409);
      const value = exact(JSON.parse(data.toString("utf8")), ["credentials"], ["hostId"]);
      const hostId = localHostIdentity(this.state);
      const legacyDefault = value.hostId === undefined && this.path === credentialPath(this.state);
      if (value.hostId !== hostId && !legacyDefault) throw new ServiceError("The credential store belongs to another host or is unbound.", 409);
      const rows = this.decode(value.credentials);
      if (legacyDefault) {
        if (!migrate) throw new ServiceError("Initialize the host-local credential store before reading it.", 409);
        this.save(rows);
      }
      this.cached = { identity, rows, digests: new Map(rows.map(row => [row.hash, { row, digest: Buffer.from(row.hash, "hex") }])) };
      return rows;
    } finally { closeSync(fd); }
  }

  private decode(credentials: unknown): Credential[] {
    if (!Array.isArray(credentials)) throw new ServiceError("Invalid local credential store.", 409);
    const ids = new Set<string>(), hashes = new Set<string>();
    return credentials.map(value => {
      const row = exact(value, ["id", "owner", "name", "scopes", "createdAt", "revokedAt", "hash"]);
      const id = uuid(row.id);
      if (ids.has(id) || typeof row.createdAt !== "string" || !Number.isFinite(Date.parse(row.createdAt)) ||
          (row.revokedAt !== null && (typeof row.revokedAt !== "string" || !Number.isFinite(Date.parse(row.revokedAt)))) ||
          typeof row.hash !== "string" || !/^[a-f0-9]{64}$/.test(row.hash) || row.hash.length !== 64) {
        throw new ServiceError("Invalid local credential store.", 409);
      }
      if (hashes.has(row.hash)) throw new ServiceError("Duplicate local credential digest.", 409);
      hashes.add(row.hash);
      ids.add(id);
      return { id, ...identity(row.owner, row.name, row.scopes), createdAt: row.createdAt, revokedAt: row.revokedAt, hash: row.hash };
    });
  }

  private save(credentials: Credential[]): void {
    const value = { hostId: localHostIdentity(this.state), credentials };
    if (Buffer.byteLength(JSON.stringify(value)) > storeLimit) throw new ServiceError("Local credential store is full.", 409);
    saveRecord(this.path, value);
  }

  private update<T>(work: (rows: Credential[]) => T): T {
    trustedPrivateDirectory(this.state);
    trustedPrivateDirectory(dirname(this.path));
    const lockPath = resolve(dirname(this.path), "credentials.lock.sqlite");
    if (lockPath === this.path) throw new ServiceError("The credential store cannot be its lock file.", 400);
    const lock = new StateLock(lockPath);
    try { return work(structuredClone(this.rows(true))); } finally { lock.close(); }
  }

  create(owner: unknown, name: unknown, values: unknown, destination: string): Omit<Credential, "hash"> {
    const principal = identity(owner, name, values);
    const output = resolve(destination);
    if (output === this.path) throw new ServiceError("The secret output cannot be the credential store.", 400);
    return this.update(rows => {
      noLinks(output);
      const secret = randomBytes(32).toString("base64url");
      const row: Credential = { id: randomUUID(), ...principal, createdAt: new Date().toISOString(), revokedAt: null, hash: hash(secret).toString("hex") };
      const fd = openSync(output, constants.O_WRONLY | constants.O_CREAT | constants.O_EXCL | constants.O_NOFOLLOW, 0o600);
      const info = fstatSync(fd);
      let replacing = false;
      try {
        try {
          checkFile(output);
          writeFileSync(fd, secret + "\n");
          fsyncSync(fd);
        } finally { closeSync(fd); }
        syncDirectory(dirname(output));
        replacing = true;
        this.save([...rows, row]);
      } catch (error) {
        let absent = !replacing;
        if (replacing) {
          // A directory sync can fail after the rename has committed. Keep
          // the one-time output if the store's outcome cannot be proven.
          try { absent = !this.rows().some(candidate => candidate.id === row.id); } catch { /* Preserve the output. */ }
        }
        if (absent && present(output)) {
          const current = lstatSync(output);
          if (current.dev === info.dev && current.ino === info.ino) unlinkSync(output);
        }
        throw error;
      }
      return metadata(row);
    });
  }

  initialize(): void {
    if (present(this.path)) this.update(() => {});
  }

  list(): Omit<Credential, "hash">[] { this.initialize(); return this.rows().map(metadata); }

  revoke(value: string): Omit<Credential, "hash"> {
    const id = uuid(value);
    return this.update(rows => {
      const row = rows.find(candidate => candidate.id === id);
      if (!row) throw new ServiceError("Unknown host-local credential.", 404);
      if (!row.revokedAt) { row.revokedAt = new Date().toISOString(); this.save(rows); }
      return metadata(row);
    });
  }

  authenticate(header: string | undefined, scope?: Scope): LocalPrincipal {
    const match = /^Bearer ([A-Za-z0-9_-]{43,128})$/.exec(header ?? "");
    if (!match || match[0] !== header) throw unauthenticated();
    try { this.rows(); } catch { throw unauthenticated(); }
    const candidate = hash(match[1]!);
    const found = this.cached?.digests.get(candidate.toString("hex"));
    if (!found || !timingSafeEqual(candidate, found.digest) || found.row.revokedAt) throw unauthenticated();
    const credential = found.row;
    const { id, owner, scopes: granted } = credential;
    if (scope && !granted.includes(scope)) throw new ServiceError("Host-local credential lacks the required scope.", 403);
    return { id, owner, scopes: [...granted] };
  }
}

export function configuredCredentialPath(state: string, section: unknown): string {
  return credentialPath(state, section === undefined ? undefined : object(section).credentialStore);
}
