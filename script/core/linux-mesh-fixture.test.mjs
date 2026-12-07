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

function provisioning({ mode = 'prepare', probe = 'ready', dryRun = true, args = [] } = {}) {
  const values = [
    '--namespace', 'cnv-fixture-ns', '--host-link', 'cnv-fixt-host',
    '--installation', '00000000-0000-0000-0000-000000000001',
    '--node', '00000000-0000-0000-0000-000000000002',
    '--endpoint', '198.18.124.1', '--gateway', '169.254.241.1',
    '--peer', '198.18.124.2=192.0.2.2',
    ...args,
  ];
  return spawnSync('bash', ['-c', String.raw`
    ip() {
      case "$*" in
        'netns list') if [[ $PROBE == namespace ]]; then printf '%s\n' cnv-fixture-ns; fi ;;
        '-j link show')
          if [[ $PROBE == link ]]; then printf '%s\n' '[{"ifname":"cnv-fixt-host"}]'
          else printf '%s\n' '[{"ifname":"eth0"}]'; fi ;;
        '-j -4 route show table all')
          case "$PROBE" in
            endpoint) printf '%s\n' '[{"dst":"198.18.124.1","dev":"eth0"}]' ;;
            connected) printf '%s\n' '[{"dst":"198.18.124.0/24","dev":"eth0"}]' ;;
            *) printf '%s\n' '[{"dst":"default","dev":"eth0"},{"dst":"192.0.2.0/24","dev":"eth0"}]' ;;
          esac ;;
        '-j -4 route get 192.0.2.2')
          if [[ $PROBE == indirect ]]; then printf '%s\n' '[{"dev":"eth0","gateway":"192.0.2.10"}]'
          else printf '%s\n' '[{"dev":"eth0","prefsrc":"192.0.2.1"}]'; fi ;;
        *) printf 'Unexpected IP command: %s\n' "$*" >&2; return 66 ;;
      esac
    }
    ss() {
      if [[ $PROBE == socket ]]; then
        printf '%s\n' 'tcp ESTAB 0 0 [::ffff:192.0.2.1]:22 [::ffff:198.18.124.2]:41962'
      fi
    }
    sysctl() {
      if [[ $PROBE == disabled ]]; then echo 0; else echo 1; fi
    }
    nft() {
      [[ $* == '-j list ruleset' && $PROBE != unknown ]] || return 66
      if [[ $PROBE == unfiltered ]]; then printf '%s\n' '{"nftables":[]}'; return; fi
      printf '%s\n' '{"nftables":[
        {"chain":{"family":"inet","table":"host","name":"transit","hook":"forward","prio":0,"policy":"drop"}},
        {"chain":{"family":"ip6","table":"other","name":"transit","hook":"forward","prio":0,"policy":"drop"}},
        {"chain":{"family":"ip","table":"host","name":"inputs","hook":"input","prio":0,"policy":"drop"}}
      ]}'
    }
    iptables-legacy-save() {
      [[ $# == 0 && $PROBE != unknown ]] || return 66
      if [[ $PROBE == unfiltered ]]; then return; fi
      printf '%s\n' '*filter' ':FORWARD ACCEPT [0:0]' 'COMMIT'
    }
    export -f ip ss sysctl nft iptables-legacy-save
    exec bash script/provision_mesh_linux.sh "$@"
  `, 'fixture', mode, ...(dryRun ? ['--dry-run'] : []), ...values], {
    cwd: fileURLToPath(new URL('../..', import.meta.url)),
    encoding: 'utf8',
    env: { ...process.env, PROBE: probe },
    timeout: 5000,
  });
}

function linkWait(required, probe) {
  return spawnSync('bash', ['-c', String.raw`
    set -euo pipefail
    source script/lib/mesh_linux_links.sh
    waited=false
    ip() {
      [[ $* == '-n test-net -j link show dev test-link' ]] || return 66
      if [[ $PROBE == delayed && $waited == true ]]; then
        printf '%s\n' '[{"flags":["UP","LOWER_UP"],"operstate":"UP"}]'
      else
        printf '%s\n' '[{"flags":["UP","NO-CARRIER"],"operstate":"DOWN"}]'
      fi
    }
    sleep() { waited=true; SECONDS=30; }
    mesh_wait_link "$1" test-link -n test-net
    mesh_run ip -n test-net -4 route add 198.18.124.1/32 via 192.0.2.1
  `, 'fixture', required], {
    cwd: fileURLToPath(new URL('../..', import.meta.url)),
    encoding: 'utf8',
    env: { ...process.env, PROBE: probe },
    timeout: 5000,
  });
}

