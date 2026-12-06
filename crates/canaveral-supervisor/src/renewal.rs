//! Shared authenticated ordinary-renewal wire format.
use crate::{Instant, Placement, Request, Target};
use ring::signature::{UnparsedPublicKey, ECDSA_P256_SHA256_ASN1};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use uuid::Uuid;

const VERSION: u8 = 1;
const MAX_ENVELOPE: usize = 4096;
const SIGNING_CONTEXT: &[u8] = b"canaveral/renewal/v1\0";
pub const HEARTBEAT_INTERVAL: std::time::Duration = std::time::Duration::from_secs(5);
pub const JOURNAL_LIMIT: usize = 32;

/// Fixed installation duration D, in host continuous-clock nanoseconds.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct LeaseDuration(pub u64);

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct LogId {
    pub term: u64,
    pub index: u64,
    pub leader: Uuid,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RenewalPolicy {
    pub roster: LogId,
    pub duration: LeaseDuration,
    #[serde(default)]
    pub voter_keys_digest: [u8; 32],
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Execution {
    pub target: Target,
    pub placement: Placement,
    pub generation: Uuid,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Heartbeat {
    pub execution: Execution,
    pub request: Request,
    pub policy: RenewalPolicy,
    pub term_floor: u64,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RenewalGrant {
    pub heartbeat: Heartbeat,
    pub issuer: Uuid,
    pub renewal: LogId,
    pub required_revocation: u64,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum RefusalReason {
    NotLeader,
    NotAdmitted,
    RenewalMembershipChanged,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Refusal {
    pub heartbeat: Heartbeat,
    pub issuer: Uuid,
    pub term: u64,
    pub reason: RefusalReason,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "kind", content = "body", rename_all = "snake_case")]
pub enum Message {
    Request(Heartbeat),
    Grant(RenewalGrant),
    Refusal(Refusal),
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Envelope {
    version: u8,
    message: Message,
}

#[derive(Deserialize)]
struct Version {
    version: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WireError {
    Encoding,
    UnsupportedVersion,
    WrongRoster,
    WrongIssuer,
    BadSignature,
    InvalidTerm,
    InvalidRenewalPosition,
    UnexpectedRequest,
}

impl Message {
    pub fn encode(self) -> Result<Vec<u8>, WireError> {
        serde_json::to_vec(&Envelope {
            version: VERSION,
            message: self,
        })
        .map_err(|_| WireError::Encoding)
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, WireError> {
        if bytes.len() > MAX_ENVELOPE {
            return Err(WireError::Encoding);
        }
        let version: Version = serde_json::from_slice(bytes).map_err(|_| WireError::Encoding)?;
        if version.version != u64::from(VERSION) {
            return Err(WireError::UnsupportedVersion);
        }
        let envelope: Envelope = serde_json::from_slice(bytes).map_err(|_| WireError::Encoding)?;
        if envelope.message.encode()? != bytes {
            return Err(WireError::Encoding);
        }
        Ok(envelope.message)
    }

    /// What a control signer signs, paired with the canonical wire bytes.
    pub fn signing_bytes(canonical: &[u8]) -> Vec<u8> {
        [SIGNING_CONTEXT, canonical].concat()
    }
}

/// Supplied by the authenticated control-plane trust source. Only current
/// pinned voters' uncompressed SEC1 P-256 public keys belong in this map.
pub struct Roster {
    pub installation: Uuid,
    pub epoch: u64,
    pub id: LogId,
    pub keys: BTreeMap<Uuid, Vec<u8>>,
}

impl Roster {
    pub fn policy(&self, duration: LeaseDuration) -> RenewalPolicy {
        self.identity(duration).policy
    }

    fn identity(&self, duration: LeaseDuration) -> ConfigurationIdentity {
        let mut digest = Sha256::new();
        digest.update(b"canaveral/renewal/voter-keys/v1\0");
        for (voter, key) in &self.keys {
            digest.update(voter.as_bytes());
            digest.update((key.len() as u64).to_be_bytes());
            digest.update(key);
        }
        ConfigurationIdentity {
            installation: self.installation,
            epoch: self.epoch,
            policy: RenewalPolicy {
                roster: self.id,
                duration,
                voter_keys_digest: digest.finalize().into(),
            },
        }
    }

    /// Digest of the authenticated configuration projection. The configuration
    /// verifier must derive its pin from its own applied evidence.
    pub fn configuration_digest(&self, duration: LeaseDuration) -> [u8; 32] {
        self.identity(duration).digest()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct ConfigurationIdentity {
    pub(crate) installation: Uuid,
    pub(crate) epoch: u64,
    pub(crate) policy: RenewalPolicy,
}

impl ConfigurationIdentity {
    fn digest(self) -> [u8; 32] {
        let mut digest = Sha256::new();
        digest.update(b"canaveral/renewal/configuration/v1\0");
        digest.update(self.installation.as_bytes());
        digest.update(self.epoch.to_be_bytes());
        digest.update(self.policy.roster.term.to_be_bytes());
        digest.update(self.policy.roster.index.to_be_bytes());
        digest.update(self.policy.roster.leader.as_bytes());
        digest.update(self.policy.duration.0.to_be_bytes());
        digest.update(self.policy.voter_keys_digest);
        digest.finalize().into()
    }
}

/// Inputs owned by the authenticated configuration path. The pin must come
/// from independently verified applied control evidence.
#[derive(Clone, Copy)]
pub struct ConfigurationInput<'a> {
    pub roster: &'a Roster,
    pub duration: LeaseDuration,
    pub authenticated_digest: [u8; 32],
}

impl ConfigurationInput<'_> {
    pub(crate) fn verify(self) -> Result<AppliedRenewalTrust, WireError> {
        let identity = self.roster.identity(self.duration);
        if identity.digest() != self.authenticated_digest {
            return Err(WireError::WrongRoster);
        }
        Ok(AppliedRenewalTrust(identity))
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct AppliedRenewalTrust(ConfigurationIdentity);

impl AppliedRenewalTrust {
    pub(crate) fn identity(self) -> ConfigurationIdentity {
        self.0
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct VerifiedEnvelope(Message, ConfigurationIdentity);

impl VerifiedEnvelope {
    pub fn verify(bytes: &[u8], signature: &[u8], roster: &Roster) -> Result<Self, WireError> {
        let message = Message::decode(bytes)?;
        let (heartbeat, issuer, term) = match message {
            Message::Grant(grant) if grant.renewal.leader == grant.issuer => {
                (grant.heartbeat, grant.issuer, grant.renewal.term)
            }
            Message::Grant(_) => return Err(WireError::WrongIssuer),
            Message::Refusal(reply) => (reply.heartbeat, reply.issuer, reply.term),
            Message::Request(_) => return Err(WireError::UnexpectedRequest),
        };
        let trust = roster.identity(heartbeat.policy.duration);
        if heartbeat.policy != trust.policy
            || heartbeat.execution.target.installation != roster.installation
            || heartbeat.execution.placement.epoch != roster.epoch
        {
            return Err(WireError::WrongRoster);
        }
        if term == 0 || term < heartbeat.term_floor || term < roster.id.term {
            return Err(WireError::InvalidTerm);
        }
        if let Message::Grant(grant) = message {
            if grant.renewal.index <= roster.id.index {
                return Err(WireError::InvalidRenewalPosition);
            }
        }
        let key = roster.keys.get(&issuer).ok_or(WireError::WrongIssuer)?;
        UnparsedPublicKey::new(&ECDSA_P256_SHA256_ASN1, key)
            .verify(&Message::signing_bytes(bytes), signature)
            .map_err(|_| WireError::BadSignature)?;
        Ok(Self(message, trust))
    }

    pub fn message(self) -> Message {
        self.0
    }

    pub(crate) fn trust(self) -> ConfigurationIdentity {
        self.1
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) struct Journal {
    pub execution: Execution,
    pub policy: RenewalPolicy,
    pub entries: [Option<Heartbeat>; JOURNAL_LIMIT],
}

impl Journal {
    pub fn prune(&mut self, now: Instant) {
        for entry in &mut self.entries {
            if entry.is_some_and(|h| {
                h.request
                    .sent
                    .0
                    .checked_add(self.policy.duration.0)
                    .is_none_or(|end| end <= now.0)
            }) {
                *entry = None;
            }
        }
    }
}
