// @vitest-environment node
import { mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { afterEach, beforeEach, expect, it } from "vitest";
import { packageNotice } from "./licenses";

let directory: string;
beforeEach(() => { directory = mkdtempSync(join(tmpdir(), "canaveral-licences-")); });
afterEach(() => rmSync(directory, { recursive: true, force: true }));

function manifest(license: string, name = "fixture") {
  writeFileSync(join(directory, "package.json"), JSON.stringify({ name, version: "1.0.0", license }));
}

it("includes the full licence and Apache NOTICE from a bundled package", () => {
  manifest("Apache-2.0");
  writeFileSync(join(directory, "LICENSE.txt"), "Full licence text");
  writeFileSync(join(directory, "NOTICE"), "Upstream attribution");
  expect(packageNotice(directory)).toBe("fixture 1.0.0 · Apache-2.0\n\nFull licence text\n\nUpstream attribution");
});

it("rejects a package with missing or empty licence text", () => {
  manifest("MIT");
  expect(() => packageNotice(directory)).toThrow("no licence text");
  writeFileSync(join(directory, "LICENSE"), "\n");
  expect(() => packageNotice(directory)).toThrow("no licence text");
});

it("rejects disallowed licences and allows OFL only for the bundled font", () => {
  manifest("0BSD");
  writeFileSync(join(directory, "LICENSE"), "Unlisted licence");
  expect(() => packageNotice(directory)).toThrow("disallowed");
  manifest("OFL-1.1");
  expect(() => packageNotice(directory)).toThrow("disallowed");
  manifest("OFL-1.1", "@fontsource-variable/geist-mono");
  expect(packageNotice(directory)).toContain("OFL-1.1");
});
