use super::*;
use canaveral_supervisor::{
    renewal::{Heartbeat, Message, VerifiedEnvelope, HEARTBEAT_INTERVAL},
    Outcome as SupervisorOutcome,
};
use canaverald::control_renewal::{HostHeartbeats, HostRenewalTrust};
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    checkpoint: Option<Checkpoint>,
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

    pub(super) fn local_identity(&self) -> Result<(SubjectId, KeyPair), Failure> {
        let Phase::Active { certificate } = &self.phase else {
            return Err(local("node enrolment must finish before control admission"));
        };
        let key = key_from_base64(&self.private_key)?;
        let subject = check_issued(self, &key, certificate, None)?.0;
        Ok((subject, key))
    }

    pub(super) async fn control_admission(
        &mut self,
        directory: &Path,
    ) -> Result<Checkpoint, Failure> {
        let (subject, key) = self.local_identity()?;
        if !self.checkpoint.as_ref().is_some_and(|checkpoint| {
            checkpoint
                .peers
                .get(&subject.node_id)
                .is_some_and(|peer| peer.identity == subject.replication_identity())
        }) {
            contact(self, directory, &key, RENEW_BEFORE_SECONDS).await?;
        }
        self.checkpoint
            .clone()
            .ok_or_else(|| local("no verified control admission"))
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
                checkpoint: None,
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
        if self.checkpoint.is_some() {
            return Err(local(
                "control trust update requires a verified checkpoint chain",
            ));
        }
        if let Some(checkpoint) = trust.checkpoint {
            if !checkpoint.validates_pins(self.installation_id, &self.authorities) {
                return Err(local(
                    "control checkpoint does not match the pinned authorities",
                ));
            }
            return self.adopt_checkpoint(checkpoint, issued);
        }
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
        check_issuer(&trust.authorities, issued)?;
        let changed = self.bundle_revision != trust.revision
            || (!trust.endpoints.is_empty() && trust.endpoints != self.endpoints);
        self.authorities = trust.authorities;
        self.bundle_revision = trust.revision;
        if !trust.endpoints.is_empty() {
            self.endpoints = trust.endpoints;
        }
        Ok(changed)
    }

    fn adopt_checkpoint(
        &mut self,
        checkpoint: Checkpoint,
        issued: Option<&Issued>,
    ) -> Result<bool, Failure> {
        let (endpoints, authorities) = checkpoint.enrolment_material();
        if endpoints.is_empty() {
            return Err(Failure::Api(ErrorCode::EnrolmentUnavailable));
        }
        check_issuer(&authorities, issued)?;
        let changed = self.checkpoint.as_ref() != Some(&checkpoint);
        self.authorities = authorities;
        self.endpoints = endpoints;
        self.checkpoint = Some(checkpoint);
        Ok(changed)
    }
}

