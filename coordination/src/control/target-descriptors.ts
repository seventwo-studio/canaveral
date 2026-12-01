import { offeredCapabilities } from "../protocol/capabilities/host-offer.ts";
import type { DatabaseSync } from "node:sqlite";
import { object, ServiceError } from "../errors.ts";
import type { SqliteStore } from "../sqlite.ts";
import { validateTargetDescriptor } from "../protocol/capabilities/descriptor.ts";
import type { CapabilityDescriptor, CapabilityLimits, CapabilityOperation, TargetDescriptor } from "../protocol/capabilities/descriptor.ts";
import { capabilityUnsupported } from "../protocol/capabilities/errors.ts";
import type { CapabilityName } from "../protocol/capabilities/names.ts";
import { formatTarget } from "../protocol/capabilities/target.ts";
import type { TargetRef } from "../protocol/capabilities/target.ts";
import { MAX_BINARY_BYTES, MAX_INSPECTION_BYTES, MAX_INSPECTION_NODES } from "../protocol/session-protocol.ts";
import { offersTerminal } from "../protocol/terminal-capability.ts";
import { GUEST_CHUNK } from "../protocol/transfers.ts";
import { requireScope } from "./contracts.ts";
import type { ControlModule, ControlRequest } from "./contracts.ts";
import { ACTIVE, capabilities, legacyLeaseAccess, legacyLeaseView, legacySessionLease } from "./leases.ts";
import type { LegacyLeases } from "./leases.ts";
import { captureRecoveryBlocked } from "./capture-recovery.ts";
import { hostAdmissionClosed } from "./maintenance.ts";
import { offersMobileDisplay, persistedOffer, visibleMachine } from "./machines.ts";
import type { MachineStore } from "./machines.ts";
import { pendingBaselineSave, poolDevice } from "./pool-ledger.ts";
import { isDeleted, leaseOwned } from "./lifecycle.ts";
import type { SessionModule } from "./sessions.ts";

const missing = () => new ServiceError("Unknown target.", 404);
const terminalLimits = { textCharacters: 16000, dimensionMax: 500, binaryMessageBytes: MAX_BINARY_BYTES };
const appLimits = { chunkBytes: GUEST_CHUNK, controllerArtifactBytes: 8 * 2 ** 30, controllerArtifacts: 128, installExpirySeconds: 1800 };

function descriptor<Name extends Exclude<CapabilityName, "files">>(
  _name: Name, ready: boolean, operations: readonly CapabilityOperation<Name>[], limits: CapabilityLimits[Name],
) {
  return { version: 1 as const, ready, operations, limits };
}

function state(runtime: unknown, ready: boolean): TargetDescriptor["state"] {
  if (runtime === "unknown") return "unknown";
  if (runtime === "stopped") return "stopped";
  return ready ? "ready" : "starting";
}

function targetDescriptor(target: TargetRef, image: Record<string, unknown>, state: TargetDescriptor["state"]): TargetDescriptor {
  return { target: formatTarget(target), kind: target.kind, platform: { os: String(image.os), mode: String(image.mode), arch: String(image.arch) },
    ...(image.os === "ios" ? { isolation: "shared-host" } : {}), state, capabilities: {} };
}

