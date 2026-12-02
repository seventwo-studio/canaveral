import { ServiceError } from "../../errors.ts";
import { guestPath } from "../transfers.ts";
import type { PinnedDirectory } from "../transfers.ts";

export type PathNamespace = "absolute" | "container" | "workspace";

export interface PathPolicy {
  namespace: PathNamespace;
  /** Resolves the name and pins its parent under an assignment-owned root. */
  open(path: string, app?: string): Promise<PinnedDirectory & { name: string }>;
}

/** Each call must use a pinned root and reject links that leave it, including a leaf opened for reading. */
export type PinPath = (parts: readonly string[], app?: string) => Promise<PinnedDirectory & { name: string }>;

export function validateCapabilityPath(namespace: PathNamespace, value: unknown, app?: string, directory = false): string {
  const path = guestPath(value, namespace === "absolute" ? "absolute" : "container", directory);
  if (namespace === "container") {
    if (typeof app !== "string" || app.length > 200 || !/^[A-Za-z0-9_][A-Za-z0-9_.]*$/.test(app) || /[^A-Za-z0-9_.]/.test(app)) {
      throw new ServiceError("An app container requires an app identifier.", 400);
    }
  } else if (app !== undefined) {
    throw new ServiceError("This path namespace does not accept an app identifier.", 400);
  }
  if (namespace === "workspace") {
    const parts = path.split("/");
    if (Buffer.byteLength(path) > 4096 || parts.some(part => part === "" || part === ".") || parts[0] === ".canaveral" || Buffer.from(path).toString() !== path) {
      throw new ServiceError("Use a normalized workspace path.", 400);
    }
  }
  return path;
}

/** No filesystem fallback: pinning is supplied by the adapter. */
export function pinnedPathPolicy(namespace: PathNamespace, pin: PinPath): PathPolicy {
  return {
    namespace,
    open: async (value, app) => {
      const path = validateCapabilityPath(namespace, value, app, true);
      const parts = path.split("/").filter(part => part !== "" && part !== ".");
      return pin(parts, app);
    },
  };
}
