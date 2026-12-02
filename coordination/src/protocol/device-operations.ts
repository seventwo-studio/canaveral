/** Device operation contract shared by the controller, hosts and consumers. */
import { ServiceError, object } from "../errors.ts";
import { decodeData, uuid } from "./transfers.ts";

export const MAX_RESULT = 6 * 1048576;
export const TERMINAL = ["succeeded", "failed", "unknown"] as const;
export type OperationState = typeof TERMINAL[number];
export interface OperationRequest { id: string; action: string; arguments: Record<string, unknown> }
export interface OperationAssignment extends OperationRequest { machineId: string; expiresAt: number; leaseId?: string; capabilityDispatch?: { provenance: "unified"; member?: string } }
export interface OperationReport { state: OperationState; result: unknown }
export interface OperationReceipt { id: string; machineId: string; hostId: string; state: string; updatedAt: number; result?: unknown }

const fields: Record<string, readonly string[]> = {
  screenshot: [], hierarchy: [], apps: [], logs: [], accessibility: [],
  tap: ["x", "y"], swipe: ["x", "y", "toX", "toY", "durationMs"], text: ["text"], key: ["key"],
  install: ["artifact"], 'install-uploaded': ['artifact'], 'inspect-install': ['operation', 'artifact'], uninstall: ["app"], launch: ["app"], terminate: ["app"], "open-url": ["url"],
  location: ["latitude", "longitude"], push: ["path", "data"], pull: ["path"], shell: ["argv"],
  permission: ["app", "permission", "state"], rotate: ["orientation"],
  "accessibility-action": ["snapshotId", "nodeId", "nativeAction"], "list-files": ["path"],
  "shell-open": ["session"], "shell-read": ["session", "offset"], "shell-write": ["session", "text"],
  "shell-close": ["session"], "shell-resize": ["session", "rows", "cols"],
};
function string(value: unknown, label: string, maximum = 4096): string {
  if (typeof value !== "string" || !value.trim() || value.length > maximum || value.includes("\0") || value.startsWith("-")) {
    throw new ServiceError(`Invalid ${label}.`, 400);
  }
  return value;
}
function integer(value: unknown, label: string, min: number, max: number): number {
  if (typeof value !== "number" || !Number.isSafeInteger(value) || value < min || value > max) throw new ServiceError(`Invalid ${label}.`, 400);
  return value;
}
export function deviceDefinition(value: unknown, system: string, arch: string): Record<string, string> {
  if (!["android", "ios"].includes(system) || !["arm64", "amd64"].includes(arch)) throw new ServiceError("Unsupported device platform or architecture.", 400);
  const input = object(value), keys = system === "android" ? ["systemImage", "profile"] : ["runtime", "deviceType"];
  if (Object.keys(input).length !== keys.length || keys.some(key => !Object.hasOwn(input, key))) throw new ServiceError("Invalid device definition.", 400);
  const result: Record<string, string> = {};
  for (const key of keys) {
    const val = string(input[key], key, 200);
    if (!/^[A-Za-z0-9_.;:-]+$/.test(val)) throw new ServiceError("Invalid SDK runtime or device profile identifier.", 400);
    result[key] = val;
  }
  if (system === "android") {
    const abi = arch === "arm64" ? "arm64-v8a" : "x86_64";
    if (!new RegExp(`^system-images;android-[0-9]+;[A-Za-z0-9_-]+;${abi}$`).test(result.systemImage!)) throw new ServiceError("Android system image must match the template architecture.", 400);
  } else if (!result.runtime!.startsWith("com.apple.CoreSimulator.SimRuntime.iOS-") || !result.deviceType!.startsWith("com.apple.CoreSimulator.SimDeviceType.")) {
    throw new ServiceError("Use full iOS runtime and simulator device-type identifiers.", 400);
  }
  return result;
}

export function operationRequest(value: unknown): OperationRequest {
  const input = object(value), action = input.action;
  if (Object.keys(input).some(key => !["id", "action", "arguments"].includes(key))) throw new ServiceError("Invalid device operation.", 400);
  if (typeof action !== "string" || !Object.hasOwn(fields, action)) throw new ServiceError("Unsupported device action.", 400);
  const args = input.arguments === undefined ? {} : object(input.arguments), required = fields[action]!;
  const optional = ["push", "pull", "list-files"].includes(action) ? ["app"] : [];
  if (required.some(key => !Object.hasOwn(args, key)) || Object.keys(args).some(key => !required.includes(key) && !optional.includes(key))) throw new ServiceError(`Invalid arguments for ${action}.`, 400);
  const result: Record<string, unknown> = {};
  for (const [key, val] of Object.entries(args)) {
    if (key === "session") result[key] = uuid(val);
    else if (key === "offset") result[key] = integer(val, "shell offset", 0, Number.MAX_SAFE_INTEGER);
    else if (["rows", "cols"].includes(key)) result[key] = integer(val, key, 1, 500);
    else if (["x", "y", "toX", "toY"].includes(key)) result[key] = integer(val, key, 0, 32768);
    else if (key === "durationMs") result[key] = integer(val, "swipe duration", 1, 10000);
    else if (["latitude", "longitude"].includes(key)) {
      if (typeof val !== "number" || !Number.isFinite(val) || Math.abs(val) > (key === "latitude" ? 90 : 180)) throw new ServiceError("Invalid geographic coordinate.", 400);
      result[key] = val;
    } else if (key === "data") { decodeData(val); result[key] = val; }
    else if (key === "argv") {
      if (!Array.isArray(val) || val.length < 1 || val.length > 100 || val.some(item => typeof item !== "string" || item.includes("\0") || item.length > 4096)) throw new ServiceError("Shell requires a bounded guest argument list.", 400);
      string(val[0], "guest executable"); result[key] = [...val];
    } else if (key === "text") {
      if (typeof val !== "string" || val.includes("\0") || val.length > 16000) throw new ServiceError("Invalid input text.", 400);
      result[key] = val;
    } else result[key] = string(val, key);
  }
  if ("app" in args && !/^[A-Za-z0-9_][A-Za-z0-9_.]*(?:\/[A-Za-z0-9_.$]+)?$/.test(args.app as string)) throw new ServiceError("Invalid app identifier or Android component.", 400);
  if (action === "permission" && !["grant", "revoke", "reset"].includes(args.state as string)) throw new ServiceError("Invalid permission state.", 400);
  if (action === "rotate" && !["PORTRAIT", "PORTRAIT_UPSIDE_DOWN", "LANDSCAPE_LEFT", "LANDSCAPE_RIGHT"].includes(args.orientation as string)) throw new ServiceError("Invalid device orientation.", 400);
  if (action === 'install-uploaded') result.artifact = uuid(args.artifact);
  if (action === 'inspect-install') { result.operation = uuid(args.operation); result.artifact = uuid(args.artifact); }
  return { id: uuid(input.id), action, arguments: result };
}
