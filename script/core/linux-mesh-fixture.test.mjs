import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import test from 'node:test';
import { fileURLToPath } from 'node:url';

function reconnect(rebuiltPingStatus = 0) {
  return spawnSync('bash', ['-c', String.raw`
    set -euo pipefail
    source script/test_mesh_linux.sh
    expect_ping() {
      printf '%s -> %s\n' "$1" "$2"
      if [[ $1 == rebuilt ]]; then return "$REBUILT_PING_STATUS"; fi
    }
    expect_reconnect rebuilt 10.123.42.1 unchanged 10.123.42.2
  `], {
    cwd: fileURLToPath(new URL('../..', import.meta.url)),
    encoding: 'utf8',
    env: { ...process.env, REBUILT_PING_STATUS: String(rebuiltPingStatus) },
    timeout: 5000,
  });
}

test('a rebuilt WireGuard peer initiates before reverse delivery is tested', () => {
  const result = reconnect();
  assert.ifError(result.error);
  assert.equal(result.status, 0, result.stderr);
  assert.equal(result.stdout, 'rebuilt -> 10.123.42.2\nunchanged -> 10.123.42.1\n');

  const failed = reconnect(1);
  assert.ifError(failed.error);
  assert.equal(failed.status, 1, failed.stderr);
  assert.equal(failed.stdout, 'rebuilt -> 10.123.42.2\n');
});
