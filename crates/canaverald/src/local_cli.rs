use crate::config::{self, Serve};
use canaveral_domain::ErrorCode;
use clap::{Parser, Subcommand, ValueEnum};
use serde_json::{json, Value};
use std::{fmt, path::PathBuf};

#[derive(Clone, Copy, ValueEnum)]
pub enum Output {
    Text,
    Json,
}

#[derive(Parser)]
#[command(
    version,
    about,
    arg_required_else_help = true,
    after_help = "Run --version --verbose to inspect the embedded dashboard."
)]
pub struct Args {
    #[arg(long, global = true, value_enum, default_value = "text")]
    pub output: Output,
    #[arg(
        long,
        exclusive = true,
        help = "Print the state format version and exit"
    )]
    state_format_version: bool,
    #[command(subcommand)]
    command: Option<Operation>,
}

impl Args {
    pub fn has_command(&self) -> bool {
        self.command.is_some() && !self.state_format_version
    }
}

#[derive(Subcommand)]
enum Operation {
    Serve(Box<Serve>),
    Join(crate::node_enrolment::Join),
    /// Create a public learner request using this enrolled node's local keys.
    ControlRequest {
        #[arg(long)]
        state_dir: Option<PathBuf>,
        #[arg(long)]
        system: bool,
        #[arg(long)]
        replication_address: std::net::SocketAddr,
        #[arg(long)]
        enrolment_address: Vec<std::net::SocketAddr>,
    },
    #[cfg(feature = "installer")]
    Install(crate::install_cli::Install),
    #[cfg(feature = "installer")]
    Uninstall(crate::install_cli::Uninstall),
    #[command(about = "Read the pending operator setup credential from its private state file")]
    SetupCredential {
        #[arg(long, env = "CANAVERAL_CORE_STATE_DIR")]
        state_dir: Option<PathBuf>,
        #[arg(long)]
        system: bool,
    },
    #[command(about = "Run the native mesh worker inside its provisioned Linux network namespace")]
    MeshWorker(crate::node_enrolment::mesh::Worker),
    #[command(about = "Run the independent supervisor for dedicated Linux container executions")]
    HostExecutor(crate::node_enrolment::executor::Worker),
    #[command(about = "Replace this node's local mesh key while the daemon is stopped")]
    MeshRotateLocal {
        #[arg(long, env = "CANAVERAL_CORE_STATE_DIR")]
        state_dir: Option<PathBuf>,
        #[arg(long)]
        system: bool,
    },
    Status {
        #[arg(long, required = true)]
        local: bool,
        #[arg(long)]
        system: bool,
        #[arg(long)]
        config: Option<PathBuf>,
        #[arg(long)]
        state_dir: Option<PathBuf>,
        #[arg(long)]
        runtime_dir: Option<PathBuf>,
    },
}

#[derive(Debug)]
pub enum Failure {
    Api(ErrorCode),
    Local(&'static str),
    Startup(String),
    Network,
}

impl Failure {
    pub fn exit_code(&self) -> u8 {
        match self {
            Self::Local(_) | Self::Startup(_) => 2,
            Self::Network => 7,
            Self::Api(code) => match code.status() {
                401 | 403 => 3,
                404 | 410 => 4,
                409 | 412 | 428 => 5,
                429 => 6,
                500..=599 => 7,
                _ => 2,
            },
        }
    }

    pub fn json(&self) -> Value {
        match self {
            Self::Api(code) => json!(canaveral_domain::Problem::from(*code)),
            Self::Network => json!({"code": "network_error", "title": self.to_string()}),
            _ => json!({"code": "local_error", "title": self.to_string()}),
        }
    }
}

impl fmt::Display for Failure {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Api(code) => write!(out, "{} ({})", code.title(), code.code()),
            Self::Local(message) => out.write_str(message),
            Self::Startup(message) => out.write_str(message),
            Self::Network => out.write_str("could not complete request to Canaveral"),
        }
    }
}

pub async fn run(args: Args) -> Result<Option<Value>, Failure> {
    match args
        .command
        .expect("subcommand validated before starting the runtime")
    {
        Operation::Join(join) => crate::node_enrolment::join(join).await.map(Some),
        Operation::ControlRequest {
            state_dir,
            system,
            replication_address,
            enrolment_address,
        } => {
            let state = config::state_path(system, state_dir)?;
            crate::node_enrolment::BootstrapReplica::learner_request(
                &state,
                replication_address,
                enrolment_address,
            )
            .map(Some)
        }
        #[cfg(feature = "installer")]
        Operation::Install(options) => crate::install_cli::install(&options),
        #[cfg(feature = "installer")]
        Operation::Uninstall(options) => crate::install_cli::uninstall(&options),
        Operation::Serve(serve) => {
            Box::pin(serve.run(args.output)).await?;
            Ok(None)
        }
        Operation::Status {
            local: _,
            system,
            config,
            state_dir,
            runtime_dir,
        } => config::inspect_local(system, config, state_dir, runtime_dir).map(Some),
        Operation::SetupCredential { state_dir, system } => {
            let token = config::setup_credential(state_dir, system)?;
            Ok(Some(json!({"setupCredential": token})))
        }
        Operation::MeshWorker(worker) => {
            worker.run().await?;
            Ok(None)
        }
        Operation::HostExecutor(worker) => {
            worker.run().await?;
            Ok(None)
        }
        Operation::MeshRotateLocal { state_dir, system } => {
            let state = config::state_path(system, state_dir)?;
            crate::node_enrolment::mesh::IdentityFile::rotate(&state)?;
            Ok(Some(json!({})))
        }
    }
}

#[cfg(test)]
mod tests {
    use clap::{CommandFactory, Parser};

    #[test]
    fn daemon_command_surface_is_local() {
        let grammar = super::Args::command();
        let commands = grammar
            .get_subcommands()
            .map(clap::Command::get_name)
            .collect::<Vec<_>>();
        let mut expected = vec![
            "serve",
            "join",
            "control-request",
            "setup-credential",
            "mesh-worker",
            "host-executor",
            "mesh-rotate-local",
            "status",
        ];
        expected.extend(
            ["install", "uninstall"]
                .into_iter()
                .filter(|_| cfg!(feature = "installer")),
        );
        assert_eq!(commands, expected);
        assert!(super::Args::try_parse_from(["canaverald", "status"]).is_err());
        assert!(super::Args::try_parse_from(["canaverald", "status", "--local"]).is_ok());
        for name in ["api", "session_file", "ca_cert", "operation_id"] {
            assert!(!grammar.get_arguments().any(|arg| arg.get_id() == name));
        }
    }

    #[test]
    fn subcommand_inventory() {
        fn collect(command: &clap::Command, prefix: &str, paths: &mut Vec<String>) {
            for subcommand in command.get_subcommands() {
                let name = subcommand.get_name();
                let path = if prefix.is_empty() {
                    name.to_owned()
                } else {
                    format!("{prefix} {name}")
                };
                collect(subcommand, &path, paths);
                paths.push(path);
            }
        }

        let command = super::Args::command();
        let mut paths = Vec::new();
        collect(&command, "", &mut paths);
        println!("CORE_CLI_SUBCOMMANDS={}", serde_json::json!(paths));
    }
}
