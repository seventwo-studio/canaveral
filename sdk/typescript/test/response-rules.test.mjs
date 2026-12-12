import { readFileSync } from "node:fs";
import { runInNewContext } from "node:vm";
import ts from "typescript";
import { expect, it } from "vitest";
import { parse } from "yaml";
import { auditSchemas, responseRules } from "../scripts/response-rules.mjs";

const source = new URL("../../../api/openapi.yaml", import.meta.url);

function generatedRules(document, operations) {
  const { outputText } = ts.transpileModule(responseRules(document, operations), {
    compilerOptions: { module: ts.ModuleKind.CommonJS },
  });
  const context = { exports: {} };
  runInNewContext(outputText, context);
  return context.exports;
}

it("audits the complete OpenAPI schema keyword set", () => {
  const keys = auditSchemas(parse(readFileSync(source, "utf8")));
  expect(keys).toEqual([
    "$ref", "additionalProperties", "allOf", "anyOf", "const", "contentEncoding", "contentMediaType",
    "default", "description", "enum", "format", "items", "maxItems", "maxLength", "maxProperties", "maximum",
    "minItems", "minLength", "minProperties", "minimum", "multipleOf", "oneOf", "pattern", "properties", "readOnly",
    "required", "type", "uniqueItems", "writeOnly",
  ]);
});

it("refuses unknown schema keywords with their OpenAPI pointer", () => {
  const document = parse(readFileSync(source, "utf8"));
  // This parameter is not reachable from an HTTP response or watch frame.
  document.paths["/placement"].get.parameters[0].schema.futureConstraint = true;
  expect(() => responseRules(document)).toThrow(
    "Unsupported JSON Schema keyword: futureConstraint at #/paths/~1placement/get/parameters/0/schema",
  );
  delete document.paths["/placement"].get.parameters[0].schema.futureConstraint;
  document.paths["/watch"].get["x-websocket-message"].futureConstraint = true;
  expect(() => responseRules(document)).toThrow(
    "Unsupported JSON Schema keyword: futureConstraint at #/paths/~1watch/get/x-websocket-message",
  );
});

it("keeps response metadata limited to wrapped methods while retaining watch rules", () => {
  const document = parse(readFileSync(source, "utf8"));
  const generated = responseRules(document, new Set(["getNodeUsage"]));
  const { responses } = generatedRules(document, new Set(["getNodeUsage"]));
  expect(Object.keys(responses)).toEqual(["getNodeUsage"]);
  expect(responses.getNodeUsage[200]).toBeTypeOf("number");
  expect(generated).toContain('"node":');
  expect(generated).toContain("export const watch =");
});

it("keeps each operation's exact declared statuses when sharing error tables", () => {
  const document = parse(readFileSync(source, "utf8"));
  const { rules, responses } = generatedRules(document);
  for (const path of Object.values(document.paths)) for (const operation of Object.values(path)) {
    if (!operation.operationId) continue;
    const expected = Object.entries(operation.responses).filter(([status, raw]) => {
      const response = raw.$ref ? document.components.responses[raw.$ref.split("/").at(-1)] : raw;
      return status === "204" || response.content?.["application/json"] || response.content?.["application/problem+json"];
    }).map(([status]) => status);
    expect(Object.keys(responses[operation.operationId])).toEqual(expected);
    for (const [status, index] of Object.entries(responses[operation.operationId])) {
      if (status === "204") expect(index).toBeNull();
      else expect(rules[index]).toBeDefined();
    }
  }
});

it("shares identical inline schemas and encodes required rule zero without losing sibling constraints", () => {
  const document = parse(readFileSync(source, "utf8"));
  const schema = { type: "object", required: ["id", "sibling"], properties: {
    id: { type: "integer", minimum: 0 }, optionalId: { type: "integer", minimum: 0, description: "An optional field" }, description: { type: "string" },
  } };
  document.paths = {
    "/test": { get: { operationId: "test", responses: {
      200: { content: { "application/json": { schema: { type: "integer", minimum: 0 } } } },
      201: { content: { "application/json": { schema } } },
    } } },
    "/watch": document.paths["/watch"],
  };
  const { rules, responses } = generatedRules(document, new Set(["test"]));
  const rule = rules[responses.test[201]];
  expect(responses.test[200]).toBe(0);
  expect(rule.o).toEqual({ id: -1, optionalId: 0, description: 2 });
  expect(rule.r).toEqual(["sibling"]);
});

it("keeps watch resource dispatch separate from an identical ordinary response schema", () => {
  const document = parse(readFileSync(source, "utf8"));
  document.paths = {
    "/test": { get: { operationId: "test", responses: {
      200: { content: { "application/json": { schema: structuredClone(document.components.schemas.WatchUpsert) } } },
    } } },
    "/watch": document.paths["/watch"],
  };
  const { rules, responses, watch } = generatedRules(document, new Set(["test"]));
  const propertyRule = index => rules[-rules[index].o.resource - 1];
  expect(propertyRule(responses.test[200]).one).toBeDefined();
  const upsert = rules[watch].one.find(index => rules[index].o?.resource !== undefined);
  expect(propertyRule(upsert)).toEqual({});
});

it("dispatches every upsert by wire kind regardless of schema order", () => {
  const document = parse(readFileSync(source, "utf8"));
  const schemas = document.components.schemas;
  const expected = {
    installation: "Installation", node: "Node", organisation: "Organisation",
    organisation_member: "OrganisationMember", project: "Project", project_member: "ProjectMember",
    project_key: "ProjectKey", setup_audit: "SetupAudit", ephemeral: "EphemeralRequest",
    vm: "VmResource", service: "ServiceResource", route: "RouteResource", volume: "VolumeResource",
  };
  schemas.WatchUpsert.properties.resource.oneOf.reverse();
  for (const name of Object.values(expected)) schemas[name] = { const: name };
  const { watchResources, rules } = generatedRules(document);
  expect(Object.keys(watchResources).sort()).toEqual([...schemas.WatchSubject.properties.kind.enum].sort());
  for (const [kind, name] of Object.entries(expected)) expect(rules[watchResources[kind]].c).toBe(name);
  schemas.WatchSubject.properties.kind.enum.push("future");
  expect(() => responseRules(document)).toThrow("Missing watch resources: future");
  schemas.WatchSubject.properties.kind.enum.pop();
  schemas.WatchUpsert.properties.resource.oneOf.push({ $ref: "#/components/schemas/Node" });
  expect(() => responseRules(document)).toThrow("Unknown or duplicate watch resource: Node");
});
