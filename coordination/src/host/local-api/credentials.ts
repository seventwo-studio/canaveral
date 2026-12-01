import { createHash, randomBytes, randomUUID, timingSafeEqual } from "node:crypto";
import { closeSync, constants, fstatSync, fsyncSync, lstatSync, openSync, unlinkSync, writeFileSync } from "node:fs";
import { dirname, resolve } from "node:path";
import { object, ServiceError } from "../../errors.ts";
import { exact } from "../../protocol/session-protocol.ts";
import { uuid } from "../../protocol/transfers.ts";
import { noLinks, present, privateDirectory, readRecord, saveRecord, StateLock, syncDirectory } from "../../runtime-process.ts";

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
  constructor(readonly state: string, readonly path = credentialPath(state)) {}

  private rows(): Credential[] {
    noLinks(this.path);
    if (!present(this.path)) return [];
    privateDirectory(dirname(this.path));
    checkFile(this.path);
    const { credentials } = readRecord(this.path, storeLimit);
    if (!Array.isArray(credentials)) throw new ServiceError("Invalid local credential store.", 409);
    const ids = new Set<string>();
    return credentials.map(value => {
      const row = exact(value, ["id", "owner", "name", "scopes", "createdAt", "revokedAt", "hash"]);
      const id = uuid(row.id);
      if (ids.has(id) || typeof row.createdAt !== "string" || !Number.isFinite(Date.parse(row.createdAt)) ||
          (row.revokedAt !== null && (typeof row.revokedAt !== "string" || !Number.isFinite(Date.parse(row.revokedAt)))) ||
          typeof row.hash !== "string" || !/^[a-f0-9]{64}$/.test(row.hash) || row.hash.length !== 64) {
        throw new ServiceError("Invalid local credential store.", 409);
      }
      ids.add(id);
      return { id, ...identity(row.owner, row.name, row.scopes), createdAt: row.createdAt, revokedAt: row.revokedAt, hash: row.hash };
    });
  }

  private save(credentials: Credential[]): void {
    const value = { credentials };
    if (Buffer.byteLength(JSON.stringify(value)) > storeLimit) throw new ServiceError("Local credential store is full.", 409);
    saveRecord(this.path, value);
  }

  private update<T>(work: (rows: Credential[]) => T): T {
    privateDirectory(this.state);
    privateDirectory(dirname(this.path));
    const lockPath = resolve(this.state, "local-api", "credentials.lock.sqlite");
    if (lockPath === this.path) throw new ServiceError("The credential store cannot be its lock file.", 400);
    const lock = new StateLock(lockPath);
    try { return work(this.rows()); } finally { lock.close(); }
  }

  create(owner: unknown, name: unknown, values: unknown, destination: string): Omit<Credential, "hash"> {
    const principal = identity(owner, name, values);
    const output = resolve(destination);
    if (output === this.path) throw new ServiceError("The secret output cannot be the credential store.", 400);
    return this.update(rows => {
      noLinks(output);
      const fd = openSync(output, constants.O_WRONLY | constants.O_CREAT | constants.O_EXCL | constants.O_NOFOLLOW, 0o600);
      const info = fstatSync(fd);
      const secret = randomBytes(32).toString("base64url");
      const row: Credential = { id: randomUUID(), ...principal, createdAt: new Date().toISOString(), revokedAt: null, hash: hash(secret).toString("hex") };
      try {
        try {
          checkFile(output);
          writeFileSync(fd, secret + "\n");
          fsyncSync(fd);
        } finally { closeSync(fd); }
        syncDirectory(dirname(output));
        this.save([...rows, row]);
      } catch (error) {
        if (present(output)) {
          const current = lstatSync(output);
          if (current.dev === info.dev && current.ino === info.ino) unlinkSync(output);
        }
        throw error;
      }
      return metadata(row);
    });
  }

  list(): Omit<Credential, "hash">[] { return this.rows().map(metadata); }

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
    let rows: Credential[];
    try { rows = this.rows(); } catch { throw unauthenticated(); }
    const candidate = hash(match[1]!);
    let credential: Credential | undefined;
    for (const row of rows) {
      if (timingSafeEqual(candidate, Buffer.from(row.hash, "hex")) && !row.revokedAt) credential = row;
    }
    if (!credential) throw unauthenticated();
    const { id, owner, scopes: granted } = credential;
    if (scope && !granted.includes(scope)) throw new ServiceError("Host-local credential lacks the required scope.", 403);
    return { id, owner, scopes: granted };
  }
}

export function configuredCredentialPath(state: string, section: unknown): string {
  return credentialPath(state, section === undefined ? undefined : object(section).credentialStore);
}