test('mesh provisioning dry run plans only owned links and exact routes', () => {
  const dryRun = provisioning();
  assert.ifError(dryRun.error);
  assert.equal(dryRun.status, 0, dryRun.stderr);
  assert.match(dryRun.stdout, /link add cnv-fixt-host type veth peer name uplink netns cnv-fixture-ns/);
  assert.match(dryRun.stdout, /route add 198\.18\.124\.2\/32 via 192\.0\.2\.2 proto 99/);
  assert.match(dryRun.stdout, /route add 198\.18\.124\.2\/32 via 169\.254\.241\.1 dev mesh-lan src 198\.18\.124\.1/);
  assert.doesNotMatch(dryRun.stdout, /link set (eth0|g-in up|g-out up)|route (replace|del|flush)|sysctl/);
  const steps = dryRun.stdout.trimEnd().split('\n').map((step) => step.trimEnd());
  const ordered = [
    'ip link set cnv-fixt-host up',
    'ip -n cnv-fixture-ns link set uplink up',
    'mesh_wait_link carrier cnv-fixt-host',
    'mesh_wait_link carrier uplink -n cnv-fixture-ns',
    'mesh_wait_link carrier mesh-wan -n cnv-fixture-ns',
    'mesh_wait_link admin mesh-lan -n cnv-fixture-ns',
    'ip -n cnv-fixture-ns -4 route add 169.254.241.1/32 dev mesh-lan scope link src 198.18.124.1',
    'ip -n cnv-fixture-ns -4 route add 198.18.124.2/32 via 169.254.241.1 dev mesh-lan src 198.18.124.1',
  ];
  let previous = -1;
  for (const step of ordered) {
    const index = steps.indexOf(step);
    assert.ok(index > previous, `missing or out of order: ${step}`);
    previous = index;
  }
  const routeFailure = /mesh command failed \(exit 66\): ip -n test-net -4 route add 198\.18\.124\.1\/32 via 192\.0\.2\.1/;
  for (const [required, probe] of [['admin', 'no-carrier'], ['carrier', 'delayed']]) {
    const result = linkWait(required, probe);
    assert.ifError(result.error);
    assert.equal(result.status, 66, result.stderr);
    assert.match(result.stderr, routeFailure);
  }
  const noCarrier = linkWait('carrier', 'no-carrier');
  assert.ifError(noCarrier.error);
  assert.equal(noCarrier.status, 1, noCarrier.stderr);
  assert.match(noCarrier.stderr, /mesh link did not reach carrier: ip -n test-net -j link show dev test-link/);
  assert.doesNotMatch(noCarrier.stderr, routeFailure);
  assert.match(provisioning({mode: 'teardown'}).stdout, /mesh topology is already absent/);
  assert.match(dryRun.stdout, /Host IPv4 forwarding setting: 1/);
  assert.match(dryRun.stdout, /"family":"inet","table":"host","chain":"transit","priority":0,"policy":"drop"/);
  assert.match(dryRun.stdout, /Legacy iptables IPv4 FORWARD policies: filter ACCEPT/);
  assert.doesNotMatch(dryRun.stdout, /"family":"ip6"|"chain":"inputs"/);
  assert.match(provisioning({probe: 'unfiltered'}).stdout, /nftables IPv4\/inet forward base chains: none/);
  assert.match(provisioning({probe: 'unknown'}).stdout, /nftables IPv4\/inet forward base chains: unknown/);
});

test('mesh provisioning rejects malformed and overlapping arguments', () => {
  for (const [args, expected] of [
    [['--bogus'], /unknown option/],
    [['--namespace', 'repeated'], /repeated --namespace/],
    [['--peer', '127.0.0.1=192.0.2.3'], /canonical unicast/],
    [['--peer', '198.18.124.02=192.0.2.3'], /canonical unicast/],
    [['--peer', '198.18.124.2=192.0.2.3'], /duplicate/],
    [['--peer', '198.18.124.1=192.0.2.3'], /overlaps/],
  ]) {
    const result = provisioning({ args });
    assert.ifError(result.error);
    assert.equal(result.status, 1, result.stdout);
    assert.match(result.stderr, expected);
    assert.doesNotMatch(result.stdout, /ip (netns|link|route)/);
  }
});

