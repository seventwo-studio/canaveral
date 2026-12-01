import { parseColdDiscovery } from "./protocol/cold-storage.ts";
import { kubernetesDeployment } from "./protocol/host-deployment.ts";
import { randomBytes, randomUUID } from "node:crypto";
import { constants, promises as fs, realpathSync } from "node:fs";
import { dirname, join, resolve } from "node:path";
import { pathToFileURL } from "node:url";
import { parseArgs } from "node:util";
import { secret, ServiceError } from "./errors.ts";
import type { ParseArgsConfig } from "node:util";
import {
  CliClient, CliError, credential, expandPath, handleAccount, HOST_CONFIG_BYTES, metadata, option, positional,
  privateInput, privateOutput, promptPassword, record, removeSameFile, uuid,
} from "./account-cli.ts";
import type { AccountContext, CliArguments, RequestClient } from "./account-cli.ts";
import { handleObservability, OBSERVABILITY_COMMANDS } from "./observability-cli.ts";
import type { ObservabilityIO } from "./observability-cli.ts";

const DAEMON_HELP = `canaverald host daemon
Usage: canaverald [--url ORIGIN] [--allow-http] --config FILE --state DIR [options]
       canaverald --setup-file FILE --state DIR [options]

       canaverald runtimes list|status --config FILE --state DIR [--json]
       canaverald runtimes install|verify|remove BACKEND --config FILE --state DIR [--version V] [--dry-run] [--json]

       canaverald local-api credential create|list|revoke --state DIR [options]
       canaverald local-api reservation list|release --state DIR [options]

--standalone                  Serve the host-local API without controller enrollment
--check                       Probe runtime prerequisites without enrolling
--inventory                   Print hardware, configured offers and runtime checks as JSON
--ca-file FILE                Trust the controller's private CA
--enrollment-token-file FILE   Enroll with a private credential file
`;

