import assert from "node:assert/strict";
import { test } from "node:test";
import { CAPABILITY_OPERATIONS, validateCapabilityDescriptor, validateTargetDescriptor } from "../../src/protocol/capabilities/descriptor.ts";
import { CAPABILITY_NAMES } from "../../src/protocol/capabilities/names.ts";
import { capabilityUnsupported } from "../../src/protocol/capabilities/errors.ts";

const files = { version: 1, ready: true, operations: ["list"], limits: { listEntries: 2000 }, paths: "absolute" };
const machine = {
  target: "machine:307cd365-a75d-43a8-aefb-1f23b22b8aa2",
  kind: "machine",
  platform: { os: "linux", arch: "arm64", mode: "headless" },
  state: "ready",
  capabilities: { files },
};

test("validates all nine capability schemas and preserves unknown isolation", () => {
  for (const name of CAPABILITY_NAMES) {
    const descriptor = { version: 1, ready: false, operations: CAPABILITY_OPERATIONS[name], limits: {},
      ...(name === "files" && { paths: "workspace" }), extensions: { "sample.feature": { enabled: true } } };
    assert.deepEqual(validateCapabilityDescriptor(name, descriptor), descriptor);
  }
  assert.deepEqual(validateTargetDescriptor(machine), machine);
  assert.equal(validateTargetDescriptor({ ...machine, isolation: "future-isolation" }).isolation, "future-isolation");
});

test("rejects unknown fields, wrong capabilities and malformed limits", () => {
  for (const descriptor of [
    { ...files, version: 2 }, { ...files, ready: 1 }, { ...files, operations: ["open"] },
    { ...files, operations: ["list", "list"] }, { ...files, operations: Array(1) },
    { ...files, paths: "host" }, { ...files, limits: { other: 1 } }, { ...files, limits: { listEntries: 2001 } },
    { ...files, limits: { readBytes: Infinity } }, { ...files, limits: { writeBytes: -1 } },
    { ...files, limits: { transferModes: ["steps", "ssh"] } }, { ...files, extensions: { unscoped: true } },
    { ...files, extensions: { "ios.appContainer": NaN } }, { ...files, hostId: "private" },
  ]) assert.throws(() => validateCapabilityDescriptor("files", descriptor), { status: 400, code: "invalid_request" });
});

test("target descriptors enforce canonical form and exact subject fields", () => {
  for (const descriptor of [
    { ...machine, target: machine.target.replace(":", "%3A") }, { ...machine, kind: "lease" },
    { ...machine, state: "running" }, { ...machine, platform: { ...machine.platform, mode: "device" } },
    { ...machine, platform: { ...machine.platform, hostId: "private" } }, { ...machine, capabilities: { browser: {} } },
    { ...machine, target: machine.target.replace("machine:", "lease:") + ":primary", kind: "lease",
      capabilities: { lifecycle: { version: 1, ready: true, operations: ["start"], limits: {} } } },
  ]) assert.throws(() => validateTargetDescriptor(descriptor), { status: 400, code: "invalid_request" });
});

test("capability_unsupported is a definite, non-retryable 409", () => {
  const error = capabilityUnsupported("No verified guest access.");
  assert.equal(error.status, 409);
  assert.equal(error.code, "capability_unsupported");
  assert.equal(error.message, "No verified guest access.");
  assert.equal(error.retryable, false);
  assert.equal(error.outcome, undefined);
});
