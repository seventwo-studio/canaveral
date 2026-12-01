import { dispatchCapability } from "../modules/adapters/queued-dispatch.ts";
import type { LifecycleAuthority } from "../modules/adapters/lifecycle/index.ts";
import { randomUUID } from "node:crypto";
import { getSystemErrorMap, isDeepStrictEqual } from "node:util";
import type { IncomingMessage } from "node:http";
import type { Duplex } from "node:stream";
import { object, ServiceError } from "../../errors.ts";
import type { AdapterContext, CapabilityAdapters } from "../../protocol/capabilities/adapters.ts";
import { validateCapabilityDescriptor, validateTargetDescriptor, type TargetDescriptor } from "../../protocol/capabilities/descriptor.ts";
import { capabilityUnsupported } from "../../protocol/capabilities/errors.ts";
import { CAPABILITY_NAMES, type CapabilityName } from "../../protocol/capabilities/names.ts";
import { formatTarget, parseTarget } from "../../protocol/capabilities/target.ts";
import { machineRequestId, validateMachineRequest } from "../../protocol/local-api-machine.ts";
import { exact } from "../../protocol/session-protocol.ts";
import { uuid } from "../../protocol/transfers.ts";
import type { RecordValue } from "../../runtime-process.ts";
import type { LocalAdmission, LocalMachine } from "./admission.ts";
import type { Scope } from "./credentials.ts";
import { adapterMethod, boundedInteger, queuedCall } from "./requests.ts";
import { notFound, type Authority, type LocalReply } from "./server.ts";
import { LocalSessions, localSessionSpec } from "./sessions.ts";
import { streamTransfer } from "./stream-transfers.ts";
import type { CapabilityDescriptor } from "../../protocol/capabilities/descriptor.ts";
import { LocalArtifacts } from "./artifacts.ts";
import { LocalStepTransfers } from "./step-transfers.ts";

const lifecycleActions = ["start", "stop", "delete"] as const;
type LifecycleAction = typeof lifecycleActions[number];
const busy = () => new ServiceError("Host-local target already has active work.", 409, { code: "assignment_busy" });
const uncertain = () => new ServiceError("Host-local native outcome is unconfirmed.", 409,
  { code: "helper_cancellation_uncertain", retryable: false, outcome: "unknown" });

export interface LocalMachineRuntime {
  context: Omit<AdapterContext, "authorized" | "signal">;
  adapters: Partial<CapabilityAdapters>;
  canDelete: boolean;
  authorized?(lifecycle: boolean): boolean;
}

export interface LocalMachineBackend {
  prepare(intent: RecordValue, owner: string): RecordValue;
  runtime(entry: LocalMachine, lifecycle?: LifecycleAuthority): LocalMachineRuntime;
  gate(cleanup?: boolean): void;
  lifecycle(entry: LocalMachine, action: LifecycleAction, context: AdapterContext): Promise<"running" | "stopped" | "starting" | "stopping" | "deleted">;
  observe?(entry: LocalMachine, context: AdapterContext): Promise<"running" | "stopped" | undefined>;
}

function machineView(entry: LocalMachine): RecordValue {
  const { name, templateId, template, resources, desired, templateRevision, arch, hostId } = entry.machine;
  return { id: entry.publicId, name, templateId, templateRevision, arch, hostId, template, resources, ownerId: entry.owner,
    desired, observed: entry.observed, ready: entry.observed === "running", origin: "local",
    ...(entry.machine.localRecovery === true ? { recoveryRequired: true } : {}) };
}

const sessionFamilies = new Set(["terminal/sessions", "display/sessions", "display/live", "display/recordings", "network/tunnels", "files/transfers"]);
const readOperations = new Set(["files/list", "files/read", "files/stat", "display/screenshot", "accessibility/tree",
  "accessibility/raw", "apps/list", "apps/logs", "apps/inspect-install"]);
const custodyOperations = new Set(["park", "restore", "park-abort", "restore-abort", "delete-parked", "abandon"]);

