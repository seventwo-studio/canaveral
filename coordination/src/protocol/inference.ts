import { identifier } from "../consumers.ts";
import type { Resources } from "../consumers.ts";
import { object, ServiceError } from "../errors.ts";
import { modelIdentity, parseModelJob } from "../model-job.ts";
import type { GenerationResult, ModelJob, ModelJobState } from "../model-job.ts";
import { resources } from "../resource-domains.ts";

export const terminal = (state: string): boolean => ["succeeded", "failed", "cancelled"].includes(state);

const placeholderDigest = `sha256:${"0".repeat(64)}`;
export const INFERENCE_LEASE_SECONDS = 30;
/** Physical Linux/Mac hosts may share their budget with VM and simulator runtimes. */
export const INFERENCE_HOST_PROVIDERS: readonly string[] = ['native', 'apple', 'libvirt', 'macos', 'linux'];

export interface InferenceModel { id: string; digest: string; capability: "generation"; resources: Resources }
export interface InferenceOffer { runtime: "ollama"; models: InferenceModel[] }
export interface InferenceRequest { id: string; model: string; prompt: string; maxTokens: number; digest?: string; hostId?: string }
export interface InferenceReport {
  state: ModelJobState; detail?: string; result?: GenerationResult;
  stopped?: boolean; cleanup?: "pending" | "complete"; cancelRequested?: boolean; sequence?: number;
}
export interface InferenceJob {
  id: string; hostId: string; model: string; definition: InferenceModel; desired: "running" | "cancelled";
  state: ModelJobState; detail: string; updatedAt: number; stopped: boolean; cleanup: "pending" | "complete";
  reservationHeld: boolean; sequence: number; result?: GenerationResult;
}
export interface InferenceAssignment extends InferenceJob { request: InferenceRequest }

export function fields(value: Record<string, unknown>, required: string[], optional: string[] = []): void {
  if (required.some(key => !Object.hasOwn(value, key)) || Object.keys(value).some(key => ![...required, ...optional].includes(key))) {
    throw new ServiceError("Invalid inference fields.", 400);
  }
}

// Preserve the legacy ensure_ascii JSON bounds, including separator whitespace.
function encoded(value: unknown): string {
  if (Array.isArray(value)) return `[${value.map(encoded).join(", ")}]`;
  if (value !== null && typeof value === "object") return `{${Object.entries(value).map(([key, item]) => `${encoded(key)}: ${encoded(item)}`).join(", ")}}`;
  return JSON.stringify(value).replace(/[\u007f-\uffff]/g, character => `\\u${character.charCodeAt(0).toString(16).padStart(4, "0")}`);
}

/** Public inventory excludes executable/model-directory paths and accepts no remote aliases. */
export function inferenceOffer(value: unknown): InferenceOffer {
  const offer = object(value);
  if (offer.runtime !== "ollama" || !Array.isArray(offer.models) || offer.models.length < 1 || offer.models.length > 100) {
    throw new ServiceError("Offer 1 to 100 installed ollama generation models.", 400);
  }
  const models = offer.models.map(value => {
    const model = object(value);
    if (!modelIdentity(model.id, model.digest) || (Object.hasOwn(model, "capability") && model.capability !== "generation")) {
      throw new ServiceError("Models require an exact local generation tag and pinned sha256 digest.", 400);
    }
    return { id: model.id as string, digest: model.digest as string, capability: "generation" as const, resources: resources(model.resources) };
  });
  if (new Set(models.map(model => model.id)).size !== models.length) throw new ServiceError("Model IDs must be unique within a host offer.", 400);
  return { runtime: "ollama", models };
}

