use crate::{
    cli::{Failure, Output},
    local, private_file,
};
use canaveral_domain::MemoryStore;
use canaverald::{initialise, serve, BoundListener, ListenConfig};
use clap::Args;
use serde::Deserialize;
use std::{env, fs, net::SocketAddr, path::PathBuf, sync::Arc};
use uuid::Uuid;

const CORE: &str = "canaveral-core";

#[derive(Args, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Settings {
    #[arg(long, env = "CANAVERAL_CORE_BIND")]
    pub bind: Option<SocketAddr>,
    #[arg(long, env = "CANAVERAL_CORE_ORIGIN")]
    pub origin: Option<String>,
    #[arg(long, env = "CANAVERAL_CORE_TLS_CERT")]
    pub tls_cert: Option<PathBuf>,
    #[arg(long, env = "CANAVERAL_CORE_TLS_KEY")]
    pub tls_key: Option<PathBuf>,
    #[arg(long, env = "CANAVERAL_CORE_DASHBOARD")]
    pub dashboard: Option<PathBuf>,
    #[arg(long, env = "CANAVERAL_CORE_STATE_DIR")]
    pub state_dir: Option<PathBuf>,
    #[arg(long, env = "CANAVERAL_CORE_RUNTIME_DIR")]
    pub runtime_dir: Option<PathBuf>,
    #[arg(long, env = "CANAVERAL_CORE_CONTROL", action = clap::ArgAction::Set)]
    pub control: Option<bool>,
    #[arg(long, env = "CANAVERAL_CORE_HOST", action = clap::ArgAction::Set)]
    pub host: Option<bool>,
    #[arg(long, env = "CANAVERAL_CORE_INSTALLATION_NAME")]
    pub installation_name: Option<String>,
    #[arg(long, env = "CANAVERAL_CORE_NODE_NAME")]
    pub node_name: Option<String>,
}

#[derive(Args)]
pub struct Serve {
    #[arg(long, env = "CANAVERAL_CORE_CONFIG")]
    config: Option<PathBuf>,
    #[arg(long)]
    system: bool,
    #[arg(long)]
    ephemeral_memory_store: bool,
    #[command(flatten)]
    overrides: Settings,
}

struct Paths {
    config: PathBuf,
    state: PathBuf,
    runtime: PathBuf,
}

fn home() -> Result<PathBuf, Failure> {
    env::var_os("HOME")
        .map(PathBuf::from)
        .ok_or(local("HOME is unset"))
}

fn xdg(var: &str, fallback: impl FnOnce() -> PathBuf) -> PathBuf {
    env::var_os(var)
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .unwrap_or_else(fallback)
        .join(CORE)
}

fn paths(system: bool) -> Result<Paths, Failure> {
    if cfg!(target_os = "macos") {
        let base = if system {
            PathBuf::from("/Library")
        } else {
            home()?.join("Library")
        }
        .join("Application Support/Canaveral Core");
        let runtime = if system {
            PathBuf::from("/var/run").join(CORE)
        } else {
            base.join("runtime")
        };
        return Ok(Paths {
            config: base.join("config.json"),
            state: base.join("state"),
            runtime,
        });
    }
    if system {
        return Ok(Paths {
            config: PathBuf::from("/etc").join(CORE).join("config.json"),
            state: PathBuf::from("/var/lib").join(CORE),
            runtime: PathBuf::from("/run").join(CORE),
        });
    }
    let home = home()?;
    let state = xdg("XDG_STATE_HOME", || home.join(".local/state"));
    let runtime = env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .map_or_else(|| state.join("runtime"), |path| path.join(CORE));
    Ok(Paths {
        config: xdg("XDG_CONFIG_HOME", || home.join(".config")).join("config.json"),
        state,
        runtime,
    })
}

pub fn session_path() -> Result<PathBuf, Failure> {
    Ok(paths(false)?.state.join("session.json"))
}