export class LocalMachines {
  private readonly sessions = new LocalSessions();
  private readonly artifacts: LocalArtifacts;
  private readonly transfers: LocalStepTransfers;
  private readonly running = new Set<string>();
  private closing = false;

  constructor(private readonly ledger: LocalAdmission, private readonly backend: LocalMachineBackend,
    private readonly log: (message: string) => void = () => {}) {
    this.artifacts = new LocalArtifacts(ledger);
    this.transfers = new LocalStepTransfers(ledger);
  }

  readyArtifact(entry: LocalMachine, id: string) {
    const target = formatTarget({ kind: "machine", machineId: entry.publicId });
    this.artifacts.requireReady(id, target, entry.owner);
    return this.artifacts.read(id, target, entry.owner);
  }

  async close(): Promise<void> {
    this.closing = true;
    this.artifacts.close();
    await Promise.all([this.transfers.close(), this.sessions.close()]);
  }

  /** Poll only for evidence. A restart can never replay a native launch or shutdown. */
  async reconcile(signal: AbortSignal): Promise<void> {
    if (!this.backend.observe) return;
    for (const entry of this.ledger.list()) {
      if (this.closing || signal.aborted) return;
      if (!["running", "starting", "stopping"].includes(entry.observed) || this.running.has(entry.id)) continue;
      this.running.add(entry.id);
      try {
        const authority: AdapterContext = { ...this.backend.runtime(entry).context, signal,
          authorized: () => !this.closing && !signal.aborted && !!this.ledger.read(entry.publicId, entry.owner) };
        if (!authority.authorized()) continue;
        const observed = await this.backend.observe(entry, authority);
        if (!authority.authorized() || !observed ||
            (entry.observed === "starting" && observed !== "running") ||
            (entry.observed === "stopping" && observed !== "stopped")) continue;
        if (entry.observed !== observed) {
          const machine = { ...entry.machine };
          delete machine.localRecovery;
          this.ledger.update({ ...entry, observed, machine });
        }
      } catch { /* Missing evidence does not erase the last confirmed state. */ }
      finally { this.running.delete(entry.id); }
    }
  }

  private context(entry: LocalMachine, auth: Authority, scope: Scope, signal: AbortSignal): AdapterContext {
    const runtime = this.backend.runtime(entry);
    return { ...runtime.context, signal,
      authorized: () => !this.closing && !signal.aborted && auth.authorized(scope) &&
        !!this.ledger.read(entry.publicId, entry.owner) && (runtime.authorized?.(scope === "host:write") ?? true) };
  }

  private targetRuntime(entry: LocalMachine): LocalMachineRuntime {
    const current = () => this.ledger.read(entry.publicId, entry.owner);
    const apply = async (ctx: AdapterContext, action: LifecycleAction) => {
      const owned = current();
      if (!owned || !ctx.authorized()) throw uncertain();
      await this.performLifecycle(owned, action, ctx);
    };
    return this.backend.runtime(entry, {
      ready: () => true,
      supports: (_ctx, operation) => operation === "delete" && this.backend.runtime(entry).canDelete,
      desired: (ctx, state) => apply(ctx, state === "running" ? "start" : "stop"),
      request: async (ctx, operation) => {
        if (operation !== "delete") throw capabilityUnsupported();
        await apply(ctx, "delete");
      },
    });
  }

  private machine(id: string, auth: Authority, scope: Scope): LocalMachine {
    const { owner } = auth.current(scope);
    const entry = this.ledger.read(id, owner);
    if (!entry) throw notFound();
    return entry;
  }

