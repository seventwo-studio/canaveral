import { posix } from "node:path";
import { object, ServiceError } from "../errors.ts";

export const COLD_STORAGE_VERSION = 1;
export const COLD_CHUNK_BYTES = 16 * 1024 ** 2;
export const COLD_ENCODED_CHUNK_BYTES = 17 * 1024 ** 2;
export const COLD_MANIFEST_BYTES = 32 * 1024 ** 2;
export const COLD_LOGICAL_BYTES = 16 * 1024 ** 4;
export const COLD_MAX_DISK_GIB = 15 * 1024;
export const COLD_MAX_OBJECTS = 131_072;
export const COLD_DATA_EXTENT_BYTES = COLD_MAX_OBJECTS * COLD_CHUNK_BYTES;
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
  assignment: { code: "cold_assignment_mismatch", status: 409, retryable: false },
  sourceLayout: { code: "cold_source_layout_unsupported", status: 409, retryable: false },
  abortTooLate: { code: "cold_abort_too_late", status: 409, retryable: false },
  invalidItem: { code: "cold_item_invalid", status: "receipt", retryable: false },
  staleReport: { code: "cold_report_stale", status: "receipt", retryable: false },
} as const;
export type ColdStorageErrorCode = typeof coldStorageErrors[keyof typeof coldStorageErrors]["code"];
type ColdRejectionCode = typeof coldStorageErrors.invalidItem.code | typeof coldStorageErrors.staleReport.code;
export type ColdWorkErrorCode = Exclude<ColdStorageErrorCode, ColdRejectionCode> | "capability_unsupported";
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
  logicalSha256: string;
  sha256: string;
}

export interface ColdArchiveFile {
  path: string;
  mode: number;
  logicalBytes: number;
  sha256: string;
  objects: ColdArchiveObject[];
}

/** Apple persistent EFI Linux source allowlist, keyed by archive directory. */
export const APPLE_LINUX_COLD_FILES = {
  storage: {
    required: ["canaveral-owner.json"],
    optional: ["apple-prepare.json", "seed.json", "cloud-init.iso"],
    excluded: [],
  },
  "storage/native": {
    required: ["disk.img", "machine.json", "native-prepared", "efi.bin", "identity.bin"],
    optional: ["cloud-init.iso"],
    excluded: ["runner.log", "console.log", "status.json", "runner-launch.json", "runtime.lock",
      "shutdown.request", "power-off.request", "fenced-stop.json"],
  },
  assignment: {
    required: ["assignment.json"],
    optional: ["preparation.json", "ssh-prepared.json", "access-token.json", "ssh_host_ed25519_key", "ssh_host_ed25519_key.pub"],
    excluded: ["provider.lock", "apple-boot-request.json", "preparation-timing.json", "known_hosts"],
  },
} as const;
export type ColdAppleSourceDirectory = keyof typeof APPLE_LINUX_COLD_FILES;
const legacyPowerOffFile = /^legacy-power-off-[a-f0-9]{8}(?:-[a-f0-9]{4}){3}-[a-f0-9]{12}\.json$/;
export const COLD_APPLE_INSTALLER_FILE = /^installer\.[A-Za-z0-9]{1,8}$/;

