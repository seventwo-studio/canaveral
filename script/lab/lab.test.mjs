import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import {
  existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, symlinkSync, writeFileSync,
} from 'node:fs';
import { join } from 'node:path';
import { test } from 'node:test';
import { fileURLToPath } from 'node:url';

const cli = fileURLToPath(new URL('./lab', import.meta.url));

function fixture(t) {
  // Lima's socket path budget applies even with the fake backend.
  const prefix = process.env.CANAVERAL_LAB_TEST_TMPDIR;
  const root = mkdtempSync(prefix ? `${prefix}/` : '/tmp/cnv-lab-test.');
  t.after(() => rmSync(root, { recursive: true, force: true }));
  const bin = join(root, 'bin');
  mkdirSync(bin);
  const limaHome = root;
  const log = join(root, 'calls');
  const executable = (name, body) => writeFileSync(join(bin, name), body, { mode: 0o755 });
  executable('limactl', `#!/usr/bin/env bash
printf '%s\\0' "$@" >> "$LAB_TEST_CALLS"
case "$2" in
  create)
    mkdir -p "$LIMA_HOME/$4"
    printf 'generated configuration\\n' > "$LIMA_HOME/$4/lima.yaml"
    ;;
  list) printf '%s\\n' "\${LAB_TEST_INSTANCE_STATUS:-Stopped}" ;;
  shell)
    if [[ \${LAB_TEST_COMMAND_STATUS:-0} != 0 ]]; then
      printf 'guest stdout\\n'
      printf 'guest stderr\\n' >&2
      exit "$LAB_TEST_COMMAND_STATUS"
    fi
    if [[ $4 == /opt/canaveral-lab ]]; then
      cat > "$LAB_TEST_ARCHIVE"
    fi
    ;;
esac
`);
  executable('uname', `#!/bin/bash
case "$1" in
  -s) echo Darwin ;;
  -m) echo arm64 ;;
esac
`);
  executable('memory_pressure', '#!/bin/bash\nexit 0\n');
  executable('df', `#!/bin/bash
echo 'Filesystem 1024-blocks Used Available Capacity Mounted on'
echo "disk 100000000 10000000 \${LAB_TEST_FREE_KIB:-90000000} 1% /"
`);
  const env = {
    ...process.env,
    PATH: `${bin}:${process.env.PATH}`,
    CANAVERAL_LAB_HOME: limaHome,
    LAB_TEST_CALLS: log,
    LAB_TEST_ARCHIVE: join(root, 'source.tar'),
  };
  return {
    root,
    executable,
    archive: env.LAB_TEST_ARCHIVE,
    run(args, overrides) {
      return spawnSync(cli, args, { env: { ...env, ...overrides }, encoding: 'utf8' });
    },
    script(name, args, overrides) {
      const path = fileURLToPath(new URL(`./${name}`, import.meta.url));
      return spawnSync(path, args, { env: { ...env, ...overrides }, encoding: 'utf8' });
    },
    calls() {
      return existsSync(log) ? readFileSync(log, 'utf8').split('\0').slice(0, -1) : [];
    },
    instance(name, ownership = 'owned') {
      const dir = join(limaHome, name);
      mkdirSync(dir, { recursive: true });
      const config = join(dir, 'lima.yaml');
      const marker = join(dir, '.canaveral-lab.yaml');
      writeFileSync(config, 'generated configuration\n');
      if (ownership === 'owned') writeFileSync(marker, readFileSync(config));
      if (ownership === 'modified') writeFileSync(marker, 'older configuration\n');
      if (ownership === 'symlinked') symlinkSync(config, marker);
      return dir;
    },
  };
}

test('help and invalid arguments never invoke Lima', t => {
  const lab = fixture(t);
  for (const verb of ['create', 'start', 'stop', 'destroy', 'sync', 'run', 'networks-native', 'mesh-native', 'executor-native']) {
    assert.match(lab.run([verb, '--help']).stdout, /Usage:/);
    assert.equal(lab.run([verb]).status, 2);
  }
  for (const args of [
    ['unknown'], ['unknown', '--help'], ['create', 'cnv-lab-a', '--force'],
    ['start', 'cnv-lab-a', '--force'], ['run', 'cnv-lab-a', 'echo', 'hello'],
    ['run', 'cnv-lab-a', '--root', '--'], ['run', 'cnv-lab-a', '--', ''],
    ['sync', 'cnv-lab-a', '/worktree', 'HEAD', 'extra'],
    ['networks-native', 'cnv-lab-a', '/worktree'],
    ['mesh-native', 'cnv-lab-a', '/worktree'],
    ['executor-native', 'cnv-lab-a', '/worktree'],
  ]) {
    assert.equal(lab.run(args).status, 2, args.join(' '));
  }
  assert.deepEqual(lab.calls(), []);
});

