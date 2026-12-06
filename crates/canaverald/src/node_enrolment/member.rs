use super::*;
use clap::Args;
use rustls::pki_types::ServerName;
use std::{os::unix::fs::MetadataExt, path::PathBuf};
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

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct MemberState {
    installation_id: Uuid,
    node_id: Uuid,
    endpoints: Vec<SocketAddr>,
    authorities: Vec<PublicControlCa>,
    #[serde(default)]
    bundle_revision: u64,
    private_key: String,
    phase: Phase,
}

#[derive(Clone, Serialize, Deserialize)]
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
    private_file::private_state_dir(directory).map_err(|_| {
        local("state directory must be private and use trusted, non-symlink parents")
    })?;
    let lock = private_file::open_private(&directory.join("daemon-state.lock"), true)
        .map_err(|_| local("could not open daemon state lock"))?;
    if lock
        .metadata()
        .map_err(|_| local("could not inspect daemon state lock"))?
        .uid()
        != rustix::process::geteuid().as_raw()
    {
        return Err(local("daemon state lock must belong to this user"));
    }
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
        super::control::replica::BOOTSTRAP_FILE,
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
                bundle_revision: 0,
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
            #[cfg(test)]
            crash_boundary("pending");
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
    let mut request = Request::Enrol {
        installation_id: state.installation_id,
        operation_id: *operation_id,
        previous_incarnation: *previous_incarnation,
        node_id: state.node_id,
        name: name.clone(),
        inventory: inventory.clone(),
        mesh_public_key: mesh_public_key.clone(),
        token: offer.token,
        csr: STANDARD.encode(request),
        proof: String::new(),
    };
    request.sign(&exporter, &key)?;
    let (issued, trust) = exchange(&mut stream, &request).await?;
    let certificate = issued.ok_or_else(crypto_error)?;
    let subject = check_issued(&state, &key, &certificate, None)?.0;
    state.endpoints = offer.endpoints;
    state.authorities = offer.authorities;
    state.update_trust(trust, Some(&certificate))?;
    state.phase = Phase::Active { certificate };
    state.write(&directory, true)?;
    #[cfg(test)]
    crash_boundary("certificate");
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
    {
        return Err(crypto_error());
    }
    Ok((subject, expires))
}

impl MemberState {
    fn update_trust(&mut self, trust: Trust, issued: Option<&Issued>) -> Result<bool, Failure> {
        if trust.revision < self.bundle_revision
            || (trust.revision == self.bundle_revision
                && (trust.authorities != self.authorities
                    || (!trust.endpoints.is_empty() && trust.endpoints != self.endpoints)))
        {
            return Err(local(
                "control node returned a stale or conflicting trust revision",
            ));
        }
        if !self
            .authorities
            .iter()
            .any(|ca| trust.authorities.contains(ca))
        {
            return Err(local(
                "control node returned a trust bundle without a pinned authority",
            ));
        }
        if let Some(issued) = issued {
            let verifier = rustls::server::WebPkiClientVerifier::builder_with_provider(
                Arc::new(roots(&trust.authorities)?),
                provider(),
            )
            .build()
            .map_err(|_| crypto_error())?;
            verifier
                .verify_client_cert(
                    &leaf_der(&issued.certificate)?,
                    &[],
                    rustls::pki_types::UnixTime::now(),
                )
                .map_err(|error| certificate_diagnostic(&error).unwrap_or_else(crypto_error))?;
        }
        let changed = self.bundle_revision != trust.revision
            || (!trust.endpoints.is_empty() && trust.endpoints != self.endpoints);
        self.authorities = trust.authorities;
        self.bundle_revision = trust.revision;
        if !trust.endpoints.is_empty() {
            self.endpoints = trust.endpoints;
        }
        Ok(changed)
    }
}

async fn reanchor(
    state: &MemberState,
    key: &KeyPair,
    subject: SubjectId,
) -> Result<(Option<Issued>, Trust), Failure> {
    let mut stream = connect(&state.endpoints, &state.authorities, None).await?;
    let exporter = stream
        .get_ref()
        .1
        .export_keying_material([0; 32], EXPORTER, None)
        .map_err(|_| crypto_error())?;
    let mut request = Request::Reanchor {
        subject,
        csr: STANDARD.encode(csr(key, subject.node_id)?),
        proof: String::new(),
    };
    request.sign(&exporter, key)?;
    let (certificate, trust) = exchange(&mut stream, &request).await?;
    Ok((Some(certificate.ok_or_else(crypto_error)?), trust))
}

