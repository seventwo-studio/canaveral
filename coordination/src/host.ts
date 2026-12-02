import { GuestHelperAccess } from "./guest/helper-access.ts";
import { GuestAccess as LinuxGuestAccess } from "./guest/access.ts";
import { localArtifactSource, uploadLocalArtifact } from "./host/local-api/artifact-worker.ts";
import type { DisplaySessions } from "./host/modules/adapters/display/index.ts";
import type { CapabilityBindings } from "./host/modules/legacy-providers.ts";
import { dispatchCapability } from "./host/modules/adapters/queued-dispatch.ts";
import { SqliteCapabilityReceipts } from "./host/modules/adapters/sqlite-receipts.ts";
import { authorized as adapterAuthorized } from "./host/modules/adapters/authority.ts";
import { queuedCall } from "./host/local-api/requests.ts";
import { capabilityAction, sameTemplate, type CapabilityOffer } from "./protocol/capabilities/host-offer.ts";
import { CAPABILITY_NAMES } from "./protocol/capabilities/names.ts";
import { formatTarget } from "./protocol/capabilities/target.ts";
import { exact, type SessionChannel } from "./protocol/session-protocol.ts";
import { configuredGuestAccess, GuestAccessRouter, preferProviderOperation } from "./host/modules/guest-access.ts";
import { maintenanceStorage, maintenanceStorageRoot, ownedDirectory, readOwnedRecord } from "./host/modules/maintenance-storage.ts";
import { createRuntimeAdapters, guestRecorder, mobileGuest } from "./host/modules/runtime-adapters.ts";
import { configuredModules, configuredRuntimeName, hostOffer, imageCache, imageSettings, leaseClockPin, runtimeImage, validateKubernetesRuntimes } from "./host/modules/configuration.ts";
import { legacyModelJobs } from "./host/modules/model-jobs.ts";
import type { GuestAccess, HostTaskAdapter, HostWorkContext, Runtime, StoragePresence } from "./host/modules/runtime.ts";
import { ColdStorageModule } from "./host/modules/cold-storage.ts";
import type { ColdStoreConfig } from "./protocol/cold-storage.ts";
import type { ColdHost, ColdHostOptions } from "./cold-storage/host.ts";
import { appArtifactSource } from './app-artifact-source.ts';
import { captureNotRunning, markCaptureNotRunning, markNotStaged } from './providers/mobile.ts';
import type { WarmAuthorization } from './providers/mobile.ts';
import { serveMobileVideo } from './mobile-video.ts';
import { LiveCaptureHub, LiveCaptureRefused } from './live-capture.ts';
import type { LiveCaptureSource } from './live-capture.ts';
import { LIVE_FPS, captureConflict, captureJournalRefusal, captureCleanupUnproven } from './mobile-live.ts';
import { CaptureJournals, LEGACY_CLEANUP_ATTEMPTS, legacyCleanupDue } from './capture-journals.ts';
import { randomBytes, randomUUID } from "node:crypto";
import { lstatSync, readFileSync, readdirSync, rmSync } from "node:fs";
import { opendir } from "node:fs/promises";
import { request as httpRequest } from "node:http";
import { request as httpsRequest } from "node:https";
import { createSecureContext } from "node:tls";
import { dirname, isAbsolute, join, resolve } from "node:path";
import { setImmediate as yieldWork } from "node:timers/promises";
import { identifier } from "./consumers.ts";
import { object, secret, ServiceError } from "./errors.ts";
import { hostProvider, legacyDigest, loadHostConfig, normalizeOperatorTemplate as normalizeTemplate, text } from "./protocol/templates.ts";
import { credential, sshPreparation, userData } from "./host/preparation.ts";
import { RuntimeModule, legacyModuleFactories } from "./host/modules/legacy-providers.ts";
import { HostModuleRegistry } from "./host/modules/registry.ts";
import { RemoteTerminals } from "./guest/remote-terminals.ts";
import type { TerminalJob, TerminalTarget } from "./guest/remote-terminals.ts";
import { terminalAttachments } from "./guest/terminal-attachments.ts";
import { offersTerminal } from "./protocol/terminal-capability.ts";
import type { NativeProvider } from "./providers/index.ts";
import { AppleProvider } from "./providers/apple.ts";
import { mobileDisplayBoot, sameMobileDisplayBoot, SimulatorDisplays } from "./providers/simulator-display.ts";
import { ImageLibrary, prepareImage } from "./host/images.ts";
import type { ImageReader } from "./host/images.ts";
import { RunnerSessions } from "./host/runner-sessions.ts";
import { SessionConnection } from "./host/session-connection.ts";
import { SqliteSessionReceipts } from "./host/session-receipts.ts";
import type { RunnerSessionBackend, RunnerSessionJob, SessionDownload } from "./protocol/session-protocol.ts";
import { SqliteStore } from "./sqlite.ts";
import { DisplayControls, DisplayEndpoint } from "./guest/display.ts";
import type { DisplayConnection } from "./guest/display.ts";
import type { ByteReader, VerifiedDownload } from "./protocol/transfers.ts";
import { availableParallelism, cpus, freemem, hostname, release, totalmem } from "node:os";
import { statfsSync } from "node:fs";
import { ProcessUsageCollector } from "./host/infrastructure.ts";
import { validateSample } from "./protocol/infrastructure.ts";
import type { ProcessObservation } from "./host/infrastructure.ts";
import type { UsageCategory } from "./protocol/infrastructure.ts";
import { guestReady } from "./guest/access.ts";
import { assignmentAccess, assignmentFingerprint, cleanupLease, contactFresh, executionClock, helpersClosed, LeaseGuard, machineBookkeeping, noLinks, present, privateDirectory, ProcessSupervisor, readRecord, recordPreparation, saveRecord, StateLock, unknownOutcome } from "./runtime-process.ts";
import type { ExecutionClock, LeaseAuthorization, RecordValue } from "./runtime-process.ts";
import { nativeExecutionClock } from './native-clock.ts';
import { TUNNEL_END_REASONS, TunnelRelay, tunnelIntent } from './tunnel-relay.ts';
import type { TunnelEndReason } from './tunnel-relay.ts';
import { TunnelMappingError } from './providers/android-tunnels.ts';
import type { TunnelEndpoint, TunnelSpec } from './providers/android-tunnels.ts';
import { WORKER_MESSAGES } from './protocol/session-protocol.ts';
import { PressureMonitor, pressureConfig, readMemorySignal } from "./pressure.ts";
import { modelConfig, runtimeInventory } from "./host-runtimes/index.ts";
import type { PressureGates, PressureReport, PressureSample } from "./pressure.ts";
import { kubernetesDeployment, requireKubernetesBackends, requireManagedUpdates } from "./protocol/host-deployment.ts";
import { cleanupKubernetesEnrollment, enrollKubernetesHost } from "./host-bootstrap.ts";


import type { AdapterContext, CapabilityAdapters } from "./protocol/capabilities/adapters.ts";
import { capabilityUnsupported } from "./protocol/capabilities/errors.ts";
import { localPlacementSize } from "./protocol/local-api-machine.ts";
import { LocalMachines } from "./host/local-api/machines.ts";
import type { LocalMachine } from "./host/local-api/admission.ts";
import { LocalAdmission } from "./host/local-api/admission.ts";
import { resources as resourceVector } from "./protocol/templates.ts";
import { localApiConfig, removeRememberedSocket, type LocalApiConfig } from "./host/local-api/config.ts";
import { trustedPrivateDirectory } from "./host/local-api/private-path.ts";
import { listenLocalApi } from "./host/local-api/server.ts";
import { localHostIdentity, standaloneOptions } from "./host/local-api/startup.ts";
import type { HostModule, ModuleCheck } from "./protocol/host-module.ts";

export { hostOffer, leaseOffer } from "./host/modules/configuration.ts";
export type { GuestAccess, HostTaskAdapter, HostWorkContext } from "./host/modules/runtime.ts";

export interface HostConfig extends RecordValue {
  standalone?: true;
  url: string; stateDir: string;
  deployment?: "kubernetes"; shutdownGraceSeconds?: number;
  enrollmentToken?: string; allowHTTP?: boolean; caFile?: string;
  coldStorage?: ColdStoreConfig;
  coldStorageConfigFile?: string;
}
export interface HostTransport { request(method: string, path: string, body: RecordValue, token: string, signal?: AbortSignal): Promise<RecordValue> }
export interface HostImageAdapter extends HostTaskAdapter {
  importImage?(metadata: RecordValue, source: ImageReader, size: number, authorized: () => boolean): Promise<RecordValue>;
}
export interface HostDependencies {
  transport?: HostTransport; clock?: ExecutionClock;
  openColdStore?: NonNullable<ColdHostOptions["openStore"]>;
  /** The operating system the lease gate judges. Fixtures inject it in code; no configuration
   * key or environment variable can change it. */
  platform?: NodeJS.Platform;
  providerFactory?: (config: RecordValue, state: string) => NativeProvider | Promise<NativeProvider>;
  guest?: GuestAccess;
  inference?: HostTaskAdapter; images?: HostImageAdapter; sessions?: HostTaskAdapter;
  log?: (message: string) => void;
  localCapabilityAdapters?: (module: HostModule, machine: Readonly<RecordValue>) => Partial<CapabilityAdapters>;
  /** Test seam: the length of one live capture run; production uses the native 180 seconds. */
  liveEpochSeconds?: number;
  /** One raw memory and disk reading; fixtures script it instead of reading this machine. */
  pressureSample?: () => Promise<PressureSample> | PressureSample;
}
interface DurableWork { fingerprint: string; state: string; report?: RecordValue }
interface MaintenanceFence { drainId: string; challenge: string }

interface MaintenanceProof extends MaintenanceFence {
  idle: boolean; workloadsStopped: boolean;
  inventory: { complete: boolean; assignments: { id: string; storage: StoragePresence; stopProof: "native" | "unsupported" }[]; unexpected: string[] };
  issues: string[];
}
type IdleReceipt = Pick<MaintenanceProof, "idle" | "workloadsStopped">;
const NOT_IDLE = { idle: false, workloadsStopped: false };
const DEFAULT_SHUTDOWN_GRACE_SECONDS = 120;
const MAX_HOST_MESSAGE = 8 * 1_048_576;
const TERMINAL = new Set(["succeeded", "failed", "unknown", "cancelled"]);

export interface IdleStopPolicy { defaultSeconds: number | null; templates: Record<string, number | null> }
/** Operator idle-stop policy (`upkeep` in the host file): off unless set, for the host and
 * optionally per template. The controller applies it; this host only advertises it. */
export function upkeepPolicy(value: unknown, templateIds: readonly string[]): IdleStopPolicy {
  if (value === undefined) return { defaultSeconds: null, templates: {} };
  const input = object(value), invalid = (): never => { throw new ServiceError("Invalid upkeep configuration.", 400); };
  if (Object.keys(input).some(key => key !== "idleStopSeconds" && key !== "templates")) invalid();
  const seconds = (raw: unknown): number | null => {
    if (raw === undefined || raw === null || raw === 0) return null;
    if (typeof raw !== "number" || !Number.isSafeInteger(raw) || raw < 300 || raw > 2_592_000) invalid();
    return raw as number;
  };
  const templates: Record<string, number | null> = {};
  for (const [id, entry] of Object.entries(object(input.templates ?? {}))) {
    const settings = object(entry);
    if (!templateIds.includes(id) || Object.keys(settings).some(key => key !== "idleStopSeconds")) invalid();
    templates[id] = seconds(settings.idleStopSeconds);
  }
  return { defaultSeconds: seconds(input.idleStopSeconds), templates };
}

function loopbackController(base: URL): boolean {
  return ["localhost", "127.0.0.1", "[::1]"].includes(base.hostname);
}

function savedCaptureReceipt(saved: RecordValue): RecordValue | undefined {
  if (saved.unclaimed === true) return;
  // A host-only receipt confirms encoder exit and needs independent proof of the guest's stop.
  const cleanup = saved.state === 'finished' && saved.cleaned === true ? { cleaned: true }
    : saved.hostCleaned === true ? { hostCleaned: true } : undefined;
  if (!cleanup) return;
  return { ...cleanup, ...(saved.ackReceived === true ? { ackReceived: true } : {}), ...(saved.stop ? { stop: saved.stop } : {}) };
}

/** Bounded JSON HTTP, no redirects or ambient proxy, optional host-scoped trust bundle. */
export function hostTransport(config: HostConfig): HostTransport {
  let base: URL;
  try { base = new URL(config.url); } catch { throw new ServiceError("Invalid controller URL.", 400); }
  if (base.username || base.password || base.search || base.hash || base.pathname !== "/" || !base.hostname ||
      (base.protocol !== "https:" && !(base.protocol === "http:" && (config.allowHTTP === true || loopbackController(base))))) throw new ServiceError("Remote hosts require HTTPS without embedded credentials or URL parameters.", 400);
  let ca: Buffer | undefined;
  if (config.caFile) {
    try { ca = readFileSync(config.caFile); if (!ca.toString("ascii").includes("-----BEGIN CERTIFICATE-----")) throw new Error(); createSecureContext({ ca }); }
    catch { throw new ServiceError("The host CA bundle is unavailable or invalid.", 400); }
  }
  return { request: async (method, path, body, token, signal) => {
    if (!path.startsWith("/v1/") || path.includes("?") && !(method === "GET" && /^\/v1\/updates\/artifacts\/[a-f0-9]{64}\?jobId=[a-f0-9-]{36}&offset=(0|[1-9][0-9]*)&length=[1-9][0-9]*$/.test(path))) throw new ServiceError("Invalid host API path.", 400);
    secret(token);
    const data = method === "GET" ? undefined : Buffer.from(JSON.stringify(body));
    if (data && data.length > MAX_HOST_MESSAGE) throw new ServiceError("Host report exceeds the request bound.", 413);
    return new Promise((accept, reject) => {
      let settled = false;
      const finish = (error: Error | undefined, result?: RecordValue): void => { if (settled) return; settled = true; clearTimeout(deadline); if (error) reject(error); else accept(result!); };
      const invoke = base.protocol === "https:" ? httpsRequest : httpRequest;
      const request = invoke(new URL(path, base), { method, ...(base.protocol === "https:" ? { rejectUnauthorized: true, ca } : {}), ...(signal ? { signal } : {}), headers: { Authorization: `Bearer ${token}`, ...(data ? { "Content-Type": "application/json", "Content-Length": data.length } : {}) } }, response => {
        const chunks: Buffer[] = []; let size = 0;
        response.on("data", (chunk: Buffer) => {
          size += chunk.length;
          if (size > MAX_HOST_MESSAGE) { response.destroy(); finish(new ServiceError("Controller reply exceeds its bound.", 413)); } else chunks.push(chunk);
        });
        response.once("error", () => finish(unknownOutcome("Controller response was interrupted; retry only the saved intent.")));
        response.once("end", () => {
          try {
            if ((response.statusCode ?? 500) >= 300 && (response.statusCode ?? 500) < 400) throw new ServiceError("Host controller redirects are refused.", 409);
            const value = object(JSON.parse(Buffer.concat(chunks).toString("utf8")) as unknown);
            if ((response.statusCode ?? 500) >= 400) throw new ServiceError(typeof value.error === "string" ? value.error.slice(0, 1000) : "Host controller request failed.", response.statusCode, {
              retryable: false, ...(value.outcome === "unknown" ? { outcome: "unknown" } : {}),
              ...(value.code === "capture_journal_uncertain" ? { code: value.code } : {}),
            });
            finish(undefined, value);
          } catch (error) { finish(error instanceof ServiceError ? error : unknownOutcome("Invalid controller reply; retain local intent.")); }
        });
      });
      const deadline = setTimeout(() => { request.destroy(); finish(unknownOutcome("Controller request deadline ended; its outcome is unconfirmed.")); }, 20_000);
      request.once("error", () => finish(unknownOutcome("Controller contact failed; retain the saved identity and assignments.")));
      request.end(data);
    });
  } };
}

export class HostRunner {
  readonly config: HostConfig;
  readonly kubernetes: boolean;
  private readonly localConfig?: LocalApiConfig;
  private readonly localModules = new Map<string, HostModule>();
  private moduleRegistry?: HostModuleRegistry;
  private localChecks?: ReadonlyMap<string, ModuleCheck>;
  private localStartupChecks?: ReadonlyMap<string, ModuleCheck>;
  private localAdmission?: LocalAdmission;
  private localMachines?: LocalMachines;
  private readonly localReconcileStop = new AbortController();
  private localReconcileLoop?: Promise<void>;
  private controllerAdmissionReady = false;
  private localListener?: Awaited<ReturnType<typeof listenLocalApi>>;
  private shutdown: Promise<void> | undefined;
  readonly state: string;
  readonly offer: RecordValue;
  private readonly pinnedLeaseClock: boolean;
  readonly library: ImageLibrary;
  imageAdapter: HostImageAdapter;
  private inferenceAdapter: HostTaskAdapter | undefined;
  private sessionAdapter: HostTaskAdapter | undefined;
  private leaseGuard: LeaseGuard | undefined;
  get guard(): LeaseGuard { return this.leaseGuard ??= new LeaseGuard(this.state, this.clock); }
  readonly clock: ExecutionClock;
  readonly processes = new ProcessSupervisor();
  readonly reports = new Map<string, RecordValue>();
  readonly deviceReports = new Map<string, RecordValue>();
  readonly inferenceReports = new Map<string, RecordValue>();
  readonly imageReports = new Map<string, RecordValue>();
  readonly sessionReports = new Map<string, RecordValue>();
  readonly baselineReports = new Map<string, RecordValue>();
  /** Each warm hold's fixed deadline on this runner's clock. It only ever shortens. */
  private readonly warmHolds = new Map<string, { hold: string; deadline: number }>();
  /** Public view of the baselines stored on this host, refreshed outside the heartbeat path. */
  private baselines: RecordValue[] | undefined;
  readonly hostOperationReports = new Map<string, RecordValue>();
  readonly runtimes = new Map<string, Runtime>();
  private capabilityReceipts?: SqliteCapabilityReceipts;
  private readonly runtimeModules = new WeakMap<Runtime, RuntimeModule>();

  private adapters(runtime: Runtime): ReturnType<typeof createRuntimeAdapters> {
    return this.runtimeModules.get(runtime)?.adapters ?? createRuntimeAdapters(runtime, runtime.kind);
  }
  private baselineRuntime(): Runtime | undefined {
    return [...this.runtimes.values()].find(runtime => this.adapters(runtime).lifecycle.baselineStore);
  }
  readonly transport: HostTransport;
  identity: { id: string; credential: string; orchestrator: string } | undefined;
  assignments: RecordValue[] = [];
  lastContact = 0;
  health: RecordValue = { status: "checking", checkedAt: 0, checks: [] };
  private queues: Record<string, RecordValue[]> = { device: [], inference: [], images: [], sessions: [], video: [], display: [], baselines: [], hostOperations: [], tunnels: [], live: [], liveCaptures: [] };
  /** Running upkeep operations by lane: one runtime change per platform, one storage operation. */
  private readonly upkeepLanes = new Map<string, string>();
  /** Devices that had host-visible work since the last delivered heartbeat, so that work shorter
   * than one heartbeat still counts as activity. */
  private readonly recentlyBusy = new Set<string>();
  readonly idlePolicy: IdleStopPolicy;
  private pressureMonitor: PressureMonitor | undefined;
  /** Off unless the operator opted in: by default pressure is reported, never enforced. */
  private readonly pressureGates: PressureGates;
  pressureReport: PressureReport | undefined;
  /** Running lease tunnels by tunnel id, and when an unconfirmed mapping removal is next rechecked. */
  private readonly tunnelMachines = new Map<string, string>();
  private readonly tunnelRetry = new Map<string, number>();
  private readonly tunnelAuthority = new Map<string, { at: number; allowed: boolean }>();
  /** Live views are attached once per identity; a refused or ended attachment is not retried. */
  private readonly liveAttempts = new Set<string>();
  private readonly liveAuthority = new Map<string, { at: number; value: boolean }>();
  private readonly cold: ColdHost;
  private readonly coldModule: ColdStorageModule;
  private readonly captureJournals: CaptureJournals;
  private captureTraffic: Promise<unknown> = Promise.resolve();
  private captureRecoveryChallenge: string | undefined;
  private captureDispatch = false;
  private legacyCaptureReceiptScan = false;
  private legacyCaptureReceiptCursor = 0;