const HELP = `Canaveral machine and inference orchestration
Usage: canaveral [--url ORIGIN] [--token-file FILE] [--allow-http] COMMAND [options]

init DIRECTORY                          Create private credentials without replacing files
serve [--config FILE]                    Start a controller; also accepts legacy serve flags
dashboard [--bind IP] [--port PORT]       Start the optional dashboard
local [--state DIR]                      Isolated loopback controller, dashboard and optional host
host --config FILE --state DIR           Run a host (--setup-file FILE is also supported)
connection-setups create|list|revoke     Manage scoped node setup tokens
host --config FILE --state DIR --check   Inspect without enrollment or starting machines
host --config FILE --state DIR --inventory  Print the local capability inventory
promote-macos --config FILE --state DIR [--model-domain ID]
login --username NAME --output-file FILE [--password-file FILE]
logout | account password | users [list|create|update|invite|reset-password|revoke-invite]
tokens [list|create|revoke] | admin create|setup-link|recover
hosts | machines | templates | models | jobs | images | image-tasks
machine ID | job ID | cancel-job ID | start ID | stop ID | drain ID | accept ID
park ID | restore ID | delete-parked ID          --request-id UUID
park-abort ID | restore-abort ID                --request-id UUID --operation-id UUID
abandon-parked ID --request-id UUID --confirm-machine-id ID --loss host|store
cold-storage-request ID --request-id UUID
capture-recovery clear HOST RECOVERY_ID
maintenance begin HOST [--id UUID] [--reason TEXT]
maintenance status HOST | maintenance resume HOST DRAIN_ID [--request-id UUID]
runtimes show HOST                       Mobile runtimes and system images with their users
runtimes list HOST --platform android|ios [--request-id UUID]
runtimes install HOST --platform P --identifier ID --request-id UUID
         [--accept-android-licenses] [--timeout-seconds N]
runtimes remove HOST --platform P --identifier ID --request-id UUID
upkeep status HOST [--idle-stop-seconds N]  Dry run: idle stops and orphan removals, with reasons
upkeep inspect HOST [--request-id UUID]  Ask the host to inspect its storage for orphans
upkeep purge HOST --inspection UUID --entry NAME [--entry NAME] --request-id UUID
host-operation ID [--resolve-file FILE]  Read a runtime or storage operation receipt, or record
                                         an administrator's decision on one that ended unknown
create NAME --template ID --request-id UUID [--cpu N --memory-mib N --disk-gib N]
generate --model ID --prompt-file FILE --request-id UUID [--max-tokens N]
device ID ACTION --request-id UUID [--arguments-file FILE]
app-upload MACHINE FILE --format apk|ios-app-tar --request-id UUID
app-artifact ID [--delete]                Inspect or delete a staged build
operation ID [--output FILE | --resolve-file FILE] | template validate|prepare FILE [--cache DIR]
apps [list|create|credential|revoke] | leases [list|templates|acquire] | lease ID [renew|release|credential]
tunnel LEASE reverse --device-port N [--target HOST:PORT]    Device port to this machine
tunnel LEASE forward --device-port N [--listen [HOST:]PORT]  This machine to a device port
warm-pool [list] | warm-pool show HOST    Warm device targets, ready, booting, failed, paused and last error
warm-pool set HOST --request-file FILE   Replace a host's warm targets and headroom (administrator)
baselines | baseline show ID             Saved device baselines, their image binding and stale state
baseline save MACHINE --name NAME --revision REV --request-id UUID
                                         Save a stopped, account-owned Android device (administrator)
baseline remove ID --request-id UUID     Remove an unreferenced baseline (administrator)
requests [list|show ID|submit --request-file FILE|cancel ID]   Durable waiting requests (application key)
lease hold --template ID [--revision R --arch A --ttl S --name N --priority N --wait S]
           [--request-id UUID --source-file FILE --lease-key-file FILE --bind-pid PID | --detach]
                                         Lease a device, print one JSON grant line, renew, release on exit
lease ID device ACTION [--request-id UUID --arguments-file FILE] | lease ID device --request-file FILE
lease ID operation OPERATION | lease ID install FILE.apk [--request-id UUID --install-id UUID]
                                         Lease-key commands: --lease-key-file FILE [--wait S --output FILE]
mcp                                      MCP server over stdio for coding agents (application key)
instructions [--skill]                   Print the rules for coding agents
setup [--agent claude|codex|all] [--project [--directory DIR]] [--force]
                                         Write the agent skill files (user scope unless --project);
                                         print the MCP registration
image capture --request-file FILE | image-task ID
events [--after SEQ | --tail N] [--kind KIND]... [--since TIME] [--limit N] [--follow] [--own] [--text]
                                         Durable event log; --follow streams, --own reads as an application
usage [--last 24h | --from TIME --to TIME] [--group-by application|template|platform|host]
      [--format text|json|csv] [--own]   Requests, waits, leases and device-seconds over a range
alerts list | deliveries | remove ID | test ID [--request-id UUID]
alerts add --request-id UUID --name NAME --type slack|webhook --url-file FILE
           [--secret-file FILE] [--kind KIND]...
doctor [--json]                          Read-only diagnosis; exits 1 when it has findings
updates [options] COMMAND                Manage signed runtime releases and rollouts
install [options]                        Verify a fresh Unix installation; generate service config

serve flags: --bind IP --port PORT --database FILE --admin-token-file FILE
             --enrollment-token-file FILE --controller-id UUID [--tls-cert-file FILE --tls-key-file FILE]
serve --config FILE accepts the explicit controller configuration used by src/main.ts.
Account create/mint commands require a stable --request-id. Passwords and issued
credentials stay in private files. Never retry an uncertain mutation with a new ID.
tunnel holds one lease port tunnel open in the foreground until interrupted or until
the lease ends; --token-file is the lease key file written by "lease ID credential".
Options: --member NAME (primary) --request-id UUID --idle-seconds N (10-3600, default 600)
--ca-file FILE. Targets and listeners default to 127.0.0.1 and the device port. A tunnel
needs a host that declares leaseTunnelProtocol and an application with tunnelsPerLease.
events and usage filters: --application ID --lease ID --request ID --host ID --machine ID
(events), --application ID (usage). KIND is an event kind or a family such as lease.*.
Alert webhook URLs and signing secrets are read from private 0600 files, never arguments.
lease hold releases on exit, SIGINT, SIGTERM, parent exit or exit of the --bind-pid
process; --detach prints the grant and returns without holding. mcp, lease hold and
the lease-key commands need HTTPS or a loopback IP URL, and accept --ca-file FILE.
The lease key comes from --lease-key-file or CANAVERAL_LEASE_KEY_FILE. An operation
reported as unknown may have happened and is never sent again; inspect before acting.
Local Linux: --linux-image FILE --apple-runner FILE --guest-helper-manifest FILE
(or CANAVERAL_GUEST_BUNDLE) requires an installed, runnable TypeScript guest bundle.
Local macOS: --macos-image DIR --macos-restore-image FILE.ipsw --apple-runner FILE
uses an operator-prepared disk (disk.raw, auxiliary.bin, hardware-model.bin).
Retained legacy identities require explicit offline consolidation; no state is adopted.
Native host adapters and local desktop preparation require installed, explicitly
configured runtimes. Missing support fails closed; local never downloads runtimes.
Runtime installs and removals happen only through an explicit runtimes command; a
lease or machine creation never downloads. An Android install must pass
--accept-android-licenses. A change that ends unknown is never replayed: run
runtimes list (or upkeep inspect) before another change, or record a decision with
host-operation ID --resolve-file when the host can no longer be inspected. upkeep
status changes nothing; orphan storage is removed only by upkeep purge of inspected
entries. hosts shows each host's memory and disk pressure beside its health; pressure
refuses placement only on a host whose own file opts in (pressure.gatePlacement).
`;
type Schema = { flags?: string[]; values?: string[]; required?: string[]; positional?: number; actions?: string[]; defaultAction?: string };
const schemas: Record<string, Schema> = {
  init: { positional: 1 },
  serve: { values: ["config", "bind", "port", "database", "admin-token-file", "enrollment-token-file", "controller-id", "tls-cert-file", "tls-key-file", "update-trust-file", "browser-gateway-config"] },
  dashboard: { values: ["bind", "port", "bootstrap-token-file"] },
  local: { values: ["state", "api-port", "dashboard-port", "linux-image", "macos-image", "macos-restore-image", "apple-runner", "android-sdk", "guest-helper-manifest", "controller-id"] },
  host: { flags: ["check", "inventory", "standalone"], values: ["config", "setup-file", "state", "ca-file", "enrollment-token-file", "url"], required: ["state"] },
  "promote-macos": { values: ["config", "state", "model-domain"], required: ["config", "state"] },
  admin: { actions: ["create", "setup-link", "recover"], values: ["username", "password-file", "user-id", "dashboard-url", "output-file"] },
  login: { values: ["username", "password-file", "output-file"], required: ["username", "output-file"] },
  logout: {}, account: { actions: ["password"], values: ["current-password-file", "password-file"] },
  users: { actions: ["list", "create", "update", "invite", "reset-password", "revoke-invite"], defaultAction: "list" },
  tokens: { actions: ["list", "create", "revoke"], defaultAction: "list" },
  "connection-setups": { actions: ["create", "list", "revoke"] },
  hosts: {}, machines: {}, templates: {}, models: {}, jobs: {}, images: {}, "image-tasks": {}, baselines: {},
  "warm-pool": { actions: ["list", "show", "set"], defaultAction: "list" },
  baseline: { actions: ["show", "save", "remove"] },
  park: { positional: 1, values: ["request-id"], required: ["request-id"] },
  restore: { positional: 1, values: ["request-id"], required: ["request-id"] },
  "delete-parked": { positional: 1, values: ["request-id"], required: ["request-id"] },
  "park-abort": { positional: 1, values: ["request-id", "operation-id"], required: ["request-id", "operation-id"] },
  "restore-abort": { positional: 1, values: ["request-id", "operation-id"], required: ["request-id", "operation-id"] },
  "abandon-parked": { positional: 1, values: ["request-id", "confirm-machine-id", "loss"], required: ["request-id", "confirm-machine-id", "loss"] },
  "cold-storage-request": { positional: 1, values: ["request-id"], required: ["request-id"] },
  machine: { positional: 1 }, job: { positional: 1 }, "cancel-job": { positional: 1 },
  generate: { values: ["model", "prompt-file", "max-tokens", "digest", "host-id", "request-id"], required: ["model", "prompt-file", "request-id"] },
  create: { positional: 1, values: ["template", "cpu", "memory-mib", "disk-gib", "template-revision", "arch", "host-id", "request-id"], required: ["template", "request-id"] },
  device: { positional: 2, values: ["arguments-file", "request-id"], required: ["request-id"] },
  operation: { positional: 1, values: ["output", "resolve-file"] },
  'app-upload': { positional: 2, values: ['format','request-id'], required: ['format','request-id'] },
  'app-artifact': { positional: 1, flags: ['delete'] },
  template: { actions: ["validate", "prepare"], positional: 1, values: ["cache"] },
  start: { positional: 1 }, stop: { positional: 1 }, drain: { positional: 1 }, accept: { positional: 1 },
  "capture-recovery": { actions: ["clear"] },
  maintenance: { actions: ["begin", "status", "resume"] },
  runtimes: { actions: ["show", "list", "install", "remove"] }, upkeep: { actions: ["status", "inspect", "purge"] }, "host-operation": { positional: 1, values: ["resolve-file"] },
  apps: { actions: ["list", "create", "credential", "revoke"], defaultAction: "list" },
  leases: { actions: ["list", "acquire", "templates"], defaultAction: "list", values: ["after"] },
  requests: { actions: ["list", "show", "submit", "cancel"], defaultAction: "list" },
  mcp: { values: ["ca-file"] }, instructions: { flags: ["skill"] }, setup: { flags: ["force", "project"], values: ["agent", "directory"] },
  lease: { positional: 1, values: ["request-file", "output-file"] },
  tunnel: { positional: 2, values: ["device-port", "target", "listen", "member", "request-id", "idle-seconds", "ca-file"], required: ["device-port"] },
  image: { actions: ["capture"], values: ["request-file"], required: ["request-file"] }, "image-task": { positional: 1 },
  events: { flags: ["follow", "own", "text"], values: ["after", "tail", "kind", "since", "limit", "application", "lease", "request", "host", "machine"] },
  usage: { flags: ["own"], values: ["from", "to", "last", "group-by", "format", "application"] },
  alerts: { actions: ["list", "add", "remove", "test", "deliveries"], defaultAction: "list" },
  doctor: { flags: ["json"] },
};
const subSchemas: Record<string, Schema> = {
  "capture-recovery:clear": { positional: 2 },
  "maintenance:begin": { positional: 1, values: ["id", "reason"] },
  "maintenance:status": { positional: 1 },
  "maintenance:resume": { positional: 2, values: ["request-id"] },
  "runtimes:show": { positional: 1 }, "runtimes:list": { positional: 1, values: ["platform", "request-id"], required: ["platform"] },
  "runtimes:install": { positional: 1, flags: ["accept-android-licenses"], values: ["platform", "identifier", "timeout-seconds", "request-id"], required: ["platform", "identifier", "request-id"] },
  "runtimes:remove": { positional: 1, values: ["platform", "identifier", "timeout-seconds", "request-id"], required: ["platform", "identifier", "request-id"] },
  "upkeep:status": { positional: 1, values: ["idle-stop-seconds"] }, "upkeep:inspect": { positional: 1, values: ["request-id"] },
  "upkeep:purge": { positional: 1, values: ["inspection", "entry", "request-id"], required: ["inspection", "entry", "request-id"] },
  "users:list": {}, "users:create": { values: ["username", "role", "request-id"], required: ["username", "request-id"] },
  "users:update": { positional: 1, values: ["role", "status"] },
  "users:invite": { positional: 1, values: ["dashboard-url", "output-file"], required: ["dashboard-url", "output-file"] },
  "users:reset-password": { positional: 1, values: ["dashboard-url", "output-file"], required: ["dashboard-url", "output-file"] },
  "users:revoke-invite": { positional: 1 },
  "tokens:list": {}, "tokens:create": { values: ["name", "scope", "expires-in", "request-id", "output-file"], required: ["name", "scope", "request-id", "output-file"] },
  "tokens:revoke": { positional: 1 },
  "connection-setups:create": { values: ["config", "id", "output-file"], required: ["config", "id", "output-file"] },
  "connection-setups:list": {}, "connection-setups:revoke": { positional: 1 },
  "leases:acquire": { values: ["request-file"], required: ["request-file"] }, "leases:templates": {}, "leases:list": { values: ["after"] },
  "warm-pool:list": {}, "warm-pool:show": { positional: 1 }, "warm-pool:set": { positional: 1, values: ["request-file"], required: ["request-file"] },
  "baseline:show": { positional: 1 }, "baseline:save": { positional: 1, values: ["name", "revision", "request-id"], required: ["name", "revision", "request-id"] },
  "baseline:remove": { positional: 1, values: ["request-id"], required: ["request-id"] },
  "requests:list": { values: ["after"] }, "requests:show": { positional: 1 }, "requests:cancel": { positional: 1 },
  "requests:submit": { values: ["request-file"], required: ["request-file"] },
  "lease:hold": { flags: ["detach"], values: ["template", "revision", "arch", "ttl", "name", "priority", "wait", "request-id", "source-file", "lease-key-file", "bind-pid", "ca-file"], required: ["template"] },
  "lease:device": { positional: 2, values: ["lease-key-file", "request-id", "arguments-file", "request-file", "member", "wait", "output", "ca-file"] },
  "lease:operation": { positional: 2, values: ["lease-key-file", "wait", "output", "ca-file"] },
  "lease:install": { positional: 2, flags: ["keep-upload"], values: ["lease-key-file", "request-id", "install-id", "member", "wait", "ca-file"] },
  "apps:list": {}, "apps:create": { values: ["request-file", "output-file"], required: ["request-file", "output-file"] },
  "apps:credential": { positional: 1, values: ["output-file"], required: ["output-file"] }, "apps:revoke": { positional: 1 },
  "alerts:list": {}, "alerts:deliveries": { values: ["destination", "state"] }, "alerts:remove": { positional: 1 }, "alerts:test": { positional: 1, values: ["request-id"] },
  "alerts:add": { values: ["request-id", "name", "type", "url-file", "secret-file", "kind"], required: ["request-id", "name", "type", "url-file"] },
};

