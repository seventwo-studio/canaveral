import { enabledRuntimes, HOST_RUNTIMES, normalizeTemplate, resources } from "../protocol/templates.ts";
import { numeric, validateHealth } from "../protocol/infrastructure.ts";
import type { HealthCheck, HealthReport, UsageCategory } from "../protocol/infrastructure.ts";

export interface ProcessObservation {
  pid: number; birth: number; name: string; executable?: string;
  userSeconds: number; systemSeconds: number; rssBytes: number;
  category?: UsageCategory; expectedBirth?: number;
  /** Revalidate native ownership after counters, including current PID birth. */
  verify?(): boolean;
}
/** Per-observer counter state. Inputs must already be tree members or ownership-verified assignments. */
export class ProcessUsageCollector {
  private previous = new Map<string, [time: number, cpu: number]>();
  collect(processes: readonly ProcessObservation[] | null, cpuCount: number | null, monotonicSeconds: number, unavailable: ReadonlySet<UsageCategory> = new Set(), ownedScope = false): Record<string, unknown> {
    const groups = new Map<UsageCategory, { id: UsageCategory; cpuPercent: number | null; memoryMiB: number | null; processCount: number | null }>();
    for (const id of ["services", "virtualMachines", "simulators"] as const) groups.set(id, { id, cpuPercent: 0, memoryMiB: 0, processCount: 0 });
    const unknown = new Set(unavailable), current = new Map<string, [number, number]>(), seen = new Set<string>();
    if (processes === null) for (const key of groups.keys()) unknown.add(key);
    for (const p of processes ?? []) {
      let category = p.category;
      if (!category) {
        const name = p.name.toLowerCase(), executable = (p.executable ?? "").toLowerCase().replaceAll("\\", "/");
        category = /^(emulator|simulator|qemu-system-android)/.test(name) || (name.startsWith("qemu-system") && executable.includes("/emulator/")) ? "simulators" : name.includes("canaveralvmrunner") || name.startsWith("qemu-system") ? "virtualMachines" : "services";
      }
      const group = groups.get(category)!;
      const identity = `${p.pid}:${p.birth}`;
      if (seen.has(identity)) continue; seen.add(identity);
      try {
        if (![p.pid, p.birth, p.userSeconds, p.systemSeconds, p.rssBytes].every(numeric) || (p.expectedBirth !== undefined && (p.birth !== p.expectedBirth || !p.verify)) || (p.verify && !p.verify())) throw new TypeError();
        const total = p.userSeconds + p.systemSeconds;
        if (!numeric(total)) throw new TypeError();
        const previous = this.previous.get(identity); current.set(identity, [monotonicSeconds, total]);
        group.processCount!++; group.memoryMiB! += p.rssBytes / 1048576;
        if (cpuCount !== null && Number.isInteger(cpuCount) && cpuCount > 0 && previous && total >= previous[1] && monotonicSeconds > previous[0] && group.cpuPercent !== null) group.cpuPercent += (total - previous[1]) / (monotonicSeconds - previous[0]) / cpuCount * 100;
        else group.cpuPercent = null;
      } catch { unknown.add(category); }
    }
    this.previous = current;
    for (const group of groups.values()) {
      if (unknown.has(group.id)) { group.cpuPercent = null; group.memoryMiB = null; group.processCount = null; }
      if (group.cpuPercent !== null) group.cpuPercent = Number(Math.min(100, group.cpuPercent).toFixed(2));
      if (group.memoryMiB !== null) group.memoryMiB = Number(group.memoryMiB.toFixed(1));
    }
    return { scope: ownedScope || unavailable.size ? "runner-and-owned-processes" : "runner-process-tree", categories: [...groups.values()] };
  }
}
export interface InspectionEvidence {
  system: "Darwin" | "Linux" | "Windows"; arch: string;
  storageWritable: boolean;
  tools: readonly { label: string; available: boolean; version?: string }[];
  /** Evidence from the matching provider checker, never raw SDK stderr. */
  backendValid: boolean | null;
  measurements?: Record<string, unknown>;
  libvirtLeaseArtifact?: boolean | null;
  androidUploadHelper?: boolean | null;
}
/** Reduce independently collected prerequisites; no runtime/provider command is invoked here. */
export function inspectHost(config: Record<string, unknown>, evidence: InspectionEvidence, now: number): HealthReport {
  const checks: HealthCheck[] = [], provider = String(config.provider), images = Array.isArray(config.templates) ? config.templates.map(normalizeTemplate) : [];
  const add = (id: string, label: string, status: HealthCheck["status"], detail: string): void => { checks.push({ id, label, status, detail }); };
  const expected: Record<string, string[]> = { macos: ["Darwin"], linux: ["Linux"], windows: ["Windows"], apple: ["Darwin"], ios: ["Darwin"], android: ["Darwin", "Linux"], libvirt: ["Linux"], hyperv: ["Windows"] };
  add("platform", "Operating system", expected[provider]?.includes(evidence.system) ? "passed" : "failed", `${evidence.system} / ${evidence.arch}; configured ${provider}.`);
  add("storage", "Storage access", evidence.storageWritable ? "passed" : "failed", evidence.storageWritable ? "Runner can write its configured storage directory." : "Set an absolute, writable storage directory owned by this runner account.");
  const required: Record<string, string[]> = { apple: ["runner"], libvirt: ["virsh", "qemu-img"], hyperv: ["powershell"], ios: ["xcrun", "idb", "idb_companion"], android: ["adb", "emulator", "avdmanager", "java"] };
  const requiredTools = Object.hasOwn(HOST_RUNTIMES, provider) ? Object.keys(enabledRuntimes(config)).flatMap(r => required[r] ?? []) : required[provider] ?? [];
  for (const [i, label] of [...new Set(requiredTools)].entries()) {
    const tool = evidence.tools.find(t => t.label === label), version = tool?.version && /^\d+\.\d+(?:\.\d+)?$/.test(tool.version) ? `; version ${tool.version}` : "";
    add(`tool-${i}`, label, tool?.available ? "passed" : "failed", tool?.available ? `Executable available${version}.` : "Install this prerequisite or correct its configured path.");
  }
  const hasRuntime = (runtime: string): boolean => provider === runtime || (Object.hasOwn(HOST_RUNTIMES, provider) && Object.hasOwn(enabledRuntimes(config), runtime));
  if (hasRuntime("libvirt")) {
    const valid = evidence.libvirtLeaseArtifact;
    add("libvirt-lease-artifact", "Linux lease deadline artifact", valid === true ? "passed" : valid === false ? "failed" : "warning", valid === true ? "Owned artifact architecture and required exports passed static inspection. No code was loaded." : valid === false ? "Correct the configured private deadline artifact and required exports." : "Native deadline artifact is not verified.");
    add("libvirt-lease-acceptance", "Native consumer lease verification", "warning", "Artifact checks do not establish expiry, cleanup, restart or fresh-lease isolation. Consumer admission retains its separate acceptance gate.");
  }
  if (hasRuntime("android")) add("android-upload-helper", "Android durable upload helper", evidence.androidUploadHelper === true ? "passed" : evidence.androidUploadHelper === false ? "failed" : "warning", "Configured helper architecture, API level and checksums require validation; guest execution retains its acceptance gate.");
  else {
    const size = resources(config.capacity), m = evidence.measurements ?? {}, known = numeric(m.cpuCount) && numeric(m.memoryTotalMiB), tooLarge = (numeric(m.cpuCount) && size.cpu > m.cpuCount) || (numeric(m.memoryTotalMiB) && size.memoryMiB > m.memoryTotalMiB);
    add("capacity", "Offered host capacity", tooLarge ? "failed" : known ? "passed" : "warning", tooLarge ? "Offered CPU or memory exceeds this host; lower configured capacity." : known ? "Offered capacity fits measured CPU and memory." : "Physical resources are unavailable; verify configured capacity.");
    add("disk-space", "Storage headroom", !numeric(m.diskFreeGiB) || size.diskGiB > m.diskFreeGiB ? "warning" : "passed", "Logical disk reservations remain separate from measured free storage.");
  }
  if (checks.some(c => c.status === "failed")) add("backend", "Runtime and image validation", "skipped", "Fix failed prerequisites, then run checks again.");
  else add("backend", "Runtime and image validation", evidence.backendValid === true ? "passed" : "failed", evidence.backendValid === true ? "Backend connection and configured image bindings passed provider validation." : "Provider validation is unavailable or failed. Verify runtime access, permissions and image bindings locally.");
  add("images", "Image catalogue", images.length ? "passed" : "warning", images.length ? `${images.length} configured images.` : "Connected without images. Add installed image definitions to the runner configuration.");
  const mobile = hasRuntime("android") || hasRuntime("ios"), guest = images.some(t => t.guestAccess === true);
  return validateHealth({ status: checks.some(c => c.status === "failed") ? "failed" : checks.some(c => c.status === "warning") ? "warning" : "passed", checkedAt: now, checks, capabilities: { virtualMachines: ["apple", "libvirt", "hyperv"].some(hasRuntime), simulators: mobile, desktopStream: mobile || guest, files: mobile || guest, shell: hasRuntime("android") || guest, accessibility: mobile || guest, outboundControl: true, remoteDesktopBroker: false, libvirtLeaseArtifact: evidence.libvirtLeaseArtifact === true, androidUploadHelper: evidence.androidUploadHelper === true }, environment: { system: evidence.system, arch: evidence.arch } });
}
