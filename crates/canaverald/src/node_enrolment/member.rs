use super::*;
use clap::Args;
use rustls::pki_types::ServerName;
use std::path::PathBuf;
use tokio::net::TcpStream;

#[derive(Args)]
pub(crate) struct Join {
    #[arg(
        long,
        help = "Read the join string from a private file; otherwise read standard input"
    )]
    offer_file: Option<PathBuf>,
    #[arg(long, env = "CANAVERAL_CORE_STATE_DIR")]
    state_dir: Option<PathBuf>,
    #[arg(long)]
    system: bool,
    #[arg(long)]
    name: Option<String>,
    #[arg(long, help = "Re-enrol a previously removed node ID")]
    node_id: Option<Uuid>,
    #[arg(long, requires = "node_id")]
    previous_incarnation: Option<u64>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct MemberState {
    installation_id: Uuid,
    node_id: Uuid,
    endpoints: Vec<SocketAddr>,
    authorities: Vec<PublicControlCa>,
    private_key: String,
    phase: Phase,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
enum Phase {
    Pending {
        operation_id: Uuid,
        previous_incarnation: Option<u64>,
        name: String,
        inventory: NodeInventory,
        mesh_public_key: String,
    },
    Active {
        certificate: Issued,
    },
}

impl MemberState {
    pub fn read(directory: &Path) -> Result<Option<Self>, Failure> {
        load(&directory.join(FILE))
    }

    fn write(&self, directory: &Path, replace: bool) -> Result<(), Failure> {
        save(&directory.join(FILE), self, replace)
    }
}

pub(crate) fn lock_state(directory: &Path) -> Result<std::fs::File, Failure> {
    private_file::private_dir(directory).map_err(|_| local("could not create state directory"))?;
    let lock = private_file::open_private(&directory.join("daemon-state.lock"), true)
        .map_err(|_| local("could not open daemon state lock"))?;
    lock.try_lock()
        .map_err(|_| local("the daemon state directory is already in use"))?;
    Ok(lock)
}

pub(crate) async fn join(args: Join) -> Result<serde_json::Value, Failure> {
    let source: Box<dyn Read> = match args.offer_file {
        Some(file) => Box::new(
            private_file::open_private(&file, false)
                .map_err(|_| local("could not open private join string file"))?,
        ),
        None => Box::new(std::io::stdin()),
    };
    let mut text = String::new();
    source
        .take((REPLY_LIMIT * 2 + 1) as u64)
        .read_to_string(&mut text)
        .map_err(|_| local("could not read join string"))?;
    let offer = Offer::decode(&text)?;
    let directory = crate::config::state_path(args.system, args.state_dir)?;
    let _lock = lock_state(&directory)?;
    for reserved in [
        "identity.json",
        "operator-setup.token",
        "control-ca.json",
        "store",
        "state.sqlite3",
    ] {
        match directory.join(reserved).symlink_metadata() {
            Ok(_) => return Err(local("state directory already belongs to an installation")),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return Err(local("could not inspect daemon state directory")),
        }
    }

    let mut state = match MemberState::read(&directory)? {
        Some(state) => {
            if state.installation_id != offer.installation_id
                || args.node_id.is_some_and(|node_id| state.node_id != node_id)
                || matches!(state.phase, Phase::Active { .. })
            {
                return Err(local("state directory already belongs to an installation"));
            }
            state
        }
        None => {
            let random = ring::rand::SystemRandom::new();
            // The mesh package will rotate this provisional public key when
            // it configures the actual mesh. This package never joins WireGuard.
            let mesh =
                ring::agreement::EphemeralPrivateKey::generate(&ring::agreement::X25519, &random)
                    .and_then(|key| key.compute_public_key())
                    .map_err(|_| crypto_error())?;
            let state = MemberState {
                installation_id: offer.installation_id,
                node_id: args.node_id.unwrap_or_else(Uuid::new_v4),
                endpoints: offer.endpoints.clone(),
                authorities: offer.authorities.clone(),
                private_key: STANDARD.encode(key()?.serialize_der()),
                phase: Phase::Pending {
                    operation_id: Uuid::new_v4(),
                    previous_incarnation: args.previous_incarnation,
                    name: args.name.unwrap_or_else(|| "Joined node".into()),
                    inventory: canaverald::inventory(&directory, true)
                        .await
                        .map_err(Failure::Api)?,
                    mesh_public_key: STANDARD.encode(mesh),
                },
            };
            state.write(&directory, false)?;
            state
        }
    };
    let Phase::Pending {
        operation_id,
        previous_incarnation,
        name,
        inventory,
        mesh_public_key,
    } = &state.phase
    else {
        return Err(local("state directory already belongs to an installation"));
    };
    let key = key_from_base64(&state.private_key)?;
    let request = csr(&key, state.node_id)?;
    let mut stream = connect(&offer.endpoints, &offer.authorities, None).await?;
    let exporter = stream
        .get_ref()
        .1
        .export_keying_material([0; 32], EXPORTER, None)
        .map_err(|_| crypto_error())?;
    let proof = key
        .sign(&proof_input(&exporter, &request))
        .map_err(|_| crypto_error())?;
    let (issued, bundle) = exchange(
        &mut stream,
        &Request::Enrol {
            installation_id: state.installation_id,
            node_id: state.node_id,
            operation_id: *operation_id,
            previous_incarnation: *previous_incarnation,
            name: name.clone(),
            inventory: inventory.clone(),
            mesh_public_key: mesh_public_key.clone(),
            token: offer.token,
            csr: STANDARD.encode(request),
            proof: STANDARD.encode(proof),
        },
    )
    .await?;
    let certificate = issued.ok_or_else(crypto_error)?;
    let subject = check_issued(&state, &key, &certificate, None)?.0;
    state.endpoints = offer.endpoints;
    state.authorities = bundle;
    state.phase = Phase::Active { certificate };
    state.write(&directory, true)?;
    Ok(
        serde_json::json!({"installationId": subject.installation_id, "nodeId": subject.node_id, "incarnation": subject.incarnation}),
    )
}

fn check_issued(
    state: &MemberState,
    key: &KeyPair,
    certificate: &Issued,
    previous_incarnation: Option<u64>,
) -> Result<(SubjectId, u64), Failure> {
    let (subject, enrolled, expires) = decode_claim(&leaf_der(&certificate.certificate)?)?;
    if subject.installation_id != state.installation_id
        || subject.node_id != state.node_id
        || certificate.subject.uri() != subject.uri()
        || enrolled != public_key(key)
        || previous_incarnation.is_some_and(|prior| subject.incarnation != prior)
        || expires <= now()
    {
        return Err(crypto_error());
    }
    Ok((subject, expires))
}

pub(crate) async fn run_member(
    mut state: MemberState,
    directory: &Path,
    renew_before: u64,
    shutdown: impl std::future::Future<Output = ()>,
) -> Result<(), Failure> {
    if matches!(state.phase, Phase::Pending { .. }) {
        return Err(local(
            "node enrolment is pending; repeat join with the original join string",
        ));
    }
    let key = key_from_base64(&state.private_key)?;
    let mut interval = tokio::time::interval(Duration::from_secs(15));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    tokio::pin!(shutdown);
    let mut failed = false;
    let mut connected = false;
    loop {
        tokio::select! {
            _ = &mut shutdown => return Ok(()),
            _ = interval.tick() => {}
        }
        let task = async {
            let Phase::Active { certificate } = &state.phase else {
                return Err(crypto_error());
            };
            let (subject, expiry) = check_issued(&state, &key, certificate, None)?;
            let inventory = canaverald::inventory(directory, true)
                .await
                .map_err(Failure::Api)?;
            let mut stream = connect(
                &state.endpoints,
                &state.authorities,
                Some((&key, certificate)),
            )
            .await?;
            let (renewed, authorities) = exchange(
                &mut stream,
                &Request::Report {
                    inventory,
                    renew: expiry.saturating_sub(now()) <= renew_before,
                },
            )
            .await?;
            let rotated = renewed.is_some();
            if let Some(certificate) = renewed {
                check_issued(&state, &key, &certificate, Some(subject.incarnation))?;
                state.phase = Phase::Active { certificate };
            }
            if state.authorities != authorities || rotated {
                state.authorities = authorities;
                state.write(directory, true)?;
            }
            Ok::<(), Failure>(())
        };
        let success = tokio::select! {
            _ = &mut shutdown => return Ok(()),
            result = task => result.is_ok()
        };
        if !success && !failed {
            tracing::warn!("node inventory contact failed");
        }
        if success && !connected {
            tracing::info!("node inventory contact established");
            connected = true;
        } else if success && failed {
            tracing::info!("node inventory contact restored");
        }
        failed = !success;
    }
}

type Connection = tokio_rustls::client::TlsStream<TcpStream>;

pub(super) async fn connect(
    endpoints: &[SocketAddr],
    roots_list: &[PublicControlCa],
    identity: Option<(&KeyPair, &Issued)>,
) -> Result<Connection, Failure> {
    let client = rustls::ClientConfig::builder_with_provider(provider())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|_| crypto_error())?
        .with_root_certificates(roots(roots_list)?);
    let mut config = match identity {
        None => client.with_no_client_auth(),
        Some((key, certificate)) => client
            .with_client_auth_cert(vec![leaf_der(&certificate.certificate)?], pkcs8(key))
            .map_err(|_| crypto_error())?,
    };
    config.resumption = rustls::client::Resumption::disabled();
    let connector = tokio_rustls::TlsConnector::from(Arc::new(config));
    tokio::time::timeout(DEADLINE, async {
        for endpoint in endpoints {
            let result = tokio::time::timeout(Duration::from_secs(2), async {
                let stream = TcpStream::connect(endpoint)
                    .await
                    .map_err(|_| Failure::Network)?;
                connector
                    .connect(
                        ServerName::try_from(SERVER_NAME).map_err(|_| crypto_error())?,
                        stream,
                    )
                    .await
                    .map_err(|_| crypto_error())
            })
            .await;
            if let Ok(Ok(stream)) = result {
                return Ok(stream);
            }
        }
        Err(local(
            "could not authenticate a control node with the configured trust bundle",
        ))
    })
    .await
    .map_err(|_| Failure::Network)?
}

pub(super) async fn exchange(
    stream: &mut Connection,
    request: &Request,
) -> Result<(Option<Issued>, Vec<PublicControlCa>), Failure> {
    tokio::time::timeout(DEADLINE, async {
        write_frame(stream, request, REQUEST_LIMIT).await?;
        match read_frame(stream, REPLY_LIMIT).await? {
            Reply::Rejected { code } => Err(Failure::Api(code)),
            Reply::Accepted {
                certificate,
                authorities,
            } => {
                roots(&authorities)?;
                Ok((certificate, authorities))
            }
        }
    })
    .await
    .map_err(|_| Failure::Network)?
}