export function runtimeCapabilities(result: TargetDescriptor, image: Record<string, unknown>, offer: Record<string, unknown>,
  ready: boolean, owner: boolean, capture: boolean, tunnelLimit: number): void {
  const { os } = image;
  const lease = result.kind === "lease";
  const mobile = os === "ios" || os === "android";
  const caps = capabilities(image);
  const supported = result.capabilities;
  const offered = offeredCapabilities(offer.capabilityAdapters as Parameters<typeof offeredCapabilities>[0], image, lease);
  if (os === "android" && caps.files && offered?.files?.paths === "absolute") {
    const operations = (["list", "write"] as const).filter(operation => offered.files?.operations.includes(operation));
    if (operations.length) supported.files = { version: 1, ready, operations, paths: "absolute",
      limits: { ...(operations.includes("list") ? { listEntries: 2000, listBytes: 6 * 1048576 } : {}),
        ...(operations.includes("write") ? { writeBytes: GUEST_CHUNK } : {}) } };
  }
  if (caps.files && os !== "android" && os !== "windows") {
    const operations: CapabilityOperation<"files">[] = os === "macos" ? ["list"] : ["list", "read", "write"];
    if (lease) operations.push("transfer");
    supported.files = { version: 1, ready, operations, paths: os === "ios" ? "container" : "absolute",
      limits: { listEntries: 2000, listBytes: 6 * 1048576,
        ...(os !== "macos" ? { writeBytes: GUEST_CHUNK, readBytes: 4 * 1048576 } : {}),
        ...(lease ? { transferChunkBytes: MAX_BINARY_BYTES, transferModes: ["stream"] } : {}) },
      ...(os === "ios" ? { extensions: { "ios.appContainer": true } } : {}) };
  }
  if (caps.pty && os !== "windows" && (lease || owner && offersTerminal(JSON.stringify(offer.remoteTerminal), image))) {
    supported.terminal = descriptor("terminal", ready, ["open"], { ...terminalLimits, ...(lease ? {} : {
      idleSeconds: 300, lifetimeSeconds: 3600, reconnectSeconds: 30, sessionsPerTarget: 4,
      sessionsPerHost: 16, sessionsPerCredential: 8, sessionsPerOwnerHost: 8,
    }) });
  }
  // The generic Linux guest service has no bounded shell action.
  if (os === "android") supported.commands = descriptor("commands", ready, ["run"], {
    captureBytes: 4 * 1048576, startBeforeSeconds: 120, lane: 32, reportsExitStatus: 0,
  });

  const display: CapabilityOperation<"display">[] = [];
  if (caps.screenshot && (mobile || os === "linux")) display.push("screenshot");
  if (os !== "windows" && (lease ? caps.displayStream
    : owner && (image.mode === "desktop" || offersMobileDisplay(JSON.stringify(offer.mobileDisplay), image)))) display.push("view");
  if (capture && mobile && (lease ? os === "android" : owner)) display.push("live", "record");
  if (display.length) supported.display = descriptor("display", ready, display, {
    ...(display.includes("view") ? { viewsPerTarget: 4, viewsPerHost: 16, viewsPerCredential: 8, viewsPerOwnerHost: 8,
      frameBytes: 64 * 1048576, encodings: ["raw", "desktopSize"] } : {}),
    ...(display.includes("live") ? { livePerTarget: 4, livePerHost: 16, livePerCredential: 8,
      liveTtlSeconds: 120, liveEpochSeconds: 180, recordPerHost: 4, recordSeconds: 180 } : {}),
  });

  if (mobile) supported.input = descriptor("input", ready, ["tap", "swipe", "text", "key", "rotate", "location"],
    { coordinateSpace: os === "ios" ? "screen-points" : "screen-pixels" });
  if (caps.hierarchy && (mobile || os === "linux" || os === "macos")) {
    const accessibility = descriptor("accessibility", ready, mobile ? ["tree", "raw", "act"] : os === "linux" ? ["tree", "act"] : ["tree"],
      { snapshotBytes: MAX_INSPECTION_BYTES, nodes: MAX_INSPECTION_NODES, depth: 30 });
    supported.accessibility = { ...accessibility, ...(mobile ? { extensions: { "native.hierarchy": true } } : {}) };
  }
  if (mobile) supported.apps = descriptor("apps", ready, ["list", "upload", "install", "launch", "terminate", "uninstall", "open-url", "logs",
    ...(lease ? [] : ["inspect-install" as const]), ...(!lease || os === "android" ? ["permission" as const] : [])],
  { ...appLimits, ...(lease ? { applicationArtifactBytes: 2 * 2 ** 30, leaseArtifacts: 4 } : {}) });
  if (lease && os === "android" && offer.leaseTunnelProtocol === 1 && tunnelLimit > 0) supported.network =
    descriptor("network", ready, ["tunnel", "list"], { devicePort: 65535, idleSeconds: 3600, tunnelsPerTarget: tunnelLimit });

  if (offered) {
    for (const name of Object.keys(supported) as CapabilityName[]) {
      const current = supported[name]!;
      const bound = offered[name];
      // The controller owns upload admission and tunnel views, while the host
      // must bind the native installation and tunnel effects.
      const controllerOwned = (operation: string) => name === "apps" && operation === "upload" && offered.apps?.operations.includes("install") ||
        name === "network" && operation === "list" && offered.network?.operations.includes("tunnel");
      const operations = current.operations.filter(operation => controllerOwned(operation) ||
        (bound?.operations as readonly string[] | undefined)?.includes(operation));
      if (!operations.length) { delete supported[name]; continue; }
      const limits = { ...current.limits } as Record<string, unknown>;
      for (const [key, limit] of Object.entries(bound?.limits ?? {})) {
        const previous = limits[key];
        if (typeof previous === "number" && typeof limit === "number") limits[key] = Math.min(previous, limit);
        if (Array.isArray(previous) && Array.isArray(limit)) limits[key] = previous.filter(value => limit.includes(value));
      }
      Object.assign(current, { operations, limits, ready: current.ready && (bound?.ready ?? true) });
    }
  }
}

