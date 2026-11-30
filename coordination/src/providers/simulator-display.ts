import { randomUUID } from "node:crypto";
import { ServiceError } from "../errors.ts";
import type { BootEpoch, DisplayConnection } from "../guest/display.ts";
import type { RecordValue } from "../runtime-process.ts";
import { SimulatorScreen, compactLength, decodeData, dimensions, MAX_OUTPUT, operationRequest } from "./mobile.ts";
import type { DisplayInput, ScreenProvider } from "./mobile.ts";

type Check = () => boolean;
export interface SimulatorDisplayProvider {
  control?(machine: RecordValue, image: RecordValue, folder: string, operation: RecordValue): Promise<RecordValue>;
  displayDensity?: ScreenProvider["displayDensity"];
  displayEpoch?(machine: RecordValue, image: RecordValue, folder: string): RecordValue | undefined | null | Promise<RecordValue | undefined | null>;
  executionAllowed?(machine: RecordValue): void;
  withDisplayAuthorization?<T>(check: Check, work: () => Promise<T>, input?: DisplayInput): Promise<T>;
}

export function mobileDisplayBoot(provider: SimulatorDisplayProvider, machine: RecordValue, image: RecordValue, folder: string): NonNullable<BootEpoch> {
  const boot = provider.displayEpoch?.(machine, image, folder);
  if (!boot || !("identity" in boot) || !("startedAt" in boot) || typeof boot.identity !== "string" || !boot.identity || typeof boot.startedAt !== "number" || !Number.isFinite(boot.startedAt))
    throw new ServiceError("Display boot identity is unavailable.", 409);
  return { identity: boot.identity, startedAt: boot.startedAt };
}

export function sameMobileDisplayBoot(provider: SimulatorDisplayProvider, machine: RecordValue, image: RecordValue, folder: string, expected: NonNullable<BootEpoch>): boolean {
  try {
    const actual = mobileDisplayBoot(provider, machine, image, folder);
    return actual.startedAt === expected.startedAt && actual.identity === expected.identity;
  } catch { return false; }
}

interface Capture {
  machine: string;
  binding: string;
  work: (authorized: Check) => Promise<Buffer>;
  viewers: Map<Check, { resolve(frame: Buffer): void; reject(error: unknown): void }>;
  failures: number;
  frame?: Buffer;
  timer?: ReturnType<typeof setTimeout>;
  deadline?: ReturnType<typeof setTimeout>;
}
export const MOBILE_DISPLAY_CAPTURES_PER_HOST = 4;
export const MOBILE_DISPLAY_FRAME_DEADLINE_MS = 180_000;
const MAX_PENDING_DEVICES = 64;
const RETRY_DELAYS_MS = [100, 250];
const captureUnavailable = () => new ServiceError("The device screen could not be captured.", 409, { code: "display_capture_unavailable" });
const authorizationEnded = () => new ServiceError("Simulator display authorization ended.", 410);

/** Ready devices run in arrival order. Backoff and cancelled viewers occupy no command slot. */
export class SimulatorDisplays {
  private readonly captures = new Map<string, Capture>();
  private readonly ready = new Set<Capture>();
  private readonly active = new Map<string, Promise<void>>();
  private readonly inputExits = new Map<string, Promise<void>>();
  private stopping = false;

  private finish(capture: Capture, error: unknown): void {
    if (this.captures.get(capture.machine) === capture) this.captures.delete(capture.machine);
    this.ready.delete(capture);
    clearTimeout(capture.timer);
    clearTimeout(capture.deadline);
    for (const viewer of capture.viewers.values()) viewer.reject(error);
    capture.viewers.clear();
  }

  private authorized(capture: Capture): boolean {
    for (const [check, viewer] of capture.viewers) {
      if (!this.stopping && check()) continue;
      capture.viewers.delete(check);
      viewer.reject(authorizationEnded());
    }
    return capture.viewers.size > 0;
  }

