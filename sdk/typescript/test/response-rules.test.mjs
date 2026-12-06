import { readFileSync } from "node:fs";
import { expect, it } from "vitest";
import { parse } from "yaml";
import { auditSchemas, responseRules } from "../scripts/response-rules.mjs";

const source = new URL("../../../api/openapi.yaml", import.meta.url);

it("audits the complete OpenAPI schema keyword set", () => {
  const keys = auditSchemas(parse(readFileSync(source, "utf8")));
  expect(keys).toEqual([
    "$ref", "additionalProperties", "allOf", "anyOf", "const", "contentEncoding", "contentMediaType",
    "default", "description", "enum", "format", "items", "maxItems", "maxLength", "maximum",
    "minItems", "minLength", "minProperties", "minimum", "oneOf", "pattern", "properties", "readOnly",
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
