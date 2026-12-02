import type { LifecycleAbandonRequest, LifecycleAbortRequest, SessionOpenRequest } from "../../protocol/capabilities/adapters.ts";
import { parseColdAbandonRequest, parseColdAbortRequest, parseColdActionRequest, parseColdActionStatus } from "../../protocol/cold-storage.ts";
import type { TargetRef } from "../../protocol/capabilities/target.ts";
import { identifier } from "../../protocol/sdk-session.ts";
import { ConsumerConfigurationError } from "../consumer-client.ts";
import { TargetTransport, targetMatches, targetRecord } from "./transport.ts";
import type { TargetClientOptions } from "./transport.ts";
export type { LifecycleAbandonRequest, LifecycleAbortRequest } from "../../protocol/capabilities/adapters.ts";

type MachineTarget = Extract<TargetRef, { kind: "machine" }>;
type ColdOperation = "park" | "restore" | "delete-parked" | "park-abort" | "restore-abort" | "abandon";

export function lifecycle(options: TargetClientOptions | TargetTransport) {
  const client = TargetTransport.from(options);
  async function desired(target: MachineTarget, operation: "start" | "stop") {
    return (await client.call(target, `lifecycle/${operation}`, "POST", {}, value => {
      const state = targetRecord(value);
      if (state.id !== target.machineId || state.desired !== (operation === "start" ? "running" : "stopped")) throw new TypeError("Invalid desired state receipt.");
      return state;
    })).value;
  }
  async function intent(target: MachineTarget, operation: "power-off" | "delete", request: SessionOpenRequest) {
    const id = identifier(request.id);
    return (await client.call(target, `lifecycle/${operation}`, "POST", { ...request, id }, value => {
      const view = targetRecord(value);
      if (view.id !== id || !targetMatches(view, target) || typeof view.state !== "string") throw new TypeError("Invalid lifecycle receipt.");
      return view;
    }, id)).value;
  }
  async function cold(target: MachineTarget, operation: ColdOperation, request: SessionOpenRequest) {
    const id = identifier(request.id);
    const body = { ...request, id };
    try {
      if (operation === "abandon") parseColdAbandonRequest(body, target.machineId);
      else if (operation === "park-abort" || operation === "restore-abort") parseColdAbortRequest(body);
      else parseColdActionRequest(body);
    } catch { throw new ConsumerConfigurationError("Invalid cold storage request.", "invalid_request"); }
    return (await client.call(target, `lifecycle/${operation}`, "POST", body, value => {
      const status = parseColdActionStatus(value);
      if (status.id !== id || status.machineId !== target.machineId ||
          status.action !== (operation === "delete-parked" ? "delete" : operation)) throw new TypeError("Invalid cold storage receipt.");
      return status;
    }, id)).value;
  }
  return {
    start: (target: MachineTarget) => desired(target, "start"),
    stop: (target: MachineTarget) => desired(target, "stop"),
    powerOff: (target: MachineTarget, request: SessionOpenRequest) => intent(target, "power-off", request),
    delete: (target: MachineTarget, request: SessionOpenRequest) => intent(target, "delete", request),
    park: (target: MachineTarget, request: SessionOpenRequest) => cold(target, "park", request),
    restore: (target: MachineTarget, request: SessionOpenRequest) => cold(target, "restore", request),
    deleteParked: (target: MachineTarget, request: SessionOpenRequest) => cold(target, "delete-parked", request),
    abortPark: (target: MachineTarget, request: LifecycleAbortRequest & SessionOpenRequest) => cold(target, "park-abort", request),
    abortRestore: (target: MachineTarget, request: LifecycleAbortRequest & SessionOpenRequest) => cold(target, "restore-abort", request),
    abandon: (target: MachineTarget, request: LifecycleAbandonRequest & SessionOpenRequest) => cold(target, "abandon", request),
  };
}