test('instance operations reject unsafe names and unowned or edited guests', t => {
  const lab = fixture(t);
  for (const name of ['', 'default', '--force', 'cnv-lab-', 'cnv-lab-..',
    'cnv-lab-a/b', 'cnv-lab--a', 'cnv-lab-a-', 'cnv-lab-A', 'cnv-lab-' + 'a'.repeat(25)]) {
    assert.equal(lab.run(['stop', name]).status, 2, name);
  }
  for (const ownership of ['foreign', 'modified', 'symlinked']) {
    const name = `cnv-lab-${ownership}`;
    lab.instance(name, ownership);
    for (const args of [
      ['start', name], ['stop', name], ['destroy', name], ['sync', name, lab.root],
      ['run', name, '--root', '--', 'true'],
      ['networks-native', name, lab.root, 'HEAD'],
      ['mesh-native', name, lab.root, 'HEAD'],
      ['executor-native', name, lab.root, 'HEAD'],
    ]) {
      const result = lab.run(args);
      assert.equal(result.status, 1, result.stderr);
      assert.match(result.stderr, /not owned/);
    }
    assert.match(lab.run(['create', name]).stderr, /already exists/);
  }
  assert.deepEqual(lab.calls(), []);
});

test('creation bounds capacity and subsequent lifecycle operations use the owned instance', t => {
  const lab = fixture(t);
  const name = 'cnv-lab-a';
  assert.match(lab.run(['create', name], { LAB_TEST_FREE_KIB: '80000000' }).stderr, /80 GiB/);
  assert.deepEqual(lab.calls(), []);
  lab.instance('cnv-lab-b');
  lab.instance('cnv-lab-c');
  const full = lab.run(['create', name], { LAB_TEST_INSTANCE_STATUS: 'Running' });
  assert.equal(full.status, 1);
  assert.match(full.stderr, /two lab instances/);
  assert.ok(!lab.calls().includes('create'));
  const created = lab.run(['create', name, '--no-nested']);
  assert.equal(created.status, 0, created.stderr);
  assert.equal(lab.run(['stop', name]).status, 0);
  assert.equal(lab.run(['start', name]).status, 0);
  assert.equal(lab.run(['destroy', name]).status, 0);
  const calls = lab.calls();
  assert.ok(calls.includes('--nested-virt=false'));
  assert.ok(!calls.includes('--force'));
  assert.equal(calls.filter(arg => arg === 'shell').length, 1, 'provision only on the first boot');
  for (const verb of ['create', 'start', 'stop', 'delete']) assert.ok(calls.includes(verb));
});

test('cluster profile sizes three guests and reserves host resources', t => {
  const lab = fixture(t);
  lab.executable('ps', '#!/bin/sh\nexit 0\n');
  lab.executable('memory_pressure', '#!/bin/sh\nprintf "System-wide memory free percentage: 91%%\\n"\n');
  lab.executable('sysctl', '#!/bin/sh\ncase "$2" in hw.logicalcpu) echo "${LAB_TEST_CPUS:-14}" ;; hw.memsize) echo 38654705664 ;; vm.loadavg) echo "{ ${LAB_TEST_LOAD:-5.32} 5.50 5.47 }" ;; esac\n');
  const profile = { CANAVERAL_LAB_PROFILE: 'cluster', LAB_TEST_FREE_KIB: '110000000' };
  const create = (name, env = {}) => lab.run(['create', name], { ...profile, ...env });
  assert.match(create('cnv-lab-c1', { LAB_TEST_FREE_KIB: '100000000' }).stderr, /98 GiB/);
  assert.match(create('cnv-lab-c1', { LAB_TEST_CPUS: '9' }).stderr, /four logical CPUs/);
  assert.match(create('cnv-lab-c1', { LAB_TEST_LOAD: '12' }).stderr, /load below 12/);
  assert.equal(create('cnv-lab-c1').status, 0);
  assert.equal(create('cnv-lab-c2', { LAB_TEST_INSTANCE_STATUS: 'Running' }).status, 0);
  assert.equal(create('cnv-lab-c3', { LAB_TEST_INSTANCE_STATUS: 'Running' }).status, 0);
  assert.match(create('cnv-lab-c4', { LAB_TEST_INSTANCE_STATUS: 'Running' }).stderr, /three cluster guests/);
  for (const arg of ['--cpus=2', '--memory=4', '--disk=16', '--nested-virt=false']) {
    assert.equal(lab.calls().filter(call => call === arg).length, 3);
  }
  assert.equal(lab.calls().join(' ').match(/bash -s -- cluster/g)?.length, 3);
  lab.instance('cnv-lab-legacy');
  assert.match(create('cnv-lab-c4').stderr, /dedicated Lima home/);
});

