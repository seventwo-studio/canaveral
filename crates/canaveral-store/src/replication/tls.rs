use super::{
    invalid, refused, unavailable, AppliedTrust, Channel, Peer, PeerIdentity, ReceiveFrames,
    SendFrames, Task, Transport, DIAL_TIMEOUT, MAX_FRAME_BYTES,
};
use rustls::{
    pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime},
    server::WebPkiClientVerifier,
    ClientConfig, RootCertStore, ServerConfig,
};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    io,
    net::{IpAddr, SocketAddr},
    sync::{Arc, Mutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};
use tokio_rustls::{TlsAcceptor, TlsConnector};
use x509_parser::{extensions::GeneralName, parse_x509_certificate};

const ALPN: &[u8] = b"canaveral-store/15";
const IDENTITY_PREFIX: &str = "urn:canaveral:store:";

/// Mutual TLS 1.3. In addition to trust chains and key possession, the lane
/// checks the identity URI from the peer's authenticated leaf certificate.
pub struct TlsTransport {
    listener: TcpListener,
    credentials: Mutex<Credentials>,
    trust_revision: tokio::sync::watch::Sender<u64>,
    handshakes: Mutex<HashMap<IpAddr, usize>>,
    #[cfg(test)]
    pub(super) handshake_timeout: Duration,
    #[cfg(test)]
    unknown_issuer_rejections: std::sync::atomic::AtomicUsize,
    identity: PeerIdentity,
}

/// Exact enrolled public keys (DER SubjectPublicKeyInfo), scoped to the node's
/// installation, incarnation and epoch. Omitted peers cannot open a channel.
pub type EnrolledPeers = HashMap<PeerIdentity, Vec<u8>>;

struct Credentials {
    client: TlsConnector,
    server: TlsAcceptor,
    leaf: CertificateDer<'static>,
    key: PrivateKeyDer<'static>,
    enrolled: Option<Arc<EnrolledPeers>>,
    applied: Option<Arc<AppliedTrust>>,
    roots: RootCertStore,
    expires: SystemTime,
}

struct Handshake<'a> {
    handshakes: &'a Mutex<HashMap<IpAddr, usize>>,
    source: IpAddr,
}

impl Drop for Handshake<'_> {
    fn drop(&mut self) {
        let mut active = self.handshakes.lock().unwrap();
        let count = active
            .get_mut(&self.source)
            .expect("acquired handshake slot");
        *count -= 1;
        if *count == 0 {
            active.remove(&self.source);
        }
    }
}

