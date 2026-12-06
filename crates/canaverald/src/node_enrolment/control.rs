use super::*;
use canaveral_store::{Identity, SqliteStore};
use canaverald::ChangeSignal;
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
use tokio::{
    net::{TcpListener, TcpStream},
    sync::{Mutex, Semaphore},
    task::JoinSet,
    time::Instant,
};

const CA_FILE: &str = "control-ca.json";

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Authority {
    node: NodeActor,
    installation: Uuid,
    certificate: PublicControlCa,
    private_key: String,
}

struct Cluster {
    installation_id: Uuid,
    nodes: Vec<Node>,
}

impl Cluster {
    fn authorities(&self) -> Vec<PublicControlCa> {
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
        if subject.installation_id != self.installation_id
            || !self.nodes.iter().any(|node| {
                node.id == subject.node_id
                    && node.cluster.state == NodeState::Active
                    && node.cluster.incarnation == subject.incarnation
                    && node.cluster.identity.enrolment_public_key.as_deref() == Some(&key)
            })
        {
            return Err(Failure::Api(ErrorCode::InvalidCredentials));
        }
        Ok((subject, key))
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
        nodes,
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

pub(crate) async fn control_identity(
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
        let mut params = leaf_params(lifetime)?;
        params.subject_alt_names = vec![SanType::URI(
            subject.uri().try_into().map_err(|_| crypto_error())?,
        )];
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

    fn listener(&self, cluster: Arc<Cluster>) -> Result<tokio_rustls::TlsAcceptor, Failure> {
        let key = key()?;
        let mut params = leaf_params(3600)?;
        params.subject_alt_names = vec![SanType::DnsName(
            SERVER_NAME.try_into().map_err(|_| crypto_error())?,
        )];
        params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
        let server = params
            .signed_by(&key, &self.issuer()?)
            .map_err(|_| crypto_error())?;
        let webpki = cluster.client_verifier()?;
        let verifier = Arc::new(Verifier { webpki, cluster });
        let mut config = rustls::ServerConfig::builder_with_provider(provider())
            .with_protocol_versions(&[&rustls::version::TLS13])
            .map_err(|_| crypto_error())?
            .with_client_cert_verifier(verifier)
            .with_single_cert(vec![server.der().clone()], pkcs8(&key))
            .map_err(|_| crypto_error())?;
        // Never allow resumption to bypass a fresh revocation check.
        config.send_tls13_tickets = 0;
        Ok(Arc::new(config).into())
    }
}

fn leaf_params(seconds: u64) -> Result<CertificateParams, Failure> {
    use ring::rand::SecureRandom;
    let mut params = CertificateParams::default();
    let now = now();
    let mut serial = [0; 20];
    ring::rand::SystemRandom::new()
        .fill(&mut serial)
        .map_err(|_| crypto_error())?;
    serial[0] = (serial[0] & 0x7f) | 1;
    params.serial_number = Some(rcgen::SerialNumber::from_slice(&serial));
    params.not_before = certificate_time(now.saturating_sub(60))?;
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

pub(crate) async fn listen(
    listener: Option<TcpListener>,
    store: Arc<SqliteStore>,
    directory: &Path,
    initial: Option<Authority>,
    lifetime: u64,
    signal: Option<ChangeSignal>,
    mut stop: tokio::sync::watch::Receiver<()>,
) -> Result<(), Failure> {
    let mut authority = initial.map(Arc::new);
    let mut limits = Window::default();
    let slots = Arc::new(Semaphore::new(32));
    let issuance = Arc::new(Mutex::new(()));
    let mut connections = JoinSet::new();
    let mut refresh = tokio::time::interval(Duration::from_secs(1));
    let mut changes = signal.as_ref().map(ChangeSignal::subscribe);
    loop {
        tokio::select! {
            _ = stop.changed() => {
                connections.shutdown().await;
                return Ok(());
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
                let Ok(current) = cluster(&*store).await else { continue };
                let local = current.nodes.iter().find(|node| node.id == store.identity().node_id)
                    .filter(|node| node.cluster.roles.control && node.cluster.state == NodeState::Active);
                let current_ca = local.and_then(|node| node.cluster.control_ca.as_ref());
                if authority.as_ref().is_some_and(|ca| current_ca != Some(&ca.certificate)) {
                    connections.shutdown().await;
                    authority = None;
                    if local.is_none() {
                        private_file::remove_durable(&directory.join(CA_FILE))
                            .map_err(|_| super::local("could not destroy the local control CA"))?;
                    }
                }
                if authority.is_none() && local.is_some() {
                    authority = control_identity(&store, directory, true, signal.as_ref()).await?.map(Arc::new);
                }
            }
            incoming = accept(listener.as_ref()), if authority.is_some() => {
                let (stream, peer) = incoming?;
                if !limits.take(peer.ip()) { continue; }
                let Ok(slot) = Arc::clone(&slots).try_acquire_owned() else { continue };
                let store = Arc::clone(&store);
                let authority = Arc::clone(authority.as_ref().expect("active control CA"));
                let issuance = Arc::clone(&issuance);
                let signal = signal.clone();
                connections.spawn(async move {
                    let _slot = slot;
                    let _ = tokio::time::timeout(DEADLINE, connection(stream, &store, &authority, &issuance, lifetime, signal.as_ref())).await;
                });
            }
            Some(_) = connections.join_next(), if !connections.is_empty() => {}
        }
    }
}

async fn accept(listener: Option<&TcpListener>) -> Result<(TcpStream, SocketAddr), Failure> {
    match listener {
        Some(listener) => listener
            .accept()
            .await
            .map_err(|_| local("node enrolment listener failed")),
        None => std::future::pending().await,
    }
}

struct Window {
    start: Instant,
    total: usize,
    prefixes: BTreeMap<Prefix, usize>,
}

#[derive(Clone, Copy, Eq, PartialEq, Ord, PartialOrd)]
enum Prefix {
    V4([u8; 3]),
    V6([u8; 8]),
}

impl Default for Window {
    fn default() -> Self {
        Self {
            start: Instant::now(),
            total: 0,
            prefixes: BTreeMap::new(),
        }
    }
}

impl Window {
    fn take(&mut self, peer: std::net::IpAddr) -> bool {
        if self.start.elapsed() >= Duration::from_secs(60) {
            *self = Self::default();
        }
        if self.total >= 512 {
            return false;
        }
        let prefix = match peer.to_canonical() {
            std::net::IpAddr::V4(address) => {
                let [a, b, c, _] = address.octets();
                Prefix::V4([a, b, c])
            }
            std::net::IpAddr::V6(address) => Prefix::V6(address.octets()[..8].try_into().unwrap()),
        };
        let count = self.prefixes.entry(prefix).or_default();
        if *count >= 30 {
            return false;
        }
        *count += 1;
        self.total += 1;
        true
    }
}

async fn connection(
    stream: TcpStream,
    store: &SqliteStore,
    ca: &Authority,
    issuance: &Mutex<()>,
    lifetime: u64,
    signal: Option<&ChangeSignal>,
) -> Result<(), Failure> {
    let captured = Arc::new(cluster(store).await?);
    if !captured.authorities().contains(&ca.certificate) {
        return Err(crypto_error());
    }
    let mut stream = ca
        .listener(captured)?
        .accept(stream)
        .await
        .map_err(|_| crypto_error())?;
    let (_, tls) = stream.get_ref();
    let peer = tls.peer_certificates().map(<[_]>::to_vec);
    let exporter = tls
        .export_keying_material([0; 32], EXPORTER, None)
        .map_err(|_| crypto_error())?;
    let request = read_frame(&mut stream, REQUEST_LIMIT).await?;
    let result = match request {
        Request::Enrol { .. } if peer.is_none() => {
            let _enrolment = issuance.lock().await;
            enrol(store, ca, signal, exporter, request, lifetime)
                .await
                .map(Some)
        }
        Request::Report { inventory, renew } => match peer {
            Some(leaf) => report(store, ca, signal, leaf, inventory, renew, lifetime).await,
            None => Err(Failure::Api(ErrorCode::InvalidCredentials)),
        },
        _ => Err(Failure::Api(ErrorCode::InvalidCredentials)),
    };
    let reply = match result {
        Ok(certificate) => Reply::Accepted {
            certificate,
            authorities: cluster(store).await?.authorities(),
        },
        Err(Failure::Api(code)) => Reply::Rejected { code },
        Err(_) => Reply::Rejected {
            code: ErrorCode::InvalidCredentials,
        },
    };
    write_frame(&mut stream, &reply, REPLY_LIMIT).await
}

async fn enrol(
    store: &SqliteStore,
    ca: &Authority,
    signal: Option<&ChangeSignal>,
    exporter: [u8; 32],
    request: Request,
    lifetime: u64,
) -> Result<Issued, Failure> {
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
    let key = verify_csr(&exporter, node_id, &csr, &proof)?;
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
    let current = cluster(store).await?;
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
    }
    Ok(issued)
}

async fn report(
    store: &SqliteStore,
    ca: &Authority,
    signal: Option<&ChangeSignal>,
    chain: Vec<CertificateDer<'_>>,
    inventory: NodeInventory,
    renew: bool,
    lifetime: u64,
) -> Result<Option<Issued>, Failure> {
    let current = cluster(store).await?;
    let (leaf, intermediates) = chain.split_first().ok_or_else(crypto_error)?;
    let (subject, key) = current.authenticate(leaf)?;
    current
        .client_verifier()?
        .verify_client_cert(leaf, intermediates, UnixTime::now())
        .map_err(|_| Failure::Api(ErrorCode::InvalidCredentials))?;
    if !current.authorities().contains(&ca.certificate) {
        return Err(crypto_error());
    }
    propose(
        store,
        signal,
        Actor::Node(subject.actor()),
        Mutation::ReportInventory {
            node_id: subject.node_id,
            incarnation: subject.incarnation,
            inventory,
        },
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
mod tests {
    use super::*;
    use crate::node_enrolment::member::{connect, exchange};

    #[test]
    fn enrolment_admission_limits_prefixes_and_total() {
        let mut limiter = Window::default();
        for _ in 0..30 {
            assert!(limiter.take("192.0.2.1".parse().unwrap()));
        }
        assert!(!limiter.take("::ffff:192.0.2.2".parse().unwrap()));
        for _ in 0..30 {
            assert!(limiter.take("2001:db8:0:1::1".parse().unwrap()));
        }
        assert!(!limiter.take("2001:db8:0:1::2".parse().unwrap()));
        for index in 0..452 {
            let address = std::net::Ipv6Addr::new(0x2001, 0xdb8, 1, index, 0, 0, 0, 1);
            assert!(limiter.take(address.into()));
        }
        assert!(!limiter.take("2001:db8:0:2::1".parse().unwrap()));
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
        authority: Authority,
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
                Some(listener),
                store,
                &directory,
                Some(authority),
                600,
                None,
                receiver,
            )
            .await
            .unwrap();
        });
        (endpoint, stop, transport)
    }

    async fn restart_test_control(
        store: Arc<SqliteStore>,
        directory: &Path,
        db: &Path,
        stop: tokio::sync::watch::Sender<()>,
        transport: tokio::task::JoinHandle<()>,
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
        let authority = control_identity(&store, directory, true, None)
            .await
            .unwrap()
            .unwrap();
        let (endpoint, stop, transport) = test_listener(&store, directory, authority).await;
        (store, endpoint, stop, transport)
    }

    #[tokio::test]
    async fn tls_enrolment_recovers_lost_reply_and_rejects_other_claims() {
        let temp = tempfile::tempdir().unwrap();
        let db = temp.path().join("store.sqlite3");
        let store = Arc::new(
            SqliteStore::create(&db, canaveral_store::OpenOptions::default())
                .await
                .unwrap(),
        );
        let installed = store.identity();
        let loaded = canaverald::initialise_durable(
            &store,
            temp.path(),
            "Fixture",
            "Control",
            false,
            |_| Ok(()),
        )
        .await
        .unwrap();
        let bootstrap = CredentialKind::Setup
            .verifier(&loaded.setup_credential.unwrap())
            .unwrap();
        let account_id = bootstrap.setup_account_id();
        propose(
            &*store,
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
            &*store,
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
        let operator = Actor::Session(operator_session);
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
        let Outcome::V1(applied) = store
            .propose(Command::V2(CommandV2 {
                actor: operator,
                // Advance the committed clock past the 60-second token TTL.
                at: now() + 120,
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
        let (endpoint, stop, transport) = test_listener(&store, temp.path(), authority).await;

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
                Request::Enrol {
                    installation_id: installed.installation_id,
                    node_id,
                    operation_id: op,
                    previous_incarnation: None,
                    name: "Joined fixture".into(),
                    inventory: inventory.clone(),
                    mesh_public_key: "fixture-mesh".into(),
                    token: token.to_owned(),
                    proof: STANDARD.encode(key.sign(&proof_input(&exporter, &request)).unwrap()),
                    csr: STANDARD.encode(request),
                }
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
        let (store, endpoint, stop, transport) =
            restart_test_control(store, temp.path(), &db, stop, transport).await;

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

        let (store, endpoint, stop, transport) =
            restart_test_control(store, temp.path(), &db, stop, transport).await;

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
        assert_eq!(bundle, trusted);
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
        if let Ok(mut refused) =
            connect(&[endpoint], &trusted, Some((&original_key, &issued))).await
        {
            // TLS 1.3 may send the client's finished flight before receiving the
            // server's fatal alert. No authenticated response may follow.
            assert!(exchange(
                &mut refused,
                &Request::Report {
                    inventory,
                    renew: false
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