  private descriptor(entry: LocalMachine, runtime: LocalMachineRuntime, ctx: AdapterContext): TargetDescriptor {
    const capabilities: Record<string, unknown> = {};
    for (const name of CAPABILITY_NAMES) {
      const adapter = runtime.adapters[name];
      if (!adapter) continue;
      const descriptor = adapter.descriptor(ctx);
      // Stage 3 bindings have only operation names. Advertise only Stage 4 descriptors.
      if (descriptor.version !== 1 || !descriptor.operations.length) continue;
      capabilities[name] = validateCapabilityDescriptor(name, descriptor);
    }
    const lifecycle = capabilities.lifecycle ? object(capabilities.lifecycle) : {};
    capabilities.lifecycle = validateCapabilityDescriptor("lifecycle", {
      version: 1, ready: true, limits: {}, ...lifecycle,
      operations: [...new Set(["start", "stop", ...(runtime.canDelete ? ["delete"] : []),
        ...((lifecycle.operations ?? []) as string[]).filter(op => op !== "delete")])],
    });
    const target = formatTarget({ kind: "machine", machineId: entry.publicId });
    const { os, mode, arch, isolation } = object(entry.machine.template);
    return validateTargetDescriptor({ target, kind: "machine", platform: { os, mode, arch },
      ...(typeof isolation === "string" ? { isolation } : {}),
      state: entry.observed === "deleted" ? "ended" : entry.observed === "stopped" ? "stopped" : entry.observed === "running" ? "ready" : entry.observed === "unknown" ? "unknown" : "starting",
      capabilities });
  }

  private requireIdle(entry: LocalMachine, includeSessions: boolean): void {
    if (this.running.has(entry.id) || includeSessions && this.sessions.uses(`machine:${entry.publicId}`, entry.owner)) throw busy();
  }

  private async performLifecycle(entry: LocalMachine, action: LifecycleAction, ctx: AdapterContext): Promise<LocalMachine> {
    this.requireIdle(entry, true);
    if (this.closing || !ctx.authorized()) throw new ServiceError("Host-local operation authorization ended.", 401);
    if (action === "delete" && !this.backend.runtime(entry).canDelete) throw capabilityUnsupported();
    if (entry.machine.localCustody ||
        (action !== "delete" && entry.machine.localDeletionId)) throw uncertain();
    if (action === "delete" && entry.observed !== "stopped" && !entry.machine.localDeletionId) {
      throw new ServiceError("Stop the machine and confirm its execution has ended before deleting it.", 409);
    }
    if (action === "delete" && (this.ledger.hasScratch("machine:" + entry.publicId, entry.owner) || this.ledger.hasOpenTransfer("machine:" + entry.publicId, entry.owner))) throw busy();
    const desired = action === "start" ? "running" : "stopped";
    const transition = action === "start" ? "starting" : "stopping";
    if (action !== "delete" && (entry.observed === desired || entry.observed === transition) && entry.machine.desired === desired) return entry;
    if (action === "start" && (entry.observed === "unknown" || entry.machine.localRecovery)) throw uncertain();
    this.running.add(entry.id);
    // Persist uncertainty before dispatch. Reopening the daemon cannot retry an interrupted write.
    const pending = { ...entry, machine: { ...entry.machine, desired, localRecovery: true,
      ...(action === "delete" ? { localDeletionId: entry.machine.localDeletionId ?? randomUUID() } : {}),
    }, observed: "unknown" as const };
    try {
      this.ledger.update(pending);
      if (!ctx.authorized()) throw uncertain();
      const observed = await this.backend.lifecycle(pending, action, { ...ctx, machine: pending.machine });
      if (action === "delete" ? observed !== "deleted" : observed !== desired && observed !== transition) throw uncertain();
      const machine: RecordValue = { ...pending.machine };
      if (observed === "stopped" || observed === "running") delete machine.localRecovery;
      const updated = { ...pending, machine, observed };
      this.ledger.update(updated);
      return updated;
    } catch (error) {
      if (action === "delete") {
        // Raw process and filesystem errors can contain arguments, credentials and paths.
        const [code, message] = error instanceof ServiceError ? [error.code, error.message] :
          getSystemErrorMap().get((error as NodeJS.ErrnoException | undefined)?.errno ?? 0) ?? ["unavailable", "Unexpected backend error."];
        const reason = message.split(/[\r\n]/, 1)[0]!.slice(0, 256).replace(/[^ -~]/g, "?");
        this.log(`Host-local machine deletion failed (${code}): ${reason}`);
      }
      throw uncertain();
    }
    finally { this.running.delete(entry.id); }
  }

