import { ServiceError } from "../../errors.ts";
import { createGuestAccess } from "../../guest/access.ts";
import { GuestHelperAccess } from "../../guest/helper-access.ts";
import type { ExecutionClock, RecordValue } from "../../runtime-process.ts";
import type { GuestAccess, Runtime } from "./runtime.ts";

export function configuredGuestAccess(config: RecordValue, state: string): GuestAccess | undefined {
  if ((config.templates as RecordValue[]).some(template => template.guestAccess)) return createGuestAccess(config, state);
}

/** Guest helper bindings belong to the runtime. The host supplies assignment authority. */
export class GuestAccessRouter {
  private readonly helpers = new WeakMap<Runtime, GuestAccess>();
  private readonly probeBackoff = new Map<string, { failures: number; next: number }>();
  private readonly unsupported: GuestAccess = {
    control: async () => { throw new ServiceError("Owned macOS access is unavailable.", 409, { code: "capability_unsupported" }); },
  };

  backend(runtime: Runtime, image: RecordValue, guest: GuestAccess | undefined, injected: GuestAccess | undefined,
    fixture: boolean, authority: (machine: RecordValue) => () => boolean, clock: ExecutionClock): Runtime | GuestAccess {
    if (injected) return injected;
    if (image.os !== "macos") return image.os === "linux" ? guest ?? runtime : runtime;
    if (!runtime.guestHelperBinding) return fixture ? runtime : this.unsupported;
    let helper = this.helpers.get(runtime);
    if (!helper) {
      helper = new GuestHelperAccess((m, i, f) => runtime.guestHelperBinding!(m, i, f, { authorized: authority(m), clock }));
      this.helpers.set(runtime, helper);
    }
    return helper;
  }

  readiness(backend: Runtime | GuestAccess, current: RecordValue, image: RecordValue, folder: string, result: RecordValue,
    now: () => number): Promise<void> | undefined {
    // A macOS desktop has no preparation recipe: its access is ready once the
    // launch's own helper answers the pinned identity challenge and shows a frame.
    result.accessReady = false;
    const ready = "ready" in backend ? backend.ready : undefined;
    const key = String(current.id), backoff = this.probeBackoff.get(key);
    const waiting = "Waiting for the verified macOS guest helper. A desktop whose helper stopped or whose launch certificate expired needs a new launch.";
    if (!ready) { result.detail = "This host has no verified macOS guest connection."; return; }
    if (backoff && now() < backoff.next) { result.detail = waiting; return; }
    // Retry an unresponsive helper with backoff (5 s doubling to 30 s).
    const unready = (detail: string) => {
      const failures = (backoff?.failures ?? 0) + 1;
      this.probeBackoff.set(key, { failures, next: now() + Math.min(30, 5 * 2 ** (failures - 1)) });
      result.detail = detail;
    };
    return (async () => {
      try {
        if (await ready.call(backend, current, image, folder)) {
          result.accessReady = true;
          this.probeBackoff.delete(key);
        } else unready("Waiting for the guest helper to show the desktop.");
      } catch { unready(waiting); }
    })();
  }

  probesReadiness(image: RecordValue, result: RecordValue): boolean {
    return image.os === "macos" && !!image.guestAccess && result.state === "running";
  }

  resetReadiness(id: string): void { this.probeBackoff.delete(id); }
}

export function preferProviderOperation(image: RecordValue, runtime: Runtime, backend: Runtime | GuestAccess): boolean {
  return backend === runtime || image.os !== "macos";
}
