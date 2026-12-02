import { isAbsolute } from "node:path";
import { ServiceError } from "../../errors.ts";
import { GuestAccess as LinuxGuestAccess } from "../../guest/access.ts";
import { GuestHelperAccess } from "../../guest/helper-access.ts";
import type { TerminalTarget } from "../../guest/remote-terminals.ts";
import { offersTerminal } from "../../protocol/terminal-capability.ts";
import type { Assignment, ModuleAdapters } from "../../protocol/host-module.ts";
import { AndroidProvider } from "../../providers/android.ts";
import { IOS_LEASE_ISOLATION } from "../../providers/ios.ts";
import { libvirtLeaseTemplate } from "../../providers/libvirt.ts";
import { mobileDisplayBoot, sameMobileDisplayBoot } from "../../providers/simulator-display.ts";
import type { RecordValue } from "../../runtime-process.ts";
import type { CaptureProvider } from "../images.ts";
import type { GuestAccess, Runtime } from "./runtime.ts";

export function guestRecorder(image: RecordValue): boolean { return image.os === "android"; }

export function mobileGuest(image: RecordValue): boolean {
  return image.os === "android" || image.os === "ios";
}

function hasMobileDisplay(runtime: Runtime): boolean {
  return !!(runtime.control && runtime.displayDensity && runtime.displayEpoch && runtime.withDisplayAuthorization && runtime.executionAllowed);
}

function terminalBoot(runtime: Runtime, machine: RecordValue, image: RecordValue, folder: string, recovery: boolean,
  authorized: () => boolean, acquire: () => () => void): Pick<TerminalTarget, "authorized" | "release" | "bootStopped" | "canRetryClose"> | undefined {
  const android = runtime instanceof AndroidProvider ? runtime : undefined;
  let boot: ReturnType<typeof mobileDisplayBoot> | null = null;
  if (!recovery && android) {
    try { boot = mobileDisplayBoot(runtime, machine, image, folder); } catch { return; }
  }
  const release = acquire();
  let stopped = false;
  const unwatch = boot && android ? android.watchTerminalStop(boot.identity, () => { stopped = true; }) : undefined;
  return {
    canRetryClose: !android,
    authorized: () => authorized() && (!boot || sameMobileDisplayBoot(runtime, machine, image, folder, boot)),
    bootStopped: () => stopped,
    release: () => { unwatch?.(); release(); },
  };
}

function terminalControl(runtime: Runtime, backend: Runtime | GuestAccess, machine: RecordValue, image: RecordValue, folder: string,
  request: Parameters<TerminalTarget["control"]>[0], live?: () => boolean, dispatch?: () => void): Promise<RecordValue> {
  if (runtime instanceof AndroidProvider && backend === runtime) {
    const operate = () => runtime.ownerShellControl(machine, image, folder, request, dispatch);
    return live ? runtime.withDisplayAuthorization(live, operate) : operate();
  }
  if (backend instanceof LinuxGuestAccess || backend instanceof GuestHelperAccess) {
    return backend.control(machine, image, folder, { ...request }, live ?? (() => true), dispatch);
  }
  dispatch?.();
  return backend.control!(machine, image, folder, { ...request });
}

function videoAdapter(runtime: Runtime, image: RecordValue, live: boolean) {
  const encoder = runtime.config?.videoEncoder;
  if (!runtime.openVideo || !runtime.pipe || typeof encoder !== "string" || !isAbsolute(encoder) || !mobileGuest(image)) return;
  // iOS is opt-in because idb cannot confirm stop on every installation.
  if (live && image.os === "ios" && runtime.config?.liveView !== true) return;
  return { encoder, guestSource: guestRecorder(image), openSource: runtime.openVideo.bind(runtime), openEncoder: runtime.pipe.bind(runtime) };
}

