import { copyFile, mkdir, writeFile } from "node:fs/promises";
import { join } from "node:path";
import { getAbsoluteFSPath } from "swagger-ui-dist";

const target = new URL("../build/api/", import.meta.url);
await mkdir(target, { recursive: true });
await Promise.all([
  ...["swagger-ui.css", "swagger-ui-bundle.js", "LICENSE", "NOTICE"].map(file =>
    copyFile(join(getAbsoluteFSPath(), file), new URL(file, target))),
  copyFile(new URL("../../../api/openapi.yaml", import.meta.url), new URL("openapi.yaml", target)),
  writeFile(new URL("index.html", target), `<!doctype html>
<html lang="en"><meta charset="utf-8"><title>Canaveral API</title>
<meta name="viewport" content="width=device-width, initial-scale=1">
<link rel="stylesheet" href="./swagger-ui.css"><div id="api"></div>
<script src="./swagger-ui-bundle.js"></script><script src="./reference.js"></script></html>`),
  writeFile(new URL("reference.js", target),
    'SwaggerUIBundle({url:"./openapi.yaml",dom_id:"#api",validatorUrl:null,supportedSubmitMethods:[]});\n'),
]);
