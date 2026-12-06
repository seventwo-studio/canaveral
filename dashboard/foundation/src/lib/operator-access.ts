import { ApiError, InvalidResponseError } from "@canaveral/sdk";
import { createContext } from "react";

export const OperatorAccess = createContext<{ signal: AbortSignal; deny(): void } | undefined>(undefined);

export function isForbidden(error: unknown): boolean {
  return (error instanceof ApiError || error instanceof InvalidResponseError) && error.status === 403;
}
