import { ServiceError } from "../../../../errors.ts";
import type { CommandsAdapter } from "../../../../protocol/capabilities/adapters.ts";
import { capabilityUnsupported } from "../../../../protocol/capabilities/errors.ts";
import type { AndroidProvider } from "../../../../providers/android.ts";
import { MAX_OUTPUT } from "../../../../providers/mobile.ts";
import { mobileControl, mobileTarget } from "../operations.ts";

export function androidCommands(provider: Pick<AndroidProvider, "control" | "withOperationAuthority">): CommandsAdapter {
  const control = mobileControl(provider);
  return {
    descriptor: ctx => ({
      version: 1, ready: ctx.machine.ready === true, operations: mobileTarget("android", ctx) ? ["run"] : [],
      limits: { captureBytes: MAX_OUTPUT, reportsExitStatus: 0 },
    }),
    async run(ctx, request) {
      if (!mobileTarget("android", ctx)) throw capabilityUnsupported();
      if (request.timeoutMs !== undefined) throw new ServiceError("Android commands do not accept a timeout.", 400);
      const result = await control(ctx, "shell", { argv: request.argv });
      if (typeof result.output !== "string") throw new ServiceError("Android command output was not confirmed.", 409, { outcome: "unknown" });
      const output = Buffer.from(result.output);
      if (output.length > MAX_OUTPUT) throw new ServiceError("Android command exceeded its capture limit.", 409, { outcome: "unknown" });
      return {
        exitCode: null, signal: null, timedOut: null, durationMs: null, stdoutBase64: output.toString("base64"),
        stderrBase64: null, stdoutBytes: output.length, stderrBytes: null, truncated: null, terminationConfirmed: null,
      };
    },
  };
}
