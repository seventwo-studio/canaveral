use crate::{HostnameCertificate, Version};
use serde::{Deserialize, Serialize};

pub const MAX_HOSTNAME_CHAIN_BYTES: usize = 256 * 1024;
pub const MAX_HOSTNAME_PRIVATE_KEY_BYTES: usize = 4096;

/// Version 1 uses ChaCha20-Poly1305 with a fresh 96-bit nonce. The data
/// required to bind the ciphertext to its record is supplied by the caller.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WrappedHostnameKey {
    pub version: u8,
    pub nonce: [u8; 12],
    pub ciphertext: Vec<u8>,
}

impl std::fmt::Debug for WrappedHostnameKey {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("WrappedHostnameKey")
            .field("version", &self.version)
            .finish_non_exhaustive()
    }
}

impl WrappedHostnameKey {
    pub fn is_valid(&self) -> bool {
        self.version == 1
            && (17..=MAX_HOSTNAME_PRIVATE_KEY_BYTES + 16).contains(&self.ciphertext.len())
    }
}

/// Public certificate chain and encrypted private key. This row is internal.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HostnameCertificateMaterial {
    pub certificate: HostnameCertificate,
    pub chain_pem: String,
    pub key: WrappedHostnameKey,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AcmeEnvironment {
    Production,
    Staging,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HostnameAcmeAccount {
    pub revision: Version,
    pub key: WrappedHostnameKey,
    pub account_id: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "step",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum HostnameAcmeAccountUpdate {
    Prepare { key: WrappedHostnameKey },
    Registered { account_id: String },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HostnameWrappingKeyIssue {
    Missing,
    Mismatch,
}

#[derive(Clone, Copy, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HostnameWrappingKeyStatus {
    pub tag: Option<[u8; 32]>,
    pub issue: Option<HostnameWrappingKeyIssue>,
}

#[derive(Clone, Copy, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "state", content = "value", rename_all = "snake_case")]
pub enum HostnameWrappingKeyCheck {
    Present([u8; 32]),
    Unavailable(HostnameWrappingKeyIssue),
}

impl std::fmt::Debug for HostnameWrappingKeyStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HostnameWrappingKeyStatus")
            .field("issue", &self.issue)
            .finish_non_exhaustive()
    }
}

impl std::fmt::Debug for HostnameWrappingKeyCheck {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Present(_) => f.write_str("Present([redacted])"),
            Self::Unavailable(issue) => f.debug_tuple("Unavailable").field(issue).finish(),
        }
    }
}