test('cluster provisioning supplies network tools and persists IPv4 forwarding', t => {
  const lab = fixture(t);
  const provision = fileURLToPath(new URL('./provision.sh', import.meta.url));
  lab.executable('sudo', `#!/bin/bash
printf '%s\\n' "$@" >> "$LAB_TEST_PROVISION"
case "$2" in
  tee) cat >> "$LAB_TEST_PROVISION" ;;
  install) exit 47 ;;
esac
`);
  const provisionCalls = profile => {
    const calls = join(lab.root, profile);
    const result = spawnSync('bash', [provision, profile], {
      env: {
        ...process.env,
        PATH: `${join(lab.root, 'bin')}:${process.env.PATH}`,
        LAB_TEST_PROVISION: calls,
      },
      encoding: 'utf8',
    });
    assert.equal(result.status, 47, result.stderr);
    return readFileSync(calls, 'utf8').trim().split('\n');
  };
  const cluster = provisionCalls('cluster');
  const standard = provisionCalls('default');
  for (const name of ['iproute2', 'iputils-ping', 'kmod', 'tcpdump', 'wireguard-tools', 'xxd']) {
    assert.ok(cluster.includes(name));
    assert.ok(standard.includes(name));
  }
  for (const name of ['e2fsprogs', 'util-linux', 'nftables', 'conntrack', 'iputils-arping']) {
    assert.ok(cluster.includes(name));
    assert.ok(!standard.includes(name));
  }
  const sysctl = '/etc/sysctl.d/90-canaveral-lab-mesh.conf';
  const tee = cluster.indexOf('tee');
  assert.ok(tee >= 0);
  assert.deepEqual(cluster.slice(tee, tee + 3), ['tee', sysctl, 'net.ipv4.ip_forward = 1']);
  const apply = cluster.indexOf('sysctl');
  assert.ok(apply > tee);
  assert.deepEqual(cluster.slice(apply, apply + 3), ['sysctl', '-p', sysctl]);
  assert.ok(!standard.includes(sysctl));
});

test('HTTP forwarding uses only an owned guest and one foreground loopback tunnel', t => {
  const lab = fixture(t);
  const instance = lab.instance('cnv-lab-a');
  writeFileSync(join(instance, 'ssh.known_hosts'), '');
  writeFileSync(join(lab.root, 'identity'), '');
  lab.executable('limactl', '#!/bin/sh\njq -cn --arg identity "$LIMA_HOME/identity" --arg address "${LAB_TEST_SSH_ADDRESS:-127.0.0.1}" \'{status:"Running",sshAddress:$address,sshLocalPort:22022,IdentityFile:$identity,config:{user:{name:"guest"}}}\'\n');
  lab.executable('ssh', '#!/bin/sh\nprintf "%s\\0" ssh "$@" >> "$LAB_TEST_CALLS"\nexit 47\n');
  assert.equal(lab.run(['forward', 'cnv-lab-a', '0', '8080']).status, 2);
  assert.equal(lab.run(['forward', 'cnv-lab-a', '18080', '65536']).status, 2);
  assert.equal(lab.run(['forward', 'cnv-lab-foreign', '18080', '8080']).status, 1);
  const command = ['forward', 'cnv-lab-a', '18080', '8080'];
  assert.match(lab.run(command, { LAB_TEST_SSH_ADDRESS: '0.0.0.0' }).stderr, /loopback SSH/);
  assert.deepEqual(lab.calls(), []);
  assert.equal(lab.run(command).status, 47);
  const ssh = lab.calls();
  assert.deepEqual(ssh.slice(0, 5), ['ssh', '-F', '/dev/null', '-N', '-T']);
  assert.deepEqual(ssh.slice(-3), ['-L', '127.0.0.1:18080:127.0.0.1:8080', 'guest@127.0.0.1']);
  assert.ok(ssh.includes('ExitOnForwardFailure=yes'));
  assert.ok(ssh.includes('StrictHostKeyChecking=yes'));
  assert.ok(!ssh.includes('-f'));
});

test('cluster recipe is read-only and runtime installation is sent only to an owned guest', t => {
  const lab = fixture(t);
  const recipe = lab.run(['cluster']);
  assert.equal(recipe.status, 0);
  assert.match(recipe.stdout, /host-executor/);
  assert.match(recipe.stdout, /service create/);
  assert.match(recipe.stdout, /cargo build --locked -p canaverald/);
  assert.match(recipe.stdout, /require exactly 200/);
  assert.equal(lab.run(['container-runtime', 'cnv-lab-foreign']).status, 1);
  assert.deepEqual(lab.calls(), []);
  lab.instance('cnv-lab-a');
  assert.equal(lab.run(['container-runtime', 'cnv-lab-a']).status, 0);
  assert.deepEqual(lab.calls(), ['--tty=false', 'shell', '--workdir', '/opt/canaveral-lab/source', 'cnv-lab-a', 'bash', '-s']);
});