impl TlsTransport {
    pub async fn bind(
        address: SocketAddr,
        authorities: RootCertStore,
        certificates: Vec<CertificateDer<'static>>,
        key: PrivateKeyDer<'static>,
    ) -> io::Result<Self> {
        let [leaf]: [CertificateDer<'static>; 1] =
            certificates.try_into().map_err(|_| refused())?;
        let listener = TcpListener::bind(address).await?;
        Self::from_credentials_listener(listener, authorities, leaf, key, None)
    }

    pub async fn bind_enrolled(
        address: SocketAddr,
        authorities: RootCertStore,
        leaf: CertificateDer<'static>,
        key: PrivateKeyDer<'static>,
        enrolled: EnrolledPeers,
    ) -> io::Result<Self> {
        let listener = TcpListener::bind(address).await?;
        Self::from_enrolled_listener(listener, authorities, leaf, key, enrolled)
    }

    /// Take ownership of a listener whose address is already reserved.
    pub fn from_enrolled_listener(
        listener: TcpListener,
        authorities: RootCertStore,
        leaf: CertificateDer<'static>,
        key: PrivateKeyDer<'static>,
        enrolled: EnrolledPeers,
    ) -> io::Result<Self> {
        Self::from_credentials_listener(listener, authorities, leaf, key, Some(Arc::new(enrolled)))
    }

    pub fn from_listener(
        listener: TcpListener,
        authorities: RootCertStore,
        certificates: Vec<CertificateDer<'static>>,
        key: PrivateKeyDer<'static>,
    ) -> io::Result<Self> {
        let [leaf]: [CertificateDer<'static>; 1] =
            certificates.try_into().map_err(|_| refused())?;
        Self::from_credentials_listener(listener, authorities, leaf, key, None)
    }
    fn from_credentials_listener(
        listener: TcpListener,
        authorities: RootCertStore,
        leaf: CertificateDer<'static>,
        key: PrivateKeyDer<'static>,
        enrolled: Option<Arc<EnrolledPeers>>,
    ) -> io::Result<Self> {
        let identity = certificate_identity(&leaf)?;
        let credentials = Credentials::new(authorities, leaf, key, enrolled, None)?;
        let (trust_revision, _) = tokio::sync::watch::channel(0);
        Ok(Self {
            listener,
            credentials: Mutex::new(credentials),
            trust_revision,
            handshakes: Mutex::default(),
            identity,
            #[cfg(test)]
            handshake_timeout: DIAL_TIMEOUT,
            #[cfg(test)]
            unknown_issuer_rejections: Default::default(),
        })
    }

    /// Configure an empty learner using an admission checkpoint whose
    /// quorum proof the daemon has verified against its pinned anchor.
    pub fn pin_seed_issuers(
        &self,
        admission: &super::Configuration,
        authorities: &BTreeMap<uuid::Uuid, canaveral_domain::PublicControlCa>,
    ) -> io::Result<()> {
        if admission.revision.is_none()
            || admission
                .learners
                .get(&self.identity.node_id)
                .is_none_or(|peer| peer.identity != self.identity)
        {
            return Err(refused());
        }
        let pins = admission.seed_pins().map_err(|_| refused())?;
        if pins.is_empty() || pins.keys().any(|peer| !self.identity.same_group(*peer)) {
            return Err(refused());
        }
        let issuers = pins
            .into_keys()
            .map(|identity| {
                authorities
                    .get(&identity.node_id)
                    .cloned()
                    .map(|authority| (identity.node_id, (identity, authority)))
                    .ok_or_else(refused)
            })
            .collect::<io::Result<_>>()?;
        let mut credentials = self.credentials.lock().unwrap();
        if credentials.enrolled.is_none() || credentials.applied.is_some() {
            return Err(refused());
        }
        self.install_trust(
            &mut credentials,
            &AppliedTrust {
                revision: admission.revision,
                issuers,
                pending_learner: None,
                endpoints: Default::default(),
                leaf_pins: admission.leaf_pins.clone(),
                alternate_leaf_pins: admission.alternate_leaf_pins.clone(),
                staged_key: None,
            },
        )
    }

    fn install_trust(&self, credentials: &mut Credentials, trust: &AppliedTrust) -> io::Result<()> {
        let mut authorities = RootCertStore::empty();
        for (_, authority) in trust.issuers.values().chain(trust.pending_learner.iter()) {
            authorities
                .add(CertificateDer::from(authority.certificate_der()))
                .map_err(|_| refused())?;
        }
        let replacement = Credentials::new(
            authorities,
            credentials.leaf.clone(),
            credentials.key.clone_key(),
            credentials.enrolled.clone(),
            Some(Arc::new(trust.clone())),
        )?;
        *credentials = replacement;
        self.trust_revision
            .send_modify(|value| *value = value.wrapping_add(1));
        Ok(())
    }

    pub fn replace_trust_roots(&self, authorities: RootCertStore) -> io::Result<()> {
        let mut credentials = self.credentials.lock().unwrap();
        let replacement = Credentials::new(
            if credentials.applied.is_some() {
                credentials.roots.clone()
            } else {
                authorities
            },
            credentials.leaf.clone(),
            credentials.key.clone_key(),
            credentials.enrolled.clone(),
            credentials.applied.clone(),
        )?;
        *credentials = replacement;
        self.trust_revision
            .send_modify(|value| *value = value.wrapping_add(1));
        Ok(())
    }

    /// Atomically renew the local certificate and update all peer pins and
    /// roots. Existing channels close when they observe the new generation.
    pub fn replace_enrolment(
        &self,
        authorities: RootCertStore,
        leaf: CertificateDer<'static>,
        key: PrivateKeyDer<'static>,
        enrolled: EnrolledPeers,
    ) -> io::Result<()> {
        if certificate_identity(&leaf)? != self.identity {
            return Err(refused());
        }
        let mut credentials = self.credentials.lock().unwrap();
        if let Some(primary) = credentials
            .applied
            .as_ref()
            .and_then(|trust| trust.leaf_pins.get(&self.identity.node_id))
        {
            if leaf_spki(&leaf)? != *primary {
                return Err(refused());
            }
        }
        let replacement = Credentials::new(
            if credentials.applied.is_some() {
                credentials.roots.clone()
            } else {
                authorities
            },
            leaf,
            key,
            Some(Arc::new(enrolled)),
            credentials.applied.clone(),
        )?;
        *credentials = replacement;
        self.trust_revision
            .send_modify(|value| *value = value.wrapping_add(1));
        Ok(())
    }

    fn permit(&self, source: IpAddr) -> io::Result<Handshake<'_>> {
        let mut active = self.handshakes.lock().unwrap();
        let count = active.entry(source).or_default();
        if *count >= 2 {
            return Err(unavailable());
        }
        *count += 1;
        Ok(Handshake {
            handshakes: &self.handshakes,
            source,
        })
    }

    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.listener.local_addr()
    }
    #[cfg(test)]
    pub(super) fn active_handshakes(&self) -> usize {
        self.handshakes.lock().unwrap().values().sum()
    }

