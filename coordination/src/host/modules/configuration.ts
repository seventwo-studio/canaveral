import { readFileSync } from "node:fs";
import { release } from "node:os";
import { isAbsolute, join } from "node:path";
import { object, ServiceError } from "../../errors.ts";
import { guestRecipe, loadHelperArtifacts } from "../../guest/access.ts";
import { enabledRuntimes, hostProvider, HOST_RUNTIMES, normalizeOperatorTemplate as normalizeTemplate, resources, runtimeFor, text } from "../../protocol/templates.ts";
import { tunnelStorageProblem } from "../../providers/android-tunnels.ts";
import type { RecordValue } from "../../runtime-process.ts";
import type { ImportOptions } from "../images.ts";
import { IOS_LEASE_ISOLATION } from '../../providers/ios.ts';
import { libvirtLeaseTemplate, localLibvirtUri } from "../../providers/libvirt.ts";
import { checkLibvirtLeaseHelper, libvirtLeaseHelper, libvirtLeaseKernelSupported } from "../../providers/libvirt-native.ts";
import { specification } from "../../protocol/images.ts";
import { inferenceOffer, INFERENCE_HOST_PROVIDERS } from "../../protocol/inference.ts";

const PRIVATE_CONFIG = new Set(["url", "stateDir", "enrollmentToken", "allowHTTP", "caFile", "leaseClockHelper", "coldStorage", "coldStorageConfigFile"]);

function libvirtRuntimeSettings(config: RecordValue): RecordValue | undefined {
  if (config.provider === "libvirt") return config;
  if (config.provider === "linux") return enabledRuntimes(config).libvirt as RecordValue | undefined;
  return undefined;
}

/** Only supervised Android emulators, guardian-supervised libvirt VMs and, by explicit operator
 * opt-in, supervised iOS simulators have independent native deadline enforcement and owned
 * cleanup. A libvirt lease image needs the pinned native lease helper on Linux 6.5 or later and
 * a headless x64 BIOS Linux template (see hostOffer). Every other runtime keeps
 * refusing lease declarations, whatever the configuration.
 *
 * iOS (owner decision, 21 November 2026): a simulator app is an ordinary process of the Mac
 * host's user, so a leased simulator is not fenced from the host. A host therefore advertises
 * an iOS lease image only when that selector itself declares `isolation: "shared-host"`, on
 * macOS, with the native supervisor and the lease's control companion configured. There is no
 * default for the declaration and nothing outside this configuration can supply it. */
