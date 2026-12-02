import { ServiceError, object } from "../../../../errors.ts";
import { APP_ARTIFACT_BYTES } from "../../../../app-artifact-contract.ts";
import type { AdapterContext, AppEntry, AppsAdapter } from "../../../../protocol/capabilities/adapters.ts";
import type { CapabilityOperation } from "../../../../protocol/capabilities/descriptor.ts";
import { capabilityUnsupported } from "../../../../protocol/capabilities/errors.ts";
import { uuid } from "../../../../protocol/transfers.ts";
import { leasedApps } from "../../../../providers/ios-apps.ts";
import { requireAuthority } from "../authority.ts";
import { mobileTarget } from "../operations.ts";
import type { Control } from "../operations.ts";

type Install = NonNullable<AppsAdapter["install"]>;
/** Artifact ownership, upload offsets, digest verification and uncertain-install
 * recovery belong to the existing artifact ledger and its worker. */
export type AppArtifacts = Pick<AppsAdapter, "upload" | "inspect-install"> & { installUploaded?: Install };

function inventory(os: "android" | "ios", result: Record<string, unknown>): AppEntry[] {
  if (os === "ios") {
    const apps = Array.isArray(result.apps) ? result.apps : typeof result.output === "string" ? leasedApps(result.output) : null;
    if (!apps) throw new ServiceError("Simulator inventory was not confirmed.", 409);
    return apps.map(row => {
      const { bundleId, name } = object(row);
      if (typeof bundleId !== "string" || !/^[A-Za-z0-9_][A-Za-z0-9_.-]{0,199}$/.test(bundleId)) throw new ServiceError("Malformed app identifier.", 409);
      return { app: bundleId, ...(typeof name === "string" && name.length <= 200 && !name.includes("/") ? { name } : {}) };
    });
  }
  if (typeof result.output !== "string") throw new ServiceError("Android inventory was not confirmed.", 409);
  return result.output.split(/\r?\n/).filter(Boolean).map(line => {
    const match = /^package:([A-Za-z0-9_][A-Za-z0-9_.]{0,199})$/.exec(line);
    if (!match) throw new ServiceError("Malformed Android app inventory.", 409);
    return { app: match[1]! };
  });
}

export function mobileApps(os: "android" | "ios", control: Control, artifacts?: AppArtifacts): AppsAdapter {
  const descriptor: AppsAdapter["descriptor"] = ctx => {
    const operations: CapabilityOperation<"apps">[] = [];
    if (mobileTarget(os, ctx)) {
      operations.push("list", "launch", "terminate", "uninstall", "open-url", "logs");
      if (!ctx.machine.lease || artifacts?.installUploaded) operations.push("install");
      if (!ctx.machine.lease || os === "android") operations.push("permission");
      if (artifacts?.upload) operations.push("upload");
      if (!ctx.machine.lease && artifacts?.["inspect-install"]) operations.push("inspect-install");
    }
    return { version: 1, ready: ctx.machine.ready === true, operations, limits: {} };
  };
  const requireOperation = (ctx: AdapterContext, op: CapabilityOperation<"apps">) => {
    if (!descriptor(ctx).operations.includes(op)) throw capabilityUnsupported();
    requireAuthority(ctx);
  };
  const invoke = async (ctx: AdapterContext, op: CapabilityOperation<"apps">, args: object, action: string = op) => {
    requireOperation(ctx, op);
    return control(ctx, action, { ...args });
  };
  const mutation = (op: "launch" | "terminate" | "uninstall" | "open-url") => async (ctx: AdapterContext, args: object) => {
    await invoke(ctx, op, args);
  };
  return {
    descriptor,
    async list(ctx) { return { apps: inventory(os, await invoke(ctx, "list", {}, "apps")) }; },
    async logs(ctx) {
      const { output } = await invoke(ctx, "logs", {});
      if (typeof output !== "string") throw new ServiceError("Device log output was not confirmed.", 409);
      return { output };
    },
    launch: mutation("launch"),
    terminate: mutation("terminate"),
    uninstall: mutation("uninstall"),
    "open-url": mutation("open-url"),
    async permission(ctx, request) {
      requireOperation(ctx, "permission");
      if (os === "android" && request.state === "reset") throw new ServiceError("Android permissions support grant and revoke.", 400);
      await invoke(ctx, "permission", request);
    },
    async install(ctx, request) {
      requireOperation(ctx, "install");
      let artifactId: string | undefined;
      try { artifactId = uuid(request.artifact); } catch { /* A machine may name a configured artifact. */ }
      if (artifactId) {
        if (!artifacts?.installUploaded) throw capabilityUnsupported("Uploaded artifact installation is unavailable.");
        await artifacts.installUploaded(ctx, { artifact: artifactId });
      } else {
        if (ctx.machine.lease) throw new ServiceError("Lease installs require an uploaded artifact.", 400);
        if (typeof request.artifact !== "string" || !/^[A-Za-z0-9_][A-Za-z0-9_.-]{0,199}$/.test(request.artifact)) {
          throw new ServiceError("Invalid configured artifact name.", 400);
        }
        await invoke(ctx, "install", request);
      }
    },
    async upload(ctx, request) {
      requireOperation(ctx, "upload");
      const { id, format, bytes, sha256 } = request;
      if (format !== (os === "ios" ? "ios-app-tar" : "apk") || !Number.isSafeInteger(bytes) || bytes < 1 ||
          bytes > APP_ARTIFACT_BYTES || typeof sha256 !== "string" || !/^[a-f0-9]{64}$/.test(sha256)) {
        throw new ServiceError("Invalid app artifact intent for this target.", 400);
      }
      const upload = await artifacts!.upload!(ctx, { id: uuid(id), format, bytes, sha256 });
      return {
        async read() { requireAuthority(ctx); return upload.read(); },
        async write(offset, data) { requireAuthority(ctx); return upload.write(offset, data); },
        async complete() { requireAuthority(ctx); return upload.complete(); },
        async delete() { requireAuthority(ctx); return upload.delete(); },
      };
    },
    async "inspect-install"(ctx, request) {
      requireOperation(ctx, "inspect-install");
      return artifacts!["inspect-install"]!(ctx, { operation: uuid(request.operation), artifact: uuid(request.artifact) });
    },
  };
}
