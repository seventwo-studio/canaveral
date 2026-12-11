const command = 'cargo test -p canaveral-capability -p canaveral-agent-protocol -p canaveral-agent --locked';

export const rustRuns = [
  {
    job: 'core/capability-agent',
    command,
    targets: ['contracts', 'protocol', 'node_driver', 'crossings', 'admission', 'agent_conformance', 'canaveral_agent'],
  },
  {
    job: 'core/capability-windows',
    command,
    targets: ['contracts', 'protocol', 'node_driver', 'crossings', 'admission', 'canaveral_agent'],
  },
];

export function derive(add, rustMembers, read) {
  const capability = 'crates/canaveral-capability';
  const protocol = 'crates/canaveral-agent-protocol';
  const variant = /^    ([A-Z][A-Za-z0-9_]*)[ \t]*[({,=]/gm;
  const snakeCase = name => name.replace(/([a-z])([A-Z])/g, '$1_$2').toLowerCase();
  add('capability-operation',
    [...read(`${capability}/src/lib.rs`).matchAll(/=> "([a-z]+\.[a-z_]+)":/g)].map(match => match[1]),
  );
  add('capability-error', rustMembers(`${capability}/src/lib.rs`, 'pub enum Error', variant).map(snakeCase));
  add('capability-contract-version',
    rustMembers(`${capability}/src/lib.rs`, 'pub enum ContractVersion', variant).map(name => name.toLowerCase()),
  );
  add('agent-message', rustMembers(`${protocol}/src/lib.rs`, 'pub enum Message', variant).map(snakeCase));
  add('capability-limit', rustMembers(`${capability}/src/bounds.rs`, 'pub struct Limits', /^    pub (\w+):/gm));
  add('node-deadline', rustMembers(`${protocol}/src/driver.rs`, 'pub struct Deadlines', /^    pub (\w+):/gm));
  add('stream-conformance', rustMembers(`${capability}/src/conformance/streams.rs`, 'pub enum Case', variant).map(snakeCase));
  add('agent-protocol-limit', ['codec.rs', 'session.rs'].flatMap(file =>
    [...read(`${protocol}/src/${file}`).matchAll(/^pub const ([A-Z_]+):/gm)].map(match => match[1]),
  ));
}