  /** A heartbeat cannot describe a snapshot taken before an attachment or dispatch the
   * controller has already accepted. Serialize their bounded requests with capture reports. */
  private orderCaptureTraffic<T>(send: () => Promise<T>): Promise<T> {
    const pending = this.captureTraffic.then(send);
    this.captureTraffic = pending.catch(() => {});
    return pending;
  }
  private async authorizeCaptureDispatch(capture: { id: string; generation: string }, authorized: () => boolean, requireDispatch: boolean): Promise<void> {
    await this.orderCaptureTraffic(async () => {
      const identity = this.identity!;
      this.captureJournals.scan();
      this.captureJournals.requireReady();
      if (!authorized()) throw new ServiceError('Capture authorization ended before dispatch.', 410);
      // v0.7.1 provides broker readiness and local authority but has no dispatch route.
      if (!requireDispatch) return;
      const response = await this.transport.request('POST', `/v1/hosts/${identity.id}/video-sessions/${capture.id}/dispatch`,
        { generation: capture.generation }, identity.credential, this.stopController.signal);
      if (response.authorized !== true || !authorized()) throw new ServiceError('Capture authorization ended before dispatch.', 410);
      this.captureJournals.scan();
      this.captureJournals.requireReady();
    });
  }
  private captureFaultReport: Promise<void> | undefined;
  private readonly videoReceipts = new Map<string, Promise<void>>();
  private liveCaptures: LiveCaptureHub | undefined;
  /** One shared native capture per watched device (live-capture.ts). Its journal lives beside
   * the recording journals; its cleanup receipt uses the recording's finish route. */
  private get liveHub(): LiveCaptureHub {
    return this.liveCaptures ??= new LiveCaptureHub({
      load: (id, machineId, generation) => this.captureJournals.load('live', machineId, id, generation)?.saved,
      save: (id, value) => this.captureJournals.save('live', id, value),
      report: job => this.reportVideoReceipt('live', job.machineId, job.id, job.generation),
      ...(this.dependencies.liveEpochSeconds === undefined ? {} : { epochSeconds: this.dependencies.liveEpochSeconds }),
    });
  }
  private async reportVideoReceipt(kind: 'live' | 'video', machineId: string, id: string, generation: string): Promise<void> {
    // Let older heartbeat snapshots reach the controller before this receipt
    // establishes the completed state. The receipt itself never holds the queue.
    await this.captureTraffic;
    this.captureJournals.scan();
    const journal = this.captureJournals.load(kind, machineId, id, generation);
    if (!journal) throw unknownOutcome('Capture journal is unavailable.');
    const receipt = savedCaptureReceipt(journal.saved);
    if (!receipt) throw unknownOutcome('Capture journal has no cleanup proof.');
    const pending = this.videoReceipts.get(journal.path);
    if (pending) return pending;
    const identity = this.identity;
    if (!identity) throw unknownOutcome('Host identity is unavailable.');
    const path = `/v1/hosts/${identity.id}/video-sessions/${identifier(id)}/finish`;
    const legacy = !this.captureDispatch;
    const send = (body: RecordValue) => {
      this.captureJournals.requireReady();
      if (legacy) {
        const saved = this.captureJournals.load(kind, machineId, id, generation)?.saved, now = this.clock.wall();
        if (!saved || !legacyCleanupDue(saved, now)) return;
        const attempts = Number(saved.legacyCleanupAttempts ?? 0) + 1;
        // Spend the attempt before sending. An uncertain reply or runner restart cannot reset it.
        this.captureJournals.save(kind, id, { ...saved, legacyCleanupAttempts: attempts,
          legacyCleanupRetryAt: now + 2 ** (attempts - 1) });
        if (attempts === LEGACY_CLEANUP_ATTEMPTS) this.log('Final legacy capture cleanup attempt; unacknowledged cleanup awaits a current controller.');
      }
      return this.transport.request('POST', path, { generation, ...body }, identity.credential, this.stopController.signal);
    };
    const acknowledge = async (body: RecordValue) => {
      const reply = await send(body);
      if (legacy && reply?.cleaned === true) {
        const saved = this.captureJournals.load(kind, machineId, id, generation)?.saved;
        if (saved) this.captureJournals.save(kind, id, { ...saved, cleanupAcknowledged: true });
      }
    };
    const report = (async () => {
      const { ackReceived, stop, ...cleanup } = receipt;
      if (ackReceived === undefined && stop === undefined) { await acknowledge(cleanup); return; }
      const { saved } = journal;
      if (saved.legacyReceipt !== true) {
        try { await acknowledge(receipt); return; }
        catch (error) {
          // Older controllers reject the extra fields with their exact-body validation.
          if (!(error instanceof ServiceError) || error.status !== 400 || error.code !== 'invalid_request' || error.outcome === 'unknown') throw error;
        }
        this.captureJournals.scan();
        const current = this.captureJournals.load(kind, machineId, id, generation)?.saved;
        if (!current || JSON.stringify(savedCaptureReceipt(current)) !== JSON.stringify(receipt)) {
          throw unknownOutcome('Capture cleanup proof changed before acknowledgement.');
        }
        try { this.captureJournals.save(kind, id, { ...current, legacyReceipt: true }); }
        catch { this.log('Could not journal that the controller refused recording or fence evidence.'); }
      }
      await acknowledge(cleanup);
    })();
    this.videoReceipts.set(journal.path, report);
    try { await report; } finally { this.videoReceipts.delete(journal.path); }
  }
  private remoteTerminals?: RemoteTerminals;
  /** Owner display attachments are attempted once per identity; a refused attach is not retried. */
  private readonly displayAttempts = new Set<string>();
  private active = new Map<string, { controller: AbortController; promise: Promise<void>; authorized: () => boolean }>();
  private readonly deviceMachines = new Set<string>();
  private loops: Promise<void>[] = [];
  private stopController = new AbortController();
  private lock: StateLock | undefined;
  closed = false;
  private started = false;
  private checkRequested = true;
  private nextCheck = 0;
  private lastCheckRequest = 0;
  private pollInterval: number;
  private concurrency: number;
  private log: (message: string) => void;
  private guest: GuestAccess | undefined;
  private readonly retainedAccess = new Set<Runtime | GuestAccess>();
  private readonly guestAccessRouter = new GuestAccessRouter();
  private readonly accessMachines = new Map<Runtime, Map<string, RecordValue>>();
  private accessAuthority(machine: RecordValue): () => boolean {
    const id = String(machine.id), lease = object(machine.lease ?? {}).id, fingerprint = assignmentFingerprint(machine);
    return () => {
      const local = typeof machine.ownerId === "string" && this.localAdmission?.readNative(id, machine.ownerId);
      if (local) return local.observed === "running" && this.localCapabilityAuthority(local, this.context(local.machine).folder);
      const current = this.assignments.find(m => m.id === id);
      return !!current && object(current.lease ?? {}).id === lease && assignmentFingerprint(current) === fingerprint && this.machineAuthorized(id);
    };
  }
  accessBackend(machine: RecordValue): Runtime | GuestAccess {
    const {runtime, image} = this.context(machine); this.retainedAccess.add(runtime);
    let machines = this.accessMachines.get(runtime);
    if (!machines) { machines = new Map(); this.accessMachines.set(runtime,machines); }
    machines.set(String(machine.id), machine);
    const backend = this.guestAccessRouter.backend(runtime, image, this.guest, this.dependencies.guest,
      !!this.dependencies.providerFactory, assigned => this.accessAuthority(assigned), this.clock);
    this.retainedAccess.add(backend); return backend;
  }
  private async closeAccessShells(machine: RecordValue): Promise<void> {
    const retained = [...this.accessMachines].filter(([,machines]) => machines.has(String(machine.id)));
    if (retained.length) { for (const [runtime,machines] of retained) await runtime.closeShells?.(machines.get(String(machine.id))!); }
    else await this.runtimeContext(machine).runtime.closeShells?.(machine);
  }
  private async sweepAccess(active: Set<string>): Promise<void> {
    let failed = false;
    if (this.moduleRegistry) {
      const results = await this.moduleRegistry.sweep(active);
      failed = [...results.values()].some(result => result.status === "rejected");
    }
    for (const backend of new Set([...this.retainedAccess, ...this.runtimes.values(), ...(this.guest ? [this.guest] : [])])) {
      if (this.moduleRegistry && this.runtimeModules.has(backend as Runtime)) continue;
      const lifecycle = this.runtimeModules.get(backend as Runtime)?.adapters.lifecycle;
      try { await (lifecycle ? lifecycle.sweep(active) : backend.sweep?.(active)); } catch { failed = true; }
    }
    if (failed) throw unknownOutcome("Runtime access closure is unconfirmed.");
  }
  private async closeMachineAccess(id: string): Promise<void> {
    for (const backend of new Set([...this.retainedAccess, ...this.runtimes.values(), ...(this.guest ? [this.guest] : [])])) await backend.closeMachine?.(id);
  }
  private outboundSessions: RunnerSessions | undefined;
  private displayControls: DisplayControls | undefined;
  readonly simulatorDisplays = new SimulatorDisplays();
  private localDisplayControls: DisplayControls | undefined;
  /** Both mobile paths use the existing local input ledger, including its retained fences. */
  attachedDisplayControls(): DisplayControls {
    return this.localDisplayControls ??= new DisplayControls(join(this.state, "local-access.sqlite"));
  }
  private usage = new ProcessUsageCollector();
  resourceSample: RecordValue | undefined;
  private hostCpu: { idle: number; total: number } | undefined;
  private readonly processBirth = Date.now() / 1000 - process.uptime();
  private cleanupDue = new Map<string, number>();
  private machineCursor = 0;
  private maintenanceFence: MaintenanceFence | null = null;
  private maintenanceChallenge: MaintenanceFence | null = null;
  private maintenanceProof: { challenge: MaintenanceFence; proof: MaintenanceProof; epoch: number } | undefined;
  private inspectingMaintenance = false;
  private readonly stopInspections = new Set<string>();
  private updateAdmissionBlocked = false;
  private updateEpoch = 0;
  private updateExternalWork = 0;
  private updateAssignments = new Map<string, RecordValue>();
  constructor(config: HostConfig, readonly dependencies: HostDependencies = {}) {
    this.kubernetes = kubernetesDeployment(config);
    if (this.kubernetes) {
      requireKubernetesBackends(config);
      if (config.enrollmentToken !== undefined) throw new ServiceError("Kubernetes enrollment requires the state bootstrap token file.", 409, { code: "kubernetes_bootstrap_token_invalid" });
      if (config.updates !== undefined) requireManagedUpdates(config);
      validateKubernetesRuntimes(config);
    }
    hostProvider(config.provider);
    // Validate trust before writing identity, even with an injected transport.
    const platform = dependencies.platform ?? process.platform;
    if (config.standalone && (this.kubernetes || config.enrollmentToken !== undefined)) throw new ServiceError("Standalone mode cannot use enrollment or Kubernetes deployment.", 400);
    const transport = config.standalone ? undefined : hostTransport(config);
    const clockPin = leaseClockPin(config, platform);
    this.pinnedLeaseClock = clockPin.pinned;
    const clock = dependencies.clock ?? (config.leaseClockHelper === undefined ? executionClock() : nativeExecutionClock(config.leaseClockHelper as string, clockPin.sha256));
    this.config = structuredClone(config);
    this.state = resolve(config.stateDir);
    if (config.standalone || config.localApi !== undefined) this.localConfig = localApiConfig(this.state, config.localApi, platform);
    this.coldModule = new ColdStorageModule({
      state: this.state, now: () => this.heartbeatClock() ?? NaN, hostId: () => this.identity?.id,
      config: this.config,
      runtimes: this.runtimes,
      context: machine => this.runtimeContext(machine),
      admission: () => !this.closed && !this.stopController.signal.aborted && !this.updateAdmissionBlocked,
      busy: id => [...this.upkeepLanes.values()].includes("storage") || this.active.has(`machine:${id}`) || this.stopInspections.has(id) || this.updateExternalWork > 0 ||
        Object.values(this.queues).some(queue => queue.some(job => job.machineId === id || object(job.machine ?? {}).id === id)),
      closeAccess: async id => { this.outboundSessions?.closeMachine(id); await this.closeMachineAccess(id); },
      log: message => this.log(message),
      ...(dependencies.openColdStore ? { openStore: dependencies.openColdStore } : {}),
    });
    this.cold = this.coldModule.work;
    this.captureJournals = new CaptureJournals(this.state, message => this.log(message));
    if (this.kubernetes) {
      noLinks(this.state);
      const info = present(this.state) ? lstatSync(this.state) : undefined;
      if (!info?.isDirectory() || info.uid !== process.getuid?.() || (info.mode & 0o7777) !== 0o700) {
        throw new ServiceError("Pre-provision Kubernetes host state as an owned 0700 directory.", 409);
      }
    } else if (this.localConfig) trustedPrivateDirectory(this.state);
    else privateDirectory(this.state);
    this.library = new ImageLibrary(this.state);
    this.config.templates = [...recordsWithoutIds(config.templates), ...this.library.definitions()];
    this.offer = hostOffer(this.config, platform);
    this.imageAdapter = dependencies.images ?? {
      execute: (task, context) => this.imageWork(task, context),
      importImage: (metadata, source, size, authorized) => this.importImage(metadata, source, size, authorized),
    };
    this.inferenceAdapter = dependencies.inference; this.sessionAdapter = dependencies.sessions;
    this.pollInterval = Number(config.pollIntervalSeconds ?? 5);
    this.concurrency = Number(config.concurrency ?? 2);
    if (!Number.isFinite(this.pollInterval) || this.pollInterval < .25 || this.pollInterval > 5 || !Number.isSafeInteger(this.concurrency) || this.concurrency < 1 || this.concurrency > 32) throw new ServiceError("Invalid host poll interval or concurrency.", 400);
    this.clock = clock;
    this.idlePolicy = upkeepPolicy(config.upkeep, (this.config.templates as RecordValue[]).map(template => String(template.id)));
    const pressure = pressureConfig(config.pressure);
    this.pressureGates = pressure.gates;
    if (pressure.enabled) this.pressureMonitor = new PressureMonitor(pressure.thresholds);
    else this.pressureReport = { version: 1, state: "disabled", sampledAt: clock.wall() };
    this.transport = transport ? dependencies.transport ?? transport : { request: async () => { throw new ServiceError("Standalone host has no controller link.", 409); } }; this.log = dependencies.log ?? (() => {}); this.guest = dependencies.guest;
    this.loadReports();
    const retained = join(this.state, "update-assignments.json");
    if (present(retained)) for (const machine of records(readRecord(retained).machines, "retained update assignments")) this.updateAssignments.set(String(machine.id), machine);
  }
  private loadReports(): void {
    const path = join(this.state, "host-reports.json");
    if (!present(path)) return;
    const saved = readRecord(path, 16 * 1_048_576);
    for (const [name, target] of [["machines", this.reports], ["device", this.deviceReports], ["inference", this.inferenceReports], ["images", this.imageReports], ["sessions", this.sessionReports], ["baselines", this.baselineReports], ["hostOperations", this.hostOperationReports]] as const) {
      for (const [id, report] of Object.entries(object(saved[name] ?? {}))) target.set(identifier(id), object(report));
    }
  }
  private saveReports(): void {
    saveRecord(join(this.state, "host-reports.json"), { machines: Object.fromEntries(this.reports), device: Object.fromEntries(this.deviceReports), inference: Object.fromEntries(this.inferenceReports), images: Object.fromEntries(this.imageReports), sessions: Object.fromEntries(this.sessionReports), baselines: Object.fromEntries(this.baselineReports), hostOperations: Object.fromEntries(this.hostOperationReports) });
  }
  async connect(): Promise<void> {
    const path = join(this.state, "identity.json"), orchestrator = this.config.url.replace(/\/+$/, "");
    if (present(path)) {
      const value = readRecord(path);
      if (value.orchestrator !== orchestrator) throw new ServiceError("Host identity belongs to another controller; use separate state.", 409);
      this.identity = { id: identifier(value.id), credential: secret(value.credential), orchestrator };
      if (this.kubernetes) cleanupKubernetesEnrollment(this.state, this.identity, this.log);
    } else if (this.kubernetes) {
      this.identity = await enrollKubernetesHost(this.state, orchestrator, this.advertisedOffer(!this.pinnedLeaseClock || this.heartbeatClock() !== undefined), this.transport, this.stopController.signal, this.log);
    } else {
      if (!this.config.enrollmentToken) throw new ServiceError("A new host needs an enrollment credential.", 400);
      this.identity = { id: randomUUID(), credential: randomBytes(32).toString("base64url"), orchestrator }; saveRecord(path, this.identity);
    }
    if (this.config.enrollmentToken) await this.transport.request("POST", "/v1/hosts/enroll", { ...this.identity, offer: this.advertisedOffer(!this.pinnedLeaseClock || this.heartbeatClock() !== undefined) }, secret(this.config.enrollmentToken), this.stopController.signal);
  }
  async initializeProviders(): Promise<void> {
    const { clean, registrations } = configuredModules(this.config, this.state);
    const cold = this.config.coldStorage !== undefined || this.config.coldStorageConfigFile !== undefined;
    const registry = await HostModuleRegistry.create(cold ? [...registrations, { kind: this.coldModule.kind, config: {}, state: this.state }] : registrations,
      [...legacyModuleFactories(this.dependencies.providerFactory, {}, { injectedProvider: !!this.dependencies.providerFactory, bindCapabilities: true }),
        { kind: this.coldModule.kind, create: () => this.coldModule }],
      module => {
        if (this.localAdmission || this.localConfig) this.localModules.set(module.name, module);
        if (module instanceof RuntimeModule) {
          const runtime = module.provider as Runtime;
          this.runtimeModules.set(runtime, module);
          this.runtimes.set(module.name, runtime);
        }
      });
    if (this.localAdmission || this.localConfig) this.moduleRegistry = registry;
    this.guest ??= configuredGuestAccess(clean, this.state);
    if (!this.inferenceAdapter && this.config.inference) {
      this.inferenceAdapter = await legacyModelJobs(this.config.inference, this.state,
        task => this.queues.inference?.some(queued => queued.id === task.id && queued.desired === "cancelled") ?? false);
    }
    if (!this.dependencies.sessions) {
      this.displayControls = new DisplayControls(join(this.state, "display-controls.sqlite"));
      const mobile = [...this.runtimes.values()].flatMap(runtime => this.adapters(runtime).display?.mobileOffer() ?? []).sort();
      if (mobile.length) this.offer.mobileDisplay = mobile;
      const terminalPlatforms = new Set([...this.runtimes.values()].flatMap(runtime =>
        this.adapters(runtime).terminal?.platforms(!!this.guest) ?? []));
      if (terminalPlatforms.size) {
        this.offer.remoteTerminal = [...terminalPlatforms].sort();
        this.remoteTerminals = new RemoteTerminals(() => this.clock.now(), () => this.clock.wall(), terminalAttachments(this),
          new SqliteStore(join(this.state, "remote-terminals.sqlite")), this.log);
      }
      this.outboundSessions = new RunnerSessions({
        authorized: job => this.sessionAuthorized(job),
        beginExecution: job => {
          const machine = this.assignments.find(m => m.id === job.machineId);
          if (!machine || !this.sessionAuthorized(job)) throw new ServiceError("Session execution is unauthorized.", 410);
          const { folder } = this.context(machine);
          if (readRecord(join(folder, "assignment.json")).fingerprint !== assignmentFingerprint(machine)) throw new ServiceError("Session assignment fingerprint differs.", 409);
          this.guard.beginExecution(job.machineId, job.leaseId);
        },
        receipts: new SqliteSessionReceipts(new SqliteStore(join(this.state, "host-sessions.sqlite")), join(this.state, "access-sessions")),
        connect: async (job, authorized) => {
          if (!this.identity) throw new ServiceError("Host identity is unavailable.", 410);
          return SessionConnection.connect(this.config.url, `/v1/hosts/${this.identity.id}/sessions/${job.id}/${job.generation}`, this.identity.credential, { authorized, ...(this.config.caFile ? { ca: readFileSync(this.config.caFile) } : {}) });
        },
        backend: job => this.sessionBackend(job),
      });
    }
  }
  private sessionAuthorized(job: RunnerSessionJob): boolean {
    const machine = this.assignments.find(m => m.id === job.machineId);
    return this.fresh() && this.queues.sessions!.some(s => s.id === job.id && s.generation === job.generation && s.leaseId === job.leaseId && s.machineId === job.machineId && s.capability === job.capability) && !!machine && machine.ready === true && machine.desired === "running" && !!machine.lease && object(machine.lease).id === job.leaseId && object(machine.lease).state === "ready" && this.offer.leaseProtocol === 1 && this.leaseEligible(machine) && this.guard.allowed(job.machineId);
  }
  private sessionBackend(job: RunnerSessionJob): RunnerSessionBackend {
    const machine = this.assignments.find(m => m.id === job.machineId);
    if (!machine) throw new ServiceError("Session assignment is unavailable.", 410);
    const { image, folder } = this.context(machine), backend = this.accessBackend(machine);
    const control = async (action: string, args: RecordValue): Promise<RecordValue> => {
      if (!this.sessionAuthorized(job) && action !== "shell-close") throw new ServiceError("Session authorization ended.", 410);
      if (!backend.control) throw new ServiceError("Assignment has no verified guest control transport.", 409, { code: "capability_unsupported" });
      return backend.control(machine, image, folder, { action, arguments: args });
    };
    return {
      control,
      upload: async (path, app, reader, size, authorized) => {
        if (!backend.streamUpload) throw new ServiceError("Assignment has no streaming upload transport.", 409, { code: "capability_unsupported" });
        const result = await backend.streamUpload(machine, image, folder, path, app, reader, size, authorized);
        if (result.uploaded !== size || result.durable !== true) throw unknownOutcome("Upload publication is unconfirmed.");
        return { uploaded: size, durable: true };
      },
      download: async (path, app) => {
        if (!backend.streamDownload) throw new ServiceError("Assignment has no streaming download transport.", 409, { code: "capability_unsupported" });
        return backend.streamDownload(machine, image, folder, path, app, () => this.sessionAuthorized(job)) as Promise<SessionDownload>;
      },
      inspect: () => control("accessibility", {}),
      display: async (channel, authorized, current) => {
        if (!backend.desktop || !this.displayControls) throw new ServiceError("Assignment has no verified desktop transport.", 409, { code: "capability_unsupported" });
        const endpoint = new DisplayEndpoint(this.displayControls, job.machineId, () => backend.desktop!(machine, image, folder), authorized, { viewer: current.id });
        await endpoint.runDisplay(channel);
      },
    };
  }
  get guestAccess(): GuestAccess {
    return {
      control: (m,i,f,o) => this.localWork(async () => { const b=this.accessBackend(m); if (!b.control) throw new ServiceError("Access unsupported.",409,{code:"capability_unsupported"}); return b.control(m,i,f,o); }),
      streamUpload: (m,i,f,p,a,r,n,ok) => this.localWork(async () => { const b=this.accessBackend(m); if (!b.streamUpload) throw new ServiceError("Upload unsupported.",409,{code:"capability_unsupported"}); return b.streamUpload(m,i,f,p,a,r,n,ok); }),
      streamDownload: (m,i,f,p,a,ok) => this.localConnection(async () => { const b=this.accessBackend(m); if (!b.streamDownload) throw new ServiceError("Download unsupported.",409,{code:"capability_unsupported"}); return b.streamDownload(m,i,f,p,a,ok); }),
      desktop: (m,i,f) => this.localConnection(async () => { const b=this.accessBackend(m); if (!b.desktop) throw new ServiceError("Desktop unsupported.",409,{code:"capability_unsupported"}); return b.desktop(m,i,f); }),
    };
  }
  get stopping(): boolean { return this.stopController.signal.aborted; }
  /** Use at local connector admission only. Established work keeps its own authority. */
  beginLocalWork(committed = false): () => void {
    if (!committed && this.maintenanceFence) throw new ServiceError("Host maintenance admission is fenced.", 409, { code: "host_draining" });
    this.updateEpoch++; this.updateExternalWork++;
    for (const machine of this.assignments) if (machine.desired === "running") this.recentlyBusy.add(String(machine.id));
    let done = false;
    return () => { if (!done) { done = true; this.updateExternalWork--; } };
  }
  private async localWork<T>(work: () => Promise<T>, committed = false): Promise<T> {
    const done = this.beginLocalWork(committed);
    try { return await work(); } finally { done(); }
  }
  private async localConnection<T extends { close(): void | Promise<void> }>(open: () => Promise<T>): Promise<T> {
    const done = this.beginLocalWork();
    try {
      const connection = await open();
      return new Proxy(connection, { get(target, key) {
        if (key === "close") return async () => { await target.close(); done(); };
        const value: unknown = Reflect.get(target, key, target);
        return typeof value === "function" ? value.bind(target) : value;
      } });
    } catch (error) { done(); throw error; }
  }
  async accessControl(machineId: string, operation: RecordValue): Promise<RecordValue> {
    if (this.updateAdmissionBlocked) throw new ServiceError("Host update admission is fenced.", 409);
    return this.localWork(async () => {
      const id = identifier(machineId), machine = this.assignments.find(m => m.id === id);
      if (!machine || !this.machineAuthorized(id)) throw new ServiceError("Current assignment access is unavailable.", 410);
      const { runtime, image, folder } = this.context(machine);
      return assignmentAccess(machine, folder, async () => {
        if (!this.machineAuthorized(id)) throw new ServiceError("Assignment access ended.", 410);
        const backend = this.accessBackend(machine);
        if (backend.control) return backend.control(machine, image, folder, operation);
        if (backend === runtime && runtime.operate) { const report = await runtime.operate(machine, image, folder, { ...operation, id: operation.id ?? randomUUID(), expiresAt: operation.expiresAt ?? this.clock.wall() + 30 }, () => this.machineAuthorized(id)); if (report.state !== "succeeded") throw unknownOutcome("Guest operation was not confirmed."); return object(report.result); }
        throw new ServiceError("Verified assignment access is unavailable.", 409, { code: "capability_unsupported" });
      });
    });
  }
  async importImage(metadata: RecordValue, source: ImageReader, size: number, authorized: () => boolean, committed = false): Promise<RecordValue> {
    if (this.updateAdmissionBlocked) throw new ServiceError("Host update admission is fenced.", 409);
    if (!this.localAdmission) return this.localWork(() => this.library.importStream(metadata, source, size, authorized, imageSettings(this.config, metadata)), committed);
    const settings = imageSettings(this.config, metadata), key = "upload:" + identifier(metadata.id);
    const done = this.beginLocalWork(committed);
    const admission = this.localAdmission;
    try {
      return await this.library.importStream(metadata, source, size, authorized, {
        ...settings,
        beforeScratch: () => {
          if (!admission.holdControllerWork(key, true)) {
            throw new ServiceError("Local machines hold shared capacity or this upload still needs cleanup proof.", 409);
          }
        },
        scratchReleased: () => admission.releaseControllerWork(key),
      });
    } finally { done(); }
  }
  private async imageWork(task: RecordValue, context: HostWorkContext): Promise<RecordValue> {
    if (task.kind === "registry") return { ...await this.library.registryImport(task, {
      authorized: context.authorized, importSettings: metadata => imageSettings(this.config, metadata),
      pinSource: async (id, source) => {
        if (!this.identity || !context.authorized()) throw new ServiceError("Registry authorization ended.", 410);
        return this.transport.request("POST", `/v1/hosts/${this.identity.id}/image-tasks/${id}/resolve`, { ...source }, this.identity.credential, context.signal);
      },
    }) };
    if (task.kind === "import") {
      const record = this.library.records().find(r => r.public.id === task.id);
      return record ? { state: "succeeded", result: record.public } : { state: "failed", result: { detail: "Import bytes were not published on this host." } };
    }
    const machine = object(task.machine), { runtime, image, folder } = this.context(machine);
    const capture = this.adapters(runtime).lifecycle.captureSource();
    if (!capture) return { state: "failed", result: { detail: "Runtime has no positively fenced cold-capture source." } };
    const captured = { ...image }; delete captured.prepare;
    if (image.guestAccess) captured.prepare = imageSettings(this.config, { id: task.id, name: task.name, os: image.os, arch: image.arch, mode: image.mode, minimum: machine.resources, format: "qcow2", guestAccess: true }).prepare;
    return { ...await this.library.capture({ id: identifier(task.id), machineId: identifier(task.machineId), name: String(task.name), machine }, capture, captured, folder) };
  }
  refreshImages(): void {
    const installed = this.config.templates as RecordValue[];
    for (const definition of this.library.definitions()) {
      const old = installed.find(t => t.id === definition.id && t.revision === definition.revision && t.arch === definition.arch);
      if (old) { if (legacyDigest(normalizeTemplate(old)) !== legacyDigest(normalizeTemplate(definition))) throw new ServiceError("Local immutable image catalogue conflicts.", 409); }
      else {
        installed.push(definition); (this.offer.templates as RecordValue[]).push(normalizeTemplate(definition));
        const name = configuredRuntimeName(this.config, definition);
        const providerTemplates = this.runtimes.get(name)?.config?.templates;
        if (Array.isArray(providerTemplates) && providerTemplates !== installed) providerTemplates.push(definition);
      }
    }
    this.guest ??= configuredGuestAccess(this.config, this.state);
  }
  /** Configured definitions are immutable once loaded, but an operator recipe can embed a
   * multi-MiB guest bundle; validating it on every access fence would saturate the host. */
  private readonly configuredDigests = new WeakMap<RecordValue, string>();
  private configuredDigest(image: RecordValue): string {
    let digest = this.configuredDigests.get(image);
    if (digest === undefined) { digest = legacyDigest(normalizeTemplate(image)); this.configuredDigests.set(image, digest); }
    return digest;
  }
  private coldFenced(machine: RecordValue): boolean {
    return Object.hasOwn(machine, "coldStorageFence") || this.cold.fenced(String(machine.id));
  }
  context(machine: RecordValue): { runtime: Runtime; image: RecordValue; folder: string } {
    if (this.coldFenced(machine)) throw new ServiceError("Cold storage holds the assignment fence.", 409);
    const result = this.runtimeContext(machine); noLinks(result.folder); return result;
  }
  private runtimeContext(machine: RecordValue): { runtime: Runtime; image: RecordValue; folder: string } {
    const id = identifier(machine.id), template = object(machine.template);
    const image = (this.config.templates as RecordValue[]).find(t => t.id === machine.templateId && t.revision === template.revision && t.arch === template.arch);
    if (!image || this.configuredDigest(image) !== legacyDigest(normalizeTemplate(template))) throw new ServiceError("Assigned immutable template no longer matches this host.", 409);
    const name = configuredRuntimeName(this.config, image);
    const runtime = this.runtimes.get(name);
    if (!runtime) throw new ServiceError("Assignment runtime is unavailable.", 409, { code: "capability_unsupported" });
    const folder = join(runtime.state ?? this.state, "machines", id);
    return { runtime, image: runtimeImage(image), folder };
  }
  private localCapabilityAuthority(entry: LocalMachine, folder: string, allowAbsent = false): boolean {
    const current = this.localAdmission?.read(entry.publicId, entry.owner);
    if (!current || this.closed || !this.guard.allowed(entry.id) ||
        assignmentFingerprint(current.machine) !== assignmentFingerprint(entry.machine) || this.coldFenced(entry.machine)) return false;
    const path = join(folder, "assignment.json");
    try {
      if (!present(path)) return allowAbsent && current.observed !== "running";
      const receipt = readOwnedRecord(path);
      return receipt.fingerprint === assignmentFingerprint(current.machine) && receipt.origin === "local" &&
        receipt.owner === entry.owner && receipt.leaseId == null && receipt.warmId == null;
    } catch { return false; }
  }

