import { posix } from "node:path";
import { object, ServiceError } from "../errors.ts";

export const COLD_STORAGE_VERSION = 1;
export const COLD_CHUNK_BYTES = 16 * 1024 ** 2;
export const COLD_ENCODED_CHUNK_BYTES = 17 * 1024 ** 2;
export const COLD_MANIFEST_BYTES = 32 * 1024 ** 2;
export const COLD_LOGICAL_BYTES = 16 * 1024 ** 4;
export const COLD_MAX_OBJECTS = 131_072;
export const COLD_MAX_FILES = 4_096;
export const COLD_MAX_ARCHIVE_BYTES = COLD_MAX_OBJECTS * COLD_ENCODED_CHUNK_BYTES + COLD_MANIFEST_BYTES;
export const COLD_HEARTBEAT_BATCH = 64;

export const coldStorageErrors = {
  unavailable: { code: "cold_storage_unavailable", status: 503, retryable: true },
  full: { code: "cold_storage_full", status: 409, retryable: false },
  capacity: { code: "cold_restore_capacity", status: 409, retryable: true },
  integrity: { code: "cold_archive_integrity", status: 409, retryable: false },
  version: { code: "cold_archive_version_unsupported", status: 409, retryable: false },
  uncertain: { code: "cold_operation_uncertain", status: 409, retryable: false, outcome: "unknown" },
} as const;
export type ColdStorageErrorCode = typeof coldStorageErrors[keyof typeof coldStorageErrors]["code"];
export type ColdWorkErrorCode = ColdStorageErrorCode | "capability_unsupported";
type ColdRetryCode = typeof coldStorageErrors.unavailable.code | typeof coldStorageErrors.capacity.code;
type ColdBlockedCode = Exclude<ColdWorkErrorCode, ColdRetryCode>;

export type ColdStoreConfig =
  | { kind: "directory"; storeId: string; root: string }
  | { kind: "s3"; storeId: string; endpoint: string; region: string; bucket: string; prefix: string;
      pathStyle: boolean; credentialsFile: string; caFile?: string };

export interface ColdS3Credentials {
  accessKeyId: string;
  secretAccessKey: string;
  sessionToken?: string;
}

export type ColdByteStream = AsyncIterable<Uint8Array>;
export interface ColdObjectHead { bytes: number }
export interface ColdObjectPut extends ColdObjectHead { sha256: string; body: ColdByteStream }
export interface ColdObjectRange { offset: number; length: number }
export interface ColdObjectRead extends ColdObjectHead { body: ColdByteStream }
export interface ColdObjectPage { keys: string[]; cursor: string | null }

/** Keys are scoped to one configured store. See docs/cold-storage.md for durability and absence semantics. */
export interface ColdStore {
  readonly storeId: string;
  put(key: string, value: ColdObjectPut, signal?: AbortSignal): Promise<void>;
  get(key: string, range?: ColdObjectRange, signal?: AbortSignal): Promise<ColdObjectRead | null>;
  head(key: string, signal?: AbortSignal): Promise<ColdObjectHead | null>;
  delete(key: string, signal?: AbortSignal): Promise<void>;
  list(prefix: string, cursor?: string, signal?: AbortSignal): Promise<ColdObjectPage>;
  preflight(signal?: AbortSignal): Promise<void>;
}

export interface ColdTemplatePin { id: string; revision: string; arch: "arm64" | "amd64" }
export interface ColdMachineIdentity {
  machineId: string;
  hostId: string;
  ownerId: string | null;
  name: string;
  template: ColdTemplatePin;
  diskGiB: number;
  assignmentSha256: string;
}

/** One independently compressed gzip member for the logical extent. Gaps are zero-filled. */
export interface ColdArchiveObject {
  objectId: string;
  offset: number;
  logicalBytes: number;
  storedBytes: number;
  sha256: string;
}

export interface ColdArchiveFile {
  path: string;
  mode: number;
  logicalBytes: number;
  sha256: string;
  objects: ColdArchiveObject[];
}

export interface ColdArchiveManifest {
  formatVersion: 1;
  machine: ColdMachineIdentity;
  archiveId: string;
  storeId: string;
  createdAt: string;
  producerVersion: string;
  encryption: "none";
  files: ColdArchiveFile[];
}

export interface ColdArchivePin {
  formatVersion: 1;
  manifestSha256: string;
  manifestBytes: number;
  logicalBytes: number;
  archiveBytes: number;
}

