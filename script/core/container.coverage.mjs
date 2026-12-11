export const rustRuns = [
  {
    job: 'core/container',
    command: 'cargo test -p canaveral-container --lib --locked',
    targets: ['canaveral_container'],
    platformJob: true,
  },
  {
    job: 'core/container-native',
    command: 'cargo test -p canaveral-container --lib --locked',
    targets: ['canaveral_container'],
    platformJob: true,
  },
  {
    job: 'core/container-native',
    command: 'cargo test -p canaveral-container --features native-fixture --test containerd_native --locked',
    targets: ['containerd_native'],
    customTargets: ['containerd_native'],
    requiredSetup: { containerd_native: ['CNV_CONTAINER_FIXTURE'] },
    platformJob: true,
  },
];

export function derive(add, rustMembers) {
  const contract = 'crates/canaveral-container/src/lib.rs';
  const spec = 'crates/canaveral-container/src/spec.rs';
  add('container-operation', rustMembers(contract, 'pub trait ContainerRuntime', /^    fn (\w+)\b/gm));
  for (const [kind, type] of [
    ['container-lifecycle', 'Lifecycle'],
    ['container-readiness', 'Readiness'],
    ['container-effect', 'Effect'],
    ['container-outcome', 'Outcome'],
    ['container-refusal', 'Refusal'],
    ['container-error', 'Error'],
  ]) {
    add(kind, rustMembers(contract, `pub enum ${type}\\b`, /^    ([A-Z]\w*)[ {(,]/gm));
  }
  add('container-limit', rustMembers(spec, 'pub struct Limits\\b', /^    pub (\w+):/gm));
}