export function leaseOffer(config: RecordValue, platform: NodeJS.Platform = process.platform, kernel: string = release(), checkHelper = checkLibvirtLeaseHelper): RecordValue {
  if (!("leaseProtocol" in config) && !("leaseImages" in config)) {
    if ("leaseTunnelProtocol" in config) throw new ServiceError("Lease tunnels require lease execution on this host.", 400);
    if ("leaseWarmPool" in config) throw new ServiceError("Warm devices need supervised Android lease execution on this host.", 400);
    return {};
  }
  const refuse = (detail = "before native fencing and owned cleanup acceptance"): never => { throw new ServiceError(`This runner cannot advertise lease execution ${detail}.`, 400); };
  if (config.leaseProtocol !== 1 || !Array.isArray(config.leaseImages) || !config.leaseImages.length || config.leaseImages.length > 100) refuse();
  const provider = String(config.provider);
  const runtime = (kind: "android" | "ios"): RecordValue | undefined => {
    try { const settings = provider === kind ? config : Object.hasOwn(HOST_RUNTIMES, provider) ? enabledRuntimes(config)[kind] : undefined; return settings === undefined ? undefined : object(settings); }
    catch { return refuse(); }
  };
  const absolute = (value: unknown): boolean => typeof value === "string" && isAbsolute(value);
  if (!absolute(config.leaseClockHelper)) refuse();
  let libvirtToCheck: RecordValue | undefined;
  const leaseImages = (config.leaseImages as unknown[]).map(value => {
    const entry = object(value), fields = Object.keys(entry).sort().join();
    const identity = () => ({ id: text(entry.id, "lease image id"), revision: text(entry.revision, "lease image revision"), arch: text(entry.arch, "lease image arch") });
    if (entry.runtime === "android") {
      if (fields !== "arch,id,revision,runtime" || !absolute(runtime("android")?.leaseSupervisor) || !["darwin", "linux"].includes(platform)) refuse();
      return { ...identity(), runtime: "android" };
    }
    if (entry.runtime === "ios") {
      const ios = runtime("ios");
      if (fields !== "arch,id,isolation,revision,runtime" || entry.isolation !== IOS_LEASE_ISOLATION) refuse("for an iOS simulator without the explicit shared-host isolation declaration on its lease image");
      if (!ios || !absolute(ios.leaseSupervisor) || !absolute(ios.idbCompanion) || ios.xcrun !== undefined && !absolute(ios.xcrun) || platform !== "darwin") refuse("for iOS simulators without macOS, the native lease supervisor and an absolute idbCompanion");
      return { ...identity(), runtime: "ios", isolation: IOS_LEASE_ISOLATION };
    }
    if (entry.runtime === "libvirt") {
      const libvirt = libvirtRuntimeSettings(config);
      if (fields !== "arch,id,revision,runtime" || platform !== "linux" || !libvirt) refuse("for libvirt VMs without a Linux libvirt runtime");
      let helper: ReturnType<typeof libvirtLeaseHelper>;
      try { helper = libvirtLeaseHelper(libvirt); } catch { helper = undefined; }
      if (!helper) return refuse("for libvirt VMs without the pinned lease helper (leaseHelper and leaseHelperSha256)");
      if (config.leaseClockHelper !== helper.path) refuse("for libvirt VMs unless leaseClockHelper names the pinned lease helper");
      libvirtToCheck = libvirt;
      return { ...identity(), runtime: "libvirt" };
    }
    return refuse();
  });
  if (libvirtToCheck) {
    checkHelper(libvirtToCheck, kernel);
    if (!libvirtLeaseKernelSupported(kernel)) throw new ServiceError("Libvirt leases need Linux 6.5 or later for Unix peer pidfds.", 400, { code: "libvirt_lease_kernel_unsupported" });
  }
  const offer: RecordValue = { leaseProtocol: 1, leaseImages };
  // Lease port tunnels are off unless the operator declares them. Their host-side sockets live in
  // each lease's private storage, so the storage path must fit a Unix socket address.
  if (config.leaseTunnelProtocol !== undefined) {
    if (config.leaseTunnelProtocol !== 1) throw new ServiceError("Unsupported lease tunnel protocol.", 400);
    const android = runtime("android");
    if (!android || !leaseImages.some(image => image.runtime === "android")) throw new ServiceError("Lease tunnels require an Android lease image on this host.", 400);
    const root = typeof android.storage === "string" ? android.storage : typeof config.storage === "string" ? join(config.storage, "android") : undefined;
    const problem = root === undefined ? "Lease tunnels need a configured Android storage path." : tunnelStorageProblem(root);
    if (problem) throw new ServiceError(problem, 400);
    offer.leaseTunnelProtocol = 1;
  }
  // Warm devices are an explicit host opt-in with the host's own bounds. The controller's targets
  // can only be smaller; this runner refuses a warm assignment beyond them whatever it is sent.
  if ("leaseWarmPool" in config) {
    if (!leaseImages.some(image => image.runtime === "android")) throw new ServiceError("Warm devices need supervised Android lease execution on this host.", 400);
    const pool = object(config.leaseWarmPool), bound = (key: string, minimum: number, maximum: number): number => {
      const value = pool[key];
      if (typeof value !== "number" || !Number.isSafeInteger(value) || value < minimum || value > maximum) throw new ServiceError(`leaseWarmPool.${key} must be an integer from ${minimum} to ${maximum}.`, 400);
      return value;
    };
    if (Object.keys(pool).sort().join() !== "maxAgeSeconds,maxDevices") throw new ServiceError("leaseWarmPool takes exactly maxDevices and maxAgeSeconds.", 400);
    offer.warmPool = { maxDevices: bound("maxDevices", 1, 64), maxAgeSeconds: bound("maxAgeSeconds", 60, 86400) };
  }
  return offer;
}
export function hostOffer(config: RecordValue, platform: NodeJS.Platform = process.platform, kernel: string = release(), checkHelper = checkLibvirtLeaseHelper): RecordValue {
  const provider = hostProvider(config.provider);
  const leases = leaseOffer(config, platform, kernel, checkHelper);
  if (!Array.isArray(config.templates) || config.templates.length > 100) throw new ServiceError("Offer at most 100 installed templates.", 400);
  let templates = config.templates.map(normalizeTemplate);
  if (new Set(templates.map(t => `${t.id}@${t.revision}:${t.arch}`)).size !== templates.length) throw new ServiceError("Duplicate installed template revision.", 400);
  if (Object.hasOwn(HOST_RUNTIMES, provider)) { enabledRuntimes(config); for (const image of templates) runtimeFor(config, image); }
  else for (const image of templates) if (["android", "ios"].includes(image.os) ? image.os !== provider : ["android", "ios", "native"].includes(provider)) throw new ServiceError("Template requires a matching runtime.", 400);
  if (config.offerTemplateRevisions !== undefined) {
    const selected = config.offerTemplateRevisions;
    if (!Array.isArray(selected) || !selected.length || selected.some(x => typeof x !== "string" || !templates.some(t => `${t.id}@${t.revision}:${t.arch}` === x))) throw new ServiceError("Offered revisions must be installed locally.", 400);
    templates = templates.filter(t => selected.includes(`${t.id}@${t.revision}:${t.arch}`));
  }
  const offer: RecordValue = { name: text(config.name, "host name"), provider, capacity: resources(config.capacity), templates };
  if (Object.hasOwn(HOST_RUNTIMES, provider)) offer.runtimes = Object.keys(enabledRuntimes(config)).sort();
  for (const entry of (leases.leaseImages ?? []) as RecordValue[]) {
    if (entry.runtime === "libvirt") {
      // Only the natively qualified template boots a lease: headless x64 BIOS Linux on the libvirt runtime.
      const raw = (config.templates as RecordValue[]).find(t => t.id === entry.id && t.revision === entry.revision && t.arch === entry.arch);
      const offered = templates.some(t => t.id === entry.id && t.revision === entry.revision && t.arch === entry.arch);
      if (!raw || !offered || !libvirtLeaseTemplate(raw) || (Object.hasOwn(HOST_RUNTIMES, provider) ? runtimeFor(config, raw) !== "libvirt" : provider !== "libvirt")) {
        throw new ServiceError("Libvirt lease images must name offered headless x64 BIOS Linux templates without TPM, secure boot or guest access.", 400);
      }
      continue;
    }
    if (!templates.some(t => t.id === entry.id && t.revision === entry.revision && t.arch === entry.arch && t.os === entry.runtime)) throw new ServiceError(`Lease images must name offered ${entry.runtime === "ios" ? "iOS" : "Android"} templates.`, 400);
  }
  // An account-owned emulator launches without the lease isolation arguments, so it can reach this
  // host's adb server and, through it, the device port of another lease's tunnel. A host that
  // declares tunnels therefore offers Android templates for leases only, and refuses to start.
  if (leases.leaseTunnelProtocol === 1 && templates.some(t => t.os === "android" && !((leases.leaseImages ?? []) as RecordValue[]).some(entry => entry.id === t.id && entry.revision === t.revision && entry.arch === t.arch))) {
    throw new ServiceError("A host that declares lease tunnels may offer only leased Android templates; move account-owned Android devices to another host.", 400);
  }
  Object.assign(offer, leases);
  // An inference adapter must provide its validated public catalogue explicitly;
  // executable paths, model directories and resource guard settings stay private.
  if (config.inference !== undefined) {
    if (!INFERENCE_HOST_PROVIDERS.includes(provider)) throw new ServiceError("Embedded inference requires a native Mac or Linux host.", 400);
    offer.inference = inferenceOffer(config.inference);
  }
  return offer;
}
export function validateKubernetesRuntimes(config: RecordValue): void {
  const runtimes = config.provider === "linux" ? enabledRuntimes(config) : {};
  const libvirt = config.provider === "libvirt" ? config : runtimes.libvirt;
  if ((!libvirt && config.provider !== "native") || Object.keys(runtimes).length > 1) {
    throw new ServiceError("Kubernetes hosts support native inference and libvirt runtimes.", 400);
  }
  if (libvirt) localLibvirtUri({ ...config, ...libvirt, deployment: config.deployment });
}

