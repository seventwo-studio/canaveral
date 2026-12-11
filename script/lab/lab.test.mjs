import assert from 'node:assert/strict';
import { spawn, spawnSync } from 'node:child_process';
import {
  chmodSync, copyFileSync, existsSync, linkSync, mkdirSync, mkdtempSync, readFileSync, renameSync,
  rmSync, realpathSync, statSync, symlinkSync, unlinkSync, writeFileSync,
} from 'node:fs';
import { join } from 'node:path';
import { test } from 'node:test';
import { fileURLToPath } from 'node:url';

// Every test drives the harness against limactl.stub. None starts Lima or a VM.
const cli = fileURLToPath(new URL('./lab', import.meta.url));
const stub = fileURLToPath(new URL('./limactl.stub', import.meta.url));
const template = readFileSync(new URL('./ubuntu.yaml', import.meta.url), 'utf8');
const pinnedNetworks = fileURLToPath(new URL('./networks.yaml', import.meta.url));
const provisionScript = fileURLToPath(new URL('./provision.sh', import.meta.url));
const GiB = 1024 ** 3;
const token = 'ab'.repeat(16);

function fixture(t) {
  // Lima's socket path budget applies even with the fake backend.
  const prefix = process.env.CANAVERAL_LAB_TEST_TMPDIR;
  const root = mkdtempSync(prefix ? `${prefix}/` : '/tmp/cnv-lab-test.');
  t.after(() => rmSync(root, { recursive: true, force: true }));
  const bin = join(root, 'bin');
  mkdirSync(bin);
  const limaHome = join(root, 'h');
  mkdirSync(limaHome, { mode: 0o700 });
  writeFileSync(join(limaHome, '.canaveral-lab-home'), '');
  const log = join(root, 'calls');
  const executable = (name, body) => writeFileSync(join(bin, name), body, { mode: 0o755 });
  copyFileSync(stub, join(bin, 'limactl'));
  chmodSync(join(bin, 'limactl'), 0o755);
  executable('uname', `#!/bin/bash
case "$1" in
  -s) echo Darwin ;;
  -m) echo arm64 ;;
esac
`);
  executable('memory_pressure', '#!/bin/sh\nprintf "System-wide memory free percentage: %s%%\\n" "${LAB_TEST_MEMORY_FREE:-91}"\n');
  executable('sysctl', '#!/bin/sh\ncase "$2" in hw.logicalcpu) echo "${LAB_TEST_CPUS:-14}" ;; hw.memsize) echo 38654705664 ;; vm.loadavg) echo "{ ${LAB_TEST_LOAD:-5.32} 5.50 5.47 }" ;; esac\n');
  executable('ps', '#!/bin/sh\nexit 0\n');
  executable('df', `#!/bin/bash
echo 'Filesystem 1024-blocks Used Available Capacity Mounted on'
echo "disk 100000000 10000000 \${LAB_TEST_FREE_KIB:-90000000} 1% /"
`);
  const env = {
    ...process.env,
    PATH: `${bin}:${process.env.PATH}`,
    CANAVERAL_LAB_HOME: limaHome,
    CANAVERAL_LAB_PROFILE: 'default',
    LAB_TEST_CALLS: log,
    LAB_TEST_ARCHIVE: join(root, 'source.tar'),
    LAB_TEST_HANG_MARKER: join(root, 'hung'),
    LAB_TEST_PROVISION_INPUT: join(root, 'provision-input'),
  };
  return {
    root,
    home: limaHome,
    executable,
    archive: env.LAB_TEST_ARCHIVE,
    provisionInput: env.LAB_TEST_PROVISION_INPUT,
    path: (...parts) => join(limaHome, ...parts),
    run(args, overrides) {
      return spawnSync(cli, args, { env: { ...env, ...overrides }, encoding: 'utf8' });
    },
    // Start the harness, wait until the stub reaches the named hang point and
    // deliver SIGTERM, as an operator's interrupt would.
    async interrupt(args, overrides) {
      rmSync(env.LAB_TEST_HANG_MARKER, { force: true });
      const child = spawn(cli, args, { env: { ...env, ...overrides }, stdio: ['ignore', 'pipe', 'pipe'] });
      let stderr = '';
      child.stderr.setEncoding('utf8').on('data', chunk => { stderr += chunk; });
      child.stdout.resume();
      const closed = new Promise(resolve => child.on('close', (status, signal) => resolve({ status, signal })));
      const deadline = Date.now() + 15_000;
      while (!existsSync(env.LAB_TEST_HANG_MARKER)) {
        if (Date.now() > deadline || child.exitCode !== null) {
          child.kill('SIGKILL');
          throw new Error(`the harness did not reach the hang point: ${stderr}`);
        }
        await new Promise(resolve => setTimeout(resolve, 20));
      }
      child.kill('SIGTERM');
      // The stub sleeps for 60 s; output closes promptly only if the harness
      // ended the limactl process it was supervising.
      let timer;
      const outlived = new Promise((_, reject) => { timer = setTimeout(() => reject(new Error(`limactl outlived the interrupted harness: ${stderr}`)), 10_000); });
      try {
        return { ...(await Promise.race([closed, outlived])), stderr };
      } finally {
        clearTimeout(timer);
      }
    },
    script(name, args, overrides) {
      const path = fileURLToPath(new URL(`./${name}`, import.meta.url));
      return spawnSync(path, args, { env: { ...env, ...overrides }, encoding: 'utf8' });
    },
    calls() {
      return existsSync(log) ? readFileSync(log, 'utf8').split('\0').slice(0, -1) : [];
    },
    leakedEnvironment() {
      return existsSync(`${log}.env`) ? readFileSync(`${log}.env`, 'utf8') : '';
    },
    instance(name, ownership = 'owned', { state = 'ready', profile = 'default' } = {}) {
      const dir = join(limaHome, name);
      mkdirSync(dir, { recursive: true, mode: 0o700 });
      const tokened = !['foreign', 'untokened'].includes(ownership);
      writeFileSync(join(dir, 'lima.yaml'), tokened ? `${template}message: canaveral-lab-owner-${token}\n` : template);
      const stamp = value => `token ${value}\nprofile ${profile}\nnested ${profile === 'cluster' ? 'false' : 'true'}\n`;
      const owner = join(dir, '.canaveral-lab-owner');
      if (ownership === 'owned' || ownership === 'untokened') writeFileSync(owner, stamp(token));
      if (ownership === 'modified') writeFileSync(owner, stamp('cd'.repeat(16)));
      if (ownership === 'symlinked') {
        writeFileSync(join(dir, 'stamp'), stamp(token));
        symlinkSync(join(dir, 'stamp'), owner);
      }
      writeFileSync(join(dir, '.canaveral-lab-state'), `state ${state}\n`);
      if (state === 'ready') writeFileSync(join(dir, '.canaveral-lab-provisioned'), '');
      if (profile === 'cluster') {
        writeFileSync(join(dir, '.test-shape'), JSON.stringify({ cpus: 2, memory: 4 * GiB, disk: 16 * GiB, nested: false }));
      }
      return dir;
    },
  };
}

