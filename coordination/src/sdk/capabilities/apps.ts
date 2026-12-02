import { appArtifactMetadata } from "../../app-artifact-contract.ts";
import type {
  AppInstallRequest, AppRequest, AppUrlRequest, ArtifactUploadRequest, InspectInstallRequest, PermissionRequest, SessionOpenRequest,
} from "../../protocol/capabilities/adapters.ts";
import type { TargetRef } from "../../protocol/capabilities/target.ts";
import { identifier } from "../../protocol/sdk-session.ts";
import { TargetTransport, targetMatches, targetRecord } from "./transport.ts";
import type { TargetClientOptions } from "./transport.ts";
export type { AppInstallRequest, AppRequest, AppUrlRequest, ArtifactUploadRequest, InspectInstallRequest, PermissionRequest } from "../../protocol/capabilities/adapters.ts";

function artifactReceipt(value: unknown, target: TargetRef, id: string) {
  const receipt = appArtifactMetadata(value);
  // Version 1 artifact replies omit the member. The member is checked by the controller.
  const bound = target.kind === "lease" && !("member" in receipt) && !("target" in receipt)
    ? receipt.leaseId === target.leaseId
    : targetMatches(targetRecord(value), target);
  if (receipt.id !== id || !bound) throw new TypeError("Invalid app artifact binding.");
  return receipt;
}

export function apps(options: TargetClientOptions | TargetTransport) {
  const client = TargetTransport.from(options);
  const route = "apps/artifacts";
  async function artifact(target: TargetRef, artifactId: string, suffix = "", body?: object) {
    const id = identifier(artifactId);
    return (await client.call(target, `${route}/${id}${suffix}`, body ? "POST" : "GET", body,
      value => artifactReceipt(value, target, id), id)).value;
  }
  return {
    list: (target: TargetRef, request: SessionOpenRequest) => client.queued(target, "apps/list", "apps", request),
    install: (target: TargetRef, request: AppInstallRequest & SessionOpenRequest) => client.queued(target, "apps/install", "install", request),
    inspectInstall: (target: TargetRef, request: InspectInstallRequest & SessionOpenRequest) => client.queued(target, "apps/inspect-install", "inspect-install", request),
    launch: (target: TargetRef, request: AppRequest & SessionOpenRequest) => client.queued(target, "apps/launch", "launch", request),
    terminate: (target: TargetRef, request: AppRequest & SessionOpenRequest) => client.queued(target, "apps/terminate", "terminate", request),
    uninstall: (target: TargetRef, request: AppRequest & SessionOpenRequest) => client.queued(target, "apps/uninstall", "uninstall", request),
    openUrl: (target: TargetRef, request: AppUrlRequest & SessionOpenRequest) => client.queued(target, "apps/open-url", "open-url", request),
    permission: (target: TargetRef, request: PermissionRequest & SessionOpenRequest) => client.queued(target, "apps/permission", "permission", request),
    logs: (target: TargetRef, request: SessionOpenRequest) => client.queued(target, "apps/logs", "logs", request),
    artifacts: {
      async create(target: TargetRef, request: ArtifactUploadRequest & SessionOpenRequest) {
        const id = identifier(request.id);
        return (await client.call(target, route, "POST", { ...request, id }, value => artifactReceipt(value, target, id), id)).value;
      },
      inspect: (target: TargetRef, id: string) => artifact(target, id),
      write: (target: TargetRef, id: string, chunk: { offset: number; data: string }) => artifact(target, id, "/chunks", chunk),
      complete: (target: TargetRef, id: string) => artifact(target, id, "/complete", {}),
      delete: (target: TargetRef, id: string) => artifact(target, id, "/delete", {}),
    },
  };
}
