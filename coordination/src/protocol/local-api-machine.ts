import { object, ServiceError } from "../errors.ts";
import { integer, resources, text } from "./templates.ts";
import { resourceKeys, type ResourceVector } from "./local-api-resources.ts";

/** Machine requests predate canonical target paths and accept legacy UUID spellings. */
export function machineRequestId(value: unknown): string {
  if (typeof value !== "string") throw new ServiceError("Expected a UUID.", 400);
  const hex = value.toLowerCase().replace(/^urn:uuid:/, "").replace(/^\{(.*)\}$/, "$1").replaceAll("-", "");
  if (!/^[a-f0-9]{32}$/.test(hex)) throw new ServiceError("Expected a UUID.", 400);
  return `${hex.slice(0, 8)}-${hex.slice(8, 12)}-${hex.slice(12, 16)}-${hex.slice(16, 20)}-${hex.slice(20)}`;
}

function fields(value: Record<string, unknown>, allowed: readonly string[]): void {
  if (Object.keys(value).some(key => !allowed.includes(key))) throw new ServiceError("Unknown request fields.", 400);
}

export function validateMachineRequest(value: unknown): Record<string, unknown> {
  const input = object(value);
  fields(input, ["id", "name", "templateId", "resources", "templateRevision", "hostId", "arch", "blueprintId", "blueprintRevision"]);
  const overrides = object(input.resources === undefined ? {} : input.resources);
  fields(overrides, resourceKeys);
  const result: Record<string, unknown> = {
    id: machineRequestId(input.id), name: text(input.name, "machine name"),
    resources: Object.fromEntries(Object.entries(overrides).map(([key, v]) => [key, integer(v, key)])),
  };
  if (input.blueprintId !== undefined) {
    if (input.templateId !== undefined || input.templateRevision !== undefined || input.arch !== undefined) {
      throw new ServiceError("Choose either a pinned blueprint or an image source.", 400);
    }
    result.blueprintId = machineRequestId(input.blueprintId);
    result.blueprintRevision = text(input.blueprintRevision, "blueprint revision");
  } else {
    if (input.blueprintRevision !== undefined) throw new ServiceError("Blueprint revision requires a blueprint ID.", 400);
    result.templateId = text(input.templateId, "template id");
  }
  if ("templateRevision" in input) result.templateRevision = text(input.templateRevision, "template revision");
  if (input.hostId != null) result.hostId = machineRequestId(input.hostId);
  if (input.arch != null) {
    if (!["arm64", "amd64"].includes(String(input.arch))) throw new ServiceError("Invalid architecture.", 400);
    result.arch = input.arch;
  }
  return result;
}

export function localPlacementSize(image: Record<string, unknown>, overrides: unknown): ResourceVector {
  const minimum = resources(image.minimum);
  const size = resources({ ...object(image.defaults ?? image.minimum), ...object(overrides) });
  if (size.memoryMiB % Number(image.memoryStepMiB ?? 1) !== 0 || !resourceKeys.every(key => size[key] >= minimum[key])) {
    throw new ServiceError("Machine resources are outside the installed template limits.", 409);
  }
  return size;
}
