use crate::{
    local,
    local_cli::{Failure, Output},
    local_status::{self, Monitor},
    node_enrolment::{self, HostEnrolmentFailure},
    private_file,
};
use canaveral_domain::{
    Actor, Command, CommandV2, ErrorCode, Mutation, Query, QueryKind, Store, View,
};
use canaveral_store::{OpenError, OpenOptions, SnapshotLimits, SqliteStore, StoreMarker};
use canaverald::{
    control_features::OrdinaryRenewal, initialise_durable, serve_with_diagnostics, Bootstrap,
    BoundListener, Diagnostics, Limits, ListenConfig,
};
use clap::Args;
use serde::Deserialize;
use std::{
    env, fs,
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::Arc,
    time::Instant,
};

const CORE: &str = "canaveral-core";

fn ordinary_renewal(setting: Option<bool>, control: bool) -> Result<OrdinaryRenewal, Failure> {
    match (setting.unwrap_or(false), control) {
        (false, _) => Ok(OrdinaryRenewal::Disabled),
        (true, true) => Ok(OrdinaryRenewal::FixedEpoch),
        (true, false) => Err(local("ordinary_renewal_requires_control")),
    }
}

async fn enrol_bootstrap_host<T>(
    mut enrol: impl AsyncFnMut() -> Result<T, HostEnrolmentFailure>,
) -> Result<T, Failure> {
    use std::time::Duration;
    let mut delay = Duration::from_secs(1);
    loop {
        match enrol().await {
            Ok(member) => return Ok(member),
            Err(HostEnrolmentFailure::Stop(error)) => return Err(error),
            Err(HostEnrolmentFailure::Retry(error)) => {
                tracing::warn!(
                    condition = "bootstrap_host_enrolment_retry", %error,
                    retry_seconds = delay.as_secs(),
                    "first voter host enrolment will retry",
                );
                tokio::time::sleep(delay).await;
                delay = (delay * 2).min(Duration::from_secs(15));
            }
        }
    }
}

#[cfg(test)]
#[tokio::test(start_paused = true)]
async fn bootstrap_host_enrolment_backs_off_until_success_or_terminal_failure() {
    let started = tokio::time::Instant::now();
    let mut schedule = [0, 1, 3, 7, 15, 30, 45].into_iter();
    let recovered = enrol_bootstrap_host(async || {
        assert_eq!(started.elapsed().as_secs(), schedule.next().unwrap());
        if started.elapsed().as_secs() == 45 {
            Ok(42)
        } else {
            Err(HostEnrolmentFailure::Retry(Failure::Network))
        }
    })
    .await;
    assert_eq!(recovered.unwrap(), 42);
    let stopped = enrol_bootstrap_host(async || {
        Err::<(), _>(HostEnrolmentFailure::Stop(local("invalid host fixture")))
    })
    .await;
    assert!(matches!(
        stopped,
        Err(Failure::Local("invalid host fixture"))
    ));
    assert_eq!(started.elapsed().as_secs(), 45);
}