    #[cfg(test)]
    pub(super) fn unknown_issuer_rejections(&self) -> usize {
        self.unknown_issuer_rejections
            .load(std::sync::atomic::Ordering::Relaxed)
    }
}

impl Credentials {
    fn new(
        authorities: RootCertStore,
        leaf: CertificateDer<'static>,
        key: PrivateKeyDer<'static>,
        enrolled: Option<Arc<EnrolledPeers>>,
        applied: Option<Arc<AppliedTrust>>,
    ) -> io::Result<Self> {
        let enrolled = match (&enrolled, &applied) {
            (Some(pins), Some(trust)) => {
                let mut pins = pins.as_ref().clone();
                pins.retain(|identity, _| {
                    trust
                        .issuers
                        .get(&identity.node_id)
                        .is_some_and(|(peer, _)| peer == identity)
                        || trust
                            .pending_learner
                            .as_ref()
                            .is_some_and(|(peer, _)| peer == identity)
                });
                for (peer, _) in trust.issuers.values().chain(trust.pending_learner.iter()) {
                    if let Some(pin) = trust.leaf_pins.get(&peer.node_id) {
                        pins.insert(*peer, pin.clone());
                    }
                }
                Some(Arc::new(pins))
            }
            _ => enrolled,
        };
        if let Some(peers) = &enrolled {
            let distinct_keys: HashSet<_> = peers.values().collect();
            if distinct_keys.len() != peers.len() {
                return Err(refused());
            }
        }
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let client_verifier = WebPkiClientVerifier::builder_with_provider(
            Arc::new(authorities.clone()),
            provider.clone(),
        )
        .build()
        .map_err(|_| refused())?;
        let mut client = ClientConfig::builder_with_provider(provider.clone())
            .with_protocol_versions(&[&rustls::version::TLS13])
            .map_err(|_| refused())?
            .with_root_certificates(authorities.clone())
            .with_client_auth_cert(vec![leaf.clone()], key.clone_key())
            .map_err(|_| refused())?;
        let mut server = ServerConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&rustls::version::TLS13])
            .map_err(|_| refused())?
            .with_client_cert_verifier(client_verifier)
            .with_single_cert(vec![leaf.clone()], key.clone_key())
            .map_err(|_| refused())?;
        client.alpn_protocols = vec![ALPN.to_vec()];
        client.resumption = rustls::client::Resumption::disabled();
        server.alpn_protocols = vec![ALPN.to_vec()];
        server.send_tls13_tickets = 0;
        let expires = certificate_expiry(&leaf)?;
        Ok(Self {
            client: TlsConnector::from(Arc::new(client)),
            server: TlsAcceptor::from(Arc::new(server)),
            leaf,
            key,
            enrolled,
            applied,
            roots: authorities,
            expires,
        })
    }
}

