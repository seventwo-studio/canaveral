export const rustRuns = [
  {
    job: 'core/vm-driver',
    command: 'cargo test -p canaveral-vm --features testing --lib --test contract --test apple_driver --locked',
    targets: ['canaveral_vm', 'contract', 'apple_driver'],
    platformJob: true,
  },
  {
    job: 'core/vm-linux',
    command: 'cargo test -p canaveral-vm --features testing --lib --test linux_driver --test native --locked',
    targets: ['canaveral_vm', 'linux_driver', 'native'],
    customTargets: ['linux_driver'],
    platformJob: true,
  },
  {
    job: 'core/vm-firecracker',
    command: 'cargo test -p canaveral-vm --features testing --test firecracker_native --locked',
    targets: ['firecracker_native'],
    customTargets: ['firecracker_native'],
    requiredSetup: { firecracker_native: ['CNV_FC_STORE', 'CNV_FC_FIXTURE_NS'] },
    platformJob: true,
  },
  {
    job: 'core/apple-helper',
    command: 'cargo test -p canaveral-vm --features testing --lib --test apple_native --locked',
    targets: ['canaveral_vm', 'apple_native'],
    customTargets: ['apple_native'],
    platformJob: true,
  },
];

export const swiftRuns = [{
  job: 'core/apple-helper',
  command: "swift test --package-path VirtualMachines --disable-sandbox --jobs 2 --filter 'SupervisorTests|ProtocolTests|WatchdogProcessTests'",
  target: 'CanaveralVMHelperTests',
  platformJob: true,
}];

export function derive(add, rustMembers, read) {
  const source = 'crates/canaveral-vm/src/lib.rs';
  add('trait', rustMembers(source, 'pub trait Driver', /^    fn (\w+)\b/gm)
    .map(method => `Driver.${method}`));
  add('limit', rustMembers(source, 'pub struct Limits', /^    pub (\w+):/gm)
    .map(field => `VmLimits.${field}`));
  const vocabulary = JSON.parse(read('crates/canaveral-vm/tests/contract-v1.json'));
  for (const [kind, name, key] of [
    ['state', 'VmState', 'vm_states'],
    ['state', 'StopOutcome', 'stop_outcomes'],
    ['state', 'WindowsPhase', 'windows_phases'],
    ['error', 'ErrorCode', 'error_codes'],
  ]) {
    const variants = rustMembers(source, `pub enum ${name}`, /^    ([A-Z]\w*),/gm);
    const wire = variants.map(variant => variant.replace(/(?!^)[A-Z]/g, letter => `_${letter}`).toLowerCase());
    if (JSON.stringify([...wire].sort()) !== JSON.stringify([...vocabulary[key]].sort())) {
      throw new Error(`The VM golden wire vocabulary does not match ${name}`);
    }
    const prefix = kind === 'error' ? 'VmErrorCode' : name;
    add(kind, variants.map(variant => `${prefix}.${variant}`));
  }
  for (const name of ['Request', 'Reply']) {
    const variants = rustMembers('crates/canaveral-vm/src/apple_protocol.rs',
      `pub enum ${name}`, /^    ([A-Z]\w*)[ {(,]/gm);
    add('apple-message', variants.map(variant => `${name}.${variant}`));
  }
  const helper = 'VirtualMachines/Sources/CanaveralVMHelperCore/Supervisor.swift';
  add('apple-state', rustMembers(helper, 'public enum GuestState', /^    case ([\w, ]+)$/gm)
    .flatMap(line => line.split(', ')));
  add('apple-refusal', rustMembers(helper, 'public enum PolicyError', /^    case (\w+) =/gm));
}
