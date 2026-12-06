export const rustRuns = [{
  job: 'core/linux-mesh-wire',
  command: 'bash script/test_mesh_linux.sh',
  inventoryCommand: 'cargo test -p canaveral-mesh --lib --features linux-wire-tests --locked',
  targets: ['canaveral_mesh'],
  explicitIgnored: [
    'linux::native::qualification::linux_kernel_preflight',
    'linux::native::qualification::linux_wire_fixture',
  ],
  platformJob: true,
}];

export const nodeRuns = [{
  job: 'core/linux-mesh-wire',
  command: 'node --test script/core/linux-mesh-fixture.test.mjs',
  files: ['script/core/linux-mesh-fixture.test.mjs'],
  target: 'linux-mesh-fixture',
  platformJob: true,
}];

export function derive(add, rustMembers) {
  const file = 'crates/canaveral-mesh/src/linux/native.rs';
  const operations = new Set();
  for (const name of ['LinuxAdapter', 'LinuxClock', 'LinuxConfig']) {
    for (const method of rustMembers(file, `impl ${name}\\b`, /^    pub fn (\w+)\b/gm)) operations.add(`${name}.${method}`);
  }
  for (const [trait, type] of [['Adapter', 'LinuxAdapter'], ['ContinuousClock', 'LinuxClock']]) {
    for (const method of rustMembers(file, `impl ${trait} for ${type}\\b`, /^    fn (\w+)\b/gm)) operations.add(`${type}.${method}`);
  }
  add('mesh-linux-operation', [...operations]);
}
