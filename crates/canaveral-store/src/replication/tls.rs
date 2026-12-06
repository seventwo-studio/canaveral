use super::{
    invalid, refused, unavailable, Channel, Peer, PeerIdentity, ReceiveFrames, SendFrames, Task,
    Transport, MAX_FRAME_BYTES,
};
use rustls::{
    pki_types::{CertificateDer, PrivateKeyDer, ServerName},
    server::WebPkiClientVerifier,
    ClientConfig, RootCertStore, ServerConfig,
};
use std::{io, net::SocketAddr, sync::Arc};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};
use tokio_rustls::{TlsAcceptor, TlsConnector};
use x509_parser::{extensions::GeneralName, parse_x509_certificate};

const ALPN: &[u8] = b"canaveral-store/1";
const IDENTITY_PREFIX: &str = "urn:canaveral:store:";

/// Mutual TLS 1.3. In addition to trust chains and key possession, the lane
/// checks the identity URI from the peer's authenticated leaf certificate.
pub struct TlsTransport {
    listener: TcpListener,
    client: TlsConnector,
    server: TlsAcceptor,
    identity: PeerIdentity,
}

impl TlsTransport {
    pub async fn bind(
        address: SocketAddr,
        authorities: RootCertStore,
        certificates: Vec<CertificateDer<'static>>,
        key: PrivateKeyDer<'static>,
    ) -> io::Result<Self> {
        let identity = certificate_identity(certificates.first().ok_or_else(refused)?)?;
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
            .with_client_auth_cert(certificates.clone(), key.clone_key())
            .map_err(|_| refused())?;
        let mut server = ServerConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&rustls::version::TLS13])
            .map_err(|_| refused())?
            .with_client_cert_verifier(client_verifier)
            .with_single_cert(certificates, key)
            .map_err(|_| refused())?;
        client.alpn_protocols = vec![ALPN.to_vec()];
        client.resumption = rustls::client::Resumption::disabled();
        server.alpn_protocols = vec![ALPN.to_vec()];
        server.send_tls13_tickets = 0;
        Ok(Self {
            listener: TcpListener::bind(address).await?,
            client: TlsConnector::from(Arc::new(client)),
            server: TlsAcceptor::from(Arc::new(server)),
            identity,
        })
    }

    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.listener.local_addr()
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
            for address in &peer.addresses {
                let Ok(socket) = TcpStream::connect(address).await else {
                    continue;
                };
                socket.set_nodelay(true)?;
                let stream = self
                    .client
                    .connect(name.clone(), socket)
                    .await
                    .map_err(|_| refused())?;
                let (_, tls) = stream.get_ref();
                let identity = tls_identity(tls.peer_certificates(), tls.alpn_protocol())?;
                if identity != peer.identity {
                    return Err(refused());
                }
                return Ok(channel(identity, stream));
            }
            Err(unavailable())
        })
    }

    fn accept(&self) -> Task<'_, io::Result<Channel>> {
        Box::pin(async move {
            let (socket, _) = self.listener.accept().await?;
            socket.set_nodelay(true)?;
            let stream = self.server.accept(socket).await.map_err(|_| refused())?;
            let (_, tls) = stream.get_ref();
            let identity = tls_identity(tls.peer_certificates(), tls.alpn_protocol())?;
            if !self.identity.same_group(identity) {
                return Err(refused());
            }
            Ok(channel(identity, stream))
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
) -> io::Result<PeerIdentity> {
    if alpn != Some(ALPN) {
        return Err(refused());
    }
    certificate_identity(
        certificates
            .and_then(|chain| chain.first())
            .ok_or_else(refused)?,
    )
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
) -> Channel {
    let (receive, send) = tokio::io::split(stream);
    Channel {
        peer: identity,
        send: Box::new(TlsSend(send)),
        receive: Box::new(TlsReceive(receive)),
    }
}

struct TlsSend<W>(W);

impl<W: AsyncWrite + Send + Unpin> SendFrames for TlsSend<W> {
    fn send(&mut self, frame: Vec<u8>) -> Task<'_, io::Result<()>> {
        Box::pin(async move {
            if frame.is_empty() || frame.len() > MAX_FRAME_BYTES {
                return Err(invalid());
            }
            self.0.write_u32(frame.len() as u32).await?;
            self.0.write_all(&frame).await?;
            self.0.flush().await
        })
    }
}

struct TlsReceive<R>(R);

impl<R: AsyncRead + Send + Unpin> ReceiveFrames for TlsReceive<R> {
    fn receive(&mut self) -> Task<'_, io::Result<Vec<u8>>> {
        Box::pin(async move {
            let size = self.0.read_u32().await? as usize;
            if size == 0 || size > MAX_FRAME_BYTES {
                return Err(invalid());
            }
            let mut frame = vec![0; size];
            self.0.read_exact(&mut frame).await?;
            Ok(frame)
        })
    }
}
