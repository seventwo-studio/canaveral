use super::{read, Refusal, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
use canaveral_domain::{Node, NodeActor, NodeState, QueryKind, Store, View};
use rustls::{
    client::{
        danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
        verify_server_cert_signed_by_trust_anchor, Resumption,
    },
    crypto::{ring::default_provider, verify_tls12_signature, verify_tls13_signature},
    pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime},
    server::{danger::ClientCertVerifier, ParsedCertificate, WebPkiClientVerifier},
    CertificateError, ClientConfig, DigitallySignedStruct, RootCertStore, ServerConfig,
    SignatureScheme,
};
use std::sync::Arc;
use uuid::Uuid;
use x509_parser::{extensions::GeneralName, parse_x509_certificate};

pub(super) const ALPN: &[u8] = b"canaveral-capability/1";

/// The leaf and private key issued for this daemon during node enrolment.
pub struct NodeCredentials {
    leaf: CertificateDer<'static>,
    key: PrivateKeyDer<'static>,
}

impl NodeCredentials {
    pub fn new(leaf: CertificateDer<'static>, key: PrivateKeyDer<'static>) -> Self {
        Self { leaf, key }
    }

    pub(super) fn verify_current_host(&self, cluster: &Cluster, target: NodeActor) -> Result<()> {
        cluster
            .verify_host(target, &self.leaf, &[], UnixTime::now())
            .map_err(|_| Refusal::TargetUnavailable)
    }

    pub(super) fn server(&self, cluster: &Cluster, protocol: &[u8]) -> Result<ServerConfig> {
        let mut config = ServerConfig::builder_with_provider(Arc::new(default_provider()))
            .with_protocol_versions(&[&rustls::version::TLS13])
            .map_err(|_| Refusal::Unavailable)?
            .with_client_cert_verifier(cluster.client_verifier()?)
            .with_single_cert(vec![self.leaf.clone()], self.key.clone_key())
            .map_err(|_| Refusal::Unavailable)?;
        config.alpn_protocols.push(protocol.to_vec());
        config.send_tls13_tickets = 0;
        Ok(config)
    }

    #[cfg(test)]
    pub(super) fn client(&self, cluster: Cluster, target: NodeActor) -> Result<ClientConfig> {
        self.client_for(cluster, target, ALPN)
    }

    pub(super) fn client_for(
        &self,
        cluster: Cluster,
        target: NodeActor,
        protocol: &[u8],
    ) -> Result<ClientConfig> {
        let mut config = ClientConfig::builder_with_provider(Arc::new(default_provider()))
            .with_protocol_versions(&[&rustls::version::TLS13])
            .map_err(|_| Refusal::Unavailable)?
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(HostVerifier { cluster, target }))
            .with_client_auth_cert(vec![self.leaf.clone()], self.key.clone_key())
            .map_err(|_| Refusal::Unavailable)?;
        config.alpn_protocols.push(protocol.to_vec());
        config.resumption = Resumption::disabled();
        Ok(config)
    }
}

pub(super) fn peer<'a>(
    negotiated: Option<&[u8]>,
    certificates: Option<&'a [CertificateDer<'static>]>,
    expected: &[u8],
) -> Result<&'a [CertificateDer<'static>]> {
    if negotiated != Some(expected) {
        return Err(Refusal::Protocol);
    }
    certificates
        .filter(|chain| !chain.is_empty())
        .ok_or(Refusal::ControlAuthorityRevoked)
}

#[derive(Debug)]
pub(super) struct Cluster {
    installation: Uuid,
    nodes: Vec<Node>,
}

impl Cluster {
    pub(super) async fn load(store: &impl Store) -> Result<Self> {
        match read(store, QueryKind::LocalCluster).await? {
            View::LocalCluster {
                installation_id,
                nodes,
            } => Ok(Self {
                installation: installation_id,
                nodes,
            }),
            _ => Err(Refusal::Unavailable),
        }
    }

    pub(super) fn host(&self, actor: NodeActor) -> Result<&Node> {
        let node = self
            .nodes
            .iter()
            .find(|node| node.id == actor.node_id)
            .ok_or(Refusal::StaleIncarnation)?;
        if node.cluster.incarnation != actor.incarnation {
            return Err(Refusal::StaleIncarnation);
        }
        if node.cluster.placement.fenced {
            return Err(Refusal::Fenced);
        }
        if node.cluster.state != NodeState::Active
            || node.cluster.roles.host.is_empty()
            || node.cluster.identity.enrolment_public_key.is_none()
        {
            return Err(Refusal::TargetUnavailable);
        }
        Ok(node)
    }