test('run preserves arguments, stdout, stderr and the guest exit status', t => {
  const lab = fixture(t);
  lab.instance('cnv-lab-a');
  lab.instance('cnv-lab-b');
  const args = ['command', '--flag', "one 'argument'; $HOME", ''];
  for (const [name, options, entry] of [
    ['cnv-lab-a', [], ['env']],
    ['cnv-lab-b', ['--root'], ['sudo', '-n', '--', 'env']],
  ]) {
    const result = lab.run(['run', name, ...options, '--', ...args], { LAB_TEST_COMMAND_STATUS: '23' });
    assert.equal(result.status, 23);
    assert.equal(result.stdout, 'guest stdout\n');
    assert.equal(result.stderr, 'guest stderr\n');
    const calls = lab.calls();
    const envStart = calls.lastIndexOf(name) + 1;
    assert.deepEqual(calls.slice(envStart, envStart + entry.length), entry);
    assert.ok(calls.includes('CARGO_TARGET_DIR=/opt/canaveral-lab/target'));
    assert.deepEqual(calls.slice(-args.length), args);
  }
});

test('sync archives source edits without Git metadata or ignored build products', t => {
  const lab = fixture(t);
  lab.instance('cnv-lab-a');
  const worktree = join(lab.root, 'worktree with spaces');
  mkdirSync(worktree);
  assert.equal(spawnSync('git', ['init', '-q', worktree]).status, 0);
  writeFileSync(join(worktree, '.gitignore'), 'target/\n');
  writeFileSync(join(worktree, 'source file'), 'edited\n');
  mkdirSync(join(worktree, 'target'));
  writeFileSync(join(worktree, 'target', 'build-product'), 'omit\n');
  const synced = lab.run(['sync', 'cnv-lab-a', worktree]);
  assert.equal(synced.status, 0, synced.stderr);
  const members = spawnSync('tar', ['-tf', lab.archive], { encoding: 'utf8' });
  assert.equal(members.status, 0, members.stderr);
  assert.deepEqual(members.stdout.trim().split('\n').sort(), ['./.gitignore', './source file']);
});

function runPinnedFixture(t, verb) {
  const lab = fixture(t);
  const name = 'cnv-lab-a';
  lab.instance(name);
  const worktree = join(lab.root, 'fixture source');
  mkdirSync(worktree);
  const git = (...args) => {
    const result = spawnSync('git', args, { cwd: worktree, encoding: 'utf8' });
    assert.equal(result.status, 0, result.stderr);
    return result.stdout.trim();
  };
  git('init', '-q');
  writeFileSync(join(worktree, 'fixture'), 'pinned\n');
  git('add', 'fixture');
  const tree = git('write-tree');
  const ref = git('-c', 'user.name=Lab Fixture', '-c', 'user.email=lab@example.invalid',
    '-c', 'commit.gpgsign=false', 'commit-tree', tree, '-m', 'Fixture source');
  writeFileSync(join(worktree, 'fixture'), 'unsynced edit\n');

  const result = lab.run([verb, name, worktree, ref]);
  assert.equal(result.status, 0, result.stderr);
  const source = spawnSync('tar', ['-xOf', lab.archive, 'fixture'], { encoding: 'utf8' });
  assert.equal(source.status, 0, source.stderr);
  assert.equal(source.stdout, 'pinned\n');
  const calls = lab.calls();
  assert.deepEqual(calls.filter(arg => ['shell', 'start', 'stop'].includes(arg)), ['shell', 'shell']);
  assert.equal(calls[calls.lastIndexOf(name) + 1], 'env');
  return calls;
}

test('networks-native runs the hosted packet fixture on a pinned guest snapshot', t => {
  const calls = runPinnedFixture(t, 'networks-native');
  assert.deepEqual(calls.slice(calls.indexOf('CNV_NETWORK_FIXTURE=1')), [
    'CNV_NETWORK_FIXTURE=1', 'cargo', 'test', '-p', 'canaveral-network',
    '--features', 'native-fixture', '--test', 'project_network_native', '--locked',
  ]);
});

test('mesh-native runs the hosted mesh wire job on a pinned guest snapshot', t => {
  const calls = runPinnedFixture(t, 'mesh-native');
  assert.deepEqual(calls.slice(-3, -1), ['bash', '-ec']);
  assert.deepEqual(calls.at(-1).trim().split('\n').map(line => line.trim()), [
    'npm --prefix script/core ci --ignore-scripts --no-audit --no-fund',
    'node --test script/core/linux-mesh-fixture.test.mjs',
    'bash script/test_mesh_linux.sh',
    'cargo test -p canaverald --locked --test mesh_linux_wire -- --ignored --nocapture',
    'node script/core/check-coverage.mjs --job core/linux-mesh-wire',
  ]);
});

