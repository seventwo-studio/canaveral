import { identifier } from "../consumers.ts";
import type { Resources } from "../consumers.ts";
import { object, ServiceError } from "../errors.ts";

export type Json = Record<string, unknown>;

export const shaPattern = /^[a-f0-9]{64}$/;
export function same(a: unknown, b: unknown): boolean { return canonical(a) === canonical(b); }
export function canonical(value: unknown): string {
  if (Array.isArray(value)) return `[${value.map(canonical).join(",")}]`;
  if (value !== null && typeof value === "object") return `{${Object.keys(value).sort().map(k => `${JSON.stringify(k)}:${canonical((value as Json)[k])}`).join(",")}}`;
  return JSON.stringify(value) ?? "null";
}
export function fields(value: Json, allowed: readonly string[], required: readonly string[] = allowed): void {
  if (Object.keys(value).some(k => !allowed.includes(k)) || required.some(k => !Object.hasOwn(value, k))) throw new ServiceError("Invalid image fields.", 400);
}
export function text(value: unknown, label: string, max = 100): string {
  if (typeof value !== "string" || !value.trim() || Array.from(value).length > max) throw new ServiceError(`Invalid ${label}.`, 400);
  return value;
}
export function bytes(value: unknown): number {
  if (typeof value !== "number" || !Number.isSafeInteger(value) || value < 512) throw new ServiceError("Invalid image content length.", 400);
  return value;
}
export function resources(value: unknown): Resources {
  const r = object(value), result = {} as Resources;
  for (const k of ["cpu", "memoryMiB", "diskGiB"] as const) {
    if (typeof r[k] !== "number" || !Number.isSafeInteger(r[k]) || r[k] < 1 || r[k] > 1_048_576) throw new ServiceError(`Invalid ${k}.`, 400);
    result[k] = r[k];
  }
  return result;
}
export interface ImageSpec extends Json {
  id: string; name: string; os: "linux" | "windows" | "macos"; arch: "arm64" | "amd64";
  mode: "desktop" | "headless"; mediaType: "disk" | "installer"; format: string; minimum: Resources; guestAccess?: true;
}
export interface ImageMetadata extends ImageSpec { sha256: string; bytes: number; kind: "base" | "derived"; revision: "1" }
export function specification(value: unknown): ImageSpec {
  const v = object(value);
  fields(v, ["id", "name", "os", "arch", "mode", "mediaType", "format", "minimum", "guestAccess"], ["id", "name", "os", "arch", "mediaType", "format", "minimum"]);
  const mode = v.mode ?? "desktop";
  if (!["linux", "windows", "macos"].includes(String(v.os)) || !["arm64", "amd64"].includes(String(v.arch)) || !["desktop", "headless"].includes(String(mode))) throw new ServiceError("Choose a supported VM operating system, architecture and mode.", 400);
  const formats: Record<string, string[]> = { installer: ["iso", "ipsw"], disk: ["raw", "qcow2", "vhdx"] };
  if (!formats[String(v.mediaType)]?.includes(String(v.format))) throw new ServiceError("Installer media and installed boot disks require distinct formats.", 400);
  if (v.guestAccess != null && typeof v.guestAccess !== "boolean") throw new ServiceError("Invalid guest access flag.", 400);
  if (v.guestAccess && (v.os !== "linux" || v.mediaType !== "disk")) throw new ServiceError("Automatic guest access requires an installed Linux disk.", 400);
  return { id: identifier(v.id), name: text(v.name, "image name"), os: v.os as ImageSpec["os"], arch: v.arch as ImageSpec["arch"], mode: mode as ImageSpec["mode"], mediaType: v.mediaType as ImageSpec["mediaType"], format: String(v.format), minimum: resources(v.minimum), ...(v.guestAccess ? { guestAccess: true as const } : {}) };
}

