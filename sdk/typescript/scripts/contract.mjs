import { readFile, writeFile } from "node:fs/promises";
import openapiTS, { astToString } from "openapi-typescript";
import { parse } from "yaml";
import ts from "typescript";
import { responseRules } from "./response-rules.mjs";


const source = new URL("../../../api/openapi.yaml", import.meta.url);
const document = parse(await readFile(source, "utf8"));
// Compile runtime routes and response rules only for methods this SDK exposes.
// The complete OpenAPI still supplies public types and the schema keyword audit.
const client = ts.createSourceFile("client.ts", await readFile(new URL("../src/client.ts", import.meta.url), "utf8"), ts.ScriptTarget.Latest, true);
const declaration = client.statements.find(node => ts.isClassDeclaration(node) && node.name?.text === "CanaveralClient");
const wrapped = new Set(declaration?.members.flatMap(member => {
  if (!ts.isPropertyDeclaration(member)) return [];
  const call = member.initializer;
  if (!call || !ts.isCallExpression(call) || !ts.isPropertyAccessExpression(call.expression)
      || call.expression.expression.kind !== ts.SyntaxKind.ThisKeyword || call.expression.name.text !== "bind") return [];
  const operation = call.arguments[0];
  if (!operation || !ts.isStringLiteral(operation)) throw new Error("Expected a literal SDK operation ID");
  return [operation.text];
}) ?? []);
if (!wrapped.size) throw new Error("No SDK HTTP methods found");
const operations = Object.fromEntries(
  Object.entries(document.paths).flatMap(([path, item]) =>
    Object.entries(item).flatMap(([method, operation]) =>
      wrapped.has(operation.operationId) || operation.operationId === "watchResources" ? [[operation.operationId, {
        method: method.toUpperCase(),
        path,
        query: [...new Set([...item.parameters ?? [], ...operation.parameters ?? []]
          .map(parameter => parameter.$ref
            ? document.components.parameters[parameter.$ref.split("/").at(-1)]
            : parameter)
          .filter(parameter => parameter.in === "query")
          .map(parameter => parameter.name))],
      }]] : [],
    ),
  ),
);

const outputs = {
  "response-rules.ts": responseRules(document, wrapped),

  "schema.ts": [
    "// Generated from api/openapi.yaml by openapi-typescript. Do not edit.",
    astToString(await openapiTS(source, { defaultNonNullable: false })),
  ].join("\n"),
  "routes.ts": [
    "// Generated from api/openapi.yaml. Do not edit.",
    `export const routes = ${JSON.stringify(operations, null, 2)} as const;\n`,
  ].join("\n"),
};

for (const [file, contents] of Object.entries(outputs)) {
  const target = new URL(`../src/${file}`, import.meta.url);
  if (!process.argv.includes("--check")) {
    await writeFile(target, contents);
  } else if (await readFile(target, "utf8").catch(() => undefined) !== contents) {
    console.error(`${file} is stale. Run npm run generate.`);
    process.exitCode = 1;
  }
}