  private pump(): void {
    if (this.stopping) return;
    for (const capture of this.ready) {
      if (this.active.size >= MOBILE_DISPLAY_CAPTURES_PER_HOST) break;
      if (this.active.has(capture.machine)) continue;
      this.ready.delete(capture);
      if (!this.authorized(capture)) { this.finish(capture, authorizationEnded()); continue; }
      const started = performance.now(), authorized = () => this.authorized(capture);
      const task = Promise.resolve().then(() => {
        if (!authorized()) throw authorizationEnded();
        return capture.work(authorized);
      }).then(frame => {
        if (!authorized()) { this.finish(capture, authorizationEnded()); return; }
        clearTimeout(capture.deadline);
        capture.frame = frame;
        for (const viewer of capture.viewers.values()) viewer.resolve(frame);
        capture.viewers.clear();
        capture.timer = setTimeout(() => this.finish(capture, authorizationEnded()), Math.max(0, 250 - (performance.now() - started)));
        capture.timer.unref();
      }, error => {
        if (!authorized()) { this.finish(capture, authorizationEnded()); return; }
        if (error instanceof ServiceError && ([401, 403, 410].includes(error.status) || error.code === "capability_unsupported")) {
          this.finish(capture, error);
          return;
        }
        const delay = RETRY_DELAYS_MS[capture.failures++];
        if (delay === undefined) { this.finish(capture, captureUnavailable()); return; }
        capture.timer = setTimeout(() => {
          if (this.authorized(capture)) { this.ready.add(capture); this.pump(); }
          else this.finish(capture, authorizationEnded());
        }, delay);
        capture.timer.unref();
      }).finally(() => {
        // Viewers can leave while the SDK process is still running.
        this.active.delete(capture.machine);
        this.pump();
      });
      this.active.set(capture.machine, task);
    }
  }

  private async capture(machine: string, binding: string, check: Check, signal: AbortSignal, work: Capture["work"]): Promise<Buffer> {
    if (this.stopping || !check()) throw authorizationEnded();
    let capture = this.captures.get(machine);
    if (capture && capture.binding !== binding) {
      this.finish(capture, authorizationEnded());
      capture = undefined;
    }
    if (capture?.frame) return capture.frame;
    if (!capture) {
      // Keep recently served frames opportunistically, with priority for pending demand.
      if (this.captures.size >= MAX_PENDING_DEVICES) {
        const completed = [...this.captures.values()].find(entry => entry.frame);
        if (!completed) throw captureUnavailable();
        this.finish(completed, authorizationEnded());
      }
      const current: Capture = { machine, binding, work, viewers: new Map(), failures: 0 };
      capture = current;
      this.captures.set(machine, current);
      this.ready.add(current);
      current.deadline = setTimeout(() => this.finish(current, captureUnavailable()), MOBILE_DISPLAY_FRAME_DEADLINE_MS);
      current.deadline.unref();
    }
    const current = capture;
    let disconnect!: () => void;
    const frame = new Promise<Buffer>((resolve, reject) => {
      disconnect = () => {
        current.viewers.delete(check);
        reject(authorizationEnded());
        if (!current.viewers.size && !current.frame) this.finish(current, authorizationEnded());
      };
      current.viewers.set(check, { resolve, reject });
      if (signal.aborted) disconnect();
      else signal.addEventListener("abort", disconnect, { once: true });
    });
    this.pump();
    try { return await frame; } finally { signal.removeEventListener("abort", disconnect); }
  }

  async close(): Promise<void> {
    this.stopping = true;
    for (const capture of this.captures.values()) this.finish(capture, authorizationEnded());
    await Promise.allSettled([...this.active.values(), ...this.inputExits.values()]);
  }

  connect(provider: SimulatorDisplayProvider, machine: RecordValue, image: RecordValue, folder: string, boot: NonNullable<BootEpoch>, check: Check): DisplayConnection {
    // Native lease adapters may support scoped lease execution elsewhere. This path never does.
    const allowed = () => {
      provider.executionAllowed?.(machine);
      if (machine.lease != null || machine.warm != null) throw new ServiceError("Leased and warm devices have no account display.", 409, { code: "capability_unsupported" });
    };
    allowed();
    const lifetime = new AbortController();
    let input: Parameters<DisplayInput>[0] = "confirmed";
    let dispatched: ReturnType<typeof Promise.withResolvers<void>> | undefined;
    const id = String(machine.id);
    const observe: DisplayInput = state => {
      input = state;
      if (state === "pending") {
        dispatched = Promise.withResolvers<void>();
        this.inputExits.set(id, dispatched.promise);
      } else if (dispatched) {
        if (this.inputExits.get(id) === dispatched.promise) this.inputExits.delete(id);
        dispatched.resolve();
        dispatched = undefined;
      }
    };
    const live = () => !this.stopping && !lifetime.signal.aborted && check();
    const run = <T>(authorized: Check, work: () => Promise<T>, observe?: DisplayInput): Promise<T> => {
      allowed();
      if (!authorized()) throw new ServiceError("Simulator display authorization ended.", 410);
      return provider.withDisplayAuthorization?.(authorized, work, observe) ?? work();
    };
    const binding = JSON.stringify([machine.ownerId, boot.identity, boot.startedAt]);
    const screen = new SimulatorScreen({
      control: (m, i, f, r) => run(live, () => provider.control!(m, i, f, { ...r }), observe),
      displayDensity: (m, i) => run(live, () => provider.displayDensity!(m, i)),
    }, machine, image, folder, live, () => this.capture(id, binding, live, lifetime.signal, async authorized => {
      const request = operationRequest({ id: randomUUID(), action: "screenshot", arguments: {} });
      const result = await run(authorized, () => provider.control!(machine, image, folder, { ...request }));
      const frame = decodeData(result.data, MAX_OUTPUT);
      dimensions(frame);
      compactLength(frame.length);
      return frame;
    }));
    return {
      ...simulatorConnection(screen, live, () => lifetime.abort(), () => input === "confirmed"),
      // A new boot clears the old journal, but a retained old SDK command must still exit.
      takeInput: async () => this.inputExits.has(id) ? "busy" : "owned",
    };
  }
}