/** Strict, command-specific parsing. Global flags retain their original before-command position. */
export function parseCli(argv: string[], env: NodeJS.ProcessEnv = process.env): CliArguments {
  const rootOptions: NonNullable<ParseArgsConfig["options"]> = {
    url: { type: "string" }, "token-file": { type: "string" }, "allow-http": { type: "boolean" },
  };
  let boundary = 0;
  while (boundary < argv.length && argv[boundary]!.startsWith("--")) {
    const arg = argv[boundary]!;
    const name = arg.slice(2).split("=", 1)[0]!;
    if (!(name in rootOptions)) throw new CliError(`Unknown global option --${name}.`);
    boundary += rootOptions[name]!.type === "string" && !arg.includes("=") ? 2 : 1;
  }
  const globals = parseArgs({ args: argv.slice(0, boundary), options: rootOptions, strict: true });
  const command = argv[boundary]; const initial = command ? schemas[command] : undefined;
  if (!command || !initial) throw new CliError("Supply a known command; use --help for available commands.");
  let tail = argv.slice(boundary + 1); let action = "";
  if (initial.actions) {
    if (tail[0] && !tail[0].startsWith("-")) action = tail.shift()!;
    else action = initial.defaultAction ?? "";
    if (!initial.actions.includes(action)) throw new CliError(`Supply a valid ${command} action: ${initial.actions.join(", ")}.`);
  }
  if (command === "lease") {
    // `lease hold` names no lease; the lease-key actions follow the lease UUID. Other lease actions keep their trailing position.
    if (tail[0] === "hold") { action = "hold"; tail = tail.slice(1); }
    else if (tail[0] && !tail[0].startsWith("-") && ["device", "operation", "install"].includes(tail[1] ?? "")) { action = tail[1]!; tail = [tail[0], ...tail.slice(2)]; }
  }
  const schema = subSchemas[`${command}:${action}`] ?? initial;
  const options: NonNullable<ParseArgsConfig["options"]> = {};
  for (const name of schema.flags ?? []) options[name] = { type: "boolean" };
  for (const name of schema.values ?? []) options[name] = { type: "string", ...(name === "scope" || name === "entry" || name === "kind" ? { multiple: true } : {}) };
  const result = parseArgs({ args: tail, options, allowPositionals: true, strict: true });
  if (command === "lease" && !action && result.positionals.length === 2) {
    action = result.positionals.pop()!;
    if (!["renew", "release", "credential"].includes(action)) throw new CliError("Lease action must be renew, release or credential.");
  }
  // A saved request file already names the device action.
  const expected = command === "lease" && action === "device" && result.values["request-file"] !== undefined ? 1 : schema.positional ?? 0;
  if (result.positionals.length !== expected) throw new CliError(`Invalid arguments for ${command}${action ? " " + action : ""}.`);
  for (const key of schema.required ?? []) if (!result.values[key]) throw new CliError(`Supply --${key}.`);
  for (const [key, choices] of Object.entries({ role: ["admin", "user"], status: ["active", "pending", "disabled"], arch: ["amd64", "arm64"], platform: ["android", "ios"], loss: ["host", "store"] })) {
    const value = result.values[key]; if (typeof value === "string" && !choices.includes(value)) throw new CliError(`Invalid --${key}.`);
  }
  if (Array.isArray(result.values.scope) && result.values.scope.some(scope => typeof scope !== "string" || !["machines:read", "machines:write", "machines:access", "admin"].includes(scope))) throw new CliError("Invalid --scope.");
  if (command === "host" && Number(Boolean(result.values.config)) + Number(Boolean(result.values["setup-file"])) !== 1) throw new CliError("Supply exactly one of --config and --setup-file.");
  if (command === "host" && result.values.url && globals.values.url) throw new CliError("Supply --url once.");
  if (command === "host" && result.values.check && result.values.inventory) throw new CliError("Choose either --check or --inventory.");
  const tokenFile = globals.values["token-file"] ?? env.CANAVERAL_TOKEN_FILE;
  return { command, action, positionals: result.positionals, options: result.values as CliArguments["options"],
    url: typeof result.values.url === "string" ? result.values.url : typeof globals.values.url === "string" ? globals.values.url : env.CANAVERAL_URL ?? "http://127.0.0.1:8765", allowHttp: globals.values["allow-http"] === true || env.CANAVERAL_ALLOW_HTTP === "1",
    ...(typeof tokenFile === "string" ? { tokenFile } : {}) };
}
function numberOption(args: CliArguments, name: string, fallback?: number, minimum = 1, maximum = 1_048_576): number {
  const text = option(args, name, fallback === undefined ? undefined : String(fallback));
  const value = Number(text);
  if (!/^-?\d+$/.test(text) || !Number.isSafeInteger(value) || value < minimum || value > maximum) throw new CliError(`Invalid --${name}.`);
  return value;
}
async function readBounded(path: string, maximum: number): Promise<Buffer> {
  if (path === "-") {
    const chunks: Buffer[] = []; let count = 0;
    for await (const chunk of process.stdin) {
      const data = Buffer.isBuffer(chunk) ? chunk : Buffer.from(String(chunk)); count += data.length;
      if (count > maximum) throw new CliError("Input file exceeds the command's size limit."); chunks.push(data);
    }
    return Buffer.concat(chunks);
  }
  const file = await fs.open(expandPath(path), constants.O_RDONLY | (constants.O_NONBLOCK ?? 0));
  try {
    const info = await file.stat();
    if (!info.isFile()) throw new CliError("Input must be a regular file.");
    // Size the buffer from the file, not the limit; one byte more detects growth past the limit.
    const data = Buffer.alloc(Math.min(info.size, maximum) + 1); let size = 0;
    while (size < data.length) { const read = await file.read(data, size, data.length - size, null); if (!read.bytesRead) break; size += read.bytesRead; }
    if (size > maximum) throw new CliError("Input file exceeds the command's size limit.");
    if (size > info.size) throw new CliError("Input file changed while it was being read."); return data.subarray(0, size);
  } finally { await file.close(); }
}
async function jsonFile(path: string, maximum = 1_048_576): Promise<Record<string, unknown>> {
  try { return record(JSON.parse(new TextDecoder("utf-8", { fatal: true }).decode(await readBounded(path, maximum))) as unknown); }
  catch (error) { if (error instanceof CliError) throw error; throw new CliError("Invalid UTF-8 JSON input file."); }
}
export interface CliService { close(): Promise<void> | void }
export interface HostOptions {
  config: Record<string, unknown>; configDirectory: string; stateDirectory: string; configFile?: string;
  controllerUrl: string; enrollmentToken?: string; allowHttp: boolean; caFile?: string;
  signal: AbortSignal; inventory?: boolean; standalone?: true;
}
/** Host/dashboard ports can be injected by portable fixtures; production imports their TypeScript modules. */
export interface CliRuntime {
  controller(config: Record<string, unknown>): Promise<CliService>;
  dashboard(options: Record<string, unknown>): Promise<CliService>;
  host(options: HostOptions): Promise<CliService>;
  checkHost(options: HostOptions): Promise<Record<string, unknown>>;
  template(value: Record<string, unknown>): Promise<Record<string, unknown>>;
  prepareImage(value: Record<string, unknown>, cache: string): Promise<string>;
}
async function runtimeModule(name: string): Promise<Record<string, unknown>> {
  try { return await import(new URL(name, import.meta.url).href) as Record<string, unknown>; }
  catch { throw new CliError(`The ${name.replace(/^.\//, "").replace(/\.[jt]s$/, "")} runtime module is unavailable in this build.`, 503); }
}
async function exported(name: string, fn: string): Promise<(...args: never[]) => unknown> {
  const module = await runtimeModule(name);
  if (typeof module[fn] !== "function") throw new CliError(`This build does not expose ${fn}; native execution remains unavailable.`, 503);
  return module[fn] as (...args: never[]) => unknown;
}
// Keep extension selection compatible with source execution and compiled distribution.
const extension = import.meta.url.endsWith(".ts") ? "ts" : "js";
const defaults: CliRuntime = {
  async controller(config) {
    const { parseControllerConfig, startController } = await import("./main.ts");
    return startController(parseControllerConfig(config));
  },
  async dashboard(options) { return await (await exported(`./dashboard.${extension}`, "startDashboard"))({ ...options, orchestratorUrl: options.controllerUrl } as never) as CliService; },
  async host(options) {
    const { loadHost } = await import("./protocol/templates.ts");
    const { startHost } = await import("./host.ts");
    const config = { ...loadHost(options.config, options.configDirectory), ...(options.standalone ? { standalone: true as const } : {}), url: options.controllerUrl, stateDir: options.stateDirectory, allowHTTP: options.allowHttp,
      ...(options.configFile ? { coldStorageConfigFile: options.configFile } : {}),
      ...(options.enrollmentToken ? { enrollmentToken: options.enrollmentToken } : {}), ...(options.caFile ? { caFile: options.caFile } : {}) };
    if (process.env.CANAVERAL_UPDATE_CANDIDATE === "1") {
      if (options.standalone) throw new CliError("Managed candidate startup requires a controller.");
      const { startManagedHost } = await import("./updates/runtime.ts");
      return startManagedHost(config);
    }
    return startHost(config, {}, options.signal);
  },
  async checkHost(options) {
    const { loadHost } = await import("./protocol/templates.ts");
    const { checkHost } = await import("./host.ts");
    return checkHost({ ...loadHost(options.config, options.configDirectory), url: options.controllerUrl, stateDir: options.stateDirectory, allowHTTP: options.allowHttp, ...(options.standalone ? { standalone: true as const } : {}), ...(options.caFile ? { caFile: options.caFile } : {}) }, {}, options.inventory);
  },
  async template(value) { const { normalizeTemplate } = await import("./protocol/templates.ts"); return normalizeTemplate(value); },
  prepareImage: prepareCachedImage,
};
export interface CliIO {
  stdout(text: string): void; stderr(text: string): void;
  client(url: string, token: string, allowHttp: boolean): RequestClient;
  password(prompt: string): Promise<string>;
  output: typeof privateOutput;
  runtime: CliRuntime;
  signal?: AbortSignal;
  /** Connection probe used by `doctor`; portable tests replace it. */
  probe?: ObservabilityIO["probe"];
  /** Pauses of `events --follow`; portable tests shorten them. */
  followTiming?: ObservabilityIO["followTiming"];
}
function signals(external?: AbortSignal): { signal: AbortSignal; dispose(): void } {
  if (external) return { signal: external, dispose() {} };
  const controller = new AbortController(); const stop = () => controller.abort();
  process.once("SIGINT", stop); process.once("SIGTERM", stop);
  return { signal: controller.signal, dispose() { process.off("SIGINT", stop); process.off("SIGTERM", stop); } };
}
async function stopped(signal: AbortSignal): Promise<void> { if (!signal.aborted) await new Promise<void>(done => signal.addEventListener("abort", () => done(), { once: true })); }
async function exists(path: string): Promise<boolean> { try { await fs.lstat(path); return true; } catch (error) { if ((error as NodeJS.ErrnoException).code === "ENOENT") return false; throw error; } }
async function initialize(directory: string): Promise<void> {
  const path = expandPath(directory); await fs.mkdir(path, { recursive: true, mode: 0o700 });
  if (await exists(join(path, "admin.token")) || await exists(join(path, "enrollment.token"))) throw new CliError("Credential files already exist; initialization will not overwrite them.");
  // Reserve both before writing so concurrent initialization cannot replace either credential.
  await privateOutput(join(path, "admin.token"), async writeAdmin => {
    await privateOutput(join(path, "enrollment.token"), async writeEnrollment => {
      await writeAdmin(randomBytes(32).toString("base64url") + "\n"); await writeEnrollment(randomBytes(32).toString("base64url") + "\n");
    });
  });
}
async function controllerConfig(args: CliArguments): Promise<Record<string, unknown>> {
  if (args.options.config) {
    if (Object.keys(args.options).some(key => key !== "config")) throw new CliError("Use --config alone; do not mix it with controller flags.");
    return jsonFile(option(args, "config"));
  }
  const statePath = resolve(expandPath(option(args, "database", "./state/orchestrator.sqlite3")));
  const admin = option(args, "admin-token-file", process.env.CANAVERAL_ADMIN_TOKEN_FILE);
  const enrollment = option(args, "enrollment-token-file", process.env.CANAVERAL_ENROLLMENT_TOKEN_FILE);
  await privateInput(admin); await privateInput(enrollment);
  let controllerId: string;
  if (args.options["controller-id"]) controllerId = uuid(option(args, "controller-id"));
  else {
    const identityFile = statePath + ".controller-id";
    if (!await exists(identityFile)) {
      if (await exists(statePath)) throw new CliError("Existing controller state requires --controller-id or an explicit --config; identity will not be guessed.");
      await fs.mkdir(dirname(statePath), { recursive: true, mode: 0o700 });
      try { await privateOutput(identityFile, async write => write(randomUUID() + "\n")); }
      catch (error) { if ((error as NodeJS.ErrnoException).code !== "EEXIST") throw error; }
    }
    controllerId = uuid((await fs.readFile(identityFile, "utf8")).trim());
  }
  const config: Record<string, unknown> = { statePath, adminTokenFile: resolve(expandPath(admin)), enrollmentTokenFile: resolve(expandPath(enrollment)), controllerId,
    listen: { host: option(args, "bind", "127.0.0.1"), port: numberOption(args, "port", 8765, 1, 65535) } };
  if (args.options["update-trust-file"]) config.updatePublicKeys = await jsonFile(option(args, "update-trust-file"));
  if (args.options["browser-gateway-config"]) config.browserGateway = await jsonFile(option(args, "browser-gateway-config"));
  if (args.options["tls-cert-file"] || args.options["tls-key-file"]) config.tls = { certFile: resolve(expandPath(option(args, "tls-cert-file"))), keyFile: resolve(expandPath(option(args, "tls-key-file"))) };
  return config;
}
async function hostOptions(args: CliArguments, signal: AbortSignal, explicitUrl: boolean): Promise<HostOptions> {
  const enrollmentFile = args.options["enrollment-token-file"] ?? process.env.CANAVERAL_ENROLLMENT_TOKEN_FILE;
  const standalone = args.options.standalone ? (await import("./host/local-api/startup.ts")).standaloneOptions(true, explicitUrl, args.options["setup-file"], enrollmentFile) : {};
  const file = resolve(expandPath(option(args, args.options["setup-file"] ? "setup-file" : "config")));
  let config = await jsonFile(file, HOST_CONFIG_BYTES); let url = args.url;
  const managed = process.env.CANAVERAL_UPDATE_CANDIDATE === "1";
  if (managed && typeof config.url === "string") url = config.url;
  if (kubernetesDeployment(args.options["setup-file"] ? record(config.config) : config) && (enrollmentFile !== undefined || args.options["setup-file"])) {
    throw new ServiceError("Kubernetes enrollment requires bootstrap/enrollment-token in host state.", 409, { code: "kubernetes_bootstrap_token_invalid" });
  }
  let enrollment = typeof enrollmentFile === "string" ? await privateInput(enrollmentFile) : undefined;
  if (args.options["setup-file"]) {
    config = await jsonFile(file, HOST_CONFIG_BYTES);
    if (config.schemaVersion !== 1 || typeof config.controllerUrl !== "string" || !config.config || !config.enrollmentToken) throw new CliError("Unsupported connection setup file.");
    url = config.controllerUrl; enrollment = String(config.enrollmentToken);
    config = record(config.config);
    // The private setup token must pass the same validation as an enrollment file.
    if (!/^[A-Za-z0-9_-]{43,128}$/.test(enrollment)) throw new CliError("Invalid setup enrollment token.");
    if (!args.options.check && !args.options.inventory && !managed) {
      const saved = join(resolve(expandPath(option(args, "state"))), "host-config.json");
      if (await exists(saved)) {
        if (canonical(await jsonFile(saved)) !== canonical(config)) throw new CliError("State directory contains a different runner config; choose another state directory.");
      } else { await fs.mkdir(dirname(saved), { recursive: true, mode: 0o700 }); await privateOutput(saved, async write => write(JSON.stringify(config) + "\n")); }
    }
  }
  if (Object.hasOwn(config, "standalone")) delete config.standalone;
  return { ...standalone, config, configDirectory: dirname(file), stateDirectory: resolve(expandPath(option(args, "state"))), controllerUrl: url, allowHttp: managed ? (args.allowHttp || config.allowHTTP === true) : args.allowHttp, signal,
    ...(!args.options["setup-file"] ? { configFile: file } : {}),
    ...(args.options.inventory ? { inventory: true } : {}),
    ...(enrollment ? { enrollmentToken: enrollment } : {}), ...(args.options["ca-file"] ? { caFile: resolve(expandPath(option(args, "ca-file"))) } : managed && typeof config.caFile === "string" ? { caFile: config.caFile } : {}) };
}
function canonical(value: unknown): string {
  if (Array.isArray(value)) return "[" + value.map(canonical).join(",") + "]";
  if (value && typeof value === "object") return "{" + Object.entries(value).sort(([a], [b]) => a.localeCompare(b)).map(([k,v]) => JSON.stringify(k) + ":" + canonical(v)).join(",") + "}";
  return JSON.stringify(value);
}
async function promoteMacHost(args: CliArguments, io: CliIO): Promise<void> {
  const { loadHost } = await import("./protocol/templates.ts");
  const { hostOffer } = await import("./host.ts");
  const { readRecord, saveRecord, StateLock, syncDirectory } = await import("./runtime-process.ts");
  if (!args.tokenFile || args.allowHttp || new URL(args.url).protocol !== "https:") throw new CliError("Supply an operator token file and an HTTPS controller origin.");
  const state = realpathSync(resolve(expandPath(option(args, "state"))));
  const file = resolve(expandPath(option(args, "config")));
  const config = loadHost(await jsonFile(file), dirname(file));
  const offer = hostOffer(config);
  if (offer.provider !== "macos" || realpathSync(String(record(record(config.runtimes).android).stateDirectory)) !== state) {
    throw new CliError("The macOS config must retain the Android runner's existing stateDirectory.");
  }
  if (await exists(join(state, "agent.lock"))) throw new CliError("A historical native lock requires offline migration.");
  const lock = new StateLock(join(state, "host-runner.sqlite"));
  try {
    const identityPath = join(state, "identity.json"), pendingPath = join(state, "macos-promotion.json");
    const identity = readRecord(identityPath);
    if (!identity || identity.orchestrator !== new URL(args.url).origin) throw new CliError("The saved identity belongs to a different controller.");
    const id = uuid(String(identity.id));
    const pending = (await exists(pendingPath)) ? readRecord(pendingPath) : undefined;
    const modelDomainId = args.options["model-domain"] ? uuid(option(args, "model-domain")) : undefined;
    const migration = pending ?? { id, offer, modelDomainId, credential: secret(identity.credential), replacementCredential: randomBytes(32).toString("base64url") };
    if (migration.id !== id || migration.modelDomainId !== modelDomainId || canonical(migration.offer) !== canonical(offer)
      || (migration.credential !== identity.credential && migration.replacementCredential !== identity.credential)) {
      throw new CliError("The saved migration request differs from this identity or offer. Resume with the original configuration.");
    }
    if (!pending) saveRecord(pendingPath, migration);
    const proof = await privateInput(args.tokenFile);
    const reply = await io.client(args.url, proof, false).request("POST", `/v1/hosts/${id}/promote-macos`, {
      offer, credential: secret(migration.credential), replacementCredential: secret(migration.replacementCredential),
      ...(modelDomainId ? { modelDomainId } : {}),
    });
    if (reply.id !== id || reply.provider !== "macos") throw new CliError("Mac host migration was not confirmed. Keep the saved request and retry it.", 502, id, "unknown");
    saveRecord(identityPath, { ...identity, credential: migration.replacementCredential });
    await fs.unlink(pendingPath);
    syncDirectory(state);
    io.stdout(JSON.stringify({ id, provider: "macos" }) + "\n");
  } finally { lock.close(); }
}
async function credentialRequest(destination: string, client: RequestClient, route: string, body: Record<string, unknown>, io: CliIO, resourceId: string, field: "credential" | "enrollmentToken" = "credential"): Promise<Record<string, unknown>> {
  let received = false;
  try {
    return await io.output(destination, async write => {
      const reply = await client.request("POST", route, body); received = true;
      const token = reply[field];
      if (reply.id !== resourceId || typeof token !== "string" || !/^[A-Za-z0-9_-]{43,128}$/.test(token)) throw new CliError("Credential exchange was not confirmed for this resource. Inspect state before an explicit rotation.", 502, typeof body.id === "string" ? body.id : undefined, "unknown");
      await write(token + "\n"); return reply;
    });
  } catch (error) {
    if (received && !(error instanceof CliError)) throw new CliError("Credential file could not be saved after issuance. Inspect the resource before an explicit rotation; no automatic retry.", 503, typeof body.id === "string" ? body.id : undefined, "unknown");
    throw error;
  }
}
const coldCommands = {
  park: "park", restore: "restore", "delete-parked": "delete", "park-abort": "park-abort",
  "restore-abort": "restore-abort", "abandon-parked": "abandon", "cold-storage-request": "requests",
} as const;

