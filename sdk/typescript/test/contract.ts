import { readFileSync } from "node:fs";
import { URL as FileURL } from "node:url";
import { Ajv2020 } from "ajv/dist/2020.js";
import addFormats from "ajv-formats";
import { parse } from "yaml";

interface Schema { $ref?: string; type?: string }

// Query parameters arrive as text. Arrays use OpenAPI's default form style
// without explode, so they are one comma-separated value.
function parameterValue(schema: Schema, value: string): unknown {
  if (schema.type === "integer") return Number(value);
  if (schema.type === "boolean") return value === "true" ? true : value === "false" ? false : value;
  if (schema.type === "array") return value.split(",");
  return value;
}
interface Parameter {
  $ref?: string;
  name: string;
  in: "header" | "query" | "path";
  required?: boolean;
  schema: Schema;
}
interface Content { schema: Schema }
interface ResponseDoc {
  $ref?: string;
  content?: Record<string, Content>;
  headers?: Record<string, { schema: Schema }>;
}
interface OperationDoc {
  operationId: string;
  "x-websocket-refusals"?: Record<string, string>;
  parameters?: Parameter[];
  requestBody?: { required?: boolean; content: Record<string, Content> };
  responses: Record<string, ResponseDoc>;
}
type HttpMethod = "get" | "post" | "put" | "patch" | "delete";
type Path = { parameters?: Parameter[] } & Partial<Record<HttpMethod, OperationDoc>>;
interface Contract {
  paths: Record<string, Path>;
  components: { schemas: Record<string, Schema>; responses: Record<string, ResponseDoc>; parameters: Record<string, Parameter> };
}

export const contract: Contract = parse(readFileSync(new FileURL("../../../api/openapi.yaml", import.meta.url), "utf8"));
const schemaId = "urn:canaveral:openapi";
const ajv = new Ajv2020({ strict: false, allErrors: true });
addFormats.default(ajv);
ajv.addSchema({ $id: schemaId, components: { schemas: contract.components.schemas } });
const types = new WeakMap<Schema, ReturnType<typeof ajv.compile>>();

function validate(schema: Schema, data: unknown, label: string) {
  let validator = types.get(schema);
  if (!validator) {
    // All schema references are local to the OpenAPI components.
    const absolute = JSON.parse(JSON.stringify(schema).replaceAll('"#/components/', `"${schemaId}#/components/`));
    validator = ajv.compile(absolute);
    types.set(schema, validator);
  }
  if (!validator(data)) {
    const details = validator.errors?.map(error => `${error.instancePath} ${error.keyword}`).join(", ");
    throw new ContractError(`${label} violates OpenAPI (${details})`);
  }
}

// Fetch callers can catch and retry ordinary transport errors. Keep validation
// failures explicit even when a test uses a retrying client.
class ContractError extends Error {}

export interface ValidatedRequest {
  operation: string;
  method: string;
  url: URL;
  headers: Headers;
  params: Record<string, string>;
  body: unknown;
}
export interface FakeReply {
  status: number;
  data?: unknown;
  headers?: HeadersInit;
  /** Validate the committed response, then simulate losing it in transit. */
  drop?: boolean;
}

const entries = Object.entries(contract.paths).flatMap(([path, item]) =>
  (["get", "post", "put", "patch", "delete"] as const).flatMap(method => {
    const operation = item[method];
    if (!operation) return [];
    const regexp = new RegExp(`^/api/v1${path.replace(/\{(\w+)\}/g, "(?<$1>[^/]+)")}$`);
    return [{ method, regexp, operation, parameters: [...item.parameters ?? [], ...operation.parameters ?? []] }];
  }),
);

export const operationIds = entries.map(({ operation }) => operation.operationId);

// Operations the client does not wrap yet. The core coverage map records each one under
// `uncovered` as `sdk-method:<operationId>` until a method and its test land.
const coverage: { uncovered?: { capability?: string }[] } =
  parse(readFileSync(new FileURL("../../../script/core/coverage.yaml", import.meta.url), "utf8"));
export const unwrappedOperationIds = (coverage.uncovered ?? [])
  .flatMap(({ capability }) => capability?.startsWith("sdk-method:") ? [capability.slice("sdk-method:".length)] : []);

function dereference<T>(item: T & { $ref?: string }, values: Record<string, T>): T {
  return item.$ref ? values[item.$ref.split("/").at(-1)!]! : item;
}

