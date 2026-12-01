import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import { chmodSync, mkdtempSync, readFileSync, realpathSync, rmSync, statSync, symlinkSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { test } from "node:test";
import { LocalCredentials } from "../../src/host/local-api/credentials.ts";
import { main } from "../../src/cli.ts";
import { StateLock } from "../../src/runtime-process.ts";

test("daemon credential CLI stores only a scoped domain-separated digest and revokes across readers", async t => {
  const state = mkdtempSync(join(realpathSync(tmpdir()), "standalone-credentials-"));
  t.after(() => rmSync(state, { recursive: true, force: true }));
  const output = join(state, "client.token"), stdout: string[] = [];
  const cli = (args: string[]) => main(["local-api", "credential", ...args, "--state", state], {
    stdout: value => stdout.push(value), stderr: () => {},
  }, "canaverald");
  const create = ["create", "--owner", "job-a", "--name", "fixture", "--scope", "host:read", "--scope", "host:write", "--output", output];
  assert.equal(await cli(create), 0);
  assert.equal(await cli(create), 1);
  const credentials = new LocalCredentials(state);
  const bearer = readFileSync(output, "utf8").trim();
  assert.match(bearer, /^[A-Za-z0-9_-]{43}$/);
  if (process.getuid) assert.equal(statSync(output).mode & 0o777, 0o600);
  const data = readFileSync(credentials.path, "utf8");
  assert.ok(data.includes(createHash("sha256").update("canaveral-host-local:" + bearer).digest("hex")));
  assert.ok(!data.includes(bearer) && !stdout.join("").includes(bearer));
  const header = "Bearer " + bearer;
  const local = credentials.authenticate(header, "host:write");
  assert.equal(local.owner, "job-a");
  assert.throws(() => credentials.authenticate(header, "host:access"), { status: 403 });
  assert.throws(() => credentials.authenticate("Bearer " + "x".repeat(43)), { status: 401 });
  const lock = new StateLock(join(state, "local-api", "credentials.lock.sqlite"));
  try { assert.equal(await cli(["revoke", local.id]), 1); } finally { lock.close(); }
  assert.equal(await cli(["revoke", local.id]), 0);
  assert.equal(await cli(["revoke", local.id]), 0);
  assert.throws(() => credentials.authenticate(header), { status: 401 });
  assert.ok(credentials.list()[0]?.revokedAt);
});

test("credential store and output refuse symlinks and permissive modes", { skip: !process.getuid }, t => {
  const state = mkdtempSync(join(realpathSync(tmpdir()), "standalone-files-"));
  t.after(() => rmSync(state, { recursive: true, force: true }));
  const other = join(state, "other"), output = join(state, "token");
  writeFileSync(other, "untouched", { mode: 0o600 });
  symlinkSync(other, output);
  const credentials = new LocalCredentials(state);
  assert.throws(() => credentials.create("owner", "fixture", ["host:read"], output));
  assert.equal(readFileSync(other, "utf8"), "untouched");
  const valid = join(state, "valid");
  credentials.create("owner", "fixture", ["host:read"], valid);
  chmodSync(credentials.path, 0o644);
  assert.throws(() => credentials.authenticate("Bearer " + readFileSync(valid, "utf8").trim()), { status: 401 });
});

test("an absolute credential store is bound to the first host and shares its writer lock", t => {
  const root = mkdtempSync(join(realpathSync(tmpdir()), "canaveral-shared-store-"));
  t.after(() => rmSync(root, { force: true, recursive: true }));
  const path = join(root, "store", "credentials.json");
  const owner = new LocalCredentials(join(root, "one"), path);
  const foreign = new LocalCredentials(join(root, "two"), path);
  const output = join(root, "token");
  const row = owner.create("owner", "fixture", ["host:read"], output);
  const authorization = "Bearer " + readFileSync(output, "utf8").trim();
  assert.throws(() => foreign.authenticate(authorization), { status: 401 });
  const lock = new StateLock(join(root, "store", "credentials.lock.sqlite"));
  try { assert.throws(() => foreign.revoke(row.id), { code: "assignment_busy" }); } finally { lock.close(); }
  assert.throws(() => foreign.revoke(row.id), /another host/);
  owner.revoke(row.id);
  assert.throws(() => owner.authenticate(authorization), { status: 401 });
});