  private controllerCapabilityContext(machine: RecordValue, context: HostWorkContext, authorized = context.authorized): AdapterContext {
    const { image, folder } = this.context(machine), unchanged = this.assignmentUnchanged(machine);
    const fingerprint = assignmentFingerprint(machine), id = identifier(machine.id);
    const lease = object(machine.lease ?? {}).id ?? null, warm = object(machine.warm ?? {}).id ?? null;
    return { machine, image, folder, signal: context.signal, authorized: () => {
      if (!authorized() || !this.machineAuthorized(id) || !unchanged() || warm !== null && lease === null) return false;
      const current = this.assignments.find(m => m.id === id);
      if (current?.ownerId !== machine.ownerId || (object(current?.warm ?? {}).id ?? null) !== warm) return false;
      try {
        // An adopted warm device retains its hold identity beside its new lease.
        const receipt = readOwnedRecord(join(folder, "assignment.json"));
        return receipt.fingerprint === fingerprint && receipt.origin !== "local" &&
          (receipt.warmId ?? null) === warm && (receipt.leaseId ?? null) === lease;
      } catch { return false; }
    } };
  }

  private targetAdapters(runtime: Runtime, image: RecordValue, guest: Runtime | GuestAccess,
    bindings: CapabilityBindings = {}): Partial<CapabilityAdapters> {
    return this.runtimeModules.get(runtime)?.capabilityAdapters({
      ...(guest instanceof LinuxGuestAccess || guest instanceof GuestHelperAccess ? { guest } : {}),
      ownerTerminal: offersTerminal(this.offer.remoteTerminal, image),
      ...bindings,
    }) ?? {};
  }

  private capabilityOffer(offer: RecordValue): CapabilityOffer[] {
    const leaseImages = (offer.leaseImages ?? []) as RecordValue[];
    return (offer.templates as RecordValue[]).flatMap(template => {
      const configured = (this.config.templates as RecordValue[]).find(image => sameTemplate(image, template));
      if (!configured) return [];
      const image = runtimeImage(configured), runtime = this.runtimes.get(configuredRuntimeName(this.config, image));
      if (!runtime || !this.runtimeModules.has(runtime)) return [];
      const describe = (lease: boolean) => {
        const machine = lease ? { lease: {} } : { ownerId: "descriptor" };
        const ctx = { machine, image, folder: "", signal: this.stopController.signal, authorized: () => false };
        const guest = this.guestAccessRouter.backend(runtime, image, this.guest, this.dependencies.guest, false, assigned => this.accessAuthority(assigned), this.clock);
        const adapters = this.targetAdapters(runtime, image, guest, this.controllerCapabilityBindings(runtime, image));
        return Object.fromEntries(CAPABILITY_NAMES.flatMap(name => {
          const value = adapters[name]?.descriptor(ctx);
          return value?.operations.length ? [[name, { ...value, ready: true }]] : [];
        }));
      };
      return [{ id: String(template.id), revision: String(template.revision), arch: String(template.arch),
        machine: describe(false), ...(leaseImages.some(entry => sameTemplate(entry, template)) ? { lease: describe(true) } : {}) }];
    });
  }

  private heartbeatClock(): number | undefined {
    try { return this.clock.now(); }
    catch (error) {
      if (!this.pinnedLeaseClock) throw error;
      // Keep reporting cleanup even when the pinned helper has disappeared. A heartbeat without
      // a trusted clock withdraws lease admission and cannot grant any execution authority.
      return undefined;
    }
  }
  private advertisedOffer(clockAvailable: boolean): RecordValue {
    const offer = { ...this.offer };
    if (!clockAvailable) for (const field of ["leaseProtocol", "leaseImages", "leaseTunnelProtocol", "warmPool"]) delete offer[field];
    if (this.runtimes.size && !this.dependencies.providerFactory) offer.capabilityAdapters = this.capabilityOffer(offer);
    return offer;
  }
  async poll(): Promise<void> { return this.orderCaptureTraffic(() => this.pollOrdered()); }
  private async pollOrdered(): Promise<void> {
    if (!this.identity) throw new ServiceError("Host is not connected.", 409);
    this.captureJournals.scan();
    const sentReports = new Map([...this.reports].filter(([id]) => !this.cold.fenced(id))), deviceReports = firstReport(this.deviceReports, true), inferenceReports = Object.keys(deviceReports).length ? {} : firstReport(this.inferenceReports), imageReports = firstReport(this.imageReports), baselineReports = firstReport(this.baselineReports, true);
    const sent = this.heartbeatClock();
    const offer = this.advertisedOffer(sent !== undefined);
    // Read the current credential on every heartbeat. Rotation delivery may replace
    // identity.json between requests, but cannot change the host/controller binding.
    const identity = readRecord(join(this.state, "identity.json"));
    if (identity.id !== this.identity.id || identity.orchestrator !== this.identity.orchestrator) throw new ServiceError("Persisted host identity binding changed.", 409);
    this.identity.credential = secret(identity.credential);
    const pending = this.maintenanceProof;
    const proof = pending && pending.challenge === this.maintenanceChallenge && this.fresh() ?
      { ...pending.proof, ...(!this.idleEligible() || this.kubernetes && pending.epoch !== this.updateEpoch ? NOT_IDLE : {}) } : undefined;
    // Dispatch can consume a challenge even if its response is lost.
    this.maintenanceChallenge = null;
    this.maintenanceProof = undefined;
    const upkeep = this.upkeepReport(), hostOperationReports = upkeep ? Object.fromEntries([...this.hostOperationReports].slice(0, 16)) : {};
    const reportedBusy = upkeep ? upkeep.busy as string[] : [];
    const cold = this.cold.snapshot();
    const body = { ...(this.localAdmission ? { localReservation: this.localAdmission.localReservation() } : {}), ...(cold.body ? { coldStorage: cold.body } : {}), offer, reports: Object.fromEntries(sentReports), deviceReports, inferenceReports, imageReports, installedImages: (this.config.templates as RecordValue[]).map(normalizeTemplate), health: this.captureHealth(), captureJournals: this.captureJournals.report(this.captureRecoveryChallenge), maintenance: { version: 1, ...(proof ? { proof } : {}) }, ...(this.resourceSample ? { resources: this.resourceSample } : {}),
      ...(this.pressureReport ? { pressure: this.pressureReport } : {}), ...(upkeep ? { upkeep, hostOperationReports } : {}), ...(this.baselines ? { baselines: this.baselines, baselineReports } : {}) };
    if (Buffer.byteLength(JSON.stringify(body)) > MAX_HOST_MESSAGE) {
      delete body.maintenance.proof;
      if (Buffer.byteLength(JSON.stringify(body)) > MAX_HOST_MESSAGE) {
        body.captureJournals.entries = [];
        body.captureJournals.issues = [{ id: 'journal-inventory', reason: 'Capture journal report exceeds the heartbeat size limit.' }];
      }
    }
    while (body.coldStorage?.reports.length && Buffer.byteLength(JSON.stringify(body)) > MAX_HOST_MESSAGE) {
      body.coldStorage.reports.pop();
      cold.sent.pop();
    }
    const response = await this.transport.request("POST", `/v1/hosts/${this.identity.id}/heartbeat`, body, this.identity.credential, this.stopController.signal);
    const recovery = object(response.captureRecovery ?? {});
    this.captureRecoveryChallenge = typeof recovery.challenge === "string" ? recovery.challenge : undefined;
    let machines = records(response.machines, "machines");
    if (new Set(machines.map(m => identifier(m.id))).size !== machines.length) throw new ServiceError("Duplicate host assignments.", 409);
    // Validate the complete response before replacing current authorization.
    const queues = { device: records(response.deviceOperations ?? [], "device operations"), inference: records(response.inferenceJobs ?? [], "inference jobs"), images: records(response.imageTasks ?? [], "image tasks"), sessions: records(response.accessSessions ?? [], "access sessions"), video: records(response.videoSessions ?? [], 'video sessions'), display: records(response.displaySessions ?? [], 'display sessions'), terminal: records(response.terminalSessions ?? [], 'terminal sessions'), baselines: records(response.baselineTasks ?? [], "baseline tasks"), hostOperations: records(response.hostOperations ?? [], "host operations"), tunnels: records(response.leaseTunnels ?? [], "lease tunnels") ,
      live: records(response.liveViews ?? [], 'live views'), liveCaptures: records(response.liveCaptures ?? [], 'live captures') };
    for (const task of queues.device) {
      if (task.capabilityDispatch === undefined) continue;
      const dispatch = exact(task.capabilityDispatch, ["provenance"], task.leaseId ? ["member"] : []);
      if (dispatch.provenance !== "unified" && dispatch.provenance !== "legacy" ||
          dispatch.provenance === "unified" && (!capabilityAction(String(task.action)) || task.leaseId && typeof dispatch.member !== "string")) {
        throw new ServiceError("Invalid host capability assignment.", 400);
      }
      if (dispatch.member !== undefined) {
        if (typeof dispatch.member !== "string") throw new ServiceError("Invalid host capability assignment.", 400);
        formatTarget({ kind: "lease", leaseId: identifier(task.leaseId), member: dispatch.member });
      }
    }
    const maintenance = Object.hasOwn(response, "maintenance") ? maintenanceResponse(response.maintenance) : undefined;
    let declined = new Set<string>();
    if (this.localAdmission) {
      const assigned = new Set(machines.map(machine => String(machine.id)));
      const retired = new Set([...sentReports].filter(([id, report]) => !assigned.has(id) &&
        (object(report.deletion ?? {}).state === "complete" || object(report.leaseCleanup ?? {}).state === "complete")).map(([id]) => id));
      const { accepted, refused } = this.localAdmission.admitController(machines, retired);
      machines = accepted;
      declined = new Set(refused.map(machine => String(machine.id)));
      for (const [lane, jobs] of Object.entries(queues)) {
        const kept = jobs.filter(job => !declined.has(String(job.machineId ?? object(job.machine ?? {}).id)));
        queues[lane as keyof typeof queues] = kept;
      }
    }
    const received = this.heartbeatClock();
    const timed = sent !== undefined && received !== undefined;
    if (timed) this.observeWarm(machines, sent);
    this.guard.observe(machines, timed ? Math.max(0, received - sent) : undefined);
    this.library.acknowledge(object(response.imageAcknowledged ?? {}) as Record<string, string>); this.refreshImages();
    const active = new Set(machines.map(m => String(m.id)));
    for (const [id, report] of sentReports) if (!active.has(id)) {
      if (report.leaseCleanup && object(report.leaseCleanup).state === "complete") { const cleanup = object(report.leaseCleanup); this.guard.retire(id, String(cleanup.leaseId), String(cleanup.id)); }
      if (report.deletion && object(report.deletion).state === "complete") this.forgetWarm(id);
      this.reports.delete(id);
    }
    for (const id of declined) this.publish(this.reports, id, { state: "error", detail: "Host admission refused the assignment's identity or capacity." });
    if (legacyDigest({ machines: this.assignments, queues: this.queues }) !== legacyDigest({ machines, queues })) this.updateEpoch++;
    for (const machine of machines) this.updateAssignments.set(String(machine.id), structuredClone(machine));
    for (const [id, record] of this.guard.records) if (record.retired) this.updateAssignments.delete(id);
    saveRecord(join(this.state, "update-assignments.json"), { machines: [...this.updateAssignments.values()] });
    this.captureDispatch = response.captureDispatch === true;
    this.legacyCaptureReceiptScan = !this.captureDispatch;
    let coldResponse = response.coldStorage;
    if (this.localAdmission && coldResponse && typeof coldResponse === "object" && "tasks" in coldResponse && Array.isArray(coldResponse.tasks)) {
      coldResponse = { ...coldResponse, tasks: coldResponse.tasks.filter(task =>
        task && typeof task === "object" && this.localAdmission!.controllerOwns(String(task.machineId))) };
    }
    this.cold.observe(coldResponse, cold.sent, machines, timed ? sent : undefined);
    for (const machine of machines) if (this.coldFenced(machine)) this.reports.delete(String(machine.id));
    this.assignments = machines; this.queues = queues; this.lastContact = timed ? sent : 0;
    if (this.localAdmission) this.controllerAdmissionReady = true;
    const acknowledged = new Set(Array.isArray(response.captureJournalAcknowledged) ? response.captureJournalAcknowledged : []);
    const heldCaptures = new Set([...queues.video, ...queues.liveCaptures].map(job => job.id));
    this.captureJournals.retire(body.captureJournals, acknowledged, id => heldCaptures.has(id) ||
      this.active.has(`video:${id}`) || this.active.has(`live-capture:${id}`) || this.liveCaptures?.active(id) === true, !this.captureDispatch);
    // Delivered: work that ended before this heartbeat has now been counted as activity.
    for (const id of reportedBusy) this.recentlyBusy.delete(id);
    if (maintenance !== undefined) this.maintenanceFence = maintenance;
    this.maintenanceChallenge = maintenance ?? null;
    for (const [key, target, sentMap] of [["device", this.deviceReports, deviceReports], ["inference", this.inferenceReports, inferenceReports], ["images", this.imageReports, imageReports], ["baselines", this.baselineReports, baselineReports], ["hostOperations", this.hostOperationReports, hostOperationReports]] as const) {
      const ids = new Set(queues[key].map(r => String(r.id)));
      for (const id of Object.keys(sentMap)) if (!ids.has(id)) target.delete(id);
    }
    if (typeof response.checksRequestedAt === "number" && response.checksRequestedAt > this.lastCheckRequest) { this.lastCheckRequest = response.checksRequestedAt; this.checkRequested = true; }
    this.saveReports(); this.cancelUnauthorized();
    this.inspectMaintenance();
  }
  /** A warm hold's deadline is fixed when the controller creates the device. On this runner's clock
   * it is the earliest value ever derived for it, capped by the host's own maximum age. */
  private observeWarm(machines: RecordValue[], sent: number): void {
    const limit = Number(object(this.offer.warmPool ?? {}).maxAgeSeconds ?? 0), seen = new Set<string>();
    for (const machine of machines) {
      if (!machine.warm) continue;
      const warm = object(machine.warm), id = String(machine.id), hold = identifier(warm.id), previous = this.warmHolds.get(id);
      if (![warm.authorizationDeadline, warm.controllerNow].every(value => typeof value === "number" && Number.isFinite(value) && value >= 0)) throw new ServiceError("Invalid warm hold deadline.", 400);
      const offered = sent + Math.max(0, Number(warm.authorizationDeadline) - Number(warm.controllerNow));
      this.warmHolds.set(id, { hold, deadline: previous?.hold === hold ? Math.min(previous.deadline, offered) : Math.min(offered, sent + limit) });
      seen.add(id);
    }
    for (const id of [...this.warmHolds.keys()]) if (!seen.has(id)) this.warmHolds.delete(id);
  }
  private warmAuthorization(id: string, hold: string): WarmAuthorization {
    const held = this.warmHolds.get(id);
    if (!held || held.hold !== hold) throw new ServiceError("The warm hold is unavailable.", 409);
    return { holdID: hold, remainingSeconds: Math.max(0, held.deadline - this.clock.now()) };
  }
  /** Warm devices run only where this host's operator enabled them, for its advertised lease images,
   * and never more of them than the host's own limit. */
  warmEligible(machine: RecordValue): boolean {
    const pool = this.offer.warmPool ? object(this.offer.warmPool) : undefined;
    if (!pool || !this.leaseEligible(machine)) return false;
    const held = this.assignments.filter(m => m.warm && !m.lease && !m.deletion && m.desired === "running").map(m => String(m.id)).sort();
    return held.indexOf(String(machine.id)) < Number(pool.maxDevices);
  }
  /** A retired warm device leaves nothing on this host once the controller has acknowledged its proven removal. */
  private forgetWarm(id: string): void {
    const machine = this.updateAssignments.get(id);
    if (!machine?.warm || machine.lease) return;
    try {
      const { folder } = this.context(machine), receipt = join(folder, "deletion.json");
      if (!present(receipt)) return;
      const proof = readRecord(receipt);
      if (proof.state !== "complete" || proof.machineId !== id) return;
      rmSync(folder, { recursive: true }); this.updateAssignments.delete(id);
    } catch { this.log("A retired warm device's local journal was kept for inspection."); }
  }
  /** A claimed warm device's local assignment record gains its lease exactly once. */
  private claimAssignment(machine: RecordValue, folder: string): void {
    const receipt = join(folder, "assignment.json");
    if (!machine.warm || !machine.lease || !present(receipt)) return;
    const owner = readRecord(receipt);
    if (owner.fingerprint === assignmentFingerprint(machine) && owner.warmId === object(machine.warm).id && owner.leaseId === undefined) saveRecord(receipt, { ...owner, leaseId: object(machine.lease).id });
  }
  /** A claimed warm device ran before its lease existed. Before that lease's cleanup, its local
   * records are bound to the lease so the ordinary stop, removal and erasure proofs apply to it. */
  private async settleClaim(machine: RecordValue, runtime: Runtime, image: RecordValue, folder: string): Promise<void> {
    const id = identifier(machine.id), receipt = join(dirname(folder), ".lease-cleanup", `${id}.json`);
    try {
      this.guard.markStarted(id, String(object(machine.lease).id));
      // Only before cleanup has removed anything: afterwards the assignment and its storage are gone on purpose.
      if (!present(folder) || present(receipt) && readRecord(receipt).phase !== "planned") return;
      await assignmentAccess(machine, folder, async () => { this.claimAssignment(machine, folder); await runtime.settleClaim?.(machine, image, folder); }, { exclusive: true });
    } catch { this.log("A claimed warm device could not be settled before cleanup; cleanup reports the reason."); }
  }
  private refreshBaselines(): void {
    const runtime = this.baselineRuntime();
    if (!runtime?.baselineInventory) return;
    try { this.baselines = runtime.baselineInventory().slice(0, 100); } catch { this.log("The baseline inventory could not be read; the last one is kept."); }
  }
  /** One save or removal at a time. A save holds its device's assignment against reconciliation. */
  private stepBaselines(): void {
    if (!this.fresh() || this.updateAdmissionBlocked || [...this.active.keys()].some(key => key.startsWith("baselines:"))) return;
    const task = (this.queues.baselines ?? []).find(t => !TERMINAL.has(String(this.baselineReports.get(String(t.id))?.state)));
    if (!task) return;
    const id = identifier(task.id), source = task.kind === "save" ? identifier(task.machineId) : undefined;
    if (source && (this.active.has(`machine:${source}`) || this.deviceMachines.has(source))) return;
    if (source) this.deviceMachines.add(source);
    this.launch(`baselines:${id}`, () => this.fresh() && this.queues.baselines!.some(t => t.id === id), async context => {
      try { await this.durableWork("baselines", task, this.baselineReports, c => this.baselineWork(task, c), context); }
      finally { if (source) this.deviceMachines.delete(source); this.refreshBaselines(); }
    });
  }
  private async baselineWork(task: RecordValue, context: HostWorkContext): Promise<RecordValue> {
    const runtime = this.baselineRuntime(), failed = (code: string, detail: string): RecordValue => ({ state: "failed", result: { code, detail } });
    if (!runtime?.saveBaseline || !runtime.removeBaseline) return failed("capability_unsupported", "This host has no Android baseline store.");
    const request = { id: identifier(task.baseline), name: String(task.name), revision: String(task.revision) };
    const names = (template: unknown): boolean => { const baseline = object(template).baseline; return !!baseline && object(baseline).name === request.name && object(baseline).revision === request.revision; };
    try {
      if (task.kind === "remove") {
        // The host refuses on its own account while anything here still names the baseline.
        if ((this.config.templates as RecordValue[]).some(names) || this.assignments.some(machine => names(machine.template))) return failed("baseline_referenced", "A template or device on this host still names this baseline.");
        return { state: "succeeded", result: runtime.removeBaseline(request) };
      }
      if (task.kind !== "save") return failed("invalid_request", "Unknown baseline task.");
      // The source is this runner's own current, stopped, unleased assignment; nothing else is captured.
      const machine = this.assignments.find(m => m.id === task.machineId);
      if (!machine || machine.lease || machine.warm || machine.deletion || machine.desired !== "stopped" || assignmentFingerprint(machine) !== assignmentFingerprint(object(task.machine))) return failed("baseline_source_unsupported", "The source device is not a stopped, account-owned assignment of this host.");
      const { image, folder } = this.context(machine);
      return { state: "succeeded", result: await runtime.saveBaseline(machine, image, folder, request, context.authorized) };
    } catch (error) {
      // A baseline refusal precedes publication, and the store has already removed its staging directory.
      if (error instanceof ServiceError && error.code.startsWith("baseline_")) return failed(error.code, error.message.slice(0, 500));
      throw error;
    }
  }
  fresh(): boolean {
    try { return !this.stopController.signal.aborted && contactFresh(this.lastContact, this.clock.now()); }
    catch { return false; }
  }
  private cancelUnauthorized(): void { for (const item of this.active.values()) if (!item.authorized()) item.controller.abort(); }
  private publish(target: Map<string, RecordValue>, id: string, report: RecordValue): void { target.set(id, report); this.saveReports(); }
  private launch(key: string, authorized: () => boolean, work: (context: HostWorkContext) => Promise<void>): void {
    if (this.closed || this.active.has(key)) return;
    this.updateEpoch++;
    const controller = new AbortController();
    const context = { signal: controller.signal, authorized, processes: this.processes };
    const promise = Promise.resolve().then(() => work(context)).catch(() => this.log("Owned host work needs inspection; its durable intent is retained.")).finally(() => this.active.delete(key));
    this.active.set(key, { controller, promise, authorized });
  }
  async reconcile(machine: RecordValue, context?: HostWorkContext): Promise<RecordValue> {
    if (this.updateAdmissionBlocked && machine.desired !== "stopped") throw new ServiceError("Host update admission is fenced.", 409);
    const { runtime, image: originalImage, folder } = this.context(machine), id = identifier(machine.id);
    const lifecycle = this.adapters(runtime).lifecycle;
    const hold = machine.warm ? identifier(object(machine.warm).id) : null;
    if (machine.leaseCleanup) {
      if (hold && machine.lease) await this.settleClaim(machine, runtime, originalImage, folder);
      return cleanupLease({ state: this.state, storageRoot: String(runtime.config?.storage ?? this.config.storage), machine, folder, guard: this.guard, now: this.clock.wall(),
        closeSessions: async () => {
          this.outboundSessions?.closeMachine(id); await this.closeMachineTunnels(id, runtime, machine); await this.closeMachineAccess(id); await runtime.closeShells?.(machine);
          const active = new Set(this.assignments.filter(m => m.id !== id && this.machineAuthorized(String(m.id))).map(m => String(m.id))); await lifecycle.sweep(active);
        },
        ...(lifecycle.nativeCleanup() && runtime.removeOwnedStorage ? {
          stop: () => runtime.stopForCleanup ? runtime.stopForCleanup(machine, originalImage, folder) : lifecycle.reconcile(machine, { ...originalImage, _leaseAuthorization: () => this.guard.authorization(id, String(object(machine.lease).id)) }, folder),
          remove: (requestId: string, preboot?: boolean) => runtime.removeOwnedStorage!(machine, originalImage, folder, requestId, preboot), preboot: lifecycle.preboot,
        } : {}),
        ...(runtime.ownsStorage ? { storageOwned: (storage: string) => runtime.ownsStorage!(machine, originalImage, storage) } : {}),
      });
    }
    return assignmentAccess(machine, folder, async () => {
      const fingerprint = assignmentFingerprint(machine), receipt = join(folder, "assignment.json");
      privateDirectory(folder);
      if (hold && machine.lease) { this.guard.markStarted(id, String(object(machine.lease).id)); this.claimAssignment(machine, folder); }
      if (present(receipt)) { const owner = readRecord(receipt); if (owner.fingerprint !== fingerprint || (owner.leaseId ?? null) !== (machine.lease ? object(machine.lease).id : null) || (owner.warmId ?? null) !== hold) throw new ServiceError("Local assignment ownership differs.", 409); }
      else saveRecord(receipt, { fingerprint, ...(hold ? { warmId: hold } : {}), ...(machine.lease ? { leaseId: object(machine.lease).id } : {}) });
      if (machine.deletion) {
        const requestId = identifier(object(machine.deletion).id);
        if (!runtime.removeOwnedStorage) return { state: "unknown", deletion: { id: requestId, state: "blocked" }, detail: "Runtime does not implement verified owned removal." };
        try {
          const proof = await runtime.removeOwnedStorage({ ...machine, desired: "stopped" }, originalImage, folder, requestId);
          if (proof.state !== "complete" || proof.id !== requestId || proof.machineId !== id) throw unknownOutcome();
          return { state: "stopped", deletion: { id: requestId, state: "complete" } };
        } catch { return { state: "unknown", deletion: { id: requestId, state: "blocked" }, detail: "Owned removal is unconfirmed; retain storage reservations." }; }
      }
      if (present(join(folder, "deletion.json"))) throw new ServiceError("Durable deletion intent prevents reconciliation.", 409);
      let current = machine, image = originalImage;
      let leaseAuthorization: (() => LeaseAuthorization) | undefined, refused = false;
      // A host that declares lease tunnels runs no account-owned emulator, whatever template it
      // was created from: only supervised guests are fenced from the host's adb server.
      const unfenced = !machine.lease && !hold && machine.desired === "running" && lifecycle.tunnelIsolation && this.offer.leaseTunnelProtocol === 1;
      if (unfenced) current = { ...machine, desired: "stopped" };
      if (machine.lease) {
        // Default portable clock never authorizes leased starts; preserve and stop
        // pre-existing assignments while their independent native fence runs.
        // The host enforces its own lease gate rather than trusting the controller: an assignment
        // outside its advertised Android or iOS lease images is never started, and is stopped if running.
        refused = machine.desired === "running" && !this.leaseEligible(machine);
        if (!this.guard.allowed(id) || refused) current = { ...machine, desired: "stopped", leaseFenced: true };
        if (current.desired === "running") {
          if (!runtime.refreshExecution) throw new ServiceError("Native independent lease fence is unavailable.", 409);
          const leaseId = String(object(machine.lease).id);
          if (lifecycle.preboot) recordPreparation(machine, folder, this.guard.neverStarted(id, leaseId));
          this.guard.beginExecution(id, leaseId);
        }
        leaseAuthorization = () => this.guard.authorization(id, String(object(machine.lease).id));
      }
      let warmAuthorization: (() => WarmAuthorization) | undefined;
      if (hold && !machine.lease) {
        // A warm device is not a lease, but the host gates it the same way: its own opt-in, its
        // advertised lease images and its own device limit, whatever the controller sends.
        refused = machine.desired === "running" && !this.warmEligible(machine);
        if (refused) current = { ...machine, desired: "stopped" };
        warmAuthorization = () => this.warmAuthorization(id, hold);
      }
      const authorizations = { ...(lifecycle.coldFence ? { _coldAuthorized: () => !this.coldFenced(machine) } : {}), ...(leaseAuthorization ? { _leaseAuthorization: leaseAuthorization } : {}), ...(warmAuthorization ? { _warmAuthorization: warmAuthorization } : {}) };
      // Stopping bypasses credentials, source preparation and guest connectivity.
      if (current.desired === "stopped") {
        const stopped = await lifecycle.reconcile(current, { ...image, ...authorizations }, folder);
        if (!machine.lease && guestRecorder(image) && stopped.state === 'stopped') {
          // This is the same positive device-stop proof used by the controller. Only
          // a live guest recorder with a proven encoder exit can settle this way.
          try {
            for (const { id: captureId, saved } of this.captureJournals.forDevice('live', id)) {
              if (saved.hostCleaned === true && saved.cleaned !== true && saved.deviceStopped !== true) {
                this.captureJournals.save('live', captureId, { ...saved, deviceStopped: true });
              }
            }
          } catch { /* The local guard stays held. Device shutdown is already proven. */ }
        }
        if (!refused && !unfenced) return stopped;
        const detail = unfenced ? "This host declares lease tunnels and runs only supervised, network-isolated Android emulators."
          : hold && !machine.lease ? "This host does not offer warm devices for this runtime and template."
          : "This host does not offer leased execution for this runtime and template.";
        return { ...stopped, state: stopped.state === "stopped" ? "error" : stopped.state, detail };
      }
      if (context && !context.authorized()) throw new ServiceError("Assignment authorization ended.", 410);
      if (image.source && !image.image && !image.catalogueImageId) throw new ServiceError("Prepare and verify the configured base image before runtime creation.", 409);
      if (image.catalogueImageId) this.library.verifyDefinition(image);
      const backend = this.accessBackend(current);
      if (image.guestAccess && "prepare" in backend && backend.prepare) image = await backend.prepare(current, image, folder);
      image = { ...image, ...authorizations };
      const prepared = image.prepare ? object(image.prepare) : undefined;
      let preparation: RecordValue | undefined;
      if (prepared) {
        const token = credential(folder);
        preparation = { state: current.preparation && object(current.preparation).state === "ready" ? "ready" : "pending", tokenHash: legacyDigest(token) };
        if (prepared.driver !== "ssh") {
          const endpoint = text(runtime.config?.guestOrchestratorURL ?? this.config.guestOrchestratorURL, "guest controller URL", 8000);
          image._preparationTokenHash = preparation.tokenHash;
          image._userData = userData(image, { id }, endpoint, token, this.config.allowHTTP === true, !image.guestAccess);
        }
      }
      const result = await lifecycle.reconcile(current, image, folder);
      if (!prepared && this.guestAccessRouter.probesReadiness(image, result)) {
        const probe = this.guestAccessRouter.readiness(backend, current, image, folder, result, () => this.clock.now());
        if (probe) await probe;
      } else this.guestAccessRouter.resetReadiness(String(current.id));
      if (prepared && preparation) {
        if (result.state === "running" && image.guestAccess && backend.control) {
          result.accessReady = false;
          try { if (guestReady(await backend.control!(current, image, folder, { action: "health", arguments: {} }), image)) { preparation.state = "ready"; result.accessReady = true; } }
          catch { result.detail = "Waiting for the verified guest preparation connection."; }
        }
        if (result.state === "running" && prepared.driver === "ssh") {
          const complete = join(folder, "ssh-prepared.json");
          if (!present(complete)) {
            const plan = sshPreparation(image, { id });
            try {
              const value = await this.processes.run(plan.argv, { input: plan.input, timeoutMs: plan.timeoutSeconds * 1000, ...(context ? { signal: context.signal } : {}) });
              if (value.code !== 0) throw new Error();
              saveRecord(complete, { recipeDigest: object(current.template).recipeDigest });
            } catch { preparation.state = "failed"; result.detail = "SSH preparation was not confirmed; inspect its guest receipt before retrying."; }
          }
          if (present(complete)) { if (readRecord(complete).recipeDigest !== object(current.template).recipeDigest) throw new ServiceError("SSH preparation recipe differs.", 409); preparation.state = "ready"; }
        } else if (result.state === "running" && preparation.state !== "ready") {
          const timing = join(folder, "preparation-timing.json");
          if (!present(timing)) saveRecord(timing, { runningAt: this.clock.wall() });
          if (this.clock.wall() - Number(readRecord(timing).runningAt) > Number(prepared.timeoutSeconds ?? 1800)) { preparation.state = "failed"; result.detail = "Guest preparation receipt timed out."; }
        }
        result.preparation = preparation;
      }
      return result;
    });
  }
  /** Leased execution runs only on the Android, iOS or libvirt runtime, for a template this host advertised
   * in leaseImages. An iOS entry counts only with its explicit shared-host isolation declaration. */
  leaseEligible(machine: RecordValue): boolean {
    if (this.offer.leaseProtocol !== 1 || !Array.isArray(this.offer.leaseImages)) return false;
    let context: { runtime: Runtime; image: RecordValue };
    try { context = this.context(machine); } catch { return false; }
    const { runtime, image } = context;
    return this.adapters(runtime).lifecycle.leaseImage(image, this.offer.leaseImages as RecordValue[]);
  }
  private machineAuthorized(id: string): boolean {
    const current = this.assignments.find(m => m.id === id);
    return this.fresh() && !!current && !this.coldFenced(current) && current.desired === "running" && !current.deletion && !current.leaseCleanup && this.guard.allowed(id);
  }
  consumerOperationAuthorized(operation: RecordValue): boolean {
    if (!this.fresh() || !this.queues.device?.some(o => legacyDigest(o) === legacyDigest(operation)) || this.clock.wall() >= Number(operation.expiresAt)) return false;
    const machine = this.assignments.find(m => m.id === operation.machineId);
    if (!machine || machine.ready !== true || machine.desired !== "running" || !machine.lease || object(machine.lease).id !== operation.leaseId || object(machine.lease).state !== "ready") return false;
    // This runner advertises no accepted consumer execution selector.
    return this.offer.leaseProtocol === 1 && this.leaseEligible(machine) && this.guard.allowed(String(machine.id));
  }
  private async durableWork(kind: string, task: RecordValue, target: Map<string, RecordValue>, work: (context: HostWorkContext) => Promise<RecordValue>, context: HostWorkContext): Promise<void> {
    const id = identifier(task.id), path = join(this.state, "work", kind, `${id}.json`);
    const stable = kind === "device" ? ["id", "machineId", "leaseId", "action", "arguments", ...(object(task.capabilityDispatch ?? {}).provenance === "unified" ? ["capabilityDispatch"] : [])] : kind === "inference" ? ["id", "hostId", "request", "definition"] : kind === "images" ? ["id", "kind", "machineId", "name", "metadata", "registryId"] : kind === "baselines" ? ["id", "kind", "baseline", "name", "revision", "machineId"] : kind === "hostOperations" ? ["id", "kind", "arguments"] : ["id", "generation", "leaseId", "machineId", "capability"];
    const fingerprint = legacyDigest(Object.fromEntries(stable.filter(k => Object.hasOwn(task, k)).map(k => [k, task[k]])));
    if (present(path)) {
      const previous = readRecord(path) as unknown as DurableWork;
      if (previous.fingerprint !== fingerprint) { this.publish(target, id, { state: "unknown", detail: "Work identity conflicts with its durable receipt." }); return; }
      this.publish(target, id, previous.report ?? { state: "unknown", detail: "Work was interrupted after dispatch; its effect is not replayed." }); return;
    }
    if (!context.authorized()) { this.publish(target, id, { state: "failed", result: { detail: "Authorization ended before dispatch." } }); return; }
    saveRecord(path, { fingerprint, state: "started" });
    this.publish(target, id, { state: "running" });
    let report: RecordValue;
    try { report = await work(context); if (!TERMINAL.has(String(report.state))) throw unknownOutcome(); }
    catch { report = { state: "unknown", result: { detail: "Dispatched work outcome requires inspection; it is not replayed." } }; }
    saveRecord(path, { fingerprint, state: report.state, report }); this.publish(target, id, report);
  }
  private async operate(task: RecordValue, context: HostWorkContext): Promise<RecordValue> {
    const machine = this.assignments.find(m => m.id === task.machineId);
    if (!machine || !context.authorized() || task.leaseId && !this.consumerOperationAuthorized(task)) return { state: "failed", result: { detail: "Current operation authorization is unavailable." } };
    const { runtime, image, folder } = this.context(machine);
    return assignmentAccess(machine, folder, async () => {
      if (!context.authorized()) return { state: "failed", result: { detail: "Operation authorization ended before execution." } };
      const operation = { ...task };
      const backend = this.accessBackend(machine);
      const format = this.adapters(runtime).apps?.installFormat(image);
      if (object(task.capabilityDispatch ?? {}).provenance === "unified") return this.operateCapability(task, machine, context);
      if (operation.action === 'inspect-install') {
        if (!runtime.operate || !runtime.inspectInstall || !format) throw new ServiceError('Install inspection is unsupported.', 409);
        return runtime.operate(machine, image, folder, operation, context.authorized, request => runtime.inspectInstall!(machine, image, request.arguments));
      }
      if (operation.action === 'install-uploaded') {
        if (!runtime.operate || !runtime.installArtifact || !format) throw new ServiceError('Uploaded app installation is unsupported.', 409);
        const identity = this.identity;
        if (!identity) throw new ServiceError('Host identity is unavailable.', 401);
        return runtime.operate(machine, image, folder, operation, context.authorized, async request => {
          const artifact = identifier(request.arguments.artifact), hostId = identity.id;
          const prefix = `/v1/hosts/${hostId}/app-artifacts/${artifact}/operations/${identifier(task.id)}`;
          // A failure while opening the controller download precedes any provider stage.
          const { source, sha256 } = await appArtifactSource(
            path => this.transport.request('GET', path, {}, identity.credential, context.signal), prefix,
            { artifact, machine: identifier(machine.id), format }, context.authorized)
            .catch((error: unknown) => { throw markNotStaged(error); });
          try { return await runtime.installArtifact!(machine, image, folder, source, sha256, context.authorized); }
          finally { await source.close(); }
        });
      }
      if (runtime.operate && preferProviderOperation(image, runtime, backend)) return runtime.operate(machine, image, folder, operation, context.authorized);
      if (backend.control) return { state: "succeeded", result: await backend.control(machine, image, folder, operation) };
      return { state: "failed", result: { detail: "No verified guest or device access transport is configured.", code: "capability_unsupported" } };
    });
  }
  private controllerCapabilityBindings(runtime: Runtime, image: RecordValue, task?: RecordValue, record?: (report: RecordValue) => void): CapabilityBindings {
    const format = this.adapters(runtime).apps?.installFormat(image);
    return {
      display: this.displayBinding(runtime, false),
      ...(runtime.openTunnel && this.offer.leaseTunnelProtocol === 1 ? { tunnels: { offered: () => true } } : {}),
      ...(format && runtime.installArtifact ? { artifacts: {
        installUploaded: async (ctx, { artifact }) => {
          if (!runtime.operate || !task) throw capabilityUnsupported();
          const report = await runtime.operate(ctx.machine, ctx.image, ctx.folder, task, () => adapterAuthorized(ctx), async () => {
            const identity = this.identity;
            if (!identity || !ctx.operationId) throw capabilityUnsupported();
            const allowed = () => adapterAuthorized(ctx);
            const prefix = `/v1/hosts/${identity.id}/app-artifacts/${artifact}/operations/${ctx.operationId}`;
            const { source, sha256 } = await appArtifactSource(
              path => this.transport.request("GET", path, {}, identity.credential, ctx.signal), prefix,
              { artifact, machine: identifier(ctx.machine.id), format }, allowed).catch((error: unknown) => { throw markNotStaged(error); });
            try { return await runtime.installArtifact!(ctx.machine, ctx.image, ctx.folder, source, sha256, allowed); }
            finally { await source.close(); }
          });
          record?.(report);
        },
        ...(runtime.inspectInstall ? { "inspect-install": async (ctx, args) => {
          if (!runtime.operate || !task) throw capabilityUnsupported();
          const report = await runtime.operate(ctx.machine, ctx.image, ctx.folder, task, () => adapterAuthorized(ctx),
            () => runtime.inspectInstall!(ctx.machine, ctx.image, { ...args }));
          record?.(report);
          return object(report.result);
        } } : {}),
      } } : {}),
    };
  }

