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
  {
    job: 'core/container-native',
    command: 'cargo test -p canaveral-container --lib --locked resolver_lookup_keeps_absolute_symlinks_under_task_root',
    targets: ['canaveral_container'],
    platformJob: true,
  },
  {
    job: 'core/container-native',
    command: 'cargo test -p canaveral-container --lib --locked containment_requests_kill_even_when_freeze_fails',
    targets: ['canaveral_container'],
    platformJob: true,
  },
  {
    job: 'core/host-executor-native',
    command: 'bash script/core/host-executor-fixture.sh',
    inventoryCommand: 'cargo test -p canaverald --features native-host-fixture --bin canaverald --locked',
    targets: ['canaverald-bin'],
    platformJob: true,
    explicitIgnored: [
      'node_enrolment::control::renewal_tests::host_executor_native::enrolled_container_stops_when_its_control_grants_end',
      'node_enrolment::executor::worker::ingress::native::routed_ingress_admits_exact_ports_and_withdraws_before_address_reuse',
      'node_enrolment::executor::worker::ingress::tests::ingress_platform_retries_startup_after_a_local_failure',
      'node_enrolment::executor::worker::ingress::tests::obsolete_ingress_cleanup_rotates_past_a_held_row',
    ],
  },
];

export function derive(add, rustMembers) {
  const contract = 'crates/canaveral-container/src/lib.rs';
  const spec = 'crates/canaveral-container/src/spec.rs';
  const runtime = 'crates/canaveral-container/src/runtime.rs';
  const network = 'crates/canaveral-container/src/attached_network.rs';
  const publicMethods = /^    pub (?:async )?fn (\w+)\b/gm;
  const runtimeMethods = rustMembers(runtime, 'impl Runtime\\b', publicMethods);
  const watchdog = 'crates/canaveral-container/src/native/stop_watchdog.rs';
  add('container-operation', [
    ...rustMembers(contract, 'pub trait ContainerRuntime', /^    fn (\w+)\b/gm),
    ...runtimeMethods.filter(method => method !== 'create_with_registry_images')
      .map(method => 'Runtime.' + method),
    ...rustMembers(network, 'mod linux\\b', /^        pub fn (\w+)\b/gm)
      .map(method => 'AttachedNetwork.' + method),
    ...rustMembers(watchdog, 'impl StopWatchdog\\b', publicMethods)
      .map(method => 'StopWatchdog.' + method),
  ]);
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
  const registry = 'crates/canaveral-container/src/registry.rs';
  const registryMethods = ['RegistryClient', 'RegistryReference', 'ResolvedImage', 'PulledImage']
    .flatMap(type => rustMembers(registry, 'impl ' + type + '\\b', publicMethods)
      .map(method => type + '.' + method));
  registryMethods.push(...rustMembers(registry, 'pub trait RegistryCredentials', /^    fn (\w+)\b/gm)
    .map(method => 'RegistryCredentials.' + method));
  registryMethods.push(...runtimeMethods
    .filter(method => method === 'create_with_registry_images')
    .map(method => 'Runtime.' + method));
  add('registry-operation', registryMethods);
  add('registry-error', rustMembers(registry, 'pub enum PullError', /^    ([A-Z]\w*)[,(]/gm));
  add('registry-limit', rustMembers(registry, 'pub struct PullLimits', /^    pub (\w+):/gm));
  add('container-limit', rustMembers(spec, 'pub struct Limits\\b', /^    pub (\w+):/gm));
}