impl Serve {
    pub async fn run(self, output: Output) -> Result<(), Failure> {
        if !self.ephemeral_memory_store {
            return Err(local(
                "this development binary requires --ephemeral-memory-store",
            ));
        }
        let paths = paths(self.system)?;
        let explicit = self.config.is_some();
        let file = match fs::read(self.config.unwrap_or(paths.config)) {
            Ok(bytes) => serde_json::from_slice::<Settings>(&bytes)
                .map_err(|_| local("invalid daemon configuration"))?,
            Err(err) if !explicit && err.kind() == std::io::ErrorKind::NotFound => {
                Settings::default()
            }
            Err(_) => return Err(local("could not read daemon configuration")),
        };
        let flags = self.overrides;
        let control = flags.control.or(file.control).unwrap_or(true);
        let host = flags.host.or(file.host).unwrap_or(true);
        if !control && !host {
            return Err(local("enable at least one role"));
        }
        let listen = ListenConfig {
            bind: flags
                .bind
                .or(file.bind)
                .unwrap_or_else(|| ListenConfig::default().bind),
            certificate: flags.tls_cert.or(file.tls_cert),
            private_key: flags.tls_key.or(file.tls_key),
            origin: flags.origin.or(file.origin),
            dashboard: flags.dashboard.or(file.dashboard),
        };
        let listener = if control {
            Some(
                BoundListener::bind(listen)
                    .await
                    .map_err(|error| Failure::Startup(error.to_string()))?,
            )
        } else {
            None
        };
        let state = flags.state_dir.or(file.state_dir).unwrap_or(paths.state);
        let runtime = flags
            .runtime_dir
            .or(file.runtime_dir)
            .unwrap_or(paths.runtime);
        private_file::private_dir(&state).map_err(|_| local("could not create state directory"))?;
        private_file::private_dir(&runtime)
            .map_err(|_| local("could not create runtime directory"))?;
        tracing::warn!("the ephemeral memory store loses all state when this process exits");
        let store = Arc::new(MemoryStore::default());
        let bootstrap = initialise(
            &*store,
            &state,
            flags
                .installation_name
                .or(file.installation_name)
                .as_deref()
                .unwrap_or("Canaveral"),
            flags
                .node_name
                .or(file.node_name)
                .as_deref()
                .unwrap_or("Local node"),
            host,
        )
        .await
        .map_err(Failure::Api)?;
        let setup_path = if let Some(credential) = bootstrap.setup_credential {
            let path = runtime.join(format!("setup-{}.token", Uuid::new_v4()));
            private_file::write(&path, credential.as_bytes(), false)
                .map_err(|_| local("could not write the operator setup credential file"))?;
            match output {
                Output::Json => println!("{}", serde_json::json!({"setupCredentialFile": path})),
                Output::Text => println!("Operator setup credential file: {}", path.display()),
            }
            Some(path)
        } else {
            None
        };
        let inventory = async {
            if host {
                bootstrap.node.report(&*store, &state).await;
            } else {
                std::future::pending::<()>().await;
            }
        };
        let control_plane = async {
            if let Some(listener) = listener {
                let address = listener
                    .local_addr()
                    .map_err(|_| local("could not read listener address"))?;
                tracing::info!(%address, "control role listening");
                serve(listener, Arc::clone(&store), shutdown())
                    .await
                    .map_err(|_| local("control role stopped"))?;
            } else {
                shutdown().await;
            }
            Ok(())
        };
        let result = tokio::select! {
            result = control_plane => result,
            _ = inventory => Err(local("host role stopped")),
        };
        if let Some(path) = setup_path {
            private_file::remove(&path)
                .map_err(|_| local("could not remove the expired development setup file"))?;
        }
        result
    }
}

async fn shutdown() {
    use tokio::signal::unix::{signal, SignalKind};
    if let Ok(mut terminate) = signal(SignalKind::terminate()) {
        tokio::select! {
            _ = terminate.recv() => {}
            _ = tokio::signal::ctrl_c() => {}
        }
    } else {
        let _ = tokio::signal::ctrl_c().await;
    }
}