  private async operateCapability(task: RecordValue, machine: RecordValue, work: HostWorkContext): Promise<RecordValue> {
    const operation = capabilityAction(String(task.action));
    if (!operation) throw capabilityUnsupported();
    const [capability, verb] = operation;
    const ctx = this.controllerCapabilityContext(machine, work);
    if (!adapterAuthorized(ctx)) return { state: "failed", result: { detail: "Operation authorization ended before execution." } };
    const { runtime, image } = this.context(machine);
    let providerReport: RecordValue | undefined;
    const bindings = this.controllerCapabilityBindings(runtime, image, task, report => { providerReport = report; });
    const adapters = this.targetAdapters(runtime, image, this.accessBackend(machine), bindings);
    const descriptor = adapters[capability]?.descriptor(ctx);
    if (!descriptor || !(descriptor.operations as readonly string[]).includes(verb)) {
      return { state: "failed", result: { code: "capability_unsupported" } };
    }
    const id = identifier(task.id), machineId = identifier(machine.id), args = object(task.arguments);
    const member = object(task.capabilityDispatch).member;
    const target = formatTarget(task.leaseId ? { kind: "lease", leaseId: identifier(task.leaseId), member: String(member) } : { kind: "machine", machineId });
    const path = join(this.state, "capability-receipts.sqlite");
    noLinks(path);
    const receipts = this.capabilityReceipts ??= new SqliteCapabilityReceipts(new SqliteStore(path));
    let call: ReturnType<typeof queuedCall>["call"];
    try { call = queuedCall(adapters, capability, verb, descriptor, { ...args, id }, machineId).call; }
    catch (error) {
      if (!(error instanceof ServiceError)) throw error;
      return { state: "failed", result: { code: error.code } };
    }
    const { receipt } = await dispatchCapability(ctx, descriptor.operations, { id, target, capability, operation: verb,
      body: { ...args, machineId, assignment: assignmentFingerprint(machine) } }, receipts, call, (result, failure) => {
      if (providerReport) {
        const state = providerReport.state;
        if (state === "succeeded") return { state, result: providerReport.result };
        if (state === "failed" || state === "unknown") return { state, result: { code: "conflict", ...object(providerReport.result) } };
      }
      if (!failure && adapterAuthorized(ctx)) return { state: "succeeded", result: result ?? {} };
      const error = failure?.error;
      if (error instanceof ServiceError && error.outcome !== "unknown" &&
          (error.code === "input_rejected" || error.code === "capability_unsupported" || [400, 413].includes(error.status))) {
        return { state: "failed", result: { code: error.code } };
      }
      return { state: "unknown", result: { code: "helper_cancellation_uncertain" } };
    });
    if (providerReport) return providerReport;
    return receipt?.state === "queued" || !receipt ? { state: "unknown", result: { detail: "Capability dispatch was interrupted." } }
      : { state: receipt.state, result: receipt.result ?? {} };
  }

