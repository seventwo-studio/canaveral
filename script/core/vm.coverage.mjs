export const rustRuns = [
  {
    job: 'core/vm-driver',
    command: 'cargo test -p canaveral-vm --features testing --lib --test contract --locked',
    targets: ['canaveral_vm', 'contract'],
    platformJob: true,
  },
  {
    job: 'core/vm-linux',
    command: 'cargo test -p canaveral-vm --features testing --lib --test linux_driver --test native --locked',
    targets: ['canaveral_vm', 'linux_driver', 'native'],
    customTargets: ['linux_driver'],
    platformJob: true,
  },
];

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
}
