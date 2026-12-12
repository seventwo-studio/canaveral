use super::*;
use canaveral_store::{Identity, SqliteStore};
use canaverald::{
    control_features::OrdinaryRenewal,
    control_proof::{self, CheckpointEvidence},
    ChangeSignal,
};
use rcgen::{BasicConstraints, ExtendedKeyUsagePurpose, IsCa, Issuer, KeyUsagePurpose, SanType};
use rustls::{
    client::danger::HandshakeSignatureValid,
    pki_types::UnixTime,
    server::{
        danger::{ClientCertVerified, ClientCertVerifier},
        WebPkiClientVerifier,
    },
    CertificateError, DigitallySignedStruct, DistinguishedName, SignatureScheme,
};
use std::collections::BTreeMap;
use std::path::PathBuf;
use tokio::{
    net::{TcpListener, TcpStream},
    sync::{Mutex, Semaphore},
    task::JoinSet,
    time::Instant,
};

const CA_FILE: &str = "control-ca.json";

mod ingress_control;
#[path = "replica.rs"]
pub(super) mod replica;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Authority {
    node: NodeActor,
    installation: Uuid,
    certificate: PublicControlCa,
    private_key: String,
}

struct Cluster {
    installation_id: Uuid,
    revision: u64,
    epoch: u64,
    mesh_revision: u64,
    nodes: Vec<Node>,
    checkpoint: Option<Checkpoint>,
}

impl Cluster {
    fn authorities(&self) -> Vec<PublicControlCa> {
        if let Some(checkpoint) = &self.checkpoint {
            return checkpoint.enrolment_material().1;
        }
        self.nodes
            .iter()
            .filter_map(|node| {
                (node.cluster.state == NodeState::Active && node.cluster.roles.control)
                    .then(|| node.cluster.control_ca.clone())
                    .flatten()
            })
            .collect()
    }

    fn authenticate(
        &self,
        certificate: &CertificateDer<'_>,
    ) -> Result<(SubjectId, String), Failure> {
        let (subject, key, _) = decode_claim(certificate)?;
        self.check_identity(subject, &key)?;
        Ok((subject, key))
    }

    fn check_identity(&self, subject: SubjectId, key: &str) -> Result<(), Failure> {
        if subject.installation_id != self.installation_id
            || !self.nodes.iter().any(|node| {
                node.id == subject.node_id
                    && node.cluster.state == NodeState::Active
                    && node.cluster.incarnation == subject.incarnation
                    && node.cluster.identity.enrolment_public_key.as_deref() == Some(key)
            })
        {
            return Err(Failure::Api(ErrorCode::InvalidCredentials));
        }
        Ok(())
    }

    fn trust(&self) -> Trust {
        let material = JoinMaterial::from_nodes(self.installation_id, &self.nodes);
        let (endpoints, authorities) = self.checkpoint.as_ref().map_or(
            (material.endpoints, material.authorities),
            Checkpoint::enrolment_material,
        );
        Trust {
            revision: self.revision,
            authorities,
            endpoints,
            checkpoint: self.checkpoint.clone(),
        }
    }

    fn client_verifier(&self) -> Result<Arc<dyn ClientCertVerifier>, Failure> {
        WebPkiClientVerifier::builder_with_provider(
            Arc::new(roots(&self.authorities())?),
            provider(),
        )
        .allow_unauthenticated()
        .build()
        .map_err(|_| crypto_error())
    }
}

async fn cluster(store: &impl Store) -> Result<Cluster, Failure> {
    let reply = store
        .read(Query {
            actor: Actor::Internal,
            at: now(),
            kind: QueryKind::LocalCluster,
        })
        .await
        .map_err(|_| Failure::Api(ErrorCode::Unavailable))?
        .map_err(Failure::Api)?;
    let View::LocalCluster {
        installation_id,
        nodes,
    } = reply.value
    else {
        return Err(crypto_error());
    };
    Ok(Cluster {
        installation_id,
        revision: reply.cursor.0,
        epoch: EPOCH,
        mesh_revision: reply.cursor.0,
        nodes,
        checkpoint: None,
    })
}

async fn cluster_for(store: &SqliteStore, replicated: bool) -> Result<Cluster, Failure> {
    if !replicated {
        return cluster(store).await;
    }
    let unavailable = Failure::Api(ErrorCode::Unavailable);
    let applied = store
        .read_control_snapshot()
        .await
        .map_err(|_| Failure::Api(ErrorCode::Unavailable))?
        .ok_or(unavailable)?;
    cluster_from_applied(store, applied).await
}

async fn cluster_from_applied(
    store: &SqliteStore,
    applied: canaveral_store::replication::ControlSnapshot,
) -> Result<Cluster, Failure> {
    let checkpoint = CheckpointEvidence::committed_trust_evidence(store, applied.membership.into())
        .await
        .map_err(|_| Failure::Api(ErrorCode::Unavailable))?
        .ok_or(Failure::Api(ErrorCode::Unavailable))?;
    Ok(Cluster {
        installation_id: applied.installation_id,
        revision: applied.cursor.0,
        epoch: applied.epoch,
        mesh_revision: applied.applied.index,
        nodes: applied.nodes,
        checkpoint: Some(checkpoint),
    })
}

async fn propose(
    store: &impl Store,
    signal: Option<&ChangeSignal>,
    actor: Actor,
    mutation: Mutation,
    operation: Option<Operation>,
) -> Result<Applied, Failure> {
    let Outcome::V1(outcome) = store
        .propose(Command::V2(CommandV2 {
            actor,
            at: now(),
            operation,
            if_match: None,
            mutation,
        }))
        .await
        .map_err(|_| Failure::Api(ErrorCode::Unavailable))?;
    if let Some(signal) = signal {
        signal.notify();
    }
    match outcome {
        Applied::Rejected(code) => Err(Failure::Api(code)),
        outcome => Ok(outcome),
    }
}

async fn control_identity(
    store: &SqliteStore,
    directory: &Path,
    enabled: bool,
    signal: Option<&ChangeSignal>,
) -> Result<Option<Authority>, Failure> {
    let Identity {
        installation_id,
        node_id,
    } = store.identity();
    let path = directory.join(CA_FILE);
    let cluster = cluster(store).await?;
    let node = cluster.nodes.iter().find(|node| node.id == node_id);
    let node = match node {
        Some(node) if node.cluster.state == NodeState::Active && node.cluster.roles.control => node,
        _ => {
            private_file::remove_durable(&path)
                .map_err(|_| local("could not destroy the local control CA"))?;
            return Ok(None);
        }
    };
    if !enabled {
        return Ok(None);
    }
    let actor = NodeActor {
        node_id,
        incarnation: node.cluster.incarnation,
    };
    let saved = load::<Authority>(&path)?;
    if let Some(published) = &node.cluster.control_ca {
        let local = saved.ok_or_else(|| {
            local("local control CA key is missing for the published certificate")
        })?;
        if local.node != actor || local.installation != installation_id {
            return Err(crypto_error());
        }
        if &local.certificate != published {
            return Err(self::local(
                "local control CA does not match its published certificate",
            ));
        }
        let certificate = leaf_der(local.certificate.certificate())?;
        let (_, parsed) =
            x509_parser::parse_x509_certificate(&certificate).map_err(|_| crypto_error())?;
        if public_key(&key_from_base64(&local.private_key)?)
            != STANDARD.encode(parsed.public_key().raw)
        {
            return Err(crypto_error());
        }
        return Ok(Some(local));
    }

    // A key left on disk may belong to a control role revoked while this daemon
    // was offline. Without a current publication, always start with a fresh CA.
    let authority = Authority::generate(actor, installation_id)?;
    save(&path, &authority, saved.is_some())?;
    propose(
        store,
        signal,
        Actor::Node(actor),
        Mutation::PublishControlCa {
            node: actor,
            ca: authority.certificate.clone(),
            enrolment_public_key: None,
        },
        Some(Operation {
            id: Uuid::new_v4(),
            fingerprint: Fingerprint::of(authority.certificate.fingerprint().as_bytes()),
        }),
    )
    .await?;
    Ok(Some(authority))
}

impl Authority {
    fn generate(actor: NodeActor, installation_id: Uuid) -> Result<Self, Failure> {
        let key = key()?;
        let mut params = CertificateParams::default();
        params.distinguished_name.push(
            DnType::CommonName,
            format!(
                "Canaveral {installation_id}/{}/{}",
                actor.node_id, actor.incarnation
            ),
        );
        params.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
        params.key_usages = vec![
            KeyUsagePurpose::KeyCertSign,
            KeyUsagePurpose::DigitalSignature,
        ];
        let now = now();
        params.not_before = certificate_time(now.saturating_sub(60))?;
        params.not_after = certificate_time(now + 10 * 365 * 86400)?;
        let certificate = params.self_signed(&key).map_err(|_| crypto_error())?;
        Ok(Self {
            node: actor,
            installation: installation_id,
            certificate: PublicControlCa::from_base64(&STANDARD.encode(certificate.der()))
                .map_err(Failure::Api)?,
            private_key: STANDARD.encode(key.serialize_der()),
        })
    }

    fn issuer(&self) -> Result<Issuer<'static, KeyPair>, Failure> {
        Issuer::from_ca_cert_der(
            &leaf_der(self.certificate.certificate())?,
            key_from_base64(&self.private_key)?,
        )
        .map_err(|_| crypto_error())
    }

    fn issue(
        &self,
        subject: SubjectId,
        public_key: &impl PublicKeyData,
        lifetime: u64,
    ) -> Result<Issued, Failure> {
        self.issue_at(subject, public_key, lifetime, now())
    }

    fn issue_at(
        &self,
        subject: SubjectId,
        public_key: &impl PublicKeyData,
        lifetime: u64,
        issued_at: u64,
    ) -> Result<Issued, Failure> {
        let mut params = leaf_params(lifetime, issued_at)?;
        let replication = subject.replication_identity();
        params.subject_alt_names = vec![
            SanType::URI(subject.uri().try_into().map_err(|_| crypto_error())?),
            SanType::URI(
                replication
                    .certificate_uri()
                    .try_into()
                    .map_err(|_| crypto_error())?,
            ),
            SanType::DnsName(
                replication
                    .certificate_dns_name()
                    .try_into()
                    .map_err(|_| crypto_error())?,
            ),
        ];
        params.extended_key_usages = vec![
            ExtendedKeyUsagePurpose::ServerAuth,
            ExtendedKeyUsagePurpose::ClientAuth,
        ];
        let der = params
            .signed_by(public_key, &self.issuer()?)
            .map_err(|_| crypto_error())?;
        Ok(Issued {
            subject,
            certificate: STANDARD.encode(der.der()),
        })
    }

    fn server_key(&self) -> Result<Arc<rustls::sign::CertifiedKey>, Failure> {
        let key = key()?;
        let mut params = leaf_params(3600, now())?;
        let subject = SubjectId {
            installation_id: self.installation,
            node_id: self.node.node_id,
            incarnation: self.node.incarnation,
        };
        params.subject_alt_names = vec![
            SanType::DnsName(SERVER_NAME.try_into().map_err(|_| crypto_error())?),
            SanType::URI(subject.uri().try_into().map_err(|_| crypto_error())?),
        ];
        params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
        let server = params
            .signed_by(&key, &self.issuer()?)
            .map_err(|_| crypto_error())?;
        rustls::sign::CertifiedKey::from_der(vec![server.der().clone()], pkcs8(&key), &provider())
            .map(Arc::new)
            .map_err(|_| crypto_error())
    }

    fn listener(
        cluster: Arc<Cluster>,
        key: Arc<rustls::sign::CertifiedKey>,
    ) -> Result<tokio_rustls::TlsAcceptor, Failure> {
        let webpki = cluster.client_verifier()?;
        let verifier = Arc::new(Verifier { webpki, cluster });
        let mut config = rustls::ServerConfig::builder_with_provider(provider())
            .with_protocol_versions(&[&rustls::version::TLS13])
            .map_err(|_| crypto_error())?
            .with_client_cert_verifier(verifier)
            .with_cert_resolver(Arc::new(rustls::sign::SingleCertAndKey::from(key)));
        // Never allow resumption to bypass a fresh revocation check.
        config.send_tls13_tickets = 0;
        Ok(Arc::new(config).into())
    }
}

fn leaf_params(seconds: u64, now: u64) -> Result<CertificateParams, Failure> {
    use ring::rand::SecureRandom;
    let mut params = CertificateParams::default();
    let mut serial = [0; 20];
    ring::rand::SystemRandom::new()
        .fill(&mut serial)
        .map_err(|_| crypto_error())?;
    serial[0] = (serial[0] & 0x7f) | 1;
    params.serial_number = Some(rcgen::SerialNumber::from_slice(&serial));
    params.not_before = certificate_time(now.saturating_sub(CLOCK_SKEW_SECONDS))?;
    params.not_after = certificate_time(now + seconds)?;
    params.is_ca = IsCa::ExplicitNoCa;
    params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
    Ok(params)
}

struct Verifier {
    webpki: Arc<dyn ClientCertVerifier>,
    cluster: Arc<Cluster>,
}

impl std::fmt::Debug for Verifier {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.write_str("node certificate verifier")
    }
}

impl ClientCertVerifier for Verifier {
    fn client_auth_mandatory(&self) -> bool {
        false
    }

    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        self.webpki.root_hint_subjects()
    }

    fn verify_client_cert(
        &self,
        leaf: &CertificateDer<'_>,
        chain: &[CertificateDer<'_>],
        at: UnixTime,
    ) -> Result<ClientCertVerified, rustls::Error> {
        self.cluster
            .authenticate(leaf)
            .map_err(|_| rustls::Error::InvalidCertificate(CertificateError::Revoked))?;
        self.webpki.verify_client_cert(leaf, chain, at)
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.webpki.verify_tls12_signature(message, cert, signature)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.webpki.verify_tls13_signature(message, cert, signature)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.webpki.supported_verify_schemes()
    }
}

pub(crate) struct Listener {
    address: Option<SocketAddr>,
    socket: Option<TcpListener>,
    wrapping_key_file: Option<PathBuf>,
    retry_at: Instant,
    replicated: bool,
    renewal: OrdinaryRenewal,
    renewal_lane: Option<Arc<renewal::Lane>>,
    local_placement_probe: Option<mesh::Probe>,
    pub(crate) output: Arc<canaverald::container_output::Relay>,
    #[cfg(test)]
    fail_once: bool,
    #[cfg(test)]
    test_peers: TestPeers,
    #[cfg(test)]
    test_handshake_pool: Option<tokio::sync::oneshot::Sender<Arc<Semaphore>>>,
    #[cfg(test)]
    test_renewal_lane: Option<Arc<renewal::Lane>>,
    #[cfg(test)]
    freeze_reanchors: bool,
}

#[cfg(test)]
type TestPeers = Arc<std::sync::Mutex<BTreeMap<SocketAddr, SocketAddr>>>;

impl Listener {
    pub(crate) fn new(address: Option<SocketAddr>) -> Self {
        Self {
            address,
            socket: None,
            wrapping_key_file: None,
            retry_at: Instant::now(),
            replicated: false,
            renewal: OrdinaryRenewal::default(),
            renewal_lane: None,
            local_placement_probe: None,
            output: Arc::default(),
            #[cfg(test)]
            fail_once: false,
            #[cfg(test)]
            test_peers: TestPeers::default(),
            #[cfg(test)]
            test_handshake_pool: None,
            #[cfg(test)]
            test_renewal_lane: None,
            #[cfg(test)]
            freeze_reanchors: false,
        }
    }

    pub(crate) fn set_wrapping_key_file(&mut self, file: Option<PathBuf>) {
        self.wrapping_key_file = file;
    }

    pub(crate) async fn bind(&mut self) {
        if let (None, Some(address)) = (&self.socket, self.address) {
            match TcpListener::bind(address).await {
                Ok(socket) => {
                    if let Ok(address) = socket.local_addr() {
                        tracing::info!(%address, "node enrolment listening");
                    }
                    self.socket = Some(socket);
                }
                Err(error) => tracing::warn!(kind = ?error.kind(), "node enrolment bind failed"),
            }
        }
    }

    pub(crate) fn bound_address(&self) -> Option<SocketAddr> {
        self.socket.as_ref()?.local_addr().ok()
    }

    pub(crate) async fn enable_ordinary_renewal(
        &mut self,
        store: &SqliteStore,
    ) -> Result<(), Failure> {
        if !self.replicated {
            return Err(local("ordinary_renewal_requires_replicated_store"));
        }
        if self.bound_address().is_none() {
            return Err(local("ordinary_renewal_requires_enrolment_listener"));
        }
        let lane = renewal::Lane::for_single_voter(store)
            .await
            .map_err(|error| local(error.condition()))?;
        self.renewal = OrdinaryRenewal::FixedEpoch;
        self.renewal_lane = Some(Arc::new(lane));
        Ok(())
    }

    pub(crate) fn set_replicated(&mut self) {
        self.replicated = true;
    }

    pub(crate) fn set_local_placement_probe(&mut self, probe: mesh::Probe) {
        self.local_placement_probe = Some(probe);
    }

    async fn accept(&mut self) -> Option<(TcpStream, SocketAddr)> {
        tokio::time::sleep_until(self.retry_at).await;
        let socket = self.socket.as_ref()?;
        #[cfg(test)]
        let result = if std::mem::take(&mut self.fail_once) {
            Err(std::io::ErrorKind::ConnectionAborted.into())
        } else {
            socket.accept().await
        };
        #[cfg(not(test))]
        let result = socket.accept().await;
        match result {
            Ok((stream, peer)) => {
                #[cfg(test)]
                let peer = self
                    .test_peers
                    .lock()
                    .unwrap()
                    .remove(&peer)
                    .unwrap_or(peer);
                Some((stream, peer))
            }
            Err(error) => {
                tracing::warn!(kind = ?error.kind(), "node enrolment accept failed");
                self.retry_at = Instant::now() + Duration::from_millis(100);
                None
            }
        }
    }
}

fn retire_untrusted_authority(store: &SqliteStore, directory: &Path, replicated: bool) {
    let node_id = store.identity().node_id;
    let trusted_locally = replicated && {
        let trust = store.applied_trust();
        let trust = trust.borrow();
        trust.issuers.contains_key(&node_id)
            || trust
                .pending_learner
                .as_ref()
                .is_some_and(|(identity, _)| identity.node_id == node_id)
    };
    let path = directory.join(CA_FILE);
    if !trusted_locally
        && path.symlink_metadata().is_ok()
        && private_file::remove_durable(&path).is_err()
    {
        tracing::error!("could not destroy the local control CA");
    }
}