/** Classify from lstat, without following links. The caller must settle excluded runtime evidence. */
export function classifyColdAppleSourceEntry(
  directory: ColdAppleSourceDirectory,
  machineId: string,
  name: string,
  stat: { isDirectory(): boolean; isFile(): boolean; nlink: number },
): "required" | "optional" | "excluded" | "native-directory" {
  const nativeChild = directory === "storage" && match(machineId, uuid) && name === machineId.toUpperCase();
  if (nativeChild && stat.isDirectory()) return "native-directory";
  if (stat.isFile() && stat.nlink === 1) {
    const files = APPLE_LINUX_COLD_FILES[directory];
    if (files.required.some(file => file === name)) return "required";
    if (files.optional.some(file => file === name) ||
        (directory === "storage/native" && match(name, COLD_APPLE_INSTALLER_FILE))) return "optional";
    if (files.excluded.some(file => file === name) ||
        (directory === "storage/native" && match(name, legacyPowerOffFile))) return "excluded";
  }
  throw new ServiceError("Unsupported entry in owned Apple Linux storage.", coldStorageErrors.sourceLayout.status, coldStorageErrors.sourceLayout);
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
  | { state: "stopped"; parked: ColdParkedRecord | null }
  | { state: "parked" | "restoring" | "deleting"; parked: ColdParkedRecord };

export interface ColdDiscovery {
  protocolVersion: 1;
}

export interface ColdCapability extends ColdDiscovery {
  storeId: string;
  /** False also invalidates a previously successful preflight. */
  ready: boolean;
}

export interface ColdAssignmentFence { generation: number }

export interface ColdWorkBinding {
  machineId: string;
  hostId: string;
  requestId: string;
  generation: number;
  archiveId: string;
  storeId: string;
  assignmentSha256: string;
}

type ColdAbortPhase = "park-abort" | "restore-abort";
type ColdFenceReleasePhase = ColdAbortPhase | "restore-delete" | "parked-delete";
export type ColdWorkPhase = "park-upload" | "park-remove" | "restore-publish" | ColdFenceReleasePhase;

export type ColdWorkTask = {
  [P in ColdWorkPhase]: ColdWorkBinding & { phase: P } &
    (P extends "park-upload" ? { machine: ColdMachineIdentity; formatVersion: 1 } :
      P extends "park-abort" ? { abortId: string; archive: ColdArchivePin | null } :
      P extends "restore-delete" ? { archive: ColdArchivePin; abandonId?: string } :
      P extends "restore-abort" ? { abortId: string; archive: ColdArchivePin } : { archive: ColdArchivePin })
}[ColdWorkPhase];

type ColdWorkProof = {
  "park-upload": { archive: ColdArchivePin; readBackVerified: true };
  "park-remove": { manifestSha256: string; storageRemoved: true };
  "park-abort": { localStorageVerified: true; fenceReleased: true; uploadDisposition: "deleted" | "tombstoned" };
  "restore-publish": { manifestSha256: string; storagePublished: true; executionStopped: true };
  "restore-abort": { manifestSha256: string; stagingRemoved: true; nothingPublished: true };
  "restore-delete": { manifestSha256: string } & (
    | { archiveDeleted: true; archiveTombstoned?: never }
    | { archiveTombstoned: true; archiveDeleted?: never }
  );
  "parked-delete": { manifestSha256: string; archiveDeleted: true };
};

type ColdAbortIdentity<P> = P extends ColdAbortPhase ? { abortId: string } : unknown;
export type ColdWorkReceipt = {
  [P in ColdWorkPhase]: ColdWorkBinding & { phase: P; state: "complete" } & ColdAbortIdentity<P> & ColdWorkProof[P]
}[ColdWorkPhase];
type ColdWorkProgress =
  | { state: "retrying"; code: ColdRetryCode }
  | { state: "blocked"; code: ColdBlockedCode };
export type ColdWorkFailure = {
  [P in ColdWorkPhase]: ColdWorkBinding & { phase: P } & ColdAbortIdentity<P> & ColdWorkProgress
}[ColdWorkPhase];
export type ColdFenceRelease = {
  [P in ColdFenceReleasePhase]: ColdWorkBinding & { phase: P; state: "released" } & ColdAbortIdentity<P>
}[ColdFenceReleasePhase];
export type ColdWorkReport = ColdWorkReceipt | ColdWorkFailure | ColdFenceRelease;

/** Index in the reports array of the same authenticated heartbeat exchange. */
export type ColdWorkAcknowledgement =
  | { reportIndex: number; status: "accepted" }
  | { reportIndex: number; status: "rejected"; code: ColdRejectionCode };
export interface ColdHostHeartbeat extends ColdDiscovery {
  capability: ColdCapability | null;
  reports: ColdWorkReport[];
}
export interface ColdControllerHeartbeat extends ColdDiscovery {
  tasks: ColdWorkTask[];
  acknowledged: ColdWorkAcknowledgement[];
}

export type ColdAction = "park" | "restore" | "delete" | ColdAbortPhase | "abandon";
export interface ColdActionRequest { id: string }
export interface ColdAbortRequest extends ColdActionRequest { operationId: string }
export interface ColdAbandonRequest extends ColdActionRequest {
  confirmMachineId: string;
  loss: "host" | "store";
}
type ColdActionProgress =
  | { state: "pending" | "complete" | "aborted" | "abandoned"; code: null }
  | { state: "refused"; code: typeof coldStorageErrors.abortTooLate.code }
  | ColdWorkProgress;
export type ColdActionStatus = ColdActionProgress & {
  id: string;
  machineId: string;
  action: ColdAction;
  phase: ColdWorkPhase | "abandon";
};

type Json = Record<string, unknown>;
const uuid = /^[a-f0-9]{8}(?:-[a-f0-9]{4}){3}-[a-f0-9]{12}$/;
const sha256 = /^[a-f0-9]{64}$/;
const control = /[\u0000-\u001f\u007f]/;

function invalid(label: string): never {
  throw new ServiceError(`Invalid cold storage ${label}.`, 400);
}

function fields(value: Json, label: string, required: readonly string[], optional: readonly string[] = []): void {
  requireFields(value, label, required);
  if (Object.keys(value).some(key => !required.includes(key) && !optional.includes(key))) invalid(label);
}

function requireFields(value: Json, label: string, required: readonly string[]): void {
  if (required.some(key => !Object.hasOwn(value, key))) invalid(label);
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

function validStoreKey(value: unknown): value is string {
  return relative(value) && match(value, /^[a-z0-9._/-]+$/);
}

export function parseColdStoreKey(value: unknown): string {
  if (!validStoreKey(value)) invalid("store key");
  return value;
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
      !(v.prefix === "" || validStoreKey(v.prefix) && v.prefix.length <= 512) ||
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
export function parseColdMachineIdentity(value: unknown, onWire = false): ColdMachineIdentity {
  const v = object(value);
  const checkFields = onWire ? requireFields : fields;
  checkFields(v, "machine identity fields", identityFields);
  const template = object(v.template);
  checkFields(template, "template pin fields", ["id", "revision", "arch"]);
  if (!match(v.machineId, uuid) || !match(v.hostId, uuid) || !(v.ownerId === null || match(v.ownerId, uuid)) ||
      !text(v.name, 100) || !text(template.id, 100) || !text(template.revision, 100) ||
      (template.arch !== "arm64" && template.arch !== "amd64") ||
      !integer(v.diskGiB, 1, COLD_MAX_DISK_GIB) || !match(v.assignmentSha256, sha256)) invalid("machine identity");
  return v as unknown as ColdMachineIdentity;
}

export function parseColdArchiveObject(value: unknown): ColdArchiveObject {
  const v = object(value);
  fields(v, "archive object fields", ["objectId", "offset", "logicalBytes", "storedBytes", "logicalSha256", "sha256"]);
  if (!match(v.objectId, /^[0-9a-f]{8}$/) || !integer(v.offset, 0, COLD_LOGICAL_BYTES) ||
      !integer(v.logicalBytes, 1, COLD_CHUNK_BYTES) || v.offset + v.logicalBytes > COLD_LOGICAL_BYTES ||
      !integer(v.storedBytes, 20, COLD_ENCODED_CHUNK_BYTES) ||
      !match(v.logicalSha256, sha256) || !match(v.sha256, sha256)) invalid("archive object");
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
    if (entry.objectId <= previousId || entry.offset < end || entry.offset % COLD_CHUNK_BYTES !== 0 ||
        entry.logicalBytes !== Math.min(COLD_CHUNK_BYTES, v.logicalBytes - entry.offset)) invalid("sparse layout");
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
  let dataExtentBytes = 0;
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
      dataExtentBytes += entry.logicalBytes;
      if (dataExtentBytes > COLD_DATA_EXTENT_BYTES) invalid("manifest data extent size");
    }
  }
  return v as unknown as ColdArchiveManifest;
}

export function parseColdArchivePin(value: unknown, onWire = false): ColdArchivePin {
  const v = object(value);
  if (!Object.hasOwn(v, "formatVersion")) invalid("archive version");
  archiveVersion(v.formatVersion);
  const checkFields = onWire ? requireFields : fields;
  checkFields(v, "archive pin fields", ["formatVersion", "manifestSha256", "manifestBytes", "logicalBytes", "archiveBytes"]);
  if (!match(v.manifestSha256, sha256) || !integer(v.manifestBytes, 1, COLD_MANIFEST_BYTES) ||
      !integer(v.logicalBytes, 0, COLD_LOGICAL_BYTES) ||
      !integer(v.archiveBytes, v.manifestBytes, COLD_MAX_ARCHIVE_BYTES)) invalid("archive pin");
  return v as unknown as ColdArchivePin;
}

/** Call on the parsed manifest with the byte length and digest of the original bytes. */
export function validateColdRestoreManifestBinding(
  manifest: ColdArchiveManifest,
  binding: Pick<ColdWorkBinding, "machineId" | "archiveId" | "storeId">,
  pin: ColdArchivePin,
  bytes: number,
  digest: string,
): void {
  if (manifest.machine.machineId !== binding.machineId || manifest.archiveId !== binding.archiveId ||
      manifest.storeId !== binding.storeId || bytes !== pin.manifestBytes || digest !== pin.manifestSha256) {
    throw new ServiceError("Cold archive does not match the pinned restore binding.", coldStorageErrors.integrity.status, coldStorageErrors.integrity);
  }
}

export function parseColdParkedRecord(value: unknown): ColdParkedRecord {
  const v = object(value);
  requireFields(v, "parked record fields", ["machine", "archiveId", "storeId", "archive", "parkedAt", "localRemoval"]);
  parseColdMachineIdentity(v.machine, true);
  parseColdArchivePin(v.archive, true);
  if (!match(v.archiveId, uuid) || !match(v.storeId, uuid) || !utc(v.parkedAt) ||
      (v.localRemoval !== "pending" && v.localRemoval !== "complete")) invalid("parked record");
  return v as unknown as ColdParkedRecord;
}

export function parseColdMachineStorage(value: unknown): ColdMachineStorage {
  const v = object(value);
  requireFields(v, "inventory fields", ["state", "parked"]);
  if (v.state === "parking") {
    if (v.parked !== null) invalid("parking inventory");
  } else if (v.state === "stopped" && v.parked === null) {
    return { state: "stopped", parked: null };
  } else {
    if (v.state !== "parked" && v.state !== "restoring" && v.state !== "stopped" && v.state !== "deleting") invalid("inventory state");
    const record = parseColdParkedRecord(v.parked);
    if (v.state !== "parked" && record.localRemoval !== "complete") invalid("inventory removal proof");
  }
  return v as unknown as ColdMachineStorage;
}

export function parseColdDiscovery(value: unknown): ColdDiscovery {
  const v = object(value);
  if (!Object.hasOwn(v, "protocolVersion") || !integer(v.protocolVersion, 1, Number.MAX_SAFE_INTEGER)) invalid("discovery version");
  if (v.protocolVersion !== COLD_STORAGE_VERSION) {
    throw new ServiceError("Unsupported cold storage protocol.", 409, { code: "capability_unsupported" });
  }
  return v as unknown as ColdDiscovery;
}

export function parseColdCapability(value: unknown): ColdCapability {
  const v = object(value);
  requireFields(v, "capability fields", ["protocolVersion", "storeId", "ready"]);
  parseColdDiscovery(v);
  if (!match(v.storeId, uuid) || typeof v.ready !== "boolean") invalid("capability");
  return v as unknown as ColdCapability;
}

export function parseColdAssignmentFence(value: unknown): ColdAssignmentFence {
  const v = object(value);
  requireFields(v, "assignment fence fields", ["generation"]);
  if (!integer(v.generation, 1, Number.MAX_SAFE_INTEGER)) invalid("assignment fence generation");
  return { generation: v.generation };
}

const bindingFields = ["machineId", "hostId", "requestId", "generation", "archiveId", "storeId", "assignmentSha256"] as const;
const phases = ["park-upload", "park-remove", "park-abort", "restore-publish", "restore-abort", "restore-delete", "parked-delete"] as const;
const releasePhases = ["park-abort", "restore-abort", "restore-delete", "parked-delete"] as const;

function binding(v: Json): ColdWorkPhase {
  requireFields(v, "work binding fields", [...bindingFields, "phase"]);
  const phase = phases.find(candidate => candidate === v.phase);
  if (!phase || !match(v.machineId, uuid) || !match(v.hostId, uuid) || !match(v.requestId, uuid) ||
      !match(v.archiveId, uuid) || !match(v.storeId, uuid) ||
      !integer(v.generation, 1, Number.MAX_SAFE_INTEGER) || !match(v.assignmentSha256, sha256) ||
      (phase.startsWith("park-") ? v.archiveId !== v.requestId : v.archiveId === v.requestId)) invalid("work binding");
  if (phase === "park-abort" || phase === "restore-abort") {
    requireFields(v, "abort identity fields", ["abortId"]);
    if (!match(v.abortId, uuid) || v.abortId === v.requestId || v.abortId === v.archiveId) invalid("abort identity");
  }
  return phase;
}

export function parseColdWorkTask(value: unknown): ColdWorkTask {
  const v = object(value);
  const phase = binding(v);
  if (phase === "park-upload") {
    requireFields(v, "park task fields", ["machine", "formatVersion"]);
    archiveVersion(v.formatVersion);
    const machine = parseColdMachineIdentity(v.machine, true);
    if (machine.machineId !== v.machineId || machine.hostId !== v.hostId ||
        machine.assignmentSha256 !== v.assignmentSha256) invalid("task machine binding");
  } else {
    requireFields(v, "archive task fields", ["archive"]);
    if (phase !== "park-abort" || v.archive !== null) parseColdArchivePin(v.archive, true);
  }
  if (phase === "restore-delete" && Object.hasOwn(v, "abandonId") &&
      (!match(v.abandonId, uuid) || v.abandonId === v.requestId || v.abandonId === v.archiveId)) invalid("abandon identity");
  return v as unknown as ColdWorkTask;
}

function validFailure(phase: unknown, state: unknown, failure: unknown): boolean {
  if (state === "retrying") return failure === coldStorageErrors.unavailable.code ||
    (phase === "restore-publish" && failure === coldStorageErrors.capacity.code);
  return state === "blocked" && (failure === coldStorageErrors.full.code ||
    failure === coldStorageErrors.integrity.code || failure === coldStorageErrors.version.code ||
    failure === coldStorageErrors.uncertain.code || failure === coldStorageErrors.assignment.code ||
    ((phase === "park-upload" || phase === "park-remove") && failure === coldStorageErrors.sourceLayout.code) ||
    ((phase === "park-abort" || phase === "restore-abort") && failure === coldStorageErrors.abortTooLate.code) ||
    failure === "capability_unsupported");
}

export function parseColdWorkReport(value: unknown): ColdWorkReport {
  const v = object(value);
  const phase = binding(v);
  requireFields(v, "report fields", ["state"]);
  if (v.state === "released") {
    if (!releasePhases.some(candidate => candidate === phase)) invalid("fence release");
    return v as unknown as ColdFenceRelease;
  }
  if (v.state !== "complete") {
    requireFields(v, "failure fields", ["code"]);
    if (!validFailure(phase, v.state, v.code)) invalid("work failure");
    return v as unknown as ColdWorkFailure;
  }
  switch (phase) {
    case "park-upload":
      requireFields(v, "park upload receipt fields", ["archive", "readBackVerified"]);
      parseColdArchivePin(v.archive, true);
      if (v.readBackVerified !== true) invalid("archive read-back proof");
      break;
    case "park-remove":
      requireFields(v, "park removal receipt fields", ["manifestSha256", "storageRemoved"]);
      if (v.storageRemoved !== true) invalid("local removal proof");
      break;
    case "park-abort":
      requireFields(v, "park abort receipt fields", ["localStorageVerified", "fenceReleased", "uploadDisposition"]);
      if (v.localStorageVerified !== true || v.fenceReleased !== true ||
          (v.uploadDisposition !== "deleted" && v.uploadDisposition !== "tombstoned")) invalid("park abort proof");
      break;
    case "restore-publish":
      requireFields(v, "restore publication receipt fields", ["manifestSha256", "storagePublished", "executionStopped"]);
      if (v.storagePublished !== true || v.executionStopped !== true) invalid("restore publication proof");
      break;
    case "restore-abort":
      requireFields(v, "restore abort receipt fields", ["manifestSha256", "stagingRemoved", "nothingPublished"]);
      if (v.stagingRemoved !== true || v.nothingPublished !== true) invalid("restore abort proof");
      break;
    case "restore-delete":
      if (Object.hasOwn(v, "archiveTombstoned")
        ? v.archiveTombstoned !== true || Object.hasOwn(v, "archiveDeleted")
        : v.archiveDeleted !== true) invalid("restore archive cleanup proof");
      break;
    case "parked-delete":
      requireFields(v, "archive deletion receipt fields", ["manifestSha256", "archiveDeleted"]);
      if (v.archiveDeleted !== true || Object.hasOwn(v, "archiveTombstoned")) invalid("archive deletion proof");
      break;
  }
  if (phase !== "park-upload" && phase !== "park-abort" && !match(v.manifestSha256, sha256)) invalid("receipt archive binding");
  return v as unknown as ColdWorkReceipt;
}

export function parseColdWorkAcknowledgement(value: unknown): ColdWorkAcknowledgement {
  const v = object(value);
  requireFields(v, "acknowledgement fields", ["reportIndex", "status"]);
  if (!integer(v.reportIndex, 0, COLD_HEARTBEAT_BATCH - 1)) invalid("acknowledgement index");
  if (v.status === "accepted") return { reportIndex: v.reportIndex, status: v.status };
  requireFields(v, "rejection fields", ["code"]);
  if (v.status !== "rejected" || (v.code !== coldStorageErrors.invalidItem.code && v.code !== coldStorageErrors.staleReport.code)) invalid("acknowledgement status");
  return { reportIndex: v.reportIndex, status: v.status, code: v.code };
}

export interface ColdParsedBatch<T> {
  items: { index: number; value: T }[];
  rejected: { index: number; code: typeof coldStorageErrors.invalidItem.code }[];
}

function batch<T>(
  value: unknown,
  parse: (value: unknown) => T,
  key: (value: T) => string | number,
  rawKey?: (value: unknown) => string | number | undefined,
): ColdParsedBatch<T> {
  if (!Array.isArray(value) || value.length > COLD_HEARTBEAT_BATCH) invalid("heartbeat batch");
  const parsed: { index: number; value: T }[] = [];
  const rejected: ColdParsedBatch<T>["rejected"] = [];
  const counts = new Map<string | number, number>();
  const count = (identity: string | number) => counts.set(identity, (counts.get(identity) ?? 0) + 1);
  for (const [index, raw] of value.entries()) {
    const rawIdentity = rawKey?.(raw);
    if (rawIdentity !== undefined) count(rawIdentity);
    try {
      const item = parse(raw);
      if (rawIdentity === undefined) count(key(item));
      parsed.push({ index, value: item });
    } catch (error) {
      if (!(error instanceof ServiceError) || (error.status !== 400 && error.code !== coldStorageErrors.version.code)) throw error;
      rejected.push({ index, code: coldStorageErrors.invalidItem.code });
    }
  }
  const items = parsed.filter(entry => {
    if (counts.get(key(entry.value)) === 1) return true;
    rejected.push({ index: entry.index, code: coldStorageErrors.invalidItem.code });
    return false;
  });
  return { items, rejected: rejected.sort((a, b) => a.index - b.index) };
}

export type ColdParsedHostHeartbeat = Omit<ColdHostHeartbeat, "reports"> & { reports: ColdParsedBatch<ColdWorkReport> };
export type ColdParsedControllerHeartbeat = ColdDiscovery & {
  tasks: ColdParsedBatch<ColdWorkTask>;
  acknowledged: ColdParsedBatch<ColdWorkAcknowledgement>;
};

export function parseColdHostHeartbeat(value: unknown): ColdParsedHostHeartbeat {
  const v = object(value);
  requireFields(v, "host heartbeat fields", ["protocolVersion", "capability", "reports"]);
  parseColdDiscovery(v);
  let capability: ColdCapability | null = null;
  try {
    if (v.capability !== null) capability = parseColdCapability(v.capability);
  } catch (error) {
    if (!(error instanceof ServiceError) || (error.status !== 400 && error.code !== "capability_unsupported")) throw error;
  }
  const reports = batch(v.reports, parseColdWorkReport, report =>
    `${report.machineId}/${report.generation}/${report.phase}`);
  return { protocolVersion: COLD_STORAGE_VERSION, capability, reports };
}

export function parseColdControllerHeartbeat(value: unknown): ColdParsedControllerHeartbeat {
  const v = object(value);
  requireFields(v, "controller heartbeat fields", ["protocolVersion", "tasks", "acknowledged"]);
  parseColdDiscovery(v);
  return {
    protocolVersion: COLD_STORAGE_VERSION,
    tasks: batch(v.tasks, parseColdWorkTask, task => task.machineId, raw => {
      if (raw === null || typeof raw !== "object" || !("machineId" in raw)) return undefined;
      return match(raw.machineId, uuid) ? raw.machineId : undefined;
    }),
    acknowledged: batch(v.acknowledged, parseColdWorkAcknowledgement, ack => ack.reportIndex, raw => {
      if (raw === null || typeof raw !== "object" || !("reportIndex" in raw)) return undefined;
      return integer(raw.reportIndex, 0, COLD_HEARTBEAT_BATCH - 1) ? raw.reportIndex : undefined;
    }),
  };
}

export function parseColdActionRequest(value: unknown): ColdActionRequest {
  const v = object(value);
  fields(v, "action request fields", ["id"]);
  if (!match(v.id, uuid)) invalid("request UUID");
  return v as unknown as ColdActionRequest;
}

export function parseColdAbortRequest(value: unknown): ColdAbortRequest {
  const v = object(value);
  fields(v, "abort request fields", ["id", "operationId"]);
  if (!match(v.id, uuid) || !match(v.operationId, uuid) || v.id === v.operationId) invalid("abort request identity");
  return v as unknown as ColdAbortRequest;
}

export function parseColdAbandonRequest(value: unknown, machineId: string): ColdAbandonRequest {
  const v = object(value);
  fields(v, "abandon request fields", ["id", "confirmMachineId", "loss"]);
  if (!match(v.id, uuid) || !match(v.confirmMachineId, uuid) || v.confirmMachineId !== machineId ||
      (v.loss !== "host" && v.loss !== "store")) invalid("abandon confirmation");
  return v as unknown as ColdAbandonRequest;
}

const phasesByAction = {
  park: ["park-upload", "park-remove"], restore: ["restore-publish", "restore-delete"], delete: ["parked-delete"],
  "park-abort": ["park-abort"], "restore-abort": ["restore-abort"], abandon: ["abandon"],
} satisfies Record<ColdAction, (ColdWorkPhase | "abandon")[]>;

export function parseColdActionStatus(value: unknown): ColdActionStatus {
  const v = object(value);
  requireFields(v, "action status fields", ["id", "machineId", "action", "phase", "state", "code"]);
  const action = (Object.keys(phasesByAction) as ColdAction[]).find(candidate => candidate === v.action);
  if (!action || !phasesByAction[action].some(phase => phase === v.phase) || !match(v.id, uuid) || !match(v.machineId, uuid)) invalid("action status");
  switch (v.state) {
    case "complete":
      if (v.code !== null || v.phase !== phasesByAction[action].at(-1)) invalid("action completion");
      break;
    case "aborted":
      if (v.code !== null || (action !== "park" && v.phase !== "restore-publish")) invalid("action abort");
      break;
    case "abandoned":
      if (v.code !== null || action === "abandon") invalid("action abandonment");
      break;
    case "refused":
      if ((action !== "park-abort" && action !== "restore-abort") || v.code !== coldStorageErrors.abortTooLate.code) invalid("abort refusal");
      break;
    case "pending":
      if (v.code !== null) invalid("pending action");
      break;
    default:
      if (action === "abandon" || v.code === coldStorageErrors.abortTooLate.code ||
          !validFailure(v.phase, v.state, v.code)) invalid("action progress");
  }
  return v as unknown as ColdActionStatus;
}
