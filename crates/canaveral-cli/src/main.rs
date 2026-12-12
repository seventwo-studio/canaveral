#![forbid(unsafe_code)]

mod cli;
mod private_file;

use clap::Parser;
use cli::{Args, Failure, Output};
use std::process::ExitCode;

#[tokio::main]
async fn main() -> ExitCode {
    let args = Args::parse();
    let output = args.output;
    match cli::run(args).await {
        Ok(None) => ExitCode::SUCCESS,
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