impl Transport for TlsTransport {
    fn apply_trust(&self, trust: &AppliedTrust) -> io::Result<()> {
        let mut credentials = self.credentials.lock().unwrap();
        if credentials.enrolled.is_none()
            || (credentials.applied.is_none() && trust.issuers.is_empty())
        {
            return Ok(());
        }
        if let Some(primary) = trust.leaf_pins.get(&self.identity.node_id) {
            let current = leaf_spki(&credentials.leaf)?;
            let old = trust.alternate_leaf_pins.get(&self.identity.node_id);
            if current != *primary
                && (trust.staged_key == Some(self.identity.node_id) || old != Some(&current))
            {
                return Err(refused());
            }
        }
        self.install_trust(&mut credentials, trust)
    }

    fn active_leaf_pin(&self) -> Option<Vec<u8>> {
        leaf_spki(&self.credentials.lock().unwrap().leaf).ok()
    }

    fn identity(&self) -> PeerIdentity {
        self.identity
    }

    fn open<'a>(&'a self, peer: &'a Peer) -> Task<'a, io::Result<Channel>> {
        Box::pin(async move {
            if !self.identity.same_group(peer.identity) || !peer.identity.valid() {
                return Err(refused());
            }
            let name = ServerName::try_from(peer.identity.certificate_dns_name())
                .map_err(|_| refused())?;
            let (client, enrolled, applied, revision, own_expiry) = {
                let credentials = self.credentials.lock().unwrap();
                (
                    credentials.client.clone(),
                    credentials.enrolled.clone(),
                    credentials.applied.clone(),
                    self.trust_revision.subscribe(),
                    credentials.expires,
                )
            };
            if enrolled
                .as_ref()
                .is_some_and(|peers| !peers.contains_key(&peer.identity))
            {
                return Err(refused());
            }
            for address in &peer.addresses {
                let Ok(socket) = TcpStream::connect(address).await else {
                    continue;
                };
                socket.set_nodelay(true)?;
                let stream = client
                    .connect(name.clone(), socket)
                    .await
                    .map_err(handshake_error)?;
                let (_, tls) = stream.get_ref();
                let identity = tls_identity(
                    tls.peer_certificates(),
                    tls.alpn_protocol(),
                    enrolled.as_deref(),
                    applied.as_deref(),
                )?;
                if identity != peer.identity {
                    return Err(refused());
                }
                verify_issuer(
                    identity,
                    tls.peer_certificates(),
                    applied.as_deref(),
                    Some(&name),
                )?;
                let expires = own_expiry.min(certificate_expiry(
                    &tls.peer_certificates().ok_or_else(refused)?[0],
                )?);
                return channel(identity, stream, revision, expires);
            }
            Err(unavailable())
        })
    }

