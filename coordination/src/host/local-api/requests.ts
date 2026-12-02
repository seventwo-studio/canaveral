import { createHash } from "node:crypto";
import { ServiceError } from "../../errors.ts";
import type { AdapterContext, CapabilityAdapters, FilesAdapter } from "../../protocol/capabilities/adapters.ts";
import type { CapabilityDescriptor } from "../../protocol/capabilities/descriptor.ts";
import { capabilityUnsupported } from "../../protocol/capabilities/errors.ts";
import type { CapabilityName } from "../../protocol/capabilities/names.ts";
import { validateCapabilityPath } from "../../protocol/capabilities/pinned-path.ts";
import { operationRequest } from "../../protocol/device-operations.ts";
import { exact } from "../../protocol/session-protocol.ts";
import { decodeData, uuid } from "../../protocol/transfers.ts";

const actions: Record<string, string> = {
  "display/screenshot": "screenshot",
  "input/tap": "tap", "input/swipe": "swipe", "input/text": "text", "input/key": "key",
  "input/rotate": "rotate", "input/location": "location",
  "accessibility/tree": "accessibility", "accessibility/raw": "hierarchy", "accessibility/act": "accessibility-action",
  "apps/list": "apps", "apps/install": "install", "apps/inspect-install": "inspect-install", "apps/launch": "launch",
  "apps/terminate": "terminate", "apps/uninstall": "uninstall", "apps/open-url": "open-url",
  "apps/permission": "permission", "apps/logs": "logs",
};

export function boundedInteger(value: unknown, min: number, max: number): number {
  if (typeof value !== "number" || !Number.isSafeInteger(value) || value < min || value > max) {
    throw new ServiceError("Value is outside the operation's permitted range.", 400);
  }
  return value;
}

export function adapterMethod<T, K extends keyof T>(adapter: T, operation: K): NonNullable<T[K]> {
  const method = adapter[operation];
  if (typeof method !== "function") throw capabilityUnsupported();
  return method.bind(adapter) as NonNullable<T[K]>;
}

export function fileRequest(descriptor: CapabilityDescriptor<"files">, body: Record<string, unknown>, operation: string) {
  const app = body.app === undefined ? undefined : body.app as string;
  return { path: validateCapabilityPath(descriptor.paths, body.path, app, operation === "list"), app };
}

function fileCall(adapter: FilesAdapter, descriptor: CapabilityDescriptor<"files">, operation: string, args: Record<string, unknown>) {
  exact(args, operation === "write" ? ["path", "data"] : ["path"], ["app"]);
  const { path, app } = fileRequest(descriptor, args, operation);
  switch (operation) {
    case "list": {
      const list = adapterMethod(adapter, "list");
      return async (ctx: AdapterContext) => ({ path, ...await list(ctx, path, app) });
    }
    case "read": {
      const read = adapterMethod(adapter, "read");
      const limit = descriptor.limits.readBytes ?? 524288;
      return async (ctx: AdapterContext) => {
        const { data, mediaType } = await read(ctx, path, app);
        if (data.byteLength > limit) throw new ServiceError("File exceeds the capability read limit.", 413);
        return { data: Buffer.from(data).toString("base64"), mediaType, bytes: data.byteLength,
          sha256: createHash("sha256").update(data).digest("hex") };
      };
    }
    case "write": {
      const write = adapterMethod(adapter, "write"), data = decodeData(args.data, descriptor.limits.writeBytes ?? 524288);
      return (ctx: AdapterContext) => write(ctx, path, data, app);
    }
    case "stat": {
      const stat = adapterMethod(adapter, "stat");
      return (ctx: AdapterContext) => stat(ctx, path, app);
    }
    case "delete": {
      const remove = adapterMethod(adapter, "delete");
      return (ctx: AdapterContext) => remove(ctx, path, app);
    }
    default: throw capabilityUnsupported();
  }
}