/** A bounded pair of private in-memory byte queues for the simulator's RFB adapter. */
function simulatorConnection(screen: SimulatorScreen, check: Check, revoke: () => void, resetConfirmed: Check): DisplayConnection {
  class Queue {
    private data: Buffer = Buffer.alloc(0);
    private dead = false;
    private wake: (() => void) | undefined;
    push(data: Uint8Array): void {
      if (this.dead || this.data.length + data.length > 6 * 1048576) throw new ServiceError("Simulator display backpressure exceeded.", 409);
      this.data = Buffer.concat([this.data, data]);
      this.wake?.();
    }
    async read(n: number, timeout: number): Promise<Buffer | null> {
      if (!check()) throw authorizationEnded();
      if (!this.data.length && !this.dead) await new Promise<void>(done => {
        const ready = () => {
          clearTimeout(timer);
          this.wake = undefined;
          done();
        };
        const timer = setTimeout(ready, timeout);
        this.wake = ready;
      });
      if (!check()) throw new ServiceError("Simulator display authorization ended.", 410);
      if (!this.data.length) return this.dead ? Buffer.alloc(0) : null;
      const part = this.data.subarray(0, n);
      this.data = this.data.subarray(part.length);
      return part;
    }
    close(): void {
      this.dead = true;
      this.data = Buffer.alloc(0);
      this.wake?.();
    }
  }
  const input = new Queue(), output = new Queue();
  let ended = false, framePending = false, notifyClosed!: () => void;
  let failure: ServiceError | undefined;
  const closed = new Promise<false>(resolve => { notifyClosed = () => resolve(false); });
  const close = (error?: unknown) => {
    if (ended) return;
    if (check() && error instanceof ServiceError && error.code === "display_capture_unavailable") failure = error;
    ended = true;
    revoke();
    input.close();
    output.close();
    notifyClosed();
  };
  const serving = screen.serve({
    async read(n, timeout) {
      while (!ended && check()) {
        const value = await input.read(n, Math.min(timeout, 100));
        if (value !== null) return value;
      }
      return Buffer.alloc(0);
    },
    async write(data) {
      if (!check()) throw failure ?? authorizationEnded();
      output.push(data);
      return data.length;
    },
    async close() { /* The serve result carries the reason to the outer connection. */ },
    async end() { input.close(); },
    async wait() { await serving; return 0; },
  }, work => {
    if (framePending) return;
    framePending = true;
    void work().catch(close).finally(() => { framePending = false; });
  }).then(() => close(), close);
  return {
    initialDisplayTimeoutMs: MOBILE_DISPLAY_FRAME_DEADLINE_MS + 1000,
    async read(n, seconds = 0.1) {
      try { return await output.read(n, seconds * 1000); }
      catch (error) { close(error); throw failure ?? error; }
    },
    async write(data) {
      if (!check()) throw new ServiceError("Simulator display authorization ended.", 410);
      input.push(data);
    },
    close,
    inputResetIndependent: true,
    async cancelInput() {
      // Only the input parser can delay this marker. Revoke authority before evaluating
      // dispatch evidence so queued input cannot start after a timed-out reset.
      if (!ended && check() && await Promise.race([screen.barrier(data => input.push(data)).catch(() => false), closed]))
        return resetConfirmed();
      close();
      screen.resetInput();
      return resetConfirmed();
    },
  };
}