function machineDescriptor(db: DatabaseSync, machines: MachineStore, request: ControlRequest, target: Extract<TargetRef, { kind: "machine" }>) {
  requireScope(request, "read");
  const row = visibleMachine(db, request, target.machineId);
  if (isDeleted(db, target.machineId)) throw missing();
  const host = db.prepare("SELECT * FROM hosts WHERE id=?").get(row.host!);
  const offer = persistedOffer(host?.offer);
  const online = !!offer && machines.store.clock() - Number(host?.seen) < machines.leaseSeconds;
  const view = machines.machine(db, row, online);
  const image = object(view.template);
  const assigned = !leaseOwned(db, target.machineId) && !poolDevice(db, target.machineId);
  const result = targetDescriptor(target, image, state(view.observed, view.ready));
  const ready = view.ready && row.desired === "running" && !!host?.enabled && !pendingBaselineSave(db, target.machineId) && !hostAdmissionClosed(db, String(row.host)).closed;
  if (assigned) runtimeCapabilities(result, image, offer ?? {}, ready, typeof row.owner === "string", !!offer && !captureRecoveryBlocked(db, String(row.host)), 0);
  if (assigned) {
    const operations: CapabilityOperation<"lifecycle">[] = ["start", "stop"];
    const apple = (offer?.provider === "apple" || offer?.provider === "macos") && ["linux", "macos"].includes(String(image.os));
    if (apple) operations.push("power-off");
    const mobileRuntime = image.mode === "device" && (offer?.provider === image.os ||
      (offer?.provider === "macos" || offer?.provider === "linux" && image.os === "android") && offer.runtimes?.includes(image.os));
    if (apple || mobileRuntime) operations.push("delete");
    if (view.capabilities.park || view.coldStorage) operations.push("park", "restore", "delete-parked", "park-abort", "restore-abort", "abandon");
    result.capabilities.lifecycle = descriptor("lifecycle", online, operations, {});
  }
  return result;
}

function genericDescriptor(db: DatabaseSync, store: SqliteStore, request: ControlRequest, target: Extract<TargetRef, { kind: "lease" }>) {
  const lease = legacyLeaseAccess(db, target.leaseId, request.token);
  const now = store.clock();
  const member = legacyLeaseView(db, lease, now).members.find(candidate => candidate.name === target.member);
  if (!member) throw missing();
  const row = db.prepare("SELECT m.*,h.offer,h.enabled FROM machines m JOIN hosts h ON h.id=m.host WHERE m.id=?").get(member.machineId);
  if (!row) throw missing();
  const image = object(JSON.parse(String(row.template)));
  const ended = !ACTIVE.includes(lease.state) || now >= lease.expires;
  const result = targetDescriptor(target, image, ended ? "ended" : state(member.state, member.ready));
  const offer = persistedOffer(row.offer);
  const spec = db.prepare("SELECT specification FROM consumers WHERE id=?").get(lease.consumer);
  const policy = spec ? object(JSON.parse(String(spec.specification))) : {};
  const tunnelLimit = Number((policy.limits as Record<string, unknown> | undefined)?.tunnelsPerLease ?? 0);
  runtimeCapabilities(result, image, offer ?? {}, !ended && lease.state === "ready" && member.ready && !!row.enabled &&
    row.desired === "running" && !hostAdmissionClosed(db, String(row.host)).closed, false, !!offer && !captureRecoveryBlocked(db, String(row.host)), tunnelLimit);
  return result;
}

