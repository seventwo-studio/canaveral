use crate::{Execution, Id};
use uuid::Uuid;

/// Identifies a pending destroy in one journal. The supervisor signs this
/// challenge only once it has stopped the execution and quiesced its calls.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct StopChallenge {
    pub(crate) root: Uuid,
    pub(crate) execution: Execution,
    pub(crate) stamp: Uuid,
}

impl StopChallenge {
    pub fn execution(self) -> Execution {
        self.execution
    }

    /// Canonical Ed25519 message. The evidence ID names the supervisor record.
    pub fn signing_bytes(self, evidence: Id) -> Vec<u8> {
        let mut bytes = b"canaveral.container.stop.v1\0".to_vec();
        bytes.extend(self.root.as_bytes());
        bytes.extend(self.stamp.as_bytes());
        let target = self.execution;
        bytes.extend(Uuid::from(target.organisation).as_bytes());
        bytes.extend(Uuid::from(target.workload).as_bytes());
        bytes.extend(target.generation.get().to_be_bytes());
        bytes.extend(target.slot.to_be_bytes());
        bytes.extend(target.node_incarnation.get().to_be_bytes());
        bytes.extend(Uuid::from(target.permit).as_bytes());
        bytes.extend(Uuid::from(evidence).as_bytes());
        bytes
    }
}

/// A signed stop attestation. The runtime verifies it against the supervisor
/// key pinned at open. A command supplied key has no authority.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SupervisorStopProof {
    evidence: Id,
    signature: [u8; 64],
}

impl SupervisorStopProof {
    pub fn new(evidence: Id, signature: [u8; 64]) -> Self {
        Self {
            evidence,
            signature,
        }
    }

    #[cfg(any(target_os = "linux", test))]
    pub(crate) fn verify(self, key: &[u8; 32], challenge: StopChallenge) -> Option<Id> {
        ring::signature::UnparsedPublicKey::new(&ring::signature::ED25519, key)
            .verify(&challenge.signing_bytes(self.evidence), &self.signature)
            .ok()?;
        Some(self.evidence)
    }

    #[cfg(any(target_os = "linux", test))]
    pub(crate) fn digest(self) -> [u8; 32] {
        use sha2::{Digest, Sha256};
        let mut hash = Sha256::new();
        hash.update(Uuid::from(self.evidence).as_bytes());
        hash.update(self.signature);
        hash.finalize().into()
    }
}