export interface RegistryEntry extends Json {
  id: string; name: string; publisher: string; os: ImageSpec["os"]; arch: ImageSpec["arch"];
  mode: "desktop"; mediaType: ImageSpec["mediaType"]; format: string; sourcePage: string;
  resolver: string | null; status: string; minimum: Resources; note: string;
}
export function catalogue(): RegistryEntry[] {
  const entries: RegistryEntry[] = [];
  function add(id: string, name: string, publisher: string, os: RegistryEntry["os"], arch: RegistryEntry["arch"], mediaType: RegistryEntry["mediaType"], format: string, sourcePage: string, resolver: string | null, note: string, extra: Json = {}): void {
    entries.push({ id, name, publisher, os, arch, mode: "desktop", mediaType, format, sourcePage, resolver, status: resolver ? "available" : "manual", minimum: { cpu: 2, memoryMiB: 4096, diskGiB: os === "linux" ? 32 : 64 }, note, ...extra });
  }
  add("macos-supported", "macOS · latest supported restore", "Apple", "macos", "arm64", "installer", "ipsw", "https://developer.apple.com/documentation/virtualization/installing-macos-on-a-virtual-machine", "apple", "Resolved by Apple on the selected Apple silicon Mac. Installation and guest access have separate runtime requirements.");
  for (const arch of ["amd64", "arm64"] as const) {
    for (const release of ["24.04", "26.04"]) for (const flavor of ["desktop", "server"]) add(`ubuntu-${release}-${flavor}-${arch}`, `Ubuntu ${release} LTS · ${flavor}`, "Canonical", "linux", arch, "installer", "iso", `https://releases.ubuntu.com/${release}/`, "ubuntu-iso", "Installation media requires an installer console; guest services start after installation.", { release, flavor });
    add(`ubuntu-noble-cloud-${arch}`, "Ubuntu 24.04 LTS · cloud disk", "Canonical", "linux", arch, "disk", "qcow2", "https://cloud-images.ubuntu.com/releases/noble/release/", "ubuntu-cloud", "Installed cloud disk; Linux guest services require configured preparation.");
    add(`debian-stable-netinst-${arch}`, "Debian stable · network installer", "Debian", "linux", arch, "installer", "iso", "https://www.debian.org/CD/netinst/", "debian", "Small installer; downloads packages during installation.");
    add(`fedora-workstation-${arch}`, "Fedora Workstation · stable", "Fedora Project", "linux", arch, "installer", "iso", "https://fedoraproject.org/workstation/download/", "fedora", "Latest stable Workstation ISO; prereleases are excluded.");
    add(`windows-11-iso-${arch}`, "Windows 11 · installation ISO", "Microsoft", "windows", arch, "installer", "iso", `https://www.microsoft.com/en-us/software-download/windows11${arch === "arm64" ? "arm64" : ""}`, null, "Choose edition and language on Microsoft’s site, then import the downloaded ISO. Activation and runtime support are separate.");
    add(`windows-11-evaluation-${arch}`, "Windows 11 Enterprise · evaluation", "Microsoft", "windows", arch, "installer", "iso", "https://www.microsoft.com/en-us/evalcenter/evaluate-windows-11-enterprise", null, "Microsoft registration is required; download from Microsoft, then import.");
  }
  add("windows-development-vm", "Windows development VM", "Microsoft", "windows", "amd64", "disk", "vhdx", "https://developer.microsoft.com/en-us/windows/downloads/virtual-machines/", null, "The former prebuilt VM page redirects to developer tools. Import a licensed disk or official installation media.", { status: "unavailable" });
  return entries;
}
export function registryEntry(id: unknown): RegistryEntry {
  const result = catalogue().find(e => e.id === id);
  if (!result) throw new ServiceError("Unknown base image registry entry.", 404);
  return result;
}
const publisherHosts = new Set(["releases.ubuntu.com", "cdimage.ubuntu.com", "cloud-images.ubuntu.com", "cdimage.debian.org", "chuangtzu.ftp.acc.umu.se", "saimei.ftp.acc.umu.se", "fedoraproject.org", "dl.fedoraproject.org", "download.fedoraproject.org"]);
export function allowedUrl(value: unknown): value is string {
  if (typeof value !== "string") return false;
  try {
    const u = new URL(value);
    return u.protocol === "https:" && !u.username && !u.password && !u.hash && (!u.port || u.port === "443") && (publisherHosts.has(u.hostname) || u.hostname === "cdn-apple.com" || u.hostname.endsWith(".cdn-apple.com"));
  } catch { return false; }
}
export interface RegistrySource { url: string; sha256: string | null; bytes: number; version: string }
export function validateEntrySource(item: RegistryEntry, value: unknown): RegistrySource {
  const s = object(value); fields(s, ["url", "sha256", "bytes", "version"]);
  if (!allowedUrl(s.url) || (s.sha256 !== null && (typeof s.sha256 !== "string" || !shaPattern.test(s.sha256)))) throw new ServiceError("Invalid resolved registry source or publisher checksum.", 400);
  const u = new URL(s.url), origins: Record<string, string[]> = { "ubuntu-iso": ["releases.ubuntu.com", "cdimage.ubuntu.com"], "ubuntu-cloud": ["cloud-images.ubuntu.com"], debian: ["cdimage.debian.org"], fedora: ["dl.fedoraproject.org"] };
  if (item.resolver === "apple") {
    if (!u.hostname.endsWith(".cdn-apple.com") || !u.pathname.toLowerCase().endsWith(".ipsw")) throw new ServiceError("macOS source must be an Apple restore archive.", 400);
  } else if (!origins[item.resolver ?? ""]?.includes(u.hostname) || !s.sha256) throw new ServiceError("Registry source must match its publisher and include a checksum.", 400);
  return { url: s.url, sha256: s.sha256 as string | null, bytes: bytes(s.bytes), version: text(s.version, "registry source version", 200) };
}
export function validateImage(value: unknown): ImageMetadata {
  const v = object(value);
  fields(v, ["id", "name", "os", "arch", "mode", "mediaType", "format", "minimum", "guestAccess", "sha256", "bytes", "kind", "revision", "sourceMachineId", "baseImageId", "identityPolicy", "registry", "consistency"], ["id", "name", "os", "arch", "mode", "mediaType", "format", "minimum", "sha256", "bytes", "kind", "revision"]);
  const spec: Json = {}; for (const k of ["id", "name", "os", "arch", "mode", "mediaType", "format", "minimum", "guestAccess"]) if (Object.hasOwn(v, k)) spec[k] = v[k];
  specification(spec); bytes(v.bytes);
  if (typeof v.sha256 !== "string" || !shaPattern.test(v.sha256) || !["base", "derived"].includes(String(v.kind)) || v.revision !== "1") throw new ServiceError("Invalid image artifact identity or provenance.", 400);
  if (v.kind === "derived") identifier(v.sourceMachineId);
  else if (v.sourceMachineId != null) throw new ServiceError("Base images cannot claim capture provenance.", 400);
  if (v.baseImageId != null) identifier(v.baseImageId);
  if (![undefined, null, "fresh-broker-credentials", "linux-cloud-init", "preserve-configured-os-state"].includes(v.identityPolicy as string | undefined | null) || ![undefined, null, "stopped-disk", "guest-shutdown", "crash-consistent"].includes(v.consistency as string | undefined | null)) throw new ServiceError("Unsupported image identity policy or consistency.", 400);
  if (v.registry !== undefined) {
    const p = object(v.registry); fields(p, ["id", "version", "url", "publisherSha256"]);
    validateEntrySource(registryEntry(p.id), { url: p.url, version: p.version, sha256: p.publisherSha256, bytes: v.bytes });
    if (p.publisherSha256 && p.publisherSha256 !== v.sha256) throw new ServiceError("Image failed its publisher checksum.", 400);
  }
  return structuredClone(v) as ImageMetadata;
}

export interface CaptureTask { id: string; machineId: string; name: string; machine: Json }
export interface ImageReport { state: "running" | "succeeded" | "failed" | "unknown"; result: Json }
