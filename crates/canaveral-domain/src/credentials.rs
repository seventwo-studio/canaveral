use argon2::{
    password_hash::{PasswordHash as Phc, SaltString},
    Algorithm, Argon2, Params, PasswordHasher, PasswordVerifier, Version,
};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fmt;
use subtle::ConstantTimeEq;

pub const MAX_PASSWORD_BYTES: usize = 1024;
pub const MAX_SETUP_LIFETIME: u64 = 24 * 60 * 60;
pub const MAX_SESSION_LIFETIME: u64 = 12 * 60 * 60;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CredentialError {
    InvalidFormat,
    RandomUnavailable,
    PasswordHashFailed,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CredentialKind {
    Setup,
    Join,
    Session,
    ProjectKey,
    LeaseKey,
}

impl CredentialKind {
    pub const fn prefix(self) -> &'static str {
        match self {
            Self::Setup => "cnv_setup_",
            Self::Join => "cnv_join_",
            Self::Session => "cnv_session_",
            Self::ProjectKey => "cnv_key_",
            Self::LeaseKey => "cnv_lease_",
        }
    }

    /// The caller must keep the returned token out of logs and durable state.
    pub fn generate(self) -> Result<String, CredentialError> {
        loop {
            let mut random = [0; 32];
            getrandom::fill(&mut random).map_err(|_| CredentialError::RandomUnavailable)?;
            if plausible_entropy(&random) {
                return Ok(format!(
                    "{}{}",
                    self.prefix(),
                    URL_SAFE_NO_PAD.encode(random)
                ));
            }
        }
    }

    pub fn verifier(self, token: &str) -> Result<Verifier, CredentialError> {
        let encoded = token
            .strip_prefix(self.prefix())
            .ok_or(CredentialError::InvalidFormat)?;
        if encoded.len() != 43 {
            return Err(CredentialError::InvalidFormat);
        }
        let mut bytes = [0; 32];
        if URL_SAFE_NO_PAD.decode_slice(encoded, &mut bytes) != Ok(bytes.len())
            || !plausible_entropy(&bytes)
        {
            return Err(CredentialError::InvalidFormat);
        }
        Ok(Verifier(Sha256::digest(token.as_bytes()).into()))
    }
}

fn plausible_entropy(bytes: &[u8; 32]) -> bool {
    let mut seen = [false; 256];
    for byte in bytes {
        seen[usize::from(*byte)] = true;
    }
    seen.into_iter().filter(|value| *value).count() >= 16
}

#[derive(Clone, Copy, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Verifier([u8; 32]);

impl Verifier {
    /// Recover the login ID from a setup verifier even if redemption's reply was lost.
    pub fn setup_account_id(self) -> uuid::Uuid {
        let hash = Sha256::new()
            .chain_update(b"canaveral/account/v1\0")
            .chain_update(self.0)
            .finalize();
        let mut bytes = [0; 16];
        bytes.copy_from_slice(&hash[..16]);
        uuid::Builder::from_custom_bytes(bytes).into_uuid()
    }

    pub fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }

    pub fn matches(self, candidate: Self) -> bool {
        self.0.ct_eq(&candidate.0).into()
    }
}

impl fmt::Debug for Verifier {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("Verifier([redacted])")
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Fingerprint([u8; 32]);

impl Fingerprint {
    pub fn into_bytes(self) -> [u8; 32] {
        self.0
    }

    pub fn bytes(self) -> [u8; 32] {
        self.0
    }

    /// Hash canonical, validated intent. Never pass a password or raw token.
    pub fn of(canonical_intent: &[u8]) -> Self {
        Self(Sha256::digest(canonical_intent).into())
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct PasswordHash(String);

impl PasswordHash {
    pub fn prepare(password: &str) -> Result<Self, CredentialError> {
        if !(12..=MAX_PASSWORD_BYTES).contains(&password.len()) {
            return Err(CredentialError::InvalidFormat);
        }
        let mut random = [0; 16];
        getrandom::fill(&mut random).map_err(|_| CredentialError::RandomUnavailable)?;
        let salt =
            SaltString::encode_b64(&random).map_err(|_| CredentialError::PasswordHashFailed)?;
        let params = Params::new(19_456, 2, 1, Some(32)).expect("fixed Argon2id parameters");
        Argon2::new(Algorithm::Argon2id, Version::V0x13, params)
            .hash_password(password.as_bytes(), &salt)
            .map(|phc| Self(phc.to_string()))
            .map_err(|_| CredentialError::PasswordHashFailed)
    }

    pub fn verifies(&self, password: &str) -> bool {
        if password.len() > MAX_PASSWORD_BYTES {
            return false;
        }
        Phc::new(&self.0).is_ok_and(|hash| {
            hash.algorithm.as_str() == "argon2id"
                && Argon2::default()
                    .verify_password(password.as_bytes(), &hash)
                    .is_ok()
        })
    }
}

impl fmt::Debug for PasswordHash {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("PasswordHash([redacted])")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credentials_have_canonical_encoding_and_separate_namespaces() {
        for kind in [
            CredentialKind::Setup,
            CredentialKind::Session,
            CredentialKind::ProjectKey,
        ] {
            let token = kind.generate().unwrap();
            let verifier = kind.verifier(&token).unwrap();
            assert!(verifier.matches(kind.verifier(&token).unwrap()));
            assert!(kind.verifier(&format!("{token}=")).is_err());
            assert!(kind
                .verifier(&format!("{}{}", kind.prefix(), "A".repeat(43)))
                .is_err());
        }
        assert!(CredentialKind::Session
            .verifier(&CredentialKind::ProjectKey.generate().unwrap())
            .is_err());
    }

    #[test]
    fn passwords_use_salted_argon2id() {
        let password = "a local test password";
        let hash = PasswordHash::prepare(password).unwrap();
        assert!(hash.verifies(password));
        assert!(!hash.verifies("a different password"));
        assert_ne!(hash, PasswordHash::prepare(password).unwrap());
        assert!(hash.0.starts_with("$argon2id$v=19$m=19456,t=2,p=1$"));
        assert!(!format!("{hash:?}").contains(&hash.0));
    }
}