async function coldStorageCommand(client: RequestClient, args: CliArguments): Promise<Record<string, unknown>> {
  const action = coldCommands[args.command as keyof typeof coldCommands];
  const machine = uuid(positional(args)), id = uuid(option(args, "request-id"));
  const body: Record<string, unknown> = { id };
  if (action === "park-abort" || action === "restore-abort") body.operationId = uuid(option(args, "operation-id"));
  if (action === "abandon") {
    const confirmation = uuid(option(args, "confirm-machine-id"));
    if (confirmation !== machine) throw new CliError("--confirm-machine-id must match the target machine.");
    body.confirmMachineId = confirmation;
    body.loss = option(args, "loss");
  }
  const unsupported = () => new CliError("Cold storage is unavailable on this controller (capability_unsupported).", 409);
  let discovery: Record<string, unknown>;
  try { discovery = await client.request("GET", "/v1/cold-storage"); }
  catch (error) {
    if ((error instanceof CliError || error instanceof ServiceError) && error.status === 404) throw unsupported();
    throw error;
  }
  try { parseColdDiscovery(discovery); } catch { throw unsupported(); }
  const route = `/v1/machines/${machine}/cold-storage/${action}`;
  return action === "requests" ? client.request("GET", `${route}/${id}`) : client.request("POST", route, body);
}

