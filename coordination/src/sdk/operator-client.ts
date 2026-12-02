import { operationRequest } from "../protocol/device-operations.ts";
import { uuid } from "../protocol/operator-http.ts";
import type { RequestClient } from "../protocol/operator-http.ts";

export { CliClient as OperatorClient } from "../protocol/operator-http.ts";

/** Operator commands retain the legacy wire shape for older controllers and admin tokens. */
export function operatorMachines(client: RequestClient) {
  return {
    desired: (machineId: string, state: "running" | "stopped") =>
      client.request("POST", `/v1/machines/${uuid(machineId)}/desired`, { state }),
    operate(machineId: string, request: unknown) {
      const body = operationRequest(request);
      return client.request("POST", `/v1/machines/${uuid(machineId)}/operations`, { ...body });
    },
    operation: (operationId: string) => client.request("GET", `/v1/operations/${uuid(operationId)}`),
    resolveOperation: (operationId: string, body: Record<string, unknown>) =>
      client.request("POST", `/v1/operations/${uuid(operationId)}/resolve`, body),
    artifact: (artifactId: string) => client.request("GET", `/v1/app-artifacts/${uuid(artifactId)}`),
    deleteArtifact: (artifactId: string) => client.request("POST", `/v1/app-artifacts/${uuid(artifactId)}/delete`, {}),
  };
}
