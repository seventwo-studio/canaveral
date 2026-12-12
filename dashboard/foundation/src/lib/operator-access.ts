import { ApiError, InvalidResponseError } from "@canaveral/sdk";
import { createContext } from "react";

interface Access {
  signal: AbortSignal;
  deny(): void;
  checkAccount(): Promise<void>;
}

export const OperatorAccess = createContext<Access | undefined>(undefined);

export async function resolveOperatorError(access: Access | undefined, error: unknown, hiddenSingleton = false) {
  if (!access || access.signal.aborted || !(error instanceof ApiError || error instanceof InvalidResponseError)) return;
  if (error.status === 403 || (error.status === 404 && hiddenSingleton)) access.deny();
  else if (error.status === 404) await access.checkAccount();
}
