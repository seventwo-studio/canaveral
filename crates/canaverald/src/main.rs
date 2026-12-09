#![forbid(unsafe_code)]

mod cli;
mod config;
#[cfg(any(feature = "installer", test))]
mod install_cli;
mod local_status;
mod node_enrolment;
mod private_file;
#[cfg(all(test, target_os = "linux", feature = "native-host-fixture"))]
#[path = "../../canaveral-container/tests/support/registry.rs"]
mod registry_fixture;
mod remote_placement;

use clap::{CommandFactory, Parser};
use cli::{Args, Failure, Output};
use std::process::ExitCode;

fn main() -> ExitCode {
    // This installer probe must bypass CLI environment and config parsing.
    if std::env::args_os().skip(1).eq(["--state-format-version"]) {
        println!("{}", canaveral_store::STATE_FORMAT_VERSION);
        return ExitCode::SUCCESS;
    }
    let options = || std::env::args_os().skip(1);
    if options().eq(["--version", "--verbose"]) || options().eq(["--verbose", "--version"]) {
        println!("canaverald {}", env!("CARGO_PKG_VERSION"));
        match canaverald::embedded_digest() {
            Some(digest) => println!("embedded dashboard: yes (sha256:{digest})"),
            None => println!("embedded dashboard: no"),
        }
        return ExitCode::SUCCESS;
    }
    let args = Args::parse();
    if !args.has_command() {
        Args::command()
            .error(
                clap::error::ErrorKind::MissingSubcommand,
                "a subcommand is required",
            )
            .exit();
    }
    run(args)
}

/// INFO for the daemon. Raft's own INFO lines narrate every heartbeat and
/// command, about ten a second on a control node, so its crate logs from
/// WARN up.
fn log_filter() -> tracing_subscriber::filter::Targets {
    tracing_subscriber::filter::Targets::new()
        .with_default(tracing::Level::INFO)
        .with_target("openraft", tracing::Level::WARN)
}

#[tokio::main]
async fn run(args: Args) -> ExitCode {
    use tracing_subscriber::layer::SubscriberExt;
    let subscriber = tracing_subscriber::fmt()
        .json()
        .with_writer(std::io::stderr)
        .with_max_level(tracing::Level::INFO)
        .finish()
        .with(log_filter());
    tracing::subscriber::set_global_default(subscriber).expect("install daemon logger");
    let output = args.output;
    match cli::run(args).await {
        Ok(Some(value)) => {
            match output {
                Output::Json => println!("{value}"),
                Output::Text => println!(
                    "{}",
                    serde_json::to_string_pretty(&value).expect("JSON value")
                ),
            }
            ExitCode::SUCCESS
        }
        Ok(None) => ExitCode::SUCCESS,
        Err(failure) => {
            if matches!(output, Output::Json) {
                eprintln!("{}", failure.json());
            } else {
                eprintln!("{failure}");
            }
            ExitCode::from(failure.exit_code())
        }
    }
}

fn local(message: &'static str) -> Failure {
    Failure::Local(message)
}

#[cfg(test)]
mod tests {
    use tracing::Level;

    #[test]
    fn raft_logs_from_warn_and_the_daemon_from_info() {
        let filter = super::log_filter();
        assert!(!filter.would_enable("openraft::core::raft_core", &Level::INFO));
        assert!(!filter.would_enable("openraft", &Level::INFO));
        assert!(filter.would_enable("openraft::raft", &Level::WARN));
        assert!(filter.would_enable("openraft::raft", &Level::ERROR));
        assert!(filter.would_enable("canaverald::node_enrolment::executor", &Level::INFO));
        assert!(filter.would_enable("canaveral_store", &Level::INFO));
        assert!(!filter.would_enable("canaverald::api", &Level::DEBUG));
    }
}
