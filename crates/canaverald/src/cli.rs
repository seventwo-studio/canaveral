use crate::{
    config::{self, Serve},
    local, private_file,
};
use canaveral_domain::{CredentialKind, ErrorCode};
use clap::{Parser, Subcommand, ValueEnum};
use reqwest::{Method, Url};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    fmt,
    path::{Path, PathBuf},
    time::Duration,
};
use uuid::Uuid;

mod cluster;
mod ingress_client;
#[path = "mcp/mod.rs"]
mod mcp;
mod permanent;
mod resources;
mod volume;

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
        global = true,
        env = "CANAVERAL_CORE_API",
        default_value = "http://127.0.0.1:8080"
    )]
    api: Url,
    #[arg(long, global = true, env = "CANAVERAL_CORE_SESSION_FILE")]
    session_file: Option<PathBuf>,
    #[arg(
        long,
        global = true,
        env = "CANAVERAL_CORE_CA_CERT",
        help = "Trust this PEM CA for HTTPS"
    )]
    ca_cert: Option<PathBuf>,
    #[arg(
        long,
        global = true,
        help = "Reuse the ID only with the same method, path and intent"
    )]
    operation_id: Option<Uuid>,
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
    #[command(about = "Serve project-scoped MCP tools over stdio")]
    Mcp(mcp::Options),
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
    Node {
        #[command(subcommand)]
        command: cluster::Node,
    },
    NodeDefaults {
        #[command(subcommand)]
        command: cluster::Defaults,
    },
    JoinToken {
        #[command(subcommand)]
        command: cluster::Token,
    },
    #[cfg(feature = "installer")]
    #[command(flatten)]
    Installer(crate::install_cli::ServiceCommand),
    Setup {
        #[arg(long)]
        credential_file: Option<PathBuf>,
        #[arg(long, conflicts_with = "accept")]
        password_file: Option<PathBuf>,
        #[arg(long, required_unless_present = "accept", conflicts_with = "accept")]
        display_name: Option<String>,
        #[arg(long, help = "Join under the account in the session file")]
        accept: bool,
    },
    Login {
        account_id: Uuid,
        #[arg(long)]
        password_file: Option<PathBuf>,
    },
    #[command(about = "Read the pending operator setup credential from its private state file")]
    SetupCredential {
        #[arg(long, env = "CANAVERAL_CORE_STATE_DIR")]
        state_dir: Option<PathBuf>,
        #[arg(long)]
        system: bool,
    },
    Logout,
    Whoami,
    #[command(about = "Run the native mesh worker inside its provisioned Linux network namespace")]
    MeshWorker(crate::node_enrolment::mesh::Worker),
    #[command(about = "Run the independent supervisor for dedicated Linux container executions")]
    HostExecutor(crate::node_enrolment::executor::Worker),
    #[command(
        about = "Remove the container namespace a previous executor journal left behind, with the executor stopped"
    )]
    HostExecutorClearNamespace(crate::node_enrolment::executor::ClearNamespace),
    #[command(about = "Replace this node's local mesh key while the daemon is stopped")]
    MeshRotateLocal {
        #[arg(long, env = "CANAVERAL_CORE_STATE_DIR")]
        state_dir: Option<PathBuf>,
        #[arg(long)]
        system: bool,
    },
    Status {
        #[arg(long)]
        local: bool,
        #[arg(long, requires = "local")]
        system: bool,
        #[arg(long, requires = "local")]
        config: Option<PathBuf>,
        #[arg(long, requires = "local")]
        state_dir: Option<PathBuf>,
        #[arg(long, requires = "local")]
        runtime_dir: Option<PathBuf>,
    },
    Org {
        #[command(subcommand)]
        command: resources::Org,
    },
    Member {
        #[arg(long)]
        organisation: Uuid,
        #[arg(long)]
        project: Option<Uuid>,
        #[command(subcommand)]
        command: resources::Member,
    },
    Project {
        #[arg(long)]
        organisation: Uuid,
        #[command(subcommand)]
        command: resources::Project,
    },
    Volume {
        #[arg(long)]
        organisation: Uuid,
        #[arg(long)]
        project: Uuid,
        #[command(subcommand)]
        command: volume::Command,
    },
    Ingress {
        #[command(subcommand)]
        command: ingress_client::Command,
    },
    Service {
        #[command(flatten)]
        scope: ingress_client::Scope,
        #[command(subcommand)]
        command: ingress_client::Service,
    },
    Permanent {
        #[arg(long)]
        organisation: Uuid,
        #[arg(long)]
        project: Uuid,
        #[arg(value_enum)]
        kind: permanent::Kind,
        #[command(subcommand)]
        command: permanent::Command,
    },
    Key {
        #[arg(long)]
        organisation: Uuid,
        #[arg(long)]
        project: Uuid,
        #[command(subcommand)]
        command: resources::Key,
    },
}

