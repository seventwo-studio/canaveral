//! Exercise the real installer with a candidate daemon executable.
//! The default subcommand acts as the CLI entry point when used by canaverald.

use canaveral_install::{install_current, uninstall_current, Removal, StateFormat};
use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<_> = std::env::args().skip(1).collect();
    let args: Vec<_> = args.iter().map(String::as_str).collect();
    let result = match args.as_slice() {
        // A daemon passes the formats its store crate compiles in.
        ["install"] => install_current(
            env!("CARGO_PKG_VERSION"),
            StateFormat {
                schema: 1,
                raft: 1,
                snapshot: "EXAMPLE".into(),
            },
        )
        .map(|report| {
            if let Some(path) = report.setup_credential_file {
                println!("Operator setup credential file: {}", path.display());
            }
        }),
        ["uninstall"] => uninstall_current(Removal::KeepState),
        ["uninstall", "--purge"] => uninstall_current(Removal::ConfirmName),
        ["uninstall", "--purge", "--yes-delete-all-state"] => {
            uninstall_current(Removal::DeleteAllState)
        }
        _ => {
            eprintln!("Usage: service install | uninstall [--purge [--yes-delete-all-state]]");
            return ExitCode::from(2);
        }
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}