export function leaseClockPin(config: RecordValue, platform: NodeJS.Platform) {
  const leases = leaseOffer(config, platform);
  const pinned = (leases.leaseImages as RecordValue[] | undefined)?.some(image => image.runtime === "libvirt") ?? false;
  return { pinned, sha256: pinned ? libvirtLeaseHelper(libvirtRuntimeSettings(config))?.sha256 : undefined };
}

export function configuredModules(config: RecordValue, state: string) {
  const provider = String(config.provider);
  const clean = Object.fromEntries(Object.entries(config).filter(([key]) => !PRIVATE_CONFIG.has(key)));
  // Leased Android guests must not reach the controller's port on this host; the probe needs only the number.
  try { const controller = new URL(String(config.url)); clean.leaseControllerPort = Number(controller.port || (controller.protocol === "https:" ? 443 : 80)); } catch { /* no controller URL */ }
  const registrations = Object.hasOwn(HOST_RUNTIMES, provider) ?
    Object.entries(enabledRuntimes(config)).map(([kind, options]) => ({
      config: { ...clean, ...options, provider: kind, deployment: clean.deployment,
        storage: options.storage ?? join(String(clean.storage), kind), templates: (clean.templates as RecordValue[]).filter(i => runtimeFor(config, i) === kind) },
      state: String(options.stateDirectory ?? state),
    })) : provider === "native" ? [] : [{ config: clean, state }];

  return { clean, registrations };
}