test('executor-native runs the enrolled host fixture in guest scratch space', t => {
  const calls = runPinnedFixture(t, 'executor-native');
  assert.deepEqual(calls.slice(-3, -1), ['bash', '-ec']);
  assert.deepEqual(calls.at(-1).trim().split('\n').map(line => line.trim()), [
    'npm --prefix script/core ci --ignore-scripts --no-audit --no-fund',
    'scratch=$(mktemp -d)',
    'trap \'rmdir -- "$scratch"\' EXIT',
    'TMPDIR="$scratch" bash script/core/host-executor-fixture.sh',
  ]);
});

test('project probe validates arguments before Lima and runs only in an owned guest', t => {
  const lab = fixture(t);
  const service = '0bed92ad-3c8b-41c8-a49d-1d723669b988';
  const namespace = `org-${'a'.repeat(32)}`;
  const help = lab.script('project-probe.sh', ['--help']);
  assert.equal(help.status, 0);
  assert.match(help.stdout, /Usage:.*SERVICE_ID/);
  for (const args of [
    [], ['cnv-lab-a', namespace], ['cnv-lab-a', 'org-A', service],
    ['cnv-lab-a', namespace, 'svc'], ['cnv-lab-a', namespace, service, '0'],
    ['cnv-lab-a', namespace, service, '3601'], ['cnv-lab-a', namespace, service, '5', '0'],
    ['cnv-lab-a', namespace, service, '5', '0.09'], ['cnv-lab-a', namespace, service, '5', '10.001'],
    ['cnv-lab-a', namespace, service, '5', '0.2500'], ['cnv-lab-a', namespace, service, '5', '.5'],
    ['cnv-lab-a', namespace, service, '5', '11'], ['cnv-lab-a', namespace, service, '5', '1', 'extra'],
    ['cnv-lab-', namespace, service],
  ]) {
    assert.equal(lab.script('project-probe.sh', args).status, 2, args.join(' '));
  }
  assert.equal(lab.script('project-probe.sh', ['cnv-lab-a', namespace, service], {
    CANAVERAL_LAB_CONTAINERD_SOCKET: 'relative.sock',
  }).status, 2);
  lab.instance('cnv-lab-foreign', 'foreign');
  const foreign = lab.script('project-probe.sh', ['cnv-lab-foreign', namespace, service]);
  assert.equal(foreign.status, 1);
  assert.match(foreign.stderr, /not owned/);
  assert.deepEqual(lab.calls(), []);
  lab.instance('cnv-lab-a');
  assert.equal(lab.script('project-probe.sh', ['cnv-lab-a', namespace, service, '3']).status, 0);
  const calls = lab.calls();
  const guest = calls.indexOf('cnv-lab-a');
  assert.deepEqual(calls.slice(guest + 1, guest + 4), ['sudo', '-n', '--']);
  assert.deepEqual(calls.slice(-9), ['bash', '-s', '--', namespace, service, '3', '3000',
    '/var/lib/canaveral-host/run/containerd.sock', '/opt/canaveral-container-runtime/bin/ctr']);
  for (const [queries, interval, milliseconds] of [['1200', '0.25', '250'], ['3600', '10', '10000'], ['1', '0.1', '100'], ['2', '08.5', '8500']]) {
    assert.equal(lab.script('project-probe.sh', ['cnv-lab-a', namespace, service, queries, interval]).status, 0);
    assert.deepEqual(lab.calls().slice(-6, -2), [namespace, service, queries, milliseconds]);
  }
});

