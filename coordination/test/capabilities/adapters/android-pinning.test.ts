import assert from "node:assert/strict";
import { test } from "node:test";
import { AndroidProvider } from "../../../src/providers/android.ts";

test("the pinned Android upload entry refuses if the helper disappears during authorization", async () => {
  const provider = new AndroidProvider({
    transferHelperManifest: "/fixture/native.json",
    transport: {
      async run() { assert.fail("Unpinned upload must not dispatch ADB."); },
      async pipe() { assert.fail("Unpinned upload must not open a pipe."); },
    },
  }, "/fixture");
  await assert.rejects(provider.streamUpload({}, {}, "/fixture", "/data/local/tmp/file", undefined, {
    async read() { assert.fail("Unpinned upload must not consume input."); },
  }, 0, async () => {
    delete provider.config.transferHelperManifest;
    return true;
  }, true), { code: "capability_unsupported" });
});
