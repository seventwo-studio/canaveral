import { ServiceError } from "../errors.ts";
import type { BootEpoch, DisplayConnection } from "../guest/display.ts";
import type { RecordValue } from "../runtime-process.ts";
import { SimulatorScreen } from "./mobile.ts";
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
  binding: string;
  viewers: Map<Check, { resolve(frame: RecordValue): void; reject(error: unknown): void }>;
  frame?: RecordValue;
}
export const MOBILE_DISPLAY_CAPTURES_PER_HOST = 4;
/** One demand-driven source per device. A command keeps its slot through native exit. */
export class SimulatorDisplays {
  private readonly captures = new Map<string, Capture>();
  private readonly active = new Set<Promise<void>>();
  private readonly inputExits = new Map<string, Promise<void>>();
  private stopping = false;

  private async capture(machine: string, binding: string, check: Check, signal: AbortSignal, work: (authorized: Check) => Promise<RecordValue>): Promise<RecordValue> {
    if (this.stopping) throw new ServiceError("Simulator display host is stopping.", 410);
    let capture = this.captures.get(machine);
    if (capture && capture.binding !== binding) {
      if (!capture.frame) throw new ServiceError("The previous display capture is still exiting.", 429);
      capture = undefined;
    }
    if (!capture) {
      if (this.active.size >= MOBILE_DISPLAY_CAPTURES_PER_HOST) throw new ServiceError("All simulator display capture slots are in use.", 429);
      const viewers: Capture["viewers"] = new Map();
      const started = performance.now();
      const current: Capture = { binding, viewers };
      capture = current;
      this.captures.set(machine, current);
      const forget = () => { if (this.captures.get(machine) === current) this.captures.delete(machine); };
      const task = Promise.resolve().then(() => work(() => {
        if (this.stopping) return false;
        for (const viewer of viewers.keys()) if (viewer()) return true;
        return false;
      })).then(frame => {
        current.frame = frame;
        this.active.delete(task);
        for (const viewer of viewers.values()) viewer.resolve(frame);
        viewers.clear();
        setTimeout(forget, Math.max(0, 250 - (performance.now() - started))).unref();
      }, error => {
        forget();
        this.active.delete(task);
        for (const viewer of viewers.values()) viewer.reject(error);
        viewers.clear();
      });
      this.active.add(task);
    }
    if (capture.frame) return capture.frame;
    const viewers = capture.viewers;
    let disconnect!: () => void;
    const frame = new Promise<RecordValue>((resolve, reject) => {
      disconnect = () => {
        viewers.delete(check);
        reject(new ServiceError("Simulator display authorization ended.", 410));
      };
      viewers.set(check, { resolve, reject });
      if (signal.aborted) disconnect();
      else signal.addEventListener("abort", disconnect, { once: true });
    });
    try { return await frame; } finally { signal.removeEventListener("abort", disconnect); }
  }

  async close(): Promise<void> {
    this.stopping = true;
    await Promise.allSettled([...this.active, ...this.inputExits.values()]);
    this.captures.clear();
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
      control: (m, i, f, r) => {
        const work = () => provider.control!(m, i, f, { ...r });
        return r.action === "screenshot"
          ? this.capture(String(m.id), binding, live, lifetime.signal, authorized => run(authorized, work))
          : run(live, work, observe);
      },
      displayDensity: (m, i) => run(live, () => provider.displayDensity!(m, i)),
    }, machine, image, folder, live);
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
  const closed = new Promise<false>(resolve => { notifyClosed = () => resolve(false); });
  const close = () => {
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
      if (!check()) throw new ServiceError("Simulator display authorization ended.", 410);
      output.push(data);
      return data.length;
    },
    async close() { close(); },
    async end() { input.close(); },
    async wait() { await serving; return 0; },
  }, work => {
    if (framePending) return;
    framePending = true;
    void work().catch(close).finally(() => { framePending = false; });
  }).catch(close);
  return {
    read: (n, seconds = 0.1) => output.read(n, seconds * 1000),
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
