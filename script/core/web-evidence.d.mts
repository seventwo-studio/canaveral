// Types for the parts of web-evidence.mjs that the TypeScript browser reporter uses.
export interface Invocation {
  dir: string;
  file: string;
  format: string;
  nonce: string;
  invocation: string;
}

export function beginInvocation(options: { file: string; format: string; env?: Record<string, string | undefined> }): Invocation | undefined;

export function recordResult(started: Invocation, result: Record<string, unknown>): void;