    fn roots(&self) -> Result<RootCertStore> {
        let mut roots = RootCertStore::empty();
        for node in self
            .nodes
            .iter()
            .filter(|node| node.cluster.state == NodeState::Active && node.cluster.roles.control)
        {
            if let Some(ca) = &node.cluster.control_ca {
                let certificate = STANDARD
                    .decode(ca.certificate())
                    .map_err(|_| Refusal::Unavailable)?;
                roots
                    .add(CertificateDer::from(certificate))
                    .map_err(|_| Refusal::Unavailable)?;
            }
        }
        Ok(roots)
    }

    fn client_verifier(&self) -> Result<Arc<dyn ClientCertVerifier>> {
        WebPkiClientVerifier::builder_with_provider(
            Arc::new(self.roots()?),
            Arc::new(default_provider()),
        )
        .build()
        .map_err(|_| Refusal::ControlAuthorityRevoked)
    }

    fn identity<'a>(&'a self, certificate: &CertificateDer<'_>) -> Result<&'a Node> {
        let refuse = Refusal::ControlAuthorityRevoked;
        let (remaining, certificate) =
            parse_x509_certificate(certificate.as_ref()).map_err(|_| refuse)?;
        let names = certificate
            .subject_alternative_name()
            .map_err(|_| refuse)?
            .ok_or(refuse)?;
        let [GeneralName::URI(uri)] = names.value.general_names.as_slice() else {
            return Err(refuse);
        };
        if !remaining.is_empty() || certificate.is_ca() {
            return Err(refuse);
        }
        let public_key = STANDARD.encode(certificate.public_key().raw);
        self.nodes
            .iter()
            .find(|node| {
                node.cluster.state == NodeState::Active
                    && node.cluster.identity.enrolment_public_key.as_deref()
                        == Some(public_key.as_str())
                    && *uri
                        == format!(
                            "urn:canaveral:node:{}:{}:{}",
                            self.installation, node.id, node.cluster.incarnation
                        )
            })
            .ok_or(refuse)
    }

    pub(super) fn verify_host(
        &self,
        target: NodeActor,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        time: UnixTime,
    ) -> std::result::Result<(), rustls::Error> {
        let revoked = || rustls::Error::InvalidCertificate(CertificateError::Revoked);
        let host = self.host(target).map_err(|_| revoked())?;
        let peer = self.identity(end_entity).map_err(|_| revoked())?;
        if host.id != peer.id {
            return Err(revoked());
        }
        verify_server_cert_signed_by_trust_anchor(
            &ParsedCertificate::try_from(end_entity)?,
            &self.roots().map_err(|_| revoked())?,
            intermediates,
            time,
            default_provider().signature_verification_algorithms.all,
        )?;
        Ok(())
    }

    pub(super) fn control(&self, certificates: &[CertificateDer<'_>]) -> Result<NodeActor> {
        let refuse = Refusal::ControlAuthorityRevoked;
        let (leaf, intermediates) = certificates.split_first().ok_or(refuse)?;
        let node = self.identity(leaf)?;
        if !node.cluster.roles.control || node.cluster.placement.fenced {
            return Err(refuse);
        }
        self.client_verifier()?
            .verify_client_cert(leaf, intermediates, UnixTime::now())
            .map_err(|_| refuse)?;
        Ok(NodeActor {
            node_id: node.id,
            incarnation: node.cluster.incarnation,
        })
    }
}

/// The URI and enrolled key identify the host. A DNS name would identify
/// the endpoint, which may change independently of the host incarnation.
#[derive(Debug)]
struct HostVerifier {
    cluster: Cluster,
    target: NodeActor,
}

impl ServerCertVerifier for HostVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        time: UnixTime,
    ) -> std::result::Result<ServerCertVerified, rustls::Error> {
        self.cluster
            .verify_host(self.target, end_entity, intermediates, time)?;
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls12_signature(
            message,
            cert,
            signature,
            &default_provider().signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls13_signature(
            message,
            cert,
            signature,
            &default_provider().signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        default_provider()
            .signature_verification_algorithms
            .supported_schemes()
    }
}
