export function derive(add, rustMembers) {
  const methods = /^    fn (\w+)\b/gm;
  const variants = /^    ([A-Z][A-Za-z0-9_]*)[ \t]*[({,=]/gm;
  add('trait', rustMembers(
    'crates/canaverald/src/node_enrolment/placement.rs',
    'pub\\(crate\\) trait Executor',
    methods,
  ).map(method => `RemoteExecutor.${method}`));
  for (const name of ['RemoteResult', 'RemoteRefusal']) {
    add('state', rustMembers(
      'crates/canaveral-domain/src/remote_service.rs',
      `pub enum ${name}`,
      variants,
    ).map(state => `${name}.${state}`));
  }
}