export function inferenceRequest(value: unknown): InferenceRequest {
  const input = object(value);
  fields(input, ["id", "model", "prompt"], ["maxTokens", "digest", "hostId"]);
  const id = identifier(input.id), digest = Object.hasOwn(input, "digest") ? input.digest : placeholderDigest;
  let parsed: ModelJob;
  try {
    parsed = parseModelJob({ version: 1, applicationId: id, id, message: {
      type: "submit", adapter: "ollama", model: input.model, digest, prompt: input.prompt,
      maxTokens: Object.hasOwn(input, "maxTokens") ? input.maxTokens : 600,
    } });
  } catch { throw new ServiceError("Invalid local model, digest, prompt or token limit.", 400); }
  if (parsed.message.type !== "submit") throw new TypeError("submit");
  if (Buffer.byteLength(encoded(parsed.message.prompt)) > 65536) throw new ServiceError("The JSON-encoded prompt must fit 64 KiB.", 400);
  return { id, model: parsed.message.model, prompt: parsed.message.prompt, maxTokens: parsed.message.maxTokens,
    ...(Object.hasOwn(input, "digest") ? { digest: parsed.message.digest } : {}),
    ...(Object.hasOwn(input, "hostId") ? { hostId: identifier(input.hostId) } : {}) };
}

/** Local adapter envelope only. This host ID grants no application/model-job authority. */
export function inferenceSubmission(job: Pick<InferenceAssignment, "id" | "hostId" | "request" | "definition">): ModelJob {
  const request = inferenceRequest(job.request);
  const definition = inferenceOffer({ runtime: "ollama", models: [job.definition] }).models[0]!;
  if (request.id !== job.id || request.model !== definition.id ||
      (request.digest !== undefined && request.digest !== definition.digest) ||
      (request.hostId !== undefined && request.hostId !== job.hostId)) throw new ServiceError("Inference assignment does not match its pinned request.", 409);
  return parseModelJob({ version: 1, applicationId: job.hostId, id: job.id, message: {
    type: "submit", adapter: "ollama", model: definition.id, digest: definition.digest,
    prompt: request.prompt, maxTokens: request.maxTokens,
  } });
}

export interface NormalReport {
  state: ModelJobState; detail: string; stopped: boolean; cleanup: "pending" | "complete";
  cancelRequested: boolean; result?: GenerationResult;
}

export function normalizeReport(value: unknown, row: { host: string; id: string; desired: "running" | "cancelled"; request: string }): NormalReport {
  const input = object(value);
  fields(input, ["state"], ["detail", "result", "stopped", "cleanup", "cancelRequested", "sequence"]);
  const detail = Object.hasOwn(input, "detail") ? input.detail : "";
  if (typeof detail !== "string" || Array.from(detail).length > 2000) throw new ServiceError("Invalid inference detail.", 400);
  // A legacy terminal word alone is not positive process-stop and cleanup evidence.
  if (typeof input.state === "string" && terminal(input.state) && (!Object.hasOwn(input, "stopped") || !Object.hasOwn(input, "cleanup"))) {
    throw new ServiceError("Terminal inference reports require explicit stop and cleanup evidence.", 400);
  }
  let receipt: ModelJob;
  try {
    receipt = parseModelJob({ version: 1, applicationId: row.host, id: row.id, message: {
      type: "receipt", state: input.state, cancelRequested: Object.hasOwn(input, "cancelRequested") ? input.cancelRequested : input.state === "cancelled",
      stopped: Object.hasOwn(input, "stopped") ? input.stopped : false, cleanup: Object.hasOwn(input, "cleanup") ? input.cleanup : "pending",
      ...(Object.hasOwn(input, "result") ? { result: input.result } : {}),
    } });
  } catch { throw new ServiceError("Invalid inference receipt or measured result.", 400); }
  if (receipt.message.type !== "receipt") throw new TypeError("receipt");
  const message = receipt.message;
  if (message.cancelRequested && row.desired !== "cancelled") throw new ServiceError("Cancellation was not requested for this inference job.", 409);
  if (message.result && (message.result.model !== (JSON.parse(row.request) as InferenceRequest).model || Buffer.byteLength(encoded(message.result)) > 262144)) {
    throw new ServiceError("Invalid inference result identity or encoded size.", 400);
  }
  const result = message.result ? { model: message.result.model, text: message.result.text,
    usage: { inputTokens: message.result.usage.inputTokens, outputTokens: message.result.usage.outputTokens } } : undefined;
  return { state: message.state, detail, stopped: message.stopped, cleanup: message.cleanup,
    cancelRequested: message.cancelRequested, ...(result ? { result } : {}) };
}