function request(input: string | URL | Request, init?: RequestInit): ValidatedRequest {
  const url = new URL(String(input));
  const method = (init?.method ?? "GET").toLowerCase();
  const entry = entries.find(item => item.method === method && item.regexp.test(url.pathname));
  if (!entry) throw new ContractError("The SDK requested an undocumented method or path.");
  const params = entry.regexp.exec(url.pathname)?.groups ?? {};
  const operation = entry.operation.operationId;
  const headers = new Headers(init?.headers);
  const knownQuery = new Set<string>();
  for (const raw of entry.parameters) {
    const parameter = dereference(raw, contract.components.parameters);
    const { name, schema } = parameter;
    if (parameter.in === "query") knownQuery.add(name);
    const value = parameter.in === "path" ? params[name]
      : parameter.in === "query" ? url.searchParams.get(name) : headers.get(name);
    if (value != null) {
      validate(schema, parameterValue(schema, value), `${operation} ${name}`);
    } else if (parameter.required) {
      throw new ContractError(`${operation} missing ${name}`);
    }
  }
  for (const name of url.searchParams.keys()) {
    if (!knownQuery.has(name)) throw new ContractError(`${operation} unexpected query parameter`);
  }
  const doc = entry.operation.requestBody;
  let body: unknown;
  if (init?.body != null) {
    const schema = doc?.content[headers.get("content-type") ?? ""]?.schema;
    if (!schema) throw new ContractError(`${operation} unexpected request body`);
    body = JSON.parse(String(init.body));
    validate(schema, body, `${operation} request body`);
  } else if (doc?.required) {
    throw new ContractError(`${operation} missing request body`);
  }
  return { operation, method, url, headers, params, body };
}

function validateResponse(operation: OperationDoc, reply: FakeReply) {
  const raw = operation.responses[reply.status];
  if (!raw) throw new ContractError(`${operation.operationId} unexpected status ${reply.status}`);
  const doc = dereference(raw, contract.components.responses);
  const headers = new Headers(reply.headers);
  const contentType = reply.status < 400 ? "application/json" : "application/problem+json";
  const content = doc.content?.[contentType];
  if (content) {
    headers.set("Content-Type", contentType);
    validate(content.schema, reply.data, `${operation.operationId} response body`);
  } else if (reply.data !== undefined) throw new ContractError(`${operation.operationId} unexpected response body`);
  for (const [name, { schema }] of Object.entries(doc.headers ?? {})) {
    const value = headers.get(name);
    if (value !== null) validate(schema, schema.type === "integer" ? Number(value) : value, `${operation.operationId} response header ${name}`);
  }
  return headers;
}

export function validatedFetch(handler: (call: ValidatedRequest) => FakeReply | Promise<FakeReply>) {
  const violations: unknown[] = [];
  const calls: ValidatedRequest[] = [];
  const fetcher: typeof fetch = async (input, init) => {
    let reply: FakeReply;
    let response: Response;
    try {
      const call = request(input, init);
      calls.push(call);
      reply = await handler(call);
      const entry = entries.find(entry => entry.operation.operationId === call.operation)!;
      const headers = validateResponse(entry.operation, reply);
      response = new Response(reply.data === undefined ? null : JSON.stringify(reply.data), { status: reply.status, headers });
    } catch (error) {
      violations.push(error);
      throw new TypeError("Invalid contract fixture");
    }
    if (reply.drop) throw new TypeError("Connection lost");
    return response;
  };
  return {
    calls, fetch: fetcher,
    assertValid() { if (violations.length) throw violations[0]; },
  };
}

export function validateWatchMessage(frame: unknown) {
  validate(contract.components.schemas.WatchMessage!, frame, "WatchMessage");
}

export function validateWatchUpgrade(url: URL, protocol: string) {
  request(url, { headers: { "Sec-WebSocket-Protocol": protocol } });
}

export function validateWatchRefusal(closeCode: number, problem: { code: string }) {
  const operation = contract.paths["/watch"]?.get;
  if (operation?.["x-websocket-refusals"]?.[closeCode] !== problem.code) {
    throw new ContractError("The closing code does not match the watch refusal.");
  }
}

export function validateWatchHandshakeFailure(reply: FakeReply) {
  validateResponse(contract.paths["/watch"]!.get!, reply);
}