  private async powerOff(entry: LocalMachine, ctx: AdapterContext, adapter: CapabilityAdapters["lifecycle"]): Promise<LocalMachine> {
    this.requireIdle(entry, true);
    if (!ctx.authorized() || entry.machine.localDeletionId || entry.machine.localCustody) throw uncertain();
    if (entry.observed === "stopped") return entry;
    const powerOff = adapterMethod(adapter, "power-off");
    const pending = { ...entry, observed: "unknown" as const, machine: { ...entry.machine, desired: "stopped", localRecovery: true } };
    this.running.add(entry.id);
    try {
      this.ledger.update(pending);
      if (!ctx.authorized()) throw uncertain();
      await powerOff({ ...ctx, machine: pending.machine });
      if (!ctx.authorized()) throw uncertain();
      const stopped = { ...entry, machine: { ...entry.machine, desired: "stopped" }, observed: "stopped" as const };
      this.ledger.update(stopped);
      return stopped;
    } catch { throw uncertain(); }
    finally { this.running.delete(entry.id); }
  }

  async route(method: string, path: string, auth: Authority, readBody: () => Promise<RecordValue>, signal: AbortSignal): Promise<LocalReply | undefined> {
    const [, version, collection, segment, operation, ...rest] = path.split("/");
    if (version !== "v1") return undefined;
    if (collection === "machines") {
      if (method === "GET" && !segment) return { body: this.ledger.list(auth.current("host:read").owner).map(machineView) };
      if (method === "GET" && segment && !operation) return { body: machineView(this.machine(machineRequestId(segment), auth, "host:read")) };
      if (method !== "POST" || segment) return undefined;
      auth.current("host:write");
      const intent = validateMachineRequest(await readBody());
      const principal = auth.current("host:write");
      const { entry, created } = this.ledger.create(String(intent.id), principal.owner, intent,
        id => { this.backend.gate(); return this.backend.prepare({ ...intent, id }, principal.owner); },
        () => { if (signal.aborted || this.closing) throw new ServiceError("Host-local request has ended.", 410); auth.current("host:write"); });
      if (!created) return { body: machineView(entry) };
      let updated: LocalMachine;
      try { updated = await this.performLifecycle(entry, "start", this.context(entry, auth, "host:write", signal)); }
      catch {
        updated = { ...entry, observed: "unknown", machine: { ...entry.machine, localRecovery: true } };
        this.ledger.update(updated);
      }
      return { status: 201, body: machineView(updated) };
    }
    if (collection !== "targets") return undefined;
    const target = parseTarget(segment);
    if (target.kind !== "machine") throw notFound();
    const targetName = formatTarget(target);
    const scope = operation === "capabilities" ? "host:read" : operation === "lifecycle" ? "host:write" : "host:access";
    const entry = this.machine(target.machineId, auth, scope);
    if (method === "GET" && operation === "operations" && rest.length === 1) {
      const receipt = this.ledger.operation(uuid(rest[0]), entry.owner, targetName);
      if (!receipt) throw notFound();
      return { body: receipt };
    }
    const runtime = this.targetRuntime(entry), context = this.context(entry, auth, scope, signal);
    const descriptor = this.descriptor(entry, runtime, context);
    if (method === "GET" && operation === "capabilities" && !rest.length) return { body: descriptor };
    const [verb, id, action, ...extra] = rest;
    if (!CAPABILITY_NAMES.includes(operation as CapabilityName) || !verb ||
        (extra.length && !(operation === "files" && verb === "transfers" && action === "steps" && extra.length === 1))) return undefined;
    const capability = operation as CapabilityName, contract = descriptor.capabilities[capability];
    const family = `${capability}/${verb}`;
    const supports = (name: string) => {
      if (!contract || !(contract.operations as readonly string[]).includes(name)) throw capabilityUnsupported();
      if (!contract.ready || capability !== "lifecycle" && entry.observed !== "running") {
        throw new ServiceError("Host-local target is not ready.", 409, { code: "member_not_ready" });
      }
      return contract;
    };
    if (family === "apps/artifacts") {
      if (method === "GET" && id && !action) return { body: this.artifacts.read(uuid(id), targetName, entry.owner) };
      if (method !== "POST") return undefined;
      const body = await readBody(), current = this.machine(entry.publicId, auth, "host:access");
      this.requireIdle(current, true);
      this.backend.gate(action === "delete");
      const ctx = this.context(current, auth, "host:access", signal);
      this.running.add(entry.id);
      try {
        if (id && action) {
          if (action === "delete" && this.ledger.hasUncertainInstall(targetName, uuid(id), entry.owner)) throw uncertain();
          return await this.artifacts.change(uuid(id), targetName, entry.owner, ctx, action, body);
        }
        if (id || action) return undefined;
        const limits = (supports("upload") as CapabilityDescriptor<"apps">).limits;
        return await this.artifacts.create(targetName, entry.owner, ctx, runtime.adapters.apps, body, limits.controllerArtifactBytes ?? 2 * 1024 ** 3);
      } finally { this.running.delete(entry.id); }
    }
    if (sessionFamilies.has(family)) {
      if (method === "GET" && id && !action) return { body: this.viewSession(entry, targetName, family, id) };
      if (family === "files/transfers" && method === "GET" && id && action === "steps" && extra[0]) {
        if (!/^[1-9][0-9]*$/.test(extra[0])) throw new ServiceError("Invalid transfer step.", 400);
        return this.transfers.step(uuid(id), targetName, entry.owner, boundedInteger(Number(extra[0]), 1, Number.MAX_SAFE_INTEGER));
      }
      if (method === "GET" && !id && family === "network/tunnels") return { body: this.sessions.list(targetName, entry.owner, family) };
      if (method !== "POST") return undefined;
      const body = await readBody();
      const current = this.machine(entry.publicId, auth, scope);
      if (family === "files/transfers" && contract) {
        const files = contract as CapabilityDescriptor<"files">;
        const ctx = this.context(current, auth, "host:access", signal);
        if (id && action === "steps") {
          if (extra.length) return undefined;
          this.backend.gate(object(body.request ?? {}).action === "abort");
          this.requireIdle(current, true);
          if (current.observed !== "running") throw uncertain();
          this.running.add(entry.id);
          try { return await this.transfers.submit(uuid(id), targetName, entry.owner, ctx, runtime.adapters.files, files, body); }
          finally { this.running.delete(entry.id); }
        }
        if (!id && runtime.adapters.files && (body.mode ?? files.limits.transferModes?.[0]) === "steps") {
          this.backend.gate();
          this.requireIdle(current, true);
          supports("transfer");
          return this.transfers.create(targetName, entry.owner, runtime.adapters.files, files, body, ctx.authorized);
        }
      }
      if (id && action === "close") {
        exact(body, []);
        return { body: this.viewSession(entry, targetName, family, id, true) };
      }
      if (id || action) throw capabilityUnsupported();
      const sessionId = uuid(body.id), intent = { ...body, id: sessionId };
      const spec = family === "files/transfers" && runtime.adapters.files && contract ?
        streamTransfer(runtime.adapters.files, contract as CapabilityDescriptor<"files">, body) : localSessionSpec(runtime.adapters, family, body);
      const saved = this.ledger.session(sessionId, targetName, entry.owner, family);
      if (saved) {
        if (!isDeepStrictEqual(saved.intent, intent)) throw new ServiceError("Session ID belongs to another intent.", 409);
        return { status: 200, body: this.viewSession(entry, targetName, family, sessionId) };
      }
      this.backend.gate();
      this.requireIdle(current, false);
      if (current.observed !== "running") throw uncertain();
      supports(spec.operation);
      if (family === "files/transfers" && this.ledger.hasOpenTransfer(targetName, entry.owner)) {
        throw new ServiceError("Host-local target already has an unfinished transfer.", 429, { code: "transfer_busy" });
      }
      const result = this.sessions.create(targetName, entry.owner, auth.principal.id, family, intent, spec,
        () => !this.closing && auth.authorized("host:access") && this.ledger.read(entry.publicId, entry.owner)?.observed === "running",
        view => this.ledger.finishSession(sessionId, view));
      // Persist the UUID before returning a generation that can be attached.
      try { this.ledger.saveSession(sessionId, targetName, entry.owner, family, intent, result.body); }
      catch (error) { this.sessions.view(targetName, entry.owner, family, sessionId, true); throw error; }
      return result;
    }
    if (method !== "POST" || id || action) return undefined;
    const body = await readBody();
    const current = this.machine(entry.publicId, auth, scope);
    const currentContext = this.context(current, auth, scope, signal);
    if (capability === "lifecycle" && (lifecycleActions as readonly string[]).includes(verb)) {
      supports(verb);
      exact(body, []);
      this.backend.gate(verb !== "start");
      const lifecycle = runtime.adapters.lifecycle;
      const action = verb as LifecycleAction;
      if (lifecycle?.descriptor(currentContext).operations.includes(action)) {
        await adapterMethod(lifecycle, action)(currentContext);
        const updated = action === "delete" ? this.ledger.retiredLocal(entry.id) : this.ledger.read(entry.publicId, entry.owner);
        if (!updated) throw uncertain();
        return { body: machineView(updated) };
      }
      return { body: machineView(await this.performLifecycle(current, action, currentContext)) };
    }
    if (capability === "lifecycle" && verb === "power-off" && runtime.adapters.lifecycle) {
      supports(verb);
      exact(body, []);
      this.backend.gate(true);
      if (current.observed === "unknown") throw uncertain();
      return { body: machineView(await this.powerOff(current, currentContext, runtime.adapters.lifecycle)) };
    }
    if (!contract || !(contract.operations as readonly string[]).includes(verb)) throw capabilityUnsupported();
    const { id: requestId, call } = queuedCall(runtime.adapters, capability, verb, contract, body, entry.publicId);
    const intent = { id: requestId, target: targetName, capability, operation: verb, body: { ...body, id: requestId } };
    const existing = this.ledger.operation(requestId, entry.owner, targetName);
    if (!existing) {
      this.backend.gate();
      supports(verb);
      this.requireIdle(current, capability === "lifecycle");
      if ((capability !== "lifecycle" && current.observed !== "running") || !currentContext.authorized()) throw uncertain();
      if (!readOperations.has(family) && this.ledger.hasUncertainOperation(entry.owner, intent)) throw uncertain();
      if (this.running.size >= 32) throw new ServiceError("Host-local operation limit reached.", 429);
      if (family === "apps/inspect-install") {
        const install = this.ledger.operation(uuid(body.operation), entry.owner, targetName);
        if (install?.capability !== "apps" || install.operation !== "install") throw notFound();
      }
      if (family === "apps/install" && typeof body.artifact === "string" && /^[a-f0-9]{8}(?:-[a-f0-9]{4}){3}-[a-f0-9]{12}$/i.test(body.artifact)) {
        this.artifacts.requireReady(uuid(body.artifact), targetName, entry.owner);
      }
    }
    const custody = capability === "lifecycle" && custodyOperations.has(verb);
    if (custody && !existing) {
      const { os } = object(current.machine.template);
      if (os !== "linux") throw capabilityUnsupported();
      if (current.observed !== "stopped" || current.machine.localDeletionId ||
          this.ledger.hasScratch(targetName, entry.owner) || this.ledger.hasOpenTransfer(targetName, entry.owner)) throw busy();
      const needsParked = ["restore", "delete-parked", "abandon"].includes(verb);
      if ((verb === "park" && current.machine.localCustody) || (needsParked && current.machine.localCustody !== "parked")) throw uncertain();
      if (verb.endsWith("-abort")) {
        const aborted = this.ledger.operation(uuid(body.operationId), entry.owner, targetName);
        if (aborted?.capability !== "lifecycle" || aborted.operation !== verb.slice(0, -6)) throw notFound();
        if (current.machine.localCustody !== "unknown") throw uncertain();
      }
    }
    const receipts = this.ledger.operationReceipts(entry.owner, targetName);
    let dispatched = false, running = false;
    try {
      const result = await dispatchCapability(currentContext, contract.operations, intent, receipts, async ctx => {
        this.running.add(entry.id); running = true;
        if (custody) this.ledger.update({ ...current, machine: { ...current.machine, localCustody: "unknown" } });
        dispatched = true;
        const result = await call(ctx);
        if (!ctx.authorized()) throw uncertain();
        if (custody) {
          const machine = { ...current.machine };
          if (verb === "park" || verb === "restore-abort") machine.localCustody = "parked";
          else if (verb === "abandon") machine.localCustody = "unknown";
          else delete machine.localCustody;
          const released = verb === "delete-parked";
          this.ledger.update({ ...current, machine, observed: released ? "deleted" : current.observed });
        }
        return result;
      }, (result, failure) => {
        if (failure) {
          const { error } = failure;
          const known = error instanceof ServiceError && error.outcome !== "unknown" &&
            (!dispatched || readOperations.has(family) || error.code === "capability_unsupported");
          return { state: known ? "failed" : "unknown", result: { code: known ? error.code : "helper_cancellation_uncertain" } };
        }
        if (family === "commands/run") {
          const command = object(result);
          if (command.terminationConfirmed !== true || command.exitCode === null) {
            return { state: "unknown", result: { ...command, code: "helper_cancellation_uncertain" } };
          }
          if (command.exitCode !== 0 || command.signal !== null || command.timedOut === true) {
            return { state: "failed", result: { ...command, code: "conflict" } };
          }
        }
        return { state: "succeeded", result: result ?? {} };
      });
      return { body: result.receipt };
    } finally { if (running) this.running.delete(entry.id); }
  }