    fn accept(&self) -> Task<'_, io::Result<Channel>> {
        Box::pin(async move {
            let (socket, address) = self.listener.accept().await?;
            let _slot = self.permit(address.ip())?;
            let (server, enrolled, applied, revision, own_expiry) = {
                let credentials = self.credentials.lock().unwrap();
                (
                    credentials.server.clone(),
                    credentials.enrolled.clone(),
                    credentials.applied.clone(),
                    self.trust_revision.subscribe(),
                    credentials.expires,
                )
            };
            socket.set_nodelay(true)?;
            #[cfg(not(test))]
            let handshake_timeout = DIAL_TIMEOUT;
            #[cfg(test)]
            let handshake_timeout = self.handshake_timeout;
            let stream = tokio::time::timeout(handshake_timeout, server.accept(socket))
                .await
                .map_err(|_| io::ErrorKind::TimedOut)?
                .map_err(|_error| {
                    #[cfg(test)]
                    if matches!(
                        _error.get_ref().and_then(|error| error.downcast_ref()),
                        Some(rustls::Error::InvalidCertificate(
                            rustls::CertificateError::UnknownIssuer
                        ))
                    ) {
                        self.unknown_issuer_rejections
                            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    }
                    handshake_error(_error)
                })?;

            let (_, tls) = stream.get_ref();
            let identity = tls_identity(
                tls.peer_certificates(),
                tls.alpn_protocol(),
                enrolled.as_deref(),
                applied.as_deref(),
            )?;
            if !self.identity.same_group(identity) {
                return Err(refused());
            }
            verify_issuer(identity, tls.peer_certificates(), applied.as_deref(), None)?;
            let expires = own_expiry.min(certificate_expiry(
                &tls.peer_certificates().ok_or_else(refused)?[0],
            )?);
            channel(identity, stream, revision, expires)
        })
    }
}

impl PeerIdentity {
    pub fn certificate_dns_name(self) -> String {
        format!("node-{}.canaveral.invalid", self.node_id)
    }

    pub fn certificate_uri(self) -> String {
        format!(
            "{IDENTITY_PREFIX}{}:{}:{}:{}",
            self.installation_id, self.node_id, self.incarnation, self.epoch
        )
    }
}