pub(crate) async fn listen(
    mut listener: Listener,
    store: Arc<SqliteStore>,
    directory: &Path,
    enabled: bool,
    lifetime: u64,
    signal: Option<ChangeSignal>,
    mut stop: tokio::sync::watch::Receiver<()>,
) {
    let wrapping_key_file = Arc::new(
        listener
            .wrapping_key_file
            .take()
            .unwrap_or_else(|| directory.join("hostname-wrapping-key")),
    );
    let mut authority = None::<Arc<Authority>>;
    let mut server_key = None::<(Instant, Arc<rustls::sign::CertifiedKey>)>;
    let mut snapshot = None::<(Arc<Cluster>, tokio_rustls::TlsAcceptor)>;
    let limits = Arc::new(Admission::default());
    #[cfg(test)]
    if listener.freeze_reanchors {
        limits.reanchors.lock().unwrap().freeze();
    }
    let handshakes = Arc::new(Semaphore::new(32));
    #[cfg(test)]
    if let Some(observer) = listener.test_handshake_pool.take() {
        let _ = observer.send(Arc::clone(&handshakes));
    }
    let handshake_prefixes = Arc::new(HandshakePrefixes::default());
    let members = Arc::new(Semaphore::new(512));
    let visitors = Arc::new(Semaphore::new(16));
    let issuance = Arc::new(Mutex::new(()));
    let renewal_lane = listener
        .renewal_lane
        .take()
        .unwrap_or_else(|| Arc::new(renewal::Lane::new(listener.renewal)));
    #[cfg(test)]
    let renewal_lane = listener.test_renewal_lane.take().unwrap_or(renewal_lane);
    let mut connections = JoinSet::new();
    let mut refresh = tokio::time::interval(Duration::from_secs(1));
    let mut changes = signal.as_ref().map(ChangeSignal::subscribe);
    loop {
        tokio::select! {
            biased;
            _ = stop.changed() => {
                connections.shutdown().await;
                renewal_lane.drain().await;
                return;
            }
            _ = async {
                tokio::select! {
                    _ = refresh.tick() => {}
                    _ = async {
                        if let Some(changes) = &mut changes { let _ = changes.changed().await; }
                        else { std::future::pending::<()>().await; }
                    } => {}
                }
            } => {
                if enabled { listener.bind().await; }
                let Ok(mut current) = cluster_for(&store, listener.replicated).await else {
                    snapshot = None;
                    continue;
                };
                let local = current.nodes.iter().find(|node| node.id == store.identity().node_id)
                    .filter(|node| node.cluster.roles.control && node.cluster.state == NodeState::Active);
                let current_ca = local.and_then(|node| node.cluster.control_ca.as_ref());
                if !enabled || authority.as_ref().is_some_and(|ca| current_ca != Some(&ca.certificate)) {
                    connections.shutdown().await;
                    authority = None;
                    server_key = None;
                    snapshot = None;
                }
                if local.is_none() {
                    retire_untrusted_authority(&store, directory, listener.replicated);
                } else if enabled && authority.is_none() {
                    let managed = current.checkpoint.as_ref().and_then(|checkpoint| {
                        let node_id = store.identity().node_id;
                        checkpoint.voter_sets.iter().any(|voters| voters.contains(&node_id))
                            .then(|| checkpoint.authorities.get(&node_id))
                            .flatten()
                    });
                    if listener.replicated && managed.is_none() {
                        continue;
                    }
                    let identity = if let Some(expected) = managed {
                        managed_control_identity(&store, directory, expected, signal.as_ref()).await
                    } else {
                        control_identity(&store, directory, true, signal.as_ref()).await
                    };
                    match identity {
                        Ok(Some(ca)) => {
                            authority = Some(Arc::new(ca));
                            let Ok(updated) = cluster_for(&store, listener.replicated).await else { continue };
                            current = updated;
                        }
                        Ok(None) => {}
                        Err(_) => tracing::error!("could not initialise the local control CA; retrying"),
                    }
                }
                let Some(ca) = &authority else { continue };
                if !current.authorities().contains(&ca.certificate) {
                    snapshot = None;
                    continue;
                }
                if server_key.as_ref().is_none_or(|(issued, _)| issued.elapsed() >= Duration::from_secs(1800)) {
                    match ca.server_key() {
                        Ok(key) => {
                            server_key = Some((Instant::now(), key));
                            snapshot = None;
                        }
                        Err(_) => {
                            tracing::error!("could not issue the enrolment TLS server certificate; retrying");
                            snapshot = None;
                            continue;
                        }
                    }
                }
                if snapshot.as_ref().is_none_or(|(old, _)| old.revision != current.revision
                    || old.installation_id != current.installation_id || old.checkpoint != current.checkpoint)
                {
                    let current = Arc::new(current);
                    let (_, key) = server_key.as_ref().expect("server key cached");
                    snapshot = Authority::listener(Arc::clone(&current), Arc::clone(key))
                        .map(|acceptor| (current, acceptor))
                        .map_err(|_| tracing::error!("could not prepare enrolment TLS trust; retrying")).ok();
                }
            }
            Some(_) = connections.join_next(), if !connections.is_empty() => {}
            incoming = async {
                let slot = Arc::clone(&handshakes).acquire_owned().await.expect("handshake pool open");
                listener.accept().await.map(|connection| (connection, slot))
            }, if snapshot.is_some() && listener.socket.is_some() => {
                let Some(((stream, peer), slot)) = incoming else { continue; };
                let Some(prefix_slot) = handshake_prefixes.try_acquire(Prefix::of(peer.ip())) else { continue; };
                let (captured, acceptor) = snapshot.as_ref().expect("TLS snapshot cached").clone();
                let store = Arc::clone(&store);
                let ca = Arc::clone(authority.as_ref().expect("active control CA"));
                let issuance = Arc::clone(&issuance);
                let signal = signal.clone();
                let limits = Arc::clone(&limits);
                let slots = [Arc::clone(&visitors), Arc::clone(&members)];
                let replicated = listener.replicated;
                let renewal = listener.renewal;
                let renewal_lane = Arc::clone(&renewal_lane);
                let local_placement_probe = listener.local_placement_probe.clone();
                let output = Arc::clone(&listener.output);
                let wrapping_key_file = Arc::clone(&wrapping_key_file);
                connections.spawn(async move {
                    let tls = tokio::time::timeout(HANDSHAKE_TIMEOUT, acceptor.accept(stream)).await;
                    drop((prefix_slot, slot));
                    let Ok(Ok(stream)) = tls else { return; };
                    let authenticated = stream.get_ref().1.peer_certificates().is_some();
                    let Ok(_slot) = Arc::clone(&slots[usize::from(authenticated)]).try_acquire_owned() else { return };
                    let services = Services {
                        store: &store, ca: &ca, issuance: &issuance, lifetime,
                        signal: signal.as_ref(), limits: &limits, replicated, renewal,
                        wrapping_key_file: &wrapping_key_file, output: &output, renewal_lane: &renewal_lane, local_placement_probe: local_placement_probe.as_ref(),
                    };
                    let _ = tokio::time::timeout(DEADLINE - HANDSHAKE_TIMEOUT, connection(stream, peer, &captured, services)).await;
                });
            }
        }
    }
}

async fn managed_control_identity(
    store: &SqliteStore,
    directory: &Path,
    expected: &PublicControlCa,
    signal: Option<&ChangeSignal>,
) -> Result<Option<Authority>, Failure> {
    let local = load::<Authority>(&directory.join(CA_FILE))?.ok_or_else(crypto_error)?;
    let identity = store.identity();
    if local.certificate != *expected
        || local.installation != identity.installation_id
        || local.node.node_id != identity.node_id
    {
        return Err(crypto_error());
    }
    let snapshot = cluster(store).await?;
    let node = snapshot
        .nodes
        .iter()
        .find(|node| {
            node.id == identity.node_id && node.cluster.incarnation == local.node.incarnation
        })
        .ok_or_else(crypto_error)?;
    if let Some(ca) = &node.cluster.control_ca {
        if *ca != local.certificate {
            return Err(crypto_error());
        }
    } else {
        propose(
            store,
            signal,
            Actor::Node(local.node),
            Mutation::PublishControlCa {
                node: local.node,
                ca: local.certificate.clone(),
                enrolment_public_key: None,
            },
            Some(Operation {
                id: Uuid::new_v4(),
                fingerprint: Fingerprint::of(local.certificate.fingerprint().as_bytes()),
            }),
        )
        .await?;
    }
    Ok(Some(local))
}

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(2);
const HANDSHAKES_PER_PREFIX: usize = 4;

#[derive(Default)]
struct HandshakePrefixes(std::sync::Mutex<BTreeMap<Prefix, usize>>);

struct PrefixSlot {
    pool: Arc<HandshakePrefixes>,
    prefix: Prefix,
}

impl HandshakePrefixes {
    fn try_acquire(self: &Arc<Self>, prefix: Prefix) -> Option<PrefixSlot> {
        let mut counts = self.0.lock().expect("handshake prefix pool");
        let count = counts.entry(prefix).or_default();
        if *count >= HANDSHAKES_PER_PREFIX {
            return None;
        }
        *count += 1;
        Some(PrefixSlot {
            pool: Arc::clone(self),
            prefix,
        })
    }
}

impl Drop for PrefixSlot {
    fn drop(&mut self) {
        let mut counts = self.pool.0.lock().expect("handshake prefix pool");
        let count = counts.get_mut(&self.prefix).expect("reserved prefix");
        *count -= 1;
        if *count == 0 {
            counts.remove(&self.prefix);
        }
    }
}

struct Admission {
    joins: std::sync::Mutex<Window>,
    reanchors: std::sync::Mutex<Window>,
    members: std::sync::Mutex<MemberWindow>,
    renewals: std::sync::Mutex<MemberWindow>,
    checkpoints: std::sync::Mutex<MemberWindow>,
    mesh: std::sync::Mutex<MemberWindow>,
    placement: std::sync::Mutex<MemberWindow>,
    endpoints: std::sync::Mutex<MemberWindow>,
    network_sync: std::sync::Mutex<MemberWindow>,
    output: std::sync::Mutex<MemberWindow>,
    ingress: std::sync::Mutex<ingress_control::RefreshWindow>,
    ingress_withdrawals: std::sync::Mutex<MemberWindow>,
    placement_attestations: std::sync::Mutex<BTreeMap<Uuid, MeshPlacementAdmission>>,
    mesh_read_back: std::sync::Mutex<BTreeMap<Uuid, (u64, u64)>>,
    store_unavailable: StoreUnavailable,
}

/// Control answered a host's report or mesh plan fetch `Unavailable`. The
/// cause is the local reason control failed with, or else read from the
/// store's state at that moment; it is diagnostic only.
const STORE_UNAVAILABLE: &str = "control_store_unavailable";
/// Report requests, for `STORE_UNAVAILABLE`.
const REPORT: &str = "report";
/// Mesh plan fetches, for `STORE_UNAVAILABLE`.
const MESH_PLAN: &str = "mesh_plan";
/// This control node's own mesh worker, which builds its plan from the
/// store in process rather than over the control port.
const LOCAL_MESH_PLAN: &str = "local_mesh_plan";
/// The store applied another entry between the snapshot a mesh plan was
/// built from and the read of the node's project slices, so the plan no
/// longer matches. The fetch reads the snapshot again up to
/// `MESH_POSITION_RETRIES` times before answering `Unavailable`.
const MESH_POSITION_MOVED: &str = "mesh_plan_position_moved";

/// The precise local reason behind a failure answered `Unavailable`.
fn local_cause(failure: &Failure) -> Option<&'static str> {
    match failure {
        Failure::Local(reason) => Some(reason),
        _ => None,
    }
}

/// The cause to name for an in-process mesh plan fetch: the local reason,
/// or the store's for `Unavailable`; `None` for any other answer.
async fn local_mesh_cause<T>(
    store: &SqliteStore,
    replicated: bool,
    result: &Result<T, Failure>,
) -> Option<&'static str> {
    match result {
        Ok(_) => None,
        Err(Failure::Api(ErrorCode::Unavailable)) => {
            Some(store_unavailable_cause(store, replicated).await)
        }
        Err(Failure::Api(_)) => None,
        Err(failure) => Some(local_cause(failure).unwrap_or("unclassified")),
    }
}

/// Names a store cause once per change for each request kind; any other
/// answer to that kind ends the stretch.
#[derive(Default)]
struct StoreUnavailable(std::sync::Mutex<BTreeMap<&'static str, &'static str>>);

impl StoreUnavailable {
    /// Returns whether this answer was logged.
    fn answered(&self, request: &'static str, cause: Option<&'static str>) -> bool {
        let mut last = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(cause) = cause else {
            last.remove(request);
            return false;
        };
        if last.insert(request, cause) == Some(cause) {
            return false;
        }
        tracing::warn!(
            condition = STORE_UNAVAILABLE,
            request,
            cause,
            "control's store could not answer a host"
        );
        true
    }
}

/// The store's own cause, or a refused service clock permit when the store
/// sees nothing else wrong.
async fn store_unavailable_cause(store: &SqliteStore, replicated: bool) -> &'static str {
    let cause = store.unavailable_cause();
    if cause == canaveral_store::UnavailableCause::Unclassified
        && replicated
        && canaverald::control_features::require_ephemeral_clock(store)
            .await
            .is_err()
    {
        return "clock_unavailable";
    }
    cause.name()
}

async fn note_store_answer(
    services: Services<'_>,
    request: &'static str,
    reply: &Reply,
    named: Option<&'static str>,
) {
    let cause = if matches!(
        reply,
        Reply::Rejected {
            code: ErrorCode::Unavailable
        }
    ) {
        Some(match named {
            Some(cause) => cause,
            None => store_unavailable_cause(services.store, services.replicated).await,
        })
    } else {
        None
    };
    services.limits.store_unavailable.answered(request, cause);
}

impl Default for Admission {
    fn default() -> Self {
        Self {
            joins: Window::new(JOIN_QUOTA).into(),
            reanchors: Window::new(REANCHOR_QUOTA).into(),
            members: std::sync::Mutex::default(),
            // Up to two rounds in five seconds, two RPCs per round, for
            // eight host executions and one ordinary supervisor mailbox.
            renewals: MemberWindow::new((super::executor::ACTIVE_EXECUTIONS + 1) * 2 * 2).into(),
            checkpoints: MemberWindow::new(control_proof::RETAINED_STEPS).into(),
            mesh: std::sync::Mutex::default(),
            placement: MemberWindow::new(32).into(),
            endpoints: MemberWindow::new(64).into(),
            network_sync: MemberWindow::new(32).into(),
            output: MemberWindow::new(8).into(),
            ingress: std::sync::Mutex::default(),
            ingress_withdrawals: MemberWindow::new(64).into(),
            placement_attestations: std::sync::Mutex::default(),
            mesh_read_back: std::sync::Mutex::default(),
            store_unavailable: StoreUnavailable::default(),
        }
    }
}

impl Admission {
    async fn attest_placement(
        &self,
        grant: MeshPlacementAdmission,
        clock: u64,
        commit: impl std::future::Future<Output = Result<Applied, Failure>>,
    ) -> Result<(), Failure> {
        if !self.recent_placement_attestation(grant, clock) {
            commit.await?;
            self.remember_placement_attestation(grant);
        }
        Ok(())
    }

    fn recent_placement_attestation(&self, grant: MeshPlacementAdmission, clock: u64) -> bool {
        self.placement_attestations
            .lock()
            .expect("placement attestation lock")
            .get(&grant.node.node_id)
            .is_some_and(|before| {
                before.node == grant.node
                    && before.controller == grant.controller
                    && before.identity_revision == grant.identity_revision
                    && before.observed.boot == grant.observed.boot
                    && clock < before.expires_at
                    && grant
                        .observed
                        .elapsed_nanos
                        .checked_sub(before.observed.elapsed_nanos)
                        // A normal two-second poll can reuse the grant even with scheduling jitter.
                        .is_some_and(|age| age < 2_500_000_000)
            })
    }

    fn remember_placement_attestation(&self, grant: MeshPlacementAdmission) {
        let mut attestations = self
            .placement_attestations
            .lock()
            .expect("placement attestation lock");
        if attestations.len() >= canaveral_mesh::MAX_PEERS {
            attestations.clear();
        }
        attestations.insert(grant.node.node_id, grant);
    }
}

struct MemberWindow {
    start: Instant,
    calls: BTreeMap<Uuid, usize>,
    limit: usize,
}

impl Default for MemberWindow {
    fn default() -> Self {
        Self::new(8)
    }
}

impl MemberWindow {
    fn new(limit: usize) -> Self {
        Self {
            start: Instant::now(),
            calls: BTreeMap::new(),
            limit,
        }
    }
    fn take(&mut self, node: Uuid, now: Instant) -> bool {
        if now.duration_since(self.start) >= MIN_HEARTBEAT {
            self.start = now;
            self.calls.clear();
        }
        let count = self.calls.entry(node).or_default();
        if *count >= self.limit {
            return false;
        }
        *count += 1;
        true
    }
}

impl Admission {
    fn visitor(budget: &std::sync::Mutex<Window>, peer: SocketAddr) -> Result<(), Failure> {
        if budget
            .lock()
            .expect("visitor budget")
            .take(peer.ip(), Instant::now())
        {
            Ok(())
        } else {
            Err(Failure::Api(ErrorCode::RateLimited))
        }
    }

    fn member(&self, node: Uuid) -> Result<(), Failure> {
        Self::node_request(&self.members, node)
    }

    fn renewal(&self, node: Uuid) -> Result<(), Failure> {
        Self::node_request(&self.renewals, node)
    }

    fn checkpoint(&self, node: Uuid) -> Result<(), Failure> {
        Self::node_request(&self.checkpoints, node)
    }

    fn node_request(window: &std::sync::Mutex<MemberWindow>, node: Uuid) -> Result<(), Failure> {
        if window
            .lock()
            .expect("member budget")
            .take(node, Instant::now())
        {
            Ok(())
        } else {
            Err(Failure::Api(ErrorCode::RateLimited))
        }
    }
}

struct Window {
    quota: Quota,
    start: Instant,
    total: usize,
    prefixes: BTreeMap<Prefix, usize>,
    #[cfg(test)]
    frozen: bool,
}

#[derive(Clone, Copy)]
struct Quota {
    duration: Duration,
    per_prefix: usize,
    total: usize,
}

const JOIN_QUOTA: Quota = Quota {
    duration: Duration::from_secs(60),
    per_prefix: 30,
    total: 512,
};
// Give a 512-member deployment at one prefix eight seconds of capacity
// within the shortest supported renewal window (15 seconds).
const REANCHOR_QUOTA: Quota = Quota {
    duration: Duration::from_secs(1),
    per_prefix: 64,
    total: 256,
};

#[derive(Clone, Copy, Eq, PartialEq, Ord, PartialOrd)]
enum Prefix {
    V4([u8; 3]),
    V6([u8; 8]),
}

impl Prefix {
    fn of(peer: std::net::IpAddr) -> Self {
        match peer.to_canonical() {
            std::net::IpAddr::V4(address) => {
                let [a, b, c, _] = address.octets();
                Prefix::V4([a, b, c])
            }
            std::net::IpAddr::V6(address) => Prefix::V6(address.octets()[..8].try_into().unwrap()),
        }
    }
}

impl Window {
    fn new(quota: Quota) -> Self {
        Self {
            quota,
            start: Instant::now(),
            total: 0,
            prefixes: BTreeMap::new(),
            #[cfg(test)]
            frozen: false,
        }
    }

    #[cfg(test)]
    fn freeze(&mut self) {
        self.frozen = true;
    }

    fn take(&mut self, peer: std::net::IpAddr, now: Instant) -> bool {
        #[cfg(test)]
        let now = if self.frozen { self.start } else { now };
        if now.duration_since(self.start) >= self.quota.duration {
            self.start = now;
            self.total = 0;
            self.prefixes.clear();
        }
        if self.total >= self.quota.total {
            return false;
        }
        let count = self.prefixes.entry(Prefix::of(peer)).or_default();
        if *count >= self.quota.per_prefix {
            return false;
        }
        *count += 1;
        self.total += 1;
        true
    }
}

#[derive(Clone, Copy)]
struct Services<'a> {
    store: &'a Arc<SqliteStore>,
    ca: &'a Authority,
    issuance: &'a Mutex<()>,
    lifetime: u64,
    signal: Option<&'a ChangeSignal>,
    limits: &'a Admission,
    replicated: bool,
    renewal: OrdinaryRenewal,
    renewal_lane: &'a Arc<renewal::Lane>,
    local_placement_probe: Option<&'a mesh::Probe>,
    output: &'a canaverald::container_output::Relay,
    wrapping_key_file: &'a Path,
}

async fn connection(
    mut stream: tokio_rustls::server::TlsStream<TcpStream>,
    peer_addr: SocketAddr,
    captured: &Cluster,
    services: Services<'_>,
) -> Result<(), Failure> {
    let Services {
        store,
        ca,
        issuance,
        lifetime,
        signal,
        limits,
        replicated,
        ..
    } = services;
    let (_, tls) = stream.get_ref();
    let peer = tls.peer_certificates().map(<[_]>::to_vec);
    let exporter = tls
        .export_keying_material([0; 32], EXPORTER, None)
        .map_err(|_| crypto_error())?;
    let request = read_frame(&mut stream, REQUEST_LIMIT).await?;
    if let Request::OutputPollV1 { retained } = request {
        let chain = peer.as_deref().ok_or_else(crypto_error)?;
        let (leaf, intermediates) = chain.split_first().ok_or_else(crypto_error)?;
        let (accepted, _) = captured.authenticate(leaf)?;
        let poll = services.output.polls.try_acquire();
        if Admission::node_request(&limits.output, accepted.node_id).is_err() || poll.is_err() {
            services.output.mark_busy(accepted.actor(), MIN_HEARTBEAT);
            return write_frame(
                &mut stream,
                &Reply::Rejected {
                    code: ErrorCode::RateLimited,
                },
                REPLY_LIMIT,
            )
            .await;
        }
        let _poll = poll.expect("poll admitted");
        let current = cluster_for(store, replicated).await?;
        let (subject, _) = current.authenticate(leaf)?;
        current
            .client_verifier()?
            .verify_client_cert(leaf, intermediates, UnixTime::now())
            .map_err(|_| crypto_error())?;
        if !current.authorities().contains(&ca.certificate) || current.epoch != EPOCH {
            return Err(crypto_error());
        }
        let host = current
            .nodes
            .iter()
            .find(|node| node.id == subject.node_id)
            .ok_or_else(crypto_error)?;
        let NodeTenancy::Dedicated { organisation_id } = host.cluster.tenancy else {
            return Err(crypto_error());
        };
        return super::output::serve(
            &mut stream,
            store.as_ref(),
            services.output,
            ca.node,
            subject.actor(),
            organisation_id,
            retained,
        )
        .await;
    }
    if let Request::IngressV1 { request } = request {
        let reply = match peer {
            Some(chain) => {
                match ingress_control::reply(services, captured, &chain, request).await {
                    Ok(reply) => Reply::IngressV1 { reply },
                    Err(Failure::Api(code)) => Reply::Rejected { code },
                    Err(_) => Reply::Rejected {
                        code: ErrorCode::Unavailable,
                    },
                }
            }
            None => Reply::Rejected {
                code: ErrorCode::InvalidCredentials,
            },
        };
        return write_frame(&mut stream, &reply, ingress::REPLY_BYTES).await;
    }
    if let Request::PlacementV1 { request } = request {
        let report = matches!(request, placement::Request::Report { .. });
        let reply_limit = if matches!(request, placement::Request::ProjectEndpoints { .. }) {
            placement::PROJECT_ENDPOINT_REPLY_BYTES
        } else {
            placement::REPLY_BYTES
        };
        let (reply, named) = match peer {
            Some(chain) => match placement_reply(&mut stream, services, &chain, request).await {
                Ok(reply) => (Reply::PlacementV1 { reply }, None),
                Err(Failure::Api(code)) => (Reply::Rejected { code }, None),
                Err(failure) => (
                    Reply::Rejected {
                        code: ErrorCode::Unavailable,
                    },
                    local_cause(&failure),
                ),
            },
            None => (
                Reply::Rejected {
                    code: ErrorCode::InvalidCredentials,
                },
                None,
            ),
        };
        if report {
            note_store_answer(services, REPORT, &reply, named).await;
        }
        return write_frame(&mut stream, &reply, reply_limit).await;
    }
    if let Request::MeshV1 { request } = request {
        let (reply, named) = match peer {
            Some(chain) => match mesh_reply(services, &chain, &request).await {
                Ok(plan) => (Reply::MeshV1 { plan }, None),
                Err(Failure::Api(code)) => (Reply::Rejected { code }, None),
                Err(failure) => (
                    Reply::Rejected {
                        code: ErrorCode::Unavailable,
                    },
                    local_cause(&failure),
                ),
            },
            None => (
                Reply::Rejected {
                    code: ErrorCode::InvalidCredentials,
                },
                None,
            ),
        };
        note_store_answer(services, MESH_PLAN, &reply, named).await;
        return write_frame(&mut stream, &reply, mesh::REPLY_BYTES).await;
    }
    if let Request::Checkpoint { anchor } = request {
        let reply = match peer {
            Some(chain) if replicated => match checkpoint_reply(services, &chain, anchor).await {
                Ok(proof) => Reply::Checkpoint { proof },
                Err(Failure::Api(code)) => Reply::Rejected { code },
                Err(_) => Reply::Rejected {
                    code: ErrorCode::Unavailable,
                },
            },
            _ => Reply::Rejected {
                code: ErrorCode::InvalidCredentials,
            },
        };
        return write_frame(&mut stream, &reply, REPLY_LIMIT).await;
    }
    if let Request::Heartbeat { envelope, attempt } = request {
        let reply = match peer {
            Some(chain) => {
                let mut unexpected = [0];
                let budget = attempt.map_or(DEADLINE - HANDSHAKE_TIMEOUT, renewal::Attempt::budget);
                tokio::select! {
                    biased;
                    // This protocol carries a single request per connection.
                    // EOF or extra bytes cancel a waiter before it takes its turn.
                    _ = stream.read(&mut unexpected) => return Ok(()),
                    _ = tokio::time::sleep(budget) => renewal::Refused::Unavailable.reply(),
                    result = renewal_reply(services, &chain, &envelope, attempt) => match result {
                        Ok(reply) => reply,
                        Err(Failure::Api(code)) if code != ErrorCode::Unavailable => Reply::Rejected { code },
                        Err(_) => renewal::Refused::Unavailable.reply(),
                    },
                }
            }
            None => Reply::Rejected {
                code: ErrorCode::InvalidCredentials,
            },
        };
        return write_frame(&mut stream, &reply, REPLY_LIMIT).await;
    }
    let result = match &request {
        Request::Enrol { .. } if peer.is_none() => {
            if let Err(error) = Admission::visitor(&limits.joins, peer_addr) {
                Err(error)
            } else {
                let _enrolment = issuance.lock().await;
                enrol(store, ca, signal, exporter, request, lifetime, replicated)
                    .await
                    .map(Some)
            }
        }
        Request::Reanchor {
            subject,
            csr,
            proof,
        } if peer.is_none() => {
            if let Err(error) = Admission::visitor(&limits.reanchors, peer_addr) {
                Err(error)
            } else {
                reanchor(
                    captured,
                    store,
                    ca,
                    limits,
                    ReanchorClaim {
                        subject: *subject,
                        csr,
                        proof,
                        input: request.proof_bytes(&exporter)?,
                    },
                    lifetime,
                )
                .await
                .map(Some)
            }
        }
        Request::Report {
            inventory,
            renew,
            confirmed,
        } => {
            if let Some(chain) = peer {
                report(services, chain, inventory.clone(), *renew, *confirmed).await
            } else {
                Err(Failure::Api(ErrorCode::InvalidCredentials))
            }
        }
        _ => Err(Failure::Api(ErrorCode::InvalidCredentials)),
    };
    let reply = match result {
        Ok(certificate) => Reply::Accepted {
            certificate,
            trust: cluster_for(store, replicated).await?.trust(),
        },
        Err(Failure::Api(code)) => Reply::Rejected { code },
        Err(_) => Reply::Rejected {
            code: ErrorCode::InvalidCredentials,
        },
    };
    write_frame(&mut stream, &reply, REPLY_LIMIT).await
}