export interface ColdParkedRecord {
  machine: ColdMachineIdentity;
  archiveId: string;
  storeId: string;
  archive: ColdArchivePin;
  parkedAt: string;
  localRemoval: "pending" | "complete";
}

export type ColdMachineStorage =
  | { state: "parking"; parked: null }
  | { state: "parked" | "restoring" | "stopped" | "deleting"; parked: ColdParkedRecord };

export interface ColdDiscovery {
  protocolVersion: 1;
}

export interface ColdCapability extends ColdDiscovery {
  storeId: string;
  /** False also invalidates a previously successful preflight. */
  ready: boolean;
}

export interface ColdWorkBinding {
  machineId: string;
  hostId: string;
  requestId: string;
  generation: number;
  archiveId: string;
  storeId: string;
  assignmentSha256: string;
}

export type ColdWorkPhase = "park-upload" | "park-remove" | "restore-publish" | "restore-delete" | "parked-delete";

export type ColdWorkTask = {
  [P in ColdWorkPhase]: ColdWorkBinding & { phase: P } &
    (P extends "park-upload" ? { machine: ColdMachineIdentity } : { archive: ColdArchivePin })
}[ColdWorkPhase];

type ColdWorkProof = {
  "park-upload": { archive: ColdArchivePin; readBackVerified: true };
  "park-remove": { manifestSha256: string; storageRemoved: true };
  "restore-publish": { manifestSha256: string; storagePublished: true; executionStopped: true };
  "restore-delete": { manifestSha256: string; archiveDeleted: true };
  "parked-delete": { manifestSha256: string; archiveDeleted: true };
};

export type ColdWorkReceipt = {
  [P in ColdWorkPhase]: ColdWorkBinding & { phase: P; state: "complete" } & ColdWorkProof[P]
}[ColdWorkPhase];
export type ColdWorkFailure = ColdWorkBinding & { phase: ColdWorkPhase } & (
  | { state: "retrying"; code: ColdRetryCode }
  | { state: "blocked"; code: ColdBlockedCode }
);
export type ColdParkAbort = ColdWorkBinding & {
  phase: "park-upload";
  state: "aborted";
  code: "capability_unsupported";
  localStorageVerified: true;
  uncommittedArchiveAbsent: true;
};
export type ColdWorkReport = ColdWorkReceipt | ColdWorkFailure | ColdParkAbort;

export type ColdWorkAcknowledgement = ColdWorkBinding & { phase: ColdWorkPhase };
export interface ColdHostHeartbeat {
  capability: ColdCapability | null;
  reports: ColdWorkReport[];
}
export interface ColdControllerHeartbeat extends ColdDiscovery {
  tasks: ColdWorkTask[];
  acknowledged: ColdWorkAcknowledgement[];
}

export type ColdAction = "park" | "restore" | "delete";
export interface ColdActionRequest { id: string }
type ColdActionProgress =
  | { state: "pending" | "complete"; code: null }
  | { state: "retrying"; code: ColdRetryCode }
  | { state: "blocked"; code: ColdBlockedCode }
  | { state: "aborted"; code: "capability_unsupported" };
export type ColdActionStatus = ColdActionProgress & {
  id: string;
  machineId: string;
  action: ColdAction;
  phase: ColdWorkPhase;
};

type Json = Record<string, unknown>;
const uuid = /^[a-f0-9]{8}(?:-[a-f0-9]{4}){3}-[a-f0-9]{12}$/;
const sha256 = /^[a-f0-9]{64}$/;
const control = /[\u0000-\u001f\u007f]/;

function invalid(label: string): never {
  throw new ServiceError(`Invalid cold storage ${label}.`, 400);
}

function fields(value: Json, label: string, required: readonly string[], optional: readonly string[] = []): void {
  if (required.some(key => !Object.hasOwn(value, key)) ||
      Object.keys(value).some(key => !required.includes(key) && !optional.includes(key))) invalid(label);
}

function match(value: unknown, pattern: RegExp): value is string {
  return typeof value === "string" && pattern.exec(value)?.[0] === value;
}

function text(value: unknown, max: number): value is string {
  return typeof value === "string" && value.trim().length > 0 && [...value].length <= max;
}

function integer(value: unknown, min: number, max: number): value is number {
  return typeof value === "number" && Number.isSafeInteger(value) && value >= min && value <= max;
}