export function queuedCall(adapters: Partial<CapabilityAdapters>, capability: CapabilityName, operation: string,
  descriptor: CapabilityDescriptor<CapabilityName>, body: Record<string, unknown>, publicId: string) {
  const { id, ...args } = body;
  const requestId = uuid(id);
  if (capability === "files" && adapters.files) {
    return { id: requestId, call: fileCall(adapters.files, descriptor as CapabilityDescriptor<"files">, operation, args) };
  }
  if (capability === "commands" && adapters.commands && operation === "run") {
    exact(args, ["argv"], ["timeoutMs"]);
    const {
      arguments: { argv },
    } = operationRequest({ id, action: "shell", arguments: { argv: args.argv } });
    const limits = (descriptor as CapabilityDescriptor<"commands">).limits;
    if (Buffer.byteLength(JSON.stringify(argv)) > (limits.argvBytes ?? 65536)) throw new ServiceError("Argument vector exceeds the operation's size limit.", 400);
    const timeoutMs = args.timeoutMs === undefined ? undefined : boundedInteger(args.timeoutMs, 1, limits.timeoutMs ?? 0);
    const run = adapterMethod(adapters.commands, "run");
    return { id: requestId, call: (ctx: AdapterContext) => run(ctx, { argv: argv as string[], ...(timeoutMs === undefined ? {} : { timeoutMs }) }) };
  }
  if (capability === "commands" && adapters.commands && operation === "cancel") {
    const cancel = adapterMethod(adapters.commands, "cancel"), target = uuid(exact(args, ["operation"]).operation);
    return { id: requestId, call: (ctx: AdapterContext) => cancel(ctx, { operation: target }) };
  }
  if (capability === "lifecycle" && adapters.lifecycle) {
    const lifecycle = adapters.lifecycle;
    switch (operation) {
      case "park": case "restore": case "delete-parked": case "snapshot": {
        exact(args, []);
        const method = adapterMethod(lifecycle, operation);
        return { id: requestId, call: (ctx: AdapterContext) => method(ctx) };
      }
      case "park-abort": case "restore-abort": {
        const operationId = uuid(exact(args, ["operationId"]).operationId);
        const method = adapterMethod(lifecycle, operation);
        return { id: requestId, call: (ctx: AdapterContext) => method(ctx, { operationId }) };
      }
      case "abandon": {
        const { confirmMachineId, loss } = exact(args, ["confirmMachineId", "loss"]);
        const confirmed = uuid(confirmMachineId);
        if (loss !== "host" && loss !== "store") throw new ServiceError("Invalid loss confirmation.", 400);
        const abandon = adapterMethod(lifecycle, "abandon");
        return { id: requestId, call: (ctx: AdapterContext) => {
          if (publicId !== confirmed) throw new ServiceError("Machine confirmation differs.", 400);
          return abandon(ctx, { confirmMachineId: uuid(ctx.machine.id), loss });
        } };
      }
      default: throw capabilityUnsupported();
    }
  }
  const action = actions[`${capability}/${operation}`];
  if (!action) throw capabilityUnsupported();
  const validated = operationRequest({ id, action, arguments: args }).arguments;
  // operationRequest validates the exact argument set before selecting an adapter method.
  const adapter = adapters[capability] as Record<string, unknown> | undefined;
  if (!adapter) throw capabilityUnsupported();
  const call = adapterMethod(adapter, operation) as (ctx: AdapterContext, request?: Record<string, unknown>) => Promise<unknown>;
  return { id: requestId, call: (ctx: AdapterContext) => Object.keys(validated).length ? call(ctx, validated) : call(ctx) };
}

/** Relay just the active request's cancellation into a retained adapter handle. */
export function relayAbort(signal: AbortSignal, controller: AbortController): () => void {
  const abort = () => controller.abort(signal.reason);
  if (signal.aborted) abort();
  else signal.addEventListener("abort", abort, { once: true });
  return () => signal.removeEventListener("abort", abort);
}
