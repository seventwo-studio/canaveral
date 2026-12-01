import { readFileSync } from "node:fs";
import { resolve } from "node:path";
import { parseArgs } from "node:util";
import { object, ServiceError } from "../../errors.ts";
import { homedir } from "node:os";

function expandPath(path: string): string { return path.startsWith("~/") ? resolve(homedir(), path.slice(2)) : path; }
import { configuredCredentialPath, LocalCredentials } from "./credentials.ts";

export async function credentialCommand(args: string[], print: (value: string) => void): Promise<number> {
  const [group, action, ...tail] = args;
  const usage = () => new ServiceError("Use local-api credential create|list|revoke with --state DIR.", 400);
  if (group !== "credential" || !["create", "list", "revoke"].includes(action ?? "")) throw usage();
  const options = { state: { type: "string" }, config: { type: "string" } } as const;
  const { values, positionals } = parseArgs({ args: tail, allowPositionals: true, options: {
    ...options,
    ...(action === "create" ? { owner: { type: "string" }, name: { type: "string" }, scope: { type: "string", multiple: true }, output: { type: "string" } } as const : {}),
  } });
  if (!values.state || positionals.length !== (action === "revoke" ? 1 : 0)) throw usage();
  const state = resolve(expandPath(values.state));
  const section = values.config ? object(JSON.parse(readFileSync(expandPath(values.config), "utf8"))).localApi : undefined;
  const credentials = new LocalCredentials(state, configuredCredentialPath(state, section));
  if (action === "create" && typeof values.output !== "string") throw usage();
  const result = action === "list" ? credentials.list() : action === "revoke" ? credentials.revoke(positionals[0]!) :
    credentials.create(values.owner, values.name, values.scope, expandPath(String(values.output)));
  print(JSON.stringify(result, null, 2) + "\n");
  return 0;
}
