import { ConsumerConfigurationError, ConsumerProtocolError, Transport } from "../consumer-client.ts";
import type { ClientOptions } from "../consumer-client.ts";
import { formatTarget } from "../../protocol/capabilities/target.ts";
import type { TargetRef } from "../../protocol/capabilities/target.ts";
import type { OperationReceipt } from "../../protocol/capabilities/receipts.ts";
import { operationRequest, TERMINAL } from "../../protocol/device-operations.ts";
import type { OperationReceipt as MachineReceipt } from "../../protocol/device-operations.ts";
import { operationArgv } from "../../linux-operations.ts";
import { identifier, record } from "../../protocol/sdk-session.ts";

export interface TargetClientOptions extends ClientOptions { credential: string }
export type TargetReceipt =
  | OperationReceipt
  | MachineReceipt
  | (Pick<OperationReceipt, "id" | "state" | "updatedAt" | "result"> & { leaseId: string; member: string });

export function targetAddress(target: TargetRef): string {
  try { return formatTarget(target); }
  catch { throw new ConsumerConfigurationError("Invalid capability target.", "invalid_request"); }
}

export function targetRecord(value: unknown): Record<string, unknown> {
  if (!record(value)) throw new TypeError("Expected a capability response object.");
  return value;
}

/** Stage 4 routes preserve the backing ledger's wire format. Check its target binding. */
export function targetMatches(value: Record<string, unknown>, target: TargetRef): boolean {
  if ("target" in value) return value.target === targetAddress(target);
  return target.kind === "machine" ? value.machineId === target.machineId
    : value.leaseId === target.leaseId && value.member === target.member;
}

function receipt(value: unknown, target: TargetRef, id: string): TargetReceipt {
  const view = targetRecord(value);
  const updated = view.updatedAt;
  const timestampValid = target.kind === "machine" && !("target" in view)
    ? typeof updated === "number" && Number.isFinite(updated) && typeof view.hostId === "string"
    : typeof updated === "string" && updated.endsWith("Z") && Number.isFinite(Date.parse(updated));
  if (view.id !== id || !targetMatches(view, target) ||
      (view.state !== "queued" && !TERMINAL.some(state => state === view.state)) ||
      !timestampValid) {
    throw new TypeError("Invalid operation receipt.");
  }
  return value as TargetReceipt;
}

export class TargetTransport {
  readonly #transport: Transport;
  constructor(options: TargetClientOptions) { this.#transport = new Transport(options, options.credential); }

  static from(options: TargetClientOptions | TargetTransport): TargetTransport {
    return options instanceof TargetTransport ? options : new TargetTransport(options);
  }

  async call<T>(target: TargetRef, route: string, method: "GET" | "POST", body: unknown,
    decode: (value: unknown) => T, id?: string, accepted = method === "GET" ? [200] : [200, 201]) {
    const mutating = method === "POST";
    const path = `/v1/targets/${targetAddress(target)}/${route}`;
    const { json, status } = await this.#transport.call(method, path, body, accepted, mutating, mutating ? id : undefined);
    try { return { value: decode(json), created: status === 201 }; }
    catch {
      throw new ConsumerProtocolError("Invalid capability response.", "response_invalid", status,
        { ...(id === undefined ? {} : { requestId: id }), ...(mutating ? { outcome: "unknown" as const } : {}) });
    }
  }

  async queued(target: TargetRef, route: string, action: string, request: { id: string }) {
    const { id: inputId, ...args } = request;
    const id = identifier(inputId);
    try {
      // Workspace shell has a wider argument budget and accepts an optional deadline.
      if (action === "shell" && target.kind === "lease") {
        const { argv, timeoutMs } = args as { argv?: unknown; timeoutMs?: unknown };
        operationArgv(argv);
        if (Object.keys(args).some(key => key !== "argv" && key !== "timeoutMs") ||
            (timeoutMs !== undefined && (!Number.isSafeInteger(timeoutMs) || Number(timeoutMs) < 1 || Number(timeoutMs) > 1800000))) {
          throw new TypeError("Invalid shell arguments.");
        }
      } else {
        operationRequest({ id, action, arguments: args });
      }
    } catch { throw new ConsumerConfigurationError("Invalid capability operation arguments.", "invalid_request"); }
    const { value, created } = await this.call(target, route, "POST", { id, ...args }, value => receipt(value, target, id), id);
    return { operation: value, created };
  }

  async operation(target: TargetRef, operationId: string): Promise<TargetReceipt> {
    const id = identifier(operationId);
    return (await this.call(target, `operations/${id}`, "GET", undefined, value => receipt(value, target, id), id)).value;
  }

  async attach(target: TargetRef, route: string, id: string, generation: string) {
    const { SessionConnection, interrupted } = await import("../index.ts");
    const path = `/v1/targets/${targetAddress(target)}/${route}/${identifier(id)}/${identifier(generation)}`;
    try { return await SessionConnection.connect(this.#transport, path, id); }
    catch (error) { throw interrupted(error, id); }
  }
}
