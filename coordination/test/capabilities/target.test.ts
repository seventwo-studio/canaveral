import assert from "node:assert/strict";
import { test } from "node:test";
import { formatTarget, parseTarget } from "../../src/protocol/capabilities/target.ts";

const uuid = "307cd365-a75d-43a8-aefb-1f23b22b8aa2";
const invalid = { status: 400, code: "invalid_request" };

test("machine and lease segments decode once and format canonically", () => {
  const machine = `machine:${uuid}`;
  assert.deepEqual(parseTarget(machine), { kind: "machine", machineId: uuid });
  assert.equal(formatTarget(parseTarget(machine.replace(":", "%3A"))), machine);
  for (const member of ["a", `p${"1-".repeat(31)}`]) {
    const lease = `lease:${uuid}:${member}`;
    const encoded = Array.from(lease, ch => `%${ch.charCodeAt(0).toString(16)}`).join("");
    assert.deepEqual(parseTarget(encoded), { kind: "lease", leaseId: uuid, member });
    assert.equal(formatTarget(parseTarget(encoded)), lease);
  }
});

test("rejects ambiguous kinds, missing members, noncanonical UUIDs and encoded escapes", () => {
  for (const segment of [
    null, uuid, "", `device:${uuid}`, `Machine:${uuid}`, `machine:${uuid}:primary`,
    `machine:${uuid.toUpperCase()}`, `machine:${uuid}%0A`, `machine:${uuid}\n`, `machine:${uuid.slice(1)}`,
    `lease:${uuid}`, `lease:${uuid}:`, `lease:${uuid}:primary:extra`,
    ...["Primary", "1a", "a_", "a\n", "a%00", "a%2fb", "a%5cb", "a%253a", "a".repeat(64), "%ff"].map(member => `lease:${uuid}:${member}`),
    `machine%253a${uuid}`, `machine%ZZ${uuid}`, "a".repeat(307),
  ]) assert.throws(() => parseTarget(segment), invalid, String(segment));
  assert.throws(() => formatTarget({ kind: "machine", machineId: uuid.toUpperCase() }), invalid);
  assert.throws(() => formatTarget({ kind: "lease", leaseId: uuid, member: "a:b" }), invalid);
});
