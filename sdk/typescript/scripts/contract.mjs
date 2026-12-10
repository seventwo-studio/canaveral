import { readFile, writeFile } from "node:fs/promises";
import openapiTS, { astToString } from "openapi-typescript";
import { parse } from "yaml";

const source = new URL("../../../api/openapi.yaml", import.meta.url);
const document = parse(await readFile(source, "utf8"));
const operations = Object.fromEntries(
  Object.entries(document.paths).flatMap(([path, item]) =>
    Object.entries(item).flatMap(([method, operation]) =>
      operation.operationId ? [[operation.operationId, {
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

// Codes that establish a mutation's outcome when they answer a same-ID retry. The daemon's
// receipt_codes test checks this list against every check that runs before the receipt lookup.
const errorCode = document.components.schemas.ErrorCode;
const establishing = errorCode["x-canaveral-establishes-outcome"];
if (!Array.isArray(establishing) || establishing.some(code => !errorCode.enum.includes(code))
    || new Set(establishing).size !== establishing.length) {
  throw new Error("x-canaveral-establishes-outcome must list distinct ErrorCode values.");
}

const outputs = {
  "schema.ts": [
    "// Generated from api/openapi.yaml by openapi-typescript. Do not edit.",
    astToString(await openapiTS(source)),
  ].join("\n"),
  "routes.ts": [
    "// Generated from api/openapi.yaml. Do not edit.",
    `export const routes = ${JSON.stringify(operations, null, 2)} as const;\n`,
  ].join("\n"),
  "outcomes.ts": [
    "// Generated from api/openapi.yaml (x-canaveral-establishes-outcome). Do not edit.",
    `export const establishingCodes = ${JSON.stringify(establishing, null, 2)} as const;\n`,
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
