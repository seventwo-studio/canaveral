export const rustRuns = [{
  job: 'core/storage-image',
  command: 'cargo test -p canaveral-image-cache --all-features --locked',
  targets: ['canaveral_image_cache'],
  platformJob: true,
}];

export function derive(add, rustMembers) {
  const src = 'crates/canaveral-image-cache/src';
  for (const [kind, type] of [
    ['image-state', 'Classification'],
    ['image-exposure', 'Exposure'],
    ['image-error', 'Error'],
  ]) {
    add(kind, rustMembers(`${src}/lib.rs`, `pub enum ${type}\\b`, /^    ([A-Z]\w*)[ {(,]/gm));
  }
  add('image-limit', rustMembers(`${src}/lib.rs`, 'pub struct Limits\\b', /^    pub (\w+):/gm));
  add('image-project-limit', rustMembers(`${src}/lib.rs`, 'pub struct ProjectLimits\\b', /^    pub (\w+):/gm));
  add('image-operation', rustMembers(`${src}/cache.rs`, 'impl Cache\\b', /^    pub (?:async )?fn (\w+)\b/gm));
  add('image-pin', rustMembers(`${src}/cache.rs`, 'impl Pin\\b', /^    pub fn (\w+)\b/gm));
  add('trait', rustMembers(`${src}/origin.rs`, 'pub trait Origin\\b', /^    fn (\w+)\b/gm)
    .map(method => `Origin.${method}`));
}
