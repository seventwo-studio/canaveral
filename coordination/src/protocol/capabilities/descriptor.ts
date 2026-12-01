import { ServiceError, object } from "../../errors.ts";
import { MAX_BINARY_BYTES, MAX_INSPECTION_BYTES, MAX_INSPECTION_NODES } from "../session-protocol.ts";
import { GUEST_CHUNK, WIRE_CHUNK, jsonBytes } from "../transfers.ts";
import { MAX_RESULT } from "../device-operations.ts";
import { CAPABILITY_NAMES } from "./names.ts";
import type { CapabilityName } from "./names.ts";
import { formatTarget, parseTarget } from "./target.ts";
import type { TargetKind } from "./target.ts";
import type { PathNamespace } from "./pinned-path.ts";

export const CAPABILITY_OPERATIONS = {
  files: ["list", "read", "write", "transfer", "stat", "delete"],
  terminal: ["open"],
  commands: ["run", "cancel"],
  display: ["screenshot", "view", "live", "record"],
  input: ["tap", "swipe", "text", "key", "rotate", "location"],
  accessibility: ["tree", "raw", "act"],
  apps: ["list", "upload", "install", "inspect-install", "launch", "terminate", "uninstall", "open-url", "permission", "logs"],
  network: ["tunnel", "list"],
  lifecycle: ["start", "stop", "power-off", "delete", "park", "restore", "park-abort", "restore-abort", "delete-parked", "abandon", "snapshot"],
} as const satisfies Record<CapabilityName, readonly string[]>;

export type CapabilityOperation<Name extends CapabilityName> = typeof CAPABILITY_OPERATIONS[Name][number];

interface NumericLimits {
  files: Record<"listEntries" | "listBytes" | "readBytes" | "writeBytes" | "transferChunkBytes" | "transferBytes", number>;
  terminal: Record<"textCharacters" | "dimensionMax" | "binaryMessageBytes" | "idleSeconds" | "lifetimeSeconds" | "reconnectSeconds" | "sessionsPerTarget" | "sessionsPerHost" | "sessionsPerCredential" | "sessionsPerOwnerHost", number>;
  commands: Record<"argvBytes" | "captureBytes" | "timeoutMs" | "startBeforeSeconds" | "lane", number> & { reportsExitStatus: 0 | 1 };
  display: Record<"viewsPerTarget" | "viewsPerHost" | "viewsPerCredential" | "viewsPerOwnerHost" | "livePerTarget" | "livePerHost" | "livePerCredential" | "recordPerHost" | "liveTtlSeconds" | "liveEpochSeconds" | "recordSeconds" | "frameBytes", number>;
  input: never;
  accessibility: Record<"snapshotBytes" | "nodes" | "depth", number>;
  apps: Record<"chunkBytes" | "controllerArtifactBytes" | "controllerArtifacts" | "applicationArtifactBytes" | "leaseArtifacts" | "installExpirySeconds", number>;
  network: Record<"devicePort" | "idleSeconds" | "tunnelsPerTarget", number>;
  lifecycle: never;
}

export interface CapabilityLimits {
  files: Partial<NumericLimits["files"]> & { transferModes?: readonly ("steps" | "stream")[] };
  terminal: Partial<NumericLimits["terminal"]>;
  commands: Partial<NumericLimits["commands"]>;
  display: Partial<NumericLimits["display"]> & { encodings?: readonly ("raw" | "desktopSize" | "tightPng")[] };
  input: { coordinateSpace?: "screen-pixels" | "screen-points" };
  accessibility: Partial<NumericLimits["accessibility"]>;
  apps: Partial<NumericLimits["apps"]>;
  network: Partial<NumericLimits["network"]>;
  lifecycle: Record<string, never>;
}

export type CapabilityDescriptor<Name extends CapabilityName> = {
  version: 1;
  ready: boolean;
  operations: readonly CapabilityOperation<Name>[];
  limits: Readonly<CapabilityLimits[Name]>;
  extensions?: Readonly<Record<`${string}.${string}`, unknown>>;
} & (Name extends "files" ? { paths: PathNamespace } : object);

export interface TargetDescriptor {
  target: string;
  kind: TargetKind;
  platform: { os: string; mode: string; arch: string };
  isolation?: string;
  state: "ready" | "starting" | "stopped" | "unknown" | "ended";
  capabilities: { [Name in CapabilityName]?: CapabilityDescriptor<Name> };
}

