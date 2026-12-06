# Canaveral service installer

This crate installs the running daemon executable as a launchd job on Apple silicon macOS or a systemd unit on Linux. It provisions an unprivileged user and dedicated primary group, records ownership, and reconciles interrupted changes. The daemon CLI integration is described in [INTEGRATION.md](INTEGRATION.md).

A same-version install verifies or repairs the service. An upgrade checks the running daemon and loopback API before committing. A failed upgrade restores the previous executable and service definition. Database contents and schema changes remain on disk. By default, upgrades require matching, known state-format versions. Use `--allow-state-format-change` only with an independent, verified backup and restore plan.

The daemon keeps SQLite and its sidecars in the private `store/` subdirectory of the state directory. Uninstall keeps state and its account. Run `uninstall --purge` to remove state after confirming the installation name from the live daemon, or `uninstall --purge-all-state-without-confirmation` to remove it without prompting. The lock directory and its mode-0600 file remain to coordinate subsequent installer invocations.

Run the portable installer tests with `cargo test -p canaveral-install --locked`. The [native trial](TRIAL.md) checks service startup, OS account provisioning, privileges, logging, rollback and power-loss recovery on disposable machines.
