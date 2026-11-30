import { ServiceError } from "../errors.ts";
import type { DisplayConnection } from "../guest/display.ts";
import type { RecordValue } from "../runtime-process.ts";
import { SimulatorScreen } from "./mobile.ts";
import type { ScreenProvider } from "./mobile.ts";

type Check = () => boolean;
export interface SimulatorDisplayProvider {
  control?(machine: RecordValue, image: RecordValue, folder: string, operation: RecordValue): Promise<RecordValue>;
  displayDensity?: ScreenProvider["displayDensity"];
  withDisplayAuthorization?<T>(check: Check, work: () => Promise<T>): Promise<T>;
}

export function simulatorDisplay(
  provider: SimulatorDisplayProvider, machine: RecordValue, image: RecordValue, folder: string, check: Check,
): DisplayConnection {
  const run = <T>(work: () => Promise<T>): Promise<T> => provider.withDisplayAuthorization?.(check, work) ?? work();
  const screen = new SimulatorScreen({
    control: (m, i, f, r) => run(() => provider.control!(m, i, f, { ...r })),
    displayDensity: (m, i) => run(() => provider.displayDensity!(m, i)),
  }, machine, image, folder, check);
  return simulatorConnection(screen, check);
}

/** A bounded pair of private in-memory byte queues for the simulator's RFB adapter. */
function simulatorConnection(screen: SimulatorScreen, check: Check): DisplayConnection {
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
      this.wake?.();
    }
  }
  const input = new Queue(), output = new Queue();
  let ended = false;
  const close = () => {
    ended = true;
    input.close();
    output.close();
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
  }).catch(() => { close(); });
  return {
    read: (n, seconds = 0.1) => output.read(n, seconds * 1000),
    async write(data) {
      if (!check()) throw new ServiceError("Simulator display authorization ended.", 410);
      input.push(data);
    },
    async close() { close(); await serving; },
    async cancelInput() {
      // A live release must drain earlier events and reset the private gesture state before
      // another viewer can acquire input. Revocation discards the queue and waits for in-flight work.
      const drain = !ended && check();
      if (drain && await screen.barrier(data => input.push(data)).catch(() => false)) return true;
      close();
      await serving;
      return !drain;
    },
  };
}
