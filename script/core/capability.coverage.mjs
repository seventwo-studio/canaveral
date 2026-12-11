const capability = 'crates/canaveral-capability';
const protocol = 'crates/canaveral-agent-protocol';
const daemon = 'crates/canaverald/src';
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
  const variant = /^    ([A-Z][A-Za-z0-9_]*)[ \t]*[({,=]/gm;
  const snakeCase = name => name.replace(/([a-z])([A-Z])/g, '$1_$2').toLowerCase();
  const constants = (path, pattern) => [...read(path).matchAll(pattern)].map(match => match[1]);

  add('capability-operation', constants(`${capability}/src/lib.rs`, /=> "([a-z]+\.[a-z_]+)":/g));
  add('capability-error', rustMembers(`${capability}/src/lib.rs`, 'pub enum Error', variant).map(snakeCase));
  add('capability-contract-version',
    rustMembers(`${capability}/src/lib.rs`, 'pub enum ContractVersion', variant).map(name => name.toLowerCase()),
  );
  add('agent-message', rustMembers(`${protocol}/src/lib.rs`, 'pub enum Message', variant).map(snakeCase));
  add('capability-limit', rustMembers(`${capability}/src/bounds.rs`, 'pub struct Limits', /^    pub (\w+):/gm));
  add('capability-limit', rustMembers(`${capability}/src/bounds.rs`, 'pub struct NetworkLimits', /^    pub (\w+):/gm)
    .map(limit => `network.${limit}`));
  add('node-deadline', rustMembers(`${protocol}/src/driver.rs`, 'pub struct Deadlines', /^    pub (\w+):/gm));
  add('stream-conformance', rustMembers(`${capability}/src/conformance/streams.rs`, 'pub enum Case', variant).map(snakeCase));
  add('agent-protocol-limit', ['codec.rs', 'session.rs']
    .flatMap(file => constants(`${protocol}/src/${file}`, /^pub const ([A-Z_]+):/gm)));
  add('agent-protocol-limit',
    constants('crates/canaveral-agent/src/server.rs', /^const (FRAME_QUEUE_\w+|MAX_INPUT_BEFORE_DISPATCH):/gm));

  // The daemon's lease capability routes and host-side capability providers.
  add('limit', ['api/capabilities.rs', 'capability_host.rs'].flatMap(file =>
    constants(`${daemon}/${file}`, /^const (MAX_LEASE_CLAIM_ATTEMPTS|MAX_CAPABILITY_\w+_PER_\w+):/gm)));
  add('limit',
    constants(`${daemon}/capability_host/lifecycle.rs`, /^const (MAX_LIFECYCLE_\w+|LIFECYCLE_EFFECT_TIMEOUT):/gm));
  const traits = [
    ['capability_host.rs', 'TargetConnector'],
    ['capability_host.rs', 'CapabilityHop'],
    ['capability_host/providers.rs', 'HostCapabilityProvider'],
    ['capability_host/lifecycle.rs', 'LifecycleDriver'],
    ['capability_host/lifecycle.rs', 'LifecycleAuthority'],
    ['capability_host/rfb.rs', 'RfbEndpoint'],
    ['capability_host/ssh/transport.rs', 'SshEndpoint'],
    ['capability_host/ssh/transport.rs', 'SshSecretResolver'],
  ];
  add('trait', traits.flatMap(([path, name]) =>
    rustMembers(`${daemon}/${path}`, `pub trait ${name}\\b`, /^    (?:async )?fn (\w+)\b/gm)
      .map(method => `${name}.${method}`)));
}
