const keywords = {
  type: "t", const: "c", enum: "e", required: "r", pattern: "p", format: "f",
  minLength: "l", maxLength: "h", minimum: "n", maximum: "m", maxItems: "a", minItems: "j",
  minProperties: "q", maxProperties: "x", uniqueItems: "u", contentEncoding: "b",
  multipleOf: "d",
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
      } else if (key === "additionalProperties") {
        if (typeof child !== "boolean") schema(child, `${path}/additionalProperties`);
      } else if (Object.hasOwn(keywords, key)) {
        if ((key === "format" && !["uuid", "uri", "password"].includes(child))
          || (key === "contentEncoding" && child !== "base64")
          || (key === "type" && ![child].flat().every(type => ["object", "array", "string", "integer", "boolean", "null"].includes(type)))) {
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

export function responseRules(document, operations) {
  auditSchemas(document);
  const rules = [];
  const compiled = new Map();
  const dereference = ref => {
    if (!ref.startsWith("#/")) throw new Error("Expected a local OpenAPI reference");
    return ref.slice(2).split("/").reduce((value, key) => value[key], document);
  };
  function compile(schema) {
    if (Array.isArray(schema.type)) {
      return compile({ anyOf: schema.type.map(type => ({ ...schema, type })) });
    }
    if (schema.$ref) {
      if (Object.keys(schema).some(key => key !== "$ref" && !annotations.has(key))) {
        throw new Error("Unsupported response validation next to $ref");
      }
      return compile(dereference(schema.$ref));
    }
    // Inline schemas repeat primitive bounds and complete resource shapes.
    // Share exact structural matches as well as local references; reserving the
    // index before visiting children still supports recursive references.
    // Ignore annotations only on this schema. A property named "description"
    // inside its properties map is part of the wire contract.
    const shape = Object.fromEntries(Object.entries(schema).filter(([key]) => !annotations.has(key)));
    const signature = (schema === document.components.schemas.WatchUpsert ? "watch:" : "") + JSON.stringify(shape);
    if (compiled.has(signature)) return compiled.get(signature);
    const index = rules.length;
    compiled.set(signature, index);
    const rule = {};
    rules.push(rule);
    for (const [key, value] of Object.entries(schema)) {
      if (key === "properties") rule.o = Object.fromEntries(Object.entries(value).map(([field, child]) => {
        const index = compile(schema === document.components.schemas.WatchUpsert && field === "resource" ? {} : child);
        // Negative indexes mark required properties without repeating their
        // names in a separate array. The offset keeps rule zero representable.
        return [field, schema.required?.includes(field) ? -index - 1 : index];
      }));
      else if (key === "required") {
        // allOf can require a field whose definition lives in another branch.
        const required = value.filter(field => !Object.hasOwn(schema.properties ?? {}, field));
        if (required.length) rule.r = required;
      }
      else if (key === "additionalProperties" && typeof value === "object") rule.v = compile(value);
      else if (key === "items") rule.i = compile(value);
      else if (Object.hasOwn(compositions, key)) rule[compositions[key]] = value.map(compile);
      else if (Object.hasOwn(keywords, key) && !(key === "format" && value === "password")) rule[keywords[key]] = value;
    }
    return index;
  }
  const responses = Object.fromEntries(Object.values(document.paths).flatMap(path => Object.values(path)
    .filter(operation => operation.operationId && (!operations || operations.has(operation.operationId)))
    .map(operation => [operation.operationId, Object.fromEntries(Object.entries(operation.responses).flatMap(([status, raw]) => {
      const response = raw.$ref ? dereference(raw.$ref) : raw;
      const schema = response.content?.["application/json"]?.schema ?? response.content?.["application/problem+json"]?.schema;
      return schema ? [[status, compile(schema)]] : status === "204" ? [[status, null]] : [];
    }))])));
  const schemas = document.components.schemas;
  // Project resources have shorter wire names than their schema names.
  const aliases = new Map([
    ["EphemeralRequest", "ephemeral"], ["VmResource", "vm"], ["ServiceResource", "service"],
    ["RouteResource", "route"], ["VolumeResource", "volume"],
  ]);
  const kinds = new Set(schemas.WatchSubject.properties.kind.enum);
  const watchResources = Object.fromEntries(schemas.WatchUpsert.properties.resource.oneOf.map(({ $ref }) => {
    const name = $ref.split("/").at(-1);
    const kind = aliases.get(name) ?? name.replace(/([a-z])([A-Z])/g, "$1_$2").toLowerCase();
    if (!kinds.delete(kind)) throw new Error(`Unknown or duplicate watch resource: ${name}`);
    return [kind, compile(schemas[name])];
  }));
  if (kinds.size) throw new Error(`Missing watch resources: ${[...kinds].join(", ")}`);
  const watch = compile(document.paths["/watch"].get["x-websocket-message"]);
  // Operations often have the same error responses. Keep each declared status
  // intact while sharing those tables instead of repeating them per method.
  const errorSets = [];
  const responseEntries = Object.entries(responses).map(([operation, statuses]) => {
    const errors = JSON.stringify(Object.fromEntries(Object.entries(statuses).filter(([status]) => Number(status) >= 400)));
    let index = errorSets.indexOf(errors);
    if (index === -1) { index = errorSets.length; errorSets.push(errors); }
    const success = JSON.stringify(Object.fromEntries(Object.entries(statuses).filter(([status]) => Number(status) < 400)));
    return `  ${JSON.stringify(operation)}: { ...errors${index}${success === "{}" ? "" : `, ${success.slice(1, -1)}`} },`;
  });
  return [
    "// Generated from api/openapi.yaml. Do not edit.",
    'import type { Rule } from "./validation.js";',
    "export const rules: readonly Rule[] = [", ...rules.map(rule => `  ${JSON.stringify(rule)},`), "];",
    ...errorSets.map((errors, index) => `const errors${index} = ${errors};`),
    "export const responses: Record<string, Record<number, number | null>> = {", ...responseEntries, "};",
    `export const watchResources: Record<string, number> = ${JSON.stringify(watchResources)};`,
    `export const watch = ${watch};\n`,
  ].join("\n");
}
