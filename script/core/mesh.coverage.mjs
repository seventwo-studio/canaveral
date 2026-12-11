export const rustRuns = [{
  job: 'core/mesh-control',
  command: 'cargo test -p canaveral-mesh --locked',
  targets: ['canaveral_mesh', 'mesh'],
  platformJob: true,
}];

export function derive(add, rustMembers, read) {
  const sources = 'crates/canaveral-mesh/src';
  for (const [file, name] of [
    ['lib', 'Adapter'],
    ['lib', 'ContinuousClock'],
    ['journal', 'RevisionStore'],
    ['relay', 'RelayAuthority'],
  ]) {
    add('trait', rustMembers(`${sources}/${file}.rs`, `pub trait ${name}\\b`, /^    fn (\w+)\b/gm)
      .map(method => `${name}.${method}`));
  }
  for (const [file, declaration, name] of [
    ['lib', 'impl<.*> Mesh<.*>', 'Mesh'],
    ['relay', 'impl<.*> Relay<.*>', 'Relay'],
    ['relay', 'impl Pair', 'Pair'],
    ['journal', 'impl FileRevisionStore', 'FileRevisionStore'],
  ]) {
    add('mesh-operation', rustMembers(`${sources}/${file}.rs`, declaration, /^    pub fn (\w+)\b/gm)
      .map(method => `${name}.${method}`));
  }
  for (const [file, name] of [['lib', 'MeshError'], ['relay', 'RelayError']]) {
    add('error', rustMembers(`${sources}/${file}.rs`, `pub enum ${name}`, /^    ([A-Z]\w*)[,(]/gm)
      .map(variant => `${name}.${variant}`));
  }
  for (const name of ['RelayLimits', 'Quota']) {
    add('limit', rustMembers(`${sources}/relay.rs`, `pub struct ${name}`, /^    pub (\w+):/gm)
      .map(field => `${name}.${field}`));
  }
  const section = read('docs/core/mesh.md').split('## Peer state and revisions\n')[1]?.split(/^## /m)[0] ?? '';
  add('state', [...section.matchAll(/^\| ([A-Z][a-z]+) \|/gm)]
    .map(([, state]) => state).filter(state => state !== 'State').map(state => `MeshPeer.${state}`));
}