  async step(): Promise<void> {
    this.cancelUnauthorized();
    this.cold.step(this.concurrency);
    this.stepTerminals();
    // Before machine reconciliation, so a pending save can take its stopped device's turn.
    this.stepBaselines();
    const machines = this.guard.assignments(this.assignments);
    const activeIds = new Set(machines.filter(m => this.machineAuthorized(String(m.id))).map(m => String(m.id)));
    for (const id of this.localAdmission?.localIds() ?? []) activeIds.add(id);
    try { await this.sweepAccess(activeIds); } catch { this.log("Runtime connection closure is unconfirmed."); }
    for (const machine of machines) if (!activeIds.has(String(machine.id)) && !this.coldFenced(machine)) {
      try { await this.context(machine).runtime.closeShells?.(machine); } catch { this.log("Owned shell closure remains unconfirmed."); }
    }
    let slots = this.concurrency - [...this.active.keys()].filter(k => k.startsWith("machine:") || k.startsWith("device:")).length;
    const pendingDevice = this.queues.device?.some(o => !TERMINAL.has(String(this.deviceReports.get(String(o.id))?.state)) && this.reports.get(String(o.machineId))?.state === "running");
    let machineSlots = Math.max(0, slots - (pendingDevice ? 1 : 0));
    const ordered = machines.length ? [...machines.slice(this.machineCursor % machines.length), ...machines.slice(0, this.machineCursor % machines.length)] : [];
    for (const machine of ordered) {
      const id = String(machine.id), key = `machine:${id}`;
      if (this.coldFenced(machine) || machine.leaseCleanup || this.updateAdmissionBlocked && machine.desired !== "stopped") continue;
      // Stop inspection owns the libvirt reconcile journal. Keep a successful
      // proof current until the next heartbeat by deferring routine rechecks.
      if (this.stopInspections.has(id) || this.kubernetes && this.maintenanceProof?.proof.workloadsStopped &&
          this.maintenanceProof.epoch === this.updateEpoch && this.fresh() && this.settledAdministrativeStop(machine)) continue;
      // Device operations own the same assignment lock. Keep polling/cancellation
      // active, but wait for the owned operation before reconciling this machine.
      if (this.deviceMachines.has(id) || machine.desired === 'running' && this.reports.get(id)?.state === 'running' && this.queues.device?.some(o => o.machineId === id && !TERMINAL.has(String(this.deviceReports.get(String(o.id))?.state)))) continue;
      if (machineSlots <= 0 || this.active.has(key) || !this.fresh() && !machine.leaseFenced) continue;
      if (machine.desired === "running" && ["checking", "failed"].includes(String(this.health.status))) continue;
      slots--; machineSlots--; this.machineCursor = (machines.indexOf(machine) + 1) % machines.length;
      const authorized = (): boolean => !this.coldFenced(machine) && (machine.desired === "stopped" || machine.leaseFenced === true ? !this.closed : this.machineAuthorized(id));
      this.launch(key, authorized, async context => {
        let report: RecordValue;
        try { report = await this.reconcile(machine, context); }
        catch (error) {
          const reason = error instanceof Error ? error.message.split(/[\r\n]/, 1)[0]!.slice(0, 256).replace(/[^ -~]/g, "?") : "Unknown error";
          console.warn("Assignment reconciliation refused:", reason);
          report = { state: "unknown", detail: "Assignment reconciliation requires inspection; owned state is retained." };
        }
        if (machine.leaseFenced) report.leaseFenced = true;
        if (machine.powerOffRequest) report.powerOffId = machine.powerOffRequest;
        if (context.signal.aborted && machine.desired === "running" && report.state === "running") report = { state: "unknown", detail: "Reconciliation ended after authorization; positive native stop evidence is required." };
        if (!this.coldFenced(machine)) this.publish(this.reports, id, report);
      });
    }
    if (!this.fresh()) return;
    // A runner fenced for an update starts nothing, and says so, so the operation fails as never
    // started instead of holding the update until its deadline and then ending unknown.
    if (this.updateAdmissionBlocked) { this.declineHostOperations("update_fenced", "This runner is fenced for an update and did not start the operation."); return; }
    for (const task of this.queues.device ?? []) {
      if (slots <= 0) break;
      const id = identifier(task.id), key = `device:${id}`;
      if (this.active.has(key) || TERMINAL.has(String(this.deviceReports.get(id)?.state))) continue;
      // Reconciliation owns the same assignment lock; dispatching now would turn a
      // busy lock into an uncertain outcome. Wait for it, as reconciliation waits for operations.
      if (this.active.has(`machine:${String(task.machineId)}`)) continue;
      const machine = this.assignments.find(m => m.id === task.machineId);
      if (machine && this.reports.get(String(machine.id))?.state !== "running" && this.clock.wall() < Number(task.expiresAt)) continue;
      slots--;
      const authorized = (): boolean => this.fresh() && this.queues.device!.some(o => o.id === id) && this.machineAuthorized(String(task.machineId)) && this.clock.wall() < Number(task.expiresAt) && (!task.leaseId || this.consumerOperationAuthorized(task));
      this.launch(key, authorized, async context => {
        const machineId = String(task.machineId); this.deviceMachines.add(machineId); this.recentlyBusy.add(machineId);
        try { await this.durableWork('device', task, this.deviceReports, c => this.operate(task, c), context); }
        finally { this.deviceMachines.delete(machineId); }
      });
    }
    this.outboundSessions?.step((this.queues.sessions ?? []) as unknown as RunnerSessionJob[]);
    this.stepVideo();
    this.stepLive();
    this.stepLegacyCaptureReceipts();
    this.stepDisplay();
    this.stepTunnels();
    this.stepHostOperations();
    for (const [kind, adapter, target] of [["inference", this.inferenceAdapter, this.inferenceReports], ["images", this.imageAdapter, this.imageReports]] as const) {
      if ([...this.active.keys()].some(k => k.startsWith(`${kind}:`)) || kind === "inference" && [...target.values()].some(r => r.state === "unknown")) continue;
      const task = this.queues[kind]?.find(t => !TERMINAL.has(String(target.get(String(t.id))?.state)));
      if (!task) continue;
      if (kind === "images" && task.kind === "import" && !this.library.records().some(r => r.public.id === task.id)) continue;
      const id = identifier(task.id), authorized = (): boolean => this.fresh() && this.queues[kind]!.some(t => t.id === id && t.desired !== "cancelled");
      const key = `${kind}:${id}`;
      if (this.localAdmission && !this.localAdmission.holdControllerWork(key)) continue;
      if (kind === "inference" && adapter && !this.localAdmission) {
        this.launch(key, authorized, async context => this.publish(target, id, await adapter.execute(task, context)));
      } else {
        this.launch(key, authorized, async context => {
          await this.durableWork(kind, task, target, c => adapter ? adapter.execute(task, c) :
            Promise.resolve({ state: "failed", result: { code: "capability_unsupported", detail: `No ${kind} execution adapter is installed; no effect was started.` } }), context);
          if (["succeeded", "failed", "cancelled"].includes(String(target.get(id)?.state))) this.localAdmission?.releaseControllerWork(key);
        });
      }
    }
  }
  private stepLegacyCaptureReceipts(): void {
    if (!this.legacyCaptureReceiptScan || !this.identity || !this.fresh()) return;
    this.legacyCaptureReceiptScan = false;
    const key = 'legacy-capture-receipts';
    if (this.active.has(key)) return;
    this.captureJournals.scan();
    if (this.captureJournals.blocked) return;
    const held = new Set([...(this.queues.video ?? []), ...(this.queues.liveCaptures ?? [])].map(job => job.id));
    const detached = this.captureJournals.unacknowledgedReceipts(this.clock.wall()).filter(({ id }) =>
      !held.has(id) && !this.active.has(`video:${id}`) && !this.active.has(`live-capture:${id}`) && !this.liveCaptures?.active(id));
    if (!detached.length) return;
    const count = Math.min(4, detached.length), first = this.legacyCaptureReceiptCursor % detached.length;
    this.legacyCaptureReceiptCursor = first + count;
    this.launch(key, () => this.fresh() && !this.captureDispatch, async context => {
      for (let i = 0; i < count && context.authorized(); i++) {
        const { kind, id, machineId, generation } = detached[(first + i) % detached.length]!;
        await this.reportVideoReceipt(kind, machineId, id, generation).catch(() => {});
      }
    });
  }
  private stepVideo(): void {
    if (!this.queues.video?.length) return;
    this.captureJournals.scan();
    if (this.captureJournals.blocked) { void this.reportCaptureFault(); return; }
    for (const job of this.queues.video) {
      const id = identifier(job.id), key = `video:${id}`, machineId = identifier(job.machineId), generation = identifier(job.generation);
      if (this.active.has(key) || !this.fresh() || this.updateAdmissionBlocked) continue;
      let saved: RecordValue | undefined;
      try { saved = this.captureJournals.load('video', machineId, id, generation)?.saved; }
      catch { void this.reportCaptureFault(); return; }
      if (saved) {
        // A lease session may repeat its host-only receipt: the encoder exited, and the lease's own
        // proven emulator removal settles the guest recorder on the controller.
        if (savedCaptureReceipt(saved) && this.identity && (this.captureDispatch || legacyCleanupDue(saved, this.clock.wall()))) {
          this.launch(key, () => this.fresh(), () => this.reportVideoReceipt('video', machineId, id, generation));
        }
        continue; // Only positive cleanup reports repeat; native capture never does.
      }
      // An attached recording with no journal has no replay or dispatch proof.
      if (job.hostAttached === true || !['pending','attaching','ready'].includes(String(job.state))) continue;
      const allowed = () => this.fresh() && this.machineAuthorized(machineId) && this.leasedCaptureAuthorized(machineId) && this.queues.video!.some(j => j.id === id && j.generation === generation && j.machineId === machineId && ['pending','attaching','ready'].includes(String(j.state))) && this.clock.wall() < Date.parse(String(job.authorizationDeadline)) / 1000;
      this.recentlyBusy.add(machineId);
      this.launch(key, allowed, context => this.runVideo(job, context));
    }
  }
  /** Live views: one outbound broker session per viewer, all fed by the device's one capture. */
  private stepLive(): void {
    // A stopping runner takes no new view: it could no longer journal and prove its capture.
    if (this.closed) return;
    const identity = this.identity;
    if (this.queues.live?.length || this.queues.liveCaptures?.length) {
      this.captureJournals.scan();
      if (this.captureJournals.blocked) { void this.reportCaptureFault(); return; }
    }
    // Repeat a saved cleanup receipt the controller has not acknowledged.
    // A capture this process no longer holds is never resumed.
    for (const job of this.queues.liveCaptures ?? []) {
      const id = identifier(job.id), key = `live-capture:${id}`, generation = identifier(job.generation), machineId = identifier(job.machineId);
      if (!identity || this.active.has(key) || !this.fresh() || this.liveCaptures?.active(id)) continue;
      if (this.queues.live!.some(view => view.captureId === id && this.active.has(`live:${String(view.id)}`))) continue;
      let saved: RecordValue | undefined;
      try { saved = this.captureJournals.load('live', machineId, id, generation)?.saved; }
      catch { void this.reportCaptureFault(); return; }
      if (!saved) continue;
      if (!savedCaptureReceipt(saved) || !this.captureDispatch && !legacyCleanupDue(saved, this.clock.wall())) continue;
      this.launch(key, () => this.fresh(), () => this.reportVideoReceipt('live', machineId, id, generation));
    }
    const queued = new Set((this.queues.live ?? []).map(job => `${String(job.id)}:${String(job.generation)}`));
    for (const attempt of this.liveAttempts) if (!queued.has(attempt)) this.liveAttempts.delete(attempt);
    for (const job of this.queues.live ?? []) {
      const id = identifier(job.id), machineId = identifier(job.machineId), generation = identifier(job.generation), key = `live:${id}`, attempt = `${id}:${generation}`;
      if (this.active.has(key) || this.liveAttempts.has(attempt) || !this.fresh() || this.updateAdmissionBlocked) continue;
      if (!['pending', 'attaching'].includes(String(job.state))) continue;
      // The same authority as a recording: the assignment, and for a leased emulator its ready
      // lease and local lease guard. The view must also still be listed by the controller.
      const allowed = () => this.liveAuthorized(machineId) && this.queues.live!.some(j => j.id === id && j.generation === generation && j.machineId === machineId);
      if (!allowed()) continue;
      this.liveAttempts.add(attempt);
      this.launch(key, allowed, context => this.runLiveView(job, context));
    }
  }
  /** Assignment and lease authority for a device's viewers, evaluated at most once per 250 ms
   * (the recording path's own check interval) and shared by them. A sample of the native lease
   * clock is a helper process, and viewers consult their authority for every segment. */
  private liveAuthorized(machineId: string): boolean {
    if (this.stopController.signal.aborted) return false;
    const now = performance.now(), cached = this.liveAuthority.get(machineId);
    if (cached && now - cached.at < 250) return cached.value;
    const value = this.machineAuthorized(machineId) && this.leasedCaptureAuthorized(machineId);
    this.liveAuthority.set(machineId, { at: now, value }); return value;
  }
  /** True while `machine` is still the assignment a capture started under: fingerprint and lease
   * unchanged. The lease's identity, not its whole assignment record: that carries the controller's
   * clock and revision, which change on every heartbeat and renewal without changing the owner.
   * A lease without a string id never matches, so a malformed record fails closed. */
  private assignmentUnchanged(machine: RecordValue): () => boolean {
    const leaseOf = (m: RecordValue) => { if (m.lease == null) return null; const id = object(m.lease).id; return typeof id === "string" && id ? id : Symbol("unidentified lease"); };
    const capturedAssignment = assignmentFingerprint(machine), capturedLease = leaseOf(machine);
    return () => { const current = this.assignments.find(m => m.id === machine.id); return !!current && assignmentFingerprint(current) === capturedAssignment && leaseOf(current) === capturedLease; };
  }
  private captureClean(kind: 'live' | 'video', saved: RecordValue): boolean {
    // The device stop clears the runner's local guard. Its receipt still reports
    // only encoder exit, so the controller settles it when it observes the stop.
    return saved.cleaned === true || kind === 'live' && saved.hostCleaned === true && saved.deviceStopped === true;
  }
  private capturePending(kind: 'live' | 'video', machineId: string): boolean {
    return this.queuedCapture(kind, machineId) || this.unprovenCapture(kind, machineId);
  }
  private queuedCapture(kind: 'live' | 'video', machineId: string): boolean {
    let journals: ReturnType<CaptureJournals['forDevice']>;
    try { journals = this.captureJournals.forDevice(kind, machineId); } catch { return true; }
    const queue = kind === 'video' ? this.queues.video : this.queues.liveCaptures;
    return (queue ?? []).some(job => job.machineId === machineId && !journals.some(({ id, saved }) =>
      id === job.id && saved.generation === job.generation && this.captureClean(kind, saved)));
  }
  /** Retain unproven captures even when a heartbeat omits them. */
  private unprovenCapture(kind: 'live' | 'video', machineId: string, except?: string): boolean {
    try {
      return this.captureJournals.forDevice(kind, machineId).some(({ id, saved, restored }) =>
        id !== except && (restored || saved.state !== 'attaching') && !this.captureClean(kind, saved));
    } catch { return true; }
  }
  private liveAdmissionRefusal(machineId: string, captureId: string): ServiceError | undefined {
    const recordingPending = this.capturePending('video', machineId);
    const livePending = this.unprovenCapture('live', machineId, captureId);
    if (this.captureJournals.blocked) return captureJournalRefusal();
    if (recordingPending) return captureConflict('record');
    if (livePending) return captureCleanupUnproven();
  }
  private liveSource(machine: RecordValue, capture: { id: string; generation: string }): LiveCaptureSource | undefined {
    const { runtime, image, folder } = this.context(machine);
    const video = this.adapters(runtime).display?.video(image, true);
    if (!video) return undefined;
    // Stopping an early-ended recorder needs the same assignment that started it, as for recordings.
    const sameAssignment = this.assignmentUnchanged(machine), machineId = String(machine.id);
    const leaseId = machine.lease ? identifier(object(machine.lease).id) : undefined;
    return { encoder: video.encoder, guestSource: video.guestSource, notRunning: captureNotRunning,
      leaseFence: () => {
        if (!leaseId || this.stopController.signal.aborted || !sameAssignment()) return undefined;
        const record = this.guard.records.get(machineId);
        const lease = record && object(record.machine.lease);
        if (!record || !lease || lease.id !== leaseId || lease.state !== 'ready' || record.retired || this.guard.allowed(machineId)) return undefined;
        return { cause: 'fence', leaseId, leaseRevision: Number(lease.revision) };
      },
      openSource: async (options, authorized) => {
        const requireDispatch = this.captureDispatch;
        const dispatch = () => this.authorizeCaptureDispatch(capture, authorized, requireDispatch);
        await dispatch().catch(error => { throw markCaptureNotRunning(error); });
        return video.openSource(machine, image, folder, options, authorized, () => this.machineAuthorized(machineId) && sameAssignment(), dispatch);
      },
      openEncoder: video.openEncoder };
  }
  private async runLiveView(job: RecordValue, context: HostWorkContext): Promise<void> {
    const identity = this.identity, machine = this.assignments.find(m => m.id === job.machineId);
    if (!identity || !machine || !context.authorized()) return;
    const id = identifier(job.id), generation = identifier(job.generation);
    let refusal: ServiceError | undefined, unclaimed = false;
    let channel: SessionConnection | undefined, handle: ReturnType<LiveCaptureHub['acquire']> | undefined;
    const authorized = () => !context.signal.aborted && context.authorized();
    const ownerAuthorized = () => machine.lease != null || typeof machine.ownerId === 'string' &&
      this.assignments.some(current => current.id === machine.id && current.lease == null && current.ownerId === machine.ownerId);
    const capture = { id: identifier(job.captureId), generation: identifier(job.captureGeneration), machineId: String(machine.id) };
    // v0.7.1 omits the attachment flag. Its capture row stays pending until
    // the first host peer is claimed, even if a consumer has attached.
    const noEarlierClaim = job.captureHostAttached === false || (this.queues.liveCaptures ?? []).some(queued =>
      queued.id === capture.id && queued.generation === capture.generation && queued.state === 'pending');
    const recheckAdmission = () => {
      const conflict = handle ? this.liveAdmissionRefusal(capture.machineId, capture.id) : undefined;
      if (!handle) this.captureJournals.scan();
      if (this.captureJournals.blocked) refusal = captureJournalRefusal();
      else refusal ??= conflict;
    };
    try {
      // Journals the capture before this runner attaches for it; native dispatch is journaled again.
      // The controller treats a capture as needing a cleanup receipt from the moment its host
      // attaches, so this runner never attaches for a capture it holds no journal for: its view
      // then times out and the controller releases the unattached capture by itself. A capture
      // that is ending or was attempted before a restart is never joined or repeated.
      let source: LiveCaptureSource | undefined;
      try {
        if (!authorized()) return;
        if (!ownerAuthorized()) throw new ServiceError('Live view rejected.', 404);
        const saved = this.liveHub.options.load(capture.id, capture.machineId, capture.generation);
        if (saved?.unclaimed === true || this.captureJournals.restoredInFlight(capture.id)) return;
        if (job.captureHostAttached === true && !saved) return;
        source = this.liveSource(machine, capture);
        // The hub checks its live reservation synchronously even if this queue snapshot
        // was cached before a recording reached native dispatch.
        const conflict = this.liveAdmissionRefusal(capture.machineId, capture.id);
        if (conflict) throw conflict;
        handle = this.liveHub.acquire(capture, source);
      } catch (error) {
        if (this.captureJournals.blocked) { await this.reportCaptureFault(); return; }
        if (error instanceof ServiceError && ['device_recording_active', 'capture_cleanup_unproven', 'not_found'].includes(error.code)) {
          // Attaching this refused view starts nothing, but the broker still expects a
          // receipt for its capture. Never overwrite evidence from an earlier attempt.
          const saved = this.liveHub.options.load(capture.id, capture.machineId, capture.generation);
          if (!saved) this.liveHub.journal(capture, { state: 'attaching' });
          if (!this.liveHub.active(capture.id) && (!saved || saved.state === 'attaching')) {
            this.liveHub.journal(capture, { state: 'finished', cleaned: true });
          }
          refusal = error;
        } else if (!(error instanceof LiveCaptureRefused) || !error.journaled) return;
      }
      channel = await this.orderCaptureTraffic(() => SessionConnection.connect(this.config.url, `/v1/hosts/${identity.id}/live-views/${id}/${generation}`, identity.credential,
        { authorized, onUnclaimed: () => { unclaimed = true; }, ...(this.config.caFile ? { ca: readFileSync(this.config.caFile) } : {}) }));
      recheckAdmission();
      const ready = await channel.receive(30), stream = channel;
      recheckAdmission();
      if (!ready || ready instanceof Uint8Array || ready.type !== 'ready' || ready.sessionId !== id || ready.generation !== generation || ready.capability !== 'live') return;
      if (refusal) { await this.sendCaptureRefusal(stream, refusal); return; }
      if (!ownerAuthorized()) { await this.sendCaptureRefusal(stream, new ServiceError('Live view rejected.', 404)); return; }
      if (!source) { await stream.sendControl({ type: 'error', code: 'capability_unsupported', message: 'This host has no live screen capture for this device.', outcome: 'unknown' }); return; }
      if (!handle) { await stream.sendControl({ type: 'end', reason: 'capture_ended' }); return; }
      const serve = async (allowed: () => boolean) => {
        await stream.sendControl({ type: 'live', mediaType: 'video/mp4', codec: 'avc1', fps: LIVE_FPS });
        recheckAdmission();
        if (refusal) { await this.sendCaptureRefusal(stream, refusal); return; }
        if (!allowed()) return;
        // A view feeds the capture only while its own socket and authority hold.
        const subscription = handle!.subscribe(allowed);
        try {
          while (allowed()) {
            const item = await subscription.next(250);
            if (!item) continue;
            if (item.type === 'end') { await stream.sendControl({ type: 'end', reason: item.reason }); break; }
            await stream.sendControl(item.type === 'init' ? { type: 'init', epoch: item.epoch, bytes: item.data.length }
              : { type: 'segment', epoch: item.epoch, sequence: item.sequence, keyframe: item.keyframe, bytes: item.data.length });
            for (let offset = 0; offset < item.data.length; offset += 65536) await stream.sendBytes(item.data.subarray(offset, offset + 65536));
          }
        } finally { subscription.close(); }
      };
      const allowed = () => authorized() && ownerAuthorized() && stream.open;
      const { runtime, image } = this.context(machine);
      const ctx = this.controllerCapabilityContext(machine, context, allowed);
      const adapter = this.targetAdapters(runtime, image, runtime, { display: {
        offered: (_ctx, operation) => operation === "live",
        live: authority => serve(() => adapterAuthorized(authority)),
      } }).display;
      if (adapter?.descriptor(ctx).operations.includes("live")) await adapter.live!(ctx, { id }, stream);
      else await serve(allowed);
    } catch {
      if (!channel && this.captureJournals.blocked) await this.reportCaptureFault();
      // A viewer holds no durable intent: a refused attach, a departed viewer or lost authority
      // ends it. The capture's own journal and receipt are the hub's.
    } finally { channel?.close(); handle?.release(unclaimed && noEarlierClaim); }
  }
  /** Lease port tunnels. Each delivered tunnel is attempted once: its journal is written before
   * the broker attach and before any mapping, and a restart never installs it again. A tunnel
   * whose mapping removal is not yet proven stays delivered until this runner confirms it, or
   * the controller settles it from the lease's own cleanup. */
  private stepTunnels(): void {
    const queued = new Set((this.queues.tunnels ?? []).map(job => String(job.id)));
    for (const id of this.tunnelRetry.keys()) if (!queued.has(id)) this.tunnelRetry.delete(id);
    for (const id of this.tunnelAuthority.keys()) if (!this.assignments.some(machine => machine.id === id)) this.tunnelAuthority.delete(id);
    for (const job of this.queues.tunnels ?? []) {
      const id = identifier(job.id), key = `tunnel:${id}`, machineId = identifier(job.machineId), generation = identifier(job.generation), leaseId = identifier(job.leaseId);
      // The caller already required fresh controller contact for this step.
      if (this.active.has(key) || this.updateAdmissionBlocked || !this.identity) continue;
      const path = join(this.state, 'work', 'tunnel', `${id}.json`);
      if (present(path)) {
        // A pacing timer only, so it needs no native clock sample.
        if (performance.now() < (this.tunnelRetry.get(id) ?? 0)) continue;
        const saved = readRecord(path);
        if (saved.generation !== generation || saved.machineId !== machineId) continue;
        this.tunnelRetry.set(id, performance.now() + 5000);
        this.launch(key, () => this.fresh(), context => this.settleTunnel(id, path, saved, context));
        continue; // Only the mapping-removal receipt repeats; a tunnel is never opened twice.
      }
      if (!['pending', 'attaching'].includes(String(job.state))) continue;
      const allowed = () => !this.closed && this.tunnelAuthorized(machineId, leaseId) &&
        this.queues.tunnels!.some(j => j.id === id && j.generation === generation && j.machineId === machineId && ['pending', 'attaching', 'ready'].includes(String(j.state)));
      if (!allowed()) continue;
      this.launch(key, allowed, context => this.runTunnel(job, path, context));
    }
  }
  /** Runner-side authority for every tunnel of one lease: fresh controller contact, the lease
   * guard's deadline, the assignment, and the host's own tunnel gate. Contact freshness and the
   * lease guard each sample the native clock, which is a process spawn, and the session channel
   * asks on every frame it relays. The result is therefore shared per machine and re-evaluated at
   * most every 250 ms, the same bound as the channel's own watcher. The controller's broker checks
   * its own authority for the pair on the same interval (control/sessions.ts), not per message.
   * Lost controller contact is the one cause nothing else on this runner acts on: the device,
   * its lease guard and its supervisor are unaffected, so this check alone ends the tunnel. */
  private tunnelAuthorized(machineId: string, leaseId: string): boolean {
    const cached = this.tunnelAuthority.get(machineId), now = performance.now();
    if (cached && now - cached.at < 250) return cached.allowed;
    let allowed = false;
    try { allowed = this.machineAuthorized(machineId) && this.tunnelOffered(machineId, leaseId); } catch { allowed = false; }
    this.tunnelAuthority.set(machineId, { at: now, allowed });
    return allowed;
  }
  /** The host's own gate, independent of the controller: tunnels only for a ready lease on an
   * advertised Android lease image, and only when this host's configuration declares them. */
  private tunnelOffered(machineId: string, leaseId: string): boolean {
    const machine = this.assignments.find(m => m.id === machineId);
    return !!machine?.lease && machine.ready === true && object(machine.lease).id === leaseId && object(machine.lease).state === "ready" &&
      this.offer.leaseProtocol === 1 && this.offer.leaseTunnelProtocol === 1 && this.leaseEligible(machine);
  }
  private async runTunnel(job: RecordValue, path: string, context: HostWorkContext): Promise<void> {
    const identity = this.identity, machine = this.assignments.find(m => m.id === job.machineId);
    if (!identity || !machine || !context.authorized()) return;
    const id = identifier(job.id), generation = identifier(job.generation), machineId = String(machine.id);
    const intent = tunnelIntent(job.direction, job.devicePort, job.idleSeconds);
    const { runtime, image, folder } = this.context(machine);
    const journal = { generation, machineId, direction: job.direction, devicePort: job.devicePort };
    saveRecord(path, { ...journal, state: 'started' });
    this.tunnelMachines.set(id, machineId);
    const live = () => !context.signal.aborted && context.authorized();
    // A device mapping is removed only under the same assignment that installed it.
    const assignment = assignmentFingerprint(machine), lease = object(machine.lease ?? {}).id;
    const held = () => { const current = this.assignments.find(m => m.id === machineId); return !!current && assignmentFingerprint(current) === assignment && object(current.lease ?? {}).id === lease && this.machineAuthorized(machineId); };
    let channel: SessionConnection | undefined, endpoint: TunnelEndpoint | undefined, mappingRemoved = true, reason: TunnelEndReason | undefined;
    try {
      channel = await SessionConnection.connect(this.config.url, `/v1/hosts/${identity.id}/tunnels/${id}/${generation}`, identity.credential,
        { authorized: live, ...(this.config.caFile ? { ca: readFileSync(this.config.caFile) } : {}) });
      const connection = channel, ready = await connection.receive(30);
      if (!ready || ready instanceof Uint8Array || ready.type !== 'ready' || ready.sessionId !== id || ready.generation !== generation || ready.capability !== 'tunnel') throw unknownOutcome('Tunnel peers did not attach.');
      const network = this.adapters(runtime).network;
      if (!intent || !network?.open) throw new ServiceError('This runtime has no lease tunnel adapter.', 409, { code: 'capability_unsupported' });
      // The device side listens for a reverse tunnel and connects for a forward tunnel. Neither
      // side is ever told a destination: this endpoint is the tunnel's only one.
      const relay = new TunnelRelay({ sendControl: value => connection.sendControl(value), sendBytes: value => connection.sendBytes(value), receive: () => connection.receive(30), close: () => connection.close() },
        { role: intent.direction === 'reverse' ? 'listen' : 'connect', idleSeconds: intent.idleSeconds, authorized: live, alive: () => endpoint!.alive(),
          ...(intent.direction === 'forward' ? { connect: () => endpoint!.connect() } : {}),
          // This runner ended the tunnel on its own evidence. Send the terminal frame before
          // reporting the reason, since that report can revoke broker authority.
          ending: async end => {
            const cause: TunnelEndReason | undefined = end.reason === 'flood' ? 'open_rate' : end.code === 'tunnel_mapping_lost' ? 'mapping_lost' : undefined;
            if (!cause) return;
            reason = cause;
            const code = cause === 'open_rate' ? 'tunnel_open_rate' : 'tunnel_mapping_lost';
            try { await connection.sendControl({ type: 'error', code, message: WORKER_MESSAGES[code]!, outcome: 'unknown' }); } catch { /* The receipt will name the cause. */ }
          } });
      const serve = async (authorized: () => boolean) => {
        try { endpoint = await network.open!(machine, image, folder, { id, direction: intent.direction, devicePort: intent.devicePort }, authorized, socket => relay.accept(socket)); }
        catch (error) { if (error instanceof TunnelMappingError) { mappingRemoved = error.mappingRemoved; reason = "mapping_failed"; } throw error; }
        // The holder completes its open only after the mapping is installed and verified.
        await connection.sendControl({ type: "tunnel", direction: intent.direction, devicePort: intent.devicePort });
        await relay.run();
      };
      const ctx = this.controllerCapabilityContext(machine, context, live);
      const adapter = this.targetAdapters(runtime, image, runtime, { tunnels: {
        offered: () => this.tunnelOffered(machineId, identifier(lease)),
        tunnel: async authority => serve(() => adapterAuthorized(authority)),
      } }).network;
      if (adapter?.descriptor(ctx).operations.includes("tunnel")) await adapter.tunnel!(ctx, { id, ...intent }, connection);
      else await serve(live);
    } catch (error) {
      const code = error instanceof ServiceError && ['capability_unsupported', 'tunnel_mapping_failed'].includes(error.code) ? error.code : 'session_incomplete';
      try { await channel?.sendControl({ type: 'error', code, message: WORKER_MESSAGES[code]!, outcome: 'unknown' }); } catch { /* A disconnected holder learns the outcome from the tunnel's receipt. */ }
    } finally {
      channel?.close();
      if (endpoint) { try { mappingRemoved = (await bounded(endpoint.close(held), 30_000)).mappingRemoved; } catch { mappingRemoved = false; } }
      this.tunnelMachines.delete(id);
      saveRecord(path, { ...journal, state: 'finished', mappingRemoved, ...(reason ? { reason } : {}) });
      if (mappingRemoved || reason) await this.tunnelReceipt(id, generation, { ...(mappingRemoved ? { mappingRemoved: true } : {}), ...(reason ? { reason } : {}) });
    }
  }
  /** Repeats a saved removal receipt, or confirms a removal that was unproven when the tunnel
   * ended (lost device authority, a failed adb call, a runner restart). Read-only on the device. */
  private async settleTunnel(id: string, path: string, saved: RecordValue, context: HostWorkContext): Promise<void> {
    const generation = identifier(saved.generation), machineId = identifier(saved.machineId);
    if (saved.mappingRemoved !== true) {
      const machine = this.assignments.find(m => m.id === machineId), intent = tunnelIntent(saved.direction, saved.devicePort, undefined);
      if (!machine || !intent || !this.machineAuthorized(machineId)) return;
      const { runtime, image } = this.context(machine);
      const network = this.adapters(runtime).network;
      if (!network?.mappingAbsent) return;
      try { if (!await network.mappingAbsent(machine, image, { id, direction: intent.direction, devicePort: intent.devicePort }, () => !context.signal.aborted && this.machineAuthorized(machineId))) return; }
      catch { return; }
      saveRecord(path, { ...saved, state: 'finished', mappingRemoved: true });
    }
    const reason = (TUNNEL_END_REASONS as readonly unknown[]).includes(saved.reason) ? saved.reason as TunnelEndReason : undefined;
    await this.tunnelReceipt(id, generation, { mappingRemoved: true, ...(reason ? { reason } : {}) });
  }
  /** Tells the controller why this runner ended a tunnel, and that its mapping is positively gone. */
  private async tunnelReceipt(id: string, generation: string, receipt: { mappingRemoved?: true; reason?: TunnelEndReason }): Promise<void> {
    const identity = this.identity;
    if (!identity) return;
    try { await this.transport.request('POST', `/v1/hosts/${identity.id}/tunnels/${id}/finish`, { generation, ...receipt }, identity.credential, this.stopController.signal); }
    catch { this.log('Tunnel receipt was not acknowledged; the removal receipt is repeated while the tunnel stays delivered.'); }
  }
  /** Lease cleanup: ends this machine's tunnels before the stop proof is evaluated. Host-side
   * endpoints close without device access, and a tunnel never delays cleanup beyond this bound. */
  private async closeMachineTunnels(machineId: string, runtime: Runtime, machine: RecordValue): Promise<void> {
    const works = [...this.tunnelMachines].filter(([, owner]) => owner === machineId).map(([tunnel]) => this.active.get(`tunnel:${tunnel}`)).filter(work => work !== undefined);
    for (const work of works) work.controller.abort();
    try { await this.adapters(runtime).network?.close?.(machine); } catch { this.log('Tunnel endpoint closure needs inspection; cleanup continues from the stop proof.'); }
    await Promise.race([Promise.allSettled(works.map(work => work.promise)), new Promise(resolvePromise => setTimeout(resolvePromise, 5000).unref())]);
  }
  /** A leased emulator records only while its lease is ready on this runner and the host offers
   * leased execution for it; the lease guard (machineAuthorized) fences it at the deadline. */
  private leasedCaptureAuthorized(machineId: string): boolean {
    const machine = this.assignments.find(m => m.id === machineId);
    if (!machine?.lease) return true;
    return machine.ready === true && object(machine.lease).state === "ready" && this.offer.leaseProtocol === 1 && this.leaseEligible(machine);
  }
  private stepTerminals(): void {
    const identity = this.identity;
    if (!identity || !this.remoteTerminals) return;
    this.remoteTerminals.step((this.queues.terminal ?? []) as unknown as TerminalJob[], job => this.terminalTarget(job),
      (job, authorized) => SessionConnection.connect(this.config.url,
        `/v1/hosts/${identity.id}/terminal-sessions/${job.id}/${job.generation}`, identity.credential,
        { authorized, ...(this.config.caFile ? { ca: readFileSync(this.config.caFile) } : {}) }),
      receipt => this.fresh() ? this.terminalTarget({ machineId: receipt.machine, ownerId: receipt.owner }, receipt.fingerprint) : undefined,
      machineId => this.fresh() && this.terminalBootGone(machineId));
  }
  private terminalBootGone(id: string): boolean {
    const assigned = this.assignments.find(machine => machine.id === id);
    const retained = assigned ?? this.updateAssignments.get(id);
    // A fresh inventory omits assignments that have left this runner. For a
    // retained machine, only observed stop is a proof across assignment changes.
    return !retained || retained.observed === "stopped";
  }
  private terminalTarget(job: Pick<TerminalJob, "machineId" | "ownerId">, recovery?: string): TerminalTarget | undefined {
    const assigned = this.assignments.find(m => m.id === job.machineId);
    const machine = assigned ?? (recovery ? this.updateAssignments.get(job.machineId) : undefined);
    if (!machine || !this.identity || this.updateAdmissionBlocked && !recovery) return;
    const fingerprint = assignmentFingerprint(machine), host = this.identity.id;
    const authorized = () => {
      const current = this.assignments.find(m => m.id === job.machineId);
      return !this.closed && this.identity?.id === host && current?.hostId === host &&
        typeof job.ownerId === "string" && current.ownerId === job.ownerId && !current.lease && !current.warm &&
        current.observed === "running" && assignmentFingerprint(current) === fingerprint && this.machineAuthorized(job.machineId);
    };
    if (recovery ? recovery !== fingerprint || machine.hostId !== host || machine.lease != null || machine.warm != null : !authorized()) return;
    if (!assigned && machine.observed !== 'stopped') return;
    const { runtime, image, folder } = this.context(machine), backend = this.accessBackend(machine);
    const terminal = this.adapters(runtime).terminal;
    if (!offersTerminal(this.offer.remoteTerminal, image) || !backend.control || !terminal?.accepts(image)) return;
    const boot = terminal.boot(machine, image, folder, !!recovery, authorized, () => this.beginLocalWork(!!recovery));
    if (!boot) return;
    return {
      fingerprint,
      ...boot,
      control: (request, live, dispatch) => assignmentAccess(machine, folder, async () => {
        if (live && !live()) throw new ServiceError('Terminal assignment ended.', 410);
        runtime.executionAllowed?.(machine);
        if (readRecord(join(folder, "assignment.json")).fingerprint !== fingerprint) throw new ServiceError('Terminal assignment changed.', 410);
        return terminal.control(backend, machine, image, folder, request, live, dispatch);
      }),
    };
  }
  private displayBinding(runtime: Runtime, local: boolean): DisplaySessions {
    return {
      offered: (ctx, operation) => operation !== "view"
        ? !local && !!this.adapters(runtime).display?.video(ctx.image, operation === "live")
        : (
        !!this.adapters(runtime).display?.mobileTarget(ctx.image, ctx.machine, this.offer.mobileDisplay) ||
        ctx.image.mode === "desktop" && ctx.image.guestAccess === true &&
          (ctx.image.os === "macos" ? !!runtime.guestHelperBinding : !!this.guest?.desktop)),
      view: async (ctx, { id }, channel) => {
        const backend = this.accessBackend(ctx.machine);
        const mobile = this.adapters(runtime).display?.mobileTarget(ctx.image, ctx.machine, this.offer.mobileDisplay);
        const boot = mobile ? mobileDisplayBoot(runtime, ctx.machine, ctx.image, ctx.folder) : null;
        if (!boot && !backend.desktop) throw capabilityUnsupported();
        const allowed = () => adapterAuthorized(ctx) && (!boot || sameMobileDisplayBoot(runtime, ctx.machine, ctx.image, ctx.folder, boot));
        const endpoint = new DisplayEndpoint(local ? this.attachedDisplayControls() : this.displayControls!, identifier(ctx.machine.id),
          () => {
            if (!allowed()) throw new ServiceError("Display authorization ended.", 410);
            return boot ? this.simulatorDisplays.connect(runtime, ctx.machine, ctx.image, ctx.folder, boot, allowed)
              : backend.desktop!(ctx.machine, ctx.image, ctx.folder);
          }, allowed, { viewer: id, epoch: () => boot });
        const stop = () => endpoint.close();
        ctx.signal.addEventListener("abort", stop, { once: true });
        try { await endpoint.runDisplay(channel); }
        finally { ctx.signal.removeEventListener("abort", stop); }
      },
    };
  }