#[derive(Args, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Settings {
    #[arg(long, env = "CANAVERAL_CORE_BIND")]
    pub bind: Option<SocketAddr>,
    /// Address other control nodes and operators use for the HTTP API.
    #[arg(long, env = "CANAVERAL_CORE_API_ADVERTISE")]
    pub api_advertise: Option<SocketAddr>,
    #[arg(long, env = "CANAVERAL_CORE_ENROLMENT_BIND")]
    pub enrolment_bind: Option<SocketAddr>,
    /// Public address nodes use to reach the enrolment listener.
    #[arg(long, env = "CANAVERAL_CORE_ENROLMENT_ADVERTISE")]
    pub enrolment_advertise: Option<SocketAddr>,
    #[arg(long, env = "CANAVERAL_CORE_REPLICATION_BIND")]
    pub replication_bind: Option<SocketAddr>,
    #[arg(long, env = "CANAVERAL_CORE_NODE_CERTIFICATE_SECONDS")]
    pub node_certificate_seconds: Option<u64>,
    #[arg(long, env = "CANAVERAL_CORE_NODE_RENEW_BEFORE_SECONDS")]
    pub node_renew_before_seconds: Option<u64>,
    /// WireGuard UDP address other members can reach. Its absence disables the mesh.
    #[arg(long, env = "CANAVERAL_CORE_MESH_ADVERTISE")]
    pub mesh_advertise: Option<SocketAddr>,
    #[arg(long, env = "CANAVERAL_CORE_MESH_LISTEN_PORT")]
    pub mesh_listen_port: Option<u16>,
    #[arg(long, env = "CANAVERAL_CORE_MESH_INTERFACE")]
    pub mesh_interface: Option<String>,
    #[arg(long, env = "CANAVERAL_CORE_MESH_SOCKET")]
    pub mesh_socket: Option<PathBuf>,
    /// ACME directory URL for managed ingress certificates.
    #[arg(long, env = "CANAVERAL_CORE_ACME_DIRECTORY")]
    pub acme_directory: Option<String>,
    /// Enable managed certificate orders and accept the selected CA's terms.
    #[arg(long, env = "CANAVERAL_CORE_ACME_ACCEPT_TERMS")]
    pub acme_accept_terms: Option<bool>,
    /// Operator-provisioned 32-byte wrapping key for managed certificates.
    #[arg(long, env = "CANAVERAL_CORE_ACME_WRAPPING_KEY_FILE")]
    pub acme_wrapping_key_file: Option<PathBuf>,

    #[arg(long, env = "CANAVERAL_CORE_REGISTRY_IMPORTS")]
    pub registry_imports: Option<PathBuf>,
    #[arg(long, env = "CANAVERAL_CORE_ORIGIN")]
    pub origin: Option<String>,
    #[arg(long, env = "CANAVERAL_CORE_TLS_CERT")]
    pub tls_cert: Option<PathBuf>,
    #[arg(long, env = "CANAVERAL_CORE_TLS_KEY")]
    pub tls_key: Option<PathBuf>,
    #[arg(long, env = "CANAVERAL_CORE_STATE_DIR")]
    pub state_dir: Option<PathBuf>,
    #[arg(long, env = "CANAVERAL_CORE_RUNTIME_DIR")]
    pub runtime_dir: Option<PathBuf>,
    #[arg(long, env = "CANAVERAL_CORE_CONTROL", action = clap::ArgAction::Set)]
    pub control: Option<bool>,
    /// Enable execution renewal on the enrolled single-voter control store.
    #[arg(long, env = "CANAVERAL_CORE_ORDINARY_RENEWAL", action = clap::ArgAction::Set)]
    pub ordinary_renewal: Option<bool>,
    #[arg(long, env = "CANAVERAL_CORE_HOST", action = clap::ArgAction::Set)]
    pub host: Option<bool>,
    #[arg(long, env = "CANAVERAL_CORE_INSTALLATION_NAME")]
    pub installation_name: Option<String>,
    #[arg(long, env = "CANAVERAL_CORE_NODE_NAME")]
    pub node_name: Option<String>,
    #[arg(long, env = "CANAVERAL_CORE_MAX_CONNECTIONS")]
    pub max_connections: Option<usize>,
    #[arg(long, env = "CANAVERAL_CORE_MAX_CONNECTIONS_PER_PREFIX")]
    pub max_connections_per_prefix: Option<usize>,
    #[arg(long, env = "CANAVERAL_CORE_MAX_WATCH_STREAMS")]
    pub max_watch_streams: Option<usize>,
    #[arg(long, env = "CANAVERAL_CORE_MAX_WATCHES_PER_PRINCIPAL")]
    pub max_watches_per_principal: Option<usize>,
    #[arg(long, env = "CANAVERAL_CORE_WATCH_PING_SECONDS")]
    pub watch_ping_seconds: Option<u64>,
    #[arg(long, env = "CANAVERAL_CORE_WATCH_MISSED_PONGS")]
    pub watch_missed_pongs: Option<u32>,
    #[arg(long, env = "CANAVERAL_CORE_SNAPSHOT_TOTAL_BYTES")]
    pub snapshot_total_bytes: Option<u64>,
    #[arg(long, env = "CANAVERAL_CORE_SNAPSHOT_FRAME_BYTES")]
    pub snapshot_frame_bytes: Option<u64>,
}

impl Settings {
    fn acme_directory(&self, file: &Self) -> Result<canaverald::acme::Directory, Failure> {
        self.acme_directory
            .as_deref()
            .or(file.acme_directory.as_deref())
            .map_or(
                Ok(canaverald::acme::Directory::default()),
                canaverald::acme::Directory::from_url,
            )
            .map_err(|_| {
                local(
                    "acme_directory must select the Let's Encrypt production or staging directory",
                )
            })
    }

    fn snapshot_limits(&self, file: &Self) -> SnapshotLimits {
        let defaults = SnapshotLimits::default();
        SnapshotLimits {
            total_bytes: self
                .snapshot_total_bytes
                .or(file.snapshot_total_bytes)
                .unwrap_or(defaults.total_bytes),
            frame_bytes: self
                .snapshot_frame_bytes
                .or(file.snapshot_frame_bytes)
                .unwrap_or(defaults.frame_bytes),
        }
    }
}

