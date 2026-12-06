const keywords = {
  type: "t", const: "c", enum: "e", required: "r", pattern: "p", format: "f",
  minLength: "l", maxLength: "h", minimum: "n", maximum: "m", maxItems: "a", minItems: "j",
  minProperties: "q", uniqueItems: "u", contentEncoding: "b",
};
const compositions = { allOf: "all", anyOf: "any", oneOf: "one" };
const annotations = new Set(["description", "readOnly", "writeOnly", "contentMediaType", "default"]);
const pointer = key => key.replaceAll("~", "~0").replaceAll("/", "~1");

// Inspect the whole contract, including input and header schemas that don't
// contribute a response rule. Schema properties and examples are data names.
export function auditSchemas(document) {
  const found = new Set();
  function schema(value, path) {
    if (!value || typeof value !== "object" || Array.isArray(value)) {
      throw new Error(`Unsupported JSON Schema form at ${path}`);
    }
    for (const [key, child] of Object.entries(value)) {
      found.add(key);
      if (key === "properties") {
        for (const [name, property] of Object.entries(child)) schema(property, `${path}/properties/${pointer(name)}`);
      } else if (key === "items") {
        schema(child, `${path}/items`);
      } else if (Object.hasOwn(compositions, key)) {
        child.forEach((part, index) => schema(part, `${path}/${key}/${index}`));
      } else if (key === "$ref" || annotations.has(key)) {
        continue;
      } else if (key === "additionalProperties" && child === false) {
        continue; // SDK readers project known fields for additive compatibility.
      } else if (Object.hasOwn(keywords, key)) {
        if ((key === "format" && !["uuid", "uri", "password"].includes(child))
          || (key === "contentEncoding" && child !== "base64")
          || (key === "type" && !["object", "array", "string", "integer", "boolean", "null"].includes(child))) {
          throw new Error(`Unsupported JSON Schema ${key}: ${child} at ${path}`);
        }
      } else {
        throw new Error(`Unsupported JSON Schema keyword: ${key} at ${path}`);
      }
    }
  }
  function openapi(value, path) {
    if (!value || typeof value !== "object") return;
    for (const [key, child] of Object.entries(value)) {
      if (key === "example" || key === "examples" || (key.startsWith("x-") && key !== "x-websocket-message")) continue;
      const location = `${path}/${pointer(key)}`;
      if (location === "#/components/schemas") {
        for (const [name, definition] of Object.entries(child)) schema(definition, `${location}/${pointer(name)}`);
      } else if (key === "schema" || key === "x-websocket-message") schema(child, location);
      else openapi(child, location);
    }
  }
  openapi(document, "#");
  return [...found].sort();
}

export function responseRules(document) {
  auditSchemas(document);
  const rules = [];
  const compiled = new Map();
  const dereference = ref => {
    if (!ref.startsWith("#/")) throw new Error("Expected a local OpenAPI reference");
    return ref.slice(2).split("/").reduce((value, key) => value[key], document);
  };
  function compile(schema) {
    if (schema.$ref) {
      if (Object.keys(schema).some(key => key !== "$ref" && !annotations.has(key))) {
        throw new Error("Unsupported response validation next to $ref");
      }
      return compile(dereference(schema.$ref));
    }
    if (compiled.has(schema)) return compiled.get(schema);
    const index = rules.length;
    compiled.set(schema, index);
    const rule = {};
    rules.push(rule);
    for (const [key, value] of Object.entries(schema)) {
      if (key === "properties") rule.o = Object.fromEntries(Object.entries(value).map(([field, child]) => [
        field, compile(schema === document.components.schemas.WatchUpsert && field === "resource" ? {} : child),
      ]));
      else if (key === "items") rule.i = compile(value);
      else if (Object.hasOwn(compositions, key)) rule[compositions[key]] = value.map(compile);
      else if (Object.hasOwn(keywords, key) && !(key === "format" && value === "password")) rule[keywords[key]] = value;
    }
    return index;
  }
  const responses = Object.fromEntries(Object.values(document.paths).flatMap(path => Object.values(path)
    .filter(operation => operation.operationId)
    .map(operation => [operation.operationId, Object.fromEntries(Object.entries(operation.responses).flatMap(([status, raw]) => {
      const response = raw.$ref ? dereference(raw.$ref) : raw;
      const schema = response.content?.["application/json"]?.schema ?? response.content?.["application/problem+json"]?.schema;
      return schema ? [[status, compile(schema)]] : status === "204" ? [[status, null]] : [];
    }))])));
  const schemas = document.components.schemas;
  const watchResources = Object.fromEntries(schemas.WatchUpsert.properties.resource.oneOf.map(({ $ref }) => {
    const name = $ref.split("/").at(-1);
    const kind = name.replace(/([a-z])([A-Z])/g, "$1_$2").toLowerCase();
    return [kind, compile(schemas[name])];
  }));
  const watch = compile(document.paths["/watch"].get["x-websocket-message"]);
  return [
    "// Generated from api/openapi.yaml. Do not edit.",
    'import type { Rule } from "./validation.js";',
    "export const rules: readonly Rule[] = [", ...rules.map(rule => `  ${JSON.stringify(rule)},`), "];",
    `export const responses: Record<string, Record<number, number | null>> = ${JSON.stringify(responses)};`,
    `export const watchResources: Record<string, number> = ${JSON.stringify(watchResources)};`,
    `export const watch = ${watch};\n`,
  ].join("\n");
}