  /** Account display viewers relayed by a standalone dashboard through the controller. */
  private stepDisplay(): void {
    const queued = new Set((this.queues.display ?? []).map(job => `${String(job.id)}:${String(job.generation)}`));
    for (const attempt of this.displayAttempts) if (!queued.has(attempt)) this.displayAttempts.delete(attempt);
    for (const job of this.queues.display ?? []) {
      const id = identifier(job.id), machineId = identifier(job.machineId), generation = identifier(job.generation), key = `display:${id}`, attempt = `${id}:${generation}`;
      if (this.active.has(key) || this.displayAttempts.has(attempt) || !this.fresh() || this.updateAdmissionBlocked || !this.displayControls) continue;
      if (!['pending', 'attaching'].includes(String(job.state))) continue;
      const allowed = () => this.machineAuthorized(machineId) && !this.assignments.find(m => m.id === machineId)?.lease &&
        this.queues.display!.some(j => j.id === id && j.generation === generation && j.machineId === machineId);
      if (!allowed()) continue;
      this.displayAttempts.add(attempt); this.recentlyBusy.add(machineId);
      this.launch(key, allowed, context => this.runDisplaySession(id, generation, machineId, context));
    }
  }
  private async runDisplaySession(id: string, generation: string, machineId: string, context: HostWorkContext): Promise<void> {
    const identity = this.identity, machine = this.assignments.find(m => m.id === machineId), controls = this.displayControls;
    if (!identity || !machine || !controls || !context.authorized()) return;
    let channel: SessionConnection | undefined;
    // Input authority is tied to the relayed socket: once the controller ends the pair,
    // no further buffered event is written to the guest.
    const live = () => !context.signal.aborted && context.authorized() && channel?.open === true;
    try {
      channel = await SessionConnection.connect(this.config.url, `/v1/hosts/${identity.id}/display-sessions/${id}/${generation}`, identity.credential,
        { authorized: () => !context.signal.aborted && context.authorized(), ...(this.config.caFile ? { ca: readFileSync(this.config.caFile) } : {}) });
      const ready = await channel.receive(30);
      if (!ready || ready instanceof Uint8Array || ready.type !== 'ready' || ready.sessionId !== id || ready.generation !== generation || ready.capability !== 'display') return;
      const { runtime, image, folder } = this.context(machine), backend = this.accessBackend(machine);
      if (!this.dependencies.providerFactory) {
        const ctx = this.controllerCapabilityContext(machine, context, live);
        const binding = this.displayBinding(runtime, false);
        const adapter = this.targetAdapters(runtime, image, backend, { display: binding }).display;
        if (adapter?.descriptor(ctx).operations.includes("view")) {
          await adapter.view!(ctx, { id }, channel);
          return;
        }
      }
      const mobile = this.adapters(runtime).display?.mobileTarget(image, machine, this.offer.mobileDisplay);
      const desktop = image.mode === 'desktop' ? backend.desktop : undefined;
      if (!mobile && !desktop) throw new ServiceError('This host has no adapter for the display session.', 409, { code: 'capability_unsupported' });
      const boot = mobile ? mobileDisplayBoot(runtime, machine, image, folder) : null;
      const check = boot ? () => {
        const current = this.assignments.find(m => m.id === machineId);
        return live() && current?.ownerId === machine.ownerId && !current?.warm &&
          sameMobileDisplayBoot(runtime, machine, image, folder, boot);
      } : live;
      const endpoint = new DisplayEndpoint(boot ? this.attachedDisplayControls() : controls, machineId,
        () => boot ? this.simulatorDisplays.connect(runtime, machine, image, folder, boot, check) : desktop!.call(backend, machine, image, folder),
        check, { viewer: id, epoch: () => boot });
      const stop = () => endpoint.close();
      context.signal.addEventListener('abort', stop, { once: true });
      try { await endpoint.runDisplay(channel); } finally { context.signal.removeEventListener('abort', stop); }
    } catch (error) {
      if (channel?.open && error instanceof ServiceError && error.code === 'capability_unsupported') {
        try {
          await channel.sendControl({ type: 'error', code: error.code, message: WORKER_MESSAGES.capability_unsupported!, outcome: 'unknown' });
          // Let the broker forward the refusal before closing the worker socket.
          await channel.receive(2);
        } catch { /* The viewer already disconnected. */ }
      }
      // A viewer session holds no durable intent: a refused attach, a closed viewer or lost
      // authority ends it, and the endpoint has already reset any held input.
    } finally { channel?.close(); }
  }
  private async sendCaptureRefusal(channel: SessionConnection, error: ServiceError): Promise<void> {
    const code = Object.hasOwn(WORKER_MESSAGES, error.code) ? error.code : 'session_incomplete';
    await channel.sendControl({ type: 'error', code, message: WORKER_MESSAGES[code]!, outcome: 'unknown' });
    // The broker checks authority before forwarding. Keep the socket open until the
    // consumer processes the error and closes, with a bound for abandoned peers.
    await channel.receive(2);
  }
  /** Tell the controller to end queued captures without claiming their host peers. */
  private reportCaptureFault(): Promise<void> {
    return this.captureFaultReport ??= this.poll()
      .catch(() => this.log('Capture journal fault could not be reported; capture remains blocked locally.'))
      .finally(() => { this.captureFaultReport = undefined; });
  }
  private async runVideo(job: RecordValue, context: HostWorkContext): Promise<void> {
    const identity = this.identity, machine = this.assignments.find(m => m.id === job.machineId);
    if (!identity || !machine || !context.authorized()) return;
    const { runtime, image, folder } = this.context(machine);
    // hostCleaned: this runner's own encoder is confirmed exited (or never started). For a leased
    // emulator that alone may be reported when the guest recorder's stop is unproven.
    let channel: SessionConnection | undefined, unclaimed = false, captureStarted = false, cleaned = false, hostCleaned = true, ackReceived = false;
    let release: (() => void) | undefined;
    const leased = machine.lease != null;
    const recordingId = identifier(job.id), machineId = identifier(machine.id);
    const generation = identifier(job.generation);
    try { this.captureJournals.save('video', recordingId, { generation, machineId, state: 'attaching' }); }
    catch (error) {
      if (this.captureJournals.blocked) { await this.reportCaptureFault(); return; }
      throw error;
    }
    try {
      channel = await this.orderCaptureTraffic(() => SessionConnection.connect(this.config.url, `/v1/hosts/${identity.id}/video-sessions/${identifier(job.id)}/${identifier(job.generation)}`, identity.credential,
        { authorized: () => !context.signal.aborted && context.authorized(), onUnclaimed: () => { unclaimed = true; },
          ...(this.config.caFile ? { ca: readFileSync(this.config.caFile) } : {}) }));
      const ready = await channel.receive(30);
      if (!ready || ready instanceof Uint8Array || ready.type !== 'ready' || ready.sessionId !== job.id || ready.generation !== job.generation || ready.capability !== 'video') throw unknownOutcome('Video peers did not attach.');
      this.captureJournals.scan();
      this.captureJournals.requireReady();
      const video = this.adapters(runtime).display?.video(image, false);
      if (!video) {
        cleaned = true; throw new ServiceError('Native video requires an operator-configured encoder and capture adapter.', 409, { code: 'capability_unsupported' });
      }
      const options = { fps: 30 as const, durationSeconds: Number(job.durationSeconds), bitRate: Number(job.bitRate) };
      // Capture ends with the session; stopping an early-cancelled recorder needs only the assignment,
      // and only the same assignment that started the capture.
      const sameAssignment = this.assignmentUnchanged(machine);
      const recording = channel, live = () => !context.signal.aborted && recording.open;
      if (!live()) throw new ServiceError('Video authorization ended before capture.', 410);
      const livePending = this.queuedCapture('live', machineId) || this.queues.live?.some(view => view.machineId === machineId);
      const liveUnproven = this.unprovenCapture('live', machineId);
      const recordingPending = this.unprovenCapture('video', machineId, recordingId);
      this.captureJournals.requireReady();
      if (livePending) throw captureConflict('live');
      if (liveUnproven) throw captureCleanupUnproven();
      if (recordingPending) throw captureConflict('record');
      release = this.liveHub.reserveRecording(machineId);
      // Record native dispatch intent before opening the source.
      this.captureJournals.save('video', recordingId, { generation: job.generation, machineId, state: 'started' });
      const requireDispatch = this.captureDispatch;
      const dispatch = () => this.authorizeCaptureDispatch({ id: recordingId, generation }, live, requireDispatch);
      const record = async (recording: SessionChannel, allowed: () => boolean) => {
        if (!allowed()) throw new ServiceError("Video authorization ended before capture.", 410);
        await dispatch();
        captureStarted = true;
        const source = await video.openSource(machine, image, folder, options, allowed, () => this.machineAuthorized(machineId) && sameAssignment(), dispatch);
        await serveMobileVideo(recording, source, video.openEncoder, video.encoder, options, allowed,
        (positive, parts) => { cleaned = positive; hostCleaned = parts.encoder; },
        async () => {
          this.captureJournals.save('video', recordingId, { generation, machineId, state: 'finished', cleaned: true });
          // Drain snapshots that could still say "started". Later heartbeats can
          // report the saved finish even while the prepare request is outstanding.
          await this.captureTraffic;
          this.captureJournals.scan();
          this.captureJournals.requireReady();
          if (!requireDispatch) return;
          const response = await this.transport.request('POST', `/v1/hosts/${identity.id}/video-sessions/${recordingId}/finish`,
            { generation, cleaned: true, prepareFinish: true }, identity.credential, this.stopController.signal);
          if (response.prepared !== true) throw unknownOutcome('The controller did not accept the recording finish proof.');
          this.captureJournals.scan();
          this.captureJournals.requireReady();
        });
      };
      const ctx = this.controllerCapabilityContext(machine, context, live);
      const adapter = this.targetAdapters(runtime, image, runtime, { display: {
        offered: (_ctx, operation) => operation === "record",
        record: (authority, _request, channel) => record(channel, () => adapterAuthorized(authority)),
      } }).display;
      if (adapter?.descriptor(ctx).operations.includes("record")) await adapter.record!(ctx, { id: recordingId, ...options }, recording);
      else await record(recording, live);
      ackReceived = true;
      cleaned = true;
    } catch (error) {
      if (!captureStarted || captureNotRunning(error)) cleaned = true;
      const refusal = error instanceof ServiceError && ['device_live_view_active', 'device_recording_active', 'capture_cleanup_unproven', 'capture_journal_uncertain'].includes(error.code);
      try {
        if (channel && this.captureJournals.blocked) await this.sendCaptureRefusal(channel, captureJournalRefusal());
        else if (channel && refusal) await this.sendCaptureRefusal(channel, error);
        else await channel?.sendControl({ type: 'error', code: 'session_incomplete', message: 'Native video capture did not complete.', outcome: 'unknown' });
      } catch { /* A disconnected viewer receives no completion proof. */ }
    } finally {
      channel?.close();
      const hostOnly = !cleaned && leased && hostCleaned, delivery = ackReceived ? { ackReceived: true } : {};
      try {
        if (!this.captureJournals.blocked) this.captureJournals.save('video', recordingId,
          { generation, machineId, state: cleaned ? 'finished' : 'unknown', cleaned, ...(hostOnly ? { hostCleaned: true } : {}), ...(unclaimed ? { unclaimed: true } : {}), ...delivery });
      } finally { release?.(); }
      if (!this.captureJournals.blocked && !unclaimed && (cleaned || hostOnly)) {
        try { await this.reportVideoReceipt('video', machineId, recordingId, generation); }
        catch { this.log('Video cleanup receipt was not acknowledged; its reservation is retained.'); }
      }
    }
  }
  private async deadlines(): Promise<void> {
    const fenced = this.guard.fencedMachines();
    for (const [key, work] of this.active) if ([...fenced].some(id => key.endsWith(`:${id}`))) work.controller.abort();
    for (const machine of this.guard.assignments(this.assignments)) {
      if (!machine.lease || this.coldFenced(machine)) continue;
      const id = String(machine.id), key = `fence:${id}`;
      if (this.active.has(key)) continue;
      const { runtime, image, folder } = this.context(machine);
      if (!runtime.refreshExecution) continue;
      this.launch(key, () => !this.closed, async () => {
        const report = await runtime.refreshExecution!(machine, image, folder, () => this.guard.authorization(id, String(object(machine.lease).id)));
        if (report && !machine.leaseCleanup) this.publish(this.reports, id, report);
      });
    }
  }
  private async cleanupStep(): Promise<void> {
    for (const machine of this.guard.assignments(this.assignments)) {
      if (!machine.leaseCleanup || this.coldFenced(machine)) continue;
      const id = String(machine.id), key = `cleanup:${id}`, intent = object(machine.leaseCleanup);
      if (this.active.has(key) || this.clock.wall() < Math.max(this.cleanupDue.get(id) ?? 0, Number(intent.notBefore ?? 0))) continue;
      this.launch(key, () => !this.closed, async () => {
        const report = await this.reconcile(machine); this.publish(this.reports, id, report);
        const cleanup = object(report.leaseCleanup);
        this.cleanupDue.set(id, this.clock.wall() + (cleanup.state === "complete" ? 1 : Math.min(60, 2 ** Math.min(6, Number(cleanup.attempt)))));
      });
    }
  }
  captureHealth(): RecordValue {
    const cold = this.cold.journalIssues();
    if (!this.captureJournals.blocked && !cold.length) return this.health;
    const checks = [...(this.health.checks as RecordValue[])].slice(0, 48);
    if (this.captureJournals.blocked) {
      const detail = [...this.captureJournals.issues].slice(0, 8).map(([path, reason]) => `${JSON.stringify(path)}: ${reason}`).join(' ');
      checks.push({ id: 'capture-journals', label: 'Capture admission', status: 'warning',
        detail: `${detail.slice(0, 930)} See runner logs for the full list.` });
    }
    if (cold.length) checks.push({ id: "cold-journals", label: "Cold storage custody", status: "warning",
      detail: `Fenced by invalid cold state: ${cold.slice(0, 20).join(", ")}.` });
    return { ...this.health, status: this.health.status === 'passed' ? 'warning' : this.health.status, checks,
      ...(this.captureJournals.blocked ? { capabilities: { captureJournalsReady: false } } : {}) };
  }
  async checkEnvironment(): Promise<void> {
    this.captureJournals.scan();
    const checks: RecordValue[] = [];
    if (this.moduleRegistry) {
      const current = new Map(await this.moduleRegistry.check());
      for (const [name, result] of this.localStartupChecks ?? []) if (result.state === "unavailable") current.set(name, result);
      this.localChecks = current;
      checks.push(...this.moduleHealthChecks());
    } else for (const runtime of this.runtimes.values()) {
      try { const result = await this.adapters(runtime).lifecycle.check(); if (this.stopController.signal.aborted) return; checks.push({ id: runtime.kind, label: `${runtime.kind} runtime`, detail: "Provider prerequisite validation completed.", status: objectOrStatus(result) }); }
      catch { checks.push({ id: runtime.kind, label: `${runtime.kind} runtime`, status: "failed", detail: "Runtime diagnostics failed; inspect private configuration." }); }
    }
    if (!this.stopController.signal.aborted) this.health = { status: checks.some(c => c.status === "failed") ? "failed" : "passed", checkedAt: this.clock.wall(), checks };
    this.refreshBaselines();
  }
  private moduleHealthChecks(): RecordValue[] {
    const checks: RecordValue[] = [...this.localChecks ?? []].flatMap(([name, result]) => {
      const module = this.localModules.get(name);
      return module instanceof RuntimeModule ? [{ id: module.kind, label: module.kind + " runtime",
        detail: "Provider prerequisite validation completed.", status: result.state === "unavailable" ? "failed" : "passed" }] : [];
    });
    const apple = this.config.standalone && this.runtimes.get("apple");
    if (apple instanceof AppleProvider) {
      const available = apple.localStorageHelperAvailable();
      checks.push({ id: "apple-native-helper", label: "Apple native storage helper",
        status: available ? "passed" : "failed",
        detail: available ? "Apple native storage helper is executable."
          : "Install an executable apple-native-helper to enable local Apple machine creation and deletion." });
    }
    return checks;
  }
  async collectResources(): Promise<void> {
    const cores = cpus(), cpuCount = cores.length, idle = cores.reduce((n, c) => n + c.times.idle, 0), total = cores.reduce((n, c) => n + Object.values(c.times).reduce((a, b) => a + b, 0), 0);
    const previous = this.hostCpu; this.hostCpu = { idle, total };
    const usage = process.cpuUsage(), birth = this.processBirth;
    const observations: ProcessObservation[] = [{ pid: process.pid, birth, name: "runner", userSeconds: usage.user / 1e6, systemSeconds: usage.system / 1e6, rssBytes: process.memoryUsage().rss, category: "services", verify: () => true }];
    const unavailable = new Set<UsageCategory>();
    for (const machine of this.assignments) {
      const category: UsageCategory = mobileGuest(object(machine.template)) ? "simulators" : "virtualMachines";
      try {
        const { runtime, image, folder } = this.context(machine);
        if (!runtime.resourceProcesses) { if (machine.observed !== "stopped") unavailable.add(category); continue; }
        const collected = await runtime.resourceProcesses(machine, image, folder);
        for (const value of collected) {
          const p = object(value);
          // Provider attribution must carry its own post-sample identity check.
          if (typeof p.verify !== "function" || ![p.pid, p.birth, p.userSeconds, p.systemSeconds, p.rssBytes].every(n => typeof n === "number" && Number.isFinite(n))) { unavailable.add(category); continue; }
          observations.push({ ...(p as unknown as ProcessObservation), category });
        }
      } catch { unavailable.add(category); }
    }
    let disk: RecordValue = { diskTotalGiB: null, diskFreeGiB: null };
    try { const sample = statfsSync(String(this.config.storage ?? this.state)); disk = { diskTotalGiB: sample.blocks * sample.bsize / 2 ** 30, diskFreeGiB: sample.bavail * sample.bsize / 2 ** 30 }; } catch { /* Missing telemetry remains unknown. */ }
    const sample = validateSample({ scope: "host", domain: hostname().slice(0, 100), sampledAt: this.clock.wall(), cpuCount, cpuPercent: previous && total > previous.total ? Math.max(0, Math.min(100, 100 * (1 - (idle - previous.idle) / (total - previous.total)))) : null, memoryTotalMiB: totalmem() / 2 ** 20, memoryAvailableMiB: freemem() / 2 ** 20, ...disk, canaveral: this.usage.collect(observations, cpuCount, this.clock.now(), unavailable, true) });
    if (!this.stopping) this.resourceSample = sample;
  }
  /** Admission only: existing operations keep their original authorization and signals. */
  get updateAdmissionFenced(): boolean { return this.updateAdmissionBlocked; }
  fenceUpdateAdmission(): void { this.updateAdmissionBlocked = true; }
  resumeUpdateAdmission(): void { this.updateAdmissionBlocked = false; }
  private idleEligible(): boolean {
    return this.fresh() && !this.closed && !this.localAdmission?.busy() && !this.cold.hasWork() && this.active.size === 0 && this.updateExternalWork === 0 && (this.liveCaptures?.idle ?? true) &&
      Object.values(this.queues).every(queue => queue.length === 0) &&
      [this.reports, this.deviceReports, this.inferenceReports, this.imageReports, this.sessionReports, this.hostOperationReports].every(reports =>
        [...reports.values()].every(r => ["stopped", "succeeded", "failed", "cancelled"].includes(String(r.state)) && (r.stopped === undefined || r.stopped === true) && !["pending", "unknown"].includes(String(r.cleanup))));
  }
  private retainedAssignments(current: RecordValue[]): Map<string, RecordValue> {
    const retained = new Map(this.updateAssignments);
    for (const [id, record] of this.guard.records) {
      if (record.retired) retained.delete(id);
      else if (!retained.has(id) || record.fenced) retained.set(id, record.fenced ? { ...record.machine, desired: "stopped" } : record.machine);
    }
    for (const machine of current) retained.set(String(machine.id), machine);
    return retained;
  }
  private machineRoots(): Set<string> {
    return new Set([this.state, ...[...this.runtimes.values()].map(r => r.state ?? this.state)].map(state => resolve(state, "machines")));
  }
  private settledAdministrativeStop(machine: RecordValue): boolean {
    return machine.desired === "stopped" && !machine.lease && !machine.warm && !machine.leaseCleanup &&
      !machine.deletion && !machine.powerOffRequest && this.reports.get(String(machine.id))?.state === "stopped";
  }
  private async inspectStopped(retained: Map<string, RecordValue>, readOnly = false, current = () => true): Promise<IdleReceipt> {
    if ([...retained.values()].some(m => m.desired !== "stopped")) return NOT_IDLE;
    // Kubernetes admin VM probes and routine reconciliation take the same
    // exclusive libvirt journal lock. Let rechecks already holding it finish.
    const reserved = this.kubernetes ? [...retained].filter(([, machine]) => this.settledAdministrativeStop(machine)).map(([id]) => id) : [];
    if (reserved.some(id => this.stopInspections.has(id))) return NOT_IDLE;
    for (const id of reserved) this.stopInspections.add(id);
    const epoch = this.updateEpoch;
    const valid = () => epoch === this.updateEpoch && this.fresh() && current();
    try {
      const rechecks = reserved.flatMap(id => {
        const active = this.active.get(`machine:${id}`);
        return active ? [active.promise] : [];
      });
      if (rechecks.length) await Promise.all(rechecks);
      if (!valid() || !this.idleEligible()) return NOT_IDLE;
      let inspected = 0;
      for (const machine of retained.values()) {
        if (readOnly && inspected++ % 32 === 0) await yieldWork();
        if (!valid()) return NOT_IDLE;
        const { runtime, image, folder } = this.context(machine);
        if (!helpersClosed(machine, folder)) return NOT_IDLE;
        const stopped = runtime.updateStopped ? await runtime.updateStopped(machine, image, folder, readOnly) :
          runtime.confirmExecutionStopped?.(machine, folder, readOnly)?.executionStopped === true;
        if (!stopped || !valid()) return NOT_IDLE;
      }
      return this.idleEligible() ? { idle: true, workloadsStopped: true } : NOT_IDLE;
    } finally {
      for (const id of reserved) this.stopInspections.delete(id);
    }
  }
  async updateIdle(readOnly = false): Promise<IdleReceipt> {
    if (!this.idleEligible()) return NOT_IDLE;
    const epoch = this.updateEpoch;
    const retained = new Map(this.updateAssignments);
    for (const machine of this.guard.assignments(this.assignments)) retained.set(String(machine.id), machine);
    for (const [id, machine] of retained) if (this.coldFenced(machine)) retained.delete(id);
    if (this.kubernetes && [...retained.values()].some(machine => machine.leaseCleanup || machine.deletion)) return NOT_IDLE;
    try {
      // Unknown older local assignment directories cannot be inferred stopped from an empty heartbeat.
      for (const root of this.machineRoots()) {
        noLinks(root);
        if (present(root) && readdirSync(root).some(id => {
          const bookkeeping = machineBookkeeping(root, id);
          return bookkeeping === undefined ?
            !retained.has(id) && !this.guard.records.get(id)?.retired && !this.retiredLocalJournal(join(root, id), id) :
            bookkeeping === "unexpected";
        })) return NOT_IDLE;
      }
      if (!(await this.inspectStopped(retained, readOnly)).workloadsStopped) return NOT_IDLE;
      if (!readOnly) {
        // Only stopped assignments reach helper closure; a live VM is never closed for an update.
        await this.sweepAccess(new Set());
        for (const machine of retained.values()) await this.context(machine).runtime.closeShells?.(machine);
      }
    } catch { return NOT_IDLE; }
    return epoch === this.updateEpoch && this.idleEligible() ? { idle: true, workloadsStopped: true } : NOT_IDLE;
  }
  private inspectMaintenance(): void {
    const challenge = this.maintenanceChallenge;
    if (this.closed || !challenge || this.inspectingMaintenance) return;
    this.inspectingMaintenance = true;
    // Inventory and provider probes never run on the heartbeat's critical path.
    void yieldWork().then(async () => {
      if (challenge !== this.maintenanceChallenge || !this.fresh()) return;
      const result = await this.collectMaintenance(challenge);
      if (result && challenge === this.maintenanceChallenge && this.fresh()) this.maintenanceProof = { challenge, ...result };
    }).catch(() => this.log("Host maintenance inspection failed; no proof was sent.")).finally(() => {
      this.inspectingMaintenance = false;
      if (challenge !== this.maintenanceChallenge) this.inspectMaintenance();
    });
  }
  private async collectMaintenance(challenge: MaintenanceFence): Promise<{ proof: MaintenanceProof; epoch: number } | undefined> {
    const current = this.assignments, retained = this.retainedAssignments(current);
    for (const [id, machine] of retained) if (this.coldFenced(machine)) retained.delete(id);
    const assignments: MaintenanceProof["inventory"]["assignments"] = [];
    const knownFolders = new Set<string>(), knownStorage = new Set<string>(), knownQuarantines = new Set<string>();
    const unexpected = new Set<string>(), issues: string[] = [];
    let complete = true;
    for (const { id, machine } of this.localAdmission?.list() ?? []) {
      try {
        const { runtime, folder } = this.context(machine), root = maintenanceStorageRoot(runtime);
        knownFolders.add(resolve(folder));
        if (root) {
          knownStorage.add(join(root, id));
          if (machine.localDeletionId) knownQuarantines.add(join(root, `.removing-${id}-${identifier(machine.localDeletionId)}`));
        }
      } catch { complete = false; }
    }
    for (const machine of current) {
      if (assignments.length % 32 === 0) await yieldWork();
      if (challenge !== this.maintenanceChallenge || !this.fresh()) return;
      const id = identifier(machine.id);
      if (this.coldFenced(machine)) continue;
      let storage: StoragePresence = "unknown", stopProof: "native" | "unsupported" = "unsupported";
      try {
        const { runtime, image, folder } = this.runtimeContext(machine);
        knownFolders.add(resolve(folder));
        const root = maintenanceStorageRoot(runtime);
        if (root) {
          knownStorage.add(join(root, id));
          for (const intent of this.adapters(runtime).lifecycle.quarantineIntents(machine)) {
            const receipt = object(intent ?? {});
            if (["queued", "pending", "running", "blocked", "unknown", "uncertain"].includes(String(receipt.state))) {
              knownQuarantines.add(join(root, `.removing-${id}-${identifier(receipt.id)}`));
            }
          }
        }
        if (runtime.updateStopped || runtime.confirmExecutionStopped) stopProof = "native";
        storage = await maintenanceStorage(machine, image, folder, runtime);
      } catch { /* A broken or foreign path cannot prove storage presence or absence. */ }
      assignments.push({ id, storage, stopProof });
    }
    // A deleted administrative assignment can leave a journal in its local
    // directory. Only a matching completion receipt and absent backing storage
    // explain it after the controller stops delivering that assignment.
    const currentIds = new Set(assignments.map(a => a.id));
    let checkedRetirements = 0;
    for (const [id, machine] of retained) {
      if (currentIds.has(id) || !machine.deletion) continue;
      if (checkedRetirements++ % 32 === 0) await yieldWork();
      if (challenge !== this.maintenanceChallenge || !this.fresh()) return;
      try {
        const { runtime, image, folder } = this.context(machine), root = runtime.config?.storage;
        const receipt = readOwnedRecord(join(folder, "deletion.json"));
        const fingerprint = runtime.deletionFingerprint?.(machine, image) ?? assignmentFingerprint(machine);
        if (receipt.state !== "complete" || receipt.id !== object(machine.deletion).id || (receipt.machineId ?? receipt.machine_id) !== id || receipt.fingerprint !== fingerprint ||
            typeof root !== "string" || !isAbsolute(root) || ownedDirectory(join(root, id))) continue;
        knownFolders.add(resolve(folder)); retained.delete(id);
      } catch { /* Retain assignments with unconfirmed retirement. */ }
    }
    const scan = await this.scanRoots({ folders: knownFolders, storage: knownStorage, quarantines: knownQuarantines }, () => challenge === this.maintenanceChallenge && this.fresh());
    if (!scan) return;
    for (const found of scan.found) {
      if (found.storage || !this.retiredLocalJournal(found.path, found.name)) unexpected.add(found.name);
    }
    if (!scan.complete) { complete = false; issues.push("Local journal or provider storage inventory could not be completed."); }
    const epoch = this.updateEpoch;
    const receipt = complete && !unexpected.size && assignments.every(a => a.storage === "present" || a.storage === "unsupported" || a.storage === "notMaterialized") ?
      await this.inspectStopped(retained, true, () => challenge === this.maintenanceChallenge) : NOT_IDLE;
    return { proof: { ...challenge, ...receipt, inventory: { complete, assignments, unexpected: [...unexpected].sort() }, issues }, epoch };
  }
  /** Directory entries under the journal and provider storage roots that no known assignment
   * explains. Shared by the maintenance proof and the storage inspection; it changes nothing. */
  private async scanRoots(known: { folders: Set<string>; storage: Set<string>; quarantines: Set<string> }, live: () => boolean):
    Promise<{ complete: boolean; found: { name: string; path: string; storage: boolean; quarantine: boolean }[] } | undefined> {
    const journalRoots = this.machineRoots(), storageRoots = new Set([...this.runtimes.values()].map(maintenanceStorageRoot).filter(root => root !== undefined));
    const names = new Set<string>(), found: { name: string; path: string; storage: boolean; quarantine: boolean }[] = [];
    let complete = true, entries = 0;
    for (const root of new Set([...journalRoots, ...storageRoots])) {
      try {
        if (!ownedDirectory(root)) continue;
        const before = lstatSync(root);
        for await (const entry of await opendir(root)) {
          if (!live()) return undefined;
          if (++entries > 20_000) { complete = false; break; }
          const bookkeeping = journalRoots.has(root) ? machineBookkeeping(root, entry.name) : undefined;
          const coldStage = /^\.cold-restore-([a-f0-9-]{36})-[1-9][0-9]*$/.test(entry.name);
          const quarantine = removalQuarantine.test(entry.name);
          if (bookkeeping === "owned" || bookkeeping === undefined && !coldStage && !quarantine && !entry.isDirectory() && !entry.isSymbolicLink()) continue;
          const path = join(root, entry.name);
          if (quarantine && entry.isDirectory() && known.quarantines.has(path)) continue;
          // Retirement only explains an old journal, never backing storage that still exists.
          const unexplainedJournal = journalRoots.has(root) && !known.folders.has(path) && !this.guard.records.get(entry.name)?.retired;
          const unexplainedStorage = storageRoots.has(root) && !known.storage.has(path) && storageId.test(entry.name);
          if (bookkeeping !== "unexpected" && !coldStage && !quarantine && !unexplainedJournal && !unexplainedStorage) continue;
          if (names.size >= 100 && !names.has(entry.name) || entry.name.length > 200) { complete = false; break; }
          names.add(entry.name); found.push({ name: entry.name, path, storage: storageRoots.has(root), quarantine });
        }
        noLinks(root);
        const after = lstatSync(root);
        if (after.dev !== before.dev || after.ino !== before.ino || after.mtimeMs !== before.mtimeMs) complete = false;
      } catch { complete = false; }
      if (!complete) break;
    }
    return { complete, found };
  }
  /** Pressure is sampled on its own cadence, so a slow resource collection cannot age it. */
  async samplePressure(): Promise<void> {
    if (!this.pressureMonitor) return;
    let sample: PressureSample;
    try { sample = await (this.dependencies.pressureSample ?? (() => this.readPressure()))(); }
    catch { sample = { memory: null, disk: null }; }
    const report = this.pressureMonitor.observe(sample, this.clock.now(), this.clock.wall());
    if (!this.stopping) this.pressureReport = { ...report, gates: this.pressureGates };
  }
  private async readPressure(): Promise<PressureSample> {
    let memory: PressureSample["memory"], disk: PressureSample["disk"] = null;
    try { memory = await readMemorySignal(); } catch { memory = null; }
    try {
      // The tightest filesystem among the host's storage roots decides. A root that does not
      // exist yet is measured through its nearest existing parent.
      const roots = [this.config.storage ?? this.state, ...[...this.runtimes.values()].map(runtime => runtime.config?.storage)].filter((root): root is string => typeof root === "string" && isAbsolute(root));
      for (let root of new Set(roots.length ? roots : [this.state])) {
        while (!present(root) && dirname(root) !== root) root = dirname(root);
        const sample = statfsSync(root), next = { freeGiB: sample.bavail * sample.bsize / 2 ** 30, totalGiB: sample.blocks * sample.bsize / 2 ** 30 };
        if (!disk || next.freeGiB < disk.freeGiB) disk = next;
      }
    } catch { disk = null; }
    return { memory, disk };
  }
  /** Devices with work this host can see but the controller may not, such as a local viewer:
   * busy now, or busy at some point since the last delivered heartbeat. */
  private busyMachines(): string[] {
    const busy = new Set<string>([...this.deviceMachines, ...this.recentlyBusy]);
    for (const key of this.active.keys()) {
      const [kind, id] = key.split(":");
      if (kind === "video" || kind === "display") { const job = this.queues[kind]?.find(entry => entry.id === id); if (job) busy.add(String(job.machineId)); }
    }
    // Local connector work is not attributed to one device, so it holds every running one.
    if (this.updateExternalWork > 0) for (const machine of this.assignments) if (machine.desired === "running") busy.add(String(machine.id));
    for (const id of busy) this.recentlyBusy.add(id);
    return [...busy].sort();
  }
  /** Mobile hosts advertise their upkeep capability, idle-stop policy and locally busy devices. */
  private upkeepReport(): RecordValue | undefined {
    const mobile = [...this.runtimes.values()].filter(runtime => this.adapters(runtime).lifecycle.mobileUpkeep);
    if (!mobile.length) return undefined;
    return { version: 1, platforms: mobile.filter(runtime => runtime.runtimeOperation).map(runtime => runtime.kind).sort(), idleStop: this.idlePolicy, busy: this.busyMachines() };
  }
  /** Reports every operation this runner holds but has not started as failed, so the controller
   * records that it never ran. An operation with a journal started earlier: it keeps the outcome
   * its journal holds, or `unknown` when it was interrupted, and is never run again. */
  private declineHostOperations(code: string, detail: string, expiredOnly = false): void {
    for (const task of this.queues.hostOperations ?? []) {
      const id = identifier(task.id), path = join(this.state, "work", "hostOperations", `${id}.json`);
      if (this.active.has(`upkeep:${id}`) || TERMINAL.has(String(this.hostOperationReports.get(id)?.state))) continue;
      if (present(path)) {
        if (!expiredOnly) this.publish(this.hostOperationReports, id, (readRecord(path) as unknown as DurableWork).report ?? { state: "unknown", detail: "Work was interrupted after dispatch; its effect is not replayed." });
        continue;
      }
      if (expiredOnly && this.clock.wall() < Number(task.startBy)) continue;
      this.publish(this.hostOperationReports, id, { state: "failed", result: { code, detail } });
    }
  }
  private stepHostOperations(): void {
    // An operation the controller stopped waiting for must not start late, and one still waiting
    // for its lane says so at once instead of ending unknown at its deadline.
    this.declineHostOperations("expired", "The start window ended before this host began the operation.", true);
    for (const task of this.queues.hostOperations ?? []) {
      const id = identifier(task.id), key = `upkeep:${id}`, kind = String(task.kind), args = object(task.arguments ?? {});
      if (this.active.has(key) || TERMINAL.has(String(this.hostOperationReports.get(id)?.state))) continue;
      // One install or removal per platform, one listing per platform and one storage operation at a time.
      const lane = kind === "runtime-list" ? `list:${String(args.platform)}` : kind.startsWith("runtime-") ? `change:${String(args.platform)}` : "storage";
      if ([...this.upkeepLanes.values()].includes(lane)) continue;
      const path = join(this.state, "work", "hostOperations", `${id}.json`);
      const authorized = (): boolean => this.fresh() && this.queues.hostOperations!.some(operation => operation.id === id);
      this.upkeepLanes.set(key, lane);
      this.launch(key, authorized, async context => {
        try {
          if (!present(path) && this.clock.wall() >= Number(task.startBy)) { this.publish(this.hostOperationReports, id, { state: "failed", result: { code: "expired", detail: "The start window ended before this host began the operation." } }); return; }
          await this.durableWork("hostOperations", task, this.hostOperationReports, c => this.hostOperation(task, c), context);
        } finally { this.upkeepLanes.delete(key); }
      });
    }
  }
  private async hostOperation(task: RecordValue, context: HostWorkContext): Promise<RecordValue> {
    const id = identifier(task.id), kind = String(task.kind), args = object(task.arguments ?? {});
    const authorized = (): boolean => !context.signal.aborted && context.authorized();
    const interrupted = { state: "failed", result: { code: "interrupted", detail: "Authorization ended during the inspection; nothing was changed." } };
    if (kind === "storage-inspect") { const inventory = await this.inspectStorage(authorized); return inventory ? { state: "succeeded", result: inventory } : interrupted; }
    if (kind === "storage-purge") return this.purgeStorage(id, args, authorized);
    const runtime = this.runtimes.get(String(args.platform));
    if (!runtime?.runtimeOperation) return { state: "failed", result: { code: "upkeep_unsupported", detail: "This host has no runtime manager for that platform." } };
    const timeoutSeconds = Math.max(1, Math.min(14_400, Number(task.timeoutSeconds) || 300));
    return { ...await runtime.runtimeOperation(kind, args, { authorized, timeoutSeconds,
      progress: update => { if (authorized() && this.hostOperationReports.get(id)?.state === "running") this.publish(this.hostOperationReports, id, { state: "running", progress: update }); },
      uses: name => this.runtimeUses(runtime, name) }) };
  }
  /** Configured templates (offered or retained: the host check needs each one's runtime) and
   * every assignment this host holds: those the controller delivers and unretired lease records.
   * Storage left behind by anything else is counted by the provider's own storage scan. */
  private runtimeUses(runtime: Runtime, name: string): string[] {
    const pins = (template: unknown): boolean => { const device = object(object(template).device ?? {}); return device.systemImage === name || device.runtime === name; };
    const uses: string[] = [];
    if ((Array.isArray(runtime.config?.templates) ? runtime.config.templates as unknown[] : []).some(pins)) uses.push("template");
    if (this.guard.assignments(this.assignments).some(machine => pins(machine.template))) uses.push("device");
    return uses;
  }
  /** Read-only report of storage and journals that no live owner on this host explains, with the
   * owning runtime's evidence for each. A live owner is an assignment the controller delivered on
   * the last heartbeat, or a lease record this runner has not retired. Only android and ios
   * storage can be proven; the caller must hold fresh controller contact. */
  async inspectStorage(live: () => boolean = () => true): Promise<RecordValue | undefined> {
    const held = new Map(this.guard.assignments(this.assignments).map(machine => [String(machine.id), machine])), known = { folders: new Set<string>(), storage: new Set<string>(), quarantines: new Set<string>() };
    for (const entry of this.localAdmission?.list() ?? []) held.set(entry.id, entry.machine);
    let complete = true;
    for (const machine of held.values()) {
      try {
        const { runtime, folder } = this.runtimeContext(machine), root = maintenanceStorageRoot(runtime);
        known.folders.add(resolve(folder));
        if (root) known.storage.add(join(root, identifier(machine.id)));
      } catch { complete = false; } // An assignment this host cannot place makes absence of an owner unprovable.
    }
    const scan = await this.scanRoots(known, live);
    if (!scan) return undefined;
    complete &&= scan.complete;
    const runtimes = new Map([...this.runtimes.values()].map(runtime => [maintenanceStorageRoot(runtime), runtime] as const));
    const entries: RecordValue[] = [];
    for (const found of scan.found) {
      if (!live()) return undefined;
      const stage = /^\.cold-restore-([a-f0-9-]{36})-[1-9][0-9]*$/.exec(found.name);
      const machineId = stage?.[1] ?? (found.quarantine ? found.name.slice(10, 46) : found.name), base = { name: found.name, machineId, root: found.storage ? "storage" : "journal" };
      if (stage || this.cold.fenced(machineId) || held.get(machineId)?.coldStorageFence) {
        entries.push({ ...base, kind: "cold-storage", owned: false, removable: false, reason: "cold_storage_custody" });
        continue;
      }
      if (!found.storage) { entries.push({ ...base, kind: "assignment-journal", owned: false, removable: false, reason: "journal_without_storage_proof" }); continue; }
      const runtime = runtimes.get(dirname(found.path)), kind = found.quarantine ? "removal-quarantine" : "device-storage";
      // A quarantine of an assignment this host still holds belongs to that assignment's own removal.
      if (held.has(machineId)) entries.push({ ...base, runtime: runtime?.kind ?? null, kind, owned: true, removable: false, reason: "assignment_retained" });
      else if (!runtime?.orphanEvidence) entries.push({ ...base, runtime: runtime?.kind ?? null, kind, owned: false, removable: false, reason: "unsupported_runtime" });
      else {
        const { hostId, ...evidence } = await runtime.orphanEvidence(found.name);
        // The receipt names the host identity its assignment was issued to, and an identity belongs
        // to one controller. Storage receipted for another identity is not this host's to remove.
        if (evidence.removable && hostId !== this.identity?.id) Object.assign(evidence, { removable: false, reason: "owner_receipt_differs", removes: undefined });
        // The assignment's own journal goes with its storage, and only when it records that same assignment.
        if (evidence.removable && this.orphanJournal(runtime, machineId, evidence.assignmentFingerprint)) evidence.removes = [...evidence.removes ?? [], "assignment-journal"];
        entries.push({ ...base, runtime: runtime.kind, ...evidence });
      }
    }
    // Registrations and simulators that carry an assignment's name without any storage: report only.
    const registries: Record<string, string> = {};
    for (const runtime of this.runtimes.values()) if (runtime.strayDevices) {
      try {
        for (const stray of await runtime.strayDevices()) if (!held.has(stray.machineId)) entries.push({ name: stray.name, machineId: stray.machineId, root: "registry", runtime: runtime.kind, kind: stray.kind, owned: false, removable: false, reason: "no_storage_or_receipt" });
        registries[runtime.kind] = "listed";
      } catch { registries[runtime.kind] = "unavailable"; }
    }
    for (const entry of entries) if (!complete && entry.removable === true) Object.assign(entry, { removable: false, reason: "inventory_incomplete", removes: undefined });
    // A journal is never named in a purge. It is listed with the storage entry that removes it.
    for (const entry of entries) if (entry.kind === "assignment-journal") {
      const storage = entries.find(candidate => candidate.root === "storage" && candidate.machineId === entry.machineId && candidate.removable === true);
      if (storage && (storage.removes as string[]).includes("assignment-journal")) Object.assign(entry, { removedWith: storage.name, reason: "removed_with_its_storage" });
      else if (storage) entry.reason = "journal_records_another_assignment";
    }
    return { complete, inspectedAt: this.clock.wall(), registries, entries: entries.map(entry => Object.fromEntries(Object.entries(entry).filter(([, value]) => value !== undefined))) };
  }
  /** Explicit administrator purge. Each named entry is inspected again and removed only as a
   * proven orphan; nothing is stopped, and an entry that cannot be proven is refused. */
  private async purgeStorage(requestId: string, args: RecordValue, live: () => boolean): Promise<RecordValue> {
    const inventory = await this.inspectStorage(live);
    if (!inventory) return { state: "failed", result: { code: "interrupted", detail: "Authorization ended before the purge; nothing was changed." } };
    if (inventory.complete !== true) return { state: "failed", result: { code: "inventory_incomplete", detail: "This host could not inspect its whole storage; nothing was removed." } };
    const results: RecordValue[] = []; let uncertain = false;
    for (const name of (Array.isArray(args.entries) ? args.entries : []).map(String)) {
      const entry = (inventory.entries as RecordValue[]).find(candidate => candidate.name === name && candidate.root === "storage");
      const runtime = [...this.runtimes.values()].find(candidate => candidate.kind === entry?.runtime);
      if (!entry || entry.removable !== true || !runtime?.purgeOrphan) { results.push({ name, state: "refused", reason: entry ? entry.reason : "not_found" }); continue; }
      if (!live() || this.localAdmission?.localOwns(String(entry.machineId)) || this.cold.fenced(String(entry.machineId))) { results.push({ name, state: "refused", reason: "interrupted" }); continue; }
      try {
        const proof = await runtime.purgeOrphan(name, requestId, this.identity?.id), journal = this.orphanJournal(runtime, String(entry.machineId), proof.assignmentFingerprint);
        if (journal) rmSync(journal, { recursive: true });
        results.push({ name, state: "removed", removed: [...proof.removed, ...(journal ? ["assignment-journal"] : [])] });
      } catch (error) {
        // A refusal precedes any change; any other failure may have removed part of the storage.
        if (error instanceof ServiceError && error.code === "orphan_refused") results.push({ name, state: "refused", reason: "evidence_changed" });
        else { uncertain = true; results.push({ name, state: "unknown" }); }
      }
    }
    return { state: uncertain ? "unknown" : "succeeded", result: { entries: results } };
  }
  /** The local journal directory of an orphan's assignment: only when it is this runner's own
   * and carries the fingerprint of the assignment that the storage's owner receipt bound. */
  private orphanJournal(runtime: Runtime, machineId: string, fingerprint: string | undefined): string | undefined {
    if (!fingerprint) return undefined;
    try {
      const folder = join(runtime.state ?? this.state, "machines", identifier(machineId));
      return ownedDirectory(folder) && readOwnedRecord(join(folder, "assignment.json")).fingerprint === fingerprint ? folder : undefined;
    } catch { return undefined; }
  }
  private retiredLocalJournal(folder: string, id: string): boolean {
    const entry = this.localAdmission?.retiredLocal(id);
    if (!entry || !entry.machine.localDeletionId) return false;
    try {
      const { runtime, folder: expected } = this.context(entry.machine);
      if (resolve(folder) !== expected) return false;
      const receipt = readOwnedRecord(join(folder, "assignment.json"));
      const deletion = readOwnedRecord(join(folder, "deletion.json"));
      const storage = runtime.config?.storage ?? this.config.storage;
      return receipt.origin === "local" && receipt.owner === entry.owner && receipt.fingerprint === assignmentFingerprint(entry.machine) &&
        deletion.state === "complete" && deletion.id === entry.machine.localDeletionId && (deletion.machineId ?? deletion.machine_id) === id &&
        typeof storage === "string" && isAbsolute(storage) && !present(join(storage, id));
    } catch { return false; }
  }
  async quiesceForUpdate(): Promise<{ idle: boolean; workloadsStopped: boolean; quiesced: boolean }> {
    requireManagedUpdates(this.config);
    this.fenceUpdateAdmission();
    const receipt = await this.updateIdle();
    return { ...receipt, quiesced: receipt.idle && receipt.workloadsStopped };
  }
  async start(signal?: AbortSignal): Promise<this> {
    if (!this.kubernetes || !signal) return this.startWorkers();
    signal.throwIfAborted();
    const startup = this.startWorkers();
    let stop: (() => void) | undefined;
    const interrupted = new Promise<never>((_, reject) => {
      stop = () => {
        this.fenceUpdateAdmission();
        this.stopController.abort();
        const fail = () => reject(shutdownIncomplete());
        void bounded(startup, this.shutdownGraceMs).then(fail, fail);
      };
      signal.addEventListener("abort", stop, { once: true });
    });
    try {
      const started = await Promise.race([startup, interrupted]);
      return signal.aborted ? await interrupted : started;
    } catch (error) {
      if (signal.aborted) return await interrupted;
      throw error;
    } finally { if (stop) signal.removeEventListener("abort", stop); }
  }
  private async startWorkers(): Promise<this> {
    if (this.started || this.closed) throw new ServiceError("Host runner cannot be started twice.", 409);
    modelConfig(this.config);
    this.lock = new StateLock(join(this.state, "host-runner.sqlite")); this.started = true;
    try {
      // Load the lease checkpoint under the state lock before enrollment can publish a new identity.
      this.leaseGuard ??= new LeaseGuard(this.state, this.clock);
      if (this.localConfig || LocalAdmission.exists(this.state)) {
        this.localAdmission = new LocalAdmission(this.state, resourceVector(this.offer.capacity));
        this.localAdmission.recoverController(this.retainedAssignments([]).values());
      }
      this.captureJournals.scan();
      try { removeRememberedSocket(this.state); }
      catch (error) {
        if (this.localConfig) throw error;
        (this.dependencies.log ?? console.warn)("Remembered local API socket could not be removed safely.");
      }
      if (this.kubernetes) await this.connect();
      for (const image of this.config.templates as RecordValue[]) if (image.source && !image.catalogueImageId) {
        const cache = imageCache(this.config, image);
        if (typeof cache !== "string") throw new ServiceError("Configure imageCache for verified base sources.", 400);
        image.image = await prepareImage(image.source, cache);
      }
      this.stopController.signal.throwIfAborted();
      await this.initializeProviders();
      this.stopController.signal.throwIfAborted();
      this.refreshBaselines();
      try { if (!this.kubernetes && !this.config.standalone) await this.connect(); } catch (error) { if (!this.identity || !this.guard.records.size && !this.cold.hasRetainedState()) throw error; this.log("Controller enrollment unavailable; enforcing retained assignment fences while reconnecting."); }
      this.stopController.signal.throwIfAborted();
      this.cold.tick();
      if (this.updateAdmissionBlocked) { await this.poll(); if (!this.fresh()) throw unknownOutcome("Managed startup needs fresh authenticated controller contact."); }
      if (this.localAdmission) await this.initializeLocalMachines();
      if (this.localConfig) await this.startLocalApi();
      if (!this.config.standalone) this.loops.push(this.loop(async () => { try { await this.poll(); } catch { this.log("Host heartbeat failed; enforcing retained execution deadlines."); } }, this.pollInterval * 1000));
      this.loops.push(this.loop(() => this.step(), 100));
      if (this.localMachines) {
        const signal = this.localReconcileStop.signal;
        this.localReconcileLoop = this.loop(async () => {
          await this.localMachines!.reconcile(signal);
          await this.releaseMissingControllerReservations(signal);
        }, 5000, signal);
        this.loops.push(this.localReconcileLoop);
      }
      this.loops.push(this.loop(() => this.deadlines(), 100));
      this.loops.push(this.loop(() => this.cleanupStep(), 100));
      this.loops.push(this.loop(() => this.collectResources(), 5000));
      this.loops.push(this.loop(() => this.samplePressure(), 5000));
      if (this.localChecks) { this.checkRequested = false; this.nextCheck = this.clock.wall() + 60; }
      this.loops.push(this.loop(async () => { if (this.checkRequested || this.clock.wall() >= this.nextCheck) { this.checkRequested = false; this.nextCheck = this.clock.wall() + 60; await this.checkEnvironment(); } }, 1000));
      return this;
    } catch (error) { try { await this.closeWorkers(); } catch { this.log("Host startup cleanup was not fully confirmed."); } throw error; }
  }
  private async initializeLocalMachines(): Promise<void> {
    this.localChecks = this.localStartupChecks = await this.moduleRegistry!.start();
    const checks = this.moduleHealthChecks();
    this.health = { status: checks.some(check => check.status === "failed") ? "failed" : "passed", checkedAt: this.clock.wall(), checks };
    this.localMachines = new LocalMachines(this.localAdmission!, {
      prepare: (intent, owner) => this.prepareLocalMachine(intent, owner),
      runtime: (entry, lifecycle) => {
        const { runtime, image, folder } = this.context(entry.machine);
        const module = this.runtimeModules.get(runtime);
        const machine = { ...entry.machine, ready: entry.observed === "running" };
        const adapters = lifecycle && this.targetAdapters(runtime, image, this.accessBackend(machine), {
          lifecycle, display: this.displayBinding(runtime, true),
          ...(runtime.installArtifact && runtime.operate ? { artifacts: {
            upload: uploadLocalArtifact,
            installUploaded: async (ctx, { artifact }) => {
              const operation = { id: ctx.operationId, action: "install-uploaded", arguments: { artifact }, expiresAt: this.clock.wall() + 1800 };
              const allowed = () => adapterAuthorized(ctx);
              const report = await runtime.operate!(ctx.machine, ctx.image, ctx.folder, operation, allowed, async () => {
                const receipt = this.localMachines!.readyArtifact(entry, artifact);
                const source = await localArtifactSource(ctx, receipt).catch((error: unknown) => { throw markNotStaged(error); });
                try { return await runtime.installArtifact!(ctx.machine, ctx.image, ctx.folder, source, receipt.sha256, allowed); }
                finally { await source.close(); }
              });
              if (report.state !== "succeeded") throw unknownOutcome("Native app installation requires inspection.");
            },
            ...(runtime.inspectInstall ? { "inspect-install": (ctx: AdapterContext, args: { operation: string; artifact: string }) =>
              runtime.inspectInstall!(ctx.machine, ctx.image, args) } : {}),
          } } : {}),
        });
        return { context: { machine, image, folder },
          authorized: lifecycle => this.localCapabilityAuthority(entry, folder, lifecycle),
          adapters: this.dependencies.localCapabilityAdapters?.(module!, entry.machine) ?? adapters ?? {},
          canDelete: typeof runtime.removeOwnedStorage === "function" && (runtime.canDeleteLocal?.(image) ?? true) &&
            !this.appleLocalStorageHelperMissing(runtime) };
      },
      gate: cleanup => {
        if (this.closed || (!cleanup && (this.updateAdmissionBlocked || this.maintenanceFence))) {
          throw new ServiceError("Host maintenance admission is fenced.", 409, { code: "host_draining" });
        }
      },
      lifecycle: (entry, action, context) => this.reconcileLocal(entry, action, context),
      observe: (entry, context) => this.context(entry.machine).runtime.observeLocal?.(entry.machine, context.image, context.folder, context.authorized) ?? Promise.resolve(undefined),
    }, this.dependencies.log ?? console.warn);
  }