test('mesh provisioning refuses to replace management routes or foreign devices', () => {
  for (const [probe, expected] of [
    ['endpoint', /overlaps the existing host route/],
    ['connected', /overlaps the existing host route/],
    ['socket', /is in use by a host socket/],
    ['disabled', /forwarding must already be enabled/],
    ['indirect', /is not directly reachable/],
    ['namespace', /namespace exists without an ownership marker/],
    ['link', /host link already exists without an ownership marker/],
  ]) {
    const result = provisioning({ probe });
    assert.ifError(result.error);
    assert.equal(result.status, 1, result.stdout);
    assert.match(result.stderr, expected);
    assert.doesNotMatch(result.stdout, /ip (netns|link|route)/);
  }
  const missingAcknowledgement = provisioning({ dryRun: false, probe: 'unfiltered' });
  assert.ifError(missingAcknowledgement.error);
  assert.equal(missingAcknowledgement.status, 1, missingAcknowledgement.stderr);
  assert.match(missingAcknowledgement.stderr, /--acknowledge-host-forwarding/);
  assert.equal(missingAcknowledgement.stdout, '');
  const teardown = provisioning({ mode: 'teardown', probe: 'namespace' });
  assert.equal(teardown.status, 1);
  assert.match(teardown.stderr, /namespace exists without an ownership marker/);
});

test('mesh provisioning checks numeric route ownership and reports drift', () => {
  function verify(routes, field = 'dev', value = 'cnv-fixt-host') {
    return spawnSync('bash', ['-c', String.raw`
      set -euo pipefail
      source script/lib/mesh_linux_links.sh
      ip() {
        [[ $* == '-N -j -d -4 route show table main exact 198.18.124.1/32' ]] || return 66
        printf '%s\n' "$ROUTES"
      }
      mesh_verify_ipv4_route 198.18.124.1 99 "$@"
    `, 'fixture', field, value], {
      cwd: fileURLToPath(new URL('../..', import.meta.url)),
      encoding: 'utf8',
      env: { ...process.env, ROUTES: JSON.stringify(routes) },
      timeout: 5000,
    });
  }

  const owned = { dst: '198.18.124.1', dev: 'cnv-fixt-host', protocol: '99', scope: '253', type: 'unicast' };
  const variations = [
    verify([owned]),
    verify([{ metric: 20, ...owned, flags: ['onlink'], scope: 'link', type: 1,
      dst: '198.18.124.1/32', prefsrc: '169.254.241.1', pref: 'medium', protocol: 99 }]),
    verify([{ dst: owned.dst, gateway: '192.0.2.2', protocol: '99', dev: 'lab0' }], 'gateway', '192.0.2.2'),
  ];
  for (const result of variations) {
    assert.ifError(result.error);
    assert.equal(result.status, 0, result.stderr);
  }

  for (const routes of [
    [],
    [owned, { ...owned, protocol: 4 }],
    [{ ...owned, dst: '198.18.124.0/24' }],
    [{ ...owned, protocol: 4 }],
    [{ ...owned, dev: 'lab0' }],
    [{ ...owned, scope: 0 }],
    [{ ...owned, type: 'blackhole' }],
    [{ ...owned, gateway: '192.0.2.2' }],
    [{ ...owned, nhid: 20 }],
    [{ ...owned, nexthops: [{ dev: 'lab0' }] }],
  ]) {
    const result = verify(routes);
    assert.ifError(result.error);
    assert.equal(result.status, 1, result.stderr);
    assert.match(result.stderr, /expected: one main-table unicast 198\.18\.124\.1\/32, protocol 99, dev cnv-fixt-host/);
    assert.ok(result.stderr.includes('observed: ' + JSON.stringify(routes)), result.stderr);
  }

  const wrongGateway = verify(
    [{ dst: owned.dst, gateway: '192.0.2.6', protocol: '99' }], 'gateway', '192.0.2.2',
  );
  assert.ifError(wrongGateway.error);
  assert.equal(wrongGateway.status, 1, wrongGateway.stderr);
  assert.match(wrongGateway.stderr, /expected: .*gateway 192\.0\.2\.2/);
  assert.match(wrongGateway.stderr, /observed: .*"gateway":"192\.0\.2\.6"/);
});