test('HTTP capture requires DNS, GET and 200 and never overwrites evidence', t => {
  const lab = fixture(t);
  lab.executable('tcpdump', '#!/bin/sh\nprintf "%s\\n" "$LAB_TEST_DECODED"\n');
  const output = join(lab.root, 'evidence');
  const help = lab.script('capture-http.sh', ['--help']);
  assert.equal(help.status, 0);
  assert.match(help.stdout, /UDP 53/);
  for (const args of [
    [], ['cnv-lab-a', output], ['cnv-lab-a', output, '10.81.0.256'],
    ['cnv-lab-a', output, '10.81.0'], ['cnv-lab-a', output, '10.81.0.194', '9'],
    ['cnv-lab-a', output, '10.81.0.194', '601'], ['cnv-lab-a', '', '10.81.0.194'],
  ]) {
    assert.equal(lab.script('capture-http.sh', args).status, 2, args.join(' '));
  }
  assert.equal(existsSync(output), false);
  lab.instance('cnv-lab-foreign', 'foreign');
  assert.equal(lab.script('capture-http.sh', ['cnv-lab-foreign', join(lab.root, 'foreign'), '10.81.0.194']).status, 1);
  assert.deepEqual(lab.calls(), []);
  lab.instance('cnv-lab-a');
  const query = 'IP 10.81.0.195.40521 > 10.81.0.193.53: 38982+ A? svc-x.cnv. (62)';
  const answer = 'IP 10.81.0.193.53 > 10.81.0.195.40521: 38982* 1/0/0 A 10.81.0.194 (78)';
  const http = `${query}\n${answer}\nGET / HTTP/1.1\nHTTP/1.1 200 OK`;
  const dnsOnly = lab.script('capture-http.sh', ['cnv-lab-a', join(lab.root, 'dns-only'), '10.81.0.194', '30'], {
    LAB_TEST_DECODED: `${query}\n${answer}`,
  });
  assert.equal(dnsOnly.status, 1);
  assert.match(dnsOnly.stderr, /lacks: GET HTTP\/1\.1 200 OK/);
  assert.deepEqual(lab.calls().slice(-5), ['bash', '-s', '--', '10.81.0.194', '30']);
  const complete = lab.script('capture-http.sh', ['cnv-lab-a', output, '10.81.0.194'], { LAB_TEST_DECODED: http });
  assert.equal(complete.status, 0, complete.stderr);
  assert.match(complete.stdout, /HTTP\/1\.1 200 OK/);
  assert.equal(lab.calls().at(-1), '120');
  const before = lab.calls().length;
  const again = lab.script('capture-http.sh', ['cnv-lab-a', output, '10.81.0.194'], { LAB_TEST_DECODED: http });
  assert.equal(again.status, 1);
  assert.equal(lab.calls().length, before);
});

test('Apple rehearsal requires caller-provided signing before host operations', () => {
  const apple = fileURLToPath(new URL('./apple', import.meta.url));
  assert.match(spawnSync(apple, ['--help'], { encoding: 'utf8' }).stdout, /Usage:/);
  assert.equal(spawnSync(apple, [], { encoding: 'utf8' }).status, 2);
  const env = { ...process.env, CNV_APPLE_SIGN_IDENTITY: '' };
  const missing = spawnSync(apple, ['/missing', 'HEAD', '/missing'], { env, encoding: 'utf8' });
  assert.equal(missing.status, 1);
  assert.match(missing.stderr, /CNV_APPLE_SIGN_IDENTITY is required/);
  const adhoc = spawnSync(apple, ['/missing', 'HEAD', '/missing'], {
    env: { ...env, CNV_APPLE_SIGN_IDENTITY: '-' }, encoding: 'utf8',
  });
  assert.equal(adhoc.status, 1);
  assert.match(adhoc.stderr, /development signing identity is required/);
});

test('Apple rehearsal validates relay modes before signing', () => {
  const apple = fileURLToPath(new URL('./apple', import.meta.url));
  const env = { ...process.env, CNV_APPLE_SIGN_IDENTITY: '' };
  for (const mode of ['exchange', 'half-close', 'late-close', 'control', 'all']) {
    const result = spawnSync(apple, ['/missing', 'HEAD', '/missing', mode], { env, encoding: 'utf8' });
    assert.equal(result.status, 1);
    assert.match(result.stderr, /CNV_APPLE_SIGN_IDENTITY is required/);
  }
  const invalid = spawnSync(apple, ['/missing', 'HEAD', '/missing', 'invalid'], { env, encoding: 'utf8' });
  assert.equal(invalid.status, 2);
  assert.match(invalid.stderr, /exchange\|half-close\|late-close\|control\|all/);
});

test('Apple readiness requires root mount followed by guest userspace', () => {
  const rule = fileURLToPath(new URL('./apple-ready.awk', import.meta.url));
  const check = input => spawnSync('awk', ['-f', rule], { input, encoding: 'utf8' }).status;
  const mounted = '[1.467] EXT4-fs (vda1): mounted filesystem uuid ro\n';
  const systemd = '[1.535] systemd[1]: systemd 255.4 running in system mode\n';
  assert.equal(check(systemd + mounted), 1);
  assert.equal(check(mounted + 'Linux version 6.8\n'), 1);
  assert.equal(check(mounted + systemd), 0);
  assert.equal(check(mounted + 'CANAVERAL_LAB_GUEST_READY\n'), 0);
});

test('macOS rehearsal budgets the restore, guest disk and free-space floor', () => {
  const apple = fileURLToPath(new URL('./apple', import.meta.url));
  const plan = (free, restore) => spawnSync(apple, ['macos-plan', free, restore], { encoding: 'utf8' });
  assert.equal(plan('69206016', '0').status, 0);
  assert.equal(plan('69206016', '1').status, 1);
  assert.equal(plan('69206017', '1').status, 0);
  assert.equal(plan('69206017', '1025').status, 1);
  assert.equal(plan('69206018', '1025').status, 0);
  assert.match(plan('69206016', '3G').stderr, /plan expects free KiB and IPSW bytes/);
});