const deviceActions = ["screenshot", "hierarchy", "apps", "logs", "tap", "swipe", "text", "key", "install", "install-uploaded", "inspect-install", "uninstall", "launch", "terminate", "open-url", "location", "push", "pull", "shell", "permission", "rotate", "accessibility", "accessibility-action", "list-files", "shell-open", "shell-read", "shell-write", "shell-resize", "shell-close"];
async function handleRemote(args: CliArguments, io: CliIO): Promise<void> {
  const client = io.client(args.url, await credential(args), args.allowHttp);
  let result: Record<string, unknown>;
  if (["hosts", "machines", "templates", "models", "jobs", "images", "image-tasks", "baselines"].includes(args.command)) result = await client.request("GET", "/v1/" + args.command);
  else if (Object.hasOwn(coldCommands, args.command)) result = await coldStorageCommand(client, args);
  else if (args.command === "connection-setups") {
    const route = "/v1/connection-setups";
    if (args.action === "list") result = await client.request("GET", route);
    else if (args.action === "revoke") result = await client.request("POST", `${route}/${uuid(positional(args))}/revoke`, {});
    else {
      const { hostProvider, resources, text } = await import("./protocol/templates.ts");
      const config = await jsonFile(option(args, "config"), HOST_CONFIG_BYTES);
      const id = uuid(option(args, "id")), destination = option(args, "output-file");
      const spec = { id, name: text(config.name, "connection name"), provider: hostProvider(config.provider), capacity: resources(config.capacity) };
      result = await credentialRequest(destination, client, route, spec, io, id, "enrollmentToken");
      result = { ...metadata(result), credentialFile: expandPath(destination) };
    }
  }
  else if (args.command === "warm-pool") {
    if (args.action === "list") result = await client.request("GET", "/v1/warm-pool");
    else {
      const route = `/v1/hosts/${uuid(positional(args))}/warm-pool`;
      // The file holds the host's complete targets: {"targets":[{templateId,templateRevision,arch,count,maxAgeSeconds?}],"headroom":{cpu,memoryMiB,diskGiB}}.
      result = args.action === "set" ? await client.request("POST", route, await jsonFile(option(args, "request-file"))) : await client.request("GET", route);
    }
  } else if (args.command === "baseline") {
    const target = uuid(positional(args));
    if (args.action === "show") result = await client.request("GET", `/v1/baselines/${target}`);
    else if (args.action === "save") result = await client.request("POST", `/v1/machines/${target}/baselines`, { id: uuid(option(args, "request-id")), name: option(args, "name"), revision: option(args, "revision") });
    else result = await client.request("POST", `/v1/baselines/${target}/remove`, { id: uuid(option(args, "request-id")) });
  }
  else if (["machine", "job", "image-task"].includes(args.command)) result = await client.request("GET", `/v1/${{ machine: "machines", job: "jobs", "image-task": "image-tasks" }[args.command]}/${uuid(positional(args))}`);
  else if (args.command === "cancel-job") result = await client.request("POST", `/v1/jobs/${uuid(positional(args))}/cancel`, {});
  else if (args.command === "create") {
    const resources: Record<string, number> = {};
    for (const [flag, key] of [["cpu", "cpu"], ["memory-mib", "memoryMiB"], ["disk-gib", "diskGiB"]]) if (args.options[flag!]) resources[key!] = numberOption(args, flag!);
    const body: Record<string, unknown> = { id: uuid(option(args, "request-id")), name: positional(args), templateId: option(args, "template"), resources };
    for (const [flag, key] of [["template-revision", "templateRevision"], ["arch", "arch"], ["host-id", "hostId"]]) if (args.options[flag!]) body[key!] = flag === "host-id" ? uuid(option(args, flag)) : option(args, flag!);
    result = await client.request("POST", "/v1/machines", body);
  } else if (args.command === "generate") {
    const prompt = new TextDecoder("utf-8", { fatal: true }).decode(await readBounded(option(args, "prompt-file"), 65536));
    const body: Record<string, unknown> = { id: uuid(option(args, "request-id")), model: option(args, "model"), prompt, maxTokens: numberOption(args, "max-tokens", 600) };
    if (args.options.digest) body.digest = option(args, "digest"); if (args.options["host-id"]) body.hostId = uuid(option(args, "host-id"));
    result = await client.request("POST", "/v1/jobs", body);
  } else if (args.command === 'app-upload') {
    const { uploadAppArtifactFile } = await import('./sdk/app-artifacts.ts');
    const format = option(args, 'format');
    if (format !== 'apk' && format !== 'ios-app-tar') throw new CliError('Use apk or ios-app-tar.');
    result = { ...await uploadAppArtifactFile(client, { machineId: uuid(positional(args)), file: expandPath(positional(args, 1)), id: uuid(option(args, 'request-id')), format }) };
  } else if (args.command === 'app-artifact') {
    const path = `/v1/app-artifacts/${uuid(positional(args))}`;
    result = args.options.delete ? await client.request('POST', path + '/delete', {}) : await client.request('GET', path);
  } else if (args.command === "device") {
    const action = positional(args, 1); if (!deviceActions.includes(action)) throw new CliError("Unsupported device action.");
    const { operationRequest } = await import("./protocol/device-operations.ts");
    const validated = operationRequest({ id: uuid(option(args, "request-id")), action, arguments: args.options["arguments-file"] ? await jsonFile(option(args, "arguments-file")) : {} });
    const body = { id: validated.id, action: validated.action, arguments: validated.arguments };
    result = await client.request("POST", `/v1/machines/${uuid(positional(args))}/operations`, body);
  } else if (args.command === "operation" && args.options["resolve-file"]) {
    if (args.options.output) throw new CliError("Use --output or --resolve-file, not both.");
    result = await client.request("POST", `/v1/operations/${uuid(positional(args))}/resolve`, await jsonFile(option(args, "resolve-file")));
  } else if (args.command === "operation") {
    result = await client.request("GET", `/v1/operations/${uuid(positional(args))}`);
    if (args.options.output) {
      const binary = record(result.result);
      if (result.state !== "succeeded" || typeof binary.data !== "string") throw new CliError("Operation has no successful binary result to save.");
      if (!/^(?:[A-Za-z0-9+/]{4})*(?:[A-Za-z0-9+/]{2}==|[A-Za-z0-9+/]{3}=)?$/.test(binary.data)) throw new CliError("Operation binary result is not valid base64.", 502);
      const data = Buffer.from(binary.data, "base64");
      if (data.toString("base64") !== binary.data) throw new CliError("Operation binary result is not canonical base64.", 502);
      await io.output(option(args, "output"), async write => write(data)); result.result = { output: option(args, "output"), mediaType: binary.mediaType };
    }
  } else if (["start", "stop"].includes(args.command)) result = await client.request("POST", `/v1/machines/${uuid(positional(args))}/desired`, { state: args.command === "start" ? "running" : "stopped" });
  else if (["drain", "accept"].includes(args.command)) result = await client.request("POST", `/v1/hosts/${uuid(positional(args))}/accepting`, { enabled: args.command === "accept" });
  else if (args.command === "capture-recovery") {
    result = await client.request("POST", `/v1/hosts/${uuid(positional(args))}/capture-recovery/clear`,
      { recoveryId: uuid(positional(args, 1)) });
  }
  else if (args.command === "maintenance") {
    const path = `/v1/hosts/${uuid(positional(args))}/maintenance`;
    if (args.action === "status") {
      const status = await client.request("GET", path, undefined, true);
      io.stdout(JSON.stringify(status === null ? null : metadata(status), null, 2) + "\n");
      return;
    }
    if (args.action === "begin") {
      const id = args.options.id === undefined ? randomUUID() : uuid(option(args, "id"));
      if (args.options.id === undefined) io.stderr(`Maintenance UUID ${id}\n`);
      result = await client.request("POST", path, { id, ...(args.options.reason === undefined ? {} : { reason: args.options.reason }) });
    } else {
      const drain = uuid(positional(args, 1)), requestId = args.options["request-id"] === undefined ? randomUUID() : uuid(option(args, "request-id"));
      if (args.options["request-id"] === undefined) io.stderr(`Resume request UUID ${requestId}\n`);
      result = await client.request("POST", `${path}/${drain}/resume`, { requestId });
    }
  }
  else if (args.command === "host-operation" && args.options["resolve-file"]) {
    // {id, decision, reason}: the mutation UUID, "inspected" or "abandoned", and why.
    const body = await jsonFile(option(args, "resolve-file")); body.id = uuid(String(body.id));
    result = await client.request("POST", `/v1/host-operations/${uuid(positional(args))}/resolve`, body);
  } else if (args.command === "host-operation") result = await client.request("GET", `/v1/host-operations/${uuid(positional(args))}`);
  else if (args.command === "runtimes" || args.command === "upkeep") {
    const host = `/v1/hosts/${uuid(positional(args))}`;
    // A read may take a generated UUID; a change must name one the operator has saved.
    const operation = (kind: string, values: Record<string, unknown>): Promise<Record<string, unknown>> => {
      const id = args.options["request-id"] === undefined ? randomUUID() : uuid(option(args, "request-id"));
      if (args.options["request-id"] === undefined) io.stderr(`Operation UUID ${id}\n`);
      return client.request("POST", host + "/operations", { id, kind, arguments: values });
    };
    const timeout = (): Record<string, number> => args.options["timeout-seconds"] === undefined ? {} : { timeoutSeconds: numberOption(args, "timeout-seconds", undefined, 60, 14_400) };
    if (args.command === "runtimes" && args.action === "show") result = await client.request("GET", host + "/runtimes");
    else if (args.command === "upkeep" && args.action === "status") result = await client.request("GET", host + "/upkeep" + (args.options["idle-stop-seconds"] === undefined ? "" : "?idleStopSeconds=" + numberOption(args, "idle-stop-seconds", undefined, 300, 2_592_000)));
    else if (args.command === "upkeep" && args.action === "inspect") result = await operation("storage-inspect", {});
    else if (args.command === "upkeep") result = await operation("storage-purge", { inspection: uuid(option(args, "inspection")), entries: args.options.entry });
    else if (args.action === "list") result = await operation("runtime-list", { platform: option(args, "platform") });
    else result = await operation(args.action === "install" ? "runtime-install" : "runtime-remove", { platform: option(args, "platform"), identifier: option(args, "identifier"), ...timeout(),
      // The acknowledgement is sent only when the operator typed it for this request.
      ...(args.action === "install" && args.options["accept-android-licenses"] === true ? { acceptLicenses: true } : {}) });
  }
  else if (args.command === "image") {
    const body = await jsonFile(option(args, "request-file")); body.id = uuid(String(body.id));
    result = await client.request("POST", "/v1/images/captures", body);
  } else if (args.command === "leases") {
    if (args.action === "templates") result = await client.request("GET", "/v1/environments/templates");
    else if (args.action === "acquire") { const body = await jsonFile(option(args, "request-file")); body.id = uuid(String(body.id)); result = await client.request("POST", "/v1/leases", body); }
    else result = await client.request("GET", "/v1/leases" + (args.options.after ? "?after=" + encodeURIComponent(option(args, "after")) : ""));
  }
  else if (args.command === "requests") {
    if (args.action === "submit") { const body = await jsonFile(option(args, "request-file")); body.id = uuid(String(body.id)); result = await client.request("POST", "/v1/requests", body); }
    else if (args.action === "show") result = await client.request("GET", `/v1/requests/${uuid(positional(args))}`);
    // Withdraws waiting intent, or releases the lease of an admitted request. Safe to repeat.
    else if (args.action === "cancel") result = await client.request("POST", `/v1/requests/${uuid(positional(args))}/cancel`, {});
    else result = await client.request("GET", "/v1/requests" + (args.options.after ? "?after=" + uuid(option(args, "after")) : ""));
  }
  else if (args.command === "lease") {
    const route = `/v1/leases/${uuid(positional(args))}`;
    if (!args.action) result = await client.request("GET", route);
    else if (args.action === "credential") {
      const destination = option(args, "output-file");
      result = await credentialRequest(destination, client, route + "/credential", {}, io, uuid(positional(args)));
      result = { ...metadata(result), credentialFile: expandPath(destination) };
    } else {
      const body = await jsonFile(option(args, "request-file")); body.id = uuid(String(body.id));
      result = await client.request("POST", route + "/" + args.action, body);
    }
  } else if (args.command === "apps") {
    if (args.action === "list") result = await client.request("GET", "/v1/consumers");
    else if (args.action === "revoke") result = await client.request("POST", `/v1/consumers/${uuid(positional(args))}/revoke`, {});
    else {
      const body = args.action === "credential" ? {} : args.options["request-file"] ? await jsonFile(option(args, "request-file")) : { id: uuid(option(args, "request-id")), name: option(args, "name") };
      if (args.action === "create") body.id = uuid(String(body.id));
      const route = args.action === "create" ? "/v1/consumers" : `/v1/consumers/${uuid(positional(args))}/credential`;
      const destination = option(args, "output-file");
      result = await credentialRequest(destination, client, route, body, io, args.action === "create" ? String(body.id) : uuid(positional(args)));
      result = { ...metadata(result), credentialFile: expandPath(destination) };
    }
  } else throw new CliError("Unsupported command.");
  io.stdout(JSON.stringify(metadata(result), null, 2) + "\n");
}