fn check_issuer(authorities: &[PublicControlCa], issued: Option<&Issued>) -> Result<(), Failure> {
    if let Some(issued) = issued {
        let verifier = rustls::server::WebPkiClientVerifier::builder_with_provider(
            Arc::new(roots(authorities)?),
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
    Ok(())
}

async fn verify_update(
    anchor: &Checkpoint,
    latest: &Checkpoint,
    key: &KeyPair,
    certificate: &Issued,
) -> Result<Checkpoint, Failure> {
    let fork = || local("conflicting control checkpoint chain");
    let unavailable = || local("control checkpoint quorum evidence is unavailable");
    let mut verified = anchor.clone();
    let key = Arc::new(key.serialize_der());
    let certificate = Arc::new(certificate.clone());
    for _ in 0..=canaverald::control_proof::RETAINED_STEPS {
        if verified == *latest {
            return Ok(verified);
        }
        if verified.position.index >= latest.position.index
            || verified.installation_id != latest.installation_id
            || verified.epoch != latest.epoch
        {
            return Err(fork());
        }
        let (_, authorities) = verified.enrolment_material();
        let mut queries = tokio::task::JoinSet::new();
        let authorities = Arc::new(authorities);
        let mut endpoints = verified.voter_endpoints();
        endpoints.extend(latest.voter_endpoints());
        endpoints.sort_unstable();
        endpoints.dedup();
        for endpoints in endpoints {
            let key = Arc::clone(&key);
            let certificate = Arc::clone(&certificate);
            let authorities = Arc::clone(&authorities);
            let anchor = verified.position;
            queries.spawn(async move {
                let key = KeyPair::try_from(key.as_slice()).map_err(|_| crypto_error())?;
                let mut stream =
                    connect(&endpoints, &authorities, Some((&key, &certificate))).await?;
                write_frame(&mut stream, &Request::Checkpoint { anchor }, REQUEST_LIMIT).await?;
                match read_frame(&mut stream, REPLY_LIMIT).await? {
                    Reply::Checkpoint { proof } => Ok(proof),
                    _ => Err(crypto_error()),
                }
            });
        }
        let mut candidates: Vec<Proof> = Vec::new();
        while let Some(reply) = queries.join_next().await {
            if let Ok(Ok(Some(proof))) = reply {
                if proof.signatures.is_empty()
                    || proof.signatures.len() > 32
                    || !proof
                        .signatures
                        .keys()
                        .all(|id| proof.has_valid_signature(&verified, *id))
                {
                    continue;
                }
                if let Some(candidate) = candidates
                    .iter_mut()
                    .find(|candidate| candidate.checkpoint == proof.checkpoint)
                {
                    for (id, signature) in proof.signatures {
                        candidate.signatures.entry(id).or_insert(signature);
                    }
                } else {
                    candidates.push(proof);
                }
            }
        }
        let mut passed = candidates
            .into_iter()
            .filter(|proof| proof.verify(&verified).is_ok());
        let next = passed.next().ok_or_else(unavailable)?;
        if passed.next().is_some() || next.checkpoint.position.index <= verified.position.index {
            return Err(fork());
        }
        verified = next.checkpoint;
    }
    Err(unavailable())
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
                    confirmed: state.checkpoint.as_ref().map(|anchor| anchor.position),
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
    let changed = if let Some(anchor) = &state.checkpoint {
        let latest = trust
            .checkpoint
            .ok_or_else(|| local("control checkpoint is missing"))?;
        let verified = tokio::time::timeout(
            DEADLINE,
            verify_update(
                anchor,
                &latest,
                key,
                renewed.as_ref().unwrap_or(certificate),
            ),
        )
        .await
        .map_err(|_| Failure::Network)??;
        updated.adopt_checkpoint(verified, renewed.as_ref())?
    } else {
        updated.update_trust(trust, renewed.as_ref())?
    };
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
    protected_execution: Option<HostHeartbeats>,
    shutdown: impl std::future::Future<Output = ()>,
) -> Result<(), Failure> {
    if matches!(state.phase, Phase::Pending { .. }) {
        return Err(local(
            "node enrolment is pending; repeat join with the original join string",
        ));
    }
    let key = key_from_base64(&state.private_key)?;
    let active = protected_execution
        .as_ref()
        .map(|_| tokio::sync::watch::channel(state.clone()));
    let (observed, latest) = active.unzip();
    tokio::select! {
        _ = shutdown => Ok(()),
        _ = report_inventory(&mut state, directory, &key, renew_before, observed) => Ok(()),
        _ = async {
            if let Some((execution, latest)) = protected_execution.zip(latest) {
                drive_heartbeats(execution, latest, &key).await;
            } else {
                std::future::pending::<()>().await;
            }
        } => Ok(()),
    }
}

async fn report_inventory(
    state: &mut MemberState,
    directory: &Path,
    key: &KeyPair,
    renew_before: u64,
    observed: Option<tokio::sync::watch::Sender<MemberState>>,
) {
    let mut interval = tokio::time::interval(REPORT_INTERVAL);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut failed = false;
    let mut connected = false;
    loop {
        interval.tick().await;
        let result = contact(state, directory, key, renew_before).await;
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
        if let Some(observed) = observed.as_ref().filter(|_| success) {
            observed.send_replace(state.clone());
        }
        failed = !success;
    }
}

async fn drive_heartbeats(
    execution: HostHeartbeats,
    latest: tokio::sync::watch::Receiver<MemberState>,
    key: &KeyPair,
) {
    let mut heartbeat = tokio::time::interval(HEARTBEAT_INTERVAL);
    heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut pending = PendingHeartbeat::default();
    loop {
        heartbeat.tick().await;
        let state = latest.borrow().clone();
        let _ = tokio::time::timeout(
            HEARTBEAT_INTERVAL,
            renewal_tick(&execution, &state, key, &mut pending),
        )
        .await;
    }
}

#[derive(Default)]
struct PendingHeartbeat {
    challenge: Option<u64>,
    submitted_term: Option<u64>,
}

async fn renewal_tick(
    execution: &HostHeartbeats,
    state: &MemberState,
    key: &KeyPair,
    pending: &mut PendingHeartbeat,
) {
    let request = match execution.record_request(pending.challenge).await {
        Some(Ok(request)) => request,
        Some(Err(SupervisorOutcome::NoOutstandingRequest)) if pending.challenge.is_some() => {
            *pending = PendingHeartbeat::default();
            let Some(Ok(request)) = execution.record_request(None).await else {
                return;
            };
            request
        }
        _ => return,
    };
    pending.challenge = Some(request.request.challenge);
    if let Some(reply) = submit_heartbeat(state, key, request, pending).await {
        execution.deliver(reply).await;
        *pending = PendingHeartbeat::default();
    }
}

async fn submit_heartbeat(
    state: &MemberState,
    key: &KeyPair,
    heartbeat: Heartbeat,
    pending: &mut PendingHeartbeat,
) -> Option<VerifiedEnvelope> {
    let Phase::Active { certificate } = &state.phase else {
        return None;
    };
    let checkpoint = state.checkpoint.as_ref()?;
    let trust = HostRenewalTrust::from_verified_checkpoint(checkpoint)?;
    let roster = trust.configuration().roster;
    let envelope = STANDARD.encode(Message::Request(heartbeat).encode().ok()?);
    let request = Request::Heartbeat {
        envelope: envelope.clone(),
        attempt: None,
    };
    let roots = roster
        .keys
        .keys()
        .map(|id| checkpoint.authorities.get(id).cloned())
        .collect::<Option<Vec<_>>>()?;
    let mut roots = roots;
    let mut stream = connect(&state.endpoints, &roots, Some((key, certificate)))
        .await
        .ok()?;
    let mut reply = exchange_heartbeat(&mut stream, &request).await.ok()?;
    if let Reply::RenewalRefused {
        reason: renewal::Refused::NotLeader,
        leader: Some(leader),
    } = reply
    {
        if !roster.keys.contains_key(&leader.id)
            || !checkpoint
                .endpoints
                .get(&leader.id)?
                .contains(&leader.address)
        {
            return None;
        }
        let authority = checkpoint.authorities.get(&leader.id)?;
        roots = vec![authority.clone()];
        stream = connect(&[leader.address], &roots, Some((key, certificate)))
            .await
            .ok()?;
        reply = exchange_heartbeat(&mut stream, &request).await.ok()?;
    }
    let Reply::RenewalReady { term } = reply else {
        return None;
    };
    if term < heartbeat.term_floor
        || pending
            .submitted_term
            .is_some_and(|previous| term < previous)
    {
        return None;
    }
    let endpoint = stream.get_ref().0.peer_addr().ok()?;
    drop(stream);
    let mut stream = connect(&[endpoint], &roots, Some((key, certificate)))
        .await
        .ok()?;
    let attempt = renewal::Attempt {
        term,
        retry: pending.submitted_term == Some(term),
    };
    // A cancelled or failed write can still reach the leader.
    pending.submitted_term = Some(term);
    let reply = exchange_heartbeat(
        &mut stream,
        &Request::Heartbeat {
            envelope,
            attempt: Some(attempt),
        },
    )
    .await
    .ok()?;
    if matches!(
        reply,
        Reply::RenewalRefused {
            reason: renewal::Refused::RequestExpired,
            ..
        }
    ) {
        *pending = PendingHeartbeat::default();
        return None;
    }
    let Reply::Renewal {
        envelope,
        signature,
    } = reply
    else {
        return None;
    };
    let reply = VerifiedEnvelope::verify(
        &STANDARD.decode(envelope).ok()?,
        &STANDARD.decode(signature).ok()?,
        roster,
    )
    .ok()?;
    match reply.message() {
        Message::Grant(grant) if grant.heartbeat == heartbeat && grant.renewal.term == term => {
            Some(reply)
        }
        Message::Refusal(refusal) if refusal.heartbeat == heartbeat => Some(reply),
        _ => None,
    }
}

async fn exchange_heartbeat(stream: &mut Connection, request: &Request) -> Result<Reply, Failure> {
    write_frame(stream, request, REQUEST_LIMIT).await?;
    read_frame(stream, 8192).await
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
            Reply::Checkpoint { .. }
            | Reply::Renewal { .. }
            | Reply::RenewalReady { .. }
            | Reply::RenewalRefused { .. } => Err(crypto_error()),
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
        checkpoint: None,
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
    use canaverald::control_renewal::SupervisorHeartbeat;

    #[tokio::test(start_paused = true)]
    async fn heartbeat_worker_retries_at_five_seconds_with_the_original_request() {
        let fixture =
            include_str!("../../../canaveral-supervisor/tests/supervision/goldens/heartbeat.json");
        let Message::Request(heartbeat) = Message::decode(fixture.trim_end().as_bytes()).unwrap()
        else {
            panic!("heartbeat golden is not a request");
        };
        let subject = SubjectId {
            installation_id: heartbeat.execution.target.installation,
            node_id: heartbeat.execution.target.host,
            incarnation: heartbeat.execution.placement.incarnation,
        };
        let state = MemberState {
            installation_id: subject.installation_id,
            node_id: subject.node_id,
            endpoints: vec![],
            authorities: vec![],
            bundle_revision: 0,
            checkpoint: None,
            private_key: String::new(),
            phase: Phase::Active {
                certificate: Issued {
                    subject,
                    certificate: String::new(),
                },
            },
        };
        let (_observed, latest) = tokio::sync::watch::channel(state);
        let (host, mut supervisor) = HostHeartbeats::channel();
        let start = tokio::time::Instant::now();
        let worker = tokio::spawn(async move {
            let key = key().unwrap();
            drive_heartbeats(host, latest, &key).await;
        });
        for (elapsed, challenge) in [(0, None), (5, Some(heartbeat.request.challenge))] {
            let SupervisorHeartbeat::Record { retry, reply } = supervisor.recv().await.unwrap()
            else {
                panic!("worker tried to deliver an unverified envelope");
            };
            assert_eq!(
                tokio::time::Instant::now() - start,
                Duration::from_secs(elapsed)
            );
            assert_eq!(retry, challenge);
            reply.send(Ok(heartbeat)).unwrap();
        }
        let SupervisorHeartbeat::Record { retry, reply } = supervisor.recv().await.unwrap() else {
            panic!("worker did not retry the outstanding heartbeat");
        };
        assert_eq!(retry, Some(heartbeat.request.challenge));
        reply
            .send(Err(SupervisorOutcome::NoOutstandingRequest))
            .unwrap();
        let SupervisorHeartbeat::Record { retry, .. } = supervisor.recv().await.unwrap() else {
            panic!("worker did not request a fresh heartbeat");
        };
        assert_eq!(retry, None);
        worker.abort();
        assert!(worker.await.unwrap_err().is_cancelled());
    }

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
            checkpoint: None,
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
            checkpoint: None,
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
    async fn managed_member_does_not_replace_pins_from_a_former_control() {
        let former = authority();
        let survivor = authority();
        let former_id = Uuid::from_u128(10);
        let survivor_id = Uuid::from_u128(11);
        let legitimate_endpoint = "127.0.0.1:10100".parse().unwrap();
        let fork_endpoint = "127.0.0.1:10200".parse().unwrap();
        let checkpoint = Checkpoint {
            installation_id: Uuid::nil(),
            epoch: 1,
            position: Position {
                term: 1,
                index: 10,
                leader: former_id,
            },
            predecessor: None,
            voter_sets: vec![[former_id, survivor_id].into_iter().collect()],
            authorities: [(former_id, former.clone()), (survivor_id, survivor.clone())]
                .into_iter()
                .collect(),
            endpoints: [(former_id, vec![legitimate_endpoint])]
                .into_iter()
                .collect(),
            peers: Default::default(),
            leaf_pins: Default::default(),
            final_disposition: None,
            alternate_leaf_pins: Default::default(),
        };
        let mut state = MemberState {
            installation_id: Uuid::nil(),
            node_id: Uuid::nil(),
            endpoints: vec![legitimate_endpoint],
            authorities: vec![former.clone(), survivor.clone()],
            bundle_revision: 10,
            checkpoint: Some(checkpoint.clone()),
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
        // TLS proves the caller still has a pinned CA key. It does not show
        // that the peer represents the current quorum.
        let forged = Trust {
            revision: 50,
            authorities: vec![former.clone()],
            endpoints: vec![fork_endpoint],
            checkpoint: None,
        };
        assert!(state.update_trust(forged, None).is_err());
        assert_eq!(state.checkpoint, Some(checkpoint));
        assert_eq!(state.authorities, vec![former, survivor]);
        assert_eq!(state.endpoints, vec![legitimate_endpoint]);
    }
}
