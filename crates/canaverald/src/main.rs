#![forbid(unsafe_code)]

#[cfg(unix)]
mod cli;
#[cfg(unix)]
mod config;
#[cfg(any(feature = "installer", all(unix, test)))]
mod install_cli;
#[cfg(unix)]
mod local_status;
#[cfg(unix)]
mod node_enrolment;
#[cfg(unix)]
mod private_file;
#[cfg(all(test, target_os = "linux", feature = "native-host-fixture"))]
#[path = "../../canaveral-container/tests/support/registry.rs"]
mod registry_fixture;
#[cfg(unix)]
mod remote_placement;

#[cfg(unix)]
use clap::{CommandFactory, Parser};
#[cfg(unix)]
use cli::{Args, Failure, Output};
use std::process::ExitCode;

#[cfg(unix)]
fn main() -> ExitCode {
    // This installer probe must bypass CLI environment and config parsing.
    if std::env::args_os().skip(1).eq(["--state-format-version"]) {
        println!(
            "schema={} raft={} snapshot={}",
            canaveral_store::STATE_FORMAT_VERSION,
            canaveral_store::RAFT_FORMAT_VERSION,
            canaveral_store::SNAPSHOT_FORMAT,
        );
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

#[cfg(unix)]
/// INFO for the daemon. Raft's own INFO lines narrate every heartbeat and
/// command, about ten a second on a control node, so its crate logs from
/// WARN up.
fn log_filter() -> tracing_subscriber::filter::Targets {
    tracing_subscriber::filter::Targets::new()
        .with_default(tracing::Level::INFO)
        .with_target("openraft", tracing::Level::WARN)
}

#[cfg(unix)]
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

#[cfg(unix)]
fn local(message: &'static str) -> Failure {
    Failure::Local(message)
}

#[cfg(all(not(unix), feature = "installer"))]
fn main() -> ExitCode {
    use clap::Parser;
    #[derive(Parser)]
    #[command(version)]
    struct Args {
        #[arg(long, global = true, value_enum, default_value = "text")]
        output: Output,
        #[command(subcommand)]
        command: install_cli::ServiceCommand,
    }
    #[derive(Clone, clap::ValueEnum)]
    enum Output {
        Text,
        Json,
    }

    let args = Args::parse();
    match args.command.run() {
        Ok(_) => ExitCode::SUCCESS,
        Err(error) => {
            match args.output {
                Output::Text => eprintln!("{error}"),
                Output::Json => eprintln!(
                    "{}",
                    serde_json::json!({"code": "local_error", "title": error.to_string()})
                ),
            }
            ExitCode::from(2)
        }
    }
}

#[cfg(all(not(unix), not(feature = "installer")))]
fn main() -> ExitCode {
    eprintln!("the Canaveral daemon requires Unix");
    ExitCode::from(2)
}

#[cfg(all(unix, test))]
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