const read = path => readFileSync(path, 'utf8');
const stateOf = dir => read(join(dir, '.canaveral-lab-state')).trim();

test('help and invalid arguments never invoke Lima', t => {
  const lab = fixture(t);
  for (const verb of ['create', 'start', 'stop', 'destroy', 'clean', 'sync', 'run', 'networks-native', 'mesh-native', 'executor-native']) {
    assert.match(lab.run([verb, '--help']).stdout, /Usage:/);
    assert.equal(lab.run([verb]).status, 2);
  }
  for (const args of [
    ['unknown'], ['unknown', '--help'], ['create', 'cnv-lab-a', '--force'],
    ['start', 'cnv-lab-a', '--force'], ['run', 'cnv-lab-a', 'echo', 'hello'],
    ['run', 'cnv-lab-a', '--root', '--'], ['run', 'cnv-lab-a', '--', ''],
    ['sync', 'cnv-lab-a', '/worktree', 'HEAD', 'extra'], ['list', 'cnv-lab-a'],
    ['networks-native', 'cnv-lab-a', '/worktree'],
    ['mesh-native', 'cnv-lab-a', '/worktree'],
    ['executor-native', 'cnv-lab-a', '/worktree'],
  ]) {
    assert.equal(lab.run(args).status, 2, args.join(' '));
  }
  assert.deepEqual(lab.calls(), []);
});

