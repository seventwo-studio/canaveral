import type { FileListResult, FilePathRequest, FileReadResult, FileWriteRequest, FileWriteResult, SessionOpenRequest } from "../../protocol/capabilities/adapters.ts";
import type { TransferIntent } from "../../protocol/capabilities/chunked-transfer.ts";
import type { TargetRef } from "../../protocol/capabilities/target.ts";
import { identifier } from "../../protocol/sdk-session.ts";
import { ConsumerConfigurationError } from "../consumer-client.ts";
import { fileReply } from "../transfer-receipt.ts";
import type { FileRequest, FileStep, FileTransfer } from "../linux-transfer.ts";
import { sessions } from "./sessions.ts";
import { TargetTransport } from "./transport.ts";
import type { TargetClientOptions } from "./transport.ts";
export type { FileListResult, FilePathRequest, FileReadResult, FileWriteRequest, FileWriteResult, TransferMode } from "../../protocol/capabilities/adapters.ts";
export type { TransferIntent } from "../../protocol/capabilities/chunked-transfer.ts";

type LeaseTarget = Extract<TargetRef, { kind: "lease" }>;
const route = "files/transfers";

function stepNumber(step: number): number {
  if (!Number.isSafeInteger(step) || step < 1) throw new ConsumerConfigurationError("A positive transfer step number is required.", "invalid_request");
  return step;
}

export function files(options: TargetClientOptions | TargetTransport) {
  const client = TargetTransport.from(options);
  const stream = sessions<SessionOpenRequest & Pick<TransferIntent, "direction"> & { mode: "stream" }>(client, route, ["upload", "download"]);
  return {
    list: (target: TargetRef, request: FilePathRequest & SessionOpenRequest) => client.queued(target, "files/list", "list-files", request),
    read: (target: TargetRef, request: FilePathRequest & SessionOpenRequest) => client.queued(target, "files/read", "pull", request),
    write: (target: TargetRef, request: FileWriteRequest & SessionOpenRequest) => client.queued(target, "files/write", "push", request),
    stream,
    steps: {
      async create(target: LeaseTarget, intent: TransferIntent) {
        const id = identifier(intent.id);
        return (await client.call(target, route, "POST", { ...intent, id, mode: "steps" },
          value => fileReply<FileTransfer>(value, target.leaseId, id), id)).value;
      },
      async inspect(target: LeaseTarget, transferId: string) {
        const id = identifier(transferId);
        return (await client.call(target, `${route}/${id}`, "GET", undefined, value => fileReply<FileTransfer>(value, target.leaseId, id), id)).value;
      },
      async createStep(target: LeaseTarget, transferId: string, step: number, request: FileRequest) {
        const id = identifier(transferId);
        return (await client.call(target, `${route}/${id}/steps`, "POST", { step: stepNumber(step), request },
          value => fileReply<FileStep>(value, target.leaseId, id, step), id, [200, 202])).value;
      },
      async inspectStep(target: LeaseTarget, transferId: string, step: number) {
        const id = identifier(transferId);
        return (await client.call(target, `${route}/${id}/steps/${stepNumber(step)}`, "GET", undefined,
          value => fileReply<FileStep>(value, target.leaseId, id, step), id)).value;
      },
    },
  };
}
