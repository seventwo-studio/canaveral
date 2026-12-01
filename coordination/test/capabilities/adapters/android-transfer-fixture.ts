import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import { writeFileSync } from "node:fs";
import { join } from "node:path";
import { NodeMobilePipe } from "../../../src/providers/mobile-native.ts";
import type { MobileTransport } from "../../../src/providers/mobile.ts";

export const androidTransferExecutable = process.env.CANAVERAL_TEST_ANDROID_TRANSFER;

export function androidTransferFixture(folder: string, executable: string) {
  // The host validates the pinned Android ELF. Fake ADB runs the same helper
  // source compiled for the test machine in place of that cross-compiled binary.
  const elf = Buffer.alloc(128);
  Buffer.from("7f454c460201", "hex").copy(elf);
  elf.writeUInt16LE(3, 16);
  elf.writeUInt16LE(183, 18);
  elf.write("upload-pinned", 64);
  elf.write("list-pinned", 80);
  const file = "canaveral-transfer-arm64", sha256 = createHash("sha256").update(elf).digest("hex");
  const manifest = join(folder, "android-transfer.json");
  writeFileSync(join(folder, file), elf);
  writeFileSync(manifest, JSON.stringify({
    schemaVersion: 1, protocol: "CANAVERAL_TRANSFER_V1", minimumAPI: 26, artifacts: { arm64: { file, sha256, bytes: elf.length } },
  }));
  let id: string;
  return {
    manifest,
    run(argv: readonly string[]) {
      const command = argv.at(-1)!;
      if (command.includes("mkdir -m 700")) {
        id = /\.canaveral-transfer-([a-f0-9-]{36})/.exec(command)![1]!;
        return "CREATED " + id;
      }
      if (command.includes("sha256sum")) return `${sha256}  /data/local/tmp/.canaveral-transfer-${id}/helper`;
      if (argv[3] === "push" || command.startsWith("rm -f --")) return "";
      assert.fail(`Unrecognized fixture ADB command ${argv.slice(3).join(" ")}`);
    },
    pipe: (async (argv, options) => {
      const command = /^exec '[^']+' (upload-pinned) '([^']+)' (\d+) ([a-f0-9-]{36})$/.exec(argv.at(-1)!);
      const listing = /^exec '[^']+' (list-pinned) '([^']+)'$/.exec(argv.at(-1)!);
      const args = command ?? listing;
      assert.ok(args);
      return new NodeMobilePipe([executable, ...args.slice(1)], options);
    }) satisfies NonNullable<MobileTransport["pipe"]>,
  };
}