// Invariant II: only instances whose stamp matches the token in their own lima.yaml.
test('instance operations reject unsafe names and unowned or edited guests', t => {
  const lab = fixture(t);
  for (const name of ['', 'default', '--force', 'cnv-lab-', 'cnv-lab-..',
    'cnv-lab-a/b', 'cnv-lab--a', 'cnv-lab-a-', 'cnv-lab-A', 'cnv-lab-' + 'a'.repeat(25)]) {
    assert.equal(lab.run(['stop', name]).status, 2, name);
  }
  for (const ownership of ['foreign', 'modified', 'symlinked', 'untokened']) {
    const name = `cnv-lab-${ownership}`;
    lab.instance(name, ownership);
    for (const args of [
      ['start', name], ['stop', name], ['destroy', name], ['clean', name], ['sync', name, lab.root],
      ['run', name, '--root', '--', 'true'], ['container-runtime', name],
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
  assert.ok(!lab.calls().some(arg => ['start', 'stop', 'delete', 'shell'].includes(arg)));
});

// Invariant I: the harness creates a private home and refuses any home in
// which Lima would merge configuration the template does not define.
test('lab home is created private and refused when Lima would merge other configuration', t => {
  const lab = fixture(t);
  const fresh = join(lab.root, 'new');
  const created = lab.run(['create', 'cnv-lab-a'], { CANAVERAL_LAB_HOME: fresh, LIMA_SSH_OVER_VSOCK: 'true', LIMACTL_DEBUG: '1' });
  assert.equal(created.status, 0, created.stderr);
  assert.equal(statSync(fresh).mode & 0o777, 0o700);
  assert.ok(existsSync(join(fresh, '.canaveral-lab-home')));
  assert.equal(lab.leakedEnvironment(), '', 'Lima variables other than LIMA_HOME reach limactl');
  assert.equal(read(join(fresh, '_config', 'networks.yaml')), read(pinnedNetworks));

  const refused = (home, pattern, args = ['create', 'cnv-lab-b']) => {
    const before = lab.calls().length;
    const result = lab.run(args, { CANAVERAL_LAB_HOME: home });
    assert.equal(result.status, 1, `${home}: ${result.stderr}`);
    assert.match(result.stderr, pattern);
    assert.equal(lab.calls().length, before, `${home} reached limactl`);
  };
  const unmarked = join(lab.root, 'unmarked');
  mkdirSync(unmarked, { mode: 0o700 });
  refused(unmarked, /not a lab-owned Lima home/);
  const shared = join(lab.root, 'shared');
  mkdirSync(shared, { mode: 0o700 });
  writeFileSync(join(shared, '.canaveral-lab-home'), '');
  chmodSync(shared, 0o770);
  refused(shared, /not writable by group or others/);
  const linked = join(lab.root, 'linked');
  symlinkSync(fresh, linked);
  refused(linked, /not a symlink/);
  refused(join(lab.root, 'absent', 'home'), /parent of the Lima home does not exist/);

  lab.instance('cnv-lab-c');
  mkdirSync(lab.path('_config'), { mode: 0o700 });
  for (const file of ['user', 'user.pub']) writeFileSync(lab.path('_config', file), '');
  copyFileSync(pinnedNetworks, lab.path('_config', 'networks.yaml'));
  chmodSync(lab.path('_config', 'networks.yaml'), 0o600);

  assert.equal(lab.run(['stop', 'cnv-lab-c']).status, 0);
  for (const file of ['default.yaml', 'override.yaml', 'base.yaml', 'override.yml', '.hidden']) {
    writeFileSync(lab.path('_config', file), 'mounts: [{location: "~", writable: true}]\n');
    for (const args of [['create', 'cnv-lab-b'], ['start', 'cnv-lab-c'], ['run', 'cnv-lab-c', '--', 'true'], ['list']]) {
      refused(lab.home, /configuration that Lima would merge/, args);
    }
    rmSync(lab.path('_config', file));
  }
  chmodSync(lab.path('_config'), 0o777);
  refused(lab.home, /not private/, ['start', 'cnv-lab-c']);
});

// Invariant I: no directory from / to the home may be replaceable by another
// local account. Tests cannot create another user's files, so they cover the
// mode, symlink and physical-path checks; root-owned system ancestors such
// as /tmp and /var/folders are the normal path on every run.
test('lab home ancestry is refused when another account could replace it', t => {
  const lab = fixture(t);
  const refused = (home, pattern, args = ['create', 'cnv-lab-a']) => {
    const before = lab.calls().length;
    const result = lab.run(args, { CANAVERAL_LAB_HOME: home });
    assert.equal(result.status, 1, `${home}: ${result.stderr}`);
    assert.match(result.stderr, pattern);
    assert.equal(lab.calls().length, before, `${home} reached limactl`);
  };
  const open = join(lab.root, 'open');
  mkdirSync(open);
  chmodSync(open, 0o777);
  refused(join(open, 'home'), new RegExp(`ancestor ${realpathSync(open)} must be`));
  assert.equal(existsSync(join(open, 'home')), false, 'the home was created under a replaceable ancestor');
  mkdirSync(join(open, 'inner'), { mode: 0o700 });
  refused(join(open, 'inner', 'home'), /ancestor .*open must be/);
  const group = join(lab.root, 'group');
  mkdirSync(group);
  chmodSync(group, 0o770);
  refused(join(group, 'home'), /ancestor .*group must be/);
  // An existing, marked and private home is refused under a replaceable ancestor too.
  const planted = join(open, 'planted');
  mkdirSync(planted, { mode: 0o700 });
  writeFileSync(join(planted, '.canaveral-lab-home'), '');
  refused(planted, /ancestor .*open must be/, ['list']);
  // A symlink is resolved once and its physical target is checked.
  symlinkSync(open, join(lab.root, 'via-open'));
  refused(join(lab.root, 'via-open', 'home'), new RegExp(`ancestor ${realpathSync(open)} must be`));

  const sticky = join(lab.root, 'sticky');
  mkdirSync(sticky);
  chmodSync(sticky, 0o1777);
  const shared = lab.run(['create', 'cnv-lab-a'], { CANAVERAL_LAB_HOME: join(sticky, 'home') });
  assert.equal(shared.status, 0, shared.stderr);
  const real = join(lab.root, 'real');
  mkdirSync(real, { mode: 0o700 });
  symlinkSync(real, join(lab.root, 'via-real'));
  const linked = lab.run(['create', 'cnv-lab-b'], { CANAVERAL_LAB_HOME: join(lab.root, 'via-real', 'home') });
  assert.equal(linked.status, 0, linked.stderr);
  // Lima receives the physical path, not the symlinked spelling.
  assert.equal(read(`${join(lab.root, 'calls')}.cwd`).trim(), join(realpathSync(real), 'home', '.canaveral-lab-pending'));
  // The platform default, ~/.lima-canaveral, works below a private home directory.
  const user = join(lab.root, 'user');
  mkdirSync(user, { mode: 0o700 });
  const defaults = { CANAVERAL_LAB_HOME: '', HOME: user };
  assert.equal(lab.run(['list'], defaults).status, 0);
  assert.equal(existsSync(join(user, '.lima-canaveral')), false, 'list created the default home');
  const standard = lab.run(['create', 'cnv-lab-c'], defaults);
  assert.equal(standard.status, 0, standard.stderr);
  assert.ok(existsSync(join(user, '.lima-canaveral', 'cnv-lab-c', '.canaveral-lab-owner')));
});

// Invariant I: networks.yaml decides what backs the instance's user-v2
// network, so the harness writes the layout checked against Lima v2.3.0
// before Lima can generate its own, and refuses any other bytes.
test('the user-v2 network is pinned to the verified Lima layout before Lima runs', t => {
  const lab = fixture(t);
  const pinned = read(pinnedNetworks);
  assert.match(pinned, /^networks:\n {2}user-v2:\n {4}mode: user-v2\n {4}gateway: 192\.168\.104\.1\n {4}netmask: 255\.255\.255\.0\n$/m);
  assert.doesNotMatch(pinned, /^(paths|group):/m);
  lab.instance('cnv-lab-a');
  const networks = lab.path('_config', 'networks.yaml');
  assert.equal(lab.run(['stop', 'cnv-lab-a']).status, 0);
  assert.equal(read(networks), pinned);
  assert.equal(statSync(networks).mode & 0o777, 0o600);
  assert.equal(statSync(lab.path('_config')).mode & 0o777, 0o700);
  for (const variant of [
    pinned.replace('mode: user-v2', 'mode: shared'),
    pinned.replace('mode: user-v2', 'mode: bridged\n    interface: en0'),
    pinned.replace('192.168.104.1', '10.0.0.1'),
    `${pinned}  host:\n    mode: host\n    gateway: 192.168.106.1\n    netmask: 255.255.255.0\n`,
    `paths:\n  socketVMNet: /opt/socket_vmnet/bin/socket_vmnet\n  varRun: /private/var/run/lima\ngroup: everyone\n${pinned}`,
    `${pinned}\n`,
    '',
  ]) {
    writeFileSync(networks, variant);
    for (const args of [['start', 'cnv-lab-a'], ['list']]) {
      const before = lab.calls().length;
      const result = lab.run(args);
      assert.equal(result.status, 1, variant);
      assert.match(result.stderr, /differs from the lab's pinned user-v2 layout/);
      assert.equal(lab.calls().length, before, 'a different network layout reached limactl');
    }
  }
  rmSync(networks);
  symlinkSync(pinnedNetworks, networks);
  assert.match(lab.run(['start', 'cnv-lab-a']).stderr, /differs from the lab's pinned user-v2 layout/);
  rmSync(networks);
  assert.equal(lab.run(['stop', 'cnv-lab-a']).status, 0);
  assert.equal(read(networks), pinned);
});

test('matching network configuration must still be private and single-link', t => {
  const lab = fixture(t);
  lab.instance('cnv-lab-a');
  assert.equal(lab.run(['stop', 'cnv-lab-a']).status, 0);
  const networks = lab.path('_config', 'networks.yaml');
  const before = lab.calls().length;
  const refused = () => {
    const result = lab.run(['start', 'cnv-lab-a']);
    assert.equal(result.status, 1);
    assert.match(result.stderr, /not a private regular file with one link/);
    assert.equal(lab.calls().length, before);
  };
  chmodSync(networks, 0o662);
  refused();
  chmodSync(networks, 0o600);
  const alias = lab.path('_config', 'user');
  linkSync(networks, alias);
  refused();
  rmSync(alias);
  assert.equal(lab.run(['stop', 'cnv-lab-a']).status, 0);
});

// Invariants II and III: clean trusts a pending record only in a private
// journal, as a private regular file with one link and a well-formed token.
test('clean refuses pending records that are symlinked, shared or malformed', t => {
  const lab = fixture(t);
  const name = 'cnv-lab-a';
  assert.equal(lab.run(['create', name], { LAB_TEST_FAIL: 'create' }).status, 1);
  const journal = lab.path('.canaveral-lab-pending');
  const record = join(journal, name);
  const evidence = read(record);
  assert.match(evidence, /^state create-failed$/m);
  assert.equal(statSync(record).mode & 0o777, 0o600, 'updating the pending state widened its mode');
  assert.equal(statSync(journal).mode & 0o777, 0o700);
  const refused = (pattern, args = ['clean', name]) => {
    const before = lab.calls().length;
    const result = lab.run(args);
    assert.equal(result.status, 1, result.stderr);
    assert.match(result.stderr, pattern);
    assert.equal(lab.calls().length, before, 'an untrusted pending record reached limactl');
    assert.equal(existsSync(lab.path('.canaveral-lab-lock')), false);
  };
  for (const mode of [0o640, 0o604, 0o620]) {
    chmodSync(record, mode);
    refused(/must be a private regular file with one link that holds a create token/);
    assert.match(lab.run(['list']).stdout, new RegExp(`${name}\\tpending\\trefused\\tnot a private record`));
  }
  chmodSync(record, 0o600);
  const elsewhere = join(lab.root, 'evidence');
  writeFileSync(elsewhere, evidence, { mode: 0o600 });
  rmSync(record);
  symlinkSync(elsewhere, record);
  refused(/must be a private regular file/);
  rmSync(record);
  linkSync(elsewhere, record);
  refused(/must be a private regular file/);
  rmSync(record);
  for (const body of ['', 'state interrupted\n', `token ${'g'.repeat(32)}\nstate interrupted\n`]) {
    writeFileSync(record, body, { mode: 0o600 });
    refused(/holds a create token/);
  }
  writeFileSync(record, evidence, { mode: 0o600 });
  assert.equal(read(elsewhere), evidence);

  chmodSync(journal, 0o777);
  for (const args of [['clean', name], ['create', 'cnv-lab-b'], ['list']]) refused(/pending journal is not a private directory/, args);
  chmodSync(journal, 0o700);
  renameSync(journal, `${journal}.real`);
  symlinkSync(`${journal}.real`, journal);
  refused(/pending journal is not a private directory/);
  unlinkSync(journal);
  renameSync(`${journal}.real`, journal);

  const cleaned = lab.run(['clean', name]);
  assert.equal(cleaned.status, 0, cleaned.stderr);
  assert.match(cleaned.stdout, /no instance was created/);
  assert.equal(existsSync(record), false);
});

// Invariant I: Lima's effective configuration is checked before every boot.
test('boot refuses an effective Lima configuration outside the template', t => {
  const lab = fixture(t);
  assert.doesNotMatch(template, /^message:/m);
  assert.match(template, /^mounts: \[\]$/m);
  assert.match(template, /^propagateProxyEnv: false$/m);
  const dir = lab.instance('cnv-lab-a');
  for (const [patch, reason] of [
    ['.config.mounts = [{location: "/Users", writable: true}]', 'mounts'],
    ['.config.mounts = [{location: "/tmp/lima", writable: false}]', 'mounts'],
    ['.config.base = ["template://default"]', 'base templates'],
    ['.config.portForwards += [{guestPort: 22, hostIP: "0.0.0.0", hostPort: 2222}]', 'port forwards'],
    ['.config.portForwards[0].ignore = false', 'port forwards'],
    ['.config.portForwards[0].reverse = true', 'port forwards'],
    ['.config.portForwards[0].guestPortRange = [1, 1024]', 'port forwards'],
    ['.config.portForwards = []', 'port forwards'],
    ['.config.networks += [{vzNAT: true}]', 'networks'],
    ['.config.networks[0] = {lima: "shared"}', 'networks'],
    ['.config.networks[0].socket = "/var/run/socket_vmnet"', 'networks'],
    ['.config.copyToHost = [{guest: "/etc/passwd", host: "/tmp/x"}]', 'copyToHost'],
    ['.config.additionalDisks = [{name: "data"}]', 'additional disks'],
    ['.config.blockDevices = ["disk4"]', 'block devices'],
    ['.config.provision = [{mode: "system", script: "true"}]', 'provision scripts'],
    ['.config.caCerts.files = ["/etc/ssl/cert.pem"]', 'CA certificates'],
    ['.config.ssh.forwardAgent = true', 'SSH forwarding'],
    ['.config.ssh.loadDotSSHPubKeys = true', 'SSH forwarding'],
    ['.config.vmOpts = {vz: {rosetta: {enabled: true}}}', 'Rosetta share'],
    ['.config.video.display = "default"', 'display'],
    ['.config.audio.device = "default"', 'audio'],
    ['.config.propagateProxyEnv = true', 'host proxy environment'],
    ['del(.config.propagateProxyEnv)', 'host proxy environment'],
    ['.config.vmType = "qemu"', 'driver'],
    ['.config.images = [{location: "https://example.invalid/other.img", arch: "aarch64"}] + .config.images', 'images'],
    [`.disk = ${40 * GiB}`, 'CPU, memory or disk size'],
    ['.cpus = 8', 'CPU, memory or disk size'],
    ['.config.nestedVirtualization = false', 'nested virtualisation'],
  ]) {
    writeFileSync(join(dir, '.test-patch'), patch);
    const result = lab.run(['start', 'cnv-lab-a']);
    assert.equal(result.status, 1, patch);
    assert.match(result.stderr, new RegExp(`differs from the lab template in: .*${reason}`), patch);
    assert.equal(stateOf(dir), 'state config-refused');
  }
  assert.ok(!lab.calls().includes('start'), 'a refused configuration was booted');
  rmSync(join(dir, '.test-patch'));
  assert.equal(lab.run(['start', 'cnv-lab-a']).status, 0);
  assert.equal(stateOf(dir), 'state ready');

  const created = lab.run(['create', 'cnv-lab-b'], { LAB_TEST_CREATE_PATCH: '.config.mounts = [{location: "~", writable: true}]', LAB_TEST_FREE_KIB: '200000000' });
  assert.equal(created.status, 1);
  assert.match(created.stderr, /refusing to boot cnv-lab-b.*mounts/);
  assert.equal(stateOf(lab.path('cnv-lab-b')), 'state config-refused');
  assert.equal(lab.calls().filter(arg => arg === 'start').length, 1);
  assert.match(lab.run(['list']).stdout, /cnv-lab-b\tlab\tconfig-refused\tStopped/);
  assert.equal(lab.run(['clean', 'cnv-lab-b']).status, 0);
  assert.equal(existsSync(lab.path('cnv-lab-b')), false);
});

// Invariant II: the stamp follows only this invocation's successful create.
test('create stamps ownership only after its own create succeeded', t => {
  const lab = fixture(t);
  const name = 'cnv-lab-a';
  const failed = lab.run(['create', name], { LAB_TEST_FAIL: 'create' });
  assert.equal(failed.status, 1);
  assert.match(failed.stderr, /limactl create failed/);
  assert.equal(read(lab.path('.canaveral-lab-pending', name)).match(/^state (.*)$/m)[1], 'create-failed');
  assert.match(lab.run(['list']).stdout, /cnv-lab-a\tpending\tcreate-failed/);
  assert.match(lab.run(['create', name]).stderr, /did not finish/);
  const cleaned = lab.run(['clean', name]);
  assert.equal(cleaned.status, 0, cleaned.stderr);
  assert.match(cleaned.stdout, /no instance was created/);

  const foreign = lab.run(['create', name], { LAB_TEST_FOREIGN_CREATE: '1' });
  assert.equal(foreign.status, 1);
  assert.match(foreign.stderr, /does not carry this create's token/);
  assert.equal(existsSync(lab.path(name, '.canaveral-lab-owner')), false);
  for (const verb of ['start', 'stop', 'destroy']) assert.match(lab.run([verb, name]).stderr, /not owned/);
  const untouched = lab.run(['clean', name]);
  assert.equal(untouched.status, 0, untouched.stderr);
  assert.match(untouched.stdout, /left cnv-lab-a untouched/);
  assert.ok(existsSync(lab.path(name, 'lima.yaml')));
  assert.ok(!lab.calls().some(arg => ['start', 'stop', 'delete'].includes(arg)));
  assert.match(lab.run(['list']).stdout, /cnv-lab-a\tforeign/);

  const created = lab.run(['create', 'cnv-lab-b'], { LAB_TEST_FREE_KIB: '200000000' });
  assert.equal(created.status, 0, created.stderr);
  const stamp = read(lab.path('cnv-lab-b', '.canaveral-lab-owner'));
  const own = /^token ([0-9a-f]{32})$/m.exec(stamp)[1];
  assert.match(read(lab.path('cnv-lab-b', 'lima.yaml')), new RegExp(`^message: canaveral-lab-owner-${own}$`, 'm'));
  // Lima writes lima.REJECTED.yaml to its working directory, so create runs in the private pending directory.
  assert.equal(read(`${join(lab.root, 'calls')}.cwd`).trim(), realpathSync(lab.path('.canaveral-lab-pending')));
  assert.equal(existsSync(lab.path('.canaveral-lab-pending', 'cnv-lab-b')), false);
  assert.equal(stateOf(lab.path('cnv-lab-b')), 'state ready');

  mkdirSync(lab.path('.canaveral-lab-lock'));
  assert.match(lab.run(['create', 'cnv-lab-c']).stderr, /another lab lifecycle command is active/);
});

// Invariant III: memory, load and aggregate disk headroom are enforced.
test('creation bounds capacity and subsequent lifecycle operations use the owned instance', t => {
  const lab = fixture(t);
  const name = 'cnv-lab-a';
  assert.match(lab.run(['create', name], { LAB_TEST_FREE_KIB: String(80 * 1024 * 1024 - 1) }).stderr, /80 GiB free/);
  assert.match(lab.run(['create', name], { LAB_TEST_MEMORY_FREE: '38' }).stderr, /need 14 GiB of free memory/);
  assert.match(lab.run(['create', name], { LAB_TEST_LOAD: '12.00' }).stderr, /load below 12/);
  assert.ok(!lab.calls().includes('create'));
  lab.instance('cnv-lab-b');
  lab.instance('cnv-lab-c');
  const full = lab.run(['create', name], { LAB_TEST_INSTANCE_STATUS: 'Running', LAB_TEST_FREE_KIB: '200000000' });
  assert.equal(full.status, 1);
  assert.match(full.stderr, /two lab instances/);
  assert.ok(!lab.calls().includes('create'));
  const created = lab.run(['create', name, '--no-nested'], { LAB_TEST_MEMORY_FREE: '39', LAB_TEST_FREE_KIB: String(140 * 1024 * 1024) });
  assert.equal(created.status, 0, created.stderr);
  // The supervised provisioning shell reads provision.sh, not /dev/null.
  assert.equal(read(lab.provisionInput), read(provisionScript));
  assert.equal(lab.run(['stop', name]).status, 0);
  assert.equal(lab.run(['start', name], { LAB_TEST_FREE_KIB: String(140 * 1024 * 1024) }).status, 0);
  assert.equal(lab.run(['destroy', name]).status, 0);
  assert.equal(existsSync(lab.path(name)), false);
  const calls = lab.calls();
  assert.ok(calls.includes('--nested-virt=false'));
  assert.ok(!calls.includes('--force'));
  assert.equal(calls.filter(arg => arg === 'shell').length, 1, 'provision only on the first boot');
  for (const verb of ['create', 'start', 'stop', 'delete']) assert.ok(calls.includes(verb));
});

test('disk headroom counts every lab disk at its maximum size', t => {
  const lab = fixture(t);
  const other = lab.instance('cnv-lab-b');
  writeFileSync(join(other, '.test-shape'), JSON.stringify({ cpus: 4, memory: 6 * GiB, disk: 10 * GiB, nested: true }));
  // 10 GiB existing + 30 GiB requested + 50 GiB margin.
  const needed = 90 * 1024 * 1024;
  assert.match(lab.run(['create', 'cnv-lab-a'], { LAB_TEST_FREE_KIB: String(needed - 1) }).stderr, /need at least 90 GiB free/);
  writeFileSync(join(other, 'disk'), Buffer.alloc(4 * 1024 * 1024, 1));
  const used = Number(spawnSync('du', ['-k', join(other, 'disk')], { encoding: 'utf8' }).stdout.split(/\s/)[0]);
  assert.ok(used > 0);
  assert.equal(lab.run(['create', 'cnv-lab-a'], { LAB_TEST_FREE_KIB: String(needed - used - 1) }).status, 1);
  assert.ok(!lab.calls().includes('create'));
  const fits = lab.run(['create', 'cnv-lab-a'], { LAB_TEST_FREE_KIB: String(needed - used) });
  assert.equal(fits.status, 0, fits.stderr);
  writeFileSync(join(other, '.test-patch'), 'del(.disk)');
  assert.match(lab.run(['start', 'cnv-lab-a'], { LAB_TEST_FREE_KIB: '900000000' }).stderr, /maximum disk size of every Lima instance/);
});

// Invariant III: a failed or interrupted boot stops the guest it started.
test('failed or interrupted boots stop the guest and leave a listed recoverable state', async t => {
  const lab = fixture(t);
  const provision = lab.run(['create', 'cnv-lab-a'], { LAB_TEST_FAIL: 'provision' });
  assert.equal(provision.status, 1);
  assert.match(provision.stderr, /provisioning failed; cnv-lab-a was marked provision-failed and stopped if this command started it/);
  assert.deepEqual(lab.calls().slice(-3), ['--tty=false', 'stop', 'cnv-lab-a']);
  assert.equal(stateOf(lab.path('cnv-lab-a')), 'state provision-failed');
  assert.equal(existsSync(lab.path('cnv-lab-a', '.canaveral-lab-provisioned')), false);
  assert.match(lab.run(['list']).stdout, /cnv-lab-a\tlab\tprovision-failed\tStopped/);
  assert.equal(lab.run(['start', 'cnv-lab-a']).status, 0);
  assert.equal(stateOf(lab.path('cnv-lab-a')), 'state ready');
  assert.match(lab.run(['clean', 'cnv-lab-a']).stderr, /is ready; use lab stop and lab destroy/);

  const boot = lab.run(['create', 'cnv-lab-b'], { LAB_TEST_FAIL: 'start', LAB_TEST_FREE_KIB: '200000000' });
  assert.equal(boot.status, 1);
  assert.equal(stateOf(lab.path('cnv-lab-b')), 'state boot-failed');
  assert.deepEqual(lab.calls().slice(-3), ['--tty=false', 'stop', 'cnv-lab-b']);

  const running = lab.instance('cnv-lab-running', 'owned', { state: 'created' });
  writeFileSync(join(running, '.test-status'), 'Running');
  const before = lab.calls().length;
  const kept = lab.run(['start', 'cnv-lab-running'], { LAB_TEST_FAIL: 'provision', LAB_TEST_FREE_KIB: '900000000' });
  assert.equal(kept.status, 1);
  assert.ok(!lab.calls().slice(before).some(arg => ['start', 'stop'].includes(arg)), 'a guest the harness did not start was started or stopped');
  assert.equal(stateOf(running), 'state provision-failed');
  rmSync(running, { recursive: true });

  for (const point of ['start', 'provision']) {
    const name = `cnv-lab-${point}`;
    lab.instance(name, 'owned', { state: 'created' });
    const interrupted = await lab.interrupt(['start', name], { LAB_TEST_HANG: point, LAB_TEST_FREE_KIB: '900000000' });
    assert.equal(interrupted.status, 143, interrupted.stderr);
    assert.match(interrupted.stderr, /interrupted; the guest was stopped/);
    assert.deepEqual(lab.calls().slice(-3), ['--tty=false', 'stop', name]);
    assert.equal(stateOf(lab.path(name)), 'state interrupted');
    assert.equal(existsSync(lab.path('.canaveral-lab-lock')), false, 'the lifecycle lock was not released');
  }
  assert.match(lab.run(['list']).stdout, /cnv-lab-provision\tlab\tinterrupted\tStopped/);
  writeFileSync(lab.path('cnv-lab-provision', '.test-status'), 'Running');
  assert.match(lab.run(['clean', 'cnv-lab-provision']).stderr, /not stopped/);
  rmSync(lab.path('cnv-lab-provision', '.test-status'));
  const cleaned = lab.run(['clean', 'cnv-lab-provision']);
  assert.equal(cleaned.status, 0, cleaned.stderr);
  assert.match(cleaned.stdout, /removed cnv-lab-provision \(state interrupted\)/);
  assert.equal(existsSync(lab.path('cnv-lab-provision')), false);
});

// Invariants II and III: an interrupted create stays recognisable by its token.
test('interrupted create leaves a pending record that clean resolves without adopting foreign instances', async t => {
  const lab = fixture(t);
  for (const replaced of [false, true]) {
    const name = replaced ? 'cnv-lab-b' : 'cnv-lab-a';
    const interrupted = await lab.interrupt(['create', name], { LAB_TEST_HANG: 'create' });
    assert.equal(interrupted.status, 143, interrupted.stderr);
    assert.match(interrupted.stderr, /create interrupted/);
    assert.equal(existsSync(lab.path('.canaveral-lab-lock')), false);
    const record = read(lab.path('.canaveral-lab-pending', name));
    assert.match(record, /^state interrupted$/m);
    const pendingToken = /^token ([0-9a-f]{32})$/m.exec(record)[1];
    assert.match(read(lab.path(name, 'lima.yaml')), new RegExp(`canaveral-lab-owner-${pendingToken}`));
    assert.equal(existsSync(lab.path(name, '.canaveral-lab-owner')), false);
    assert.match(lab.run(['stop', name]).stderr, /not owned/);
    assert.match(lab.run(['create', name]).stderr, /did not finish/);
    assert.match(lab.run(['list']).stdout, new RegExp(`${name}\\tpending\\tinterrupted\\tclean with lab clean ${name}`));
    if (replaced) writeFileSync(lab.path(name, 'lima.yaml'), template);
    const before = lab.calls().filter(arg => arg === 'delete').length;
    const cleaned = lab.run(['clean', name]);
    assert.equal(cleaned.status, 0, cleaned.stderr);
    assert.equal(lab.calls().filter(arg => arg === 'delete').length, before + (replaced ? 0 : 1));
    assert.equal(existsSync(lab.path(name)), replaced);
    assert.equal(existsSync(lab.path('.canaveral-lab-pending', name)), false);
  }
  assert.ok(!lab.calls().includes('start'));
});

test('cluster profile sizes three guests and reserves host resources', t => {
  const lab = fixture(t);
  const profile = { CANAVERAL_LAB_PROFILE: 'cluster', LAB_TEST_FREE_KIB: '110000000' };
  const create = (name, env = {}) => lab.run(['create', name], { ...profile, ...env });
  assert.match(create('cnv-lab-c1', { LAB_TEST_FREE_KIB: String(66 * 1024 * 1024 - 1) }).stderr, /66 GiB/);
  assert.match(create('cnv-lab-c1', { LAB_TEST_CPUS: '9' }).stderr, /four logical CPUs/);
  assert.match(create('cnv-lab-c1', { LAB_TEST_LOAD: '12' }).stderr, /load below 12/);
  assert.match(create('cnv-lab-c1', { LAB_TEST_MEMORY_FREE: '55' }).stderr, /need 20 GiB of free memory/);
  assert.equal(create('cnv-lab-c1').status, 0);
  assert.equal(create('cnv-lab-c2', { LAB_TEST_INSTANCE_STATUS: 'Running' }).status, 0);
  assert.match(create('cnv-lab-c3', { LAB_TEST_INSTANCE_STATUS: 'Running', LAB_TEST_FREE_KIB: String(98 * 1024 * 1024 - 1) }).stderr, /98 GiB/);
  assert.equal(create('cnv-lab-c3', { LAB_TEST_INSTANCE_STATUS: 'Running' }).status, 0);
  assert.match(create('cnv-lab-c4', { LAB_TEST_INSTANCE_STATUS: 'Running' }).stderr, /three cluster guests/);
  assert.match(create('cnv-lab-c4').stderr, /already has three guests/);
  for (const arg of ['--cpus=2', '--memory=4', '--disk=16', '--nested-virt=false']) {
    assert.equal(lab.calls().filter(call => call === arg).length, 3);
  }
  assert.equal(lab.calls().join(' ').match(/bash -s -- cluster/g)?.length, 3);
  assert.match(lab.run(['start', 'cnv-lab-c1']).stderr, /requires the cluster capacity profile/);
  lab.instance('cnv-lab-legacy');
  assert.match(lab.run(['start', 'cnv-lab-legacy'], profile).stderr, /created without the cluster profile/);
  assert.match(create('cnv-lab-c5').stderr, /dedicated Lima home/);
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
  lab.executable('limactl', `#!/bin/sh\njq -cn --arg identity "${join(lab.root, 'identity')}" --arg address "\${LAB_TEST_SSH_ADDRESS:-127.0.0.1}" '{status:"Running",sshAddress:$address,sshLocalPort:22022,IdentityFile:$identity,config:{user:{name:"guest"}}}'\n`);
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
  assert.match(recipe.stdout, /compatible ref that main does not yet provide/);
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

// The paths each native suite needs from REF (invariant IV).
const suiteFiles = {
  'networks-native': {
    'rust-toolchain.toml': '', 'Cargo.lock': '',
    'crates/canaveral-network/Cargo.toml': '[features]\nnative-fixture = []\n',
    'crates/canaveral-network/tests/project_network_native.rs': '',
  },
  'mesh-native': {
    'rust-toolchain.toml': '', 'Cargo.lock': '', 'script/core/package-lock.json': '',
    'script/core/check-coverage.mjs': '', 'script/core/linux-mesh.coverage.mjs': '',
    'script/core/linux-mesh-fixture.test.mjs': '', 'script/test_mesh_linux.sh': '',
    'crates/canaverald/tests/mesh_linux_wire.rs': '',
  },
  'executor-native': {
    'script/core/package-lock.json': '', 'script/core/host-executor-fixture.sh': '',
  },
};

function commitFixture(lab, files) {
  const worktree = join(lab.root, 'fixture source');
  rmSync(worktree, { recursive: true, force: true });
  mkdirSync(worktree);
  const git = (...args) => {
    const result = spawnSync('git', args, { cwd: worktree, encoding: 'utf8' });
    assert.equal(result.status, 0, result.stderr);
    return result.stdout.trim();
  };
  git('init', '-q');
  for (const [path, content] of Object.entries({ fixture: 'pinned\n', ...files })) {
    mkdirSync(join(worktree, path, '..'), { recursive: true });
    writeFileSync(join(worktree, path), content);
  }
  git('add', '.');
  const tree = git('write-tree');
  const ref = git('-c', 'user.name=Lab Fixture', '-c', 'user.email=lab@example.invalid',
    '-c', 'commit.gpgsign=false', 'commit-tree', tree, '-m', 'Fixture source');
  writeFileSync(join(worktree, 'fixture'), 'unsynced edit\n');
  return { worktree, ref };
}

function runPinnedFixture(t, verb) {
  const lab = fixture(t);
  const name = 'cnv-lab-a';
  lab.instance(name);
  const { worktree, ref } = commitFixture(lab, suiteFiles[verb]);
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

test('networks-native dispatches the packet fixture command to a pinned guest snapshot', t => {
  const calls = runPinnedFixture(t, 'networks-native');
  assert.deepEqual(calls.slice(calls.indexOf('CNV_NETWORK_FIXTURE=1')), [
    'CNV_NETWORK_FIXTURE=1', 'cargo', 'test', '-p', 'canaveral-network',
    '--features', 'native-fixture', '--test', 'project_network_native', '--locked',
  ]);
});

test('mesh-native dispatches the mesh wire job commands to a pinned guest snapshot', t => {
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

test('executor-native dispatches the enrolled host fixture command with guest scratch space', t => {
  const calls = runPinnedFixture(t, 'executor-native');
  assert.deepEqual(calls.slice(-3, -1), ['bash', '-ec']);
  assert.deepEqual(calls.at(-1).trim().split('\n').map(line => line.trim()), [
    'npm --prefix script/core ci --ignore-scripts --no-audit --no-fund',
    'scratch=$(mktemp -d)',
    'trap \'rmdir -- "$scratch"\' EXIT',
    'TMPDIR="$scratch" bash script/core/host-executor-fixture.sh',
  ]);
});

// Invariant IV: a ref without a suite's files fails before the guest changes.
test('native suites refuse a ref that lacks their files before syncing', t => {
  const lab = fixture(t);
  lab.instance('cnv-lab-a');
  for (const [verb, files] of Object.entries(suiteFiles)) {
    const { worktree, ref } = commitFixture(lab, {});
    const result = lab.run([verb, 'cnv-lab-a', worktree, ref]);
    assert.equal(result.status, 1, verb);
    for (const path of Object.keys(files)) assert.ok(result.stderr.includes(path), `${verb}: ${path}`);
    assert.match(result.stderr, /main does not yet provide it\. Nothing was synced/);
    const unknown = lab.run([verb, 'cnv-lab-a', worktree, 'no-such-ref']);
    assert.match(unknown.stderr, /cannot resolve REF/);
  }
  const { worktree, ref } = commitFixture(lab, {
    ...suiteFiles['networks-native'], 'crates/canaveral-network/Cargo.toml': '[features]\n',
  });
  assert.match(lab.run(['networks-native', 'cnv-lab-a', worktree, ref]).stderr, /Cargo feature native-fixture/);
  assert.deepEqual(lab.calls(), []);
  assert.equal(existsSync(lab.archive), false);

  const guest = join(lab.root, 'guest source');
  mkdirSync(guest);
  lab.executable('uname', '#!/bin/sh\necho aarch64\n');
  lab.executable('curl', '#!/bin/sh\nprintf "%s\\0" curl "$@" >> "$LAB_TEST_CALLS"\nexit 1\n');
  const runtime = spawnSync('bash', [fileURLToPath(new URL('./container-runtime.sh', import.meta.url))], {
    cwd: guest, env: { ...process.env, PATH: `${join(lab.root, 'bin')}:${process.env.PATH}`, LAB_TEST_CALLS: join(lab.root, 'calls') }, encoding: 'utf8',
  });
  assert.equal(runtime.status, 1);
  assert.match(runtime.stderr, /lacks crates\/host-installer\/src\/pins\.json/);
  assert.deepEqual(lab.calls(), []);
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


// Each platform registers its own test name, so the per-platform coverage
// jobs cannot satisfy one platform's capability with the other's branch.
if (process.platform === 'darwin') {
  test('macOS restore staging clones on one volume and refuses to replace a destination', (t) => {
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
} else {
  test('macOS restore rehearsal is refused off macOS before host operations', () => {
    const apple = fileURLToPath(new URL('./apple', import.meta.url));
    const run = spawnSync(apple, ['source', 'ref', 'evidence', 'macos', 'image', 'a'.repeat(64)], {
      env: { ...process.env, CNV_APPLE_SIGN_IDENTITY: 'fixture' }, encoding: 'utf8',
    });
    assert.equal(run.status, 1);
    assert.match(run.stderr, /non-root user on an Apple silicon Mac/);
  });
}

// Invariant IV for the Apple examples: the ref is checked before any build.
test('Apple rehearsal refuses a ref without the VM driver types before building', t => {
  const lab = fixture(t);
  const apple = fileURLToPath(new URL('./apple', import.meta.url));
  const evidence = join(lab.root, 'evidence');
  mkdirSync(evidence, { mode: 0o700 });
  const env = { ...process.env, PATH: `${join(lab.root, 'bin')}:${process.env.PATH}`, CNV_APPLE_SIGN_IDENTITY: 'Apple Development: fixture' };
  const rehearse = (worktree, ref, extra = []) => spawnSync(apple, [worktree, ref, evidence, ...extra], { env, encoding: 'utf8' });
  const main = commitFixture(lab, { 'crates/canaveral-vm/Cargo.toml': '', 'crates/canaveral-vm/src/lib.rs': 'pub struct VmSpec;\n' });
  const linux = rehearse(main.worktree, main.ref);
  assert.equal(linux.status, 1);
  assert.match(linux.stderr, /lacks: SupervisorToken in crates\/canaveral-vm\/src\. These examples need a compatible ref/);
  const macos = rehearse(main.worktree, main.ref, ['macos', join(lab.root, 'restore.ipsw'), 'a'.repeat(64)]);
  assert.match(macos.stderr, /SupervisorToken.*MacOsInstallation.*MacOsRestoreImage.*MacOsRestoreStaging/);
  const bare = commitFixture(lab, {});
  assert.match(rehearse(bare.worktree, bare.ref).stderr, /lacks: crates\/canaveral-vm\/Cargo\.toml/);
  const compatible = commitFixture(lab, {
    'crates/canaveral-vm/Cargo.toml': '',
    'crates/canaveral-vm/src/lib.rs': 'pub struct SupervisorToken;\npub struct MacOsRestoreImage;\npub enum MacOsRestoreStaging {}\n',
    'crates/canaveral-vm/src/apple.rs': 'pub struct MacOsInstallation;\n',
  });
  writeFileSync(join(evidence, 'existing'), '');
  const passed = rehearse(compatible.worktree, compatible.ref);
  assert.equal(passed.status, 1);
  assert.doesNotMatch(passed.stderr, /lacks/);
  assert.match(passed.stderr, /evidence directory must be empty/);
});