fn verify_issuer(
    identity: PeerIdentity,
    certificates: Option<&[CertificateDer<'_>]>,
    trust: Option<&AppliedTrust>,
    server_name: Option<&ServerName<'_>>,
) -> io::Result<()> {
    use rustls::client::danger::ServerCertVerifier;
    let Some(trust) = trust else { return Ok(()) };
    let (_, ca) = trust
        .issuers
        .get(&identity.node_id)
        .or_else(|| {
            trust
                .pending_learner
                .as_ref()
                .filter(|(peer, _)| *peer == identity)
        })
        .filter(|(peer, _)| *peer == identity)
        .ok_or_else(refused)?;
    let [leaf] = certificates.ok_or_else(refused)? else {
        return Err(refused());
    };
    if let Some(pin) = trust.leaf_pins.get(&identity.node_id) {
        let (_, certificate) = parse_x509_certificate(leaf.as_ref()).map_err(|_| refused())?;
        if certificate.public_key().raw != pin
            && trust
                .alternate_leaf_pins
                .get(&identity.node_id)
                .map(Vec::as_slice)
                != Some(certificate.public_key().raw)
        {
            return Err(refused());
        }
    }
    let mut roots = RootCertStore::empty();
    roots
        .add(CertificateDer::from(ca.certificate_der()))
        .map_err(|_| refused())?;
    if let Some(name) = server_name {
        rustls::client::WebPkiServerVerifier::builder(Arc::new(roots))
            .build()
            .map_err(|_| refused())?
            .verify_server_cert(leaf, &[], name, &[], UnixTime::now())
            .map_err(|_| refused())?;
    } else {
        WebPkiClientVerifier::builder(Arc::new(roots))
            .build()
            .map_err(|_| refused())?
            .verify_client_cert(leaf, &[], UnixTime::now())
            .map_err(|_| refused())?;
    }
    Ok(())
}

fn protocol_mismatch() -> io::Error {
    io::Error::new(
        io::ErrorKind::Unsupported,
        "incompatible replication protocol version",
    )
}

fn handshake_error(error: io::Error) -> io::Error {
    match error
        .get_ref()
        .and_then(|source| source.downcast_ref::<rustls::Error>())
    {
        Some(
            rustls::Error::NoApplicationProtocol
            | rustls::Error::AlertReceived(rustls::AlertDescription::NoApplicationProtocol),
        ) => protocol_mismatch(),
        _ => refused(),
    }
}

fn tls_identity(
    certificates: Option<&[CertificateDer<'_>]>,
    alpn: Option<&[u8]>,
    enrolled: Option<&EnrolledPeers>,
    trust: Option<&AppliedTrust>,
) -> io::Result<PeerIdentity> {
    if alpn != Some(ALPN) {
        return Err(protocol_mismatch());
    }
    let [leaf] = certificates.ok_or_else(refused)? else {
        return Err(refused());
    };
    let identity = certificate_identity(leaf)?;
    if let Some(peers) = enrolled {
        let (_, certificate) = parse_x509_certificate(leaf.as_ref()).map_err(|_| refused())?;
        let pin = certificate.public_key().raw;
        let alternate = trust
            .and_then(|trust| trust.alternate_leaf_pins.get(&identity.node_id))
            .map(Vec::as_slice);
        if !peers.contains_key(&identity)
            || (peers.get(&identity).map(Vec::as_slice) != Some(pin) && alternate != Some(pin))
        {
            return Err(refused());
        }
    }
    Ok(identity)
}

fn leaf_spki(leaf: &CertificateDer<'_>) -> io::Result<Vec<u8>> {
    let (_, parsed) = parse_x509_certificate(leaf.as_ref()).map_err(|_| refused())?;
    Ok(parsed.public_key().raw.to_vec())
}

fn certificate_identity(leaf: &CertificateDer<'_>) -> io::Result<PeerIdentity> {
    let (tail, certificate) = parse_x509_certificate(leaf.as_ref()).map_err(|_| refused())?;
    if !tail.is_empty() {
        return Err(refused());
    }
    let names = certificate
        .subject_alternative_name()
        .map_err(|_| refused())?
        .ok_or_else(refused)?;
    let mut identities = names
        .value
        .general_names
        .iter()
        .filter_map(|name| match name {
            GeneralName::URI(uri) => uri.strip_prefix(IDENTITY_PREFIX),
            _ => None,
        });
    let mut fields = identities.next().ok_or_else(refused)?.split(':');
    let identity = PeerIdentity {
        installation_id: parse(&mut fields)?,
        node_id: parse(&mut fields)?,
        incarnation: parse(&mut fields)?,
        epoch: parse(&mut fields)?,
    };
    if fields.next().is_some() || identities.next().is_some() || !identity.valid() {
        return Err(refused());
    }
    Ok(identity)
}

fn parse<'a, T: std::str::FromStr>(fields: &mut impl Iterator<Item = &'a str>) -> io::Result<T> {
    fields
        .next()
        .ok_or_else(refused)?
        .parse()
        .map_err(|_| refused())
}

fn certificate_expiry(leaf: &CertificateDer<'_>) -> io::Result<SystemTime> {
    let (tail, certificate) = parse_x509_certificate(leaf.as_ref()).map_err(|_| refused())?;
    if !tail.is_empty() {
        return Err(refused());
    }
    let seconds =
        u64::try_from(certificate.validity().not_after.timestamp()).map_err(|_| refused())?;
    Ok(UNIX_EPOCH + Duration::from_secs(seconds))
}

fn channel(
    identity: PeerIdentity,
    stream: impl AsyncRead + AsyncWrite + Send + 'static,
    revision: tokio::sync::watch::Receiver<u64>,
    expires: SystemTime,
) -> io::Result<Channel> {
    let lifetime = Lifetime::new(revision, expires)?;
    let (receive, send) = tokio::io::split(stream);
    Ok(Channel {
        peer: identity,
        send: Box::new(TlsSend(send, lifetime.clone())),
        receive: Box::new(TlsReceive(receive, lifetime)),
    })
}

/// How long an authenticated channel stays usable: until the trust bundle
/// changes or the earlier of the two leaf certificates expires.
#[derive(Clone)]
struct Lifetime {
    revision: tokio::sync::watch::Receiver<u64>,
    expires: SystemTime,
    deadline: tokio::time::Instant,
}

impl Lifetime {
    fn new(revision: tokio::sync::watch::Receiver<u64>, expires: SystemTime) -> io::Result<Self> {
        let remaining = expires
            .duration_since(SystemTime::now())
            .map_err(|_| refused())?;
        let now = tokio::time::Instant::now();
        let lifetime = Self {
            revision,
            expires,
            // Far enough for any certificate; the wall clock is rechecked on use.
            deadline: now
                .checked_add(remaining)
                .unwrap_or_else(|| now + Duration::from_secs(365 * 24 * 60 * 60)),
        };
        lifetime.check()?;
        Ok(lifetime)
    }

    fn check(&self) -> io::Result<()> {
        if !matches!(self.revision.has_changed(), Ok(false))
            || SystemTime::now() >= self.expires
            || tokio::time::Instant::now() >= self.deadline
        {
            return Err(refused());
        }
        Ok(())
    }

    /// Resolves when the channel must close.
    async fn ended(&mut self) {
        tokio::select! {
            _ = self.revision.changed() => {}
            () = tokio::time::sleep_until(self.deadline) => {}
        }
    }
}

struct TlsSend<W>(W, Lifetime);

impl<W: AsyncWrite + Send + Unpin> SendFrames for TlsSend<W> {
    fn send(&mut self, frame: Vec<u8>) -> Task<'_, io::Result<()>> {
        Box::pin(async move {
            let Self(stream, lifetime) = self;
            lifetime.check()?;
            if frame.is_empty() || frame.len() > MAX_FRAME_BYTES {
                return Err(invalid());
            }
            // The whole frame races the channel's end: a peer that stops
            // reading cannot hold a write open past expiry.
            tokio::select! {
                biased;
                () = lifetime.ended() => return Err(refused()),
                result = async {
                    stream.write_u32(frame.len() as u32).await?;
                    stream.write_all(&frame).await?;
                    stream.flush().await
                } => result?,
            }
            lifetime.check()
        })
    }
}