#[derive(Args)]
pub struct Serve {
    #[arg(long, env = "CANAVERAL_CORE_CONFIG")]
    config: Option<PathBuf>,
    #[arg(long)]
    system: bool,
    #[command(flatten)]
    overrides: Settings,
}

struct Paths {
    config: PathBuf,
    state: PathBuf,
    runtime: Option<PathBuf>,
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
        let runtime = Some(base.join("runtime"));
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
            runtime: Some(PathBuf::from("/run").join(CORE)),
        });
    }
    let home = home()?;
    let state = xdg("XDG_STATE_HOME", || home.join(".local/state"));
    let runtime = env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .map(|path| path.join(CORE));
    Ok(Paths {
        config: xdg("XDG_CONFIG_HOME", || home.join(".config")).join("config.json"),
        state,
        runtime,
    })
}

pub fn setup_credential(state: Option<PathBuf>, system: bool) -> Result<String, Failure> {
    let state = match state {
        Some(state) => state,
        None => paths(system)?.state,
    };
    let token =
        private_file::read_owned_credential(&state.join("operator-setup.token")).map_err(|_| {
            local("pending setup credential is missing or is not owned by this user with mode 0600")
        })?;
    canaveral_domain::CredentialKind::Setup
        .verifier(&token)
        .map_err(|_| local("invalid pending setup credential file"))?;
    Ok(token)
}

pub(crate) fn state_path(system: bool, path: Option<PathBuf>) -> Result<PathBuf, Failure> {
    match path {
        Some(path) => Ok(path),
        None => Ok(paths(system)?.state),
    }
}

