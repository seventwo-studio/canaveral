import { capabilityAction, offeredCapabilities, type CapabilityOffer } from "../protocol/capabilities/host-offer.ts";
import { ServiceError } from "../errors.ts";
import { capabilityUnsupported } from "../protocol/capabilities/errors.ts";
import { parseTarget } from "../protocol/capabilities/target.ts";
import type { TargetRef } from "../protocol/capabilities/target.ts";
import type { CapabilityName } from "../protocol/capabilities/names.ts";
import type { SessionCapability } from "../protocol/session-protocol.ts";

export type SessionSelection = SessionCapability | "transfer";
export interface TargetRoute {
  target: TargetRef;
  capability: CapabilityName | "capabilities" | "operations";
  operation: string;
  session?: SessionSelection;
  transferMode?: "steps";
}
export interface TargetPath {
  target: TargetRef;
  segments: string[];
}

export function targetPath(path: string): TargetPath | undefined {
  const [, version, collection, segment, ...segments] = path.split("/");
  if (version !== "v1" || collection !== "targets") return undefined;
  return { target: parseTarget(segment), segments };
}

const queued = {
  files: { list: "list-files", read: "pull", write: "push" },
  commands: { run: "shell" },
  display: { screenshot: "screenshot" },
  input: { tap: "tap", swipe: "swipe", text: "text", key: "key", rotate: "rotate", location: "location" },
  accessibility: { tree: "accessibility", raw: "hierarchy", act: "accessibility-action" },
  apps: { list: "apps", launch: "launch", terminate: "terminate", uninstall: "uninstall", "open-url": "open-url",
    permission: "permission", logs: "logs", install: "install", "inspect-install": "inspect-install" },
} satisfies Partial<Record<CapabilityName, Record<string, string>>>;

function queuedAction(capability: string, operation: string): string | undefined {
  if (!Object.hasOwn(queued, capability)) return undefined;
  const actions: Record<string, string> = queued[capability as keyof typeof queued];
  return Object.hasOwn(actions, operation) ? actions[operation] : undefined;
}

function legacyBase(target: TargetRef): string {
  return target.kind === "machine" ? `/v1/machines/${target.machineId}` : `/v1/leases/${target.leaseId}`;
}

function family(target: TargetRef, capability: string, operation: string): { path: string; session?: SessionSelection } | undefined {
  if (operation === "sessions") {
    if (capability === "terminal") return target.kind === "machine" ? { path: "terminal-sessions" } : { path: "sessions", session: "pty" };
    if (capability === "display") return target.kind === "machine" ? { path: "display-sessions" } : { path: "sessions", session: "display" };
  }
  if (capability === "display" && operation === "live") return { path: "live-views" };
  if (capability === "display" && operation === "recordings") return { path: "video-sessions" };
  if (target.kind === "lease" && capability === "network" && operation === "tunnels") return { path: "tunnels" };
  return undefined;
}

export function targetUpgrade({ target, segments }: TargetPath): { path: string; route: TargetRoute } {
  const [capability = "", operation = "", id, generation, ...rest] = segments;
  const transfer = target.kind === "lease" && capability === "files" && operation === "transfers";
  const selected = transfer ? { path: "sessions", session: "transfer" as const } : family(target, capability, operation);
  if (!selected || !id || !generation || rest.length) throw new ServiceError("Invalid session attachment path.", 400);
  return { path: `${legacyBase(target)}/${selected.path}/${id}/${generation}`,
    route: { target, capability: capability as CapabilityName, operation, ...(selected.session ? { session: selected.session } : {}) } };
}

export const upgradeTargets = new WeakMap<object, TargetRoute>();

export function matchesSession(expected: SessionSelection | undefined, actual: SessionCapability): boolean {
  return expected === undefined || expected === actual || expected === "transfer" && (actual === "upload" || actual === "download");
}

function withMember(target: TargetRef, body: Record<string, unknown>): Record<string, unknown> {
  if (target.kind === "machine") return body;
  if (Object.hasOwn(body, "member")) throw new ServiceError("Specify the member in the target.", 400);
  return { ...body, member: target.member };
}

const coldActions = new Set(["park", "restore", "delete-parked", "park-abort", "restore-abort", "abandon"]);
const installUuid = /^[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}$/i;

