/** Resource amounts shared by the controller, hosts and model execution. */
import type { Resources } from "../consumers.ts";
import { object, ServiceError } from "../errors.ts";

export const RESOURCE_KEYS = ["cpu", "memoryMiB", "diskGiB"] as const;
const keys = RESOURCE_KEYS;

/** Positive bounded integers for every resource; extra or missing fields fail closed. */
export function resources(value: unknown): Resources {
  const input = object(value);
  if (Object.keys(input).length !== keys.length || keys.some(key => !Object.hasOwn(input, key))) {
    throw new ServiceError("Resources require exactly cpu, memoryMiB and diskGiB.", 400);
  }
  const result = { cpu: 0, memoryMiB: 0, diskGiB: 0 };
  for (const key of keys) {
    const amount = input[key];
    if (typeof amount !== "number" || !Number.isSafeInteger(amount) || amount < 1 || amount > 1_048_576) throw new ServiceError(`Invalid ${key}.`, 400);
    result[key] = amount;
  }
  return result;
}
