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

test('the fixture grants the acknowledged revision after drift recovery', () => {
  const result = spawnSync('bash', ['-c', String.raw`
    set -euo pipefail
    source script/test_mesh_linux.sh
    scratch=$(mktemp -d)
    trap 'rm -rf "$scratch"' EXIT
    command_to() { printf '%s: %s\n' "$1" "$2"; }
    printf '%s\n' 'OK apply 4' 'OK gate 60000' 'OK apply 5' >"$scratch/1.log"
    gate_applied 1 5000
    printf '%s\n' 'OK apply 6' >>"$scratch/1.log"
    gate_applied 1 60000
  `], {
    cwd: fileURLToPath(new URL('../..', import.meta.url)),
    encoding: 'utf8',
    timeout: 5000,
  });
  assert.ifError(result.error);
  assert.equal(result.status, 0, result.stderr);
  assert.equal(result.stdout, '1: gate 5 5000\n1: gate 6 60000\n');
});

test('the drift probe uses a fresh capture only after the fence acknowledgement', () => {
  for (const pingStatus of [0, 1]) {
    const result = spawnSync('bash', ['-c', String.raw`
      set -euo pipefail
      source script/test_mesh_linux.sh
      scratch=$(mktemp -d)
      trap 'rm -rf "$scratch"' EXIT
      a=left
      b=right
      wire_a=filter
      command_to() {
        [[ $* == '1 reject-live-gate ^OK reject-live-gate$' ]]
        echo 'DRIFT_FENCE generation=17->18' >"$scratch/1.log"
      }
      start_capture() {
        echo "capture start: $(basename "$1")"
        capture=42
        if [[ $PING_STATUS == 1 ]]; then echo '0 packets captured'; else echo '1 packet captured'; fi >"$1"
        echo '0 packets dropped by kernel' >>"$1"
      }
      ip() { echo 'probe' >&2; return "$PING_STATUS"; }
      wait() {
        echo "capture end: $1"
        if [[ $PING_STATUS == 1 ]]; then return 124; fi
      }
      delivery_state() { :; }
      assert_drift_fence 2>&1
    `], {
      cwd: fileURLToPath(new URL('../..', import.meta.url)),
      encoding: 'utf8',
      env: { ...process.env, PING_STATUS: String(pingStatus) },
      timeout: 5000,
    });
    assert.ifError(result.error);
    assert.equal(result.status, pingStatus === 1 ? 0 : 1, result.stderr);
    assert.equal(result.stdout, [
      'DRIFT_FENCE generation=17->18',
      'capture start: drift-wire.log',
      'probe',
      'capture end: 42',
      ...(pingStatus === 0 ? [
        'WIRE_ASSERT_FAIL drift',
        'expected 0 matching packets in drift-wire.log / captured 1',
      ] : []),
      '',
    ].join('\n'));
  }
});

test('failure footer identifies the assertion command status and stderr', () => {
  const result = spawnSync('bash', ['-c', String.raw`
    set -euo pipefail
    source script/test_mesh_linux.sh
    assertion='grant requiring a newer revision blocks egress'
    failure=''
    failure_command='fixture node 1: gate 2 60000'
    failure_status=101
    report_failure 1 'load mesh TCX program: unreachable insn 22'
  `], {
    cwd: fileURLToPath(new URL('../..', import.meta.url)),
    encoding: 'utf8',
    timeout: 5000,
  });
  assert.ifError(result.error);
  assert.equal(result.status, 0);
  assert.equal(result.stderr, [
    'FAILED: grant requiring a newer revision blocks egress: expected fixture success / exit 1',
    'Command: fixture node 1: gate 2 60000',
    'Exit status: 101',
    'Stderr or capture output (last 14 lines):',
    'load mesh TCX program: unreachable insn 22',
    '',
  ].join('\n'));
});
