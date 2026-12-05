# Daemon CLI integration

Add the following to the daemon package's dependencies.

```toml
canaveral-install = { path = "../canaveral-install" }
```

Add the subcommands to `cli::Operation`.

```rust
Install,
Uninstall {
    #[arg(long)]
    purge: bool,
    #[arg(long, requires = "purge")]
    yes_delete_all_state: bool,
},
```

Dispatch these local operations at the beginning of `cli::run`, before opening the API or resolving any session paths. Borrow the command here so the remaining operations can still move it.

```rust
match &args.command {
    Operation::Install => {
        let report = canaveral_install::install_current(env!("CARGO_PKG_VERSION"))
            .map_err(|error| Failure::Startup(error.to_string()))?;
        let change = match report.change {
            canaveral_install::InstallChange::Installed => "installed",
            canaveral_install::InstallChange::Repaired => "repaired",
            canaveral_install::InstallChange::Upgraded => "upgraded",
            canaveral_install::InstallChange::Verified => "verified",
        };
        return Ok(Some(json!({
            "change": change,
            "setupCredentialFile": report.setup_credential_file,
        })));
    }
    Operation::Uninstall { purge, yes_delete_all_state } => {
        let removal = match (*purge, *yes_delete_all_state) {
            (false, _) => canaveral_install::Removal::KeepState,
            (true, false) => canaveral_install::Removal::ConfirmName,
            (true, true) => canaveral_install::Removal::DeleteAllState,
        };
        canaveral_install::uninstall_current(removal)
            .map_err(|error| Failure::Startup(error.to_string()))?;
        return Ok(None);
    }
    _ => {}
}
```

Add `Operation::Install | Operation::Uninstall { .. } => unreachable!(),` to the subsequent exhaustive API dispatch.

The system service uses `serve --system` with explicit `--config`, `--bind`, `--origin`, `--state-dir` and `--runtime-dir` flags. The managed config file contains an empty JSON object. System mode writes `operator-setup.token` in the state directory before proposing initialisation. It preserves the file across restarts until redemption or expiry, then removes it. Only the installer report contains the path. On Linux and macOS an operator can redeem the credential by passing that path directly to `sudo ./canaverald setup --credential-file PATH --display-name NAME`.

Health verification runs the installed executable as the service account with `status --local --system --state-dir PATH --runtime-dir PATH --output json`. It expects camelCase boolean fields `daemonRunning` and `raftRunning` from the local status. Confirmation by name also needs `installationName` from a current committed observation. Health checks additionally expect HTTP 401 from an unauthenticated loopback `GET /api/v1/installation`.
