#![forbid(unsafe_code)]

mod cli;
mod config;
mod local_status;
mod private_file;

use clap::Parser;
use cli::{Args, Failure, Output};
use std::process::ExitCode;

#[tokio::main]
async fn main() -> ExitCode {
    let args = Args::parse();
    let subscriber = tracing_subscriber::fmt()
        .json()
        .with_writer(std::io::stderr)
        .with_max_level(tracing::Level::INFO)
        .finish();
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
