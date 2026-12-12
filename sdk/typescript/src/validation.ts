import { responses, rules, watch, watchResources } from "./response-rules.js";
import type { components } from "./schema.js";

export interface Rule {
  t?: string;
  c?: unknown;
  e?: readonly unknown[];
  r?: readonly string[];
  /** Required property indexes are encoded as -index - 1. */
  o?: Record<string, number>;
  p?: string;
  f?: string;
  l?: number;
  h?: number;
  n?: number;
  m?: number;
  d?: number;
  a?: number;
  j?: number;
  q?: number;
  x?: number;
  v?: number;
  u?: boolean;
  b?: string;
  i?: number;
  all?: readonly number[];
  any?: readonly number[];
  one?: readonly number[];
}

const invalid = Symbol("invalid response");
const object = (value: unknown): value is Record<string, unknown> =>
  value !== null && typeof value === "object" && !Array.isArray(value);
const uuid = /^[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}$/i;
const base64 = /^(?:[A-Za-z0-9+/]{4})*(?:[A-Za-z0-9+/]{2}==|[A-Za-z0-9+/]{3}=)?$/;
const patterns = new Map<string, RegExp>();

function project(index: number, value: unknown): unknown {
  const rule = rules[index]!;
  if (("c" in rule && rule.c !== value) || (rule.e && !rule.e.includes(value))) return invalid;
  switch (rule.t) {
    case "null": if (value !== null) return invalid; break;
    case "boolean": if (typeof value !== "boolean") return invalid; break;
    case "object": if (!object(value)) return invalid; break;
    case "array": if (!Array.isArray(value)) return invalid; break;
    case "integer":
      if (typeof value !== "number" || !Number.isSafeInteger(value)
          || value < (rule.n ?? -Infinity) || value > (rule.m ?? Infinity)
          || (rule.d !== undefined && value % rule.d !== 0)) return invalid;
      break;
    case "string": {
      if (typeof value !== "string") return invalid;
      if (rule.l !== undefined || rule.h !== undefined) {
        const length = Array.from(value).length;
        if (length < (rule.l ?? 0) || length > (rule.h ?? Infinity)) return invalid;
      }
      if (rule.p) {
        let pattern = patterns.get(rule.p);
        if (!pattern) { pattern = new RegExp(rule.p, "u"); patterns.set(rule.p, pattern); }
        if (!pattern.test(value)) return invalid;
      }
      if (rule.f === "uuid" && !uuid.test(value)) return invalid;
      if (rule.f === "uri") {
        try { new URL(value); } catch { return invalid; }
      }
      if (rule.b === "base64" && !base64.test(value)) return invalid;
      break;
    }
  }
  // Sibling constraints still apply alongside allOf/anyOf/oneOf. Budget
  // problems, for example, constrain status before branching on field/code.
  let properties: Record<string, unknown> | undefined;
  if (object(value)) {
    if (rule.q !== undefined && Object.keys(value).length < rule.q) return invalid;
    if (rule.x !== undefined && Object.keys(value).length > rule.x) return invalid;
    if (rule.r?.some(key => !Object.hasOwn(value, key))) return invalid;
    if (rule.o) {
      properties = {};
      for (const [key, child] of Object.entries(rule.o)) {
        if (!Object.hasOwn(value, key)) {
          if (child < 0) return invalid;
          continue;
        }
        const item = project(child < 0 ? -child - 1 : child, value[key]);
        if (item === invalid) return invalid;
        properties[key] = item;
      }
    }
    if (rule.v !== undefined) {
      properties ??= {};
      for (const [field, raw] of Object.entries(value)) {
        if (rule.o && Object.hasOwn(rule.o, field)) continue;
        const item = project(rule.v, raw);
        if (item === invalid) return invalid;
        Object.defineProperty(properties, field, { value: item, enumerable: true });
      }
    }
  }
  if (rule.all) {
    const result: Record<string, unknown> = { ...properties };
    for (const part of rule.all) {
      const projected = project(part, value);
      if (projected === invalid) return invalid;
      if (object(projected)) Object.assign(result, projected);
    }
    return object(value) ? result : value;
  }
  // Response unions are disjoint after the watch-specific resource dispatch.
  if (rule.any || rule.one) {
    const candidates = (rule.any ?? rule.one!).map(part => project(part, value)).filter(item => item !== invalid);
    if (!candidates.length || (rule.one && candidates.length !== 1)) return invalid;
    const selected = candidates[0];
    return properties && object(selected) ? { ...properties, ...selected } : selected;
  }
  if (Array.isArray(value)) {
    if (value.length < (rule.j ?? 0) || value.length > (rule.a ?? Infinity)
        || (rule.u && new Set(value.map(item => JSON.stringify(item))).size !== value.length)) return invalid;
    if (rule.i === undefined) return value;
    const items = value.map(item => project(rule.i!, item));
    return items.includes(invalid) ? invalid : items;
  }
  if (object(value)) {
    return properties ?? value;
  }
  return value;
}

export function inspectResponse(operation: string, status: number, value: unknown) {
  const index = responses[operation]?.[status];
  if (index === null) return { valid: value === undefined, value: undefined };
  const projected = index === undefined ? invalid : project(index, value);
  return { valid: projected !== invalid, value: projected };
}

// Compare shapes only. The client never returns the discarded keys or values.
export function discardedFields(original: unknown, projected: unknown): boolean {
  if (Array.isArray(original) && Array.isArray(projected)) {
    return original.some((item, index) => discardedFields(item, projected[index]));
  }
  if (object(original) && object(projected)) {
    const keys = Object.keys(projected);
    return Object.keys(original).length !== keys.length || keys.some(key => discardedFields(original[key], projected[key]));
  }
  return false;
}

export function validateWatch(value: unknown): components["schemas"]["WatchMessage"] | undefined {
  if (object(value) && value.type === "upsert") {
    const kind = object(value.subject) && value.subject.kind;
    if (typeof kind !== "string" || !Object.hasOwn(watchResources, kind)) return;
    const resource = project(watchResources[kind]!, value.resource);
    if (resource === invalid) return;
    // The subject selects the resource schema. An additive field must not
    // cause a record to match another member of the structural union.
    value = { ...value, resource };
  }
  const projected = project(watch, value);
  return projected === invalid ? undefined : projected as components["schemas"]["WatchMessage"];
}
