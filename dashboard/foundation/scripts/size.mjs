import { readdir, readFile } from "node:fs/promises";
import { gzipSync } from "node:zlib";
import { join, relative } from "node:path";
import { fileURLToPath } from "node:url";

const root = fileURLToPath(new URL("../dist/", import.meta.url));
const files = (await readdir(root, { recursive: true, withFileTypes: true }))
  .filter(entry => entry.isFile())
  .map(entry => join(entry.parentPath, entry.name));
let bytes = 0;
let gzip = 0;
for (const file of files.sort()) {
  const contents = await readFile(file);
  const zipped = gzipSync(contents).length;
  bytes += contents.length;
  gzip += zipped;
  console.log(`${relative(root, file)}  ${contents.length} B  gzip ${zipped} B`);
}
console.log(`Total  ${bytes} B  gzip ${gzip} B`);