export function configuredRuntimeName(config: RecordValue, image: RecordValue): string {
  return Object.hasOwn(HOST_RUNTIMES, String(config.provider)) ? runtimeFor(config, image) : String(config.provider);
}

export function imageCache(config: RecordValue, image: RecordValue): unknown {
  const runtime = Object.hasOwn(HOST_RUNTIMES, String(config.provider)) ? enabledRuntimes(config)[runtimeFor(config, image)] : undefined;
  return runtime?.imageCache ?? config.imageCache;
}

export function runtimeImage(image: RecordValue): RecordValue {
  // Mobile storage binds the full public template, including normalized defaults.
  return structuredClone(["android", "ios"].includes(String(image.os)) ? { ...image, ...normalizeTemplate(image) } : image);
}

export function imageSettings(config: RecordValue, metadata: RecordValue): ImportOptions {
  const spec = specification(metadata), kind = configuredRuntimeName(config, spec);
  const compatible: Record<string, string[]> = { apple: ["linux", "macos"], libvirt: ["linux", "windows"], hyperv: ["linux", "windows"] };
  if (!compatible[kind]?.includes(String(spec.os))) throw new ServiceError("Runtime cannot provision this image OS.", 409);
  const arch = process.arch === "arm64" ? "arm64" : process.arch === "x64" ? "amd64" : undefined;
  if (spec.arch !== arch) throw new ServiceError("Image architecture must match this host.", 400);
  if (kind === "apple" && (Number(object(spec.minimum).memoryMiB) % 1024 || spec.os === "macos" && spec.format !== "ipsw" || spec.os === "linux" && !["iso", "raw", "qcow2"].includes(String(spec.format)))) throw new ServiceError("Apple import requires compatible media and whole GiB memory.", 409);
  if (kind === "hyperv" && spec.format !== "vhdx") throw new ServiceError("Hyper-V import requires VHDX.", 409);
  // An automatic guest-access import needs the host's signed/helper bundle
  // recipe; accepting the flag without installing that recipe would invent readiness.
  let prepare = config.guestPreparation;
  if (spec.guestAccess && !prepare) {
    const runtimeConfig = Object.hasOwn(HOST_RUNTIMES, String(config.provider)) ? object(enabledRuntimes(config)[kind]) : config;
    const settings = object(runtimeConfig.guestAccess ?? config.guestAccess);
    const manifest = settings.helperManifest ?? config.guestHelperManifest ?? process.env.CANAVERAL_GUEST_BUNDLE;
    if (typeof settings.identityFile !== "string" || typeof manifest !== "string") throw new ServiceError("Configure the verified guest SSH identity and service bundle before import.", 409);
    prepare = guestRecipe(readFileSync(`${settings.identityFile}.pub`, "utf8").trim(), spec.mode === "desktop" ? "desktop" : "headless", loadHelperArtifacts(manifest));
  }
  return { memoryStep: kind === "apple" ? 1024 : 1, ...(spec.guestAccess ? { prepare: object(prepare) } : {}) };
}