test('macOS split budget reserves the internal IPSW copy and the external floor', () => {
  const apple = fileURLToPath(new URL('./apple', import.meta.url));
  const plan = (internal, external) => spawnSync(apple, [
    'macos-split-plan', internal, external, '25595954706',
  ], { encoding: 'utf8' });
  assert.equal(plan('94202066', '147849216').status, 0);
  assert.match(plan('94202065', '147849216').stderr, /split disk budget/);
  assert.match(plan('94202066', '147849215').stderr, /split disk budget/);
});

test('macOS slot provisioning keeps the full supplied root inventory', (t) => {
  const root = mkdtempSync('/tmp/cnv-slot-roots-test.');
  t.after(() => rmSync(root, { recursive: true, force: true }));
  const file = join(root, 'roots.json');
  const apple = fileURLToPath(new URL('./apple', import.meta.url));
  const run = join(root, 'run');
  const inventory = text => {
    writeFileSync(file, text, { mode: 0o600 });
    return spawnSync(apple, ['macos-slot-roots', file, run], { encoding: 'utf8' });
  };
  const merged = inventory(JSON.stringify({ roots: ['/other pool', '/older', run] }));
  assert.equal(merged.status, 0, merged.stderr);
  assert.deepEqual(JSON.parse(merged.stdout).roots, ['/older', '/other pool', run].sort());
  assert.deepEqual(JSON.parse(inventory('{"roots":[]}').stdout), { roots: [run] });
  assert.equal(inventory('{"roots":["relative"]}').status, 5);
  assert.equal(inventory('{"roots":["/valid",null]}').status, 5);
  assert.equal(inventory('{"roots":[]} {"roots":[]}').status, 5);
});

test('Apple evidence keeps only helper lifecycle events for the requested PID', () => {
  const filter = fileURLToPath(new URL('./apple-events.jq', import.meta.url));
  const events = [
    { timestamp: 't1', processID: 42, eventMessage: 'installer callback succeeded; state=2 progress=1.0', path: '/private/data' },
    { timestamp: 't2', processID: 42, eventMessage: 'install guest-stop delegate called' },
    { timestamp: 't3', processID: 42, eventMessage: 'checking for install halt; framework state=1' },
    { timestamp: 't4', processID: 42, eventMessage: 'launcher loss source: control pipe ended' },
    { timestamp: 't5', processID: 42, eventMessage: 'installer callback succeeded; state=2 progress=/private/data' },
    { timestamp: 't6', processID: 11, eventMessage: 'installer callback succeeded; state=2 progress=1.0' },
    { timestamp: 't7', processID: 42, eventMessage: 'framework stop proof persisted' },
  ];
  const collect = category => {
    const result = spawnSync('jq', ['-c', '--argjson', 'pid', '42', '--arg', 'category', category, '-f', filter], {
      input: events.map(event => JSON.stringify(event)).join('\n'), encoding: 'utf8',
    });
    assert.equal(result.status, 0, result.stderr);
    return result.stdout.trim().split('\n').map(line => JSON.parse(line));
  };
  assert.deepEqual(collect('install'), events.slice(0, 3).map(({ timestamp, processID, eventMessage }) =>
    ({ timestamp, processID, category: 'install', eventMessage })));
  assert.deepEqual(collect('fence').map(event => event.timestamp), ['t4', 't7']);
});

test('macOS host budget reserves each guest and enforces the load bound', () => {
  const host = fileURLToPath(new URL('./apple-host', import.meta.url));
  const budget = (free, load, guests) => spawnSync(host, [
    'budget', '34359738368', free, load, guests,
  ], { encoding: 'utf8' });
  const atFloor = budget('90', '11.99', '2');
  assert.equal(atFloor.status, 0, atFloor.stderr);
  assert.match(atFloor.stdout, /Projected after 2 guest\(s\) at 8 GiB: 40\.00%/);
  assert.equal(budget('89', '11.99', '2').status, 1);
  assert.equal(budget('89', '11.99', '1').status, 0);
  assert.equal(budget('90', '12', '2').status, 1);
  assert.equal(budget('90', 'unknown', '2').status, 2);
});

test('macOS split disk guard checks both volumes even when the internal check fails', (t) => {
  const root = mkdtempSync('/tmp/cnv-split-disk-test.');
  t.after(() => rmSync(root, { recursive: true, force: true }));
  const disk = fileURLToPath(new URL('./apple-disk', import.meta.url));
  writeFileSync(join(root, 'df'), '#!/bin/sh\nprintf "header\\nvolume size used %s capacity mount\\n" "$2"\n', { mode: 0o755 });
  const env = { ...process.env, PATH: `${root}:${process.env.PATH}` };
  const sample = (internal, external) => spawnSync(disk, ['sample', internal, external], { env, encoding: 'utf8' });
  assert.equal(sample('15728640', '104857600').status, 0);
  assert.match(sample('15728640', '104857599').stderr, /100 GiB running floor \(external\)/);
  const both = sample('15728639', '104857599');
  assert.equal(both.status, 1);
  assert.match(both.stdout, /internal available KiB: 15728639/);
  assert.match(both.stdout, /external available KiB: 104857599/);
  assert.match(both.stderr, /15 GiB running floor \(internal\)/);
});

