const installer = 'crates/canaveral-install/src';
const unix = 'core/installer';
const windows = 'core/installer-windows';

// The exact runners of each platform job. The checker compares them with the
// workflow, so dropping a platform from the matrix fails coverage.
export const runners = {
  [unix]: ['ubuntu-24.04', 'macos-15'],
  [windows]: ['windows-2025'],
};

export const rustRuns = [
  {
    job: unix,
    command: 'cargo test -p canaveral-install --all-features --locked',
    targets: ['canaveral_install'],
    platformJob: true,
  },
  {
    job: unix,
    command: 'cargo test -p canaverald --bin canaverald --test install_commands --test installer --locked',
    targets: ['canaverald-bin', 'install_commands', 'installer'],
    platformJob: true,
  },
  {
    job: unix,
    command: 'cargo test -p canaverald --no-default-features --locked',
    targets: ['install_commands'],
    suffix: '-no-installer',
    platformJob: true,
  },
  {
    job: windows,
    command: 'cargo test -p canaveral-install --all-features --locked',
    targets: ['canaveral_install'],
    platformJob: true,
  },
  {
    job: windows,
    command: 'cargo test -p canaverald --bin canaverald --test install_commands --locked',
    targets: ['canaverald-bin', 'install_commands'],
    platformJob: true,
  },
  {
    job: windows,
    command: 'cargo test -p canaverald --test install_commands --no-default-features --locked',
    targets: ['install_commands'],
    suffix: '-no-installer',
    platformJob: true,
  },
];

export function derive(add, rustMembers, read, cli) {
  // Installer flags come from the compiled Clap tree that the foundation
  // daemon run reports alongside its subcommands.
  add('installer-cli', [...(cli?.installerFlags ?? [])]);
  const variant = /^    ([A-Z][A-Za-z0-9_]*)[ \t]*[({,=]/gm;
  for (const [kind, declaration] of Object.entries({
    'installer-error': 'pub enum Error',
    'installer-change': 'pub enum InstallChange',
    'installer-removal': 'pub enum Removal',
    'installer-operation': 'enum Operation',
    'installer-phase': 'enum Phase',
  })) {
    add(kind, rustMembers(`${installer}/lib.rs`, declaration, variant));
  }
  add('installer-platform', rustMembers(`${installer}/layout.rs`, 'pub enum Platform', variant));
  for (const [path, name] of [[`${installer}/host.rs`, 'Host'], [`${installer}/tests.rs`, 'FixtureDaemon']]) {
    add('trait', rustMembers(path, `pub trait ${name}\\b`, /^    (?:async )?fn (\w+)\b/gm)
      .map(method => `${name}.${method}`));
  }
}
