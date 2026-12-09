use crate::{Timestamp, Version};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub const HOSTNAME_ORDER_RETRY_SECONDS: u64 = 300;
pub const HOSTNAME_CHALLENGE_WAIT_SECONDS: u64 = 60;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HostnameOrderState {
    ProofFresh,
    Creating,
    ChallengePublished,
    ChallengeAnswered,
    Finalising,
    Finalised,
    CertificateStored,
    Failed,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HostnameOrderFailure {
    Cancelled,
    OrderRejected,
    ChallengeTimedOut,
    ValidationRejected,
    FinalisationRejected,
    CertificateRejected,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HostnameCertificateLifetime {
    pub not_before: Timestamp,
    pub expires_at: Timestamp,
}

impl HostnameCertificateLifetime {
    /// Round toward the start of the validity period.
    pub fn renew_at(self) -> Option<Timestamp> {
        let duration = self.expires_at.checked_sub(self.not_before)?;
        if duration == 0 {
            return None;
        }
        let third_rounded_up = duration.div_ceil(3);
        Some(self.expires_at - third_rounded_up)
    }
}

/// Durable intent and observations for an exact claim generation. The
/// provider locator and timestamps carry no certificate or account keys.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HostnameOrder {
    pub attempt_id: Uuid,
    pub revision: Version,
    pub state: HostnameOrderState,
    pub started_at: Timestamp,
    pub authority_order: Option<String>,
    pub challenge_deadline: Option<Timestamp>,
    pub failure: Option<HostnameOrderFailure>,
    pub retry_at: Option<Timestamp>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "step",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum HostnameOrderUpdate {
    DispatchCreate,
    PublishChallenge {
        authority_order: String,
    },
    ConfirmChallenge,
    DispatchFinalise,
    ConfirmFinalised,
    StoreCertificate {
        lifetime: HostnameCertificateLifetime,
    },
    Fail {
        reason: HostnameOrderFailure,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HostnameCertificate {
    pub attempt_id: Uuid,
    pub lifetime: HostnameCertificateLifetime,
}