async function daemonRuntimes(argv: string[], io: CliIO): Promise<number> {
  const { backendIds, isModel, mutateRuntime, runtimeInventory, runtimeTable, version } = await import("./host-runtimes/index.ts");
  const { values, positionals } = parseArgs({ args: argv, allowPositionals: true, options: {
    config: { type: "string" }, state: { type: "string" }, version: { type: "string" },
    "dry-run": { type: "boolean" }, json: { type: "boolean" },
  } });
  const [action, backend] = positionals;
  if (!values.config || !values.state) throw new CliError("Specify --config FILE and --state DIR.");
  const inventory = action === "list" || action === "status";
  if (inventory) {
    if (positionals.length !== 1 || values.version !== undefined || values["dry-run"]) throw new CliError("Use runtimes list or status with --config, --state and optional --json.");
    const config = await jsonFile(resolve(expandPath(values.config)), HOST_CONFIG_BYTES);
    const backends = await runtimeInventory(config);
    io.stdout(values.json ? JSON.stringify(backends, null, 2) + "\n" : runtimeTable(backends));
    return 0;
  }
  const id = backendIds.find(value => value === backend);
  if ((action !== "install" && action !== "verify" && action !== "remove") || positionals.length !== 2 || !id) {
    throw new CliError("Use runtimes install, verify or remove with a known backend.");
  }
  const managed = isModel(id);
  if ((values.version !== undefined && (action !== "remove" || !version(values.version)))
    || (managed && action === "remove" && !values.version) || (values["dry-run"] && action === "verify")) {
    throw new CliError("Model runtime removal requires --version. Only install and remove accept --dry-run.");
  }
  const config = await jsonFile(resolve(expandPath(values.config)), HOST_CONFIG_BYTES);
  const report = await mutateRuntime(config, action, id, values["dry-run"] === true, values.version);
  if (values.json) io.stdout(JSON.stringify(report, null, 2) + "\n");
  else {
    io.stdout(runtimeTable(report.backends));
    if (report.plan) io.stdout(`Planned download: ${report.plan.downloadBytes} bytes\n`);
    if (report.result) io.stdout(`Outcome: ${report.result.state}${report.result.code ? " (" + report.result.code + ")" : ""}\n`);
  }
  return report.result?.state === "succeeded" ? 0 : 1;
}

