import { ServiceError, object } from "../../errors.ts";
import { validateCapabilityDescriptor } from "./descriptor.ts";
import type { TargetDescriptor } from "./descriptor.ts";
import { CAPABILITY_NAMES, type CapabilityName } from "./names.ts";
import { exact } from "../session-protocol.ts";
import { jsonBytes } from "../transfers.ts";

type Descriptors = TargetDescriptor["capabilities"];
export interface CapabilityOffer {
  id: string;
  revision: string;
  arch: string;
  machine: Descriptors;
  lease?: Descriptors;
}

export function sameTemplate(a: Partial<Record<"id" | "revision" | "arch", unknown>>, b: Record<string, unknown>): boolean {
  return a.id === b.id && a.revision === b.revision && a.arch === b.arch;
}

/** Host claims are scoped to installed template identities, never target or principal IDs. */
export function validateCapabilityOffers(value: unknown, templates: Record<string, unknown>[], leases: Record<string, unknown>[] = []): CapabilityOffer[] {
  if (!Array.isArray(value) || value.length > templates.length) throw new ServiceError("Invalid host capability offer.", 400);
  jsonBytes(value, 512 * 1024);
  const seen = new Set<string>();
  const descriptors = (value: unknown) => {
    const entries = object(value);
    for (const [name, descriptor] of Object.entries(entries)) {
      if (!CAPABILITY_NAMES.includes(name as CapabilityName)) throw new ServiceError("Invalid host capability offer.", 400);
      validateCapabilityDescriptor(name as CapabilityName, descriptor);
    }
    return entries as Descriptors;
  };
  return value.map(value => {
    const offer = exact(value, ["id", "revision", "arch", "machine"], ["lease"]);
    const identity = JSON.stringify([offer.id, offer.revision, offer.arch]);
    if (seen.has(identity) || !templates.some(template => sameTemplate(template, offer)) ||
        (offer.lease !== undefined && !leases.some(template => sameTemplate(template, offer)))) {
      throw new ServiceError("Invalid host capability template.", 400);
    }
    seen.add(identity);
    const machine = descriptors(offer.machine), lease = offer.lease === undefined ? undefined : descriptors(offer.lease);
    if (lease?.lifecycle) throw new ServiceError("Invalid lease capability offer.", 400);
    return { id: String(offer.id), revision: String(offer.revision), arch: String(offer.arch), machine, ...(lease ? { lease } : {}) };
  });
}

export function offeredCapabilities(offers: CapabilityOffer[] | undefined, image: Record<string, unknown>, lease: boolean): Descriptors | undefined {
  if (!offers) return undefined;
  const entry = offers.find(offer => sameTemplate(offer, image));
  return (lease ? entry?.lease : entry?.machine) ?? {};
}

export const CAPABILITY_ACTIONS = {
  "list-files": ["files", "list"], pull: ["files", "read"], push: ["files", "write"], shell: ["commands", "run"],
  screenshot: ["display", "screenshot"], tap: ["input", "tap"], swipe: ["input", "swipe"], text: ["input", "text"],
  key: ["input", "key"], rotate: ["input", "rotate"], location: ["input", "location"],
  accessibility: ["accessibility", "tree"], hierarchy: ["accessibility", "raw"], "accessibility-action": ["accessibility", "act"],
  apps: ["apps", "list"], launch: ["apps", "launch"], terminate: ["apps", "terminate"], uninstall: ["apps", "uninstall"],
  "open-url": ["apps", "open-url"], permission: ["apps", "permission"], logs: ["apps", "logs"],
  install: ["apps", "install"], "install-uploaded": ["apps", "install"], "inspect-install": ["apps", "inspect-install"],
} as const;

export function capabilityAction(action: string) {
  return Object.hasOwn(CAPABILITY_ACTIONS, action) ? CAPABILITY_ACTIONS[action as keyof typeof CAPABILITY_ACTIONS] : undefined;
}
