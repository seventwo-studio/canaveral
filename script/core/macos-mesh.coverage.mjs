const job = 'core/macos-mesh-wire';

export const rustRuns = [{
  job,
  command: 'cargo test -p canaveral-mesh --lib --locked',
  targets: ['canaveral_mesh'],
  platformJob: true,
}, {
  job,
  command: 'bash script/test_mesh_macos.sh',
  inventoryCommand: 'cargo test -p canaveral-mesh --lib --features macos-wire-tests --locked',
  targets: ['canaveral_mesh'],
  explicitIgnored: [
    'macos::native::qualification::macos_wire_fixture',
    'macos::native::qualification::macos_packet_filter_fixture',
    'macos::native::qualification::macos_production_route_fixture',
    'macos::native::qualification::macos_foreign_anchor_fixture',
  ],
  platformJob: true,
}];

export function derive(add, rustMembers) {
  const file = 'crates/canaveral-mesh/src/macos/native.rs';
  const operations = new Set();
  for (const name of ['MacosAdapter', 'MacosClock']) {
    for (const method of rustMembers(file, `impl ${name}\\b`, /^    pub fn (\w+)\b/gm)) operations.add(`${name}.${method}`);
  }
  for (const [trait, type] of [['Adapter', 'MacosAdapter'], ['ContinuousClock', 'MacosClock']]) {
    for (const method of rustMembers(file, `impl ${trait} for ${type}\\b`, /^    fn (\w+)\b/gm)) operations.add(`${type}.${method}`);
  }
  add('mesh-macos-operation', [...operations]);
  add('mesh-macos-operation', rustMembers('crates/canaveral-mesh/src/macos/mod.rs', 'impl OverlayPrefix\\b', /^    pub fn (\w+)\b/gm)
    .map(method => `OverlayPrefix.${method}`));
}