test('macOS disk guard refuses low or unreadable space and records samples', (t) => {
  const root = mkdtempSync('/tmp/cnv-disk-test.');
  t.after(() => rmSync(root, { recursive: true, force: true }));
  const disk = fileURLToPath(new URL('./apple-disk', import.meta.url));
  const free = join(root, 'free');
  const marker = join(root, 'started');
  const log = join(root, 'disk.log');
  writeFileSync(join(root, 'df'), '#!/bin/sh\nprintf "header\\nvolume size used %s capacity mount\\n" "$(cat "$FREE")"\n', { mode: 0o755 });
  const env = { ...process.env, FREE: free, PATH: `${root}:${process.env.PATH}` };
  const watch = () => spawnSync(disk, [
    'watch', root, log, process.execPath, '-e', `
      const { writeFileSync } = require('node:fs');
      process.on('SIGTERM', () => {
        writeFileSync(process.argv[1], 'stopped');
        process.exit(0);
      });
      writeFileSync(process.argv[1], 'started');
      writeFileSync(process.env.FREE, '15728639');
      setInterval(() => {}, 1000);
    `, marker,
  ], { env, encoding: 'utf8', timeout: 29000 });
  writeFileSync(free, 'invalid');
  const malformed = spawnSync(disk, ['sample', root], { env, encoding: 'utf8' });
  assert.equal(malformed.status, 1);
  assert.match(malformed.stderr, /Cannot read available disk space/);
  writeFileSync(free, '15728639');
  assert.equal(watch().status, 1);
  assert.equal(existsSync(marker), false);
  writeFileSync(free, '15728640');
  const stopped = watch();
  assert.ifError(stopped.error);
  assert.equal(stopped.status, 1);
  assert.equal(readFileSync(marker, 'utf8'), 'stopped');
  assert.match(readFileSync(log, 'utf8'), /15728640[\s\S]+15728639[\s\S]+below the 15 GiB/);
});

test('macOS restore fetch requires caller-provided signing before host operations', () => {
  const apple = fileURLToPath(new URL('./apple', import.meta.url));
  const env = { ...process.env };
  delete env.CNV_APPLE_SIGN_IDENTITY;
  const run = spawnSync(apple, ['macos-fetch', '/absent'], { env, encoding: 'utf8' });
  assert.equal(run.status, 1);
  assert.match(run.stderr, /CNV_APPLE_SIGN_IDENTITY is required/);
});

test('macOS restore staging requires Mac and refuses to replace a destination', (t) => {
  if (process.platform !== 'darwin') {
    const apple = fileURLToPath(new URL('./apple', import.meta.url));
    const run = spawnSync(apple, ['source', 'ref', 'evidence', 'macos', 'image', 'a'.repeat(64)], {
      env: { ...process.env, CNV_APPLE_SIGN_IDENTITY: 'fixture' }, encoding: 'utf8',
    });
    assert.equal(run.status, 1);
    assert.match(run.stderr, /non-root user on an Apple silicon Mac/);
    return;
  }
  const root = mkdtempSync('/tmp/cnv-clone-test.');
  t.after(() => rmSync(root, { recursive: true, force: true }));
  const swift = fileURLToPath(new URL('./apple-restore.swift', import.meta.url));
  const tool = join(root, 'apple-restore');
  const build = spawnSync('swiftc', ['-parse-as-library', '-module-cache-path', join(root, 'cache'), swift, '-o', tool], { encoding: 'utf8' });
  assert.equal(build.status, 0, build.stderr);
  const source = join(root, 'source');
  const destination = join(root, 'destination');
  writeFileSync(source, 'source data');
  const clone = () => spawnSync(tool, ['clone', source, destination], { encoding: 'utf8' });
  const staged = clone();
  assert.equal(staged.status, 0, staged.stderr);
  assert.match(staged.stdout, /same volume and clonefile succeeded/);
  assert.equal(readFileSync(destination, 'utf8'), 'source data');
  writeFileSync(destination, 'existing data');
  const refused = clone();
  assert.equal(refused.status, 1);
  assert.match(refused.stderr, /clonefile failed/);
  assert.equal(readFileSync(destination, 'utf8'), 'existing data');
  assert.equal(readFileSync(source, 'utf8'), 'source data');
});
