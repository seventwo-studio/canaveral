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
  for (const name of ['LinuxAdapter', 'LinuxClock', 'LinuxConfig']) {
    add('mesh-linux-operation', rustMembers(file, `impl ${name}\\b`, /^    pub fn (\w+)\b/gm)
      .map(method => `${name}.${method}`));
  }
  for (const [trait, type] of [['Adapter', 'LinuxAdapter'], ['ContinuousClock', 'LinuxClock']]) {
    add('mesh-linux-operation', rustMembers(file, `impl ${trait} for ${type}\\b`, /^    fn (\w+)\b/gm)
      .map(method => `${type}.${method}`));
  }
}