  private appleLocalStorageHelperMissing(runtime: Runtime): boolean {
    return this.config.standalone === true && runtime instanceof AppleProvider && !runtime.localStorageHelperAvailable();
  }

  private prepareLocalMachine(intent: RecordValue, ownerId: string): RecordValue {
    if (!this.config.standalone && !this.controllerAdmissionReady) throw new ServiceError("Awaiting the first authenticated controller assignment inventory.", 503);
    if (this.updateExternalWork || ([["inference", this.inferenceReports], ["images", this.imageReports]] as const).some(([kind, reports]) =>
      [...reports.values()].some(report => ["running", "unknown"].includes(String(report.state))) ||
      this.queues[kind]?.some(task => task.desired !== "cancelled" && !TERMINAL.has(String(reports.get(String(task.id))?.state))))) {
      throw new ServiceError("Controller work holds shared host capacity.", 409);
    }
    const id = identifier(intent.id), hostId = localHostIdentity(this.state);
    if (intent.blueprintId || intent.hostId && intent.hostId !== hostId) throw capabilityUnsupported("Local creation needs an installed host template.");
    const templates = this.offer.templates as RecordValue[];
    const template = templates.filter(value => value.id === intent.templateId &&
      (intent.templateRevision === undefined || value.revision === intent.templateRevision) &&
      (intent.arch === undefined || value.arch === intent.arch)).sort((a, b) => String(b.revision).localeCompare(String(a.revision)))[0];
    if (!template) throw new ServiceError("No matching installed host template.", 404);
    const machine = { ...intent, template, templateRevision: template.revision, arch: template.arch, hostId, ownerId,
      resources: localPlacementSize(template, intent.resources), desired: "running" };
    const { runtime, image } = this.context(machine);
    if (!this.runtimeModules.has(runtime) || this.localChecks?.get(configuredRuntimeName(this.config, image))?.state === "unavailable" ||
        this.appleLocalStorageHelperMissing(runtime) ||
        image.prepare || (template.preparationDriver ?? "none") !== "none" ||
        runtime.kind === "android" && this.offer.leaseTunnelProtocol === 1) throw capabilityUnsupported();
    for (const root of this.machineRoots()) {
      noLinks(root);
      if (present(join(root, id))) throw new ServiceError("Machine UUID already has a native ownership journal.", 409);
    }
    for (const backend of this.runtimes.values()) {
      const storage = backend.config?.storage ?? this.config.storage;
      if (typeof storage !== "string") continue;
      noLinks(storage);
      if (present(join(storage, id))) throw new ServiceError("Machine UUID already has native storage.", 409);
    }
    return machine;
  }