function utc(value: unknown): boolean {
  return typeof value === "string" && match(value, /^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}\.\d{3}Z$/) &&
    Number.isFinite(Date.parse(value)) && new Date(value).toISOString() === value;
}

function absolute(value: unknown): boolean {
  return text(value, 4096) && !control.test(value) && posix.isAbsolute(value) &&
    value !== "/" && !value.endsWith("/") && posix.normalize(value) === value;
}

function relative(value: unknown): value is string {
  return text(value, 1024) && value.split("/").every(part =>
    match(part, /^[A-Za-z0-9._-]{1,255}$/) && part !== "." && part !== ".." && !part.endsWith("."));
}

function endpoint(value: unknown): boolean {
  if (!text(value, 2048) || !match(value, /^https:\/\/[^\s\\/?#@]+\/?$/)) return false;
  const url = URL.parse(value);
  return !!url && url.protocol === "https:" && !url.username && !url.password && url.pathname === "/";
}

export function parseColdStoreConfig(value: unknown): ColdStoreConfig {
  const v = object(value);
  if (!match(v.storeId, uuid)) invalid("store identity");
  if (v.kind === "directory") {
    fields(v, "directory store fields", ["kind", "storeId", "root"]);
    if (!absolute(v.root)) invalid("directory root");
    return v as unknown as ColdStoreConfig;
  }
  if (v.kind !== "s3") invalid("store kind");
  fields(v, "S3 store fields", ["kind", "storeId", "endpoint", "region", "bucket", "prefix", "pathStyle", "credentialsFile"], ["caFile"]);
  if (!endpoint(v.endpoint) || !match(v.region, /^[A-Za-z0-9_-]{1,64}$/) ||
      !match(v.bucket, /^[a-z0-9][a-z0-9.-]{1,61}[a-z0-9]$/) || v.bucket.includes("..") ||
      !(v.prefix === "" || relative(v.prefix) && v.prefix.length <= 512) ||
      typeof v.pathStyle !== "boolean" || !absolute(v.credentialsFile) ||
      (Object.hasOwn(v, "caFile") && !absolute(v.caFile))) invalid("S3 store configuration");
  return v as unknown as ColdStoreConfig;
}

export function parseColdS3Credentials(value: unknown): ColdS3Credentials {
  const v = object(value);
  fields(v, "credential fields", ["accessKeyId", "secretAccessKey"], ["sessionToken"]);
  if (!match(v.accessKeyId, /^[!-~]{1,256}$/) || !match(v.secretAccessKey, /^[!-~]{1,1024}$/) ||
      (Object.hasOwn(v, "sessionToken") && !match(v.sessionToken, /^[!-~]{1,16384}$/))) invalid("credentials");
  return v as unknown as ColdS3Credentials;
}

function archiveVersion(value: unknown): void {
  if (integer(value, 1, Number.MAX_SAFE_INTEGER) && value !== COLD_STORAGE_VERSION) {
    throw new ServiceError("Unsupported cold archive format.", coldStorageErrors.version.status, coldStorageErrors.version);
  }
  if (value !== COLD_STORAGE_VERSION) invalid("archive version");
}

const identityFields = ["machineId", "hostId", "ownerId", "name", "template", "diskGiB", "assignmentSha256"] as const;
export function parseColdMachineIdentity(value: unknown): ColdMachineIdentity {
  const v = object(value);
  fields(v, "machine identity fields", identityFields);
  const template = object(v.template);
  fields(template, "template pin fields", ["id", "revision", "arch"]);
  if (!match(v.machineId, uuid) || !match(v.hostId, uuid) || !(v.ownerId === null || match(v.ownerId, uuid)) ||
      !text(v.name, 100) || !text(template.id, 100) || !text(template.revision, 100) ||
      (template.arch !== "arm64" && template.arch !== "amd64") ||
      !integer(v.diskGiB, 1, COLD_LOGICAL_BYTES / 1024 ** 3) || !match(v.assignmentSha256, sha256)) invalid("machine identity");
  return v as unknown as ColdMachineIdentity;
}

export function parseColdArchiveObject(value: unknown): ColdArchiveObject {
  const v = object(value);
  fields(v, "archive object fields", ["objectId", "offset", "logicalBytes", "storedBytes", "sha256"]);
  if (!match(v.objectId, /^[0-9a-f]{8}$/) || !integer(v.offset, 0, COLD_LOGICAL_BYTES) ||
      !integer(v.logicalBytes, 1, COLD_CHUNK_BYTES) || v.offset + v.logicalBytes > COLD_LOGICAL_BYTES ||
      !integer(v.storedBytes, 20, COLD_ENCODED_CHUNK_BYTES) || !match(v.sha256, sha256)) invalid("archive object");
  return v as unknown as ColdArchiveObject;
}

export function parseColdArchiveFile(value: unknown): ColdArchiveFile {
  const v = object(value);
  fields(v, "archive file fields", ["path", "mode", "logicalBytes", "sha256", "objects"]);
  if (!relative(v.path) || !integer(v.mode, 0, 0o777) || (v.mode & 0o022) !== 0 ||
      !integer(v.logicalBytes, 0, COLD_LOGICAL_BYTES) || !match(v.sha256, sha256) ||
      !Array.isArray(v.objects) || v.objects.length > COLD_MAX_OBJECTS) invalid("archive file");
  let end = 0;
  let previousId = "";
  for (const raw of v.objects) {
    const entry = parseColdArchiveObject(raw);
    if (entry.objectId <= previousId || entry.offset < end || entry.offset + entry.logicalBytes > v.logicalBytes) invalid("sparse layout");
    previousId = entry.objectId;
    end = entry.offset + entry.logicalBytes;
  }
  return v as unknown as ColdArchiveFile;
}

export function parseColdArchiveManifest(value: unknown): ColdArchiveManifest {
  const v = object(value);
  if (!Object.hasOwn(v, "formatVersion")) invalid("archive version");
  archiveVersion(v.formatVersion);
  fields(v, "manifest fields", ["formatVersion", "machine", "archiveId", "storeId", "createdAt", "producerVersion", "encryption", "files"]);
  parseColdMachineIdentity(v.machine);
  if (!match(v.archiveId, uuid) || !match(v.storeId, uuid) || !utc(v.createdAt) ||
      !match(v.producerVersion, /^[A-Za-z0-9][A-Za-z0-9.+-]{0,99}$/) || v.encryption !== "none" ||
      !Array.isArray(v.files) || v.files.length < 1 || v.files.length > COLD_MAX_FILES) invalid("manifest");

  const paths = new Set<string>();
  const directories = new Map<string, string>();
  let total = 0;
  let objectCount = 0;
  let previousPath = "";
  for (const raw of v.files) {
    const file = parseColdArchiveFile(raw);
    const folded = file.path.toLowerCase();
    if (file.path <= previousPath || paths.has(folded) || directories.has(folded)) invalid("manifest file order or path collision");
    paths.add(folded);
    previousPath = file.path;
    let slash = file.path.indexOf("/");
    while (slash !== -1) {
      const prefix = file.path.slice(0, slash);
      const foldedPrefix = prefix.toLowerCase();
      const previous = directories.get(foldedPrefix);
      if (paths.has(foldedPrefix) || (previous !== undefined && previous !== prefix)) invalid("manifest directory collision");
      directories.set(foldedPrefix, prefix);
      slash = file.path.indexOf("/", slash + 1);
    }
    total += file.logicalBytes;
    if (total > COLD_LOGICAL_BYTES || objectCount + file.objects.length > COLD_MAX_OBJECTS) invalid("manifest size");
    for (const entry of file.objects) {
      if (entry.objectId !== objectCount.toString(16).padStart(8, "0")) invalid("manifest object ordinal");
      objectCount++;
    }
  }
  return v as unknown as ColdArchiveManifest;
}

export function parseColdArchivePin(value: unknown): ColdArchivePin {
  const v = object(value);
  if (!Object.hasOwn(v, "formatVersion")) invalid("archive version");
  archiveVersion(v.formatVersion);
  fields(v, "archive pin fields", ["formatVersion", "manifestSha256", "manifestBytes", "logicalBytes", "archiveBytes"]);
  if (!match(v.manifestSha256, sha256) || !integer(v.manifestBytes, 1, COLD_MANIFEST_BYTES) ||
      !integer(v.logicalBytes, 0, COLD_LOGICAL_BYTES) ||
      !integer(v.archiveBytes, v.manifestBytes, COLD_MAX_ARCHIVE_BYTES)) invalid("archive pin");
  return v as unknown as ColdArchivePin;
}

export function parseColdParkedRecord(value: unknown): ColdParkedRecord {
  const v = object(value);
  fields(v, "parked record fields", ["machine", "archiveId", "storeId", "archive", "parkedAt", "localRemoval"]);
  parseColdMachineIdentity(v.machine);
  parseColdArchivePin(v.archive);
  if (!match(v.archiveId, uuid) || !match(v.storeId, uuid) || !utc(v.parkedAt) ||
      (v.localRemoval !== "pending" && v.localRemoval !== "complete")) invalid("parked record");
  return v as unknown as ColdParkedRecord;
}

export function parseColdMachineStorage(value: unknown): ColdMachineStorage {
  const v = object(value);
  fields(v, "inventory fields", ["state", "parked"]);
  if (v.state === "parking") {
    if (v.parked !== null) invalid("parking inventory");
  } else {
    if (v.state !== "parked" && v.state !== "restoring" && v.state !== "stopped" && v.state !== "deleting") invalid("inventory state");
    const record = parseColdParkedRecord(v.parked);
    if (v.state !== "parked" && record.localRemoval !== "complete") invalid("inventory removal proof");
  }
  return v as unknown as ColdMachineStorage;
}

export function parseColdDiscovery(value: unknown): ColdDiscovery {
  const v = object(value);
  if (!Object.hasOwn(v, "protocolVersion")) invalid("discovery version");
  if (v.protocolVersion !== COLD_STORAGE_VERSION) {
    throw new ServiceError("Unsupported cold storage protocol.", 409, { code: "capability_unsupported" });
  }
  fields(v, "discovery fields", ["protocolVersion"]);
  return v as unknown as ColdDiscovery;
}

export function parseColdCapability(value: unknown): ColdCapability {
  const v = object(value);
  fields(v, "capability fields", ["protocolVersion", "storeId", "ready"]);
  if (v.protocolVersion !== COLD_STORAGE_VERSION || !match(v.storeId, uuid) || typeof v.ready !== "boolean") invalid("capability");
  return v as unknown as ColdCapability;
}

const bindingFields = ["machineId", "hostId", "requestId", "generation", "archiveId", "storeId", "assignmentSha256"] as const;
const phases = ["park-upload", "park-remove", "restore-publish", "restore-delete", "parked-delete"] as const;

function binding(v: Json): ColdWorkPhase {
  const phase = phases.find(candidate => candidate === v.phase);
  if (!phase || !match(v.machineId, uuid) || !match(v.hostId, uuid) || !match(v.requestId, uuid) ||
      !match(v.archiveId, uuid) || !match(v.storeId, uuid) ||
      !integer(v.generation, 1, Number.MAX_SAFE_INTEGER) || !match(v.assignmentSha256, sha256) ||
      ((phase === "park-upload" || phase === "park-remove") ? v.archiveId !== v.requestId : v.archiveId === v.requestId)) invalid("work binding");
  return phase;
}

export function parseColdWorkTask(value: unknown): ColdWorkTask {
  const v = object(value);
  const phase = binding(v);
  fields(v, "task fields", [...bindingFields, "phase", phase === "park-upload" ? "machine" : "archive"]);
  if (phase === "park-upload") {
    const machine = parseColdMachineIdentity(v.machine);
    if (machine.machineId !== v.machineId || machine.hostId !== v.hostId ||
        machine.assignmentSha256 !== v.assignmentSha256) invalid("task machine binding");
  } else parseColdArchivePin(v.archive);
  return v as unknown as ColdWorkTask;
}

function validFailure(phase: unknown, state: unknown, failure: unknown): boolean {
  if (state === "retrying") return failure === coldStorageErrors.unavailable.code ||
    (phase === "restore-publish" && failure === coldStorageErrors.capacity.code);
  return state === "blocked" && (failure === coldStorageErrors.full.code ||
    failure === coldStorageErrors.integrity.code || failure === coldStorageErrors.version.code ||
    failure === coldStorageErrors.uncertain.code || failure === "capability_unsupported");
}

export function parseColdWorkReport(value: unknown): ColdWorkReport {
  const v = object(value);
  const phase = binding(v);
  const common = [...bindingFields, "phase", "state"];
  if (v.state === "aborted") {
    fields(v, "park abort fields", [...common, "code", "localStorageVerified", "uncommittedArchiveAbsent"]);
    if (phase !== "park-upload" || v.code !== "capability_unsupported" ||
        v.localStorageVerified !== true || v.uncommittedArchiveAbsent !== true) invalid("park abort proof");
    return v as unknown as ColdParkAbort;
  }
  if (v.state !== "complete") {
    fields(v, "failure fields", [...common, "code"]);
    if (!validFailure(phase, v.state, v.code)) invalid("work failure");
    return v as unknown as ColdWorkFailure;
  }
  switch (phase) {
    case "park-upload":
      fields(v, "park upload receipt fields", [...common, "archive", "readBackVerified"]);
      parseColdArchivePin(v.archive);
      if (v.readBackVerified !== true) invalid("archive read-back proof");
      break;
    case "park-remove":
      fields(v, "park removal receipt fields", [...common, "manifestSha256", "storageRemoved"]);
      if (v.storageRemoved !== true) invalid("local removal proof");
      break;
    case "restore-publish":
      fields(v, "restore publication receipt fields", [...common, "manifestSha256", "storagePublished", "executionStopped"]);
      if (v.storagePublished !== true || v.executionStopped !== true) invalid("restore publication proof");
      break;
    case "restore-delete":
    case "parked-delete":
      fields(v, "archive deletion receipt fields", [...common, "manifestSha256", "archiveDeleted"]);
      if (v.archiveDeleted !== true) invalid("archive deletion proof");
      break;
  }
  if (phase !== "park-upload" && !match(v.manifestSha256, sha256)) invalid("receipt archive binding");
  return v as unknown as ColdWorkReceipt;
}

export function parseColdWorkAcknowledgement(value: unknown): ColdWorkAcknowledgement {
  const v = object(value);
  fields(v, "acknowledgement fields", [...bindingFields, "phase"]);
  binding(v);
  return v as unknown as ColdWorkAcknowledgement;
}

function batch<T extends ColdWorkAcknowledgement>(value: unknown, parse: (value: unknown) => T): void {
  if (!Array.isArray(value) || value.length > COLD_HEARTBEAT_BATCH) invalid("heartbeat batch");
  const seen = new Set<string>();
  for (const item of value) {
    const parsed = parse(item);
    const key = `${parsed.machineId}/${parsed.generation}/${parsed.phase}`;
    if (seen.has(key)) invalid("duplicate heartbeat item");
    seen.add(key);
  }
}

export function parseColdHostHeartbeat(value: unknown): ColdHostHeartbeat {
  const v = object(value);
  fields(v, "host heartbeat fields", ["capability", "reports"]);
  if (v.capability !== null) parseColdCapability(v.capability);
  batch(v.reports, parseColdWorkReport);
  return v as unknown as ColdHostHeartbeat;
}

export function parseColdControllerHeartbeat(value: unknown): ColdControllerHeartbeat {
  const v = object(value);
  fields(v, "controller heartbeat fields", ["protocolVersion", "tasks", "acknowledged"]);
  if (v.protocolVersion !== COLD_STORAGE_VERSION) invalid("controller protocol version");
  batch(v.tasks, parseColdWorkTask);
  batch(v.acknowledged, parseColdWorkAcknowledgement);
  return v as unknown as ColdControllerHeartbeat;
}

export function parseColdActionRequest(value: unknown): ColdActionRequest {
  const v = object(value);
  fields(v, "action request fields", ["id"]);
  if (!match(v.id, uuid)) invalid("request UUID");
  return v as unknown as ColdActionRequest;
}

export function parseColdActionStatus(value: unknown): ColdActionStatus {
  const v = object(value);
  fields(v, "action status fields", ["id", "machineId", "action", "phase", "state", "code"]);
  const phasesByAction = { park: ["park-upload", "park-remove"], restore: ["restore-publish", "restore-delete"], delete: ["parked-delete"] };
  const action = (["park", "restore", "delete"] as const).find(candidate => candidate === v.action);
  if (!action || !phasesByAction[action].some(phase => phase === v.phase) || !match(v.id, uuid) || !match(v.machineId, uuid)) invalid("action status");
  if (v.state === "complete") {
    if (v.code !== null || v.phase !== phasesByAction[action].at(-1)) invalid("action completion");
  } else if (v.state === "aborted") {
    if (v.phase !== "park-upload" || v.code !== "capability_unsupported") invalid("action abort");
  } else if (v.state === "pending" ? v.code !== null : !validFailure(v.phase, v.state, v.code)) invalid("action progress");
  return v as unknown as ColdActionStatus;
}