#[derive(Debug)]
pub enum Failure {
    Api(ErrorCode),
    CurrentVersion { code: ErrorCode, version: u64 },
    ControlLeader(std::net::SocketAddr),
    Local(&'static str),
    Startup(String),
    Network,
}

impl Failure {
    pub fn exit_code(&self) -> u8 {
        match self {
            Self::Local(_) | Self::Startup(_) => 2,
            Self::Network | Self::ControlLeader(_) => 7,
            Self::Api(code) | Self::CurrentVersion { code, .. } => match code.status() {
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
            Self::CurrentVersion { code, version } => {
                let mut problem = json!(canaveral_domain::Problem::from(*code));
                problem["etag"] = json!(format!("\"{version}\""));
                problem
            }
            Self::ControlLeader(address) => {
                json!({"code": "control_leader_required", "leader": address})
            }
            Self::Network => json!({"code": "network_error", "title": self.to_string()}),
            _ => json!({"code": "local_error", "title": self.to_string()}),
        }
    }
}

impl fmt::Display for Failure {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Api(code) => write!(out, "{} ({})", code.title(), code.code()),
            Self::CurrentVersion { code, version } => write!(
                out,
                "{} ({}). Current ETag: \"{version}\"",
                code.title(),
                code.code()
            ),
            Self::ControlLeader(address) => write!(
                out,
                "Retry on control leader {address} (control_leader_required)"
            ),
            Self::Local(message) => out.write_str(message),
            Self::Startup(message) => out.write_str(message),
            Self::Network => out.write_str("could not complete request to Canaveral"),
        }
    }
}

#[derive(Serialize, Deserialize)]
struct StoredSession {
    origin: String,
    token: String,
}

struct Api {
    base: String,
    http: reqwest::Client,
    session_file: PathBuf,
    operation_id: Option<Uuid>,
}

