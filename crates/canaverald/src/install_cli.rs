use clap::Args;

#[derive(Args)]
pub(crate) struct Install {
    #[arg(long, help = "Allow the installer to replace a different state format")]
    allow_state_format_change: bool,
}

#[derive(Args)]
pub(crate) struct Uninstall {
    #[arg(
        long,
        conflicts_with = "purge_all_state_without_confirmation",
        help = "Delete state after confirming the installation name"
    )]
    purge: bool,
    #[arg(
        long,
        conflicts_with = "purge",
        help = "Delete all state without prompting"
    )]
    purge_all_state_without_confirmation: bool,
}

/// The state formats compiled into this build. The installer compares them
/// with the installed release without executing the candidate image. The
/// store, and with it the state, exists only where a node can run.
#[cfg(all(feature = "installer", unix))]
pub(crate) fn state_format() -> canaveral_install::StateFormat {
    canaveral_install::StateFormat {
        schema: canaveral_store::STATE_FORMAT_VERSION,
        raft: canaveral_store::RAFT_FORMAT_VERSION,
        snapshot: canaveral_store::SNAPSHOT_FORMAT.into(),
    }
}

#[derive(clap::Subcommand)]
pub(crate) enum ServiceCommand {
    Install(Install),
    Uninstall(Uninstall),
}

#[cfg(feature = "installer")]
impl ServiceCommand {
    pub(crate) fn run(&self) -> canaveral_install::Result<Option<serde_json::Value>> {
        self.run_with(
            |version, options| {
                #[cfg(unix)]
                return canaveral_install::install_current_with_options(
                    version,
                    state_format(),
                    options,
                );
                #[cfg(not(unix))]
                {
                    let _ = (version, options);
                    Err(canaveral_install::Error::Unsupported)
                }
            },
            canaveral_install::uninstall_current,
        )
    }

    pub(crate) fn run_with(
        &self,
        install: impl FnOnce(
            &str,
            canaveral_install::InstallOptions,
        ) -> canaveral_install::Result<canaveral_install::InstallReport>,
        uninstall: impl FnOnce(canaveral_install::Removal) -> canaveral_install::Result<()>,
    ) -> canaveral_install::Result<Option<serde_json::Value>> {
        use canaveral_install::{InstallChange, InstallOptions, Removal};
        match self {
            Self::Install(args) => {
                let report = install(
                    env!("CARGO_PKG_VERSION"),
                    InstallOptions {
                        allow_state_format_change: args.allow_state_format_change,
                    },
                )?;
                let change = match report.change {
                    InstallChange::Installed => "installed",
                    InstallChange::Repaired => "repaired",
                    InstallChange::Upgraded => "upgraded",
                    InstallChange::Verified => "verified",
                };
                Ok(Some(serde_json::json!({
                    "change": change,
                    "setupCredentialFile": report.setup_credential_file,
                })))
            }
            Self::Uninstall(args) => {
                let removal = match (args.purge, args.purge_all_state_without_confirmation) {
                    (true, false) => Removal::ConfirmName,
                    (false, true) => Removal::DeleteAllState,
                    _ => Removal::KeepState,
                };
                uninstall(removal)?;
                Ok(None)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[derive(Parser)]
    struct Grammar {
        #[command(subcommand)]
        command: ServiceCommand,
    }

    #[test]
    fn install_state_format_opt_in_is_explicit() {
        for (command, expected) in [
            (vec!["canaverald", "install"], false),
            (
                vec!["canaverald", "install", "--allow-state-format-change"],
                true,
            ),
        ] {
            let args = Grammar::try_parse_from(command).unwrap();
            assert!(matches!(args.command, ServiceCommand::Install(args)
                if args.allow_state_format_change == expected));
        }
    }

    #[test]
    fn uninstall_modes_are_mutually_exclusive_and_default_to_keep_state() {
        let purge_all = "--purge-all-state-without-confirmation";
        for (option, purge, force) in [
            (None, false, false),
            (Some("--purge"), true, false),
            (Some(purge_all), false, true),
        ] {
            let args =
                Grammar::try_parse_from(["canaverald", "uninstall"].into_iter().chain(option))
                    .unwrap();
            assert!(matches!(args.command, ServiceCommand::Uninstall(args)
                if args.purge == purge && args.purge_all_state_without_confirmation == force));
        }
        let error = Grammar::try_parse_from(["canaverald", "uninstall", "--purge", purge_all])
            .err()
            .unwrap();
        assert_eq!(error.kind(), clap::error::ErrorKind::ArgumentConflict);
    }

    #[cfg(feature = "installer")]
    #[test]
    fn dispatch_preserves_the_explicit_install_and_removal_choices() {
        use canaveral_install::{Error, Removal};

        for (flag, allow) in [(None, false), (Some("--allow-state-format-change"), true)] {
            let args =
                Grammar::try_parse_from(["canaverald", "install"].into_iter().chain(flag)).unwrap();
            let result = args.command.run_with(
                |version, options| {
                    assert_eq!(version, env!("CARGO_PKG_VERSION"));
                    assert_eq!(options.allow_state_format_change, allow);
                    Err(Error::StateFormatChange)
                },
                |_| unreachable!("install dispatched to uninstall"),
            );
            assert!(matches!(result, Err(Error::StateFormatChange)));
        }

        for (flag, expected) in [
            (None, Removal::KeepState),
            (Some("--purge"), Removal::ConfirmName),
            (
                Some("--purge-all-state-without-confirmation"),
                Removal::DeleteAllState,
            ),
        ] {
            let args = Grammar::try_parse_from(["canaverald", "uninstall"].into_iter().chain(flag))
                .unwrap();
            let result = args.command.run_with(
                |_, _| unreachable!("uninstall dispatched to install"),
                |removal| {
                    assert_eq!(removal, expected);
                    Ok(())
                },
            );
            assert!(result.unwrap().is_none());
        }
    }

    #[cfg(feature = "installer")]
    #[test]
    fn reports_each_install_result_without_serializing_credential_contents() {
        use canaveral_install::{InstallChange, InstallReport};

        for (change, name, path) in [
            (
                InstallChange::Installed,
                "installed",
                Some("operator-setup.token"),
            ),
            (InstallChange::Repaired, "repaired", None),
            (InstallChange::Upgraded, "upgraded", None),
            (InstallChange::Verified, "verified", None),
        ] {
            let args = Grammar::try_parse_from(["canaverald", "install"]).unwrap();
            let report = args
                .command
                .run_with(
                    |_, _| {
                        Ok(InstallReport {
                            change,
                            setup_credential_file: path.map(Into::into),
                        })
                    },
                    |_| unreachable!("install dispatched to uninstall"),
                )
                .unwrap()
                .unwrap();
            assert_eq!(
                report,
                serde_json::json!({"change": name, "setupCredentialFile": path})
            );
        }
    }
}