async fn placement_reply(
    stream: &mut tokio_rustls::server::TlsStream<TcpStream>,
    services: Services<'_>,
    chain: &[CertificateDer<'_>],
    request: placement::Request,
) -> Result<placement::Reply, Failure> {
    let store = services.store;
    let project_read = matches!(request, placement::Request::ProjectEndpoints { .. });
    let (current, project_roster) = if project_read {
        let unavailable = Failure::Api(ErrorCode::ServiceClockUnavailable);
        services
            .renewal_lane
            .check_membership(store)
            .await
            .map_err(|_| Failure::Api(ErrorCode::ServiceClockUnavailable))?;
        let applied = store
            .applied_control_snapshot()
            .await
            .map_err(|_| Failure::Api(ErrorCode::ServiceClockUnavailable))?
            .ok_or(unavailable)?;
        let roster = applied.membership;
        (cluster_from_applied(store, applied).await?, Some(roster))
    } else {
        (cluster_for(store, services.replicated).await?, None)
    };
    let (leaf, intermediates) = chain.split_first().ok_or_else(crypto_error)?;
    let (subject, enrolment_key) = current.authenticate(leaf)?;
    let window = if project_read || matches!(request, placement::Request::ServiceEndpoints { .. }) {
        &services.limits.endpoints
    } else if matches!(request, placement::Request::NetworkSync { .. }) {
        &services.limits.network_sync
    } else {
        &services.limits.placement
    };
    Admission::node_request(window, subject.node_id)?;
    current
        .client_verifier()?
        .verify_client_cert(leaf, intermediates, UnixTime::now())
        .map_err(|_| Failure::Api(ErrorCode::InvalidCredentials))?;
    if current.epoch != EPOCH || !current.authorities().contains(&services.ca.certificate) {
        return Err(Failure::Api(ErrorCode::Unavailable));
    }
    let controller = services.ca.node;
    let result = match request {
        placement::Request::Poll { nonce, after } => {
            if nonce.is_nil() {
                return Err(Failure::Api(ErrorCode::InvalidRequest));
            }
            let Some(node) = current.nodes.iter().find(|node| node.id == subject.node_id) else {
                return Err(Failure::Api(ErrorCode::InvalidCredentials));
            };
            let observed = crate::remote_placement::boot_time()?;
            let clock = placement::committed_clock(store).await?;
            let challenge = Uuid::new_v4();
            write_frame(
                stream,
                &Reply::PlacementV1 {
                    reply: placement::Reply::Challenge {
                        nonce,
                        challenge,
                        controller,
                        recipient: subject,
                    },
                },
                REPLY_LIMIT,
            )
            .await?;
            let answer: placement::Proof = read_frame(stream, REQUEST_LIMIT).await?;
            if answer.challenge != challenge || !(10_000..=20_000).contains(&answer.remaining_ms) {
                return Err(Failure::Api(ErrorCode::Unavailable));
            }
            if subject.actor() == controller {
                // A proof from the TLS peer alone cannot establish local kernel
                // state. Check the configured local worker again after the nonce
                // is answered, before even reusing a cached admission.
                let socket = stream.get_ref().0;
                let local = socket.local_addr().map_err(|_| Failure::Network)?;
                let peer = socket.peer_addr().map_err(|_| Failure::Network)?;
                if local.ip() != peer.ip() {
                    return Err(Failure::Api(ErrorCode::Unavailable));
                }
                let probe = services
                    .local_placement_probe
                    .ok_or(Failure::Api(ErrorCode::Unavailable))?;
                if !mesh::probe_grant(probe, controller.node_id)
                    .await
                    .is_some_and(|remaining| (10_000..=20_000).contains(&remaining))
                {
                    return Err(Failure::Api(ErrorCode::Unavailable));
                }
            }
            let grant = MeshPlacementAdmission {
                node: subject.actor(),
                identity_revision: node.cluster.identity.revision,
                controller,
                observed,
                expires_at: clock
                    .checked_add(5)
                    .ok_or(Failure::Api(ErrorCode::Unavailable))?,
            };
            // Only reuse a recent committed write. The dispatch read below
            // still checks the live grant, revision, boot and both clocks.
            services
                .limits
                .attest_placement(
                    grant,
                    clock,
                    crate::remote_placement::submit(
                        store,
                        services.replicated,
                        controller,
                        RemotePlacement::AttestMesh {
                            node: grant.node,
                            identity_revision: grant.identity_revision,
                            observed: grant.observed,
                            expires_at: grant.expires_at,
                        },
                        services.signal,
                    ),
                )
                .await?;
            let snapshot = store
                .read(Query {
                    actor: Actor::Node(subject.actor()),
                    at: 0,
                    kind: QueryKind::RemoteDispatch {
                        after,
                        enrolment_key,
                        controller,
                        time: crate::remote_placement::boot_time()?,
                    },
                })
                .await
                .map_err(|_| Failure::Api(ErrorCode::Unavailable))?
                .map_err(Failure::Api)?;
            let View::RemoteDispatch {
                dispatch,
                next_after,
            } = snapshot.value
            else {
                return Err(crypto_error());
            };
            placement::Reply::Dispatch {
                nonce,
                controller,
                recipient: subject,
                epoch: current.epoch,
                revision: snapshot.cursor.0,
                dispatch,
                next_after,
            }
        }
        placement::Request::Report { nonce, progress } => {
            if nonce.is_nil() || progress.work.node() != subject.actor() {
                return Err(Failure::Api(ErrorCode::PermanentReportAuthority));
            }
            let applied = crate::remote_placement::submit(
                store,
                services.replicated,
                controller,
                RemotePlacement::Report {
                    progress,
                    enrolment_key,
                },
                services.signal,
            )
            .await?;
            if let (
                RemoteResult::Exited {
                    container,
                    exit_status,
                },
                Applied::Resource(Resource::Permanent(value)),
            ) = (progress.result, applied)
            {
                if value.observed.iter().any(|row| {
                    row.permit_id == progress.work.permit.id
                        && row.state == canaveral_domain::ReplicaState::NotReady
                        && row.exits > 0
                }) {
                    tracing::info!(
                        service = %progress.work.object.id, permit = progress.work.permit.id,
                        node = %subject.node_id, container, exit_status,
                        "committed remote container exit"
                    );
                }
            }
            placement::Reply::Reported {
                nonce,
                recipient: subject,
                progress,
            }
        }
        placement::Request::Authorize { claim } => {
            if !services.replicated || !services.renewal.enabled() {
                return Err(Failure::Api(ErrorCode::Unavailable));
            }
            let checkpoint = current
                .checkpoint
                .as_ref()
                .ok_or(Failure::Api(ErrorCode::Unavailable))?;
            let grant = super::first_placement::issue(
                store,
                checkpoint,
                subject,
                (&services.ca.certificate, &services.ca.private_key),
                services.renewal_lane,
                *claim,
            )
            .await;
            match grant {
                Ok(grant) => placement::Reply::Authority {
                    grant: Box::new(grant),
                },
                Err(Failure::Api(ErrorCode::NoEligibleNode)) => {
                    placement::Reply::SharedContainerHost { nonce: claim.nonce }
                }
                Err(error) => return Err(error),
            }
        }
        placement::Request::NetworkSync {
            nonce,
            change,
            member,
        } => {
            if !services.replicated
                || nonce.is_nil()
                || member.is_some_and(|work| work.node() != subject.actor())
            {
                return Err(Failure::Api(ErrorCode::InvalidRequest));
            }
            if let Some(change) = change {
                let node = subject.actor();
                let action = match change {
                    placement::NetworkChange::Activate {
                        project,
                        generation,
                        range_base,
                        range_prefix,
                    } => RemotePlacement::ActivateNetwork {
                        project,
                        node,
                        generation,
                        range_base,
                        range_prefix,
                    },
                    placement::NetworkChange::Cleanup {
                        project,
                        generation,
                        retirement: Some(retirement),
                    } => RemotePlacement::ReleaseNetworkAddress {
                        project,
                        node,
                        generation,
                        retirement,
                    },
                    placement::NetworkChange::Cleanup {
                        project,
                        generation,
                        retirement: None,
                    } => RemotePlacement::ReleaseNetwork {
                        project,
                        node,
                        generation,
                    },
                };
                crate::remote_placement::submit(store, true, controller, action, services.signal)
                    .await?;
            }
            let (networks, member_address) = store
                .host_project_networks(subject.actor(), member)
                .await
                .map_err(|_| Failure::Api(ErrorCode::Unavailable))?;
            placement::Reply::NetworkSync {
                nonce,
                controller,
                recipient: subject,
                networks,
                member_address,
            }
        }
        placement::Request::ProjectEndpoints { nonce, consumer } => {
            if nonce.is_nil() {
                return Err(Failure::Api(ErrorCode::PermanentReportAuthority));
            }
            let roster = project_roster.ok_or_else(crypto_error)?;
            // The read runs as the authenticated host: the domain refuses a
            // consumer that is not one of its own executions.
            let snapshot = store
                .read_project_endpoints(roster, subject.actor(), consumer)
                .await
                .map_err(|_| Failure::Api(ErrorCode::Unavailable))?
                .map_err(Failure::Api)?;
            placement::Reply::ProjectEndpoints {
                nonce,
                controller,
                recipient: subject,
                snapshot,
            }
        }
        placement::Request::ServiceEndpoints {
            nonce,
            consumer,
            object,
            after,
        } => {
            if nonce.is_nil()
                || consumer.node() != subject.actor()
                || consumer.object.collection.project().is_none()
                || consumer.object.collection.project() != object.collection.project()
            {
                return Err(Failure::Api(ErrorCode::PermanentReportAuthority));
            }
            // Scope the read to the enrolled host. The domain query checks
            // that its exact consumer permit is current and runnable.
            let snapshot = store
                .read(Query {
                    actor: Actor::Node(subject.actor()),
                    at: 0,
                    kind: QueryKind::ServiceEndpoints {
                        object,
                        consumer: Some(consumer),
                        after,
                        limit: placement::ENDPOINT_PAGE_SIZE,
                    },
                })
                .await
                .map_err(|_| Failure::Api(ErrorCode::Unavailable))?
                .map_err(Failure::Api)?;
            let View::ServiceEndpoints(page) = snapshot.value else {
                return Err(crypto_error());
            };
            placement::Reply::Endpoints {
                nonce,
                controller,
                recipient: subject,
                object,
                page,
            }
        }
        placement::Request::FenceFloor { nonce, executions } => {
            if !services.replicated || nonce.is_nil() || executions.len() > 1024 {
                return Err(Failure::Api(ErrorCode::InvalidRequest));
            }
            let barrier = store
                .leader_barrier()
                .await
                .map_err(|_| Failure::Api(ErrorCode::Unavailable))?;
            if barrier.leader.node_id != controller.node_id
                || barrier.leader.incarnation != controller.incarnation
            {
                return Err(Failure::Api(ErrorCode::Unavailable));
            }
            let snapshot = store
                .read(Query {
                    actor: Actor::Internal,
                    at: 0,
                    kind: QueryKind::ContainerFenceFloor {
                        node: subject.actor(),
                        executions,
                    },
                })
                .await
                .map_err(|_| Failure::Api(ErrorCode::Unavailable))?
                .map_err(Failure::Api)?;
            let View::ContainerFenceFloor(fenced) = snapshot.value else {
                return Err(crypto_error());
            };
            placement::Reply::FenceFloor {
                nonce,
                controller,
                recipient: subject,
                fenced,
            }
        }
    };
    Ok(result)
}

async fn mesh_reply(
    services: Services<'_>,
    chain: &[CertificateDer<'_>],
    request: &mesh::Request,
) -> Result<mesh::Plan, Failure> {
    let current = cluster_for(services.store, services.replicated).await?;
    let (leaf, intermediates) = chain.split_first().ok_or_else(crypto_error)?;
    let (subject, key) = current.authenticate(leaf)?;
    Admission::node_request(&services.limits.mesh, subject.node_id)?;
    current
        .client_verifier()?
        .verify_client_cert(leaf, intermediates, UnixTime::now())
        .map_err(|_| Failure::Api(ErrorCode::InvalidCredentials))?;
    if !current.authorities().contains(&services.ca.certificate) {
        return Err(Failure::Api(ErrorCode::Unavailable));
    }
    let current = publish_mesh(
        services.store,
        services.replicated,
        services.signal,
        current,
        subject,
        request,
    )
    .await?;
    let plan = mesh_plan_with_prefixes(
        services.store,
        services.replicated,
        current,
        subject,
        |current| {
            issue_authenticated_mesh(current, subject, &key, &services.ca.certificate, request)
        },
    )
    .await?;
    if let Some(applied) = request.applied {
        let mut acknowledgements = services
            .limits
            .mesh_read_back
            .lock()
            .expect("mesh read-back lock");
        if acknowledgements.len() >= canaveral_mesh::MAX_PEERS {
            acknowledgements.clear();
        }
        let identity_and_revision = (subject.incarnation, applied);
        if acknowledgements
            .get(&subject.node_id)
            .is_none_or(|&before| before < identity_and_revision)
        {
            acknowledgements.insert(subject.node_id, identity_and_revision);
            tracing::info!(node = %subject.node_id, incarnation = subject.incarnation, revision = applied, "member reported mesh read-back");
        }
    }
    Ok(plan)
}

async fn publish_mesh(
    store: &SqliteStore,
    replicated: bool,
    signal: Option<&ChangeSignal>,
    current: Cluster,
    subject: SubjectId,
    request: &mesh::Request,
) -> Result<Cluster, Failure> {
    let node = current
        .nodes
        .iter()
        .find(|node| {
            node.id == subject.node_id
                && node.cluster.incarnation == subject.incarnation
                && node.cluster.state == NodeState::Active
                && (node.cluster.roles.control || !node.cluster.roles.host.is_empty())
        })
        .ok_or(Failure::Api(ErrorCode::InvalidCredentials))?;
    let Some(identity) = mesh::replacement(node, request)? else {
        return Ok(current);
    };
    let actor = subject.actor();
    let mutation = Mutation::RotateNodeIdentity {
        node: actor,
        identity,
    };
    let fingerprint = serde_json::to_vec(&mutation)
        .map(|bytes| Fingerprint::of(&bytes))
        .map_err(|_| crypto_error())?;
    let command = Command::V2(CommandV2 {
        actor: Actor::Node(actor),
        at: now(),
        operation: Some(Operation {
            id: request.nonce,
            fingerprint,
        }),
        if_match: Some(node.version),
        mutation,
    });
    match store.propose(command).await {
        Ok(Outcome::V1(Applied::Resource(Resource::Node(_)))) => {}
        Ok(Outcome::V1(Applied::Rejected(code))) => return Err(Failure::Api(code)),
        _ => return Err(Failure::Api(ErrorCode::Unavailable)),
    }
    if let Some(signal) = signal {
        signal.notify();
    }
    cluster_for(store, replicated).await
}

fn issue_authenticated_mesh(
    current: &Cluster,
    subject: SubjectId,
    enrolled_key: &str,
    authority: &PublicControlCa,
    request: &mesh::Request,
) -> Result<mesh::Plan, Failure> {
    // The enrolment key or control CA can change during publication.
    current.check_identity(subject, enrolled_key)?;
    if !current.authorities().contains(authority) {
        return Err(Failure::Api(ErrorCode::Unavailable));
    }
    issue_mesh(current, subject, request)
}

fn issue_mesh(
    current: &Cluster,
    subject: SubjectId,
    request: &mesh::Request,
) -> Result<mesh::Plan, Failure> {
    if request
        .floor
        .is_some_and(|floor| floor > current.mesh_revision)
    {
        return Err(Failure::Api(ErrorCode::Unavailable));
    }
    mesh::Plan::project(
        subject,
        canaveral_mesh::Scope {
            installation: current.installation_id,
            epoch: current.epoch,
        },
        current.mesh_revision,
        &current.nodes,
        request,
    )
}

/// How many times a mesh plan fetch reads the snapshot again when the store
/// applied another entry between the plan and its project slices.
const MESH_POSITION_RETRIES: u32 = 2;

/// Issues the node's mesh plan and, on a replicated store, adds its project
/// slices read at the same applied position.
async fn mesh_plan_with_prefixes(
    store: &SqliteStore,
    replicated: bool,
    current: Cluster,
    subject: SubjectId,
    issue: impl Fn(&Cluster) -> Result<mesh::Plan, Failure>,
) -> Result<mesh::Plan, Failure> {
    if !replicated {
        return issue(&current);
    }
    at_one_position(
        current,
        |cluster| cluster.mesh_revision,
        || cluster_for(store, true),
        issue,
        |position| store.mesh_project_slices(position, subject.actor()),
        mesh::Plan::add_project_networks,
    )
    .await
}

/// Issues a plan from `current` and adds the slices read at its applied
/// position. When the store has moved past that position in between, the
/// snapshot is read again and the plan issued again, at most
/// `MESH_POSITION_RETRIES` times, before the fetch is answered
/// `MESH_POSITION_MOVED`. Every issued plan comes from one snapshot.
async fn at_one_position<C, P, R, RF, S, SF>(
    mut current: C,
    position: impl Fn(&C) -> u64,
    mut reread: R,
    issue: impl Fn(&C) -> Result<P, Failure>,
    mut slices: S,
    add: impl Fn(&mut P, Vec<canaveral_domain::ProjectNetworkSlice>) -> Result<(), Failure>,
) -> Result<P, Failure>
where
    R: FnMut() -> RF,
    RF: std::future::Future<Output = Result<C, Failure>>,
    S: FnMut(u64) -> SF,
    SF: std::future::Future<
        Output = Result<
            Option<Vec<canaveral_domain::ProjectNetworkSlice>>,
            canaveral_domain::StoreError,
        >,
    >,
{
    let mut retries = 0;
    loop {
        let mut plan = issue(&current)?;
        match slices_at_plan_position(slices(position(&current)).await) {
            Ok(found) => {
                add(&mut plan, found)?;
                return Ok(plan);
            }
            Err(Failure::Local(MESH_POSITION_MOVED)) if retries < MESH_POSITION_RETRIES => {
                retries += 1;
                current = reread().await?;
            }
            Err(failure) => return Err(failure),
        }
    }
}

/// The slices read at the plan's applied position. A position the store
/// has moved past is answered `Unavailable` under its own cause once the
/// retries are exhausted.
fn slices_at_plan_position(
    read: Result<Option<Vec<canaveral_domain::ProjectNetworkSlice>>, canaveral_domain::StoreError>,
) -> Result<Vec<canaveral_domain::ProjectNetworkSlice>, Failure> {
    read.map_err(|_| Failure::Api(ErrorCode::Unavailable))?
        .ok_or(Failure::Local(MESH_POSITION_MOVED))
}

pub(crate) async fn run_local_mesh(
    store: &SqliteStore,
    directory: &Path,
    runtime: &Path,
    config: mesh::Config,
    replicated: bool,
    signal: Option<&ChangeSignal>,
) {
    let identity = store.identity();
    if config.advertise.is_none() || !cfg!(target_os = "linux") {
        std::future::pending::<()>().await;
        return;
    }
    let subject = loop {
        if let Ok(current) = cluster_for(store, replicated).await {
            if let Some(node) = current
                .nodes
                .iter()
                .find(|node| node.id == identity.node_id)
            {
                break SubjectId {
                    installation_id: identity.installation_id,
                    node_id: identity.node_id,
                    incarnation: node.cluster.incarnation,
                };
            }
        }
        tokio::time::sleep(Duration::from_secs(5)).await;
    };
    // The in-process fetch bypasses the control port, so it names its own
    // unavailable answers here.
    let named = StoreUnavailable::default();
    let named = &named;
    mesh::drive(
        config,
        directory,
        runtime,
        subject,
        None,
        |request| async move {
            let result = async {
                let current = cluster_for(store, replicated).await?;
                let current =
                    publish_mesh(store, replicated, signal, current, subject, &request).await?;
                mesh_plan_with_prefixes(store, replicated, current, subject, |current| {
                    issue_mesh(current, subject, &request)
                })
                .await
            }
            .await;
            named.answered(
                LOCAL_MESH_PLAN,
                local_mesh_cause(store, replicated, &result).await,
            );
            result
        },
    )
    .await;
}

async fn renewal_reply(
    services: Services<'_>,
    chain: &[CertificateDer<'_>],
    envelope: &str,
    attempt: Option<renewal::Attempt>,
) -> Result<Reply, Failure> {
    let current = cluster_for(services.store, services.replicated).await?;
    let (leaf, intermediates) = chain.split_first().ok_or_else(crypto_error)?;
    let (subject, _) = current.authenticate(leaf)?;
    current
        .client_verifier()?
        .verify_client_cert(leaf, intermediates, UnixTime::now())
        .map_err(|_| Failure::Api(ErrorCode::InvalidCredentials))?;
    services.limits.renewal(subject.node_id)?;
    Ok(renewal::answer(
        services.store,
        (services.renewal, services.renewal_lane),
        current.checkpoint.as_ref(),
        subject,
        (&services.ca.certificate, &services.ca.private_key),
        envelope,
        attempt,
    )
    .await)
}

async fn checkpoint_reply(
    services: Services<'_>,
    chain: &[CertificateDer<'_>],
    anchor: Position,
) -> Result<Option<Proof>, Failure> {
    let current = cluster_for(services.store, true).await?;
    let (leaf, intermediates) = chain.split_first().ok_or_else(crypto_error)?;
    let (subject, _) = current.authenticate(leaf)?;
    services.limits.checkpoint(subject.node_id)?;
    current
        .client_verifier()?
        .verify_client_cert(leaf, intermediates, UnixTime::now())
        .map_err(|_| Failure::Api(ErrorCode::InvalidCredentials))?;
    let next = control_proof::successor(services.store, anchor)
        .await
        .map_err(|_| Failure::Api(ErrorCode::Unavailable))?;
    let Some(mut proof) = next else {
        return Ok(None);
    };
    if proof.signatures.is_empty() {
        let key = key_from_base64(&services.ca.private_key)?;
        let signer = services.ca.node.node_id;
        let signature =
            control_proof::attest(services.store.as_ref(), &proof.checkpoint, signer, &key)
                .await
                .map_err(|_| Failure::Api(ErrorCode::Unavailable))?;
        proof.signatures.insert(signer, signature);
    }
    Ok(Some(proof))
}

struct ReanchorClaim<'a> {
    subject: SubjectId,
    csr: &'a str,
    proof: &'a str,
    input: [u8; 64],
}

async fn reanchor(
    captured: &Cluster,
    store: &SqliteStore,
    ca: &Authority,
    limits: &Admission,
    claim: ReanchorClaim<'_>,
    lifetime: u64,
) -> Result<Issued, Failure> {
    let key = verify_csr(&claim.input, claim.subject.node_id, claim.csr, claim.proof)?;
    let enrolled = public_key(&key);
    captured.check_identity(claim.subject, &enrolled)?;
    let current = cluster_for(store, captured.checkpoint.is_some()).await?;
    current.check_identity(claim.subject, &enrolled)?;
    if !current.authorities().contains(&ca.certificate) {
        return Err(crypto_error());
    }
    limits.member(claim.subject.node_id)?;
    ca.issue(claim.subject, &key, lifetime)
}

async fn enrol(
    store: &SqliteStore,
    ca: &Authority,
    signal: Option<&ChangeSignal>,
    exporter: [u8; 32],
    request: Request,
    lifetime: u64,
    replicated: bool,
) -> Result<Issued, Failure> {
    let input = request.proof_bytes(&exporter)?;
    let Request::Enrol {
        installation_id,
        operation_id,
        node_id,
        previous_incarnation,
        name,
        inventory,
        mesh_public_key,
        token,
        csr,
        proof,
    } = request
    else {
        return Err(crypto_error());
    };
    if installation_id != ca.installation {
        return Err(crypto_error());
    }
    if !cluster_for(store, replicated)
        .await?
        .authorities()
        .contains(&ca.certificate)
    {
        return Err(crypto_error());
    }
    let key = verify_csr(&input, node_id, &csr, &proof)?;
    let signing_key = public_key(&key);
    let verifier = CredentialKind::Join
        .verifier(&token)
        .map_err(|_| Failure::Api(ErrorCode::InvalidCredentials))?;
    let mutation = Mutation::EnrolNode {
        node_id,
        previous_incarnation,
        name,
        inventory,
        mesh_public_key,
        enrolment_public_key: Some(signing_key.clone()),
        endpoints: vec![],
    };
    let material = serde_json::to_vec(&mutation).map_err(|_| crypto_error())?;
    let outcome = propose(
        store,
        signal,
        Actor::Join(verifier),
        mutation,
        Some(Operation {
            id: operation_id,
            fingerprint: Fingerprint::of(&material),
        }),
    )
    .await?;
    let Applied::Resource(Resource::Node(record)) = outcome else {
        return Err(crypto_error());
    };
    #[cfg(test)]
    if record.cluster.state == NodeState::Joining {
        crash_boundary("consumed");
    }
    let current = cluster_for(store, replicated).await?;
    if !current.authorities().contains(&ca.certificate) {
        return Err(crypto_error());
    }
    let node = current
        .nodes
        .iter()
        .find(|node| node.id == node_id && node.cluster.incarnation == record.cluster.incarnation)
        .ok_or_else(crypto_error)?;
    if node.cluster.identity.enrolment_public_key.as_ref() != Some(&signing_key)
        || node.cluster.state == NodeState::Removed
        || node.cluster.roles.control
    {
        return Err(Failure::Api(ErrorCode::NodeNotActive));
    }
    let subject = SubjectId {
        installation_id,
        node_id,
        incarnation: node.cluster.incarnation,
    };
    let issued = ca.issue(subject, &key, lifetime)?;
    if node.cluster.state == NodeState::Joining {
        let leaf = leaf_der(&issued.certificate)?;
        let fingerprint = ring::digest::digest(&ring::digest::SHA256, &leaf);
        let fingerprint = fingerprint
            .as_ref()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        propose(
            store,
            signal,
            Actor::Node(ca.node),
            Mutation::ActivateNode {
                node: subject.actor(),
                certificate_fingerprint: fingerprint,
                certificate_issuer: ControlCaIssuer {
                    node_id: ca.node.node_id,
                    ca_fingerprint: ca.certificate.fingerprint().to_owned(),
                },
                control_ca: None,
            },
            Some(Operation {
                id: Uuid::new_v4(),
                fingerprint: Fingerprint::of(&leaf),
            }),
        )
        .await?;
        #[cfg(test)]
        crash_boundary("activated");
    }
    Ok(issued)
}

async fn report(
    services: Services<'_>,
    chain: Vec<CertificateDer<'_>>,
    inventory: NodeInventory,
    renew: bool,
    confirmed: Option<Position>,
) -> Result<Option<Issued>, Failure> {
    let Services {
        store,
        ca,
        signal,
        limits,
        lifetime,
        replicated,
        ..
    } = services;
    let current = cluster_for(store, replicated).await?;
    let (leaf, intermediates) = chain.split_first().ok_or_else(crypto_error)?;
    let (subject, key) = current.authenticate(leaf)?;
    limits.member(subject.node_id)?;
    current
        .client_verifier()?
        .verify_client_cert(leaf, intermediates, UnixTime::now())
        .map_err(|_| Failure::Api(ErrorCode::InvalidCredentials))?;
    if !current.authorities().contains(&ca.certificate) {
        return Err(crypto_error());
    }
    if let Some(position) = confirmed.filter(|_| replicated) {
        if let Ok(evidence) = store.committed_trust_evidence(position.into()).await {
            let confirmation = ControlSetConfirmation {
                epoch: evidence.epoch,
                term: position.term,
                index: position.index,
                leader: position.leader,
                voter_sets: evidence.configuration.voter_sets,
            };
            if !current.nodes.iter().any(|node| {
                node.id == subject.node_id
                    && node.cluster.control_set_confirmation.as_ref() == Some(&confirmation)
            }) {
                // A diagnostic confirmation must not block inventory or certificate renewal.
                let _ = propose(
                    store.as_ref(),
                    signal,
                    Actor::Node(subject.actor()),
                    Mutation::ConfirmControlSet {
                        node: subject.actor(),
                        confirmation,
                    },
                    None,
                )
                .await;
            }
        }
    }
    let mutation = if replicated
        && current
            .nodes
            .iter()
            .any(|node| node.id == subject.node_id && !node.cluster.roles.host.is_empty())
    {
        let read = store
            .read(Query {
                actor: Actor::Internal,
                at: now(),
                kind: QueryKind::HostContact {
                    node: subject.actor(),
                },
            })
            .await
            .map_err(|_| Failure::Api(ErrorCode::Unavailable))?
            .map_err(Failure::Api)?;
        let View::HostContact(current) = read.value else {
            return Err(Failure::Api(ErrorCode::Internal));
        };
        Mutation::ObserveHost {
            node: subject.actor(),
            received_at: now(),
            previous_revision: current.map_or(0, |contact| contact.revision),
            inventory,
        }
    } else {
        Mutation::ReportInventory {
            node_id: subject.node_id,
            incarnation: subject.incarnation,
            inventory,
        }
    };
    propose(
        store.as_ref(),
        signal,
        Actor::Node(subject.actor()),
        mutation,
        None,
    )
    .await?;
    if renew {
        let der = STANDARD.decode(key).map_err(|_| crypto_error())?;
        let key = rcgen::SubjectPublicKeyInfo::from_der(&der).map_err(|_| crypto_error())?;
        Ok(Some(ca.issue(subject, &key, lifetime)?))
    } else {
        Ok(None)
    }
}

#[cfg(test)]
#[path = "recovery_tests.rs"]
mod recovery_tests;

#[cfg(test)]
#[path = "renewal_tests.rs"]
pub(super) mod renewal_tests;

#[cfg(test)]
#[path = "renewal_replication_tests.rs"]
mod renewal_replication_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::node_enrolment::member::{connect, exchange};

    /// The real client against control endpoints that cannot answer: a
    /// dropped path (bound, never accepting, so TCP completes and TLS never
    /// does) and a refused one are unreachable, which a host's reads treat
    /// as in transit. Only a completed TCP connection whose handshake fails
    /// still points at the trust bundle.
    #[tokio::test]
    async fn an_unreachable_control_is_a_network_failure_not_an_untrusted_one() {
        let actor = NodeActor {
            node_id: Uuid::from_u128(91),
            incarnation: 1,
        };
        let authority = Authority::generate(actor, Uuid::from_u128(92)).unwrap();
        let roots = [authority.certificate.clone()];
        let silent = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let refused = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .unwrap()
            .local_addr()
            .unwrap();
        let garbage = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let garbage_address = garbage.local_addr().unwrap();
        let answering = tokio::spawn(async move {
            while let Ok((mut stream, _)) = garbage.accept().await {
                let _ = tokio::io::AsyncWriteExt::write_all(
                    &mut stream,
                    b"HTTP/1.0 400 Bad Request\r\n\r\n",
                )
                .await;
            }
        });
        for (endpoints, condition) in [
            (vec![silent.local_addr().unwrap()], "control_tls_incomplete"),
            (vec![refused], "control_endpoint_unreachable"),
            (
                vec![refused, silent.local_addr().unwrap()],
                "control_tls_incomplete",
            ),
        ] {
            let error = super::super::member::connect(&endpoints, &roots, None)
                .await
                .err();
            assert_eq!(
                error
                    .as_ref()
                    .and_then(super::super::member::control_contact_condition),
                Some(condition),
                "{error:?}"
            );
        }
        let error = super::super::member::connect(&[garbage_address], &roots, None)
            .await
            .err();
        assert!(
            error
                .as_ref()
                .and_then(super::super::member::control_contact_condition)
                == Some("control_tls_incomplete"),
            "{error:?}"
        );
        answering.abort();
    }

    #[test]
    fn a_store_cause_is_named_once_per_change_for_each_request_kind() {
        use crate::node_enrolment::mesh::tests::conditions;
        let named = StoreUnavailable::default();
        let (_, logged) = conditions(|| {
            assert!(named.answered(REPORT, Some("writer_busy")));
            assert!(!named.answered(REPORT, Some("writer_busy")));
            // Each request kind keeps its own stretch.
            assert!(named.answered(MESH_PLAN, Some("writer_busy")));
            assert!(named.answered(REPORT, Some("no_leader")));
            // Any other answer ends the stretch, so a recurrence is named.
            assert!(!named.answered(REPORT, None));
            assert!(named.answered(REPORT, Some("no_leader")));
        });
        assert_eq!(
            logged,
            vec![("WARN".to_owned(), STORE_UNAVAILABLE.to_owned()); 4]
        );
    }

    /// A mesh plan whose applied position the store moved past before the
    /// project slices were read is answered `Unavailable` under its own
    /// cause, not as an unclassified store failure. Other local reasons are
    /// named as they are; a store refusal keeps the store's cause.
    #[tokio::test]
    async fn a_moved_mesh_plan_position_is_named() {
        assert!(matches!(
            slices_at_plan_position(Ok(None)),
            Err(Failure::Local(MESH_POSITION_MOVED))
        ));
        assert!(matches!(
            slices_at_plan_position(Ok(Some(Vec::new()))),
            Ok(slices) if slices.is_empty()
        ));
        assert!(matches!(
            slices_at_plan_position(Err(canaveral_domain::StoreError::Unavailable)),
            Err(Failure::Api(ErrorCode::Unavailable))
        ));
        assert_eq!(MESH_POSITION_MOVED, "mesh_plan_position_moved");
        assert_eq!(
            local_cause(&Failure::Local(MESH_POSITION_MOVED)),
            Some("mesh_plan_position_moved")
        );
        assert_eq!(local_cause(&Failure::Network), None);
        assert_eq!(local_cause(&Failure::Api(ErrorCode::Unavailable)), None);

        let directory = tempfile::tempdir().unwrap();
        let (store, _) = fixture(directory.path(), &directory.path().join("store.db")).await;
        let moved: Result<(), Failure> = Err(Failure::Local(MESH_POSITION_MOVED));
        assert_eq!(
            local_mesh_cause(&store, false, &moved).await,
            Some("mesh_plan_position_moved")
        );
        let unavailable: Result<(), Failure> = Err(Failure::Api(ErrorCode::Unavailable));
        assert_eq!(
            local_mesh_cause(&store, false, &unavailable).await,
            Some("unclassified")
        );
        let refused: Result<(), Failure> = Err(Failure::Api(ErrorCode::InvalidCredentials));
        assert_eq!(local_mesh_cause(&store, false, &refused).await, None);
        assert_eq!(local_mesh_cause(&store, false, &Ok(())).await, None);
    }

    /// An entry applied between a mesh plan's snapshot and its project
    /// slices no longer fails the fetch: the snapshot is read again and the
    /// plan issued from it. Only a store that keeps moving through every
    /// retry is answered `mesh_plan_position_moved`, after three reads.
    #[tokio::test]
    async fn a_mesh_plan_is_rebuilt_when_an_entry_lands_between_its_reads() {
        use std::cell::Cell;
        // The store's applied position, and how many entries land just
        // before each slices read.
        let fetch = |moves: u64| async move {
            let applied = Cell::new(10_u64);
            let landing = Cell::new(moves);
            let issued = Cell::new(Vec::new());
            let reads = Cell::new(0);
            let result = at_one_position(
                applied.get(),
                |position| *position,
                || async { Ok::<_, Failure>(applied.get()) },
                |position: &u64| {
                    let mut seen = issued.take();
                    seen.push(*position);
                    issued.set(seen);
                    Ok(*position)
                },
                |position| {
                    reads.set(reads.get() + 1);
                    if landing.get() > 0 {
                        landing.set(landing.get() - 1);
                        applied.set(applied.get() + 1);
                    }
                    let at = applied.get();
                    async move { Ok((position == at).then(Vec::new)) }
                },
                |_, slices| {
                    assert!(slices.is_empty());
                    Ok(())
                },
            )
            .await;
            (result, issued.take(), reads.get())
        };
        assert!(matches!(fetch(0).await, (Ok(10), issued, 1) if issued == [10]));
        // One entry between the reads: the plan is issued again at the new
        // position and the fetch succeeds.
        assert!(matches!(fetch(1).await, (Ok(11), issued, 2) if issued == [10, 11]));
        assert!(matches!(fetch(2).await, (Ok(12), issued, 3) if issued == [10, 11, 12]));
        assert!(matches!(
            fetch(3).await,
            (Err(Failure::Local(MESH_POSITION_MOVED)), issued, 3) if issued == [10, 11, 12]
        ));
    }

    /// This control node's own mesh worker names its unavailable answers
    /// under its own request kind, once per change, as the control port
    /// does for hosts.
    #[test]
    fn the_local_mesh_plan_is_named_apart_from_hosts() {
        use crate::node_enrolment::mesh::tests::conditions;
        let named = StoreUnavailable::default();
        let (_, logged) = conditions(|| {
            assert!(named.answered(MESH_PLAN, Some(MESH_POSITION_MOVED)));
            assert!(named.answered(LOCAL_MESH_PLAN, Some(MESH_POSITION_MOVED)));
            assert!(!named.answered(LOCAL_MESH_PLAN, Some(MESH_POSITION_MOVED)));
            assert!(!named.answered(LOCAL_MESH_PLAN, None));
            assert!(named.answered(LOCAL_MESH_PLAN, Some(MESH_POSITION_MOVED)));
        });
        assert_eq!(
            logged,
            vec![("WARN".to_owned(), STORE_UNAVAILABLE.to_owned()); 3]
        );
    }

    #[tokio::test]
    async fn a_refused_service_clock_is_named_when_the_store_sees_nothing_else() {
        let directory = tempfile::tempdir().unwrap();
        let (store, _) = fixture(directory.path(), &directory.path().join("store.db")).await;
        assert_eq!(store_unavailable_cause(&store, false).await, "unclassified");
        // A store that holds no replicated control state refuses the clock
        // permit a replicated report needs.
        assert_eq!(
            store_unavailable_cause(&store, true).await,
            "clock_unavailable"
        );
    }

    pub(super) async fn enrol_host(
        store: &SqliteStore,
        operator: Actor,
        inventory: &NodeInventory,
        endpoint: SocketAddr,
        trusted: &[PublicControlCa],
        mesh_key: [u8; 32],
        (role, previous): (HostRole, Option<NodeActor>),
    ) -> (KeyPair, Issued) {
        let token = CredentialKind::Join.generate().unwrap();
        let verifier = CredentialKind::Join.verifier(&token).unwrap();
        propose(
            store,
            None,
            operator,
            Mutation::CreateJoinToken {
                id: Uuid::new_v4(),
                verifier,
                ttl_seconds: None,
                name: None,
                roles: Some(NodeRoles {
                    control: false,
                    host: [role].into(),
                }),
            },
            operation(b"create mesh fixture token"),
        )
        .await
        .unwrap();
        let signing = key().unwrap();
        let node_id = previous.map_or_else(Uuid::new_v4, |node| node.node_id);
        let mut connection = connect(&[endpoint], trusted, None).await.unwrap();
        let exporter = connection
            .get_ref()
            .1
            .export_keying_material([0; 32], EXPORTER, None)
            .unwrap();
        let mut request = Request::Enrol {
            installation_id: store.identity().installation_id,
            operation_id: Uuid::new_v4(),
            node_id,
            previous_incarnation: previous.map(|node| node.incarnation),
            name: "Mesh fixture host".into(),
            inventory: inventory.clone(),
            mesh_public_key: STANDARD.encode(mesh_key),
            token,
            csr: STANDARD.encode(csr(&signing, node_id).unwrap()),
            proof: String::new(),
        };
        request.sign(&exporter, &signing).unwrap();
        let (issued, _) = exchange(&mut connection, &request).await.unwrap();
        (signing, issued.unwrap())
    }

    #[tokio::test]
    async fn mesh_plans_follow_committed_rotation_and_removal_over_mtls() {
        use mesh::tests::Machine;
        use std::cell::Cell;
        let directory = tempfile::tempdir().unwrap();
        let (store, operator) = fixture(directory.path(), &directory.path().join("store")).await;
        let authority = control_identity(&store, directory.path(), true, None)
            .await
            .unwrap()
            .unwrap();
        let trusted = [authority.certificate.clone()];
        let (endpoint, stop, task) =
            test_listener(&store, directory.path(), TestPeers::default()).await;
        let inventory = canaverald::inventory(directory.path(), true).await.unwrap();

        async fn fetch(
            endpoint: SocketAddr,
            trusted: &[PublicControlCa],
            key: &KeyPair,
            leaf: &Issued,
            request: mesh::Request,
        ) -> Result<mesh::Plan, Failure> {
            let mut member = connect(&[endpoint], trusted, Some((key, leaf))).await?;
            write_frame(&mut member, &Request::MeshV1 { request }, REQUEST_LIMIT).await?;
            match read_frame(&mut member, mesh::REPLY_BYTES).await? {
                Reply::MeshV1 { plan } => Ok(plan),
                Reply::Rejected { code } => Err(Failure::Api(code)),
                _ => Err(crypto_error()),
            }
        }

        let (a_key, a) = enrol_host(
            &store,
            operator,
            &inventory,
            endpoint,
            &trusted,
            [14; 32],
            (HostRole::Vm, None),
        )
        .await;
        let (b_key, b) = enrol_host(
            &store,
            operator,
            &inventory,
            endpoint,
            &trusted,
            [15; 32],
            (HostRole::Vm, None),
        )
        .await;
        let a_directory = tempfile::tempdir().unwrap();
        let b_directory = tempfile::tempdir().unwrap();
        let clock = Cell::new(Duration::from_secs(3));
        let mut a_mesh = Machine::fresh(a_directory.path(), a.subject, &clock);
        let mut b_mesh = Machine::fresh(b_directory.path(), b.subject, &clock);
        let a_addr = "192.0.2.14:51820".parse().unwrap();
        let b_addr = "192.0.2.15:51820".parse().unwrap();
        let request = a_mesh.request([14; 32], a_addr);
        let mut visitor = connect(&[endpoint], &trusted, None).await.unwrap();
        write_frame(
            &mut visitor,
            &Request::MeshV1 {
                request: request.clone(),
            },
            REQUEST_LIMIT,
        )
        .await
        .unwrap();
        assert!(matches!(
            read_frame(&mut visitor, mesh::REPLY_BYTES).await.unwrap(),
            Reply::Rejected {
                code: ErrorCode::InvalidCredentials
            }
        ));
        let first = tokio::time::timeout(Duration::from_secs(8), async {
            loop {
                match fetch(endpoint, &trusted, &a_key, &a, request.clone()).await {
                    Ok(plan) => break plan,
                    Err(Failure::Network | Failure::Local(_)) => {
                        // The handshake uses the listener's periodically
                        // refreshed membership snapshot.
                        tokio::time::sleep(Duration::from_millis(25)).await;
                    }
                    Err(error) => panic!("mesh admission failed: {error}"),
                }
            }
        })
        .await
        .expect("TLS snapshot did not observe the enrolled hosts");
        b_mesh.request([15; 32], b_addr);
        assert!(b_mesh.receive(first.clone()).is_err());
        a_mesh.receive(first).unwrap();
        assert!(a_mesh.peers().is_empty());
        let reply = fetch(
            endpoint,
            &trusted,
            &b_key,
            &b,
            b_mesh.request([15; 32], b_addr),
        )
        .await
        .unwrap();
        b_mesh.receive(reply).unwrap();

        // Model the snapshot read after publish racing a committed change
        // of enrollment key, while preserving the original TLS identity.
        let current = cluster(&*store).await.unwrap();
        let leaf = leaf_der(&b.certificate).unwrap();
        let (subject, enrolled) = current.authenticate(&leaf).unwrap();
        let mut request = b_mesh.request([15; 32], b_addr);
        request.floor = Some(current.mesh_revision);
        assert!(issue_authenticated_mesh(
            &current,
            subject,
            &enrolled,
            &authority.certificate,
            &request
        )
        .is_ok());
        request.floor = Some(current.mesh_revision + 1);
        assert!(matches!(
            issue_mesh(&current, subject, &request),
            Err(Failure::Api(ErrorCode::Unavailable))
        ));
        request.floor = Some(current.mesh_revision);
        let mut changed = cluster(&*store).await.unwrap();
        let current_node = changed
            .nodes
            .iter_mut()
            .find(|node| node.id == subject.node_id)
            .unwrap();
        current_node.cluster.identity.enrolment_public_key = Some(public_key(&key().unwrap()));
        assert!(matches!(
            issue_authenticated_mesh(
                &changed,
                subject,
                &enrolled,
                &authority.certificate,
                &request
            ),
            Err(Failure::Api(ErrorCode::InvalidCredentials))
        ));
        assert!(issue_mesh(&changed, subject, &request).is_ok());
        changed
            .nodes
            .iter_mut()
            .find(|node| node.id == subject.node_id)
            .unwrap()
            .cluster
            .state = NodeState::Removed;
        assert!(matches!(
            publish_mesh(&store, false, None, changed, subject, &request).await,
            Err(Failure::Api(ErrorCode::InvalidCredentials))
        ));

        let reply = fetch(
            endpoint,
            &trusted,
            &a_key,
            &a,
            a_mesh.request([14; 32], a_addr),
        )
        .await
        .unwrap();
        a_mesh.receive(reply).unwrap();
        assert_eq!(a_mesh.peers(), [b.subject.node_id].into());
        assert_eq!(b_mesh.peers(), [a.subject.node_id].into());
        assert!(a_mesh.packet(b.subject.node_id, [15; 32], 1));
        assert!(b_mesh.packet(a.subject.node_id, [14; 32], 1));

        let mut rotation = a_mesh.request([16; 32], a_addr);
        rotation.previous_public = Some([14; 32]);
        let plan = fetch(endpoint, &trusted, &a_key, &a, rotation)
            .await
            .unwrap();
        a_mesh.receive(plan).unwrap();
        assert!(fetch(
            endpoint,
            &trusted,
            &a_key,
            &a,
            a_mesh.request([14; 32], a_addr)
        )
        .await
        .is_err());
        let plan = fetch(
            endpoint,
            &trusted,
            &b_key,
            &b,
            b_mesh.request([15; 32], b_addr),
        )
        .await
        .unwrap();
        b_mesh.receive(plan).unwrap();
        assert!(!b_mesh.packet(a.subject.node_id, [14; 32], 1));
        assert!(b_mesh.packet(a.subject.node_id, [16; 32], 1));

        clock.set(Duration::from_secs(23));
        assert!(!b_mesh.packet(a.subject.node_id, [16; 32], 1));
        let mut connection = connect(&[endpoint], &trusted, Some((&b_key, &b)))
            .await
            .unwrap();
        exchange(
            &mut connection,
            &Request::Report {
                inventory,
                renew: false,
                confirmed: None,
            },
        )
        .await
        .unwrap();
        let version = cluster(&*store)
            .await
            .unwrap()
            .nodes
            .into_iter()
            .find(|node| node.id == a.subject.node_id)
            .unwrap()
            .version;
        let removed = store
            .propose(Command::V2(CommandV2 {
                actor: operator,
                at: now(),
                operation: operation(b"remove mesh fixture host"),
                if_match: Some(version),
                mutation: Mutation::RemoveNode {
                    node: a.subject.actor(),
                    force: false,
                },
            }))
            .await
            .unwrap();
        assert!(matches!(removed, Outcome::V1(Applied::Empty)));
        let plan = fetch(
            endpoint,
            &trusted,
            &b_key,
            &b,
            b_mesh.request([15; 32], b_addr),
        )
        .await
        .unwrap();
        b_mesh.receive(plan).unwrap();
        assert!(b_mesh.peers().is_empty());
        assert!(!b_mesh.packet(a.subject.node_id, [16; 32], 1));
        assert!(fetch(
            endpoint,
            &trusted,
            &a_key,
            &a,
            a_mesh.request([16; 32], a_addr)
        )
        .await
        .is_err());
        let _ = stop.send(());
        task.await.unwrap();
        Arc::try_unwrap(store)
            .ok()
            .unwrap()
            .shutdown()
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn only_a_recent_unexpired_attestation_skips_the_mesh_write() {
        let limits = Admission::default();
        let node = |id| NodeActor {
            node_id: Uuid::from_u128(id),
            incarnation: 1,
        };
        let observed = PlacementTime {
            boot: Uuid::from_u128(7),
            elapsed_nanos: 100,
        };
        let grant = MeshPlacementAdmission {
            node: node(1),
            controller: node(2),
            identity_revision: 3,
            expires_at: 15,
            observed,
        };
        assert!(!limits.recent_placement_attestation(grant, 10));
        let writes = std::cell::Cell::new(0);
        let commit = |result| {
            let writes = &writes;
            async move {
                writes.set(writes.get() + 1);
                result
            }
        };
        assert!(limits
            .attest_placement(grant, 10, commit(Err(Failure::Network)))
            .await
            .is_err());
        assert!(!limits.recent_placement_attestation(grant, 10));
        limits
            .attest_placement(grant, 10, commit(Ok(Applied::Empty)))
            .await
            .unwrap();
        limits
            .attest_placement(grant, 14, commit(Ok(Applied::Empty)))
            .await
            .unwrap();
        assert_eq!(writes.get(), 2);
        assert!(limits.recent_placement_attestation(grant, 14));
        assert!(!limits.recent_placement_attestation(grant, 15));
        for (elapsed, recent) in [(99, false), (2_500_000_099, true), (2_500_000_100, false)] {
            let candidate = MeshPlacementAdmission {
                observed: PlacementTime {
                    elapsed_nanos: elapsed,
                    ..observed
                },
                ..grant
            };
            assert_eq!(limits.recent_placement_attestation(candidate, 10), recent);
        }
        for changed in [
            MeshPlacementAdmission {
                node: NodeActor {
                    incarnation: 2,
                    ..grant.node
                },
                ..grant
            },
            MeshPlacementAdmission {
                controller: node(3),
                ..grant
            },
            MeshPlacementAdmission {
                identity_revision: 4,
                ..grant
            },
            MeshPlacementAdmission {
                observed: PlacementTime {
                    boot: Uuid::from_u128(8),
                    ..observed
                },
                ..grant
            },
        ] {
            assert!(!limits.recent_placement_attestation(changed, 10));
        }
    }

    /// After a host proves its replica absent, as on an executor restart,
    /// control hands the old permit back for cleanup and offers the new one
    /// in the same pass: the replacement no longer waits for the next 2 s
    /// scan. One pass is what the reconciler runs on one tick.
    #[tokio::test]
    async fn a_cleanup_offer_and_its_start_offer_land_in_one_pass() {
        use crate::node_enrolment::member::{contact_placement, MemberState};
        use crate::remote_placement::{submit, PlacementReconciler};

        let directory = tempfile::tempdir().unwrap();
        let db = directory.path().join("store");
        let (store, operator) = fixture(directory.path(), &db).await;
        let authority = control_identity(&store, directory.path(), true, None)
            .await
            .unwrap()
            .unwrap();
        let controller = authority.node;
        let trusted = [authority.certificate.clone()];
        let (endpoint, stop, _listener) =
            test_listener(&store, directory.path(), TestPeers::default()).await;
        let mut inventory = canaverald::inventory(directory.path(), true).await.unwrap();
        inventory.platform = HostPlatform::Linux;
        inventory.architecture = "aarch64".into();
        let project = ProjectScope {
            organisation_id: Uuid::new_v4(),
            project_id: Uuid::new_v4(),
        };
        let object = Object {
            collection: Collection::Permanent {
                project,
                resource_kind: PermanentKind::Service,
            },
            id: Uuid::new_v4(),
        };
        let image_id = Uuid::new_v4();
        let resources = Resources {
            cpu_millicores: 1,
            memory_bytes: 4096,
            disk_bytes: 0,
            gpu_memory_bytes: 0,
        };
        let spec = PermanentSpec {
            schema_version: 1,
            name: "one-pass".into(),
            workload: PermanentConfig::Service(ServiceSpec {
                architecture: "aarch64".into(),
                replicas: 1,
                containers: vec![ServiceContainer {
                    name: "web".into(),
                    image: ImageRef { id: image_id },
                    resources,
                    ports: vec![],
                    health_check: None,
                    restart_policy: RestartPolicy::Always,
                    volumes: vec![],
                    secrets: vec![],
                    command: None,
                    args: None,
                }],
            }),
        };
        for (command, label) in [
            (
                Mutation::CreateOrganisation {
                    organisation_id: project.organisation_id,
                    name: "Fixture organisation".into(),
                    first_owner_id: Uuid::new_v4(),
                    setup: None,
                },
                "organisation",
            ),
            (
                Mutation::CreateProject {
                    project,
                    name: "Fixture project".into(),
                    first_owner_id: Uuid::new_v4(),
                },
                "project",
            ),
            (
                Mutation::CreatePermanent {
                    object,
                    spec: Box::new(spec),
                    manager: PermanentManager::Direct,
                },
                "service",
            ),
        ] {
            assert!(matches!(
                propose(
                    store.as_ref(),
                    None,
                    operator,
                    command,
                    operation(label.as_bytes())
                )
                .await
                .unwrap(),
                Applied::Resource(_)
            ));
        }
        let (signing, certificate) = enrol_host(
            &store,
            operator,
            &inventory,
            endpoint,
            &trusted,
            [31; 32],
            (HostRole::Container, None),
        )
        .await;
        let subject = certificate.subject;
        let current = cluster(&*store).await.unwrap();
        let version = current
            .nodes
            .iter()
            .find(|node| node.id == subject.node_id)
            .unwrap()
            .version;
        assert!(matches!(
            store
                .propose(Command::V2(CommandV2 {
                    actor: operator,
                    at: now(),
                    if_match: Some(version),
                    operation: operation(subject.node_id.as_bytes()),
                    mutation: Mutation::ConfigureNode {
                        node: subject.actor(),
                        name: None,
                        roles: None,
                        budgets: Some(NodeBudgets {
                            permanent: resources,
                            ..NodeBudgets::default()
                        }),
                        tenancy: Some(NodeTenancy::Dedicated {
                            organisation_id: project.organisation_id
                        }),
                    },
                }))
                .await
                .unwrap(),
            Outcome::V1(Applied::Resource(_))
        ));
        let current = cluster(&*store).await.unwrap();
        publish_mesh(
            &store,
            false,
            None,
            current,
            subject,
            &mesh::Request {
                nonce: Uuid::new_v4(),
                public_key: [31; 32],
                endpoint: SocketAddr::from(([192, 0, 2, 31], 51820)),
                publish_new_key: true,
                previous_public: None,
                floor: None,
                applied: None,
            },
        )
        .await
        .unwrap();
        let (probe, mut probes) = mesh::probe_channel();
        let probe_task = tokio::spawn(async move {
            while let Some((_, response)) = probes.recv().await {
                let _ = response.send(Some(15_000));
            }
        });
        let state = MemberState::placement_fixture(endpoint, trusted[0].clone(), certificate);
        let poll = || async {
            match contact_placement(
                &state,
                &signing,
                placement::Request::Poll {
                    nonce: Uuid::new_v4(),
                    after: None,
                },
                probe.clone(),
            )
            .await
            {
                Ok(placement::Reply::Dispatch { dispatch, .. }) => Ok(dispatch),
                Ok(_) => panic!("unexpected placement reply"),
                Err(error) => Err(error),
            }
        };
        tokio::time::timeout(Duration::from_secs(8), async {
            while !matches!(poll().await, Ok(None)) {
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .expect("control did not observe the host");
        let blob = RegistryBlob {
            digest: format!("sha256:{}", "cd".repeat(32)),
            size: 900,
            media_type: "application/vnd.oci.image.manifest.v1+json".into(),
        };
        submit(
            &store,
            false,
            controller,
            RemotePlacement::ResolveImages {
                object,
                generation: 1,
                images: Some(
                    [(
                        image_id,
                        RegistryImageDescriptor {
                            name: RegistryRepository {
                                registry: "registry.example".into(),
                                repository: "fixture/one-pass".into(),
                            },
                            root: blob.clone(),
                            manifest: blob,
                            platform: RegistryPlatform::Arm64,
                        },
                    )]
                    .into(),
                ),
            },
            None,
        )
        .await
        .unwrap();
        // A pass is what one 2 s tick runs: steps until the cursor has
        // walked every service.
        let mut reconciler = PlacementReconciler::new(controller);
        macro_rules! pass {
            () => {
                for _ in 0..64 {
                    if !reconciler.step(&store, false, None, None).await.unwrap() {
                        break;
                    }
                }
            };
        }
        // Reserving and offering the first permit take a pass each.
        pass!();
        pass!();
        let first = poll().await.unwrap().expect("first permit offered");
        let work = first.work;
        for (sequence, result) in [
            (1, RemoteResult::Accepted),
            (2, RemoteResult::Started),
            (3, RemoteResult::Unknown),
            (4, RemoteResult::Absent),
        ] {
            contact_placement(
                &state,
                &signing,
                placement::Request::Report {
                    nonce: Uuid::new_v4(),
                    progress: RemoteProgress {
                        work,
                        sequence,
                        result,
                    },
                },
                probe.clone(),
            )
            .await
            .unwrap();
        }
        pass!();
        let replacement = poll()
            .await
            .unwrap()
            .expect("replacement offered in the same pass");
        assert_ne!(replacement.work.permit.id, work.permit.id);
        assert!(replacement.progress.is_none());
        let _ = stop.send(());
        probe_task.abort();
    }

    #[tokio::test]
    async fn two_hosts_pull_durable_service_placement_over_mtls() {
        remote_placement_fixture(false).await;
    }

    #[tokio::test]
    async fn registry_lookup_does_not_delay_placement_or_cleanup() {
        remote_placement_fixture(true).await;
    }

    async fn remote_placement_fixture(registry_test: bool) {
        use crate::node_enrolment::member::{contact_placement, MemberState};
        use crate::remote_placement::{boot_time, submit, PlacementReconciler};
        use std::cell::Cell;

        let directory = tempfile::tempdir().unwrap();
        let db = directory.path().join("store");
        let (store, operator) = fixture(directory.path(), &db).await;
        let authority = control_identity(&store, directory.path(), true, None)
            .await
            .unwrap()
            .unwrap();
        let controller = authority.node;
        let trusted = [authority.certificate.clone()];
        let (endpoint, stop, listener) =
            test_listener(&store, directory.path(), TestPeers::default()).await;
        let mut inventory = canaverald::inventory(directory.path(), true).await.unwrap();
        inventory.platform = HostPlatform::Linux;
        inventory.architecture = "aarch64".into();

        let project = ProjectScope {
            organisation_id: Uuid::new_v4(),
            project_id: Uuid::new_v4(),
        };
        let object = Object {
            collection: Collection::Permanent {
                project,
                resource_kind: PermanentKind::Service,
            },
            id: Uuid::from_u128(3),
        };
        let image_id = Uuid::new_v4();
        let resources = Resources {
            cpu_millicores: 1,
            memory_bytes: 4096,
            disk_bytes: 0,
            gpu_memory_bytes: 0,
        };
        let spec = PermanentSpec {
            schema_version: 1,
            name: "remote-fixture".into(),
            workload: PermanentConfig::Service(ServiceSpec {
                architecture: "aarch64".into(),
                replicas: 1,
                containers: vec![ServiceContainer {
                    name: "web".into(),
                    image: ImageRef { id: image_id },
                    resources,
                    ports: vec![ServicePort {
                        name: "http".into(),
                        port: 8080,
                    }],
                    health_check: Some(HealthCheck {
                        port: "http".into(),
                        interval_seconds: 1,
                        timeout_seconds: 1,
                        success_threshold: 2,
                        failure_threshold: 1,
                    }),
                    restart_policy: RestartPolicy::Never,
                    volumes: vec![],
                    secrets: vec![],
                    command: None,
                    args: None,
                }],
            }),
        };
        for (command, label) in [
            (
                Mutation::CreateOrganisation {
                    organisation_id: project.organisation_id,
                    name: "Fixture organisation".into(),
                    first_owner_id: Uuid::new_v4(),
                    setup: None,
                },
                "organisation",
            ),
            (
                Mutation::CreateProject {
                    project,
                    name: "Fixture project".into(),
                    first_owner_id: Uuid::new_v4(),
                },
                "project",
            ),
            (
                Mutation::CreatePermanent {
                    object,
                    spec: Box::new(spec.clone()),
                    manager: PermanentManager::Direct,
                },
                "service",
            ),
        ] {
            // The registry regression creates its own two services.
            if registry_test && label == "service" {
                continue;
            }
            assert!(
                matches!(
                    propose(
                        store.as_ref(),
                        None,
                        operator,
                        command,
                        operation(label.as_bytes())
                    )
                    .await
                    .unwrap_or_else(|error| panic!("{label}: {error}")),
                    Applied::Resource(_)
                ),
                "{label}"
            );
        }
        let mut hosts = Vec::new();
        for (octet, private) in [(21, [21; 32]), (22, [22; 32])] {
            let (signing, certificate) = enrol_host(
                &store,
                operator,
                &inventory,
                endpoint,
                &trusted,
                private,
                (HostRole::Container, None),
            )
            .await;
            let subject = certificate.subject;
            let current = cluster(&*store).await.unwrap();
            let version = current
                .nodes
                .iter()
                .find(|node| node.id == subject.node_id)
                .unwrap()
                .version;
            assert!(matches!(
                store
                    .propose(Command::V2(CommandV2 {
                        actor: operator,
                        at: now(),
                        if_match: Some(version),
                        operation: operation(subject.node_id.as_bytes()),
                        mutation: Mutation::ConfigureNode {
                            node: subject.actor(),
                            name: None,
                            roles: None,
                            budgets: Some(NodeBudgets {
                                permanent: resources,
                                ..NodeBudgets::default()
                            }),
                            tenancy: Some(NodeTenancy::Dedicated {
                                organisation_id: project.organisation_id
                            }),
                        },
                    }))
                    .await
                    .unwrap(),
                Outcome::V1(Applied::Resource(_))
            ));
            let current = cluster(&*store).await.unwrap();
            publish_mesh(
                &store,
                false,
                None,
                current,
                subject,
                &mesh::Request {
                    nonce: Uuid::new_v4(),
                    public_key: private,
                    endpoint: SocketAddr::from(([192, 0, 2, octet], 51820)),
                    publish_new_key: true,
                    previous_public: None,
                    floor: None,
                    applied: None,
                },
            )
            .await
            .unwrap();
            hosts.push((signing, certificate));
        }
        hosts.sort_by_key(|(_, certificate)| certificate.subject.node_id);
        let blob = RegistryBlob {
            digest: format!("sha256:{}", "bc".repeat(32)),
            size: 900,
            media_type: "application/vnd.oci.image.manifest.v1+json".into(),
        };
        let images: ServiceImages = [(
            image_id,
            RegistryImageDescriptor {
                name: RegistryRepository {
                    registry: "registry.example".into(),
                    repository: "fixture/hello".into(),
                },
                root: blob.clone(),
                manifest: blob,
                platform: RegistryPlatform::Arm64,
            },
        )]
        .into();
        if registry_test {
            let _ = stop.send(());
            listener.await.unwrap();
            let time = boot_time().unwrap();
            let expires_at = placement::committed_clock(&store).await.unwrap() + 5;
            let nodes = cluster(store.as_ref()).await.unwrap().nodes;
            for (_, host) in &hosts {
                let node = host.subject.actor();
                let identity_revision = nodes
                    .iter()
                    .find(|row| row.id == node.node_id)
                    .unwrap()
                    .cluster
                    .identity
                    .revision;
                crate::remote_placement::submit_at(
                    &store,
                    false,
                    controller,
                    RemotePlacement::AttestMesh {
                        node,
                        identity_revision,
                        expires_at,
                        observed: time,
                    },
                    None,
                    time,
                )
                .await
                .unwrap();
            }
            tokio::time::timeout(
                Duration::from_secs(30),
                registry_lookup_isolated_from_reconciliation(
                    &store,
                    operator,
                    PlacementReconciler::new_at(controller, time),
                    controller,
                    object,
                    spec,
                    &images,
                ),
            )
            .await
            .expect("registry lookup stalled unrelated reconciliation");
            Arc::try_unwrap(store)
                .ok()
                .unwrap()
                .shutdown()
                .await
                .unwrap();
            return;
        }
        let [(first_key, first), (second_key, second)] = hosts.as_slice() else {
            unreachable!()
        };
        let (probe, mut probes) = mesh::probe_channel();
        let probe_task = tokio::spawn(async move {
            while let Some((target, response)) = probes.recv().await {
                assert_eq!(target, controller.node_id);
                let _ = response.send(Some(15_000));
            }
        });
        let poll = || placement::Request::Poll {
            nonce: Uuid::new_v4(),
            after: None,
        };
        for (signing, certificate) in &hosts {
            let state =
                MemberState::placement_fixture(endpoint, trusted[0].clone(), certificate.clone());
            tokio::time::timeout(Duration::from_secs(8), async {
                loop {
                    match contact_placement(&state, signing, poll(), probe.clone()).await {
                        Ok(placement::Reply::Dispatch { dispatch: None, .. }) => break,
                        Err(Failure::Network | Failure::Local(_)) => {
                            tokio::time::sleep(Duration::from_millis(25)).await
                        }
                        _ => panic!("unexpected initial dispatch"),
                    }
                }
            })
            .await
            .expect("TLS snapshot did not observe host");
        }
        let mut reconciler = PlacementReconciler::new(controller);
        assert!(reconciler.step(&store, false, None, None).await.unwrap());
        let reply = store
            .read(Query {
                actor: Actor::Node(controller),
                at: 0,
                kind: QueryKind::PermanentExecution { object, replica: 0 },
            })
            .await
            .unwrap()
            .unwrap();
        assert!(
            matches!(reply.value, View::PermanentExecution(view) if view.permit.is_none()
            && view.resource.conditions.iter().any(|entry| entry.reason == "registry_resolution_unconfirmed"))
        );
        submit(
            &store,
            false,
            controller,
            RemotePlacement::ResolveImages {
                object,
                generation: 1,
                images: Some(images.clone()),
            },
            None,
        )
        .await
        .unwrap();
        for _ in 0..4 {
            reconciler.step(&store, false, None, None).await.unwrap();
        }
        let state = MemberState::placement_fixture(endpoint, trusted[0].clone(), first.clone());
        let Ok(placement::Reply::Dispatch {
            dispatch: Some(dispatch),
            ..
        }) = contact_placement(&state, first_key, poll(), probe.clone()).await
        else {
            panic!("host lost its offer");
        };
        assert_eq!(dispatch.images, images);
        assert_eq!(dispatch.work.node(), first.subject.actor());
        let other = MemberState::placement_fixture(endpoint, trusted[0].clone(), second.clone());
        assert!(matches!(
            contact_placement(&other, second_key, poll(), probe.clone()).await,
            Ok(placement::Reply::Dispatch { dispatch: None, .. })
        ));
        assert!(matches!(
            contact_placement(
                &other,
                second_key,
                placement::Request::Report {
                    nonce: Uuid::new_v4(),
                    progress: RemoteProgress {
                        work: dispatch.work,
                        sequence: 1,
                        result: RemoteResult::Accepted
                    },
                },
                probe.clone()
            )
            .await,
            Err(Failure::Api(ErrorCode::PermanentReportAuthority))
        ));

        let (store, endpoint, stop, listener) = restart_test_control(
            store,
            directory.path(),
            &db,
            stop,
            listener,
            TestPeers::default(),
        )
        .await;
        let state = MemberState::placement_fixture(endpoint, trusted[0].clone(), first.clone());
        let path = tempfile::tempdir().unwrap();
        let mut host = placement::Member::open(path.path(), first.subject).unwrap();
        let executor =
            super::super::executor::Queue::test_queue(path.path().join("queue"), first.subject);
        let lose_ack = Cell::new(true);
        let mut turn = |request, probe| {
            let state = &state;
            let lose_ack = &lose_ack;
            async move {
                let response = contact_placement(state, first_key, request, probe).await?;
                if matches!(response, placement::Reply::Reported { .. }) && lose_ack.replace(false)
                {
                    return Err(Failure::Network);
                }
                Ok(response)
            }
        };
        assert!(matches!(
            host.pass(&probe, Some(&executor), &mut turn).await,
            Err(Failure::Network)
        ));
        assert!(!lose_ack.get());
        assert!(executor.intent(&dispatch).unwrap().is_none());
        let mut host = placement::Member::open(path.path(), first.subject).unwrap();
        host.pass(&probe, Some(&executor), &mut turn).await.unwrap();
        let mut host = placement::Member::open(path.path(), first.subject).unwrap();
        host.pass(&probe, Some(&executor), &mut turn).await.unwrap();
        let intent = executor
            .intent(&dispatch)
            .unwrap()
            .expect("durable handoff");
        let current_progress = || async {
            let response = contact_placement(&state, first_key, poll(), probe.clone())
                .await
                .unwrap();
            let placement::Reply::Dispatch {
                dispatch: Some(dispatch),
                ..
            } = response
            else {
                panic!("control lost the execution");
            };
            dispatch.progress.expect("committed progress")
        };
        assert_eq!(current_progress().await.result, RemoteResult::Unknown);
        executor.record_test_observation(&dispatch, None);
        host.pass(&probe, Some(&executor), &mut turn).await.unwrap();
        host.pass(&probe, Some(&executor), &mut turn).await.unwrap();
        assert_eq!(executor.intent(&dispatch).unwrap().unwrap(), intent);

        let snapshot = store
            .read(Query {
                actor: Actor::Node(first.subject.actor()),
                at: 0,
                kind: QueryKind::RemoteDispatch {
                    after: None,
                    controller,
                    time: boot_time().unwrap(),
                    enrolment_key: public_key(first_key),
                },
            })
            .await
            .unwrap()
            .unwrap();
        assert!(
            matches!(snapshot.value, View::RemoteDispatch { dispatch: Some(current), .. } if current.images == images
            && current.progress.is_some_and(|p| p.work == dispatch.work && p.result == RemoteResult::Started))
        );

        let endpoints = |object, consumer| placement::Request::ServiceEndpoints {
            nonce: Uuid::new_v4(),
            consumer,
            object,
            after: None,
        };
        let sample = |sequence| ServiceProbeReport {
            version: 1,
            container: 0,
            sequence,
            passed: true,
        };
        let started = current_progress().await;
        assert!(matches!(
            contact_placement(
                &state,
                first_key,
                placement::Request::Report {
                    nonce: Uuid::new_v4(),
                    progress: RemoteProgress {
                        sequence: started.sequence + 1,
                        result: RemoteResult::Probe {
                            sample: ServiceProbeReport {
                                container: 1,
                                ..sample(1)
                            },
                        },
                        ..started
                    },
                },
                probe.clone(),
            )
            .await,
            Err(Failure::Api(ErrorCode::InvalidRequest))
        ));
        assert_eq!(current_progress().await, started);
        for sequence in 1..=2 {
            let clock = placement::committed_clock(&store).await.unwrap();
            assert!(matches!(
                store
                    .propose(Command::V2(CommandV2 {
                        actor: Actor::Internal,
                        at: 0,
                        if_match: None,
                        operation: None,
                        mutation: Mutation::AdvanceClock {
                            expected_at: clock,
                            elapsed_seconds: 1
                        },
                    }))
                    .await
                    .unwrap(),
                Outcome::V1(Applied::Empty)
            ));
            executor.record_test_observation(&dispatch, Some(sample(sequence)));
            for _ in 0..3 {
                host.pass(&probe, Some(&executor), &mut turn).await.unwrap();
            }
            assert_eq!(
                current_progress().await.result,
                RemoteResult::Probe {
                    sample: sample(sequence)
                }
            );
            let page = contact_placement(
                &state,
                first_key,
                endpoints(object, dispatch.work),
                probe.clone(),
            )
            .await
            .unwrap();
            assert!(matches!(page, placement::Reply::Endpoints { page, .. }
                if page.items.len() == usize::try_from(sequence - 1).unwrap()));
        }
        let readiness = store
            .read(Query {
                actor: Actor::Node(controller),
                at: 0,
                kind: QueryKind::ServiceEndpoints {
                    object,
                    consumer: None,
                    after: None,
                    limit: 1,
                },
            })
            .await
            .unwrap()
            .unwrap();
        assert!(
            matches!(readiness.value, View::ServiceEndpoints(page) if page.items.len() == 1
            && page.items[0].execution == dispatch.work && page.items[0].port == 8080)
        );

        let other = MemberState::placement_fixture(endpoint, trusted[0].clone(), second.clone());
        assert!(matches!(
            contact_placement(
                &other,
                second_key,
                endpoints(object, dispatch.work),
                probe.clone()
            )
            .await,
            Err(Failure::Api(ErrorCode::PermanentReportAuthority))
        ));
        let mut obsolete = dispatch.work;
        obsolete.permit.reservation_revision = None;
        assert!(matches!(
            contact_placement(
                &state,
                first_key,
                endpoints(object, obsolete),
                probe.clone()
            )
            .await,
            Err(Failure::Api(ErrorCode::NotFound))
        ));
        let cross_project = Object {
            collection: Collection::Permanent {
                project: ProjectScope {
                    project_id: Uuid::new_v4(),
                    ..project
                },
                resource_kind: PermanentKind::Service,
            },
            ..object
        };
        assert!(matches!(
            contact_placement(
                &state,
                first_key,
                endpoints(cross_project, dispatch.work),
                probe.clone()
            )
            .await,
            Err(Failure::Api(ErrorCode::PermanentReportAuthority))
        ));

        // Withdraw the idle host and enrol the same node again with a fresh
        // key. Neither incarnation may use the other host's execution permit.
        let retired = second.subject.actor();
        let old_state =
            MemberState::placement_fixture(endpoint, trusted[0].clone(), second.clone());
        let version = cluster(store.as_ref())
            .await
            .unwrap()
            .nodes
            .into_iter()
            .find(|node| node.id == retired.node_id)
            .unwrap()
            .version;
        assert_eq!(
            store
                .propose(Command::V2(CommandV2 {
                    actor: operator,
                    at: now(),
                    if_match: Some(version),
                    operation: operation(b"withdraw idle placement fixture host"),
                    mutation: Mutation::RemoveNode {
                        node: retired,
                        force: false
                    },
                }))
                .await
                .unwrap(),
            Outcome::V1(Applied::Empty)
        );
        assert!(
            contact_placement(&old_state, second_key, poll(), probe.clone())
                .await
                .is_err()
        );
        let (replacement_key, replacement) = enrol_host(
            &store,
            operator,
            &inventory,
            endpoint,
            &trusted,
            [23; 32],
            (HostRole::Container, Some(retired)),
        )
        .await;
        assert_eq!(replacement.subject.node_id, retired.node_id);
        assert_eq!(replacement.subject.incarnation, retired.incarnation + 1);
        assert!(
            contact_placement(&old_state, second_key, poll(), probe.clone())
                .await
                .is_err()
        );
        publish_mesh(
            &store,
            false,
            None,
            cluster(store.as_ref()).await.unwrap(),
            replacement.subject,
            &mesh::Request {
                nonce: Uuid::new_v4(),
                public_key: [23; 32],
                endpoint: "192.0.2.23:51820".parse().unwrap(),
                publish_new_key: true,
                previous_public: None,
                floor: None,
                applied: None,
            },
        )
        .await
        .unwrap();
        let replacement_state =
            MemberState::placement_fixture(endpoint, trusted[0].clone(), replacement);
        tokio::time::timeout(Duration::from_secs(8), async {
            loop {
                match contact_placement(&replacement_state, &replacement_key, poll(), probe.clone())
                    .await
                {
                    Ok(placement::Reply::Dispatch { dispatch: None, .. }) => break,
                    Err(Failure::Network | Failure::Local(_)) => {
                        tokio::time::sleep(Duration::from_millis(25)).await
                    }
                    _ => panic!("replacement received stale placement"),
                }
            }
        })
        .await
        .expect("TLS snapshot did not observe the new incarnation");
        assert!(matches!(
            contact_placement(
                &replacement_state,
                &replacement_key,
                placement::Request::Report {
                    nonce: Uuid::new_v4(),
                    progress: RemoteProgress {
                        work: dispatch.work,
                        sequence: 1,
                        result: RemoteResult::Accepted
                    },
                },
                probe.clone(),
            )
            .await,
            Err(Failure::Api(ErrorCode::PermanentReportAuthority))
        ));

        probe_task.abort();
        let _ = probe_task.await;
        let _ = stop.send(());
        listener.await.unwrap();
        Arc::try_unwrap(store)
            .ok()
            .unwrap()
            .shutdown()
            .await
            .unwrap();
    }

    // Exercise the real durable scan and mutations against the two admitted
    // hosts before the mTLS test uses their capacity for its own service.
    async fn registry_lookup_isolated_from_reconciliation(
        store: &SqliteStore,
        operator: Actor,
        mut planner: crate::remote_placement::PlacementReconciler,
        controller: NodeActor,
        template: Object,
        spec: PermanentSpec,
        images: &ServiceImages,
    ) {
        let slow = Object {
            id: Uuid::from_u128(1),
            ..template
        };
        let other = Object {
            id: Uuid::from_u128(2),
            ..template
        };
        assert!(other.id < template.id);
        let change = |version, mutation| async move {
            let Outcome::V1(applied) = store
                .propose(Command::V2(CommandV2 {
                    actor: operator,
                    at: 0,
                    if_match: version,
                    operation: operation(Uuid::new_v4().as_bytes()),
                    mutation,
                }))
                .await
                .unwrap();
            assert!(matches!(applied, Applied::Resource(_)), "{applied:?}");
        };
        let execution = |object, replica| async move {
            store
                .read(Query {
                    actor: Actor::Node(controller),
                    at: 0,
                    kind: QueryKind::PermanentExecution { object, replica },
                })
                .await
                .unwrap()
                .map(|view| {
                    let View::PermanentExecution(execution) = view.value else {
                        panic!("expected execution view");
                    };
                    execution
                })
        };
        for (object, name, replicas) in [(slow, "slow-registry", 1), (other, "other-registry", 2)] {
            let mut desired = spec.clone();
            desired.name = name.into();
            let PermanentConfig::Service(service) = &mut desired.workload else {
                panic!("expected service spec");
            };
            service.replicas = replicas;
            change(
                None,
                Mutation::CreatePermanent {
                    object,
                    manager: PermanentManager::Direct,
                    spec: Box::new(desired),
                },
            )
            .await;
        }

        // A's reply is driven by the test. The durable store runs on
        // real time so its background I/O does not advance a mock clock.
        let (reply, delayed) = tokio::sync::oneshot::channel();
        let (completed, completion) = tokio::sync::oneshot::channel();
        let mut delayed = Some((delayed, completed));
        let mut resolve = |_, spec: &ServiceSpec| {
            let wait = (spec.replicas == 1).then(|| delayed.take()).flatten();
            let ready = images.clone();
            Some(async move {
                match wait {
                    Some((wait, completed)) => {
                        let result = wait.await.ok();
                        completed.send(()).unwrap();
                        result
                    }
                    None => Some(ready),
                }
            })
        };
        assert!(planner
            .step_with_resolver(store, false, None, &mut resolve)
            .await
            .unwrap());
        let view = store
            .read(Query {
                actor: operator,
                at: 0,
                kind: QueryKind::Get(Subject::Object(slow)),
            })
            .await
            .unwrap()
            .unwrap();
        assert!(
            matches!(view.value, View::Resource(Resource::Permanent(service))
            if service.replica_steps[0].remote_placement == RemotePlacementStep::Pending)
        );
        for _ in 0..16 {
            if execution(other, 0).await.unwrap().permit.is_some()
                && execution(other, 1).await.unwrap().permit.is_some()
            {
                break;
            }
            planner
                .step_with_resolver(store, false, None, &mut resolve)
                .await
                .unwrap();
        }
        let placed = execution(other, 0).await.unwrap();
        let second = execution(other, 1).await.unwrap();
        assert!(
            placed.permit.is_some() && second.permit.is_some(),
            "unrelated placement stalled: conditions={:?}, reservations={:?}",
            placed.resource.conditions,
            [placed.reservation, second.reservation],
        );
        change(
            Some(placed.resource.version),
            Mutation::EditPermanent {
                object: other,
                patch: serde_json::json!({"workload": {"config": {"replicas": 1}}}),
                manager: PermanentManager::Direct,
            },
        )
        .await;
        assert_eq!(execution(other, 0).await.unwrap().retiring_replica, Some(1));
        for _ in 0..16 {
            if execution(other, 0)
                .await
                .unwrap()
                .retiring_replica
                .is_none()
            {
                break;
            }
            planner
                .step_with_resolver(store, false, None, &mut resolve)
                .await
                .unwrap();
        }
        let scaled = execution(other, 0).await.unwrap();
        assert!(scaled.retiring_replica.is_none());
        assert!(scaled.permit.is_some());
        change(
            Some(scaled.resource.version),
            Mutation::DeletePermanent { object: other },
        )
        .await;
        for _ in 0..16 {
            if matches!(execution(other, 0).await, Err(ErrorCode::NotFound)) {
                break;
            }
            planner
                .step_with_resolver(store, false, None, &mut resolve)
                .await
                .unwrap();
        }
        assert!(matches!(
            execution(other, 0).await,
            Err(ErrorCode::NotFound)
        ));
        assert!(!reply.is_closed(), "the slow lookup is still outstanding");

        let previous = execution(slow, 0).await.unwrap().resource;
        change(
            Some(previous.version),
            Mutation::EditPermanent {
                object: slow,
                patch: serde_json::json!({"name": "edited-registry"}),
                manager: PermanentManager::Direct,
            },
        )
        .await;
        let edited = execution(slow, 0).await.unwrap().resource;
        assert_ne!(edited.generation, previous.generation);
        reply.send(images.clone()).unwrap();
        completion.await.unwrap();
        // A completion is recorded even if this step reaches the end of the scan.
        planner
            .step_with_resolver(store, false, None, |_, _| Some(std::future::pending()))
            .await
            .unwrap();
        let current = execution(slow, 0).await.unwrap().resource;
        assert_eq!(
            current.version, edited.version,
            "stale registry reply changed the service"
        );
        change(
            Some(current.version),
            Mutation::DeletePermanent { object: slow },
        )
        .await;
        for _ in 0..16 {
            if matches!(execution(slow, 0).await, Err(ErrorCode::NotFound)) {
                break;
            }
            planner.step(store, false, None, None).await.unwrap();
        }
        assert!(matches!(execution(slow, 0).await, Err(ErrorCode::NotFound)));
    }

    #[test]
    fn legacy_leaf_can_renew_into_matching_dual_identity() {
        let subject = SubjectId {
            installation_id: Uuid::from_u128(101),
            node_id: Uuid::from_u128(102),
            incarnation: 2,
        };
        let authority = Authority::generate(subject.actor(), subject.installation_id).unwrap();
        let enrolled = key().unwrap();
        let mut legacy = leaf_params(600, now()).unwrap();
        legacy.subject_alt_names = vec![SanType::URI(subject.uri().try_into().unwrap())];
        let leaf = legacy
            .signed_by(&enrolled, &authority.issuer().unwrap())
            .unwrap();
        assert_eq!(decode_claim(leaf.der()).unwrap().0, subject);

        let renewed = authority.issue(subject, &enrolled, 600).unwrap();
        let leaf = leaf_der(&renewed.certificate).unwrap();
        let (claim, spki, _) = decode_claim(&leaf).unwrap();
        assert_eq!(claim, subject);
        assert_eq!(spki, public_key(&enrolled));

        let replication = subject.replication_identity();
        let stale = PeerIdentity {
            incarnation: 1,
            ..replication
        };
        legacy.subject_alt_names.extend([
            SanType::URI(stale.certificate_uri().try_into().unwrap()),
            SanType::DnsName(replication.certificate_dns_name().try_into().unwrap()),
        ]);
        let leaf = legacy
            .signed_by(&enrolled, &authority.issuer().unwrap())
            .unwrap();
        assert!(decode_claim(leaf.der()).is_err());
    }

    #[test]
    fn enrolment_admission_limits_prefixes_and_total() {
        let v4 = "192.0.2.1".parse().unwrap();
        let same = "::ffff:192.0.2.2".parse().unwrap();
        let v6 = "2001:db8:0:1::1".parse().unwrap();
        let v6_same = "2001:db8:0:1::2".parse().unwrap();
        for (quota, per_prefix, global) in [(JOIN_QUOTA, 30, 512), (REANCHOR_QUOTA, 64, 256)] {
            let mut limiter = Window::new(quota);
            let start = limiter.start;
            for round in 0..15 {
                let tick = start + quota.duration * round;
                for _ in 0..per_prefix {
                    assert!(limiter.take(v4, tick));
                    assert!(limiter.take(v6, tick));
                }
                assert!(!limiter.take(same, tick));
                assert!(!limiter.take(v6_same, tick));
                for index in 0..(global - 2 * per_prefix) {
                    let prefix = std::net::Ipv6Addr::new(
                        0x2001,
                        0xdb8,
                        1,
                        index.try_into().unwrap(),
                        0,
                        0,
                        0,
                        1,
                    );
                    assert!(limiter.take(prefix.into(), tick));
                }
                // Refusals hold for the rest of each saturated window.
                for fraction in [2, 1] {
                    let during = tick + (quota.duration - Duration::from_millis(1)) / fraction;
                    assert!(!limiter.take("2001:db8:0:2::1".parse().unwrap(), during));
                }
            }
        }
        let mut recovery = Window::new(REANCHOR_QUOTA);
        let start = recovery.start;
        for member in 0..512 {
            let elapsed = Duration::from_secs(member / 64);
            assert!(elapsed < Duration::from_secs(15));
            assert!(recovery.take(v4, start + elapsed));
        }
    }

    #[test]
    fn member_budgets_are_independent_of_join_prefixes_and_other_nodes() {
        let mut joins = Window::new(JOIN_QUOTA);
        let mut recovery = Window::new(REANCHOR_QUOTA);
        let prefix = "192.0.2.1".parse().unwrap();
        let mut members = MemberWindow::default();
        let start = members.start;
        // The entire /24 reports at every target heartbeat while both visitor
        // budgets and the noisiest member's individual budget stay saturated.
        for round in 0..12 {
            let tick = start + MIN_HEARTBEAT * round;
            for (window, quota) in [(&mut joins, JOIN_QUOTA), (&mut recovery, REANCHOR_QUOTA)] {
                while window.total < quota.per_prefix
                    || tick.duration_since(window.start) >= quota.duration
                {
                    assert!(window.take(prefix, tick));
                }
                assert!(!window.take(prefix, tick));
            }
            for _ in 0..8 {
                assert!(members.take(Uuid::from_u128(1), tick));
            }
            assert!(!members.take(Uuid::from_u128(1), tick + MIN_HEARTBEAT / 2));
            for node in 2..=254 {
                assert!(members.take(Uuid::from_u128(node), tick));
            }
        }
    }

    #[test]
    fn renewal_budget_covers_a_full_host_and_is_separate_from_reads_and_reports() {
        let limits = Admission::default();
        let node = Uuid::from_u128(1);
        for window in [&limits.members, &limits.endpoints, &limits.placement] {
            let count = window.lock().unwrap().limit;
            for _ in 0..count {
                assert!(Admission::node_request(window, node).is_ok());
            }
            assert!(matches!(
                Admission::node_request(window, node),
                Err(Failure::Api(ErrorCode::RateLimited))
            ));
        }
        // Every execution can probe and submit twice inside the same window.
        for _ in 0..36 {
            assert!(limits.renewal(node).is_ok());
        }
        assert!(matches!(
            limits.renewal(node),
            Err(Failure::Api(ErrorCode::RateLimited))
        ));
        assert!(limits.renewal(Uuid::from_u128(2)).is_ok());
    }

    #[test]
    fn checkpoint_budget_leaves_room_for_reports() {
        let limits = Admission::default();
        let node = Uuid::from_u128(1);
        for _ in 0..16 {
            assert!(limits.checkpoint(node).is_ok());
        }
        assert!(matches!(
            limits.checkpoint(node),
            Err(Failure::Api(ErrorCode::RateLimited))
        ));
        assert!(limits.checkpoint(Uuid::from_u128(2)).is_ok());
        assert!(limits.member(node).is_ok());
    }

    #[test]
    fn handshake_prefix_slots_are_bounded_and_released() {
        let pool = Arc::new(HandshakePrefixes::default());
        let prefix = Prefix::of("192.0.2.1".parse().unwrap());
        for _ in 0..15 {
            let mut slots: Vec<_> = (0..4).map(|_| pool.try_acquire(prefix).unwrap()).collect();
            assert!(pool
                .try_acquire(Prefix::of("::ffff:192.0.2.2".parse().unwrap()))
                .is_none());
            assert!(pool
                .try_acquire(Prefix::of("198.51.100.1".parse().unwrap()))
                .is_some());
            slots.pop();
            assert!(pool.try_acquire(prefix).is_some());
            drop(slots);
            assert!(pool.0.lock().unwrap().is_empty());
        }
    }

    #[tokio::test]
    async fn listener_handshake_pool_holds_32_permits() {
        let directory = tempfile::tempdir().unwrap();
        let store = Arc::new(
            SqliteStore::create(
                directory.path().join("store.sqlite3"),
                canaveral_store::OpenOptions::default(),
            )
            .await
            .unwrap(),
        );
        let (sender, receiver) = tokio::sync::oneshot::channel();
        let (stop, listen_stop) = tokio::sync::watch::channel(());
        let listener = Listener {
            test_handshake_pool: Some(sender),
            ..Listener::new(None)
        };
        let check = async {
            let pool = receiver.await.unwrap();
            let slots: Vec<_> = (0..32).map(|_| pool.try_acquire().unwrap()).collect();
            assert!(matches!(
                pool.try_acquire(),
                Err(tokio::sync::TryAcquireError::NoPermits)
            ));
            drop(slots);
            stop.send(()).unwrap();
        };
        tokio::time::timeout(DEADLINE, async {
            tokio::join!(
                check,
                listen(
                    listener,
                    Arc::clone(&store),
                    directory.path(),
                    false,
                    600,
                    None,
                    listen_stop
                )
            );
        })
        .await
        .unwrap();
        Arc::try_unwrap(store)
            .ok()
            .unwrap()
            .shutdown()
            .await
            .unwrap();
    }

    fn visitor_config(authorities: &[PublicControlCa]) -> Arc<rustls::ClientConfig> {
        Arc::new(
            rustls::ClientConfig::builder_with_provider(provider())
                .with_protocol_versions(&[&rustls::version::TLS13])
                .unwrap()
                .with_root_certificates(roots(authorities).unwrap())
                .with_no_client_auth(),
        )
    }

    async fn connect_test_prefix(
        endpoint: SocketAddr,
        peers: &TestPeers,
        prefix: &str,
    ) -> TcpStream {
        let socket = tokio::net::TcpSocket::new_v4().unwrap();
        socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let source = socket.local_addr().unwrap();
        // Keep all traffic on loopback. Assign the source prefix at accept.
        peers.lock().unwrap().insert(
            source,
            SocketAddr::new(prefix.parse().unwrap(), source.port()),
        );
        socket.connect(endpoint).await.unwrap()
    }

    async fn send_client_hello(
        stream: &mut TcpStream,
        config: Arc<rustls::ClientConfig>,
    ) -> std::io::Result<()> {
        let mut hello = Vec::new();
        rustls::ClientConnection::new(config, SERVER_NAME.try_into().unwrap())
            .unwrap()
            .write_tls(&mut hello)
            .unwrap();
        stream.write_all(&hello).await
    }

    async fn assert_reports_during_sustained_handshake_flood(
        endpoint: SocketAddr,
        peers: &TestPeers,
        authorities: &[PublicControlCa],
        key: &KeyPair,
        issued: &Issued,
        inventory: &NodeInventory,
    ) {
        let config = visitor_config(authorities);
        let (ready, mut admissions) = tokio::sync::mpsc::channel(16);
        let mut flood = JoinSet::new();
        for worker in 0..4 {
            let peers = Arc::clone(peers);
            let ready = ready.clone();
            let config = Arc::clone(&config);
            flood.spawn(async move {
                loop {
                    let mut stream = connect_test_prefix(endpoint, &peers, "192.0.2.1").await;
                    send_client_hello(&mut stream, Arc::clone(&config))
                        .await
                        .unwrap();
                    // ServerHello proves this socket occupies a handshake
                    // slot. Never finish TLS, and replace the socket on EOF.
                    assert_eq!(stream.read_u8().await.unwrap(), 22);
                    ready.send(worker).await.unwrap();
                    let _ = tokio::io::copy(&mut stream, &mut tokio::io::sink()).await;
                }
            });
        }
        drop(ready);
        tokio::time::timeout(Duration::from_secs(30), async {
            let mut active = [false; 4];
            while active.contains(&false) {
                active[admissions.recv().await.unwrap()] = true;
            }
            let mut fifth = connect_test_prefix(endpoint, peers, "192.0.2.2").await;
            let result = match send_client_hello(&mut fifth, config).await {
                Ok(()) => fifth.read_u8().await,
                Err(error) => Err(error),
            };
            assert!(matches!(result, Err(error) if matches!(error.kind(),
                std::io::ErrorKind::UnexpectedEof | std::io::ErrorKind::ConnectionReset | std::io::ErrorKind::BrokenPipe
            )), "fifth handshake from the same prefix was not refused");
            // The first report below opens an authenticated TLS connection
            // from the ordinary loopback prefix while the flood is active.
            let start = Instant::now();
            for attempt in 0..4 {
                if attempt != 0 {
                    while admissions.recv().await.unwrap() != 0 {}
                }
                tokio::time::timeout(HANDSHAKE_TIMEOUT + Duration::from_secs(4), async {
                    let mut member = connect(&[endpoint], authorities, Some((key, issued)))
                        .await
                        .unwrap();
                    exchange(
                        &mut member,
                        &Request::Report {
                            inventory: inventory.clone(),
                            renew: false,
                            confirmed: None,
                        },
                    )
                    .await
                    .unwrap();
                })
                .await
                .expect("sustained unauthenticated load delayed a member report");
            }
            assert!(start.elapsed() >= HANDSHAKE_TIMEOUT * 2);
        })
        .await
        .expect("timed out waiting for initial and replacement handshake slots");
        flood.shutdown().await;
    }

    fn operation(fingerprint: &[u8]) -> Option<Operation> {
        Some(Operation {
            id: Uuid::new_v4(),
            fingerprint: Fingerprint::of(fingerprint),
        })
    }

    async fn test_listener(
        store: &Arc<SqliteStore>,
        directory: &Path,
        test_peers: TestPeers,
    ) -> (
        SocketAddr,
        tokio::sync::watch::Sender<()>,
        tokio::task::JoinHandle<()>,
    ) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = listener.local_addr().unwrap();
        let (stop, receiver) = tokio::sync::watch::channel(());
        let store = Arc::clone(store);
        let directory = directory.to_owned();
        let transport = tokio::spawn(async move {
            listen(
                Listener {
                    socket: Some(listener),
                    fail_once: true,
                    test_peers,
                    freeze_reanchors: true,
                    ..Listener::new(None)
                },
                store,
                &directory,
                true,
                600,
                None,
                receiver,
            )
            .await;
        });
        (endpoint, stop, transport)
    }

    async fn restart_test_control(
        store: Arc<SqliteStore>,
        directory: &Path,
        db: &Path,
        stop: tokio::sync::watch::Sender<()>,
        transport: tokio::task::JoinHandle<()>,
        test_peers: TestPeers,
    ) -> (
        Arc<SqliteStore>,
        SocketAddr,
        tokio::sync::watch::Sender<()>,
        tokio::task::JoinHandle<()>,
    ) {
        let _ = stop.send(());
        transport.await.unwrap();
        let store = Arc::try_unwrap(store).ok().unwrap();
        let id = store.identity();
        store.shutdown().await.unwrap();
        let store = Arc::new(
            SqliteStore::open(
                db,
                canaveral_store::OpenOptions {
                    installation_id: Some(id.installation_id),
                    node_id: Some(id.node_id),
                },
            )
            .await
            .unwrap(),
        );
        let (endpoint, stop, transport) = test_listener(&store, directory, test_peers).await;
        (store, endpoint, stop, transport)
    }

    pub(super) async fn fixture(directory: &Path, db: &Path) -> (Arc<SqliteStore>, Actor) {
        let store = Arc::new(
            SqliteStore::create(db, canaveral_store::OpenOptions::default())
                .await
                .unwrap(),
        );
        let operator = bootstrap_operator(&store, directory).await;
        (store, operator)
    }

    pub(super) async fn bootstrap_operator(store: &SqliteStore, directory: &Path) -> Actor {
        let loaded =
            canaverald::initialise_durable(store, directory, "Fixture", "Control", false, |_| {
                Ok(())
            })
            .await
            .unwrap();
        let bootstrap = CredentialKind::Setup
            .verifier(&loaded.setup_credential.unwrap())
            .unwrap();
        let account_id = bootstrap.setup_account_id();
        propose(
            store,
            None,
            Actor::Setup(bootstrap),
            Mutation::RedeemSetup {
                account_id,
                display_name: "Operator".into(),
                password: PasswordHash::prepare("fixture operator password").unwrap(),
            },
            operation(b"setup"),
        )
        .await
        .unwrap();
        let operator_session = CredentialKind::Session
            .verifier(&CredentialKind::Session.generate().unwrap())
            .unwrap();
        propose(
            store,
            None,
            Actor::Internal,
            Mutation::SignIn {
                account_id,
                checked_version: 1,
                session_id: Uuid::new_v4(),
                verifier: operator_session,
                expires_at: now() + 600,
            },
            operation(b"session"),
        )
        .await
        .unwrap();
        Actor::Session(operator_session)
    }

    async fn alternate_authority(
        store: &SqliteStore,
        operator: Actor,
        current: &Authority,
        inventory: &NodeInventory,
    ) -> Authority {
        let token = CredentialKind::Join.generate().unwrap();
        let verifier = CredentialKind::Join.verifier(&token).unwrap();
        let ca = Authority::generate(
            NodeActor {
                node_id: Uuid::new_v4(),
                incarnation: 1,
            },
            current.installation,
        )
        .unwrap();
        propose(
            store,
            None,
            operator,
            Mutation::CreateJoinToken {
                id: Uuid::new_v4(),
                verifier,
                ttl_seconds: None,
                name: None,
                roles: Some(NodeRoles {
                    control: true,
                    ..NodeRoles::default()
                }),
            },
            operation(b"second control token"),
        )
        .await
        .unwrap();
        propose(
            store,
            None,
            Actor::Join(verifier),
            Mutation::EnrolNode {
                node_id: ca.node.node_id,
                previous_incarnation: None,
                name: "Second control".into(),
                inventory: inventory.clone(),
                mesh_public_key: "second-control-mesh".into(),
                enrolment_public_key: None,
                endpoints: vec![],
            },
            operation(b"second control enrol"),
        )
        .await
        .unwrap();
        propose(
            store,
            None,
            Actor::Node(current.node),
            Mutation::ActivateNode {
                node: ca.node,
                certificate_fingerprint: "second-control-leaf".into(),
                certificate_issuer: ControlCaIssuer {
                    node_id: current.node.node_id,
                    ca_fingerprint: current.certificate.fingerprint().to_owned(),
                },
                control_ca: Some(ca.certificate.clone()),
            },
            operation(b"activate second control"),
        )
        .await
        .unwrap();
        ca
    }

    fn reanchor_request(
        tls: &rustls::ClientConnection,
        subject: SubjectId,
        key: &KeyPair,
    ) -> Request {
        let exporter = tls.export_keying_material([0; 32], EXPORTER, None).unwrap();
        let mut request = Request::Reanchor {
            subject,
            csr: STANDARD.encode(csr(key, subject.node_id).unwrap()),
            proof: String::new(),
        };
        request.sign(&exporter, key).unwrap();
        request
    }

    #[tokio::test]
    async fn tls_enrolment_recovers_a_lost_activation_reply_after_token_expiry() {
        let temp = tempfile::tempdir().unwrap();
        let db = temp.path().join("store.sqlite3");
        let (store, operator) = fixture(temp.path(), &db).await;
        let installed = store.identity();
        async fn issue_token(store: &SqliteStore, operator: Actor, at: u64, credential: &str) {
            let id = Uuid::new_v4();
            let Outcome::V1(applied) = store
                .propose(Command::V2(CommandV2 {
                    actor: operator,
                    at,
                    if_match: None,
                    operation: operation(id.as_bytes()),
                    mutation: Mutation::CreateJoinToken {
                        id,
                        verifier: CredentialKind::Join.verifier(credential).unwrap(),
                        ttl_seconds: Some(60),
                        name: None,
                        roles: None,
                    },
                }))
                .await
                .unwrap();
            assert!(matches!(applied, Applied::Resource(Resource::JoinToken(_))));
        }
        let token = CredentialKind::Join.generate().unwrap();
        let unused = CredentialKind::Join.generate().unwrap();
        issue_token(&store, operator, now(), &token).await;
        issue_token(&store, operator, now(), &unused).await;
        let authority = control_identity(&store, temp.path(), true, None)
            .await
            .unwrap()
            .unwrap();
        let trusted = vec![authority.certificate.clone()];
        let test_peers = TestPeers::default();
        let (endpoint, stop, transport) =
            test_listener(&store, temp.path(), Arc::clone(&test_peers)).await;

        let bound_key = key().unwrap();
        let other_key = key().unwrap();
        let node_id = Uuid::new_v4();
        let operation_id = Uuid::new_v4();
        let inventory = canaverald::inventory(temp.path(), false).await.unwrap();
        let claim = |tls: &rustls::ClientConnection, key: &KeyPair, node_id: Uuid, token: &str| {
            let exporter = tls.export_keying_material([0; 32], EXPORTER, None).unwrap();
            let mut message = Request::Enrol {
                installation_id: installed.installation_id,
                node_id,
                operation_id,
                previous_incarnation: None,
                name: "Late reply".into(),
                inventory: inventory.clone(),
                mesh_public_key: format!("mesh-{node_id}"),
                token: token.to_owned(),
                proof: String::new(),
                csr: STANDARD.encode(csr(key, node_id).unwrap()),
            };
            message.sign(&exporter, key).unwrap();
            message
        };

        // The control activates the node, and the member loses the reply.
        let mut lost = connect(&[endpoint], &trusted, None).await.unwrap();
        let first = claim(lost.get_ref().1, &bound_key, node_id, &token);
        write_frame(&mut lost, &first, REQUEST_LIMIT).await.unwrap();
        drop(lost);
        let activated = tokio::time::timeout(DEADLINE, async {
            loop {
                let snapshot = cluster(&*store).await.unwrap();
                if let Some(node) = snapshot
                    .nodes
                    .into_iter()
                    .find(|node| node.id == node_id && node.cluster.state == NodeState::Active)
                {
                    return node;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("activation was not committed");
        let (store, endpoint, stop, transport) =
            restart_test_control(store, temp.path(), &db, stop, transport, test_peers).await;

        // Advance the committed clock past the 60-second token TTL. Only
        // internal clock ticks move committed time; a command's own
        // timestamp is ignored.
        canaveral_domain::testing::tick_to(&*store, now() + 120).await;
        issue_token(
            &store,
            operator,
            now(),
            &CredentialKind::Join.generate().unwrap(),
        )
        .await;

        let mut late = connect(&[endpoint], &trusted, None).await.unwrap();
        let new_claim = claim(late.get_ref().1, &bound_key, Uuid::new_v4(), &unused);
        assert!(matches!(
            exchange(&mut late, &new_claim).await,
            Err(Failure::Api(ErrorCode::InvalidCredentials))
        ));
        let mut wrong = connect(&[endpoint], &trusted, None).await.unwrap();
        let replay = claim(wrong.get_ref().1, &other_key, node_id, &token);
        assert!(matches!(
            exchange(&mut wrong, &replay).await,
            Err(Failure::Api(ErrorCode::InvalidCredentials))
        ));

        let mut retry = connect(&[endpoint], &trusted, None).await.unwrap();
        let replay = claim(retry.get_ref().1, &bound_key, node_id, &token);
        let (issued, _) = exchange(&mut retry, &replay).await.unwrap();
        let issued = issued.unwrap();
        assert_eq!(issued.subject.node_id, node_id);
        assert_eq!(issued.subject.incarnation, activated.cluster.incarnation);
        let (_, enrolled, _) = decode_claim(&leaf_der(&issued.certificate).unwrap()).unwrap();
        assert_eq!(enrolled, public_key(&bound_key));
        let current = cluster(&*store)
            .await
            .unwrap()
            .nodes
            .into_iter()
            .find(|node| node.id == node_id)
            .unwrap();
        assert_eq!(current.version, activated.version);
        let mut mtls = connect(&[endpoint], &trusted, Some((&bound_key, &issued)))
            .await
            .unwrap();
        let reported = exchange(
            &mut mtls,
            &Request::Report {
                inventory,
                renew: false,
                confirmed: None,
            },
        )
        .await;
        assert!(reported.is_ok(), "{:?}", reported.err());

        let _ = stop.send(());
        transport.await.unwrap();
        Arc::try_unwrap(store)
            .ok()
            .unwrap()
            .shutdown()
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn tls_enrolment_recovers_lost_reply_and_rejects_other_claims() {
        let temp = tempfile::tempdir().unwrap();
        let db = temp.path().join("store.sqlite3");
        let (store, operator) = fixture(temp.path(), &db).await;
        let installed = store.identity();
        let token = CredentialKind::Join.generate().unwrap();
        let token_id = Uuid::new_v4();
        propose(
            &*store,
            None,
            operator,
            Mutation::CreateJoinToken {
                id: token_id,
                verifier: CredentialKind::Join.verifier(&token).unwrap(),
                ttl_seconds: None,
                name: None,
                roles: None,
            },
            operation(b"join"),
        )
        .await
        .unwrap();

        let expired = CredentialKind::Join.generate().unwrap();
        let revoked = CredentialKind::Join.generate().unwrap();
        let revoked_id = Uuid::new_v4();
        for (credential, at, id) in [
            (&expired, now(), Uuid::new_v4()),
            (&revoked, now(), revoked_id),
        ] {
            let Outcome::V1(applied) = store
                .propose(Command::V2(CommandV2 {
                    actor: operator,
                    at,
                    if_match: None,
                    operation: operation(b"test-token"),
                    mutation: Mutation::CreateJoinToken {
                        id,
                        verifier: CredentialKind::Join.verifier(credential).unwrap(),
                        ttl_seconds: Some(60),
                        name: None,
                        roles: None,
                    },
                }))
                .await
                .unwrap();
            assert!(matches!(applied, Applied::Resource(Resource::JoinToken(_))));
        }
        canaveral_domain::testing::tick_to(&*store, now() + 120).await;
        let Outcome::V1(applied) = store
            .propose(Command::V2(CommandV2 {
                actor: operator,
                at: now(),
                if_match: Some(1),
                operation: operation(b"revoke"),
                mutation: Mutation::RevokeJoinToken { id: revoked_id },
            }))
            .await
            .unwrap();
        assert!(matches!(applied, Applied::Empty));

        let unpublished = Authority::generate(
            NodeActor {
                node_id: installed.node_id,
                incarnation: 1,
            },
            installed.installation_id,
        )
        .unwrap();
        save(&temp.path().join(CA_FILE), &unpublished, false).unwrap();
        let authority = control_identity(&store, temp.path(), true, None)
            .await
            .unwrap()
            .unwrap();
        assert_ne!(unpublished.certificate, authority.certificate);
        let trusted = vec![authority.certificate.clone()];
        let private_value = authority.private_key.clone();
        let test_peers = TestPeers::default();
        let (endpoint, stop, transport) =
            test_listener(&store, temp.path(), Arc::clone(&test_peers)).await;

        let other_ca = {
            let key = key().unwrap();
            let mut params = CertificateParams::default();
            params.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
            let cert = params.self_signed(&key).unwrap();
            PublicControlCa::from_base64(&STANDARD.encode(cert.der())).unwrap()
        };
        assert!(
            connect(&[endpoint], std::slice::from_ref(&other_ca), None)
                .await
                .is_err(),
            "wrong pin accepted"
        );

        let original_key = key().unwrap();
        let different_key = key().unwrap();
        let node_id = Uuid::new_v4();
        let op = Uuid::new_v4();
        let inventory = canaverald::inventory(temp.path(), false).await.unwrap();
        let request =
            |tls: &rustls::ClientConnection, key: &KeyPair, csr_for: Uuid, token: &str| {
                let exporter = tls.export_keying_material([0; 32], EXPORTER, None).unwrap();
                let request = csr(key, csr_for).unwrap();
                let mut message = Request::Enrol {
                    installation_id: installed.installation_id,
                    node_id,
                    operation_id: op,
                    previous_incarnation: None,
                    name: "Joined fixture".into(),
                    inventory: inventory.clone(),
                    mesh_public_key: "fixture-mesh".into(),
                    token: token.to_owned(),
                    proof: String::new(),
                    csr: STANDARD.encode(request),
                };
                message.sign(&exporter, key).unwrap();
                message
            };
        let unknown = CredentialKind::Join.generate().unwrap();
        let refusal = serde_json::to_vec(&Reply::Rejected {
            code: ErrorCode::InvalidCredentials,
        })
        .unwrap();
        for credential in [&unknown, &expired, &revoked] {
            let mut connection = connect(&[endpoint], &trusted, None).await.unwrap();
            let invalid = request(connection.get_ref().1, &original_key, node_id, credential);
            write_frame(&mut connection, &invalid, REQUEST_LIMIT)
                .await
                .unwrap();
            let length = tokio::time::timeout(DEADLINE, connection.read_u32())
                .await
                .unwrap()
                .unwrap();
            let mut reply = vec![0; length as usize];
            tokio::time::timeout(DEADLINE, connection.read_exact(&mut reply))
                .await
                .unwrap()
                .unwrap();
            assert!(
                reply == refusal,
                "bad credentials did not receive the common refusal"
            );
        }
        let mut incorrect = connect(&[endpoint], &trusted, None).await.unwrap();
        let wrong_id = request(incorrect.get_ref().1, &original_key, Uuid::new_v4(), &token);
        let err = exchange(&mut incorrect, &wrong_id).await.err();
        assert!(matches!(
            err,
            Some(Failure::Api(ErrorCode::InvalidCredentials))
        ));
        let captured = connect(&[endpoint], &trusted, None).await.unwrap();
        let claim = request(captured.get_ref().1, &original_key, node_id, &token);
        drop(captured);
        let mut different_session = connect(&[endpoint], &trusted, None).await.unwrap();
        assert!(matches!(
            exchange(&mut different_session, &claim).await,
            Err(Failure::Api(ErrorCode::InvalidCredentials))
        ));
        let mut altered = connect(&[endpoint], &trusted, None).await.unwrap();
        let mut claim = request(altered.get_ref().1, &original_key, node_id, &token);
        if let Request::Enrol { name, .. } = &mut claim {
            name.push_str(" changed");
        }
        assert!(matches!(
            exchange(&mut altered, &claim).await,
            Err(Failure::Api(ErrorCode::InvalidCredentials))
        ));

        // Simulate a process stopping after consuming the token and before
        // issuer activation. Use the same command fingerprint as the transport.
        let pending = Mutation::EnrolNode {
            node_id,
            previous_incarnation: None,
            name: "Joined fixture".into(),
            inventory: inventory.clone(),
            mesh_public_key: "fixture-mesh".into(),
            enrolment_public_key: Some(public_key(&original_key)),
            endpoints: vec![],
        };
        let material = serde_json::to_vec(&pending).unwrap();
        let outcome = propose(
            &*store,
            None,
            Actor::Join(CredentialKind::Join.verifier(&token).unwrap()),
            pending,
            Some(Operation {
                id: op,
                fingerprint: Fingerprint::of(&material),
            }),
        )
        .await
        .unwrap();
        assert!(
            matches!(outcome, Applied::Resource(Resource::Node(node)) if node.cluster.state == NodeState::Joining)
        );
        let (store, endpoint, stop, transport) = restart_test_control(
            store,
            temp.path(),
            &db,
            stop,
            transport,
            Arc::clone(&test_peers),
        )
        .await;

        let mut lost = connect(&[endpoint], &trusted, None).await.unwrap();
        let first = request(lost.get_ref().1, &original_key, node_id, &token);
        write_frame(&mut lost, &first, REQUEST_LIMIT).await.unwrap();
        drop(lost);
        let activated = tokio::time::timeout(DEADLINE, async {
            loop {
                let snapshot = cluster(&*store).await.unwrap();
                if let Some(node) = snapshot
                    .nodes
                    .into_iter()
                    .find(|node| node.id == node_id && node.cluster.state == NodeState::Active)
                {
                    return node;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("activation was not committed");

        let (store, endpoint, stop, transport) = restart_test_control(
            store,
            temp.path(),
            &db,
            stop,
            transport,
            Arc::clone(&test_peers),
        )
        .await;

        let mut other = connect(&[endpoint], &trusted, None).await.unwrap();
        let replay = request(other.get_ref().1, &different_key, node_id, &token);
        let err = exchange(&mut other, &replay).await.err();
        assert!(matches!(
            err,
            Some(Failure::Api(ErrorCode::InvalidCredentials))
        ));

        let mut retry = connect(&[endpoint], &trusted, None).await.unwrap();
        let replay = request(retry.get_ref().1, &original_key, node_id, &token);
        let (issued, bundle) = exchange(&mut retry, &replay).await.unwrap();
        let issued = issued.unwrap();
        assert_eq!(bundle.authorities, trusted);
        let active = cluster(&*store)
            .await
            .unwrap()
            .nodes
            .into_iter()
            .find(|n| n.id == node_id)
            .unwrap();
        assert_eq!(active.version, activated.version);
        assert_eq!(
            active.cluster.identity.certificate_fingerprint,
            activated.cluster.identity.certificate_fingerprint
        );

        let mut mtls = connect(&[endpoint], &trusted, Some((&original_key, &issued)))
            .await
            .unwrap();
        let (renewed, _) = exchange(
            &mut mtls,
            &Request::Report {
                inventory: inventory.clone(),
                renew: true,
                confirmed: None,
            },
        )
        .await
        .unwrap();
        let renewed = renewed.unwrap();
        let (_, enrolled, _) = decode_claim(&leaf_der(&renewed.certificate).unwrap()).unwrap();
        assert_eq!(enrolled, public_key(&original_key));

        let control_authority = load::<Authority>(&temp.path().join(CA_FILE))
            .unwrap()
            .unwrap();
        let expired_leaf = control_authority
            .issue_at(issued.subject, &original_key, 60, now() - 120)
            .unwrap();
        let expired_state = tempfile::tempdir().unwrap();
        assert_eq!(
            recover_fixture(
                expired_state.path(),
                endpoint,
                trusted.clone(),
                &original_key,
                expired_leaf
            )
            .await,
            (trusted.clone(), false)
        );

        let alternate = alternate_authority(&store, operator, &control_authority, &inventory).await;
        let old_leaf = alternate.issue(issued.subject, &original_key, 600).unwrap();
        let with_alternate = vec![alternate.certificate.clone(), trusted[0].clone()];
        let old_node = cluster(&*store)
            .await
            .unwrap()
            .nodes
            .into_iter()
            .find(|node| node.id == alternate.node.node_id)
            .unwrap();
        let Outcome::V1(removed) = store
            .propose(Command::V2(CommandV2 {
                actor: operator,
                operation: operation(b"remove issuing control"),
                at: now(),
                if_match: Some(old_node.version),
                mutation: Mutation::RemoveNode {
                    node: alternate.node,
                    force: false,
                },
            }))
            .await
            .unwrap();
        assert!(matches!(removed, Applied::Empty));
        // The member re-anchors with a surviving pinned control and renews its
        // certificate. It cannot verify that the removal was committed, so it
        // keeps its pins rather than adopt the narrower bundle it was offered.
        let changed_state = tempfile::tempdir().unwrap();
        assert_eq!(
            recover_fixture(
                changed_state.path(),
                endpoint,
                with_alternate.clone(),
                &original_key,
                old_leaf
            )
            .await,
            (with_alternate, true)
        );

        for (subject, key) in [
            (
                SubjectId {
                    incarnation: issued.subject.incarnation + 1,
                    ..issued.subject
                },
                &original_key,
            ),
            (issued.subject, &different_key),
        ] {
            let mut connection = connect(&[endpoint], &trusted, None).await.unwrap();
            let claim = reanchor_request(connection.get_ref().1, subject, key);
            assert!(matches!(
                exchange(&mut connection, &claim).await,
                Err(Failure::Api(ErrorCode::InvalidCredentials))
            ));
        }

        let mut saturated = false;
        for _ in 0..31 {
            let mut connection = connect(&[endpoint], &trusted, None).await.unwrap();
            let claim = request(connection.get_ref().1, &original_key, node_id, &unknown);
            match exchange(&mut connection, &claim).await {
                Err(Failure::Api(ErrorCode::RateLimited)) => {
                    saturated = true;
                    break;
                }
                Err(Failure::Api(ErrorCode::InvalidCredentials)) => {}
                _ => panic!("unexpected admission result for an invalid credential"),
            }
        }
        assert!(saturated, "join prefix never reached its admission limit");

        // Fill one simulated prefix in a single visitor window. The
        // re-anchor clock is frozen for this listener fixture.
        let connector = tokio_rustls::TlsConnector::from(visitor_config(&trusted));
        tokio::time::timeout(Duration::from_secs(30), async {
            for attempt in 1..=65 {
                let socket = connect_test_prefix(endpoint, &test_peers, "192.0.2.1").await;
                let mut visitor = connector
                    .connect(SERVER_NAME.try_into().unwrap(), socket)
                    .await
                    .unwrap();
                let mut claim =
                    reanchor_request(visitor.get_ref().1, issued.subject, &original_key);
                let expected = if attempt <= 64 {
                    *claim.proof().unwrap() = STANDARD.encode([0u8; 64]);
                    ErrorCode::InvalidCredentials
                } else {
                    // This proof would succeed if it reached verification.
                    ErrorCode::RateLimited
                };
                assert!(
                    matches!(
                        exchange(&mut visitor, &claim).await,
                        Err(Failure::Api(actual)) if actual == expected
                    ),
                    "unexpected result at re-anchor attempt {attempt}"
                );
            }
        })
        .await
        .unwrap();

        // The rejected proofs did not spend the victim's member budget, and
        // the exhausted visitor prefix cannot block this valid proof.
        let mut visitor = connect(&[endpoint], &trusted, None).await.unwrap();
        let claim = reanchor_request(visitor.get_ref().1, issued.subject, &original_key);
        assert!(exchange(&mut visitor, &claim).await.unwrap().0.is_some());
        assert_reports_during_sustained_handshake_flood(
            endpoint,
            &test_peers,
            &trusted,
            &original_key,
            &issued,
            &inventory,
        )
        .await;

        let snapshot = Arc::new(cluster(&*store).await.unwrap());
        let verifier = Verifier {
            webpki: snapshot.client_verifier().unwrap(),
            cluster: snapshot,
        };
        let presented = leaf_der(&issued.certificate).unwrap();
        assert!(verifier
            .verify_client_cert(&presented, &[], UnixTime::now())
            .is_ok());
        let (_, _, expires) = decode_claim(&presented).unwrap();
        let after = UnixTime::since_unix_epoch(Duration::from_secs(expires + 1));
        assert!(verifier.verify_client_cert(&presented, &[], after).is_err());
        let before =
            UnixTime::since_unix_epoch(Duration::from_secs(expires - 600 - CLOCK_SKEW_SECONDS - 1));
        let too_early = verifier
            .verify_client_cert(&presented, &[], before)
            .unwrap_err();
        assert!(super::super::member::certificate_diagnostic(&too_early).is_some());
        for subject in [
            SubjectId {
                installation_id: Uuid::new_v4(),
                ..issued.subject
            },
            SubjectId {
                node_id: Uuid::new_v4(),
                ..issued.subject
            },
            SubjectId {
                incarnation: issued.subject.incarnation + 1,
                ..issued.subject
            },
        ] {
            let forged = control_authority
                .issue(subject, &original_key, 600)
                .unwrap();
            assert!(verifier
                .verify_client_cert(
                    &leaf_der(&forged.certificate).unwrap(),
                    &[],
                    UnixTime::now()
                )
                .is_err());
        }
        let mut rotated_bundle = cluster(&*store).await.unwrap();
        rotated_bundle
            .nodes
            .iter_mut()
            .find(|node| node.id == installed.node_id)
            .unwrap()
            .cluster
            .control_ca = Some(other_ca);
        let rotated_bundle = Arc::new(rotated_bundle);
        let trust = Verifier {
            webpki: rotated_bundle.client_verifier().unwrap(),
            cluster: rotated_bundle,
        };
        assert!(trust
            .verify_client_cert(&presented, &[], UnixTime::now())
            .is_err());

        let mut oversized = connect(&[endpoint], &trusted, None).await.unwrap();
        oversized
            .write_u32((REQUEST_LIMIT + 1) as u32)
            .await
            .unwrap();
        oversized.flush().await.unwrap();
        assert!(
            tokio::time::timeout(DEADLINE, read_frame::<Reply>(&mut oversized, REPLY_LIMIT))
                .await
                .expect("oversized request did not close promptly")
                .is_err()
        );
        let mut slow = connect(&[endpoint], &trusted, None).await.unwrap();
        slow.write_u32(100).await.unwrap();
        slow.write_all(b"{").await.unwrap();
        slow.flush().await.unwrap();
        let mut pre_rotation = connect(&[endpoint], &trusted, Some((&original_key, &issued)))
            .await
            .unwrap();
        assert_eq!(
            mtls.get_ref().1.peer_certificates(),
            pre_rotation.get_ref().1.peer_certificates(),
            "trust changes should not reissue the cached TLS server certificate"
        );
        propose(
            &*store,
            None,
            Actor::Node(control_authority.node),
            Mutation::ReplaceNodeEnrolmentKey {
                node: issued.subject.actor(),
                previous_key: public_key(&original_key),
                replacement_key: public_key(&different_key),
            },
            operation(b"replace member key"),
        )
        .await
        .unwrap();
        assert!(exchange(
            &mut pre_rotation,
            &Request::Report {
                inventory: inventory.clone(),
                renew: false,
                confirmed: None,
            }
        )
        .await
        .is_err());
        let Outcome::V1(applied) = store
            .propose(Command::V2(CommandV2 {
                actor: operator,
                at: now(),
                operation: operation(b"remove"),
                if_match: Some(
                    cluster(&*store)
                        .await
                        .unwrap()
                        .nodes
                        .into_iter()
                        .find(|n| n.id == node_id)
                        .unwrap()
                        .version,
                ),
                mutation: Mutation::RemoveNode {
                    node: issued.subject.actor(),
                    force: false,
                },
            }))
            .await
            .unwrap();
        assert!(matches!(applied, Applied::Empty));
        let mut refused_anchor = connect(&[endpoint], &trusted, None).await.unwrap();
        let claim = reanchor_request(refused_anchor.get_ref().1, issued.subject, &different_key);
        assert!(matches!(
            exchange(&mut refused_anchor, &claim).await,
            Err(Failure::Api(ErrorCode::InvalidCredentials))
        ));
        if let Ok(mut refused) =
            connect(&[endpoint], &trusted, Some((&original_key, &issued))).await
        {
            // TLS 1.3 may send the client's finished flight before receiving the
            // server's fatal alert. No authenticated response may follow.
            assert!(exchange(
                &mut refused,
                &Request::Report {
                    inventory,
                    renew: false,
                    confirmed: None,
                }
            )
            .await
            .is_err());
        }

        // Scan the public projection and the replicated store files before and
        // after checkpointing WAL. The private control CA file is excluded.
        for node in cluster(&*store).await.unwrap().nodes {
            assert!(!serde_json::to_string(&node)
                .unwrap()
                .contains(&private_value));
        }
        let View::WatchCheckpoint(grant) = store
            .read(Query {
                actor: operator,
                at: now(),
                kind: QueryKind::WatchCheckpoint(WatchScope::Installation),
            })
            .await
            .unwrap()
            .unwrap()
            .value
        else {
            panic!("operator watch grant missing")
        };
        let changes = store
            .changes(
                Scope {
                    actor: operator,
                    watch: WatchScope::Installation,
                    grant,
                    at: now(),
                    limit: 100,
                },
                Cursor(0),
            )
            .await
            .unwrap()
            .unwrap();
        assert!(changes.records.iter().any(|change| matches!(&change.change,
            Change::Upsert { resource: Resource::Node(node) } if node.cluster.control_ca.is_some())));
        assert!(!serde_json::to_string(&changes.records)
            .unwrap()
            .contains(&private_value));
        let pkcs8 = STANDARD.decode(&private_value).unwrap();
        let scan = || {
            for path in [&db, &temp.path().join("store.sqlite3-wal")] {
                if let Ok(data) = std::fs::read(path) {
                    for key in [private_value.as_bytes(), pkcs8.as_slice()] {
                        assert!(
                            !data.windows(key.len()).any(|part| part == key),
                            "private CA material reached the replicated store"
                        );
                    }
                }
            }
        };
        scan();
        assert!(tokio::time::timeout(
            DEADLINE + Duration::from_secs(2),
            read_frame::<Reply>(&mut slow, REPLY_LIMIT)
        )
        .await
        .expect("slow request did not close")
        .is_err());
        let _ = stop.send(());
        transport.await.unwrap();
        Arc::try_unwrap(store)
            .ok()
            .unwrap()
            .shutdown()
            .await
            .unwrap();
        scan();
    }
}