impl Api {
    fn open(
        url: Url,
        session_file: PathBuf,
        operation_id: Option<Uuid>,
        ca_cert: Option<&Path>,
    ) -> Result<Self, Failure> {
        let local = matches!(url.host_str(), Some("127.0.0.1" | "localhost" | "[::1]"))
            || url
                .host_str()
                .and_then(|host| host.parse::<std::net::IpAddr>().ok())
                .is_some_and(|ip| ip.is_loopback());
        if (url.scheme() != "https" && !(url.scheme() == "http" && local))
            || url.path() != "/"
            || !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
        {
            return Err(crate::local(
                "API address must be an HTTPS origin or a loopback HTTP origin",
            ));
        }
        let mut builder = reqwest::Client::builder()
            .no_proxy()
            .use_rustls_tls()
            .tls_built_in_root_certs(false)
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(30));
        if url.scheme() == "https" {
            let path = ca_cert.ok_or(crate::local("HTTPS requires --ca-cert"))?;
            let pem = std::fs::read(path)
                .map_err(|_| crate::local("could not read HTTPS CA certificate"))?;
            let root = reqwest::Certificate::from_pem(&pem)
                .map_err(|_| crate::local("invalid HTTPS CA certificate"))?;
            builder = builder.add_root_certificate(root);
        }
        let http = builder.build().map_err(|_| Failure::Network)?;
        Ok(Self {
            base: url.origin().ascii_serialization(),
            http,
            session_file,
            operation_id,
        })
    }

    fn session(&self) -> Result<StoredSession, Failure> {
        let text = private_file::read(&self.session_file).map_err(|err| {
            if err.kind() == std::io::ErrorKind::NotFound {
                Failure::Api(ErrorCode::Unauthenticated)
            } else {
                local("could not read user-only session file")
            }
        })?;
        let session: StoredSession =
            serde_json::from_str(&text).map_err(|_| local("invalid session file"))?;
        if session.origin != self.base || CredentialKind::Session.verifier(&session.token).is_err()
        {
            return Err(local("session file is invalid for this API origin"));
        }
        Ok(session)
    }

    fn save_session(&self, token: &str) -> Result<(), Failure> {
        CredentialKind::Session
            .verifier(token)
            .map_err(|_| Failure::Network)?;
        let bytes = serde_json::to_vec(&StoredSession {
            origin: self.base.clone(),
            token: token.to_owned(),
        })
        .map_err(|_| local("could not encode session file"))?;
        private_file::write(&self.session_file, &bytes, true)
            .map_err(|_| local("could not write user-only session file"))
    }

    async fn call(
        &self,
        method: Method,
        path: &str,
        body: Option<Value>,
        version: Option<u64>,
        authorised: bool,
    ) -> Result<Value, Failure> {
        let mut req = self
            .http
            .request(method.clone(), format!("{}/api/v1{path}", self.base));
        if authorised {
            req = req.bearer_auth(self.session()?.token);
        }
        if method != Method::GET {
            req = req.header(
                "Operation-Id",
                self.operation_id.unwrap_or_else(Uuid::new_v4).to_string(),
            );
        }
        if let Some(version) = version {
            req = req.header("If-Match", format!("\"{version}\""));
        }
        if let Some(body) = body {
            req = req.json(&body);
        }
        let res = req.send().await.map_err(|_| Failure::Network)?;
        let version = res
            .headers()
            .get(reqwest::header::ETAG)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.strip_prefix('"')?.strip_suffix('"')?.parse::<u64>().ok());
        if !res.status().is_success() {
            let conflict = res.status() == reqwest::StatusCode::PRECONDITION_FAILED;
            let leader = res
                .headers()
                .get("canaveral-leader")
                .and_then(|value| value.to_str().ok())
                .and_then(|address| address.parse().ok());
            #[derive(Deserialize)]
            struct Code {
                code: ErrorCode,
            }
            let problem = res.json::<Code>().await.map_err(|_| Failure::Network)?;
            if let (true, Some(version)) = (conflict, version) {
                return Err(Failure::CurrentVersion {
                    code: problem.code,
                    version,
                });
            }
            if let Some(address) =
                leader.filter(|_| problem.code == ErrorCode::ControlLeaderRequired)
            {
                return Err(Failure::ControlLeader(address));
            }
            return Err(Failure::Api(problem.code));
        }
        if res.status() == reqwest::StatusCode::NO_CONTENT {
            return Ok(json!({}));
        }
        let mut value = res.json::<Value>().await.map_err(|_| Failure::Network)?;
        // Organisation versions are transport metadata. Make them available to
        // CLI callers, which supply the version when they edit an organisation.
        if let (Some(version), Some(object)) = (version, value.as_object_mut()) {
            object.entry("version").or_insert(json!(version));
        }
        Ok(value)
    }

    async fn get(&self, path: &str) -> Result<Value, Failure> {
        self.call(Method::GET, path, None, None, true).await
    }
    async fn put(&self, path: &str, body: Value) -> Result<Value, Failure> {
        self.call(Method::PUT, path, Some(body), None, true).await
    }
    async fn patch(&self, path: &str, version: u64, body: Value) -> Result<Value, Failure> {
        self.call(Method::PATCH, path, Some(body), Some(version), true)
            .await
    }
    async fn delete(&self, path: &str, version: u64) -> Result<Value, Failure> {
        self.call(Method::DELETE, path, None, Some(version), true)
            .await
    }
}

