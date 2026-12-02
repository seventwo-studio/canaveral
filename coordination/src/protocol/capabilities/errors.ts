import { ServiceError } from "../../errors.ts";

/** A definite refusal before dispatch, as in the existing guest service. */
export function capabilityUnsupported(message = "The target does not provide this capability or operation."): ServiceError {
  return new ServiceError(message, 409, { code: "capability_unsupported", retryable: false });
}
