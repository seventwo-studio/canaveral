export const rustRuns = [{
  job: 'core/host-supervisor',
  command: 'cargo test -p canaveral-supervisor --locked',
  targets: ['canaveral_supervisor', 'supervision'],
  platformJob: true,
}];

export function derive(add, rustMembers) {
  const root = 'crates/canaveral-supervisor/src';
  for (const [kind, file, name] of [
    ['supervisor-event', 'state.rs', 'Event'],
    ['supervisor-command', 'state.rs', 'Command'],
    ['supervisor-completion', 'state.rs', 'Completion'],
    ['supervisor-outcome', 'state.rs', 'Outcome'],
    ['supervisor-condition', 'state.rs', 'Condition'],
    ['supervisor-emergency-stop', 'state.rs', 'EmergencyStopResult'],
    ['supervisor-unsupported-authority', 'state.rs', 'UnsupportedAuthority'],
    ['supervisor-record-error', 'record.rs', 'RecordError'],
    ['lease-wire-message', 'renewal.rs', 'Message'],
    ['lease-wire-error', 'renewal.rs', 'WireError'],
    ['lease-wire-refusal', 'renewal.rs', 'RefusalReason'],
  ]) {
    add(kind, rustMembers(`${root}/${file}`, `pub enum ${name}\\b`, /^    ([A-Z]\w*)[ {(,]/gm));
  }
  add('supervisor-timing-limit', rustMembers(`${root}/timing.rs`, 'pub struct TimingLimits', /^    pub (\w+):/gm));
  add('trait', rustMembers(`${root}/record.rs`, 'pub trait Store', /^    fn (\w+)\b/gm)
    .map(method => `SupervisorStore.${method}`));
}
