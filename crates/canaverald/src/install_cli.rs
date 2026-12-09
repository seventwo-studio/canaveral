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

#[cfg(feature = "installer")]
pub(crate) fn install(
    args: &Install,
) -> Result<Option<serde_json::Value>, crate::local_cli::Failure> {
    use canaveral_install::{install_current_with_options, InstallChange, InstallOptions};
    let report = install_current_with_options(
        env!("CARGO_PKG_VERSION"),
        InstallOptions {
            allow_state_format_change: args.allow_state_format_change,
        },
    )
    .map_err(|error| crate::local_cli::Failure::Startup(error.to_string()))?;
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

#[cfg(feature = "installer")]
pub(crate) fn uninstall(
    args: &Uninstall,
) -> Result<Option<serde_json::Value>, crate::local_cli::Failure> {
    use canaveral_install::{uninstall_current, Removal};
    let removal = match (args.purge, args.purge_all_state_without_confirmation) {
        (true, false) => Removal::ConfirmName,
        (false, true) => Removal::DeleteAllState,
        _ => Removal::KeepState,
    };
    // ConfirmName delegates the terminal check and prompt to the installer,
    // which verifies the current name again before removing state.
    uninstall_current(removal)
        .map_err(|error| crate::local_cli::Failure::Startup(error.to_string()))?;
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::{Parser, Subcommand};

    #[derive(Parser)]
    struct Grammar {
        #[command(subcommand)]
        command: Command,
    }

    #[derive(Subcommand)]
    enum Command {
        Install(Install),
        Uninstall(Uninstall),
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
            assert!(matches!(args.command, Command::Install(args)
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
            assert!(matches!(args.command, Command::Uninstall(args)
                if args.purge == purge && args.purge_all_state_without_confirmation == force));
        }
        let error = Grammar::try_parse_from(["canaverald", "uninstall", "--purge", purge_all])
            .err()
            .unwrap();
        assert_eq!(error.kind(), clap::error::ErrorKind::ArgumentConflict);
    }
}
