export const rustRuns = [{
  job: 'core/storage-local',
  command: 'cargo test -p canaveral-storage --locked',
  targets: ['canaveral_storage', 'local_volume_processes'],
  platformJob: true,
}];

export function derive(add, rustMembers) {
  const local = 'crates/canaveral-storage/src/local.rs';
  for (const [kind, type] of [
    ['volume-state', 'VolumeState'],
    ['volume-outcome', 'Outcome'],
    ['volume-refusal', 'Refusal'],
    ['volume-error', 'Error'],
    ['volume-exposure', 'Exposure'],
    ['volume-confinement', 'Confinement'],
  ]) {
    add(kind, rustMembers(local, `pub enum ${type}\\b`, /^    ([A-Z]\w*)[ {(,]/gm));
  }
  add('volume-limit', rustMembers(local, 'pub struct Limits\\b', /^    pub (\w+):/gm));
  add('volume-floor', rustMembers(local, 'impl Floors\\b', /^    pub (?:const )?fn (\w+)\b/gm));
  add('volume-operation', rustMembers(local, 'impl LocalVolumes\\b', /^    pub fn (\w+)\b/gm));
  add('volume-attachment', rustMembers(local, 'impl Attachment\\b', /^    pub fn (\w+)\b/gm));
}