export function translateTarget(parsed: TargetPath, method: string, body: Record<string, unknown>, original: string) {
  const { target, segments } = parsed;
  const [capability = "", operation = "", ...rest] = segments;
  const base = legacyBase(target);
  const post = method === "POST";
  const create = post && rest.length === 0;
  const route: TargetRoute = { target, capability: capability as TargetRoute["capability"], operation };
  const use = (path: string, value = body) => ({ path, body: value, route });

  if (capability === "operations" && !post && operation && rest.length === 0) {
    return use(target.kind === "machine" ? `/v1/operations/${operation}` : `${base}/operations/${operation}`);
  }
  if (target.kind === "machine" && capability === "lifecycle" && create) {
    if (operation === "start" || operation === "stop") {
      if (Object.keys(body).length) throw new ServiceError("Expected an empty object.", 400);
      return use(`${base}/desired`, { state: operation === "start" ? "running" : "stopped" });
    }
    if (operation === "delete" || operation === "power-off") return use(`${base}/${operation}`);
    if (coldActions.has(operation)) return use(`${base}/cold-storage/${operation === "delete-parked" ? "delete" : operation}`);
  }

  const selected = family(target, capability, operation);
  if (selected) {
    if (selected.session) route.session = selected.session;
    const value = create ? withMember(target, selected.session ? { ...body, capability: selected.session } : body) : body;
    return use([base, selected.path, ...rest].join("/"), value);
  }

  if (target.kind === "lease" && capability === "files" && operation === "transfers") {
    if (create && body.mode === "stream") {
      const { id, direction, mode, ...extra } = body;
      route.session = "transfer";
      // Route unknown fields through the legacy session validator without
      // letting them override the selected capability or target member.
      const session = { id, capability: direction, ...(Object.keys(extra).length ? { transferDetails: extra } : {}) };
      return use(`${base}/sessions`, withMember(target, session));
    }
    const { mode, ...intent } = body;
    if (mode !== undefined && mode !== "steps") throw new ServiceError("Unknown transfer mode.", 400);
    if (mode === "steps") route.transferMode = mode;
    return use([base, "transfers", ...rest].join("/"), create ? withMember(target, intent) : body);
  }

  if (capability === "apps" && operation === "artifacts") {
    const prefix = target.kind === "machine" && rest.length ? "/v1" : base;
    return use([prefix, "app-artifacts", ...rest].join("/"), create ? withMember(target, body) : body);
  }

  const action = create && queuedAction(capability, operation);
  if (action) {
    const { id, ...args } = body;
    const legacy = action === "install" && typeof args.artifact === "string" && installUuid.test(args.artifact) ? "install-uploaded" : action;
    return use(`${base}/operations`, withMember(target, { id, action: legacy, arguments: args }));
  }

  // The target module owns descriptor reads and unsupported operations.
  return use(original);
}

export function rejectTargetOperation(image: Record<string, unknown>, action: string, lease: boolean, args: Record<string, unknown>, offers?: CapabilityOffer[]): void {
  const { os, mode, guestAccess } = image;
  const mobile = os === "android" || os === "ios";
  const graphicalGuest = guestAccess === true && mode !== "headless";
  const offered = offeredCapabilities(offers, image, lease);
  const operation = capabilityAction(action);
  if (offered && (!operation || !(offered[operation[0]]?.operations as readonly string[] | undefined)?.includes(operation[1]))) {
    throw capabilityUnsupported();
  }
  const unsupported = (() => {
    switch (action) {
      case "list-files": return os !== "ios" && !(guestAccess === true && (os === "linux" || os === "macos" && !offered)) && !(os === "android" && offered?.files?.paths === "absolute");
      case "pull": return os !== "ios" && !(guestAccess === true && os === "linux");
      case "push": return os !== "ios" && !(guestAccess === true && os === "linux") && !(os === "android" && offered?.files?.paths === "absolute");
      case "shell": return os !== "android";
      case "tap": case "swipe": case "text": case "key": case "rotate": case "location": case "hierarchy": return !mobile;
      case "screenshot": case "accessibility-action": return !mobile && !(graphicalGuest && os === "linux");
      case "accessibility": return !mobile && !(graphicalGuest && (os === "linux" || os === "macos"));
      case "permission": return !mobile || lease && os === "ios";
      default: return !mobile;
    }
  })();
  if (unsupported) throw capabilityUnsupported();
  if (["list-files", "pull", "push"].includes(action) && (os === "ios") !== Object.hasOwn(args, "app")) {
    throw new ServiceError("Only iOS file operations require an app container.", 400);
  }
}
