export const rustRuns = [
  {
    job: 'core/project-network',
    command: 'cargo test -p canaveral-network --lib --locked',
    targets: ['canaveral_network'],
    platformJob: true,
  },
  {
    job: 'core/project-network-native',
    command: 'cargo test -p canaveral-network --features native-fixture --test project_network_native --locked',
    targets: ['project_network_native'],
    customTargets: ['project_network_native'],
    requiredSetup: { project_network_native: ['CNV_NETWORK_FIXTURE'] },
    platformJob: true,
  },
];

export function derive(add, rustMembers) {
  const path = 'crates/canaveral-network/src/lib.rs';
  for (const [kind, type] of [
    ['network-command', 'Command'],
    ['network-refusal', 'Refusal'],
    ['network-endpoint', 'EndpointState'],
    ['network-outcome', 'Outcome'],
    ['network-effect', 'Effect'],
    ['network-egress', 'Egress'],
    ['network-error', 'Error'],
  ]) {
    add(kind, rustMembers(path, `pub enum ${type}\\b`, /^    ([A-Z]\w*)[ {(,]/gm));
  }
}