/** Execute without exiting the embedding process. Returns a conventional exit status. */
export async function main(argv = process.argv.slice(2), overrides: Partial<CliIO> = {}, program: "canaveral" | "canaverald" = "canaveral"): Promise<number> {
  const daemon = program === "canaverald";
  // The stable launcher has a fixed bootstrap argv; ordinary CLI parsing is unchanged.
  if (!daemon && process.env.CANAVERAL_UPDATE_CANDIDATE === "1" && argv.length === 4 && argv[0] === "--config" && argv[2] === "--state") argv = ["host", ...argv];
  const io: CliIO = { stdout: text => { process.stdout.write(text); }, stderr: text => { process.stderr.write(text); },
    client: (url, token, allowHttp) => new CliClient(url, token, allowHttp), password: promptPassword, output: privateOutput, runtime: defaults, ...overrides };
  try {
    let boundary = 0;
    while (boundary < argv.length) {
      const arg = argv[boundary]!;
      const flag = arg.split("=", 1)[0];
      if (flag === "--allow-http") boundary++;
      else if (flag === "--url" || flag === "--token-file") boundary += arg.includes("=") ? 1 : 2;
      else break;
    }
    if (daemon && boundary === 0 && argv[0] === "local-api" && !argv.includes("--help") && !argv.includes("-h")) {
      const { credentialCommand } = await import("./host/local-api/cli.ts");
      return await credentialCommand(argv.slice(1), io.stdout);
    }
    if (daemon && argv[boundary] === "runtimes" && !argv.includes("--help") && !argv.includes("-h")) {
      return await daemonRuntimes(argv.slice(boundary + 1), io);
    }
    if (daemon) argv = [...argv.slice(0, boundary), "host", ...argv.slice(boundary)];
    if (argv[boundary] === "updates") {
      const { updateMain } = await import("./updates/cli.ts");
      return updateMain([...argv.slice(0, boundary), ...argv.slice(boundary + 1)], { stdout: io.stdout, stderr: io.stderr });
    }
    if (argv[boundary] === "install") {
      const { installMain } = await import("./updates/install-cli.ts");
      return installMain([...argv.slice(0, boundary), ...argv.slice(boundary + 1)], { stdout: io.stdout, stderr: io.stderr });
    }
    if (argv.includes("--help") || argv.includes("-h")) { io.stdout(daemon ? DAEMON_HELP : HELP); return 0; }
    const args = parseCli(argv);
    if (args.command === "init") { await initialize(positional(args)); io.stdout("Created private credential files in " + positional(args) + "\n"); return 0; }
    if (args.command === "promote-macos") { await promoteMacHost(args, io); return 0; }
    if (args.command === "tunnel") {
      const lifecycle = signals(io.signal);
      try { const { runTunnel } = await import("./tunnel-cli.ts"); return await runTunnel(args, io, lifecycle.signal); }
      finally { lifecycle.dispose(); }
    }
    if (["serve", "dashboard", "host", "local"].includes(args.command)) {
      const lifecycle = signals(io.signal); let service: CliService | undefined;
      let listening = args.command !== "host";
      try {
        if (args.command === "local") { const { runLocal } = await import("./local.ts"); await runLocal(args, io, lifecycle.signal); return 0; }
        if (args.command === "serve") service = await io.runtime.controller(await controllerConfig(args));
        else if (args.command === "dashboard") {
          let bootstrap = args.options["bootstrap-token-file"] ?? process.env.CANAVERAL_ADMIN_TOKEN_FILE;
          if (!bootstrap && await exists("./secrets/admin.token")) bootstrap = "./secrets/admin.token";
          service = await io.runtime.dashboard({ listen: { host: option(args, "bind", "127.0.0.1"), port: numberOption(args, "port", 8766, 1, 65535) }, controllerUrl: args.url,
            allowHttp: args.allowHttp, ...(typeof bootstrap === "string" ? { bootstrapToken: await privateInput(bootstrap) } : {}) });
        } else {
          const options = await hostOptions(args, lifecycle.signal, argv.some(arg => arg === "--url" || arg.startsWith("--url=")));
          if (args.options.check || args.options.inventory) { const report = await io.runtime.checkHost(options); io.stdout(JSON.stringify(metadata(report), null, 2) + "\n"); return report.status === "failed" ? 1 : 0; }
          service = await io.runtime.host(options);
          listening = options.standalone === true || options.config.localApi !== undefined;
        }
        io.stdout(JSON.stringify({ service: daemon ? program : args.command, listening }) + "\n");
        await stopped(lifecycle.signal);
      } finally { try { await service?.close(); } finally { lifecycle.dispose(); } }
      return 0;
    }
    if (args.command === "template") {
      const value = await jsonFile(positional(args)); const result = await io.runtime.template(value);
      if (args.action === "prepare") { if (!value.source) throw new CliError("This template has no base image source to cache."); result.image = await io.runtime.prepareImage(record(value.source), option(args, "cache", "./state/images")); }
      io.stdout(JSON.stringify(result, null, 2) + "\n"); return 0;
    }
    if (OBSERVABILITY_COMMANDS.includes(args.command)) return await handleObservability(args, { stdout: io.stdout, stderr: io.stderr, client: io.client, ...(io.signal ? { signal: io.signal } : {}), ...(io.probe ? { probe: io.probe } : {}), ...(io.followTiming ? { followTiming: io.followTiming } : {}) });
    if (["mcp", "instructions", "setup"].includes(args.command) || (args.command === "lease" && ["hold", "device", "operation", "install"].includes(args.action))) {
      const { agentCommand } = await import("./agent-cli.ts");
      return await agentCommand(args, io, { jsonFile, number: numberOption });
    }
    const account: AccountContext = { client: token => io.client(args.url, token, args.allowHttp), password: io.password, output: io.output, print: value => io.stdout(JSON.stringify(value, null, 2) + "\n") };
    if (!await handleAccount(args, account)) await handleRemote(args, io);
    return 0;
  } catch (error) {
    if (error instanceof CliError) {
      io.stderr(program + ": " + error.message + (error.outcome ? " outcome=unknown; no automatic retry." : "") + (error.requestId ? " requestId=" + error.requestId : "") + "\n");
    } else if (error instanceof ServiceError && error.code.startsWith("kubernetes_")) io.stderr(`${program}: ${error.code}: ${error.message}\n`);
    else if (error instanceof ServiceError) io.stderr(`${program}: Command refused (HTTP ${error.status}, ${error.code.replace(/[^A-Za-z0-9_-]/g, "").slice(0, 80)}). Inspect configuration or state before retrying.${error.outcome ? " outcome=unknown; no automatic retry." : ""}\n`);
    else if (error instanceof Error && error.name.startsWith("ERR_PARSE_ARGS")) io.stderr(program + ": Invalid command arguments.\n");
    else if ((error as NodeJS.ErrnoException)?.code) io.stderr(program + ": Local file or command input failed (" + String((error as NodeJS.ErrnoException).code).replace(/[^A-Z0-9_]/g, "").slice(0, 60) + ").\n");
    else io.stderr(program + ": Command failed. Inspect state before retrying; no credentials were printed.\n");
    return 1;
  }
}
if (process.argv[1] && import.meta.url === pathToFileURL(realpathSync(process.argv[1])).href) process.exitCode = await main();

/** Use the shared guarded image cache, including uncertain-publication recovery. */
export async function prepareCachedImage(value: Record<string, unknown>, directory: string): Promise<string> {
  const { prepareImage } = await import("./host/images.ts");
  return prepareImage(value, resolve(expandPath(directory)));
}
