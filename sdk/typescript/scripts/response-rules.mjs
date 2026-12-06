// Compile the JSON Schema subset used by this API. Generation fails on new
// validation keywords until their semantics are implemented in the reader.
export function responseRules(document) {
  const rules = [];
  const compiled = new Map();
  const dereference = ref => {
    if (!ref.startsWith("#/")) throw new Error("Expected a local OpenAPI reference");
    return ref.slice(2).split("/").reduce((value, key) => value[key], document);
  };
  const keywords = {
    type: "t", const: "c", enum: "e", required: "r", pattern: "p", format: "f",
    minLength: "l", maxLength: "h", minimum: "n", maximum: "m", maxItems: "a",
    uniqueItems: "u", contentEncoding: "b",
  };
  const annotations = new Set(["description", "readOnly", "writeOnly", "contentMediaType"]);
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
      else if (key === "allOf" || key === "anyOf" || key === "oneOf") rule[{ allOf: "all", anyOf: "any", oneOf: "one" }[key]] = value.map(compile);
      else if (key === "additionalProperties" && value === false) continue; // Readers project known fields for additive compatibility.
      else if (annotations.has(key)) continue;
      else if (Object.hasOwn(keywords, key)) {
        if ((key === "format" && !["uuid", "uri"].includes(value)) || (key === "contentEncoding" && value !== "base64")
            || (key === "type" && !["object", "array", "string", "integer", "boolean", "null"].includes(value))) {
          throw new Error(`Unsupported response validation: ${key} ${value}`);
        }
        rule[keywords[key]] = value;
      } else throw new Error(`Unsupported response validation keyword: ${key}`);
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
  const watch = compile(schemas.WatchMessage);
  return [
    "// Generated from api/openapi.yaml. Do not edit.",
    'import type { Rule } from "./validation.js";',
    "export const rules: readonly Rule[] = [", ...rules.map(rule => `  ${JSON.stringify(rule)},`), "];",
    `export const responses: Record<string, Record<number, number | null>> = ${JSON.stringify(responses)};`,
    `export const watchResources: Record<string, number> = ${JSON.stringify(watchResources)};`,
    `export const watch = ${watch};\n`,
  ].join("\n");
}
