use crate::{local, local_cli::Failure, private_file};
use base64::{
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
    Engine,
};
use canaveral_domain::*;
use canaveral_store::replication::PeerIdentity;
use canaverald::control_proof::{Checkpoint, Position, Proof};
use rcgen::{CertificateParams, DnType, KeyPair, PublicKeyData, SigningKey};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::{
    io::Read,
    net::SocketAddr,
    path::Path,
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use time::OffsetDateTime;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use uuid::Uuid;

mod control;
pub(crate) mod executor;
mod first_placement;
mod ingress;
mod member;
pub(crate) mod mesh;
mod output;
pub(crate) mod placement;
mod renewal;
pub(crate) use control::replica::BootstrapReplica;
pub(crate) use control::{listen, run_local_mesh, Listener};
#[cfg(test)]
use member::recover_fixture;
pub(crate) use member::{join, lock_state, run_member, Join, MemberState};

#[derive(Debug)]
pub(crate) enum HostEnrolmentFailure {
    Retry(Failure),
    Stop(Failure),
}

impl From<Failure> for HostEnrolmentFailure {
    fn from(error: Failure) -> Self {
        Self::Stop(error)
    }
}

const FILE: &str = "node-enrolment.json";
const SERVER_NAME: &str = "canaveral-enrolment";
const EXPORTER: &[u8] = b"EXPORTER-Canaveral-Node-Enrolment-v1";
const REQUEST_LIMIT: usize = 16 * 1024;
const REPLY_LIMIT: usize = 128 * 1024;
const DEADLINE: Duration = Duration::from_secs(8);
const REPORT_INTERVAL: Duration = Duration::from_secs(15);
const MIN_HEARTBEAT: Duration = Duration::from_secs(5);
const CLOCK_SKEW_SECONDS: u64 = 60;
// This package has no epoch-changing recovery operation.
const EPOCH: u64 = 1;
pub(crate) const CERTIFICATE_SECONDS: u64 = 12 * 3600;
pub(crate) const RENEW_BEFORE_SECONDS: u64 = 2 * 3600;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub(crate) struct Offer {
    pub installation_id: Uuid,
    pub endpoints: Vec<SocketAddr>,
    pub authorities: Vec<PublicControlCa>,
    pub token: String,
}

impl Offer {
    #[cfg(test)]
    pub fn encode(&self) -> Result<String, Failure> {
        self.validate()?;
        let data = serde_json::to_vec(self).map_err(|_| local("could not encode join string"))?;
        if data.len() > REPLY_LIMIT {
            return Err(local("join string exceeds the size limit"));
        }
        Ok(format!("cnv1.{}", URL_SAFE_NO_PAD.encode(data)))
    }

    fn decode(text: &str) -> Result<Self, Failure> {
        let invalid = || local("invalid join string");
        let text = text.trim().strip_prefix("cnv1.").ok_or_else(invalid)?;
        if text.len() > REPLY_LIMIT.div_ceil(3) * 4 {
            return Err(invalid());
        }
        let bytes = URL_SAFE_NO_PAD.decode(text).map_err(|_| invalid())?;
        let result: Self = serde_json::from_slice(&bytes).map_err(|_| invalid())?;
        result.validate()?;
        Ok(result)
    }

    fn validate(&self) -> Result<(), Failure> {
        if self.endpoints.is_empty()
            || self.endpoints.len() > 16
            || self.authorities.is_empty()
            || self
                .endpoints
                .iter()
                .any(|addr| addr.port() == 0 || addr.ip().is_unspecified())
            || CredentialKind::Join.verifier(&self.token).is_err()
        {
            return Err(local("invalid join string"));
        }
        Ok(())
    }
}

#[cfg(test)]
#[test]
fn join_string_matches_shared_wire_golden() {
    #[derive(Deserialize)]
    struct Fixture {
        offer: Offer,
        encoded: String,
        #[serde(default, rename = "invalidEndpoints")]
        invalid_endpoints: Vec<String>,
    }

    let fixture: Fixture =
        serde_json::from_str(include_str!("../../../api/fixtures/join-string-v1.json")).unwrap();
    assert_eq!(fixture.offer.encode().unwrap(), fixture.encoded);
    assert_eq!(
        Offer::decode(&fixture.encoded).unwrap().encode().unwrap(),
        fixture.encoded
    );
    for endpoint in fixture.invalid_endpoints {
        let mut offer = serde_json::to_value(&fixture.offer).unwrap();
        offer["endpoints"] = serde_json::json!([endpoint]);
        let encoded = format!(
            "cnv1.{}",
            URL_SAFE_NO_PAD.encode(serde_json::to_vec(&offer).unwrap())
        );
        assert!(
            Offer::decode(&encoded).is_err(),
            "accepted invalid endpoint {endpoint:?}"
        );
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct SubjectId {
    installation_id: Uuid,
    node_id: Uuid,
    incarnation: u64,
}

impl SubjectId {
    fn actor(self) -> NodeActor {
        NodeActor {
            node_id: self.node_id,
            incarnation: self.incarnation,
        }
    }

    fn uri(self) -> String {
        format!(
            "urn:canaveral:node:{}:{}:{}",
            self.installation_id, self.node_id, self.incarnation
        )
    }

    fn from_uri(uri: &str) -> Result<Self, Failure> {
        let mut fields = uri
            .strip_prefix("urn:canaveral:node:")
            .ok_or_else(crypto_error)?
            .split(':');
        let mut next = || fields.next().ok_or_else(crypto_error);
        let subject = Self {
            installation_id: next()?.parse().map_err(|_| crypto_error())?,
            node_id: next()?.parse().map_err(|_| crypto_error())?,
            incarnation: next()?.parse().map_err(|_| crypto_error())?,
        };
        if fields.next().is_some() || subject.incarnation == 0 {
            return Err(crypto_error());
        }
        Ok(subject)
    }

    fn replication_identity(self) -> PeerIdentity {
        PeerIdentity {
            installation_id: self.installation_id,
            node_id: self.node_id,
            incarnation: self.incarnation,
            epoch: EPOCH,
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum Request {
    Enrol {
        installation_id: Uuid,
        operation_id: Uuid,
        node_id: Uuid,
        previous_incarnation: Option<u64>,
        name: String,
        inventory: NodeInventory,
        mesh_public_key: String,
        token: String,
        csr: String,
        proof: String,
    },
    Report {
        inventory: NodeInventory,
        renew: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        confirmed: Option<Position>,
    },
    Reanchor {
        subject: SubjectId,
        csr: String,
        proof: String,
    },
    Checkpoint {
        anchor: Position,
    },
    Heartbeat {
        envelope: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        attempt: Option<renewal::Attempt>,
    },
    MeshV1 {
        request: mesh::Request,
    },
    IngressV1 {
        request: ingress::Request,
    },
    PlacementV1 {
        request: placement::Request,
    },
    OutputPollV1 {
        retained: Vec<canaverald::container_output::Slot>,
    },
}

impl Request {
    fn proof(&mut self) -> Result<&mut String, Failure> {
        match self {
            Self::Enrol { proof, .. } | Self::Reanchor { proof, .. } => Ok(proof),
            Self::Report { .. }
            | Self::Checkpoint { .. }
            | Self::Heartbeat { .. }
            | Self::MeshV1 { .. }
            | Self::IngressV1 { .. }
            | Self::PlacementV1 { .. }
            | Self::OutputPollV1 { .. } => Err(crypto_error()),
        }
    }

    fn proof_bytes(&self, exporter: &[u8; 32]) -> Result<[u8; 64], Failure> {
        let mut canonical = self.clone();
        canonical.proof()?.clear();
        let request = serde_json::to_vec(&canonical).map_err(|_| crypto_error())?;
        Ok(proof_input(exporter, &request))
    }

    fn sign(&mut self, exporter: &[u8; 32], key: &KeyPair) -> Result<(), Failure> {
        let proof = key
            .sign(&self.proof_bytes(exporter)?)
            .map_err(|_| crypto_error())?;
        *self.proof()? = STANDARD.encode(proof);
        Ok(())
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Issued {
    subject: SubjectId,
    certificate: String,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum Reply {
    Rejected {
        code: ErrorCode,
    },
    Accepted {
        certificate: Option<Issued>,
        trust: Trust,
    },
    Checkpoint {
        proof: Option<Proof>,
    },
    Renewal {
        envelope: String,
        signature: String,
    },
    RenewalReady {
        term: u64,
    },
    RenewalRefused {
        reason: renewal::Refused,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        not_submitted: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        leader: Option<renewal::LeaderContact>,
    },
    MeshV1 {
        plan: mesh::Plan,
    },
    IngressV1 {
        reply: ingress::Reply,
    },
    PlacementV1 {
        reply: placement::Reply,
    },
    OutputOfferV1 {
        reads: Vec<canaverald::container_output::Read>,
        expired: Vec<canaverald::container_output::Slot>,
    },
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Trust {
    revision: u64,
    authorities: Vec<PublicControlCa>,
    endpoints: Vec<SocketAddr>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    checkpoint: Option<Checkpoint>,
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn certificate_time(seconds: u64) -> Result<OffsetDateTime, Failure> {
    OffsetDateTime::from_unix_timestamp(seconds.try_into().map_err(|_| crypto_error())?)
        .map_err(|_| crypto_error())
}

fn crypto_error() -> Failure {
    local("node certificate operation failed")
}

#[cfg(test)]
fn crash_boundary(point: &str) {
    if std::env::var("CANAVERAL_TEST_ENROLMENT_BOUNDARY").as_deref() == Ok(point) {
        println!("ENROLMENT_BOUNDARY {point}");
        let _ = std::io::Write::flush(&mut std::io::stdout());
        loop {
            std::thread::park();
        }
    }
}

fn key() -> Result<KeyPair, Failure> {
    KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).map_err(|_| crypto_error())
}

fn key_from_base64(value: &str) -> Result<KeyPair, Failure> {
    let bytes = STANDARD.decode(value).map_err(|_| crypto_error())?;
    KeyPair::try_from(bytes.as_slice()).map_err(|_| crypto_error())
}

fn public_key(key: &impl PublicKeyData) -> String {
    STANDARD.encode(key.subject_public_key_info())
}

fn leaf_der(value: &str) -> Result<CertificateDer<'static>, Failure> {
    STANDARD
        .decode(value)
        .map(CertificateDer::from)
        .map_err(|_| crypto_error())
}

fn pkcs8(key: &KeyPair) -> PrivateKeyDer<'static> {
    PrivatePkcs8KeyDer::from(key.serialize_der()).into()
}

fn provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

fn roots(authorities: &[PublicControlCa]) -> Result<rustls::RootCertStore, Failure> {
    let mut roots = rustls::RootCertStore::empty();
    for ca in authorities {
        roots
            .add(leaf_der(ca.certificate())?)
            .map_err(|_| crypto_error())?;
    }
    if roots.is_empty() {
        return Err(crypto_error());
    }
    Ok(roots)
}

fn decode_claim(cert: &CertificateDer<'_>) -> Result<(SubjectId, String, u64), Failure> {
    use x509_parser::{extensions::GeneralName, parse_x509_certificate};
    let (tail, cert) = parse_x509_certificate(cert.as_ref()).map_err(|_| crypto_error())?;
    let field = cert
        .subject_alternative_name()
        .map_err(|_| crypto_error())?
        .ok_or_else(crypto_error)?;
    let [GeneralName::URI(uri), other @ ..] = field.value.general_names.as_slice() else {
        return Err(crypto_error());
    };
    let subject = SubjectId::from_uri(uri)?;
    if !tail.is_empty() || cert.is_ca() {
        return Err(crypto_error());
    }
    let replication = subject.replication_identity();
    match other {
        // Previously issued leaves can authenticate enrolment and renew.
        [] => {}
        [GeneralName::URI(uri), GeneralName::DNSName(name)]
            if *uri == replication.certificate_uri()
                && *name == replication.certificate_dns_name() => {}
        _ => return Err(crypto_error()),
    }
    Ok((
        subject,
        STANDARD.encode(cert.public_key().raw),
        cert.validity()
            .not_after
            .timestamp()
            .try_into()
            .map_err(|_| crypto_error())?,
    ))
}

fn csr(key: &KeyPair, node_id: Uuid) -> Result<Vec<u8>, Failure> {
    let mut params = CertificateParams::default();
    params
        .distinguished_name
        .push(DnType::CommonName, node_id.to_string());
    Ok(params
        .serialize_request(key)
        .map_err(|_| crypto_error())?
        .der()
        .to_vec())
}

fn proof_input(exporter: &[u8; 32], request: &[u8]) -> [u8; 64] {
    let hash = ring::digest::digest(&ring::digest::SHA256, request);
    let mut bytes = [0; 64];
    bytes[..32].copy_from_slice(exporter);
    bytes[32..].copy_from_slice(hash.as_ref());
    bytes
}

fn verify_csr(
    input: &[u8; 64],
    node_id: Uuid,
    bytes: &str,
    proof: &str,
) -> Result<rcgen::PublicKey, Failure> {
    use x509_parser::{certification_request::X509CertificationRequest, prelude::FromDer};
    let der = STANDARD.decode(bytes).map_err(|_| crypto_error())?;
    let (tail, parsed) = X509CertificationRequest::from_der(&der).map_err(|_| crypto_error())?;
    let subject = &parsed.certification_request_info.subject;
    let mut common = subject.iter_common_name();
    if !tail.is_empty()
        || common.next().and_then(|part| part.as_str().ok()) != Some(node_id.to_string().as_str())
        || common.next().is_some()
    {
        return Err(crypto_error());
    }
    let raw = &parsed
        .certification_request_info
        .subject_pki
        .subject_public_key
        .data;
    let signature = STANDARD.decode(proof).map_err(|_| crypto_error())?;
    ring::signature::UnparsedPublicKey::new(&ring::signature::ECDSA_P256_SHA256_ASN1, raw)
        .verify(input, &signature)
        .map_err(|_| crypto_error())?;
    let request = rcgen::CertificateSigningRequestParams::from_der(&der.as_slice().into())
        .map_err(|_| crypto_error())?;
    Ok(request.public_key)
}

async fn read_frame<T: DeserializeOwned>(
    stream: &mut (impl AsyncRead + Unpin),
    limit: usize,
) -> Result<T, Failure> {
    read_frame_detailed(stream, limit)
        .await
        .map_err(|error| match error {
            FrameReadError::Length | FrameReadError::Payload => Failure::Network,
            FrameReadError::Size => local("invalid node protocol message size"),
            FrameReadError::Decode => local("invalid node protocol message"),
        })
}

enum FrameReadError {
    Length,
    Size,
    Payload,
    Decode,
}

async fn read_frame_detailed<T: DeserializeOwned>(
    stream: &mut (impl AsyncRead + Unpin),
    limit: usize,
) -> Result<T, FrameReadError> {
    let length = stream
        .read_u32()
        .await
        .map_err(|_| FrameReadError::Length)? as usize;
    if length == 0 || length > limit {
        return Err(FrameReadError::Size);
    }
    let mut bytes = zeroize::Zeroizing::new(vec![0; length]);
    stream
        .read_exact(&mut bytes)
        .await
        .map_err(|_| FrameReadError::Payload)?;
    serde_json::from_slice(&bytes).map_err(|_| FrameReadError::Decode)
}

async fn write_frame<T: Serialize>(
    stream: &mut (impl AsyncWrite + Unpin),
    message: &T,
    limit: usize,
) -> Result<(), Failure> {
    let bytes = zeroize::Zeroizing::new(
        serde_json::to_vec(message).map_err(|_| local("could not encode node protocol message"))?,
    );
    if bytes.len() > limit {
        return Err(local("invalid node protocol message size"));
    }
    stream
        .write_u32(bytes.len() as u32)
        .await
        .map_err(|_| Failure::Network)?;
    stream
        .write_all(&bytes)
        .await
        .map_err(|_| Failure::Network)?;
    stream.flush().await.map_err(|_| Failure::Network)
}

fn load<T: DeserializeOwned>(path: &Path) -> Result<Option<T>, Failure> {
    let file = match private_file::open_private(path, false) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(local("could not open private node identity file")),
    };
    use std::os::unix::fs::MetadataExt;
    let metadata = file
        .metadata()
        .map_err(|_| local("could not inspect the node identity file"))?;
    if metadata.uid() != rustix::process::geteuid().as_raw() || metadata.mode() & 0o7777 != 0o600 {
        return Err(local(
            "node identity file must belong to this user with mode 0600",
        ));
    }
    let mut bytes = Vec::new();
    file.take((REPLY_LIMIT * 2 + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|_| local("could not read private node identity file"))?;
    if bytes.len() > REPLY_LIMIT * 2 {
        return Err(local("node identity file exceeds its limit"));
    }
    serde_json::from_slice(&bytes)
        .map(Some)
        .map_err(|_| local("invalid private node identity file"))
}

fn save(path: &Path, value: &impl Serialize, replace: bool) -> Result<(), Failure> {
    let bytes = serde_json::to_vec(value)
        .map_err(|_| local("could not encode private node identity file"))?;
    if bytes.len() > REPLY_LIMIT * 2 {
        return Err(local("node identity file exceeds its limit"));
    }
    private_file::write_durable(path, &bytes, replace)
        .map_err(|_| local("could not persist private node identity file"))
}