struct TlsReceive<R>(R, Lifetime);

impl<R: AsyncRead + Send + Unpin> ReceiveFrames for TlsReceive<R> {
    fn receive(&mut self) -> Task<'_, io::Result<Vec<u8>>> {
        self.receive_frame(&super::TokioClock, super::FRAME_TIMEOUT)
    }

    fn receive_frame<'a>(
        &'a mut self,
        clock: &'a dyn super::Clock,
        timeout: std::time::Duration,
    ) -> Task<'a, io::Result<Vec<u8>>> {
        Box::pin(async move {
            let Self(stream, lifetime) = self;
            let mut size = [0; 4];
            lifetime.check()?;
            tokio::select! {
                biased;
                () = lifetime.ended() => return Err(refused()),
                result = stream.read_exact(&mut size[..1]) => { result?; }
            }
            // The rest of the frame races both the frame deadline and the
            // channel's end, so a stalled peer cannot keep a frame open past
            // expiry.
            let frame = tokio::select! {
                biased;
                () = lifetime.ended() => return Err(refused()),
                result = super::deadline(clock, timeout, async {
                    stream.read_exact(&mut size[1..]).await?;
                    let size = u32::from_be_bytes(size) as usize;
                    if size == 0 || size > MAX_FRAME_BYTES {
                        return Err(invalid());
                    }
                    let mut frame = vec![0; size];
                    stream.read_exact(&mut frame).await?;
                    Ok(frame)
                }) => result?,
            };
            lifetime.check()?;
            Ok(frame)
        })
    }
}