function linuxDescriptor(store: SqliteStore, leases: LegacyLeases, request: ControlRequest, target: Extract<TargetRef, { kind: "lease" }>) {
  const view = object(leases.linux.inspect(request.token, target.leaseId));
  if (target.member !== "primary") throw missing();
  return store.transaction(db => {
    const row = db.prepare("SELECT arch,workspace_version FROM linux_leases WHERE id=?").get(target.leaseId);
    if (!row) throw missing();
    const assignment = db.prepare("SELECT report,closed FROM linux_lease_assignments WHERE lease=?").get(target.leaseId);
    const report = assignment?.report ? JSON.parse(String(assignment.report)) as unknown[] : [];
    const ended = !ACTIVE.includes(String(view.state));
    const result = targetDescriptor(target, { os: "linux", mode: "headless", arch: row.arch },
      ended ? "ended" : state(view.runtimeState, view.state === "ready" && view.runtimeState === "running"));
    const caps = object(view.capabilities);
    const ready = !ended && view.state === "ready" && view.runtimeState === "running" && assignment?.closed === 0;
    if (caps.command) result.capabilities.commands = descriptor("commands", ready && report[6] === true, ["run"], {
      argvBytes: 65536, captureBytes: 262144, ...(row.workspace_version === 1 ? { timeoutMs: 1800000 } : {}),
      startBeforeSeconds: 120, lane: 1, reportsExitStatus: 1,
    });
    // AccessSessions requires the legacy readiness tuple for PTY admission.
    if (caps.pty) result.capabilities.terminal = descriptor("terminal", ready && report.length === 14 && report[7] === true, ["open"], terminalLimits);
    if (caps.files && row.workspace_version === 1) result.capabilities.files = { version: 1, ready: ready && report[8] === true,
      operations: ["transfer"], paths: "workspace", limits: { transferChunkBytes: MAX_BINARY_BYTES, transferModes: ["steps"] } };
    return result;
  });
}

/** Mounted ahead of the legacy modules. Only descriptor reads and ledger-specific routes are handled here. */
export function createTargetModule(store: SqliteStore, machines: MachineStore, leases: LegacyLeases, sessions: SessionModule): ControlModule {
  return { handle(request) {
    const route = request.targetRoute;
    if (!route) return undefined;
    const { target, capability, operation } = route;
    const original = request.parts[1] === "targets";
    const generic = target.kind === "lease" && store.transaction(db => !!db.prepare("SELECT 1 FROM leases WHERE id=?").get(target.leaseId));
    if (original && request.method === "GET" && capability === "capabilities" && request.parts.length === 4) {
      const result = target.kind === "machine" ? store.transaction(db => machineDescriptor(db, machines, request, target))
        : generic ? store.transaction(db => genericDescriptor(db, store, request, target)) : linuxDescriptor(store, leases, request, target);
      return { body: validateTargetDescriptor(result) };
    }
    if (target.kind === "machine" && capability === "operations" && !original) {
      const ledger = store.transaction(db => {
        // Preserve the receipt handler's scope check before rejecting malformed IDs.
        if (!/^[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}$/i.test(operation)) return "device";
        const id = operation.toLowerCase();
        if (db.prepare("SELECT 1 FROM device_operations WHERE id=? AND machine=?").get(id, target.machineId)) return "device";
        if (db.prepare("SELECT 1 FROM cold_operations WHERE id=? AND machine=?").get(id, target.machineId)) return "cold";
        return "device";
      });
      if (ledger === "cold") {
        const path = `/v1/machines/${target.machineId}/cold-storage/requests/${operation}`;
        return machines.handle({ ...request, path, parts: path.slice(1).split("/") });
      }
    }
    if (target.kind === "lease" && generic && request.parts[3] === "transfers") {
      const session = { ...route, session: "transfer" as const };
      const parts = [...request.parts];
      parts[3] = "sessions";
      const delegated = { ...request, path: "/" + parts.join("/"), parts, targetRoute: session };
      const read = request.method === "GET" && parts.length === 5;
      const close = request.method === "POST" && parts.length === 6 && parts[5] === "close";
      if (read || close) return sessions.handle(delegated);
      const { id, member, direction, ...intent } = request.body;
      if (request.method === "POST" && parts.length === 4 && !route.transferMode && !Object.keys(intent).length) {
        return sessions.handle({ ...delegated, body: { id, member, capability: direction } });
      }
      store.transaction(db => legacySessionLease(db, target.leaseId, request.token));
      throw capabilityUnsupported();
    }
    if (target.kind === "lease" && !original && !generic && request.method === "POST" && request.parts[3] === "operations" &&
        capability !== "commands" && store.transaction(db => !!db.prepare("SELECT 1 FROM linux_leases WHERE id=?").get(target.leaseId))) {
      sessions.requireLeaseKey(target.leaseId, request.token);
      throw capabilityUnsupported();
    }
    if (target.kind === "lease" && !original && !generic && capability === "operations" && target.member !== "primary") {
      leases.linux.operation(request.token, target.leaseId, operation);
      throw missing();
    }
    if (original) {
      if (target.kind === "machine") store.transaction(db => {
        requireScope(request, capability === "lifecycle" ? "write" : "access");
        visibleMachine(db, request, target.machineId);
      });
      else if (generic) store.transaction(db => legacySessionLease(db, target.leaseId, request.token));
      else sessions.requireLeaseKey(target.leaseId, request.token);
      throw capabilityUnsupported();
    }
    return undefined;
  } };
}
