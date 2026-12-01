import { join } from "node:path";
import { identifier } from "../../consumers.ts";
import { object } from "../../errors.ts";
import { inferenceOffer } from "../../protocol/inference.ts";
import { present } from "../../runtime-process.ts";
import type { RecordValue } from "../../runtime-process.ts";
import { SqliteStore } from "../../sqlite.ts";
import type { HostTaskAdapter } from "./runtime.ts";
import { InferenceRunner, ResourceGuard } from "../../host/inference.ts";
import type { InferenceAssignment } from "../../protocol/inference.ts";
import { createInferenceExecutor } from "../../inference-runtime.ts";

export async function legacyModelJobs(config: unknown, state: string, cancelled: (task: RecordValue) => boolean): Promise<HostTaskAdapter> {
  const executor = createInferenceExecutor(object(config), state); await executor.check();
  const models = inferenceOffer(config).models;
  const runner = new InferenceRunner(new SqliteStore(join(state, "inference-runner.sqlite")), models, new ResourceGuard(state), executor);
  return {
    execute: async (task, context) => {
      if (present(join(state, "inference", `${identifier(task.id)}.json`))) return { state: "unknown", stopped: false, cleanup: "pending", detail: "Legacy inference attempt retained; fence and inspect it before recovery." };
      return { ...await runner.reconcile(task as unknown as InferenceAssignment, () => cancelled(task) ? "cancel" : context.signal.aborted || !context.authorized() ? "fence" : "continue") };
    }, close: () => executor.close(),
  };
}
