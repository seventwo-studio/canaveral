import { RELEASE_0_10_0_EPOCH } from "../protocol/release.ts";
import { formatTarget } from "../protocol/capabilities/target.ts";

const operationRoutes: Readonly<Record<string, string>> = {
  "list-files": "files/list", push: "files/write", pull: "files/read", shell: "commands/run", screenshot: "display/screenshot",
  tap: "input/tap", swipe: "input/swipe", text: "input/text", key: "input/key", rotate: "input/rotate", location: "input/location",
  accessibility: "accessibility/tree", hierarchy: "accessibility/raw", "accessibility-action": "accessibility/act",
  apps: "apps/list", install: "apps/install", "install-uploaded": "apps/install", "inspect-install": "apps/inspect-install",
  launch: "apps/launch", terminate: "apps/terminate", uninstall: "apps/uninstall", "open-url": "apps/open-url",
  permission: "apps/permission", logs: "apps/logs",
};
const sessionRoutes: Readonly<Record<string, string>> = {
  pty: "terminal/sessions", display: "display/sessions", upload: "files/transfers", download: "files/transfers",
  accessibility: "accessibility/tree",
};
const resourceRoutes: Readonly<Record<string, string>> = {
  "terminal-sessions": "terminal/sessions", "display-sessions": "display/sessions", "live-views": "display/live",
  "video-sessions": "display/recordings", transfers: "files/transfers", tunnels: "network/tunnels", "app-artifacts": "apps/artifacts",
  "power-off": "lifecycle/power-off", delete: "lifecycle/delete",
};

function mapped(routes: Readonly<Record<string, string>>, value: unknown): string | undefined {
  return typeof value === "string" && Object.hasOwn(routes, value) ? routes[value] : undefined;
}

/** Release preparation records the published 0.10.0 timestamp. Never substitute startup or build time. */
export function aliasHeaders(
  path: string, method: string, body: Record<string, unknown>, result?: unknown, epoch: number | null = RELEASE_0_10_0_EPOCH,
): { Deprecation: string; Link: string } | undefined {
  if (epoch === null || !Number.isSafeInteger(epoch) || epoch <= 0) return undefined;
  const [, version, collection, id, resource = "", ...suffix] = path.split("/");
  if (version !== "v1" || !id) return undefined;
  const view = result && typeof result === "object" ? result as Record<string, unknown> : {};
  const member = body.member ?? view.member ?? "primary";
  let route: string | undefined;
  let target: string;
  try {
    if (collection === "leases" && typeof member === "string") {
      target = formatTarget({ kind: "lease", leaseId: id.toLowerCase(), member });
    } else if (collection === "machines") {
      target = formatTarget({ kind: "machine", machineId: id.toLowerCase() });
    } else if ((collection === "operations" && !resource && method === "GET" || collection === "app-artifacts") &&
        typeof view.machineId === "string" && view.leaseId === undefined) {
      target = formatTarget({ kind: "machine", machineId: view.machineId });
      route = collection === "operations" ? `operations/${id}` : ["apps/artifacts", id, resource].filter(Boolean).join("/");
    } else {
      return undefined;
    }
  } catch {
    // Older paths accept identifiers that cannot be represented by the target grammar.
    return undefined;
  }
  if (!route && resource === "operations") {
    route = method === "POST" && !suffix.length ? mapped(operationRoutes, body.action)
      : method === "GET" && suffix.length === 1 ? `operations/${suffix[0]}` : undefined;
  } else if (!route && resource === "sessions" && collection === "leases") {
    const session = mapped(sessionRoutes, body.capability ?? view.capability);
    if (session && (!suffix.length || session !== "accessibility/tree")) route = [session, ...suffix].join("/");
  } else if (!route && resource === "desired" && collection === "machines" && method === "POST") {
    if (body.state === "running" || body.state === "stopped") route = body.state === "running" ? "lifecycle/start" : "lifecycle/stop";
  } else if (!route && resource === "cold-storage" && collection === "machines") {
    const [action, request] = suffix;
    if (method === "GET" && action === "requests" && request) route = `operations/${request}`;
    else if (method === "POST" && action && ["park", "restore", "delete", "park-abort", "restore-abort", "abandon"].includes(action)) {
      route = `lifecycle/${action === "delete" ? "delete-parked" : action}`;
    }
  } else if (!route) {
    const group = mapped(resourceRoutes, resource);
    if (group) route = [group, ...suffix].join("/");
  }
  if (!route || !/^[a-zA-Z0-9/-]+$/.test(route)) return undefined;
  return { Deprecation: `@${epoch}`, Link: `</v1/targets/${target}/${route}>; rel="successor-version"` };
}
