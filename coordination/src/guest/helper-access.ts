import { ServiceError } from "../errors.ts";
import { exact, GuestHelperBinding, MAX_INSPECTION_BYTES, validateSnapshot } from "../protocol/session-protocol.ts";
import { GuestChunkFiles } from "./chunk-files.ts";
import { GuestChunkShells } from "./chunk-shells.ts";
import { connect as connectGuestDisplay } from "./display.ts";
import type { DisplayConnection } from "./display.ts";
import { jsonBytes } from "../protocol/transfers.ts";
import type { ByteReader, VerifiedDownload } from "../protocol/transfers.ts";

/** Native helper facade; only an owner-injected authenticated assignment binding can enable it. */
export class GuestHelperAccess {
  readonly inspectionSystems = new Set(["macos"]);
  readonly supportsScopedDesktop = true;
  constructor(readonly resolve: (machine: Record<string, unknown>, image: Record<string, unknown>, folder: string) => GuestHelperBinding | Promise<GuestHelperBinding>) {}
  private async binding(machine: Record<string, unknown>, image: Record<string, unknown>, folder: string): Promise<GuestHelperBinding> {
    if (image.os !== "macos") throw new ServiceError("This guest helper adapter supports macOS only.", 409, { code: "capability_unsupported" });
    const binding = await this.resolve(machine, image, folder);
    if (!(binding instanceof GuestHelperBinding)) throw new ServiceError("Native guest assignment binding is missing.", 409);
    return binding;
  }
  private app(app: string | undefined): void { if (app !== undefined) throw new ServiceError("Native guest files do not use simulator app containers.", 400); }
  async control(machine: Record<string, unknown>, image: Record<string, unknown>, folder: string, request: Record<string, unknown>, terminalAuthority?: () => boolean, dispatch?: () => void): Promise<Record<string, unknown>> {
    const args = request.arguments;
    if (!args || typeof args !== "object" || Array.isArray(args)) throw new ServiceError("Invalid native guest arguments.", 400);
    const action = request.action;
    if (typeof action === "string" && ["shell-open", "shell-read", "shell-write", "shell-resize", "shell-close"].includes(action)) {
      const b = await this.binding(machine, image, folder);
      return new GuestChunkShells((path, body) => {
        if (terminalAuthority && !terminalAuthority()) throw new ServiceError("Terminal authorization ended before guest dispatch.", 410);
        return b.call(path, body, action === "shell-close", dispatch);
      }).control(action, args as Record<string, unknown>);
    }
    if (action === "list-files") {
      const v = exact(args, ["path"]), b = await this.binding(machine, image, folder);
      return new GuestChunkFiles((path, body) => b.call(path, body, false, dispatch)).list(v.path as string, terminalAuthority);
    }
    if (action === "accessibility" && !Object.keys(args).length) return this.inspect(machine, image, folder, terminalAuthority);
    throw new ServiceError("This action requires an owned display context or is unsupported.", 409, { code: "capability_unsupported", retryable: false });
  }
  async inspect(machine: Record<string, unknown>, image: Record<string, unknown>, folder: string, authorized?: () => boolean): Promise<Record<string, unknown>> {
    const b = await this.binding(machine, image, folder);
    if (authorized && !authorized()) throw new ServiceError("Guest authorization ended before dispatch.", 410);
    const value = await b.call("/v1/accessibility", null);
    jsonBytes(value, MAX_INSPECTION_BYTES); validateSnapshot(value);
    if (value.source !== "macos-accessibility" || value.coordinateSpace !== "screen-points") throw new ServiceError("Native accessibility source or coordinates differ.", 409);
    return value;
  }
  private readonly displayed = new WeakMap<GuestHelperBinding, number>();
  /** Desktop readiness: a verified binding to this launch's helper whose display returned a
   * well-formed frame within the last 30 seconds. The probe is a read; it claims and resets
   * no input. Re-probing keeps Ready from outliving the helper or its certificate. */
  async ready(machine: Record<string, unknown>, image: Record<string, unknown>, folder: string, now = performance.now()): Promise<boolean> {
    const b = await this.binding(machine, image, folder), last = this.displayed.get(b);
    if (last === undefined || now - last >= 30000) {
      let value: Record<string, unknown>;
      try { value = await b.call("/v1/display/frame", null); }
      catch (error) {
        // The helper refuses a frame while a user's input is in flight. That is a live helper,
        // not a lost one: keep the last verified result and probe again on the next poll.
        if (error instanceof ServiceError && error.status === 409 && ["input_busy", "input_stale"].includes(error.code)) {
          if (!b.authorized()) throw new ServiceError("Guest helper binding ended.", 410);
          return last !== undefined;
        }
        throw error;
      }
      const frame = value.frame && typeof value.frame === "object" ? value.frame as Record<string, unknown> : {};
      const size = (n: unknown) => Number.isSafeInteger(n) && (n as number) > 0 && (n as number) <= 4096;
      if (typeof frame.pngBase64 !== "string" || !frame.pngBase64.startsWith("iVBORw0KGgo") || !size(frame.width) || !size(frame.height)) { this.displayed.delete(b); return false; }
      this.displayed.set(b, now);
    }
    if (!b.authorized()) throw new ServiceError("Guest helper binding ended.", 410);
    return true;
  }
  async desktop(machine: Record<string, unknown>, image: Record<string, unknown>, folder: string): Promise<DisplayConnection> { return this.desktopSession(machine, image, folder, () => true); }
  async desktopSession(machine: Record<string, unknown>, image: Record<string, unknown>, folder: string, authorized: () => boolean): Promise<DisplayConnection> {
    const b = await this.binding(machine, image, folder);
    return connectGuestDisplay((path, body) => b.call(path, body, path === "/v1/display/release"), () => authorized() && b.authorized(), b.cleanupAuthorized ?? b.authorized);
  }
  async streamUpload(machine: Record<string, unknown>, image: Record<string, unknown>, folder: string, path: string, app: string | undefined, reader: ByteReader, size: number, authorized: () => boolean): Promise<{ uploaded: number; durable: true }> {
    this.app(app); const b = await this.binding(machine, image, folder);
    return new GuestChunkFiles((route, body) => b.call(route, body)).upload(path, reader, size, () => authorized() && b.authorized());
  }
  async streamDownload(machine: Record<string, unknown>, image: Record<string, unknown>, folder: string, path: string, app?: string, authorized: () => boolean = () => true): Promise<VerifiedDownload> {
    this.app(app); const b = await this.binding(machine, image, folder);
    return new GuestChunkFiles((route, body) => b.call(route, body)).download(path, () => authorized() && b.authorized());
  }
}