  private viewSession(entry: LocalMachine, target: string, family: string, id: string, close = false): RecordValue {
    const saved = this.ledger.session(uuid(id), target, entry.owner, family);
    if (!saved) throw notFound();
    if (family === "files/transfers" && saved.view.mode === "steps") return saved.view;
    try { return { ...this.sessions.view(target, entry.owner, family, id, close) }; }
    catch (error) {
      if (!(error instanceof ServiceError) || error.status !== 404) throw error;
      if (family === "files/transfers") {
        return saved.view.state === "created" ? { ...saved.view, state: "unknown", error: "session_incomplete" } : saved.view;
      }
      return ["pending", "attaching", "ready"].includes(String(saved.view.state)) ? { ...saved.view, state: "disconnected" } : saved.view;
    }
  }

  upgrade(path: string, auth: Authority, request: IncomingMessage, socket: Duplex, head: Buffer): void {
    const [, version, collection, segment, capability, route, id, generation, ...extra] = path.split("/");
    const family = `${capability}/${route}`;
    if (version !== "v1" || collection !== "targets" || !sessionFamilies.has(family) || !id || !generation || extra.length) throw notFound();
    const target = parseTarget(segment);
    if (target.kind !== "machine") throw notFound();
    const entry = this.machine(target.machineId, auth, "host:access");
    this.backend.gate();
    this.requireIdle(entry, false);
    const cancel = new AbortController();
    socket.once("close", () => cancel.abort());
    this.sessions.attach(formatTarget(target), entry.owner, family, id, generation, this.context(entry, auth, "host:access", cancel.signal), request, socket, head);
  }
}
