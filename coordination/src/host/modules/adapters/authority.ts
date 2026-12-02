import { ServiceError } from "../../../errors.ts";
import type { AdapterContext } from "../../../protocol/capabilities/adapters.ts";

export function authorized(ctx: AdapterContext): boolean {
  try { return !ctx.signal.aborted && ctx.authorized() === true; }
  catch { return false; }
}

export function requireAuthority(ctx: AdapterContext): void {
  if (!authorized(ctx)) throw new ServiceError("Assignment authorization ended.", 410);
}