  private async releaseMissingControllerReservations(signal: AbortSignal): Promise<void> {
    const admission = this.localAdmission;
    if (!admission || !this.controllerAdmissionReady || !this.fresh()) return;
    for (const id of admission.missingControllerIds()) {
      if (signal.aborted || !this.fresh()) return;
      const machine = this.updateAssignments.get(id), lease = this.guard.records.get(id);
      if (!machine || (lease && !lease.retired) || this.active.size ||
          this.assignments.some(current => current.id === id) || this.coldFenced(machine)) continue;
      try {
        const { runtime, folder } = this.context(machine);
        if (await runtime.assignmentGone?.(id, machine, folder) !== true || signal.aborted || !this.fresh() ||
            this.active.size || this.assignments.some(current => current.id === id)) continue;
        if (admission.releaseMissingController(id)) {
          this.updateAssignments.delete(id);
          saveRecord(join(this.state, "update-assignments.json"), { machines: [...this.updateAssignments.values()] });
        }
      } catch { /* Missing or inconclusive native evidence leaves the reservation held. */ }
    }
  }

  private async reconcileLocal(entry: LocalMachine, action: "start" | "stop" | "delete",
    authority: AdapterContext): Promise<"running" | "stopped" | "starting" | "stopping" | "deleted"> {
    const { machine, owner, id } = entry, { runtime, image, folder } = this.context(machine);
    const module = this.runtimeModules.get(runtime)!;
    const authorized = () => !this.closed && !authority.signal.aborted && authority.authorized();
    if (!authorized() || this.coldFenced(machine)) throw unknownOutcome();
    this.updateEpoch++;
    privateDirectory(folder);
    const path = join(folder, "assignment.json"), fingerprint = assignmentFingerprint(machine);
    if (present(path)) {
      const receipt = readRecord(path);
      if (receipt.fingerprint !== fingerprint || receipt.origin !== "local" || receipt.owner !== owner ||
          receipt.leaseId != null || receipt.warmId != null) throw unknownOutcome();
    } else saveRecord(path, { fingerprint, origin: "local", owner });
    if (!authorized()) throw unknownOutcome();
    if (action === "delete") {
      const requestId = identifier(machine.localDeletionId);
      if (!runtime.removeOwnedStorage) throw capabilityUnsupported();
      // The provider proves both execution closure and verified owned storage removal.
      const proof = await runtime.removeOwnedStorage(machine, { ...image, _localAuthorized: authorized }, folder, requestId);
      if (!authorized() || proof.state !== "complete" || proof.id !== requestId || proof.machineId !== id) throw unknownOutcome();
      return "deleted";
    }
    if (present(join(folder, "deletion.json"))) throw unknownOutcome();
    const result = await this.moduleRegistry!.reconcile(module.name, {
      machine, image: { ...image, _coldAuthorized: authorized, _localAuthorized: authorized }, folder, authorized, signal: authority.signal,
    });
    const expected = action === "start" ? "running" : "stopped";
    const transition = action === "start" ? "starting" : "stopping";
    if (result.state === transition) return transition;
    if (result.state !== expected) throw unknownOutcome();
    return expected;
  }

  private async startLocalApi(): Promise<void> {
    const id = localHostIdentity(this.state);
    const modules = async () => {
      const checks = this.localChecks!;
      return [...this.localModules.values()].map(({ name, kind, capabilities }) => ({
        name, kind, capabilities, ...checks.get(name)!,
      }));
    };
    this.localListener = await listenLocalApi(this.state, this.localConfig!, {
      host: async () => ({
        id, version: 1, mode: this.config.standalone ? "standalone" : "enrolled",
        modules: (await modules()).map(({ name, kind, state }) => ({ name, kind, state })),
      }),
      inventory: () => inventoryOf(this),
      modules,
      route: this.localMachines!.route.bind(this.localMachines),
      upgrade: this.localMachines!.upgrade.bind(this.localMachines),
    });
  }
  private async loop(work: () => Promise<void>, interval: number, signal = this.stopController.signal): Promise<void> {
    while (!signal.aborted) {
      try { await work(); } catch { this.log("Host worker failed; retained state requires inspection."); }
      await delay(interval, signal);
    }
  }
  async wait(): Promise<void> { await Promise.all(this.loops); }
  close(): Promise<void> {
    return this.shutdown ??= this.kubernetes && this.started ? this.closeKubernetes() : this.closeWorkers();
  }
  private get shutdownGraceMs(): number { return (this.config.shutdownGraceSeconds ?? DEFAULT_SHUTDOWN_GRACE_SECONDS) * 1000; }
  private async awaitQuiescence(signal: AbortSignal): Promise<boolean> {
    while (!signal.aborted) {
      if ((await this.updateIdle(true)).workloadsStopped) return !signal.aborted;
      await delay(100, signal);
    }
    return false;
  }
  private async closeKubernetes(): Promise<void> {
    this.fenceUpdateAdmission();
    const quiescence = new AbortController();
    const proof = this.awaitQuiescence(quiescence.signal).catch(() => false);
    try {
      await bounded((async () => {
        // Set aside time for worker teardown even if a stop probe is slow.
        const budget = this.shutdownGraceMs - Math.min(20_000, Math.floor(this.shutdownGraceMs / 2));
        const stopped = await bounded(proof, budget).catch(() => false);
        quiescence.abort();
        await this.closeWorkers([proof]);
        if (!stopped) throw shutdownIncomplete();
      })(), this.shutdownGraceMs);
    } catch {
      this.stopController.abort();
      for (const work of this.active.values()) work.controller.abort();
      throw shutdownIncomplete();
    }
  }
  private async closeWorkers(quiescence: Promise<unknown>[] = []): Promise<void> {
    if (this.closed) return; this.closed = true;
    // Live captures stop first, while this runner still holds the authority to stop and prove
    // each guest recorder; afterwards a capture could only be left unknown. With no capture
    // running this is immediate, so a runner without viewers stops as promptly as before.
    let failed = false;
    const pending: Promise<unknown>[] = [];
    const cleanup = async (work: () => Promise<unknown>, timeout = 5000): Promise<void> => {
      try {
        const operation = work();
        pending.push(operation);
        await bounded(operation, timeout);
      } catch { failed = true; this.log("Host cleanup was not confirmed; inspect retained state."); }
    };
    this.localReconcileStop.abort();
    if (this.localListener || this.localMachines) await cleanup(() => Promise.all([
      this.localListener?.close(), this.localReconcileLoop?.then(() => this.localMachines?.close()),
      this.localReconcileLoop ? undefined : this.localMachines?.close(),
    ]));
    if (this.liveCaptures) await cleanup(() => this.liveCaptures!.close(), 20_000);
    this.stopController.abort();
    for (const work of this.active.values()) work.controller.abort();
    if (!this.moduleRegistry?.get(this.coldModule.name)) await cleanup(() => this.coldModule.close());
    if (this.remoteTerminals) await cleanup(() => this.remoteTerminals!.close());
    await cleanup(() => this.processes.close());
    await cleanup(() => this.sweepAccess(new Set()));
    for (const machine of this.leaseGuard?.assignments(this.assignments) ?? []) await cleanup(() => this.closeAccessShells(machine));
    if (this.outboundSessions) await cleanup(() => this.outboundSessions!.close());
    if (this.displayControls) await cleanup(async () => this.displayControls!.close());
    if (this.localDisplayControls) await cleanup(async () => this.localDisplayControls!.close());
    await cleanup(() => this.simulatorDisplays.close());
    if (this.moduleRegistry) await cleanup(async () => {
      const results = await this.moduleRegistry!.close();
      if ([...results.values()].some(result => result.status === "rejected" || !result.value.clean)) throw shutdownIncomplete();
    });
    for (const adapter of [this.guest, this.inferenceAdapter, this.imageAdapter, this.sessionAdapter, ...new Set([...this.runtimes.values(), ...this.retainedAccess])]) if (adapter?.close) {
      if (this.moduleRegistry && this.runtimeModules.has(adapter as Runtime)) continue;
      const lifecycle = this.runtimeModules.get(adapter as Runtime)?.adapters.lifecycle;
      await cleanup(() => lifecycle ? Promise.resolve(lifecycle.close()) : adapter.close!());
    }
    await cleanup(() => Promise.allSettled([...quiescence, ...this.loops, ...[...this.active.values()].map(w => w.promise)]));
    // A still-running in-process adapter could mutate state. Keep the lock until
    // that work settles; do not let another host adopt it after a timeout.
    const release = () => {
      this.localAdmission?.close(); delete this.localAdmission;
      this.lock?.close(); this.lock = undefined;
    };
    if (!failed) release();
    else { void Promise.allSettled(pending).then(release); throw shutdownIncomplete(); }
  }
}
function shutdownIncomplete(): ServiceError {
  return new ServiceError("Host shutdown was not fully confirmed.", 409, { code: "host_shutdown_incomplete", retryable: false, outcome: "unknown" });
}
function maintenanceResponse(value: unknown): MaintenanceFence | null {
  const envelope = object(value);
  if (envelope.version === 1) {
    if (envelope.phase === "open" && envelope.drainId === null && Object.keys(envelope).length === 3) return null;
    if (envelope.phase === "draining" || envelope.phase === "resumed") {
      const drainId = identifier(envelope.drainId);
      if (drainId === envelope.drainId) {
        if (envelope.phase === "resumed" && Object.keys(envelope).length === 3) return null;
        if (envelope.phase === "draining" && Object.keys(envelope).length === 4 && typeof envelope.challenge === "string" && /^[a-f0-9]{64}$/.test(envelope.challenge)) return { drainId, challenge: envelope.challenge };
      }
    }
  }
  throw new ServiceError("Invalid host maintenance response.", 400);
}
const storageIdPattern = "[a-f0-9]{8}(?:-[a-f0-9]{4}){3}-[a-f0-9]{12}";
const storageId = new RegExp(`^${storageIdPattern}$`);
const removalQuarantine = new RegExp(`^\\.removing-${storageIdPattern}-${storageIdPattern}$`);
function objectOrStatus(value: unknown): string { if (value === false) return "failed"; if (value && typeof value === "object" && "status" in value) return String((value as RecordValue).status); return "passed"; }
function records(value: unknown, label: string): RecordValue[] { if (!Array.isArray(value) || value.length > 10_000) throw new ServiceError(`Invalid ${label}.`, 400); return value.map(v => { const r = object(v); identifier(r.id); return r; }); }
function recordsWithoutIds(value: unknown): RecordValue[] { if (!Array.isArray(value)) throw new ServiceError("Invalid template catalogue.", 400); return value.map(object); }
function firstReport(reports: Map<string, RecordValue>, terminalOnly = false): RecordValue { const first = [...reports].find(([, report]) => !terminalOnly || ['succeeded','failed','unknown'].includes(String(report.state))); if (!first) return {}; reports.delete(first[0]); reports.set(first[0], first[1]); return { [first[0]]: first[1] }; }
function delay(ms: number, signal: AbortSignal): Promise<void> { return new Promise(r => { if (signal.aborted) { r(); return; } const done = (): void => { clearTimeout(timer); signal.removeEventListener("abort", done); r(); }; const timer = setTimeout(done, ms); signal.addEventListener("abort", done, { once: true }); }); }
async function bounded<T>(work: Promise<T>, ms: number): Promise<T> { let timer: NodeJS.Timeout | undefined; try { return await Promise.race([work, new Promise<never>((_, reject) => { timer = setTimeout(() => reject(unknownOutcome()), ms); })]); } finally { if (timer) clearTimeout(timer); } }
/** Start outbound workers. The caller owns signals and awaits close() on shutdown. */
export async function startHost(config: HostConfig, dependencies: HostDependencies = {}, signal?: AbortSignal): Promise<HostRunner> {
  const runner = new HostRunner(config, dependencies);
  return runner.start(signal);
}
export async function checkHost(config: HostConfig, dependencies: HostDependencies = {}, inventory = false): Promise<RecordValue> {
  const runner = new HostRunner(config, dependencies);
  try {
    await runner.initializeProviders();
    await runner.checkEnvironment();
    if (!inventory) {
      const report = runner.captureHealth(), platform = dependencies.platform ?? process.platform;
      const enabled = config.standalone || config.localApi !== undefined;
      const held = enabled ? 0 : LocalAdmission.heldMachineCount(runner.state);
      return { ...report, ...(held ? { localApi: { enabled: false, retainedMachines: held } } : {}),
        ...(enabled && platform === "win32" ? { localApi: { enabled: true, transport: "loopback", nativeAcceptance: "unverified" } } : {}) };
    }

    return await inventoryOf(runner);
  } finally { await runner.close(); }
}

async function inventoryOf(runner: HostRunner): Promise<RecordValue> {
    const filesystem = statfsSync(runner.state);
    const { status, checkedAt, checks } = runner.captureHealth();
    return {
      version: 1, status, checkedAt,
      machine: {
        scope: "host",
        platform: process.platform,
        architecture: process.arch,
        osRelease: release(),
        logicalCpuCount: cpus().length,
        availableParallelism: availableParallelism(),
        memoryTotalMiB: Math.floor(totalmem() / 2 ** 20),
        stateFilesystemAvailableBytes: filesystem.bavail * filesystem.bsize,
      },
      offer: runner.offer,
      runtimes: await runtimeInventory(runner.config, { platform: runner.dependencies.platform ?? process.platform }),
      installedImages: (runner.config.templates as RecordValue[]).map(normalizeTemplate),
      checks,
    };
}
/** CLI-compatible entry point, invoked by the main CLI rather than import side effects. */
export async function main(argv: string[] = process.argv.slice(2)): Promise<void> {
  if (argv[0] === "host") argv = argv.slice(1);
  const options: Record<string, string | boolean> = {};
  for (let i = 0; i < argv.length; i++) {
    const name = argv[i]!;
    if (name === "--allow-http" || name === "--standalone") options[name] = true;
    else if (["--config", "--setup-file", "--state", "--url", "--enrollment-token-file", "--ca-file"].includes(name) && argv[i + 1] && !argv[i + 1]!.startsWith("--")) options[name] = argv[++i]!;
    else throw new ServiceError("Host requires --config or --setup-file, --state and --url.", 400);
  }
  if (!options["--state"] || (!!options["--config"] === !!options["--setup-file"])) throw new ServiceError("Specify exactly one host config or setup file and a private state directory.", 400);
  const setup = options["--setup-file"] ? object(JSON.parse(readFileSync(String(options["--setup-file"]), "utf8")) as unknown) : undefined;
  const local = setup ? object(setup.config) : loadHostConfig(String(options["--config"]));
  const standalone = standaloneOptions(options["--standalone"], options["--url"] !== undefined, options["--setup-file"], options["--enrollment-token-file"] ?? process.env.CANAVERAL_ENROLLMENT_TOKEN_FILE);
  delete local.standalone;
  const token = options["--enrollment-token-file"] ? readFileSync(String(options["--enrollment-token-file"]), "utf8").trim() : setup?.enrollmentToken;
  const config: HostConfig = { ...local, ...standalone, url: standalone.standalone ? "" : text(setup?.controllerUrl ?? options["--url"], "controller URL", 8000), stateDir: String(options["--state"]), ...(setup ? {} : { coldStorageConfigFile: resolve(String(options["--config"])) }), allowHTTP: options["--allow-http"] === true, ...(token ? { enrollmentToken: secret(token) } : {}), ...(options["--ca-file"] ? { caFile: String(options["--ca-file"]) } : {}) };
  const controller = new AbortController();
  const stop = (): void => controller.abort();
  process.once("SIGINT", stop); process.once("SIGTERM", stop);
  try {
    const runner = await startHost(config, {}, controller.signal);
    if (!controller.signal.aborted) await new Promise<void>(done => controller.signal.addEventListener("abort", () => done(), { once: true }));
    await runner.close();
  } finally { process.removeListener("SIGINT", stop); process.removeListener("SIGTERM", stop); }
}
