import { existsSync, readdirSync, readFileSync } from "node:fs";
import { createRequire } from "node:module";
import { dirname, isAbsolute, join, normalize, parse } from "node:path";
import { fileURLToPath } from "node:url";
import type { Plugin } from "vite";

const allowed = new Set(["MIT", "MIT-0", "Apache-2.0", "BSD-3-Clause", "ISC", "Zlib"]);
const fontPackage = "@fontsource-variable/geist-mono";
const root = fileURLToPath(new URL("../", import.meta.url));
const resolve = createRequire(import.meta.url).resolve;
const licenseName = /^(?:licen[cs]es?|copying)(?:\.(?:md|txt))?$/i;
// The published tarball omits its MIT text. This version-specific copy is
// from github.com/theKashey/react-remove-scroll-bar at 7301c160fda44cb8cf2b9fdfde61efad35736196.
const upstreamLicenses = new Map([
  ["react-remove-scroll-bar@2.3.8", join(root, "notices/react-remove-scroll-bar-2.3.8.txt")],
]);
const noticeName = /^(?:notice|copyrightnotice)(?:\.(?:md|txt))?$/i;

function packageDirectory(file: string) {
  // Vite uses forward slashes even on Windows. Match Node's native paths
  // before deduplicating modules that are also resolved explicitly.
  let directory = dirname(normalize(file));
  while (directory !== parse(directory).root) {
    if (existsSync(join(directory, "package.json"))) return directory;
    directory = dirname(directory);
  }
  throw new Error(`No package manifest for bundled module ${file}.`);
}

export function packageNotice(directory: string) {
  const { name, version, license } = JSON.parse(readFileSync(join(directory, "package.json"), "utf8"));
  if (!(allowed.has(license) || (name === fontPackage && license === "OFL-1.1"))) {
    throw new Error(`Bundled package ${name} has a disallowed or missing licence (${license ?? "unknown"}).`);
  }
  const names = readdirSync(directory).sort();
  const licenses = names.filter(file => licenseName.test(file)).map(file => readFileSync(join(directory, file), "utf8").trim()).filter(Boolean);
  const upstream = upstreamLicenses.get(`${name}@${version}`);
  if (!licenses.length && upstream) {
    const text = readFileSync(upstream, "utf8").trim();
    if (text) licenses.push(text);
  }
  if (!licenses.length) throw new Error(`Bundled package ${name} has no licence text.`);
  const notices = names.filter(file => noticeName.test(file)).map(file => readFileSync(join(directory, file), "utf8").trim()).filter(Boolean);
  return [`${name} ${version} · ${license}`, ...licenses, ...notices].join("\n\n");
}

export function bundledLicenses(): Plugin {
  return {
    name: "canaveral-bundled-licenses",
    apply: "build",
    generateBundle(_options, bundle) {
      // Tailwind inlines preflight and the stylesheet embeds the Geist file URL.
      // Neither package needs to appear in a rendered JavaScript module.
      const css = readFileSync(join(root, "src/style.css"), "utf8");
      const cssAssets = [...css.matchAll(/(?:@import\s+|url\()["']([^"'./][^"']*)["']/g)]
        .map(match => resolve(match[1]!));
      const moduleFiles = Object.values(bundle).flatMap(output => output.type === "chunk"
        ? Object.entries(output.modules)
          .filter(([id, info]) => isAbsolute(id) && id.includes("/node_modules/") && info.renderedLength > 0)
          .map(([id]) => id.split("?")[0]!)
        : []);
      const directories = new Set([...cssAssets, ...moduleFiles, fileURLToPath(import.meta.resolve("@canaveral/sdk")), resolve("lucide-react")].map(packageDirectory));
      const sources = [...directories].map(packageNotice).sort();
      sources.unshift(
        "Canaveral dashboard\n\n" + readFileSync(join(root, "public/LICENSE"), "utf8").trim(),
        "shadcn-derived primitives\n\n" + readFileSync(join(root, "src/components/ui/LICENSE.md"), "utf8").trim(),
      );
      this.emitFile({ type: "asset", fileName: "licenses.txt", source: sources.join("\n\n---\n\n") + "\n" });
    },
  };
}
