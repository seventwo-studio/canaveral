use super::{
    invalid, refused, unavailable, Channel, Peer, PeerIdentity, ReceiveFrames, SendFrames, Task,
    Transport, MAX_FRAME_BYTES,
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
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};
use tokio_rustls::{TlsAcceptor, TlsConnector};
use x509_parser::{extensions::GeneralName, parse_x509_certificate};

const ALPN: &[u8] = b"canaveral-store/2";
const IDENTITY_PREFIX: &str = "urn:canaveral:store:";

/// Mutual TLS 1.3. In addition to trust chains and key possession, the lane
/// checks the identity URI from the peer's authenticated leaf certificate.
pub struct TlsTransport {
    listener: TcpListener,
    credentials: Mutex<Credentials>,
    trust_revision: tokio::sync::watch::Sender<u64>,
    handshakes: Mutex<HashMap<IpAddr, usize>>,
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
        Self::bind_with_peers(address, authorities, certificates, key, None).await
    }

    pub async fn bind_enrolled(
        address: SocketAddr,
        authorities: RootCertStore,
        leaf: CertificateDer<'static>,
        key: PrivateKeyDer<'static>,
        enrolled: EnrolledPeers,
    ) -> io::Result<Self> {
        Self::bind_with_peers(
            address,
            authorities,
            vec![leaf],
            key,
            Some(Arc::new(enrolled)),
        )
        .await
    }

    async fn bind_with_peers(
        address: SocketAddr,
        authorities: RootCertStore,
        certificates: Vec<CertificateDer<'static>>,
        key: PrivateKeyDer<'static>,
        enrolled: Option<Arc<EnrolledPeers>>,
    ) -> io::Result<Self> {
        let [leaf]: [CertificateDer<'static>; 1] =
            certificates.try_into().map_err(|_| refused())?;
        let identity = certificate_identity(&leaf)?;
        let credentials = Credentials::new(authorities, leaf, key, enrolled)?;
        let (trust_revision, _) = tokio::sync::watch::channel(0);
        Ok(Self {
            listener: TcpListener::bind(address).await?,
            credentials: Mutex::new(credentials),
            trust_revision,
            handshakes: Mutex::default(),
            identity,
        })
    }

    pub fn replace_trust_roots(&self, authorities: RootCertStore) -> io::Result<()> {
        let mut credentials = self.credentials.lock().unwrap();
        let replacement = Credentials::new(
            authorities,
            credentials.leaf.clone(),
            credentials.key.clone_key(),
            credentials.enrolled.clone(),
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
        let replacement = Credentials::new(authorities, leaf, key, Some(Arc::new(enrolled)))?;
        let mut credentials = self.credentials.lock().unwrap();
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
}

impl Credentials {
    fn new(
        authorities: RootCertStore,
        leaf: CertificateDer<'static>,
        key: PrivateKeyDer<'static>,
        enrolled: Option<Arc<EnrolledPeers>>,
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
            enrolled,
        })
    }
}

impl Transport for TlsTransport {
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
            let (client, enrolled, revision) = {
                let credentials = self.credentials.lock().unwrap();
                (
                    credentials.client.clone(),
                    credentials.enrolled.clone(),
                    self.trust_revision.subscribe(),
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
                    .map_err(|_| refused())?;
                let (_, tls) = stream.get_ref();
                let identity = tls_identity(
                    tls.peer_certificates(),
                    tls.alpn_protocol(),
                    enrolled.as_deref(),
                )?;
                if identity != peer.identity {
                    return Err(refused());
                }
                return channel(identity, stream, revision);
            }
            Err(unavailable())
        })
    }

    fn accept(&self) -> Task<'_, io::Result<Channel>> {
        Box::pin(async move {
            let (socket, address) = self.listener.accept().await?;
            let _slot = self.permit(address.ip())?;
            let (server, enrolled, revision) = {
                let credentials = self.credentials.lock().unwrap();
                (
                    credentials.server.clone(),
                    credentials.enrolled.clone(),
                    self.trust_revision.subscribe(),
                )
            };
            socket.set_nodelay(true)?;
            let stream = server.accept(socket).await.map_err(|_| refused())?;
            let (_, tls) = stream.get_ref();
            let identity = tls_identity(
                tls.peer_certificates(),
                tls.alpn_protocol(),
                enrolled.as_deref(),
            )?;
            if !self.identity.same_group(identity) {
                return Err(refused());
            }
            channel(identity, stream, revision)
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
    enrolled: Option<&EnrolledPeers>,
) -> io::Result<PeerIdentity> {
    if alpn != Some(ALPN) {
        return Err(refused());
    }
    let [leaf] = certificates.ok_or_else(refused)? else {
        return Err(refused());
    };
    let identity = certificate_identity(leaf)?;
    if let Some(peers) = enrolled {
        let (_, certificate) = parse_x509_certificate(leaf.as_ref()).map_err(|_| refused())?;
        if peers.get(&identity).map(Vec::as_slice) != Some(certificate.public_key().raw) {
            return Err(refused());
        }
    }
    Ok(identity)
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

fn channel(
    identity: PeerIdentity,
    stream: impl AsyncRead + AsyncWrite + Send + 'static,
    revision: tokio::sync::watch::Receiver<u64>,
) -> io::Result<Channel> {
    current_trust(&revision)?;
    let (receive, send) = tokio::io::split(stream);
    Ok(Channel {
        peer: identity,
        send: Box::new(TlsSend(send, revision.clone())),
        receive: Box::new(TlsReceive(receive, revision)),
    })
}

fn current_trust(revision: &tokio::sync::watch::Receiver<u64>) -> io::Result<()> {
    if !matches!(revision.has_changed(), Ok(false)) {
        return Err(refused());
    }
    Ok(())
}

struct TlsSend<W>(W, tokio::sync::watch::Receiver<u64>);

impl<W: AsyncWrite + Send + Unpin> SendFrames for TlsSend<W> {
    fn send(&mut self, frame: Vec<u8>) -> Task<'_, io::Result<()>> {
        Box::pin(async move {
            current_trust(&self.1)?;
            if frame.is_empty() || frame.len() > MAX_FRAME_BYTES {
                return Err(invalid());
            }
            self.0.write_u32(frame.len() as u32).await?;
            self.0.write_all(&frame).await?;
            self.0.flush().await?;
            current_trust(&self.1)
        })
    }
}

struct TlsReceive<R>(R, tokio::sync::watch::Receiver<u64>);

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
            let mut size = [0; 4];
            current_trust(&self.1)?;
            tokio::select! {
                biased;
                _ = self.1.changed() => return Err(refused()),
                result = self.0.read_exact(&mut size[..1]) => { result?; }
            }
            super::deadline(clock, timeout, async {
                self.0.read_exact(&mut size[1..]).await?;
                let size = u32::from_be_bytes(size) as usize;
                if size == 0 || size > MAX_FRAME_BYTES {
                    return Err(invalid());
                }
                let mut frame = vec![0; size];
                self.0.read_exact(&mut frame).await?;
                current_trust(&self.1)?;
                Ok(frame)
            })
            .await
        })
    }
}