type LimitRule = number | readonly string[];
const limits: Record<CapabilityName, Record<string, LimitRule>> = {
  files: { listEntries: 2000, listBytes: MAX_RESULT, readBytes: 4 * 1048576, writeBytes: GUEST_CHUNK,
    transferChunkBytes: Math.min(MAX_BINARY_BYTES, WIRE_CHUNK), transferBytes: Number.MAX_SAFE_INTEGER,
    transferModes: ["steps", "stream"] },
  terminal: { textCharacters: 16000, dimensionMax: 500, binaryMessageBytes: MAX_BINARY_BYTES, idleSeconds: 300,
    lifetimeSeconds: 3600, reconnectSeconds: 30, sessionsPerTarget: 8, sessionsPerHost: 16, sessionsPerCredential: 8, sessionsPerOwnerHost: 8 },
  commands: { argvBytes: 65536, captureBytes: 4 * 1048576, timeoutMs: 1800000, startBeforeSeconds: 120, lane: 32, reportsExitStatus: 1 },
  display: { viewsPerTarget: 4, viewsPerHost: 16, viewsPerCredential: 8, viewsPerOwnerHost: 8,
    livePerTarget: 4, livePerHost: 16, livePerCredential: 8, recordPerHost: 4, liveTtlSeconds: 120,
    liveEpochSeconds: 180, recordSeconds: 180, frameBytes: 64 * 1048576, encodings: ["raw", "desktopSize", "tightPng"] },
  input: { coordinateSpace: ["screen-pixels", "screen-points"] },
  accessibility: { snapshotBytes: MAX_INSPECTION_BYTES, nodes: MAX_INSPECTION_NODES, depth: 30 },
  apps: { chunkBytes: GUEST_CHUNK, controllerArtifactBytes: 8 * 2 ** 30, controllerArtifacts: 128, applicationArtifactBytes: 2 * 2 ** 30, leaseArtifacts: 4, installExpirySeconds: 1800 },
  network: { devicePort: 65535, idleSeconds: 3600, tunnelsPerTarget: 8 },
  lifecycle: {},
};

function invalid(field: string): never { throw new ServiceError(`Invalid capability descriptor ${field}.`, 400); }

function descriptorObject(value: unknown): Record<string, unknown> {
  const record = object(value);
  const prototype: unknown = Object.getPrototypeOf(record);
  if (prototype !== Object.prototype && prototype !== null) invalid("object");
  return record;
}

function fields(value: unknown, required: readonly string[], optional: readonly string[] = []): Record<string, unknown> {
  const record = descriptorObject(value);
  if (required.some(key => !Object.hasOwn(record, key)) ||
      Object.keys(record).some(key => !required.includes(key) && !optional.includes(key))) invalid("fields");
  return record;
}

function oneOf(value: unknown, choices: readonly string[]): boolean {
  return typeof value === "string" && choices.includes(value);
}

function distinctOptions(value: unknown, choices: readonly string[]): boolean {
  return Array.isArray(value) && value.length <= choices.length && new Set(value).size === value.length &&
    [...value].every(item => oneOf(item, choices));
}

export function validateCapabilityDescriptor<Name extends CapabilityName>(name: Name, value: unknown): CapabilityDescriptor<Name> {
  if (!CAPABILITY_NAMES.includes(name)) invalid("name");
  const required = ["version", "ready", "operations", "limits"];
  if (name === "files") required.push("paths");
  const descriptor = fields(value, required, ["extensions"]);
  if (descriptor.version !== 1 || typeof descriptor.ready !== "boolean" ||
      !distinctOptions(descriptor.operations, CAPABILITY_OPERATIONS[name])) invalid("version, readiness or operations");
  if (name === "files" && !oneOf(descriptor.paths, ["absolute", "container", "workspace"])) invalid("path namespace");
  for (const [key, limit] of Object.entries(descriptorObject(descriptor.limits))) {
    const rules = limits[name];
    const rule = Object.hasOwn(rules, key) ? rules[key] : undefined;
    const valid = typeof rule === "number"
      ? typeof limit === "number" && Number.isSafeInteger(limit) && limit >= 0 && limit <= rule
      : rule !== undefined && (key === "coordinateSpace" ? oneOf(limit, rule) : distinctOptions(limit, rule));
    if (!valid) invalid("limits");
  }
  if (Object.hasOwn(descriptor, "extensions")) {
    const extensions = descriptorObject(descriptor.extensions);
    if (Object.keys(extensions).some(key => !/^[A-Za-z][A-Za-z0-9_-]*(\.[A-Za-z][A-Za-z0-9_-]*)+$/.test(key) || /\s/.test(key))) {
      invalid("extension namespace");
    }
    jsonBytes(extensions, MAX_RESULT);
  }
  return descriptor as CapabilityDescriptor<Name>;
}

export function validateTargetDescriptor(value: unknown): TargetDescriptor {
  const descriptor = fields(value, ["target", "kind", "platform", "state", "capabilities"], ["isolation"]);
  const target = parseTarget(descriptor.target);
  if (descriptor.kind !== target.kind || descriptor.target !== formatTarget(target)) invalid("target");
  if (!oneOf(descriptor.state, ["ready", "starting", "stopped", "unknown", "ended"])) invalid("state");
  const { os, mode, arch } = fields(descriptor.platform, ["os", "mode", "arch"]);
  if (!oneOf(os, ["linux", "macos", "windows", "android", "ios"]) ||
      !oneOf(mode, ["headless", "desktop", "device"]) || !oneOf(arch, ["arm64", "amd64"]) ||
      (mode === "device") !== oneOf(os, ["android", "ios"])) invalid("platform");
  if (Object.hasOwn(descriptor, "isolation") &&
      (typeof descriptor.isolation !== "string" || !/^[a-z][a-z0-9-]{0,63}$/.test(descriptor.isolation) || /\s/.test(descriptor.isolation))) invalid("isolation");
  for (const [name, capability] of Object.entries(descriptorObject(descriptor.capabilities))) {
    if (!CAPABILITY_NAMES.includes(name as CapabilityName) || (name === "lifecycle" && target.kind === "lease")) invalid("capability name");
    validateCapabilityDescriptor(name as CapabilityName, capability);
  }
  return descriptor as unknown as TargetDescriptor;
}
