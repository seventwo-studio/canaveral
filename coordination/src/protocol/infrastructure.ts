import { object, ServiceError } from "../errors.ts";
import { legacyJson, text } from "./templates.ts";

export const numeric = (v: unknown): v is number => typeof v === "number" && Number.isFinite(v) && v >= 0 && v <= 2 ** 53;
const fields = (v: Record<string, unknown>, allowed: string[]): boolean => Object.keys(v).every(k => allowed.includes(k));
function fail(message: string): never { throw new ServiceError(message, 400); }

export interface HealthCheck { id: string; label: string; detail: string; status: "passed" | "warning" | "failed" | "skipped" }
export interface HealthReport { status: "checking" | "passed" | "warning" | "failed"; checkedAt: number; checks?: HealthCheck[]; capabilities?: Record<string, boolean>; environment?: Record<string, string> }
export function validateHealth(value: unknown): HealthReport {
  const v = object(value);
  if (!fields(v, ["status", "checkedAt", "checks", "capabilities", "environment"]) || !["checking", "passed", "warning", "failed"].includes(String(v.status)) || !numeric(v.checkedAt)) fail("Invalid host health report.");
  const capabilities = object(v.capabilities ?? {}), environment = object(v.environment ?? {});
  if (Object.keys(capabilities).length > 30 || Object.entries(capabilities).some(([k, flag]) => k.length > 100 || typeof flag !== "boolean")) fail("Invalid host capabilities.");
  if (Object.keys(environment).length > 20 || Object.entries(environment).some(([k, val]) => k.length > 100 || typeof val !== "string" || val.length > 200)) fail("Invalid environment metadata.");
  const checks = v.checks ?? [];
  if (!Array.isArray(checks) || checks.length > 50) fail("Invalid environment checks.");
  for (const item of checks as unknown[]) {
    const c = object(item);
    if (!["passed", "warning", "failed", "skipped"].includes(String(c.status))) fail("Invalid environment check.");
    for (const key of ["id", "label", "detail"]) text(c[key], key, 1000);
    if (c.status === "failed" && v.status !== "failed") fail("Failed checks cannot report a ready host.");
  }
  if (legacyJson(v).length > 32768) fail("Host health report is too large.");
  return structuredClone(v) as unknown as HealthReport;
}
export function validateSample(value: unknown): Record<string, unknown> {
  const v = object(value);
  if (v.scope !== "host" || typeof v.domain !== "string" || v.domain.length > 100 || !fields(v, ["scope", "domain", "sampledAt", "cpuPercent", "cpuCount", "memoryTotalMiB", "memoryAvailableMiB", "diskTotalGiB", "diskFreeGiB", "canaveral"])) fail("Invalid resource sample.");
  for (const [key, n] of Object.entries(v)) {
    if (key === "canaveral") {
      const c = object(n);
      if (Object.keys(c).length !== 2 || !fields(c, ["scope", "categories"]) || !["runner-process-tree", "runner-and-owned-processes"].includes(String(c.scope)) || !Array.isArray(c.categories) || c.categories.length !== 3) fail("Invalid Canaveral usage.");
      const seen = new Set<string>();
      for (const item of c.categories as unknown[]) {
        const g = object(item);
        if (Object.keys(g).length !== 4 || !fields(g, ["id", "cpuPercent", "memoryMiB", "processCount"]) || !["services", "virtualMachines", "simulators"].includes(String(g.id)) || seen.has(String(g.id))) fail("Invalid usage category.");
        seen.add(String(g.id));
        for (const metric of ["cpuPercent", "memoryMiB", "processCount"]) if (g[metric] !== null && (!numeric(g[metric]) || (metric === "cpuPercent" && Number(g[metric]) > 100))) fail("Invalid category metric.");
      }
      continue;
    }
    if (["scope", "domain"].includes(key) || n === null) continue;
    if (!numeric(n) || (key === "cpuPercent" && n > 100)) fail("Invalid resource metric.");
  }
  return structuredClone(v);
}

export type UsageCategory = "services" | "virtualMachines" | "simulators";
