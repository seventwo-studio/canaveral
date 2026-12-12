use super::*;
use canaveral_supervisor::{
    renewal::{Heartbeat, Message, VerifiedEnvelope, HEARTBEAT_INTERVAL},
    BootClock, Outcome as SupervisorOutcome,
};
use canaverald::control_renewal::{roster_from_verified_checkpoint, HostHeartbeats};
use clap::Args;
use rustls::pki_types::ServerName;
use std::{collections::BTreeMap, os::unix::fs::MetadataExt, path::PathBuf};
use tokio::net::TcpStream;

const CONTROL_ENDPOINT_UNREACHABLE: &str =
    "control_endpoint_unreachable: no control endpoint reachable";
const CONTROL_TLS_INCOMPLETE: &str =
    "control_tls_incomplete: could not complete TLS with a control endpoint";
const CONTROL_AUTHENTICATION_FAILED: &str =
    "control_authentication_failed: could not authenticate a control node with the configured trust bundle";
const CONTROL_CERTIFICATE_TIME: &str =
    "control_authentication_failed: node TLS certificate is outside its validity interval; check clock synchronisation";

pub(super) fn control_contact_condition(error: &Failure) -> Option<&'static str> {
    match error {
        Failure::Local(CONTROL_ENDPOINT_UNREACHABLE) => Some("control_endpoint_unreachable"),
        Failure::Local(CONTROL_TLS_INCOMPLETE) => Some("control_tls_incomplete"),
        Failure::Local(CONTROL_AUTHENTICATION_FAILED | CONTROL_CERTIFICATE_TIME) => {
            Some("control_authentication_failed")
        }
        _ => None,
    }
}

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
    #[serde(default, rename = "bundle_revision", skip_serializing)]
    _bundle_revision: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    checkpoint: Option<Checkpoint>,
    private_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pending_mesh_key: Option<mesh::LocalKey>,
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
    #[cfg(test)]
    pub(super) fn placement_fixture(
        endpoint: SocketAddr,
        ca: PublicControlCa,
        certificate: Issued,
    ) -> Self {
        Self {
            installation_id: certificate.subject.installation_id,
            node_id: certificate.subject.node_id,
            endpoints: vec![endpoint],
            authorities: vec![ca],
            _bundle_revision: 0,
            checkpoint: None,
            private_key: String::new(),
            pending_mesh_key: None,
            phase: Phase::Active { certificate },
        }
    }

    pub fn read(directory: &Path) -> Result<Option<Self>, Failure> {
        load(&directory.join(FILE))
    }

    fn write(&self, directory: &Path, replace: bool) -> Result<(), Failure> {
        save(&directory.join(FILE), self, replace)
    }

    fn finish_enrolment(
        &mut self,
        directory: &Path,
        subject: SubjectId,
        certificate: Issued,
        trust: Trust,
        replace: bool,
    ) -> Result<(), Failure> {
        self.update_trust(trust, Some(&certificate))?;
        mesh::IdentityFile::open_or_create(directory, subject, self.pending_mesh_key.take())?;
        self.phase = Phase::Active { certificate };
        self.write(directory, replace)
    }

    pub(super) async fn bootstrap(
        directory: &Path,
        subject: SubjectId,
        private_key: &str,
        checkpoint: Checkpoint,
    ) -> Result<Self, HostEnrolmentFailure> {
        let key = key_from_base64(private_key)?;
        if let Some(state) = Self::read(directory)? {
            let (enrolled, saved_key) = state.local_identity()?;
            if enrolled != subject || public_key(&saved_key) != public_key(&key) {
                return Err(local("member enrolment does not match the first voter").into());
            }
            return Ok(state);
        }

        let (endpoints, authorities) = checkpoint.enrolment_material();
        if endpoints.is_empty() {
            return Err(local("first voter has no committed enrolment endpoint").into());
        }
        let (certificate, trust) = reanchor(&endpoints, &authorities, &key, subject)
            .await
            .map_err(|error| match error {
                Failure::Network
                | Failure::Local(CONTROL_ENDPOINT_UNREACHABLE | CONTROL_TLS_INCOMPLETE)
                | Failure::Api(
                    ErrorCode::RateLimited
                    | ErrorCode::Unavailable
                    | ErrorCode::EnrolmentUnavailable,
                ) => HostEnrolmentFailure::Retry(error),
                _ => HostEnrolmentFailure::Stop(error),
            })?;
        let certificate = certificate.ok_or_else(crypto_error)?;
        if trust.checkpoint.as_ref() != Some(&checkpoint) {
            return Err(HostEnrolmentFailure::Retry(local(
                "first voter enrolment checkpoint changed",
            )));
        }
        let mut state = Self {
            installation_id: subject.installation_id,
            node_id: subject.node_id,
            endpoints,
            authorities,
            _bundle_revision: 0,
            checkpoint: None,
            private_key: private_key.to_owned(),
            pending_mesh_key: None,
            phase: Phase::Active {
                certificate: certificate.clone(),
            },
        };
        check_issued(&state, &key, &certificate, Some(subject.incarnation))?;
        state.finish_enrolment(directory, subject, certificate, trust, false)?;
        Ok(state)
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

    #[cfg(target_os = "linux")]
    pub(super) fn verified_checkpoint(&self) -> Result<&Checkpoint, Failure> {
        self.checkpoint.as_ref().ok_or_else(crypto_error)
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
            let mesh = mesh::LocalKey::generate()?;
            let mesh_public_key = mesh.public_string();
            let state = MemberState {
                installation_id: offer.installation_id,
                node_id: args.node_id.unwrap_or_else(Uuid::new_v4),
                endpoints: offer.endpoints.clone(),
                authorities: offer.authorities.clone(),
                _bundle_revision: 0,
                checkpoint: None,
                private_key: STANDARD.encode(key()?.serialize_der()),
                pending_mesh_key: Some(mesh),
                phase: Phase::Pending {
                    operation_id: Uuid::new_v4(),
                    previous_incarnation: args.previous_incarnation,
                    name: args.name.unwrap_or_else(|| "Joined node".into()),
                    inventory: canaverald::inventory(&directory, true)
                        .await
                        .map_err(Failure::Api)?,
                    mesh_public_key,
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
    state.finish_enrolment(&directory, subject, certificate, trust, true)?;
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

const REFUSED_TRUST: &str = "control node offered a trust bundle or endpoints that differ from \
     this node's pins; keeping the pinned trust until the update carries verifiable commit proof";

/// How a member treats the trust view a control node returns.
#[derive(Debug, PartialEq, Eq)]
enum TrustView {
    /// The view matches the pinned authorities and endpoints.
    Pinned,
    /// The view differs, and the member kept its pins and endpoints.
    Refused,
}

fn same_members<T: PartialEq>(left: &[T], right: &[T]) -> bool {
    left.iter().all(|item| right.contains(item)) && right.iter().all(|item| left.contains(item))
}

impl MemberState {
    fn check_trust(&self, trust: &Trust, issued: Option<&Issued>) -> Result<TrustView, Failure> {
        if let Some(issued) = issued {
            let verifier = rustls::server::WebPkiClientVerifier::builder_with_provider(
                Arc::new(roots(&self.authorities)?),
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
        Ok(
            if same_members(&trust.authorities, &self.authorities)
                && (trust.endpoints.is_empty() || same_members(&trust.endpoints, &self.endpoints))
                && trust.checkpoint.as_ref().is_none_or(|checkpoint| {
                    // The initial anchor has no signed predecessor. It may only
                    // describe the existing stable voter pins and addresses.
                    checkpoint.voter_sets.len() == 1
                        && checkpoint.validates_pins(self.installation_id, &self.authorities)
                        && same_members(&checkpoint.enrolment_material().0, &self.endpoints)
                        && checkpoint
                            .voter_endpoints()
                            .iter()
                            .flatten()
                            .all(|address| self.endpoints.contains(address))
                })
            {
                TrustView::Pinned
            } else {
                TrustView::Refused
            },
        )
    }

    fn update_trust(&mut self, trust: Trust, issued: Option<&Issued>) -> Result<bool, Failure> {
        if self.checkpoint.is_some() {
            return Err(local(
                "control trust update requires a verified checkpoint chain",
            ));
        }
        if self.check_trust(&trust, issued)? == TrustView::Refused {
            return Ok(false);
        }
        if let Some(checkpoint) = trust.checkpoint {
            return self.adopt_checkpoint(checkpoint, issued);
        }
        Ok(false)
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
    anchor.validate().map_err(|_| fork())?;
    latest.validate().map_err(|_| fork())?;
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
        // Only a verified step can supply new addresses for the next request.
        let mut endpoints = verified.voter_endpoints();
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
    endpoints: &[SocketAddr],
    authorities: &[PublicControlCa],
    key: &KeyPair,
    subject: SubjectId,
) -> Result<(Option<Issued>, Trust), Failure> {
    let mut stream = connect(endpoints, authorities, None).await?;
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
) -> Result<TrustView, Failure> {
    let Phase::Active { certificate } = &state.phase else {
        return Err(crypto_error());
    };
    let (subject, expiry) = check_issued(state, key, certificate, None)?;
    let now = now();
    let result = if expiry <= now {
        reanchor(&state.endpoints, &state.authorities, key, subject).await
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
            Err(_) => reanchor(&state.endpoints, &state.authorities, key, subject).await,
            ok => ok,
        }
    };
    let (renewed, trust) = result?;
    if let Some(certificate) = &renewed {
        check_issued(state, key, certificate, Some(subject.incarnation))?;
    }
    let mut updated = state.clone();
    let legacy_view = if state.checkpoint.is_none() {
        state.check_trust(&trust, renewed.as_ref())?
    } else {
        TrustView::Pinned
    };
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
    Ok(legacy_view)
}

#[derive(Default)]
pub(crate) struct MemberServices {
    pub protected_execution: Option<HostHeartbeats>,
    pub ingress: Option<Arc<dyn canaverald::ingress::Platform>>,
}

pub(crate) async fn run_member(
    mut state: MemberState,
    directory: &Path,
    runtime: &Path,
    renew_before: u64,
    mesh: mesh::MemberMesh,
    services: MemberServices,
    shutdown: impl std::future::Future<Output = ()>,
) -> Result<(), Failure> {
    if matches!(state.phase, Phase::Pending { .. }) {
        return Err(local(
            "node enrolment is pending; repeat join with the original join string",
        ));
    }
    let key = key_from_base64(&state.private_key)?;
    let subject = state.local_identity()?.0;
    let (observed, latest) = tokio::sync::watch::channel(state.clone());
    let mesh_latest = latest.clone();
    let placement_latest = latest.clone();
    let ingress_probe = mesh.probe.clone();
    let ingress_latest = latest.clone();
    #[cfg(target_os = "linux")]
    let executor = std::env::var_os("CANAVERAL_HOST_EXECUTOR_QUEUE").and_then(|path| {
        match super::executor::Queue::open(path.into(), subject) {
            Ok(queue) => Some(queue),
            Err(error) => {
                tracing::error!(%error, "host executor queue unavailable");
                None
            }
        }
    });
    #[cfg(target_os = "linux")]
    let executor = executor
        .as_ref()
        .map(|queue| queue as &dyn placement::Executor);
    #[cfg(not(target_os = "linux"))]
    let executor = None;
    let key = &key;
    tokio::select! {
        _ = shutdown => Ok(()),
        _ = report_inventory(&mut state, directory, key, renew_before, observed) => Ok(()),
        _ = mesh::drive(mesh.config, directory, runtime, subject, Some(mesh.requests), |request| {
            let state = mesh_latest.borrow().clone();
            async move { contact_mesh(&state, key, request).await }
        }) => Ok(()),
        _ = super::placement::run_member(directory, subject, mesh.probe, executor, |request, probe| {
            let state = placement_latest.borrow().clone();
            async move { contact_placement(&state, key, request, probe).await }
        }) => Ok(()),
        _ = super::ingress::drive(
            directory, subject, services.ingress,
            |controller| mesh::probe_grant(&ingress_probe, controller),
            |request| {
                let state = ingress_latest.borrow().clone();
                async move { contact_ingress(&state, key, request).await }
            },
        ) => Ok(()),
        _ = async {
            if let Some(execution) = services.protected_execution {
                drive_heartbeats(execution, latest, key).await;
            } else {
                std::future::pending::<()>().await;
            }
        } => Ok(()),
    }
}

pub(super) async fn contact_mesh(
    state: &MemberState,
    key: &KeyPair,
    request: mesh::Request,
) -> Result<mesh::Plan, Failure> {
    let Phase::Active { certificate } = &state.phase else {
        return Err(crypto_error());
    };
    let mut stream = connect(
        &state.endpoints,
        &state.authorities,
        Some((key, certificate)),
    )
    .await?;
    write_frame(&mut stream, &Request::MeshV1 { request }, REQUEST_LIMIT).await?;
    match read_frame(&mut stream, mesh::REPLY_BYTES).await? {
        Reply::MeshV1 { plan } => Ok(plan),
        Reply::Rejected { code } => Err(Failure::Api(code)),
        _ => Err(crypto_error()),
    }
}

async fn report_inventory(
    state: &mut MemberState,
    directory: &Path,
    key: &KeyPair,
    renew_before: u64,
    observed: tokio::sync::watch::Sender<MemberState>,
) {
    let mut interval = tokio::time::interval(REPORT_INTERVAL);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut failed = false;
    let mut connected = false;
    let mut refused = false;
    loop {
        interval.tick().await;
        let result = contact(state, directory, key, renew_before).await;
        let success = result.is_ok();
        match result {
            Err(error) if !failed => {
                let condition =
                    control_contact_condition(&error).unwrap_or("node_inventory_contact_failed");
                tracing::warn!(condition, %error, "node inventory contact failed");
            }
            Ok(TrustView::Refused) if !refused => {
                tracing::warn!("{REFUSED_TRUST}");
                refused = true;
            }
            Ok(TrustView::Pinned) => refused = false,
            _ => {}
        }
        if success && !connected {
            tracing::info!("node inventory contact established");
            connected = true;
        } else if success && failed {
            tracing::info!("node inventory contact restored");
        }
        if success {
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
    let mut worker = HeartbeatWorker::default();
    let clock = BootClock::open();
    loop {
        heartbeat.tick().await;
        let state = latest.borrow().clone();
        if tokio::time::timeout(
            HEARTBEAT_INTERVAL,
            renewal_tick(&execution, &state, key, clock.as_ref(), &mut worker),
        )
        .await
        .is_err()
        {
            worker.condition(ContactFailure::Timeout);
        }
    }
}

#[derive(Default)]
struct PendingHeartbeat {
    challenge: Option<u64>,
    submitted_term: Option<u64>,
}

#[derive(Default)]
pub(super) struct HeartbeatWorker {
    pending: PendingHeartbeat,
    next_endpoint: usize,
    preferred: Option<SocketAddr>,
    failures: BTreeMap<ContactFailure, u64>,
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
enum ContactFailure {
    NoVerifiedControl,
    SupervisorUnavailable,
    ClockUnavailable,
    Timeout,
    Tls,
    Transport,
    Malformed,
    RejectedHint,
    StaleTerm,
    Refused(renewal::Refused),
    SignedRefusal,
    RateLimited,
    Rejected,
}

impl HeartbeatWorker {
    fn condition(&mut self, condition: ContactFailure) {
        let count = self.failures.entry(condition).or_default();
        *count = count.saturating_add(1);
        if count.is_power_of_two() {
            tracing::warn!(?condition, count = *count, "lease renewal contact failed");
        }
    }
}

async fn renewal_tick(
    execution: &HostHeartbeats,
    state: &MemberState,
    key: &KeyPair,
    clock: Option<&BootClock>,
    worker: &mut HeartbeatWorker,
) {
    let request = match execution.record_request(worker.pending.challenge).await {
        Some(Ok(request)) => request,
        Some(Err(SupervisorOutcome::NoOutstandingRequest))
            if worker.pending.challenge.is_some() =>
        {
            worker.pending = PendingHeartbeat::default();
            let Some(Ok(request)) = execution.record_request(None).await else {
                worker.condition(ContactFailure::SupervisorUnavailable);
                return;
            };
            request
        }
        _ => {
            worker.condition(ContactFailure::SupervisorUnavailable);
            return;
        }
    };
    worker.pending.challenge = Some(request.request.challenge);
    if let Some(reply) = submit_heartbeat(state, key, request, clock, worker).await {
        execution.deliver(reply).await;
        worker.pending = PendingHeartbeat::default();
    }
}

struct HeartbeatContact<'a> {
    identity: (&'a KeyPair, &'a Issued),
    checkpoint: &'a Checkpoint,
    roster: canaveral_supervisor::renewal::Roster,
    roots: Vec<PublicControlCa>,
    heartbeat: Heartbeat,
    envelope: String,
}

pub(super) async fn submit_heartbeat(
    state: &MemberState,
    key: &KeyPair,
    heartbeat: Heartbeat,
    clock: Option<&BootClock>,
    worker: &mut HeartbeatWorker,
) -> Option<VerifiedEnvelope> {
    let setup = || {
        let Phase::Active { certificate } = &state.phase else {
            return None;
        };
        let checkpoint = state.checkpoint.as_ref()?;
        let roster = roster_from_verified_checkpoint(checkpoint)?;
        let roots = roster
            .keys
            .keys()
            .map(|id| checkpoint.authorities.get(id).cloned())
            .collect::<Option<Vec<_>>>()?;
        Some(HeartbeatContact {
            identity: (key, certificate),
            checkpoint,
            roster,
            roots,
            heartbeat,
            envelope: STANDARD.encode(Message::Request(heartbeat).encode().ok()?),
        })
    };
    let Some(contact) = setup() else {
        worker.condition(ContactFailure::NoVerifiedControl);
        return None;
    };
    let mut endpoints = state.endpoints.clone();
    if endpoints.is_empty() {
        worker.condition(ContactFailure::NoVerifiedControl);
        return None;
    }
    let count = endpoints.len();
    endpoints.rotate_left(worker.next_endpoint % count);
    worker.next_endpoint = (worker.next_endpoint + 1) % count;
    if let Some(index) = endpoints
        .iter()
        .position(|address| Some(*address) == worker.preferred)
    {
        endpoints[..=index].rotate_right(1);
    }
    let budget = renewal::contact_budget() / count as u32;
    for endpoint in endpoints {
        let Some((origin, now)) = clock.and_then(BootClock::sample_non_decreasing) else {
            worker.condition(ContactFailure::ClockUnavailable);
            return None;
        };
        let remaining = now
            .0
            .checked_sub(heartbeat.request.sent.0)
            .filter(|_| origin == heartbeat.request.origin.boot)
            .and_then(|age| heartbeat.policy.duration.0.checked_sub(age));
        let Some(remaining) = remaining else {
            worker.condition(ContactFailure::ClockUnavailable);
            return None;
        };
        let deadline = tokio::time::Instant::now() + budget.min(Duration::from_nanos(remaining));
        let result = tokio::time::timeout_at(
            deadline,
            contact.attempt(
                endpoint,
                deadline,
                &mut worker.pending,
                &mut worker.preferred,
            ),
        )
        .await;
        match result {
            Ok(Ok(reply)) => {
                if matches!(reply.message(), Message::Refusal(_)) {
                    worker.condition(ContactFailure::SignedRefusal);
                }
                return Some(reply);
            }
            Ok(Err(failure)) => {
                worker.condition(failure);
                if matches!(
                    failure,
                    ContactFailure::Refused(
                        renewal::Refused::RequestExpired
                            | renewal::Refused::AlreadyRecorded
                            | renewal::Refused::RequestConflict
                    )
                ) {
                    worker.pending = PendingHeartbeat::default();
                    break;
                }
            }
            Err(_) => worker.condition(ContactFailure::Timeout),
        }
    }
    None
}

impl HeartbeatContact<'_> {
    async fn attempt(
        &self,
        mut endpoint: SocketAddr,
        deadline: tokio::time::Instant,
        pending: &mut PendingHeartbeat,
        preferred: &mut Option<SocketAddr>,
    ) -> Result<VerifiedEnvelope, ContactFailure> {
        let probe = Request::Heartbeat {
            envelope: self.envelope.clone(),
            attempt: None,
        };
        let mut roots = self.roots.as_slice();
        let mut reply = self.exchange(endpoint, roots, &probe).await?;
        *preferred = Some(endpoint);
        if let Reply::RenewalRefused {
            reason: renewal::Refused::NotLeader,
            leader: Some(leader),
            ..
        } = reply
        {
            let authority = self.hint(&leader)?;
            roots = std::slice::from_ref(authority);
            endpoint = leader.address;
            reply = self.exchange(endpoint, roots, &probe).await?;
            *preferred = Some(endpoint);
        }
        let Reply::RenewalReady { term } = reply else {
            return Err(reply_failure(reply));
        };
        if term < self.heartbeat.term_floor
            || pending
                .submitted_term
                .is_some_and(|previous| term < previous)
        {
            return Err(ContactFailure::StaleTerm);
        }
        let mut stream = connect(&[endpoint], roots, Some(self.identity))
            .await
            .map_err(|_| ContactFailure::Tls)?;
        let previous = pending.submitted_term;
        // Reserve time for the response and carry only a relative work budget.
        // The sender's boot clock is not comparable across nodes.
        let budget = deadline
            .saturating_duration_since(tokio::time::Instant::now())
            .saturating_sub(Duration::from_millis(50));
        if budget.as_millis() == 0 {
            return Err(ContactFailure::Timeout);
        }
        let attempt = renewal::Attempt::with_budget(term, previous == Some(term), budget);
        // A cancelled or failed write can still reach the leader.
        pending.submitted_term = Some(term);
        let reply = exchange_heartbeat(
            &mut stream,
            &Request::Heartbeat {
                envelope: self.envelope.clone(),
                attempt: Some(attempt),
            },
        )
        .await
        .map_err(exchange_failure)?;
        if matches!(
            reply,
            Reply::RenewalRefused {
                reason: renewal::Refused::Busy,
                ..
            } | Reply::RenewalRefused {
                reason: renewal::Refused::Unavailable,
                not_submitted: true,
                ..
            }
        ) {
            // This reply proves the attempt never entered the store's queue.
            pending.submitted_term = previous;
        }
        self.verify(reply, term)
    }

    fn hint(&self, leader: &renewal::LeaderContact) -> Result<&PublicControlCa, ContactFailure> {
        if !self.roster.keys.contains_key(&leader.id)
            || !self
                .checkpoint
                .endpoints
                .get(&leader.id)
                .is_some_and(|addresses| addresses.contains(&leader.address))
        {
            return Err(ContactFailure::RejectedHint);
        }
        self.checkpoint
            .authorities
            .get(&leader.id)
            .ok_or(ContactFailure::RejectedHint)
    }

    async fn exchange(
        &self,
        endpoint: SocketAddr,
        roots: &[PublicControlCa],
        request: &Request,
    ) -> Result<Reply, ContactFailure> {
        let mut stream = connect(&[endpoint], roots, Some(self.identity))
            .await
            .map_err(|_| ContactFailure::Tls)?;
        exchange_heartbeat(&mut stream, request)
            .await
            .map_err(exchange_failure)
    }

    fn verify(&self, reply: Reply, term: u64) -> Result<VerifiedEnvelope, ContactFailure> {
        let Reply::Renewal {
            envelope,
            signature,
        } = reply
        else {
            return Err(reply_failure(reply));
        };
        let decode = |bytes| {
            STANDARD
                .decode(bytes)
                .map_err(|_| ContactFailure::Malformed)
        };
        let verified =
            VerifiedEnvelope::verify(&decode(envelope)?, &decode(signature)?, &self.roster)
                .map_err(|_| ContactFailure::Malformed)?;
        match verified.message() {
            Message::Grant(grant)
                if grant.heartbeat == self.heartbeat && grant.renewal.term == term =>
            {
                Ok(verified)
            }
            Message::Refusal(refusal) if refusal.heartbeat == self.heartbeat => Ok(verified),
            _ => Err(ContactFailure::Malformed),
        }
    }
}

fn reply_failure(reply: Reply) -> ContactFailure {
    match reply {
        Reply::RenewalRefused { reason, .. } => ContactFailure::Refused(reason),
        Reply::Rejected {
            code: ErrorCode::RateLimited,
        } => ContactFailure::RateLimited,
        Reply::Rejected { .. } => ContactFailure::Rejected,
        _ => ContactFailure::Malformed,
    }
}

fn exchange_failure(failure: Failure) -> ContactFailure {
    match failure {
        Failure::Network => ContactFailure::Transport,
        _ => ContactFailure::Malformed,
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
        ) => Some(local(CONTROL_CERTIFICATE_TIME)),
        _ => None,
    }
}

fn handshake_error(error: &std::io::Error) -> Option<Failure> {
    use rustls::{AlertDescription as Alert, Error};
    let error = error.get_ref()?.downcast_ref::<Error>()?;
    let authentication_failed = match error {
        Error::InvalidCertificate(..) | Error::NoCertificatesPresented => true,
        Error::AlertReceived(alert) => matches!(
            alert,
            Alert::BadCertificate
                | Alert::UnsupportedCertificate
                | Alert::CertificateRevoked
                | Alert::CertificateExpired
                | Alert::CertificateUnknown
                | Alert::UnknownCA
                | Alert::AccessDenied
                | Alert::CertificateRequired
        ),
        _ => false,
    };
    authentication_failed.then(|| {
        certificate_diagnostic(error).unwrap_or_else(|| local(CONTROL_AUTHENTICATION_FAILED))
    })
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
    let server = ServerName::try_from(SERVER_NAME).map_err(|_| crypto_error())?;
    let mut transport = CONTROL_ENDPOINT_UNREACHABLE;
    let mut diagnostic = None;
    let connected = tokio::time::timeout(DEADLINE, async {
        for endpoint in endpoints {
            let result = tokio::time::timeout(Duration::from_secs(4), async {
                let stream = TcpStream::connect(endpoint).await.ok()?;
                transport = CONTROL_TLS_INCOMPLETE;
                match connector.connect(server.clone(), stream).await {
                    Ok(stream) => Some(stream),
                    Err(error) => {
                        if let Some(error) = handshake_error(&error) {
                            diagnostic = Some(error);
                        }
                        None
                    }
                }
            })
            .await;
            if let Ok(Some(stream)) = result {
                return Some(stream);
            }
        }
        None
    })
    .await;
    connected
        .ok()
        .flatten()
        .ok_or_else(|| diagnostic.unwrap_or_else(|| local(transport)))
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
            | Reply::RenewalRefused { .. }
            | Reply::MeshV1 { .. }
            | Reply::IngressV1 { .. }
            | Reply::PlacementV1 { .. }
            | Reply::OutputOfferV1 { .. } => Err(crypto_error()),
        }
    })
    .await
    .map_err(|_| Failure::Network)?
}

pub(super) async fn contact_ingress(
    state: &MemberState,
    key: &KeyPair,
    request: ingress::Request,
) -> Result<ingress::Reply, Failure> {
    let Phase::Active { certificate } = &state.phase else {
        return Err(crypto_error());
    };
    let nonce = request.nonce();
    let snapshot = matches!(request, ingress::Request::Snapshot { .. });
    let certificate_listener = match request {
        ingress::Request::Certificate { listener, .. } => Some(listener),
        _ => None,
    };

    let anchor = state.checkpoint.as_ref().ok_or_else(crypto_error)?;
    tokio::time::timeout(canaverald::ingress::MAX_SNAPSHOT_AGE, async {
        let mut stream = connect(
            &state.endpoints,
            &state.authorities,
            Some((key, certificate)),
        )
        .await?;
        let serving = placement_server(
            &stream,
            state.installation_id,
            &state.authorities,
            Some(anchor),
        )?;
        match ingress::exchange(&mut stream, request).await? {
            Reply::Rejected { code } => Err(Failure::Api(code)),
            Reply::IngressV1 { reply }
                if certificate_listener.map_or_else(
                    || reply.matches(nonce, certificate.subject, serving, snapshot),
                    |listener| {
                        reply.matches_certificate(nonce, certificate.subject, serving, listener)
                    },
                ) =>
            {
                Ok(reply)
            }
            _ => Err(local("unexpected ingress reply or mismatched authority")),
        }
    })
    .await
    .map_err(|_| local("ingress exchange timed out"))?
}

pub(super) fn placement_server(
    stream: &Connection,
    installation: Uuid,
    authorities: &[PublicControlCa],
    checkpoint: Option<&Checkpoint>,
) -> Result<NodeActor, Failure> {
    use rustls::client::{danger::ServerCertVerifier, WebPkiServerVerifier};
    use x509_parser::{extensions::GeneralName, parse_x509_certificate};

    let (leaf, intermediates) = stream
        .get_ref()
        .1
        .peer_certificates()
        .and_then(<[_]>::split_first)
        .ok_or_else(crypto_error)?;
    let (tail, cert) = parse_x509_certificate(leaf.as_ref()).map_err(|_| crypto_error())?;
    let san = cert
        .subject_alternative_name()
        .map_err(|_| crypto_error())?
        .ok_or_else(crypto_error)?;
    let [GeneralName::DNSName(name), GeneralName::URI(uri)] = san.value.general_names.as_slice()
    else {
        return Err(crypto_error());
    };
    let subject = SubjectId::from_uri(uri)?;
    if !tail.is_empty() || *name != SERVER_NAME || subject.installation_id != installation {
        return Err(crypto_error());
    }
    let authority = if let Some(checkpoint) = checkpoint {
        if !matches!(checkpoint.voter_sets.as_slice(), [sole] if sole.len() == 1 && sole.contains(&subject.node_id))
        {
            return Err(Failure::Api(ErrorCode::Unavailable));
        }
        checkpoint
            .authorities
            .get(&subject.node_id)
            .ok_or_else(crypto_error)?
    } else {
        let [authority] = authorities else {
            return Err(crypto_error());
        };
        let der = leaf_der(authority.certificate())?;
        let (_, ca) = parse_x509_certificate(der.as_ref()).map_err(|_| crypto_error())?;
        let expected = format!(
            "Canaveral {installation}/{}/{}",
            subject.node_id, subject.incarnation
        );
        if !ca
            .subject()
            .iter_common_name()
            .any(|name| name.as_str().ok() == Some(expected.as_str()))
        {
            return Err(crypto_error());
        }
        authority
    };
    WebPkiServerVerifier::builder_with_provider(
        Arc::new(roots(std::slice::from_ref(authority))?),
        provider(),
    )
    .build()
    .map_err(|_| crypto_error())?
    .verify_server_cert(
        leaf,
        intermediates,
        &ServerName::try_from(SERVER_NAME).map_err(|_| crypto_error())?,
        &[],
        rustls::pki_types::UnixTime::now(),
    )
    .map_err(|_| crypto_error())?;
    Ok(subject.actor())
}

#[cfg(target_os = "linux")]
pub(super) async fn poll_output(
    state_dir: &Path,
    expected: SubjectId,
    retained: Vec<canaverald::container_output::Slot>,
    read: impl Fn(canaverald::container_output::Read) -> canaverald::container_output::Tail,
    expire: impl Fn(Vec<canaverald::container_output::Slot>),
) -> Result<(), Failure> {
    use canaverald::container_output::{Tail, FRAME_BYTES};
    let state = MemberState::read(state_dir)?.ok_or_else(crypto_error)?;
    let (subject, key) = state.local_identity()?;
    if subject != expected {
        return Err(crypto_error());
    }
    let Phase::Active { certificate } = &state.phase else {
        return Err(crypto_error());
    };
    let mut stream = connect(
        &state.endpoints,
        &state.authorities,
        Some((&key, certificate)),
    )
    .await?;
    placement_server(
        &stream,
        state.installation_id,
        &state.authorities,
        state.checkpoint.as_ref(),
    )?;
    write_frame(
        &mut stream,
        &Request::OutputPollV1 {
            retained: retained.clone(),
        },
        REQUEST_LIMIT,
    )
    .await?;
    let Reply::OutputOfferV1 { reads, expired } =
        read_frame(&mut stream, super::output::OFFER_BYTES).await?
    else {
        return Err(crypto_error());
    };
    if reads.len() > usize::from(MAX_SERVICE_REPLICAS)
        || reads.iter().any(|read| !read.slot.valid())
        || expired.len() > retained.len()
        || expired.iter().any(|slot| !retained.contains(slot))
    {
        return Err(crypto_error());
    }
    expire(expired);
    for request in reads {
        let mut tail = read(request);
        if !tail.valid_host_reply() {
            tail = Tail::TailGone;
        }
        write_frame(
            &mut stream,
            &super::output::Answer {
                slot: request.slot,
                tail,
            },
            FRAME_BYTES,
        )
        .await?;
    }
    Ok(())
}

pub(super) async fn contact_placement(
    state: &MemberState,
    key: &KeyPair,
    request: placement::Request,
    probe: mesh::Probe,
) -> Result<placement::Reply, Failure> {
    let Phase::Active { certificate } = &state.phase else {
        return Err(crypto_error());
    };
    let result = tokio::time::timeout(DEADLINE, async {
        let mut stream = connect(
            &state.endpoints,
            &state.authorities,
            Some((key, certificate)),
        )
        .await
        .map_err(|error| match error {
            // A lost connection provides no new placement evidence. Only a
            // definitive refusal should withdraw a previously accepted view.
            Failure::Local(CONTROL_ENDPOINT_UNREACHABLE | CONTROL_TLS_INCOMPLETE) => {
                Failure::Network
            }
            other => other,
        })?;
        let serving = placement_server(
            &stream,
            state.installation_id,
            &state.authorities,
            state.checkpoint.as_ref(),
        )?;
        let claim = match &request {
            placement::Request::Authorize { claim } => Some(**claim),
            _ => None,
        };
        let floor = match &request {
            placement::Request::FenceFloor { nonce, executions } => {
                Some((*nonce, executions.clone()))
            }
            _ => None,
        };
        let endpoints = match &request {
            placement::Request::ServiceEndpoints { nonce, object, .. } => Some((*nonce, *object)),
            _ => None,
        };
        let project_endpoints = match &request {
            placement::Request::ProjectEndpoints { nonce, consumer } => Some((
                *nonce,
                consumer
                    .object
                    .collection
                    .project()
                    .ok_or_else(crypto_error)?,
            )),
            _ => None,
        };
        let network_sync = match &request {
            placement::Request::NetworkSync { nonce, .. } => Some(*nonce),
            _ => None,
        };
        let poll = match request {
            placement::Request::Poll { nonce, .. } => Some(nonce),
            _ => None,
        };
        write_frame(
            &mut stream,
            &Request::PlacementV1 { request },
            REQUEST_LIMIT,
        )
        .await?;
        let controller = if let Some(nonce) = poll {
            let frame = read_frame(&mut stream, REPLY_LIMIT).await?;
            if let Reply::Rejected { code } = frame {
                return Err(Failure::Api(code));
            }
            let Reply::PlacementV1 {
                reply:
                    placement::Reply::Challenge {
                        nonce: echoed,
                        challenge,
                        controller,
                        recipient,
                    },
            } = frame
            else {
                return Err(crypto_error());
            };
            if nonce != echoed
                || recipient != certificate.subject
                || challenge.is_nil()
                || controller != serving
            {
                return Err(crypto_error());
            }
            let remaining_ms = mesh::probe_grant(&probe, controller.node_id)
                .await
                .filter(|remaining| *remaining >= 10_000)
                .ok_or(Failure::Local(placement::POLL_WITHHELD))?;
            write_frame(
                &mut stream,
                &placement::Proof {
                    challenge,
                    remaining_ms,
                },
                REQUEST_LIMIT,
            )
            .await?;
            Some(controller)
        } else {
            None
        };
        let reply_limit = if project_endpoints.is_some() {
            placement::PROJECT_ENDPOINT_REPLY_BYTES
        } else {
            placement::REPLY_BYTES
        };
        match read_frame(&mut stream, reply_limit).await? {
            Reply::PlacementV1 {
                reply:
                    placement::Reply::Dispatch {
                        controller: member, ..
                    },
            } if controller != Some(member) => Err(crypto_error()),
            Reply::PlacementV1 {
                reply: placement::Reply::Authority { grant },
            } => {
                grant.verify(
                    claim.ok_or_else(crypto_error)?,
                    certificate.subject,
                    serving,
                    state.checkpoint.as_ref().ok_or_else(crypto_error)?,
                )?;
                Ok(placement::Reply::Authority { grant })
            }
            Reply::PlacementV1 {
                reply: placement::Reply::SharedContainerHost { nonce },
            } if claim.is_some_and(|claim| claim.nonce == nonce) => {
                Err(local("host_executor_shared_container_host"))
            }
            Reply::PlacementV1 {
                reply:
                    placement::Reply::FenceFloor {
                        nonce,
                        controller,
                        recipient,
                        fenced,
                    },
            } if floor.as_ref().is_some_and(|(request, executions)| {
                *request == nonce
                    && controller == serving
                    && recipient == certificate.subject
                    && fenced.len() <= executions.len()
                    && fenced.iter().all(|id| executions.contains(id))
            }) =>
            {
                Ok(placement::Reply::FenceFloor {
                    nonce,
                    controller,
                    recipient,
                    fenced,
                })
            }
            Reply::PlacementV1 {
                reply:
                    placement::Reply::Endpoints {
                        nonce,
                        controller,
                        recipient,
                        object,
                        page,
                    },
            } if endpoints == Some((nonce, object))
                && controller == serving
                && recipient == certificate.subject
                && page.items.len() <= usize::from(placement::ENDPOINT_PAGE_SIZE) =>
            {
                Ok(placement::Reply::Endpoints {
                    nonce,
                    controller,
                    recipient,
                    object,
                    page,
                })
            }
            Reply::PlacementV1 {
                reply:
                    placement::Reply::NetworkSync {
                        nonce,
                        controller,
                        recipient,
                        networks,
                        member_address,
                    },
            } if network_sync == Some(nonce)
                && controller == serving
                && recipient == certificate.subject
                && networks.len() <= MAX_HOST_PROJECT_NETWORKS
                && networks.iter().all(|network| {
                    network.retired.len() <= 61 && network.slice.node == certificate.subject.actor()
                }) =>
            {
                Ok(placement::Reply::NetworkSync {
                    nonce,
                    controller,
                    recipient,
                    networks,
                    member_address,
                })
            }
            Reply::PlacementV1 {
                reply:
                    placement::Reply::ProjectEndpoints {
                        nonce,
                        controller,
                        recipient,
                        snapshot,
                    },
            } if project_endpoints == Some((nonce, snapshot.project))
                && controller == serving
                && recipient == certificate.subject
                && snapshot.version == 1
                && snapshot.slices.len() <= 64
                && snapshot.endpoints.len() <= 3_904 =>
            {
                Ok(placement::Reply::ProjectEndpoints {
                    nonce,
                    controller,
                    recipient,
                    snapshot,
                })
            }
            Reply::PlacementV1 { reply }
                if claim.is_none()
                    && floor.is_none()
                    && endpoints.is_none()
                    && project_endpoints.is_none()
                    && network_sync.is_none() =>
            {
                Ok(reply)
            }
            Reply::Rejected { code } => Err(Failure::Api(code)),
            _ => Err(crypto_error()),
        }
    })
    .await;
    result.map_err(|_| Failure::Network)?
}

#[cfg(test)]
pub(super) async fn recover_fixture(
    directory: &Path,
    endpoint: SocketAddr,
    authorities: Vec<PublicControlCa>,
    key: &KeyPair,
    certificate: Issued,
) -> (Vec<PublicControlCa>, bool) {
    let subject = certificate.subject;
    let mut state = MemberState {
        installation_id: subject.installation_id,
        node_id: subject.node_id,
        endpoints: vec![endpoint],
        authorities,
        _bundle_revision: 0,
        checkpoint: None,
        private_key: STANDARD.encode(key.serialize_der()),
        pending_mesh_key: None,
        phase: Phase::Active { certificate },
    };
    state.write(directory, false).unwrap();
    let view = contact(&mut state, directory, key, RENEW_BEFORE_SECONDS)
        .await
        .unwrap();
    let saved = MemberState::read(directory).unwrap().unwrap();
    assert_eq!(saved.endpoints, vec![endpoint]);
    let Phase::Active { certificate } = &saved.phase else {
        panic!("member lost its active identity");
    };
    assert!(
        check_issued(&state, key, certificate, Some(subject.incarnation))
            .unwrap()
            .1
            > now()
    );
    (saved.authorities, view == TrustView::Refused)
}

#[cfg(test)]
mod tests {
    use super::*;
    use canaverald::control_renewal::SupervisorHeartbeat;

    #[tokio::test]
    async fn control_contact_distinguishes_unreachable_transport_and_authentication() {
        let mut params = CertificateParams::default();
        params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        let certificate = params.self_signed(&key().unwrap()).unwrap();
        let root = PublicControlCa::from_base64(&STANDARD.encode(certificate.der())).unwrap();
        let Err(unreachable) = connect(&[], &[root], None).await else {
            panic!("there were no endpoints to connect to");
        };
        assert_eq!(
            control_contact_condition(&unreachable),
            Some("control_endpoint_unreachable")
        );
        let eof = std::io::Error::from(std::io::ErrorKind::UnexpectedEof);
        assert!(handshake_error(&eof).is_none());
        assert_eq!(
            control_contact_condition(&local(CONTROL_TLS_INCOMPLETE)),
            Some("control_tls_incomplete")
        );
        let rejected = std::io::Error::other(rustls::Error::AlertReceived(
            rustls::AlertDescription::UnknownCA,
        ));
        assert_eq!(
            control_contact_condition(&handshake_error(&rejected).unwrap()),
            Some("control_authentication_failed")
        );
    }

    #[tokio::test]
    async fn bootstrap_refuses_a_saved_member_from_a_different_incarnation() {
        let dir = tempfile::tempdir().unwrap();
        let key = key().unwrap();
        let private_key = STANDARD.encode(key.serialize_der());
        let subject = SubjectId {
            installation_id: Uuid::from_u128(1),
            node_id: Uuid::from_u128(2),
            incarnation: 2,
        };
        let old = SubjectId {
            incarnation: 1,
            ..subject
        };
        let mut params = CertificateParams::default();
        params.subject_alt_names = vec![rcgen::SanType::URI(old.uri().try_into().unwrap())];
        let leaf = params.self_signed(&key).unwrap();
        let checkpoint = Checkpoint {
            installation_id: subject.installation_id,
            epoch: EPOCH,
            position: Position {
                term: 1,
                index: 1,
                leader: subject.node_id,
            },
            predecessor: None,
            voter_sets: vec![[subject.node_id].into()],
            authorities: Default::default(),
            api_endpoints: Default::default(),
            endpoints: Default::default(),
            peers: Default::default(),
            leaf_pins: Default::default(),
            final_disposition: None,
            alternate_leaf_pins: Default::default(),
        };
        MemberState {
            installation_id: old.installation_id,
            node_id: old.node_id,
            endpoints: vec![],
            authorities: vec![],
            _bundle_revision: 0,
            checkpoint: Some(checkpoint.clone()),
            private_key: private_key.clone(),
            pending_mesh_key: None,
            phase: Phase::Active {
                certificate: Issued {
                    subject: old,
                    certificate: STANDARD.encode(leaf.der()),
                },
            },
        }
        .write(dir.path(), false)
        .unwrap();
        assert!(
            MemberState::bootstrap(dir.path(), old, &private_key, checkpoint.clone())
                .await
                .is_ok()
        );
        assert!(matches!(
            MemberState::bootstrap(dir.path(), subject, &private_key, checkpoint).await,
            Err(HostEnrolmentFailure::Stop(Failure::Local(
                "member enrolment does not match the first voter"
            )))
        ));
    }

    #[tokio::test]
    async fn heartbeat_worker_retries_at_five_seconds_with_the_original_request() {
        use super::super::control::renewal_tests::{heartbeat_tls, HeartbeatTls};
        use canaveral_supervisor::renewal::{LogId, RenewalGrant};
        let HeartbeatTls {
            listener,
            acceptor,
            checkpoint,
            key,
            issued,
            mut heartbeat,
            signer,
        } = heartbeat_tls().await;
        let (origin, now) = BootClock::open().unwrap().sample().unwrap();
        heartbeat.request.origin.boot = origin;
        heartbeat.request.sent = now;
        let endpoint = listener.local_addr().unwrap();
        let stalled_a = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let stalled_b = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let state = MemberState {
            installation_id: issued.subject.installation_id,
            node_id: issued.subject.node_id,
            endpoints: vec![
                stalled_a.local_addr().unwrap(),
                stalled_b.local_addr().unwrap(),
                endpoint,
            ],
            authorities: checkpoint.authorities.values().cloned().collect(),
            _bundle_revision: 0,
            checkpoint: Some(checkpoint),
            private_key: String::new(),
            pending_mesh_key: None,
            phase: Phase::Active {
                certificate: issued,
            },
        };
        let term = heartbeat.term_floor.max(1) + 1;
        let issuer = state.node_id;
        let (_observed, latest) = tokio::sync::watch::channel(state);
        let (host, mut supervisor) = HostHeartbeats::channel();
        let start = tokio::time::Instant::now();
        let worker = tokio::spawn(async move { drive_heartbeats(host, latest, &key).await });
        let server = async {
            for round in 0..4 {
                for submitted in [false, true] {
                    let (stream, _) = listener.accept().await.unwrap();
                    let mut stream = acceptor.accept(stream).await.unwrap();
                    let Request::Heartbeat { envelope, attempt } =
                        read_frame(&mut stream, REQUEST_LIMIT).await.unwrap()
                    else {
                        panic!("expected heartbeat");
                    };
                    assert_eq!(
                        Message::decode(&STANDARD.decode(envelope).unwrap()).unwrap(),
                        Message::Request(heartbeat)
                    );
                    if !submitted {
                        assert!(attempt.is_none());
                        write_frame(&mut stream, &Reply::RenewalReady { term }, REPLY_LIMIT)
                            .await
                            .unwrap();
                        continue;
                    }
                    let attempt = attempt.unwrap();
                    assert_eq!(attempt.term, term);
                    assert_eq!(attempt.retry, round > 1);
                    assert!(!attempt.budget().is_zero());
                    assert!(attempt.budget() < Duration::from_millis(1584));
                    if round == 0 {
                        write_frame(
                            &mut stream,
                            &Reply::RenewalRefused {
                                reason: renewal::Refused::Unavailable,
                                not_submitted: true,
                                leader: None,
                            },
                            REPLY_LIMIT,
                        )
                        .await
                        .unwrap();
                        continue;
                    }
                    if round == 1 {
                        continue; // Lose the first reply after admission.
                    }
                    let signed_term = if round == 2 { term - 1 } else { term };
                    let grant = Message::Grant(RenewalGrant {
                        heartbeat,
                        issuer,
                        renewal: LogId {
                            term: signed_term,
                            index: heartbeat.policy.roster.index + 1,
                            leader: issuer,
                        },
                        required_revocation: 0,
                    });
                    let bytes = grant.encode().unwrap();
                    let signature = signer.sign(&Message::signing_bytes(&bytes)).unwrap();
                    write_frame(
                        &mut stream,
                        &Reply::Renewal {
                            envelope: STANDARD.encode(bytes),
                            signature: STANDARD.encode(signature),
                        },
                        REPLY_LIMIT,
                    )
                    .await
                    .unwrap();
                }
            }
        };
        let driver = async {
            for round in 0..4 {
                let SupervisorHeartbeat::Record { retry, reply } = supervisor.recv().await.unwrap()
                else {
                    panic!("delivered a stale-term grant");
                };
                assert_eq!(retry, (round > 0).then_some(heartbeat.request.challenge));
                assert!((tokio::time::Instant::now() - start) >= HEARTBEAT_INTERVAL * round);
                reply.send(Ok(heartbeat)).unwrap();
            }
            let SupervisorHeartbeat::Deliver(reply) = supervisor.recv().await.unwrap() else {
                panic!("worker did not deliver the valid grant");
            };
            assert!(matches!(reply.message(), Message::Grant(grant) if grant.renewal.term == term));
        };
        let stalled = async move {
            let _a = stalled_a.accept().await.unwrap();
            let _b = stalled_b.accept().await.unwrap();
            std::future::pending::<()>().await;
        };
        let stalls = tokio::spawn(stalled);
        tokio::time::timeout(HEARTBEAT_INTERVAL * 4, async {
            tokio::join!(server, driver);
        })
        .await
        .unwrap();
        stalls.abort();
        worker.abort();
        assert!(stalls.await.unwrap_err().is_cancelled());
        assert!(worker.await.unwrap_err().is_cancelled());
    }

    #[tokio::test]
    async fn endpoint_reply_for_another_recipient_is_rejected() {
        use super::super::control::renewal_tests::{heartbeat_tls, HeartbeatTls};
        let HeartbeatTls {
            listener,
            acceptor,
            checkpoint,
            key,
            issued,
            ..
        } = heartbeat_tls().await;
        let subject = issued.subject;
        let state = MemberState {
            installation_id: subject.installation_id,
            node_id: subject.node_id,
            endpoints: vec![listener.local_addr().unwrap()],
            authorities: checkpoint.authorities.values().cloned().collect(),
            _bundle_revision: 0,
            checkpoint: Some(checkpoint),
            private_key: String::new(),
            pending_mesh_key: None,
            phase: Phase::Active {
                certificate: issued,
            },
        };
        let work = super::super::executor::tests::fixture().1.work;
        let other = SubjectId {
            incarnation: subject.incarnation + 1,
            ..subject
        };
        for (recipient, accepted) in [(subject, true), (other, false)] {
            let server = async {
                let (stream, _) = listener.accept().await.unwrap();
                let mut stream = acceptor.accept(stream).await.unwrap();
                let Request::PlacementV1 {
                    request: placement::Request::ServiceEndpoints { nonce, object, .. },
                } = read_frame(&mut stream, REQUEST_LIMIT).await.unwrap()
                else {
                    panic!("expected an endpoint read");
                };
                let reply = placement::Reply::Endpoints {
                    nonce,
                    controller: subject.actor(),
                    recipient,
                    object,
                    page: ServiceEndpointPage {
                        revision: Cursor(1),
                        clock: 1,
                        items: Vec::new(),
                        next_after: None,
                    },
                };
                write_frame(
                    &mut stream,
                    &Reply::PlacementV1 { reply },
                    placement::REPLY_BYTES,
                )
                .await
                .unwrap();
            };
            let request = placement::Request::ServiceEndpoints {
                nonce: Uuid::new_v4(),
                consumer: work,
                object: work.object,
                after: None,
            };
            let (probe, _unused) = mesh::probe_channel();
            let ((), reply) = tokio::join!(server, contact_placement(&state, &key, request, probe));
            assert_eq!(reply.is_ok(), accepted, "recipient {recipient:?}");
        }

        let read = || {
            contact_placement(
                &state,
                &key,
                placement::Request::ServiceEndpoints {
                    nonce: Uuid::new_v4(),
                    consumer: work,
                    object: work.object,
                    after: None,
                },
                mesh::probe_channel().0,
            )
        };
        let interrupted = async {
            drop(listener.accept().await.unwrap());
        };
        let ((), reply) = tokio::join!(interrupted, read());
        assert!(matches!(reply, Err(Failure::Network)));
        drop(listener);
        assert!(matches!(read().await, Err(Failure::Network)));
    }

    #[tokio::test]
    async fn heartbeat_rejects_a_valid_signature_from_the_wrong_term() {
        use canaveral_supervisor::renewal::{LogId, RenewalGrant};
        let fixture = super::super::control::renewal_tests::heartbeat_tls().await;
        let roster = roster_from_verified_checkpoint(&fixture.checkpoint).unwrap();
        let heartbeat = fixture.heartbeat;
        let peer = fixture.issued.subject.node_id;
        let sent_term = heartbeat.term_floor.max(1) + 1;
        let contact = HeartbeatContact {
            identity: (&fixture.key, &fixture.issued),
            checkpoint: &fixture.checkpoint,
            roots: vec![],
            heartbeat,
            roster,
            envelope: String::new(),
        };
        for signed_term in [sent_term - 1, sent_term, sent_term + 1] {
            let grant = Message::Grant(RenewalGrant {
                heartbeat,
                issuer: peer,
                renewal: LogId {
                    term: signed_term,
                    index: heartbeat.policy.roster.index + 1,
                    leader: peer,
                },
                required_revocation: 0,
            });
            let bytes = grant.encode().unwrap();
            let signature = fixture
                .signer
                .sign(&Message::signing_bytes(&bytes))
                .unwrap();
            assert!(VerifiedEnvelope::verify(&bytes, &signature, &contact.roster).is_ok());
            let result = contact.verify(
                Reply::Renewal {
                    envelope: STANDARD.encode(bytes),
                    signature: STANDARD.encode(signature),
                },
                sent_term,
            );
            assert_eq!(result.is_ok(), signed_term == sent_term);
        }
    }

    #[tokio::test]
    async fn heartbeat_ignores_hint_for_a_trusted_nonvoter() {
        let fixture = super::super::control::renewal_tests::heartbeat_tls().await;
        let mut checkpoint = fixture.checkpoint;
        let nonvoter = Uuid::from_u128(95);
        let address = fixture.listener.local_addr().unwrap();
        checkpoint.endpoints.insert(nonvoter, vec![address]);
        checkpoint.authorities.insert(nonvoter, authority());
        let roster = roster_from_verified_checkpoint(&checkpoint).unwrap();
        let contact = HeartbeatContact {
            identity: (&fixture.key, &fixture.issued),
            checkpoint: &checkpoint,
            roots: vec![],
            heartbeat: fixture.heartbeat,
            roster,
            envelope: String::new(),
        };
        assert_eq!(
            contact.hint(&renewal::LeaderContact {
                id: nonvoter,
                address
            }),
            Err(ContactFailure::RejectedHint)
        );
    }

    fn authority() -> PublicControlCa {
        let key = key().unwrap();
        let mut params = CertificateParams::default();
        params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Constrained(0));
        let certificate = params.self_signed(&key).unwrap();
        PublicControlCa::from_base64(&STANDARD.encode(certificate.der())).unwrap()
    }

    async fn pinned_member(
        authorities: Vec<PublicControlCa>,
        endpoints: Vec<SocketAddr>,
    ) -> MemberState {
        MemberState {
            installation_id: Uuid::nil(),
            node_id: Uuid::nil(),
            endpoints,
            authorities,
            _bundle_revision: 0,
            checkpoint: None,
            private_key: String::new(),
            pending_mesh_key: None,
            phase: Phase::Pending {
                operation_id: Uuid::nil(),
                previous_incarnation: None,
                name: String::new(),
                inventory: canaverald::inventory(Path::new("."), false).await.unwrap(),
                mesh_public_key: String::new(),
            },
        }
    }

    #[tokio::test]
    async fn member_refuses_a_removed_control_trust_proposal() {
        let former = authority();
        let survivor = authority();
        let legitimate_endpoint = "127.0.0.1:10100".parse().unwrap();
        let fork_endpoint = "127.0.0.1:10200".parse().unwrap();
        let state = pinned_member(
            vec![former.clone(), survivor.clone()],
            vec![legitimate_endpoint],
        )
        .await;
        let before = serde_json::to_value(&state).unwrap();
        // A former control has not lost its key and still matches an old pin.
        // It claims a later revision that drops the survivor, adds a CA the
        // member never pinned, or moves the member to its own endpoint.
        for (authorities, endpoints) in [
            (vec![former.clone()], vec![fork_endpoint]),
            (vec![former.clone()], vec![]),
            (vec![former.clone(), survivor.clone(), authority()], vec![]),
            (vec![former.clone(), survivor.clone()], vec![fork_endpoint]),
            (
                vec![former.clone(), survivor.clone()],
                vec![legitimate_endpoint, fork_endpoint],
            ),
        ] {
            let proposal = Trust {
                revision: u64::MAX,
                authorities,
                endpoints,
                checkpoint: None,
            };
            assert_eq!(
                state.check_trust(&proposal, None).unwrap(),
                TrustView::Refused
            );
        }
        assert_eq!(serde_json::to_value(&state).unwrap(), before);
    }

    #[tokio::test]
    async fn first_checkpoint_preserves_pinned_addresses() {
        let ca = authority();
        let endpoint = "127.0.0.1:10100".parse().unwrap();
        let mut state = pinned_member(vec![ca.clone()], vec![endpoint]).await;
        let voter = Uuid::from_u128(1);
        let mut checkpoint = Checkpoint {
            installation_id: state.installation_id,
            epoch: 1,
            position: canaverald::control_proof::Position {
                index: 1,
                term: 1,
                leader: voter,
            },
            predecessor: None,
            voter_sets: vec![[voter].into()],
            authorities: [(voter, ca.clone())].into(),
            endpoints: [(voter, vec!["127.0.0.1:10200".parse().unwrap()])].into(),
            api_endpoints: Default::default(),
            peers: Default::default(),
            leaf_pins: Default::default(),
            alternate_leaf_pins: Default::default(),
            final_disposition: None,
        };
        let proposal = |checkpoint| Trust {
            revision: 1,
            authorities: vec![ca.clone()],
            endpoints: vec![endpoint],
            checkpoint: Some(checkpoint),
        };
        assert!(!state
            .update_trust(proposal(checkpoint.clone()), None)
            .unwrap());
        assert_eq!(state.endpoints, vec![endpoint]);
        assert!(state.checkpoint.is_none());
        checkpoint.endpoints.insert(voter, vec![endpoint]);
        assert!(state.update_trust(proposal(checkpoint), None).unwrap());
    }

    #[tokio::test]
    async fn member_accepts_the_committed_view_that_matches_its_pins() {
        let first = authority();
        let second = authority();
        let endpoint = "127.0.0.1:10100".parse().unwrap();
        let state = pinned_member(vec![first.clone(), second.clone()], vec![endpoint]).await;
        for (revision, endpoints) in [(0, vec![]), (7, vec![endpoint])] {
            let committed = Trust {
                revision,
                authorities: vec![second.clone(), first.clone()],
                checkpoint: None,
                endpoints,
            };
            assert_eq!(
                state.check_trust(&committed, None).unwrap(),
                TrustView::Pinned
            );
        }
    }
}
