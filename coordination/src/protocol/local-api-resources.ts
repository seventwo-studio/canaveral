import { ServiceError } from "../errors.ts";
import { exact } from "./session-protocol.ts";

export const resourceKeys = ["cpu", "memoryMiB", "diskGiB"] as const;
export type ResourceVector = Record<typeof resourceKeys[number], number>;
export const emptyResources = (): ResourceVector => ({ cpu: 0, memoryMiB: 0, diskGiB: 0 });

/** The additive heartbeat uses whole resource units. Zero is valid for an empty reservation. */
export function localReservation(value: unknown): ResourceVector {
  const values = exact(value, resourceKeys);
  for (const key of resourceKeys) {
    const count = values[key];
    if (typeof count !== "number" || !Number.isSafeInteger(count) || count < 0 || count > 1_048_576) {
      throw new ServiceError("Invalid host-local capacity reservation.", 400);
    }
  }
  return values as ResourceVector;
}
