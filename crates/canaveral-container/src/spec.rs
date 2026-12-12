use serde::{Deserialize, Serialize};
#[cfg(any(target_os = "linux", test))]
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
#[cfg(any(target_os = "linux", test))]
use std::collections::BTreeSet;
use std::num::NonZeroU64;
use uuid::Uuid;

pub type OperationId = NonZeroU64;

#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(try_from = "Uuid", into = "Uuid")]
pub struct Id(Uuid);

impl TryFrom<Uuid> for Id {
    type Error = &'static str;
    fn try_from(value: Uuid) -> Result<Self, Self::Error> {
        if value.is_nil() {
            Err("nil identity")
        } else {
            Ok(Self(value))
        }
    }
}
impl From<Id> for Uuid {
    fn from(value: Id) -> Self {
        value.0
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
pub struct Execution {
    pub organisation: Id,
    pub workload: Id,
    pub generation: NonZeroU64,
    pub slot: u16,
    pub node_incarnation: NonZeroU64,
    pub permit: Id,
}

#[cfg(any(target_os = "linux", test))]
impl Execution {
    #[cfg(target_os = "linux")]
    pub(crate) fn namespace(self) -> String {
        format!("org-{}", self.organisation.0.simple())
    }
    pub(crate) fn owner(self) -> String {
        format!(
            "{}:{}:{}:{}:{}:{}",
            self.organisation.0,
            self.workload.0,
            self.generation,
            self.slot,
            self.node_incarnation,
            self.permit.0
        )
    }
    pub(crate) fn object(self, member: &MemberName) -> String {
        let mut digest = Sha256::new();
        digest.update(self.owner());
        digest.update(b":");
        digest.update(member.as_str());
        format!("cnv-{:x}", digest.finalize())
    }
    pub(crate) fn same_slot(self, other: Self) -> bool {
        self.organisation == other.organisation
            && self.workload == other.workload
            && self.slot == other.slot
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Request {
    pub operation: OperationId,
    pub execution: Execution,
}

#[derive(Clone, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(try_from = "String", into = "String")]
pub struct MemberName(String);

impl TryFrom<String> for MemberName {
    type Error = &'static str;
    fn try_from(name: String) -> Result<Self, Self::Error> {
        if name.is_empty()
            || name.len() > 63
            || !name.as_bytes()[0].is_ascii_lowercase()
            || !name
                .bytes()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
        {
            return Err("invalid member name");
        }
        Ok(Self(name))
    }
}
impl From<MemberName> for String {
    fn from(value: MemberName) -> Self {
        value.0
    }
}
impl MemberName {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(try_from = "String", into = "String")]
pub struct ImageDigest(String);

pub(crate) fn valid_hash(hash: &str) -> bool {
    hash.len() == 64
        && hash
            .bytes()
            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
}

impl TryFrom<String> for ImageDigest {
    type Error = &'static str;
    fn try_from(value: String) -> Result<Self, Self::Error> {
        let (repository, digest) = value.split_once("@sha256:").ok_or("digest required")?;
        // A qualified repository without a mutable tag, URL, credentials or
        // arguments. Registry selection is the trusted image resolver's job.
        let mut components = repository.split('/');
        let registry = components.next().unwrap_or_default();
        if value.starts_with('-')
            || value.len() > 384
            || !valid_hash(digest)
            || !crate::registry::valid_registry(registry)
            || components.clone().next().is_none()
            || components.any(|part| {
                part.is_empty()
                    || part == "."
                    || part == ".."
                    || !part.bytes().all(|c| {
                        c.is_ascii_lowercase() || c.is_ascii_digit() || b"._-".contains(&c)
                    })
            })
        {
            return Err("invalid digest reference");
        }
        Ok(Self(value))
    }
}
impl From<ImageDigest> for String {
    fn from(value: ImageDigest) -> Self {
        value.0
    }
}
impl ImageDigest {
    pub fn as_str(&self) -> &str {
        &self.0
    }
    #[cfg(target_os = "linux")]
    pub(crate) fn digest(&self) -> &str {
        self.0.split_once('@').expect("validated digest").1
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Limits {
    pub cpu_millis: u32,
    pub memory_bytes: u64,
    pub processes: u32,
}

#[cfg(any(target_os = "linux", test))]
impl Limits {
    pub(crate) fn valid(self) -> bool {
        (1..=64_000).contains(&self.cpu_millis)
            && (1024 * 1024..=1024 * 1024 * 1024 * 1024).contains(&self.memory_bytes)
            && (1..=65536).contains(&self.processes)
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum Protocol {
    Tcp,
    Udp,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Port {
    pub number: u16,
    pub protocol: Protocol,
}

/// An opaque lease from the volume attachment authority.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(transparent)]
pub struct AttachmentId(pub Id);

/// A reference to a project secret, without its value.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(transparent)]
pub struct SecretId(pub Id);

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct VolumeMount {
    pub attachment: AttachmentId,
    pub destination: String,
    pub read_only: bool,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct SecretReference {
    pub secret: SecretId,
    pub destination: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ContainerSpec {
    pub name: MemberName,
    pub image: ImageDigest,
    pub command: Vec<String>,
    /// Nonsecret literals. Secrets appear only as references.
    pub environment: BTreeMap<String, String>,
    pub limits: Limits,
    pub ports: Vec<Port>,
    pub volumes: Vec<VolumeMount>,
    pub secrets: Vec<SecretReference>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ReplicaSpec {
    pub containers: Vec<ContainerSpec>,
}

#[cfg(any(target_os = "linux", test))]
fn absolute_guest_path(value: &str) -> bool {
    value.len() <= 256
        && value.strip_prefix('/').is_some_and(|segments| {
            segments.split('/').all(|segment| {
                !segment.is_empty() && segment != "." && segment != ".." && !segment.contains('\0')
            })
        })
}

#[cfg(any(target_os = "linux", test))]
fn env_key(key: &str) -> bool {
    !key.is_empty()
        && key.len() <= 128
        && key.bytes().enumerate().all(|(index, ch)| {
            ch.is_ascii_alphabetic() || ch == b'_' || (index > 0 && ch.is_ascii_digit())
        })
}

#[cfg(any(target_os = "linux", test))]
impl ReplicaSpec {
    pub(crate) fn validate(&self) -> bool {
        let mut names = BTreeSet::new();
        (1..=16).contains(&self.containers.len())
            && self.containers.iter().all(|spec| {
                let limits = spec.limits;
                names.insert(&spec.name)
                    && spec
                        .command
                        .first()
                        .is_some_and(|executable| absolute_guest_path(executable))
                    && spec.command.len() <= 64
                    && spec
                        .command
                        .iter()
                        .all(|arg| arg.len() <= 4096 && !arg.contains('\0'))
                    && spec.environment.len() <= 64
                    && spec.environment.iter().all(|(key, value)| {
                        env_key(key) && value.len() <= 4096 && !value.contains('\0')
                    })
                    && limits.valid()
                    && spec.ports.len() <= 64
                    && spec.ports.iter().all(|port| port.number != 0)
                    && spec.volumes.len() <= 32
                    && spec
                        .volumes
                        .iter()
                        .all(|item| absolute_guest_path(&item.destination))
                    && spec.secrets.len() <= 32
                    && spec
                        .secrets
                        .iter()
                        .all(|item| absolute_guest_path(&item.destination))
            })
    }

    pub(crate) fn needs_delivery(&self) -> bool {
        self.containers
            .iter()
            .any(|member| !member.volumes.is_empty() || !member.secrets.is_empty())
    }
}