fn secret(file: Option<&Path>, prompt: &str) -> Result<String, Failure> {
    match file {
        Some(file) => private_file::read(file)
            .map(|value| value.trim_end_matches(['\r', '\n']).to_owned())
            .map_err(|_| local("could not read user-only credential file")),
        None => rpassword::prompt_password(prompt)
            .map_err(|_| local("could not read secret from terminal")),
    }
}

fn token(kind: CredentialKind) -> Result<String, Failure> {
    kind.generate()
        .map_err(|_| local("could not generate credentials"))
}

pub async fn run(args: Args) -> Result<Option<Value>, Failure> {
    let command = args
        .command
        .expect("subcommand validated before starting the runtime");
    if let Operation::Join(join) = command {
        return crate::node_enrolment::join(join).await.map(Some);
    }
    if let Operation::ControlRequest {
        state_dir,
        system,
        replication_address,
        enrolment_address,
    } = command
    {
        let state = config::state_path(system, state_dir)?;
        return crate::node_enrolment::BootstrapReplica::learner_request(
            &state,
            replication_address,
            enrolment_address,
        )
        .map(Some);
    }
    #[cfg(feature = "installer")]
    if let Operation::Installer(command) = &command {
        return command
            .run()
            .map_err(|error| Failure::Startup(error.to_string()));
    }
    if let Operation::Serve(serve) = command {
        Box::pin(serve.run(args.output)).await?;
        return Ok(None);
    }
    if let Operation::Status {
        local: true,
        system,
        config,
        state_dir,
        runtime_dir,
    } = command
    {
        return config::inspect_local(system, config, state_dir, runtime_dir).map(Some);
    }
    if let Operation::SetupCredential { state_dir, system } = command {
        let token = config::setup_credential(state_dir, system)?;
        return Ok(Some(json!({"setupCredential": token})));
    }
    if let Operation::Mcp(options) = command {
        let api = Api::open(args.api, PathBuf::new(), None, args.ca_cert.as_deref())?;
        mcp::run(api, options).await?;
        return Ok(None);
    }
    if let Operation::MeshWorker(worker) = command {
        worker.run().await?;
        return Ok(None);
    }
    if let Operation::HostExecutor(worker) = command {
        worker.run().await?;
        return Ok(None);
    }
    if let Operation::HostExecutorClearNamespace(clear) = command {
        return clear.run().map(Some);
    }
    if let Operation::MeshRotateLocal { state_dir, system } = command {
        let state = config::state_path(system, state_dir)?;
        crate::node_enrolment::mesh::IdentityFile::rotate(&state)?;
        return Ok(Some(json!({})));
    }
    let file = match args.session_file {
        Some(file) => file,
        None => config::session_path()?,
    };
    let api = Api::open(args.api, file, args.operation_id, args.ca_cert.as_deref())?;
    let result = match command {
        Operation::Serve(_)
        | Operation::HostExecutor(_)
        | Operation::HostExecutorClearNamespace(_)
        | Operation::Join(_)
        | Operation::Mcp(_)
        | Operation::MeshWorker(_)
        | Operation::MeshRotateLocal { .. }
        | Operation::SetupCredential { .. }
        | Operation::ControlRequest { .. } => {
            unreachable!()
        }
        Operation::Node { command } => command.run(&api).await?,
        Operation::NodeDefaults { command } => command.run(&api).await?,
        Operation::JoinToken { command } => command.run(&api).await?,
        #[cfg(feature = "installer")]
        Operation::Installer(_) => unreachable!(),
        Operation::Setup {
            credential_file,
            password_file,
            display_name,
            accept,
        } => {
            let credential = secret(credential_file.as_deref(), "Setup credential: ")?;
            let digest = CredentialKind::Setup
                .verifier(&credential)
                .map_err(|_| Failure::Api(ErrorCode::InvalidCredentials))?;
            let body = if accept {
                json!({"token": credential})
            } else {
                let password = secret(password_file.as_deref(), "New password: ")?;
                json!({"token": credential, "displayName": display_name, "password": password})
            };
            let result = api
                .call(Method::PUT, "/auth/setup", Some(body), None, accept)
                .await;
            if !accept
                && matches!(
                    result,
                    Err(Failure::Network | Failure::Api(ErrorCode::Unavailable))
                )
            {
                eprintln!(
                    "Setup status is uncertain. Login ID: {}",
                    digest.setup_account_id()
                );
            }
            result?
        }
        Operation::Login {
            account_id,
            password_file,
        } => {
            let password = secret(password_file.as_deref(), "Password: ")?;
            let result = api
                .call(
                    Method::PUT,
                    &format!("/auth/sessions/{}", Uuid::new_v4()),
                    Some(json!({
                        "accountId": account_id, "password": password, "delivery": "bearer",
                    })),
                    None,
                    false,
                )
                .await?;
            let token = result
                .get("token")
                .and_then(Value::as_str)
                .ok_or(Failure::Network)?;
            api.save_session(token)?;
            result.get("session").cloned().ok_or(Failure::Network)?
        }
        Operation::Logout => {
            match api
                .call(Method::DELETE, "/auth/sessions/current", None, None, true)
                .await
            {
                Ok(_) | Err(Failure::Api(ErrorCode::Unauthenticated)) => {
                    private_file::remove(&api.session_file)
                        .map_err(|_| local("could not remove session file"))?;
                    json!({})
                }
                Err(error) => return Err(error),
            }
        }
        Operation::Whoami => api.get("/me").await?,
        Operation::Status { .. } => {
            let installation = api.get("/installation").await?;
            let nodes = api.get("/nodes").await?;
            let diagnostics = api.get("/installation/diagnostics").await?;
            json!({"installation": installation, "nodes": nodes["items"], "diagnostics": diagnostics})
        }
        Operation::Org { command } => command.run(&api).await?,
        Operation::Member {
            organisation,
            project,
            command,
        } => command.run(&api, organisation, project).await?,
        Operation::Project {
            organisation,
            command,
        } => command.run(&api, organisation).await?,
        Operation::Volume {
            organisation,
            project,
            command,
        } => command.run(&api, organisation, project).await?,
        Operation::Ingress { command } => command.run(&api).await?,
        Operation::Service { scope, command } => command.run(&api, scope).await?,
        Operation::Permanent {
            organisation,
            project,
            kind,
            command,
        } => command.run(&api, organisation, project, kind).await?,
        Operation::Key {
            organisation,
            project,
            command,
        } => command.run(&api, organisation, project).await?,
    };
    Ok(Some(result))
}

#[cfg(test)]
mod tests {
    use clap::CommandFactory;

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
        let flags: Vec<_> = command
            .get_arguments()
            .filter_map(|arg| {
                arg.get_long()
                    .filter(|name| *name == "state-format-version")
            })
            .map(|name| format!("--{name}"))
            .chain(
                ["install", "uninstall"]
                    .into_iter()
                    .filter_map(|name| command.find_subcommand(name))
                    .flat_map(|subcommand| {
                        subcommand
                            .get_arguments()
                            .filter(|arg| !arg.is_global_set())
                            .filter_map(|arg| arg.get_long())
                            .map(|flag| format!("{} --{flag}", subcommand.get_name()))
                    }),
            )
            .collect();
        println!("CORE_INSTALLER_CLI_FLAGS={}", serde_json::json!(flags));
    }
}
