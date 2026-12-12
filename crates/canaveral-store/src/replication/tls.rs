use super::{
    invalid, refused, unavailable, Channel, Peer, PeerIdentity, ReceiveFrames, SendFrames, Task,
    Transport, DIAL_TIMEOUT, MAX_FRAME_BYTES,
};
use rustls::{
    pki_types::{CertificateDer, PrivateKeyDer, ServerName},
    server::WebPkiClientVerifier,
    ClientConfig, RootCertStore, ServerConfig,
};
use std::{
    collections::HashMap,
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

const ALPN: &[u8] = b"canaveral-store/3";
const IDENTITY_PREFIX: &str = "urn:canaveral:store:";

/// Mutual TLS 1.3. In addition to trust chains and key possession, the lane
/// checks the identity URI from the peer's authenticated leaf certificate.
/// An open channel ends when the trust bundle changes or when either side's
/// leaf certificate expires, whichever comes first.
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
    expires: SystemTime,
}

struct Credentials {
    client: TlsConnector,
    server: TlsAcceptor,
    leaf: CertificateDer<'static>,
    key: PrivateKeyDer<'static>,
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
        let listener = TcpListener::bind(address).await?;
        Self::from_listener(listener, authorities, certificates, key)
    }

    /// Take ownership of a listener whose address is already reserved, so
    /// a port can be handed over without a release-and-rebind gap.
    pub fn from_listener(
        listener: TcpListener,
        authorities: RootCertStore,
        certificates: Vec<CertificateDer<'static>>,
        key: PrivateKeyDer<'static>,
    ) -> io::Result<Self> {
        let [leaf]: [CertificateDer<'static>; 1] =
            certificates.try_into().map_err(|_| refused())?;
        let (identity, expires) = certificate_identity(&leaf)?;
        let credentials = Credentials::new(authorities, leaf, key)?;
        let (trust_revision, _) = tokio::sync::watch::channel(0);
        Ok(Self {
            listener,
            credentials: Mutex::new(credentials),
            trust_revision,
            handshakes: Mutex::default(),
            #[cfg(test)]
            handshake_timeout: DIAL_TIMEOUT,
            #[cfg(test)]
            unknown_issuer_rejections: Default::default(),
            identity,
            expires,
        })
    }

    pub fn replace_trust_roots(&self, authorities: RootCertStore) -> io::Result<()> {
        let mut credentials = self.credentials.lock().unwrap();
        let replacement = Credentials::new(
            authorities,
            credentials.leaf.clone(),
            credentials.key.clone_key(),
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
    ) -> io::Result<Self> {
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
            .with_root_certificates(authorities)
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
        Ok(Self {
            client: TlsConnector::from(Arc::new(client)),
            server: TlsAcceptor::from(Arc::new(server)),
            leaf,
            key,
        })
    }
}

impl Transport for TlsTransport {
    fn active_leaf_pin(&self) -> Option<Vec<u8>> {
        let leaf = self.credentials.lock().unwrap().leaf.clone();
        let (_, certificate) = parse_x509_certificate(leaf.as_ref()).ok()?;
        Some(certificate.public_key().raw.to_vec())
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
            let (client, revision) = {
                let credentials = self.credentials.lock().unwrap();
                (credentials.client.clone(), self.trust_revision.subscribe())
            };
            for address in &peer.addresses {
                let Ok(socket) = TcpStream::connect(address).await else {
                    continue;
                };
                socket.set_nodelay(true)?;
                let stream = client
                    .connect(name.clone(), socket)
                    .await
                    .map_err(|_| refused())?;
                let (_, tls) = stream.get_ref();
                let (identity, expires) =
                    tls_identity(tls.peer_certificates(), tls.alpn_protocol())?;
                if identity != peer.identity {
                    return Err(refused());
                }
                return channel(identity, stream, revision, self.expires.min(expires));
            }
            Err(unavailable())
        })
    }

    fn accept(&self) -> Task<'_, io::Result<Channel>> {
        Box::pin(async move {
            let (socket, address) = self.listener.accept().await?;
            let _slot = self.permit(address.ip())?;
            let (server, revision) = {
                let credentials = self.credentials.lock().unwrap();
                (credentials.server.clone(), self.trust_revision.subscribe())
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
                    refused()
                })?;
            let (_, tls) = stream.get_ref();
            let (identity, expires) = tls_identity(tls.peer_certificates(), tls.alpn_protocol())?;
            if !self.identity.same_group(identity) {
                return Err(refused());
            }
            channel(identity, stream, revision, self.expires.min(expires))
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

fn tls_identity(
    certificates: Option<&[CertificateDer<'_>]>,
    alpn: Option<&[u8]>,
) -> io::Result<(PeerIdentity, SystemTime)> {
    if alpn != Some(ALPN) {
        return Err(refused());
    }
    let [leaf] = certificates.ok_or_else(refused)? else {
        return Err(refused());
    };
    certificate_identity(leaf)
}

/// The identity in a leaf certificate and the end of its validity.
fn certificate_identity(leaf: &CertificateDer<'_>) -> io::Result<(PeerIdentity, SystemTime)> {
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
    let not_after =
        u64::try_from(certificate.validity().not_after.timestamp()).map_err(|_| refused())?;
    Ok((identity, UNIX_EPOCH + Duration::from_secs(not_after)))
}

fn parse<'a, T: std::str::FromStr>(fields: &mut impl Iterator<Item = &'a str>) -> io::Result<T> {
    fields
        .next()
        .ok_or_else(refused)?
        .parse()
        .map_err(|_| refused())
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