/** Stage 3 descriptors carry existing provider operations alongside their host routing rules. */
export function createRuntimeAdapters(runtime: Runtime, name: string) {
  const { kind } = runtime;
  const apple = kind === "apple", android = kind === "android", ios = kind === "ios", libvirt = kind === "libvirt";
  const mobile = android || ios;
  const capture = runtime as unknown as Partial<CaptureProvider>;
  const operations = (list: readonly string[]) => ({ operations: list });
  const nativeControl = mobile ? runtime.control?.bind(runtime) : undefined;
  const guestAccess = (image: RecordValue) => image.guestAccess === true &&
    (image.os === "linux" && (apple || libvirt) || image.os === "macos" && !!runtime.guestHelperBinding);
  const mobileAccess = (image: RecordValue) => !!nativeControl && image.os === kind && image.mode === "device";
  const adapters = {
    lifecycle: {
      descriptor: () => operations(["reconcile", ...(runtime.removeOwnedStorage ? ["removeOwnedStorage"] : [])]),
      check: () => runtime.check(),
      reconcile: (...args: Parameters<Runtime["reconcile"]>) => runtime.reconcile(...args),
      sweep: (active: Set<string>) => runtime.sweep?.(active),
      close: () => runtime.close?.(),
      leaseImage(image: RecordValue, selectors: RecordValue[]): boolean {
        // Admission uses the current provider identity, independent of its registered name.
        const { kind } = runtime;
        if (kind === "libvirt" ? image.os !== "linux" || !libvirtLeaseTemplate(image) :
          (kind !== "android" && kind !== "ios") || image.os !== kind) return false;
        return selectors.some(entry => entry.runtime === kind && entry.id === image.id && entry.revision === image.revision && entry.arch === image.arch &&
          (kind === "ios" ? entry.isolation === IOS_LEASE_ISOLATION : !("isolation" in entry)));
      },
      get preboot() { return runtime.kind === "apple"; },
      get coldFence() { return runtime.kind === "apple"; },
      nativeCleanup: () => runtime.kind === "apple" || ["libvirt", "android", "ios"].includes(runtime.kind) && !!runtime.stopForCleanup,
      get tunnelIsolation() { return runtime.kind === "android"; },
      get mobileUpkeep() { return runtime.kind === "android" || runtime.kind === "ios"; },
      baselineStore: name === "android",
      quarantineIntents: (machine: RecordValue) => runtime.kind === "android" ? [machine.deletion] :
        runtime.kind === "apple" || runtime.kind === "libvirt" ? [machine.deletion, machine.leaseCleanup] : [],
      captureSource: () => typeof capture.withCaptureSource === "function" ? capture as CaptureProvider : undefined,
    },
    ...(runtime.streamUpload || runtime.streamDownload || nativeControl || apple || libvirt || runtime.guestHelperBinding ? {
      files: {
        descriptor: ({ image }: Assignment) => operations([
          ...(mobileAccess(image) || guestAccess(image) ? ["list-files", "push", "pull"] : []),
          ...(runtime.streamUpload && (!android || runtime.config?.transferHelperManifest != null) || guestAccess(image) ? ["streamUpload"] : []),
          ...(runtime.streamDownload || guestAccess(image) ? ["streamDownload"] : []),
        ]),
      },
    } : {}),
    ...(runtime.desktop || runtime.openVideo || nativeControl || apple || libvirt || hasMobileDisplay(runtime) || runtime.guestHelperBinding ? {
      display: {
        descriptor: ({ image }: Assignment) => operations([
          ...(runtime.desktop || guestAccess(image) && image.mode === "desktop" ? ["desktop"] : []),
          ...(mobileAccess(image) ? ["screenshot"] : []),
          ...(mobileDisplay() === image.os && image.mode === "device" ? ["simulatorDisplay"] : []),
          ...(videoAdapter(runtime, image, false) ? ["openVideo"] : []),
        ]),
        mobileOffer: mobileDisplay,
        mobileTarget(image: RecordValue, machine: RecordValue, offered: unknown) {
          return image.mode === "device" && typeof machine.ownerId === "string" && runtime.kind === image.os &&
            Array.isArray(offered) && offered.includes(image.os) && hasMobileDisplay(runtime);
        },
        video: (image: RecordValue, live: boolean) => videoAdapter(runtime, image, live),
      },
    } : {}),
    ...(name === "apple" || runtime instanceof AndroidProvider || runtime.control ? {
      terminal: {
        descriptor: ({ image }: Assignment) => operations(offersTerminal(terminalPlatforms(image.guestAccess === true), image)
          ? ["shell-open", "shell-read", "shell-write", "shell-resize", "shell-close"] : []),
        platforms: terminalPlatforms,
        accepts: (image: RecordValue) => image.os === "android" || runtime.kind === "apple",
        boot: (machine: RecordValue, image: RecordValue, folder: string, recovery: boolean, authorized: () => boolean, acquire: () => () => void) =>
          terminalBoot(runtime, machine, image, folder, recovery, authorized, acquire),
        control: (backend: Runtime | GuestAccess, machine: RecordValue, image: RecordValue, folder: string,
          request: Parameters<TerminalTarget["control"]>[0], live?: () => boolean, dispatch?: () => void) =>
          terminalControl(runtime, backend, machine, image, folder, request, live, dispatch),
      },
    } : {}),
    ...(android && nativeControl ? {
      commands: { descriptor: ({ image }: Assignment) => operations(mobileAccess(image) ? ["shell"] : []), control: nativeControl },
    } : {}),
    ...(nativeControl || apple || libvirt || runtime.guestHelperBinding ? {
      input: { descriptor: ({ image }: Assignment) => operations(mobileAccess(image) ? ["tap", "swipe", "text", "key", "rotate"] :
        guestAccess(image) && image.mode === "desktop" ? ["desktop"] : []) },
      accessibility: { descriptor: ({ image }: Assignment) => operations(mobileAccess(image) || guestAccess(image)
        ? ["accessibility", "accessibility-action"] : []) },
    } : {}),
    ...(nativeControl || runtime.operate && (runtime.inspectInstall || runtime.installArtifact) ? {
      apps: {
        descriptor: ({ image }: Assignment) => operations(mobileGuest(image) ? [
          ...(mobileAccess(image) ? ["apps", "install", "uninstall", "launch", "terminate", "open-url"] : []),
          ...(runtime.inspectInstall ? ["inspectInstall"] : []), ...(runtime.installArtifact ? ["installArtifact"] : []),
        ] : []),
        installFormat: (image: RecordValue) => image.os === "android" ? "apk" as const : image.os === "ios" ? "ios-app-tar" as const : undefined,
      },
    } : {}),
    ...(runtime.openTunnel || runtime.tunnelMappingAbsent || runtime.closeTunnels ? {
      network: {
        descriptor: () => operations(runtime.openTunnel && runtime.config?.leaseTunnelProtocol === 1 ? ["openTunnel"] : []),
        open: runtime.openTunnel?.bind(runtime),
        mappingAbsent: runtime.tunnelMappingAbsent?.bind(runtime),
        close: runtime.closeTunnels?.bind(runtime),
      },
    } : {}),
  };
  return adapters satisfies ModuleAdapters;

  function mobileDisplay(): string | undefined {
    if ((name === "android" || name === "ios") && runtime.kind === name && hasMobileDisplay(runtime)) return name;
  }

  function terminalPlatforms(linuxGuest: boolean): string[] {
    if (name === "android" && runtime instanceof AndroidProvider && runtime.transport?.shells) return ["android"];
    if (name === "apple") return [...(linuxGuest ? ["linux"] : []), ...(runtime.guestHelperBinding ? ["macos"] : [])];
    return [];
  }
}