impl Serve {
    pub async fn run(self, output: Output) -> Result<(), Failure> {
        let started = Instant::now();
        let signals = Signals::listen()?;
        let paths = paths(self.system)?;
        let file = read_settings(self.config, &paths.config)?;
        let flags = self.overrides;
        let snapshot_limits = flags.snapshot_limits(&file);
        let acme_directory = flags.acme_directory(&file)?;
        let acme_enabled = flags
            .acme_accept_terms
            .or(file.acme_accept_terms)
            .unwrap_or(false);
        let control = flags.control.or(file.control).unwrap_or(true);
        let ordinary_renewal =
            ordinary_renewal(flags.ordinary_renewal.or(file.ordinary_renewal), control)?;
        if control {
            canaverald::control_proof::check_signing_encoding()
                .map_err(|_| local("control checkpoint encoding does not match the store"))?;
        }
        let api_advertise = flags.api_advertise.or(file.api_advertise);
        if api_advertise
            .is_some_and(|address| !control || address.port() == 0 || address.ip().is_unspecified())
        {
            return Err(local("advertised API address requires a control listener and a concrete address and port"));
        }
        let host = flags.host.or(file.host).unwrap_or(true);
        let state = flags.state_dir.or(file.state_dir).unwrap_or(paths.state);
        let _state_lock = node_enrolment::lock_state(&state)?;
        let runtime = flags
            .runtime_dir
            .or(file.runtime_dir)
            .or(paths.runtime)
            .unwrap_or_else(|| state.join("runtime"));
        let mesh = node_enrolment::mesh::Config {
            advertise: flags.mesh_advertise.or(file.mesh_advertise),
            listen_port: flags
                .mesh_listen_port
                .or(file.mesh_listen_port)
                .unwrap_or(51820),
            interface: flags
                .mesh_interface
                .or(file.mesh_interface)
                .unwrap_or_else(|| "cnvwg0".into()),
            socket: flags
                .mesh_socket
                .or(file.mesh_socket)
                .unwrap_or_else(|| runtime.join("mesh.sock")),
        };
        mesh.validate()?;
        let replication_bind = flags.replication_bind.or(file.replication_bind);
        let renewal = flags
            .node_renew_before_seconds
            .or(file.node_renew_before_seconds)
            .unwrap_or(node_enrolment::RENEW_BEFORE_SECONDS);
        if !(15..=86_400).contains(&renewal) {
            return Err(local("invalid node certificate renewal interval"));
        }
        let member = if node_enrolment::BootstrapReplica::is_first_voter(&state)? {
            None
        } else {
            node_enrolment::MemberState::read(&state)?
        };
        let learner = if let Some(member) = member {
            if ordinary_renewal.enabled() {
                return Err(local("ordinary_renewal_requires_single_voter"));
            }
            if replication_bind.is_none()
                && !node_enrolment::BootstrapReplica::has_provision(&state)?
            {
                let monitor = Monitor::start(&state, &runtime)?;
                return tokio::select! {
                    result = node_enrolment::run_member(member, &state, &runtime, renewal, mesh.member(), Default::default(), signals.wait()) => result,
                    _ = monitor.run_member() => Err(local("local status monitor stopped")),
                };
            }
            Some(member)
        } else {
            None
        };
        if !control {
            return Err(local("a host-only daemon must enrol before starting"));
        }
        let imports = flags
            .registry_imports
            .or(file.registry_imports)
            .map(|path| crate::remote_placement::ImportCatalogue::open(&path, &state))
            .transpose()?;
        let defaults = Limits::default();
        let listen = ListenConfig {
            bind: flags
                .bind
                .or(file.bind)
                .unwrap_or_else(|| ListenConfig::default().bind),
            certificate: flags.tls_cert.or(file.tls_cert),
            private_key: flags.tls_key.or(file.tls_key),
            origin: flags.origin.or(file.origin),
            limits: Limits {
                connections: flags
                    .max_connections
                    .or(file.max_connections)
                    .unwrap_or(defaults.connections),
                watch_streams: flags
                    .max_watch_streams
                    .or(file.max_watch_streams)
                    .unwrap_or(defaults.watch_streams),
                watches_per_principal: flags
                    .max_watches_per_principal
                    .or(file.max_watches_per_principal)
                    .unwrap_or(defaults.watches_per_principal),
                connections_per_prefix: flags
                    .max_connections_per_prefix
                    .or(file.max_connections_per_prefix)
                    .unwrap_or(defaults.connections_per_prefix),
                watch_ping_interval: flags
                    .watch_ping_seconds
                    .or(file.watch_ping_seconds)
                    .map_or(defaults.watch_ping_interval, std::time::Duration::from_secs),
                watch_missed_pongs: flags
                    .watch_missed_pongs
                    .or(file.watch_missed_pongs)
                    .unwrap_or(defaults.watch_missed_pongs),
                ..defaults
            },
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
        let change_signal = listener.as_ref().map(BoundListener::change_signal);
        let enrolment_address = flags.enrolment_bind.or(file.enrolment_bind);
        let enrolment_advertise = flags.enrolment_advertise.or(file.enrolment_advertise);
        if enrolment_address.is_some() && !control {
            return Err(local("the enrolment listener requires the control role"));
        }
        if enrolment_advertise.is_some_and(|address| {
            enrolment_address.is_none() || address.ip().is_unspecified() || address.port() == 0
        }) {
            return Err(local(
                "advertised enrolment requires a listener and a concrete address and port",
            ));
        }
        let certificate_seconds = flags
            .node_certificate_seconds
            .or(file.node_certificate_seconds)
            .unwrap_or(node_enrolment::CERTIFICATE_SECONDS);
        if !(60..=86_400).contains(&certificate_seconds) {
            return Err(local("invalid node certificate lifetime"));
        }
        private_file::private_dir(&runtime)
            .map_err(|_| local("could not create runtime directory"))?;
        let monitor = Monitor::start(&state, &runtime)?;
        let database = local_status::store_path(&state)?;
        let mut replica = if let Some(member) = learner {
            Some(
                node_enrolment::BootstrapReplica::prepare_learner(
                    &state,
                    &database,
                    replication_bind,
                    member,
                )
                .await?,
            )
        } else {
            node_enrolment::BootstrapReplica::prepare(&state, &database, replication_bind)?
        };
        if ordinary_renewal.enabled() && replica.is_none() {
            return Err(local("ordinary_renewal_requires_replicated_store"));
        }
        let enrolment_bind = match &replica {
            Some(replica) => replica.enrolment_bind(enrolment_address, enrolment_advertise)?,
            None => enrolment_address,
        };
        let mut enrolment = node_enrolment::Listener::new(enrolment_bind);
        let acme_wrapping_key_file = flags
            .acme_wrapping_key_file
            .or(file.acme_wrapping_key_file)
            .unwrap_or_else(|| state.join("hostname-wrapping-key"));
        enrolment.set_wrapping_key_file(Some(acme_wrapping_key_file.clone()));
        enrolment.bind().await;
        let local_enrolment_address = enrolment.bound_address().and_then(|bound| {
            enrolment_advertise.or_else(|| (!bound.ip().is_unspecified()).then_some(bound))
        });
        if ordinary_renewal.enabled() && enrolment.bound_address().is_none() {
            return Err(local("ordinary_renewal_requires_enrolment_listener"));
        }
        let (store, replication) = match &mut replica {
            Some(replica) => {
                replica.set_ordinary_renewal(ordinary_renewal);
                let enrolment_endpoints = replica.record_enrolment(
                    &state,
                    enrolment.bound_address(),
                    enrolment_advertise,
                )?;
                let (store, transport) = replica
                    .open(
                        &state,
                        &database,
                        snapshot_limits,
                        certificate_seconds,
                        enrolment_endpoints,
                        api_advertise.or_else(|| {
                            listener
                                .as_ref()
                                .and_then(|listener| listener.local_addr().ok())
                                .filter(|address| !address.ip().is_unspecified())
                        }),
                    )
                    .await?;
                (store, Some(transport))
            }
            None => (open_store(&state, snapshot_limits).await?, None),
        };
        if replication.is_some() {
            enrolment.set_replicated();
        }
        let store = Arc::new(store);
        let result = async {
            let path = state.join("operator-setup.token");
            let reopened = replica.as_ref().and_then(node_enrolment::BootstrapReplica::reopened_identity);
            let bootstrap = if let Some(node) = reopened {
                Bootstrap { node, setup_credential: None }
            } else {
            initialise_durable(
                &store,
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
                |credential| {
                    private_file::write_durable(&path, credential.as_bytes(), true).map_err(|_| {
                        tracing::error!("could not write the operator setup credential file");
                        ErrorCode::Internal
                    })
                },
            )
            .await
            .map_err(Failure::Api)?
            };
            if let Some(replica) = &mut replica {
                replica.publish(&state, &store, change_signal.as_ref()).await?;
            }
            if ordinary_renewal.enabled() {
                enrolment.enable_ordinary_renewal(&store).await?;
            }
            let first_host = replica.as_ref().filter(|replica| {
                replica.is_bootstrap()
                    && host
                    && ordinary_renewal.enabled()
                    && env::var_os("CANAVERAL_HOST_EXECUTOR_QUEUE").is_some()
            });
            let member_mesh = first_host.map(|_| {
                let member_mesh = mesh.clone().member();
                enrolment.set_local_placement_probe(member_mesh.probe.clone());
                member_mesh
            });
            let (stop_enrolment, stop_receiver) = tokio::sync::watch::channel(());
            let output_relay = Arc::clone(&enrolment.output);
            let transport = node_enrolment::listen(enrolment, Arc::clone(&store), &state, control,
                certificate_seconds, change_signal.clone(), stop_receiver);
            if !self.system && bootstrap.setup_credential.is_some() {
                match output {
                    Output::Json => {
                        println!("{}", serde_json::json!({"setupCredentialFile": path}))
                    }
                    Output::Text => println!("Operator setup credential file: {}", path.display()),
                }
            }

            let inventory = async {
                if host && first_host.is_none() {
                    bootstrap.node.report(&*store, &state, change_signal.clone()).await;
                    return Err(local("host role stopped"));
                }
                std::future::pending::<Result<(), Failure>>().await
            };
            let control_plane = async {
                if let Some(listener) = listener {
                    let address = listener
                        .local_addr()
                        .map_err(|_| local("could not read listener address"))?;
                    tracing::info!(%address, "control role listening");
                    let mut diagnostics = Diagnostics::sqlite(&store, host, started, bootstrap.node.actor().incarnation);
                    diagnostics.enrolment_address = local_enrolment_address;
                    diagnostics.output = Some(output_relay);
                    diagnostics.acme_directory = acme_directory;
                    if replication.is_some() {
                        let directory = state.clone();
                        diagnostics = diagnostics.with_replication(Arc::new(move |store, id, request| {
                            let directory = directory.clone();
                            Box::pin(async move {
                                canaverald::control_membership::execute(store, id, request, async |position| {
                                    node_enrolment::BootstrapReplica::collect_checkpoint(store, &directory, position).await
                                }).await
                            })
                        }));
                    }
                    serve_with_diagnostics(
                        listener,
                        Arc::clone(&store),
                        signals.wait(),
                        Some(diagnostics),
                    )
                    .await
                    .map_err(|_| local("control role stopped"))?;
                } else {
                    signals.wait().await;
                }
                Ok(())
            };
            let run = async {
                let mesh_and_host = async {
                    let control_mesh = || node_enrolment::run_local_mesh(
                        &store, &state, &runtime, mesh.clone(), replication.is_some(), change_signal.as_ref(),
                    );
                    if let Some((replica, member_mesh)) = first_host.zip(member_mesh) {
                        let enrolling = enrol_bootstrap_host(async || replica.host_member(&state, &store).await);
                        tokio::pin!(enrolling);
                        let member = tokio::select! {
                            result = &mut enrolling => result,
                            () = control_mesh() => {
                                tracing::error!(condition = "local_mesh_stopped", "local mesh supervision stopped");
                                enrolling.await
                            }
                        };
                        match member {
                            Ok(member) => {
                                let result = node_enrolment::run_member(
                                    member, &state, &runtime, renewal, member_mesh, Default::default(),
                                    std::future::pending(),
                                ).await;
                                tracing::error!(
                                    condition = "bootstrap_host_role_stopped",
                                    error = ?result.err(),
                                    "first voter host role stopped",
                                );
                            }
                            Err(error) => {
                                tracing::error!(
                                    condition = "bootstrap_host_enrolment_stopped", %error,
                                    "first voter host enrolment stopped",
                                );
                                drop(member_mesh);
                            }
                        }
                        if let Err(error) = node_enrolment::mesh::clear_status(&runtime) {
                            tracing::warn!(%error, "could not clear the stopped mesh status");
                        }
                    }
                    control_mesh().await;
                    if first_host.is_none() {
                        return Err(local("local mesh supervision stopped"));
                    }
                    tracing::error!(condition = "local_mesh_stopped", "local mesh supervision stopped");
                    std::future::pending::<Result<(), Failure>>().await
                };
                let replica_transport = async {
                    if let (Some(transport), Some(replica)) = (&replication, &replica) {
                        transport.refresh(&store, replica, change_signal.as_ref()).await;
                    }
                    std::future::pending::<()>().await;
                };
                let result = tokio::select! {
                    _ = monitor.run(&store, Some(path.as_path())) => Err(local("local status monitor stopped")),
                    result = control_plane => result,
                    result = inventory => result,
                    _ = replica_transport => Err(local("replication trust refresh stopped")),
                    _ = crate::remote_placement::run(&store, bootstrap.node.actor(), replication.is_some(), imports, change_signal.as_ref()), if control => Err(local("remote placement controller stopped")),
                    result = mesh_and_host => result,
                    () = canaverald::acme::run_hostname_orders(&store, acme_directory,
                        || private_file::hostname_wrapping_key(&acme_wrapping_key_file)),
                        if control && replication.is_some() && acme_enabled => Err(local("hostname order worker stopped")),
                    () = drive_clock(&store, replication.is_some(), change_signal.as_ref()), if control => Err(local("clock driver stopped")),
                };
                let _ = stop_enrolment.send(());
                result
            };
            let (result, ()) = tokio::join!(run, transport);
            result
        }
        .await;

        let close = Arc::try_unwrap(store)
            .map_err(|_| local("control role still holds the store"))?
            .shutdown()
            .await
            .map_err(|_| local("could not close the durable store"));
        result.and(close)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ClockAuthority {
    Local,
    Replicated(canaveral_store::replication::LeaderCommandAuthority),
}

async fn clock_authority(store: &SqliteStore, replicated: bool) -> Option<ClockAuthority> {
    if replicated {
        let permit = canaverald::control_features::require_ephemeral_clock(store)
            .await
            .ok()?;
        return permit
            .authority(store)
            .await
            .ok()
            .map(ClockAuthority::Replicated);
    }
    matches!(store.ephemeral_clock_available().await, Ok(true)).then_some(ClockAuthority::Local)
}

pub(crate) async fn drive_clock(
    store: &SqliteStore,
    replicated: bool,
    signal: Option<&canaverald::ChangeSignal>,
) {
    let mut authority = clock_authority(store, replicated).await;
    let mut last_ingress_issue = None;
    let mut previous = tokio::time::Instant::now();
    loop {
        tokio::time::sleep_until(previous + std::time::Duration::from_secs(1)).await;
        let observed = clock_authority(store, replicated).await;
        if observed != authority {
            authority = observed;
            previous = tokio::time::Instant::now();
            continue;
        }
        let Some(elapsed_seconds) = clock_step(&mut previous, tokio::time::Instant::now()) else {
            continue;
        };
        let Some(authority) = authority else { continue };
        let query = Query {
            actor: Actor::Internal,
            at: 0,
            kind: QueryKind::Clock,
        };
        let Ok(Ok(reply)) = store.read(query.clone()).await else {
            continue;
        };
        let View::Clock(expected_at) = reply.value else {
            continue;
        };
        let command = Command::V2(CommandV2 {
            actor: Actor::Internal,
            at: 0,
            if_match: None,
            operation: None,
            mutation: Mutation::AdvanceClock {
                expected_at,
                elapsed_seconds,
            },
        });
        match authority {
            ClockAuthority::Local => {
                let _ = store.propose(command).await;
            }
            ClockAuthority::Replicated(authority) => {
                let _ = store.propose_leader_command(authority, command).await;
            }
        }
        if let Ok(Some(position)) = store.ingress_fence_maintenance_issue().await {
            if last_ingress_issue != Some(position) {
                last_ingress_issue = Some(position);
                tracing::warn!(
                    condition = "ingress_fence_release_rejected",
                    position,
                    "committed clock skipped an ingress withdrawal without release proof"
                );
            }
        }
        if let (Some(signal), Ok(Ok(after))) = (signal, store.read(query).await) {
            if after.cursor != reply.cursor {
                signal.notify();
            }
        }
    }
}

fn clock_step(previous: &mut tokio::time::Instant, observed: tokio::time::Instant) -> Option<u8> {
    let elapsed = observed.duration_since(*previous).as_secs();
    if elapsed == 0 {
        return None;
    }
    // Consume this interval even if the caller cannot commit the tick.
    *previous += std::time::Duration::from_secs(elapsed);
    Some(elapsed.min(u64::from(canaveral_domain::CLOCK_TICK_CAP)) as u8)
}

fn read_settings(path: Option<PathBuf>, default: &Path) -> Result<Settings, Failure> {
    let explicit = path.is_some();
    match fs::read(path.as_deref().unwrap_or(default)) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(|_| {
            let removed_dashboard = serde_json::from_slice::<serde_json::Value>(&bytes)
                .is_ok_and(|value| value.get("dashboard").is_some());
            if removed_dashboard {
                Failure::DashboardConfigRemoved
            } else {
                local("invalid daemon configuration")
            }
        }),
        Err(error) if !explicit && error.kind() == std::io::ErrorKind::NotFound => {
            Ok(Settings::default())
        }
        Err(_) => Err(local("could not read daemon configuration")),
    }
}

pub fn inspect_local(
    system: bool,
    config: Option<PathBuf>,
    state: Option<PathBuf>,
    runtime: Option<PathBuf>,
) -> Result<serde_json::Value, Failure> {
    let defaults = paths(system)?;
    let config = config.or_else(|| env::var_os("CANAVERAL_CORE_CONFIG").map(PathBuf::from));
    let settings = read_settings(config, &defaults.config)?;
    let directory = |flags: Option<PathBuf>, variable, file: Option<PathBuf>, fallback| {
        flags
            .or_else(|| env::var_os(variable).map(PathBuf::from))
            .or(file)
            .unwrap_or(fallback)
    };
    let state = directory(
        state,
        "CANAVERAL_CORE_STATE_DIR",
        settings.state_dir,
        defaults.state,
    );
    let runtime = runtime
        .or_else(|| env::var_os("CANAVERAL_CORE_RUNTIME_DIR").map(PathBuf::from))
        .or(settings.runtime_dir)
        .or(defaults.runtime)
        .unwrap_or_else(|| state.join("runtime"));
    local_status::inspect(&state, &runtime)
}

async fn open_store(state: &Path, snapshot_limits: SnapshotLimits) -> Result<SqliteStore, Failure> {
    let store = open_store_with_identity(state).await?;
    store.set_snapshot_limits(snapshot_limits);
    Ok(store)
}

async fn open_store_with_identity(state: &Path) -> Result<SqliteStore, Failure> {
    let path = local_status::store_path(state)?;
    let marker = state.join("identity.json");
    let startup_error = |error: canaveral_store::OpenError| Failure::Startup(error.to_string());
    match private_file::read(&marker) {
        Ok(contents) => {
            let identity: StoreMarker = serde_json::from_str(&contents)
                .map_err(|_| local("invalid store identity marker"))?;
            if identity.epoch != 1 {
                return Err(local(
                    "the daemon cannot recover into a different control epoch",
                ));
            }
            return match SqliteStore::open(&path, identity).await {
                Err(OpenError::BootstrapPending) if identity.epoch == 1 => {
                    SqliteStore::create(
                        &path,
                        OpenOptions {
                            installation_id: Some(identity.installation_id),
                            node_id: Some(identity.node_id),
                        },
                    )
                    .await
                }
                result => result,
            }
            .map_err(startup_error);
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return Err(local("could not read the store identity marker")),
    }

    // Without a marker, an existing database can mean the previous process
    // stopped after create but before publishing its identity.
    let store = match fs::symlink_metadata(&path) {
        Ok(_) => match SqliteStore::open(&path, OpenOptions::default()).await {
            Err(OpenError::BootstrapPending) => {
                SqliteStore::create(&path, OpenOptions::default()).await
            }
            result => result,
        },
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let directory = path.parent().expect("store directory");
            private_file::private_dir(directory)
                .map_err(|_| local("could not create the private store directory"))?;
            SqliteStore::create(&path, OpenOptions::default()).await
        }
        Err(_) => return Err(local("could not inspect the store database path")),
    }
    .map_err(startup_error)?;
    let bytes = serde_json::to_vec(&store.marker()).expect("serializable store identity");
    if private_file::write_durable(&marker, &bytes, false).is_err() {
        let _ = store.shutdown().await;
        return Err(local("could not persist the store identity marker"));
    }
    Ok(store)
}

struct Signals {
    interrupt: tokio::signal::unix::Signal,
    terminate: tokio::signal::unix::Signal,
}

impl Signals {
    fn listen() -> Result<Self, Failure> {
        use tokio::signal::unix::{signal, SignalKind};
        let failure = |_| local("could not register shutdown signal handlers");
        Ok(Self {
            interrupt: signal(SignalKind::interrupt()).map_err(failure)?,
            terminate: signal(SignalKind::terminate()).map_err(failure)?,
        })
    }

    async fn wait(mut self) {
        tokio::select! {
            _ = self.interrupt.recv() => {}
            _ = self.terminate.recv() => {}
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn acme_directory_accepts_staging_and_prioritises_the_flag() {
        use canaverald::acme::Directory;
        let defaults = super::Settings::default();
        let staging = super::Settings {
            acme_directory: Some(Directory::Staging.url().into()),
            ..super::Settings::default()
        };
        let production = super::Settings {
            acme_directory: Some(Directory::Production.url().into()),
            ..super::Settings::default()
        };
        let invalid = super::Settings {
            acme_directory: Some("https://example.com/directory".into()),
            ..super::Settings::default()
        };
        assert_eq!(
            defaults.acme_directory(&defaults).unwrap(),
            Directory::Production
        );
        assert_eq!(
            defaults.acme_directory(&staging).unwrap(),
            Directory::Staging
        );
        assert_eq!(
            production.acme_directory(&staging).unwrap(),
            Directory::Production
        );
        assert!(invalid.acme_directory(&staging).is_err());
    }
    use super::*;

    #[test]
    fn removed_dashboard_configuration_has_a_named_error() {
        let directory = tempfile::tempdir().unwrap();
        let config = directory.path().join("config.json");
        fs::write(&config, br#"{"dashboard":null}"#).unwrap();
        let error = read_settings(Some(config.clone()), &config).err().unwrap();
        assert_eq!(error.exit_code(), 2);
        assert_eq!(error.json()["code"], "dashboard_config_removed");
        assert_eq!(
            error.to_string(),
            "Remove the dashboard key from the daemon configuration file.",
        );

        fs::write(&config, br#"{"unknown":null}"#).unwrap();
        let error = read_settings(Some(config.clone()), &config).err().unwrap();
        assert_eq!(error.to_string(), "invalid daemon configuration");
    }

    #[test]
    fn clock_step_consumes_elapsed_time_even_when_a_tick_fails() {
        use std::time::Duration;
        let start = tokio::time::Instant::now();
        let observed = |ms| start + Duration::from_millis(ms);
        let mut baseline = start;
        assert_eq!(clock_step(&mut baseline, observed(999)), None);
        // The first proposal fails; no later proposal can reuse its second.
        assert_eq!(clock_step(&mut baseline, observed(1_000)), Some(1));
        assert_eq!(clock_step(&mut baseline, observed(1_999)), None);
        // A stall consumes all seven intervening seconds but contributes five.
        assert_eq!(clock_step(&mut baseline, observed(8_125)), Some(5));
        assert_eq!(clock_step(&mut baseline, observed(8_999)), None);
        assert_eq!(clock_step(&mut baseline, observed(9_000)), Some(1));
        assert_eq!(baseline, observed(9_000));
    }

    #[tokio::test]
    async fn daemon_reapplies_snapshot_limits_on_startup() {
        let state = tempfile::tempdir().unwrap();
        let file: Settings =
            serde_json::from_str(r#"{"snapshot_total_bytes":8192,"snapshot_frame_bytes":2048}"#)
                .unwrap();
        let store = open_store(state.path(), Settings::default().snapshot_limits(&file))
            .await
            .unwrap();
        let marker = store.marker();
        assert_eq!(
            store.snapshot_limits(),
            SnapshotLimits {
                total_bytes: 8192,
                frame_bytes: 2048,
            }
        );
        store.shutdown().await.unwrap();

        let overrides = Settings {
            snapshot_total_bytes: Some(4096),
            snapshot_frame_bytes: Some(1024),
            ..Settings::default()
        };
        let store = open_store(state.path(), overrides.snapshot_limits(&file))
            .await
            .unwrap();
        assert_eq!(store.marker(), marker);
        assert_eq!(
            store.snapshot_limits(),
            SnapshotLimits {
                total_bytes: 4096,
                frame_bytes: 1024,
            }
        );
        store.shutdown().await.unwrap();
    }
}