async fn contact(
    state: &mut MemberState,
    directory: &Path,
    key: &KeyPair,
    renew_before: u64,
) -> Result<(), Failure> {
    let Phase::Active { certificate } = &state.phase else {
        return Err(crypto_error());
    };
    let (subject, expiry) = check_issued(state, key, certificate, None)?;
    let now = now();
    let result = if expiry <= now {
        reanchor(state, key, subject).await
    } else {
        let inventory = canaverald::inventory(directory, true)
            .await
            .map_err(Failure::Api)?;
        let report = async {
            let mut stream = connect(
                &state.endpoints,
                &state.authorities,
                Some((key, certificate)),
            )
            .await?;
            exchange(
                &mut stream,
                &Request::Report {
                    inventory,
                    renew: expiry.saturating_sub(now) <= renew_before,
                },
            )
            .await
        };
        match report.await {
            Err(Failure::Api(code)) if code != ErrorCode::InvalidCredentials => {
                Err(Failure::Api(code))
            }
            Err(_) => reanchor(state, key, subject).await,
            ok => ok,
        }
    };
    let (renewed, trust) = result?;
    if let Some(certificate) = &renewed {
        check_issued(state, key, certificate, Some(subject.incarnation))?;
    }
    let mut updated = state.clone();
    let changed = updated.update_trust(trust, renewed.as_ref())?;
    let rotated = renewed.is_some();
    if let Some(certificate) = renewed {
        updated.phase = Phase::Active { certificate };
    }
    if changed || rotated {
        updated.write(directory, true)?;
        *state = updated;
    }
    Ok(())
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
    let mut interval = tokio::time::interval(REPORT_INTERVAL);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    tokio::pin!(shutdown);
    let mut failed = false;
    let mut connected = false;
    loop {
        tokio::select! {
            _ = &mut shutdown => return Ok(()),
            _ = interval.tick() => {}
        }
        let result = tokio::select! {
            _ = &mut shutdown => return Ok(()),
            result = contact(&mut state, directory, &key, renew_before) => result
        };
        let success = result.is_ok();
        if let Err(error) = result {
            if !failed {
                tracing::warn!(%error, "node inventory contact failed");
            }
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

pub(super) fn certificate_diagnostic(error: &rustls::Error) -> Option<Failure> {
    use rustls::CertificateError::*;
    match error {
        rustls::Error::InvalidCertificate(
            NotValidYet | NotValidYetContext { .. } | Expired | ExpiredContext { .. },
        ) => Some(local(
            "node TLS certificate is outside its validity interval; check clock synchronisation",
        )),
        _ => None,
    }
}

fn handshake_error(error: &std::io::Error) -> Option<Failure> {
    error
        .get_ref()?
        .downcast_ref::<rustls::Error>()
        .and_then(certificate_diagnostic)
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
        let mut diagnostic = None;
        for endpoint in endpoints {
            let result = tokio::time::timeout(Duration::from_secs(4), async {
                let stream = TcpStream::connect(endpoint)
                    .await
                    .map_err(|_| Failure::Network)?;
                connector
                    .connect(
                        ServerName::try_from(SERVER_NAME).map_err(|_| crypto_error())?,
                        stream,
                    )
                    .await
                    .map_err(|error| handshake_error(&error).unwrap_or(Failure::Network))
            })
            .await;
            match result {
                Ok(Ok(stream)) => return Ok(stream),
                Ok(Err(Failure::Local(message))) => diagnostic = Some(Failure::Local(message)),
                _ => {}
            }
        }
        Err(diagnostic.unwrap_or_else(|| {
            local("could not authenticate a control node with the configured trust bundle")
        }))
    })
    .await
    .map_err(|_| Failure::Network)?
}

pub(super) async fn exchange(
    stream: &mut Connection,
    request: &Request,
) -> Result<(Option<Issued>, Trust), Failure> {
    tokio::time::timeout(DEADLINE, async {
        write_frame(stream, request, REQUEST_LIMIT).await?;
        match read_frame(stream, REPLY_LIMIT).await? {
            Reply::Rejected { code } => Err(Failure::Api(code)),
            Reply::Accepted { certificate, trust } => {
                roots(&trust.authorities)?;
                if trust.endpoints.len() > 16
                    || trust
                        .endpoints
                        .iter()
                        .any(|address| address.port() == 0 || address.ip().is_unspecified())
                {
                    return Err(local("invalid committed enrolment endpoints"));
                }
                Ok((certificate, trust))
            }
        }
    })
    .await
    .map_err(|_| Failure::Network)?
}

#[cfg(test)]
pub(super) async fn recover_fixture(
    directory: &Path,
    endpoint: SocketAddr,
    authorities: Vec<PublicControlCa>,
    key: &KeyPair,
    certificate: Issued,
) -> Vec<PublicControlCa> {
    let subject = certificate.subject;
    let mut state = MemberState {
        installation_id: subject.installation_id,
        node_id: subject.node_id,
        endpoints: vec![endpoint],
        authorities,
        bundle_revision: 0,
        private_key: STANDARD.encode(key.serialize_der()),
        phase: Phase::Active { certificate },
    };
    state.write(directory, false).unwrap();
    contact(&mut state, directory, key, RENEW_BEFORE_SECONDS)
        .await
        .unwrap();
    let Phase::Active { certificate } = &MemberState::read(directory).unwrap().unwrap().phase
    else {
        panic!("member lost its active identity");
    };
    assert!(
        check_issued(&state, key, certificate, Some(subject.incarnation))
            .unwrap()
            .1
            > now()
    );
    state.authorities
}

#[cfg(test)]
mod tests {
    use super::*;

    fn authority() -> PublicControlCa {
        let key = key().unwrap();
        let mut params = CertificateParams::default();
        params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Constrained(0));
        let certificate = params.self_signed(&key).unwrap();
        PublicControlCa::from_base64(&STANDARD.encode(certificate.der())).unwrap()
    }

    #[tokio::test]
    async fn member_accepts_only_monotonic_overlapping_trust_and_updates_endpoints() {
        let first = authority();
        let survivor = authority();
        let old_endpoint = "127.0.0.1:10100".parse().unwrap();
        let new_endpoint = "127.0.0.1:10200".parse().unwrap();
        let mut state = MemberState {
            installation_id: Uuid::nil(),
            node_id: Uuid::nil(),
            endpoints: vec![old_endpoint],
            authorities: vec![first.clone()],
            bundle_revision: 10,
            private_key: String::new(),
            phase: Phase::Pending {
                operation_id: Uuid::nil(),
                previous_incarnation: None,
                name: String::new(),
                inventory: canaverald::inventory(Path::new("."), false).await.unwrap(),
                mesh_public_key: String::new(),
            },
        };
        let update = |revision, authorities| Trust {
            revision,
            authorities,
            endpoints: vec![new_endpoint],
        };
        assert!(state
            .update_trust(update(9, vec![first.clone()]), None)
            .is_err());
        assert!(state
            .update_trust(update(10, vec![first.clone()]), None)
            .is_err());
        assert!(state
            .update_trust(update(10, vec![first.clone(), survivor.clone()]), None)
            .is_err());
        assert!(state
            .update_trust(update(11, vec![survivor.clone()]), None)
            .is_err());
        assert_eq!(state.endpoints, vec![old_endpoint]);
        assert_eq!(state.bundle_revision, 10);
        assert!(state
            .update_trust(update(11, vec![first.clone(), survivor.clone()]), None)
            .unwrap());
        assert!(state
            .update_trust(update(12, vec![survivor.clone()]), None)
            .unwrap());
        assert!(state
            .update_trust(update(11, vec![first, survivor.clone()]), None)
            .is_err());
        assert_eq!(state.endpoints, vec![new_endpoint]);
        assert_eq!(state.authorities, vec![survivor]);
        assert_eq!(state.bundle_revision, 12);
    }

    #[tokio::test]
    async fn former_control_can_forge_a_higher_revision_until_quorum_proofs_exist() {
        let former = authority();
        let survivor = authority();
        let legitimate_endpoint = "127.0.0.1:10100".parse().unwrap();
        let fork_endpoint = "127.0.0.1:10200".parse().unwrap();
        let mut state = MemberState {
            installation_id: Uuid::nil(),
            node_id: Uuid::nil(),
            endpoints: vec![legitimate_endpoint],
            authorities: vec![former.clone(), survivor],
            bundle_revision: 10,
            private_key: String::new(),
            phase: Phase::Pending {
                operation_id: Uuid::nil(),
                previous_incarnation: None,
                name: String::new(),
                inventory: canaverald::inventory(Path::new("."), false).await.unwrap(),
                mesh_public_key: String::new(),
            },
        };
        // The member has not seen the removal, so a response from the former
        // control still arrives over a channel authenticated by its old pin.
        // Replication must reverse this expectation, retain the previous
        // trust view, and fence the peer when the purported update forks.
        let forged = Trust {
            revision: 50,
            authorities: vec![former.clone()],
            endpoints: vec![fork_endpoint],
        };
        assert!(state.update_trust(forged, None).unwrap());
        assert_eq!(state.bundle_revision, 50);
        assert_eq!(state.authorities, vec![former]);
        assert_eq!(state.endpoints, vec![fork_endpoint]);
    }
}
