use super::{
    control::{self, ControlState},
    CommittedTrustEvidence, LogPosition, MembershipError, Replication, Revision,
};
use crate::{raft::Prepared, SqliteStore};
use canaveral_domain::{Fingerprint, StorageResult};
use futures_util::StreamExt;
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use uuid::Uuid;

/// A quorum of authority signatures over the exact retained checkpoint.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct TrustCheckpointArchive {
    pub position: LogPosition,
    pub signatures: BTreeMap<Uuid, Vec<u8>>,
}

impl CommittedTrustEvidence {
    pub fn predecessor_digest(&self) -> Option<[u8; 32]> {
        let predecessor = self.predecessor.as_ref()?;
        let Revision {
            term,
            leader,
            index,
        } = predecessor.revision?;
        let anchor = Self {
            installation_id: self.installation_id,
            epoch: self.epoch,
            position: LogPosition {
                term,
                leader,
                index,
            },
            predecessor: None,
            configuration: predecessor.clone(),
            trust_bundle: self.predecessor_trust_bundle.clone()?,
            predecessor_trust_bundle: None,
            final_disposition: self.predecessor_disposition.clone(),
            predecessor_disposition: None,
            archived_signatures: Default::default(),
        };
        let bytes = anchor.checkpoint_bytes(None).ok()?;
        Some(Fingerprint::of(&bytes).into_bytes())
    }
}

pub(super) fn can_sign_checkpoints(authority: &canaveral_domain::PublicControlCa) -> bool {
    let der = authority.certificate_der();
    let Ok(([], certificate)) = x509_parser::parse_x509_certificate(&der) else {
        return false;
    };
    let algorithm = &certificate.public_key().algorithm;
    algorithm.algorithm.to_id_string() == "1.2.840.10045.2.1"
        && algorithm
            .parameters
            .as_ref()
            .and_then(|value| value.as_oid().ok())
            .is_some_and(|curve| curve.to_id_string() == "1.2.840.10045.3.1.7")
}

pub(super) fn valid_signatures(
    evidence: &CommittedTrustEvidence,
    signatures: &BTreeMap<Uuid, Vec<u8>>,
) -> bool {
    let Some(predecessor) = evidence.predecessor.as_ref() else {
        return false;
    };
    let Some(authorities) = evidence.predecessor_trust_bundle.as_ref() else {
        return false;
    };
    let sets = match (
        predecessor.voter_sets.as_slice(),
        evidence.configuration.voter_sets.as_slice(),
    ) {
        (old, next) if old == next => old,
        ([old], [joint_old, _]) if old == joint_old => predecessor.voter_sets.as_slice(),
        ([_, joint_target], [target]) if joint_target == target => {
            evidence.configuration.voter_sets.as_slice()
        }
        _ => return false,
    };
    if signatures.len() > super::MAX_PEERS {
        return false;
    }
    let Some(predecessor) = evidence.predecessor_digest() else {
        return false;
    };
    let Ok(bytes) = evidence.checkpoint_bytes(Some(predecessor)) else {
        return false;
    };
    let provider = rustls::crypto::ring::default_provider();
    let Some((_, [algorithm, ..])) = provider
        .signature_verification_algorithms
        .mapping
        .iter()
        .find(|(scheme, _)| *scheme == rustls::SignatureScheme::ECDSA_NISTP256_SHA256)
    else {
        return false;
    };
    for (signer, signature) in signatures {
        if signature.len() > 72 || !sets.iter().any(|set| set.contains(signer)) {
            return false;
        }
        let Some(authority) = authorities.get(signer) else {
            return false;
        };
        let der = authority.certificate_der();
        let Ok(([], certificate)) = x509_parser::parse_x509_certificate(&der) else {
            return false;
        };
        if algorithm
            .verify_signature(
                &certificate.public_key().subject_public_key.data,
                &bytes,
                signature,
            )
            .is_err()
        {
            return false;
        }
    }
    sets.iter()
        .all(|set| set.iter().filter(|id| signatures.contains_key(id)).count() > set.len() / 2)
}

pub(super) fn missing_checkpoint(state: &ControlState) -> Option<LogPosition> {
    state
        .evidence
        .values()
        .find(|evidence| evidence.predecessor.is_some() && evidence.archived_signatures.is_empty())
        .map(|evidence| evidence.position)
}

pub(crate) fn apply_trust_archive(
    tx: &Connection,
    archive: TrustCheckpointArchive,
) -> StorageResult<()> {
    let mut state = control::control_state(tx)?;
    if let Some(evidence) = state.evidence.get_mut(&archive.position.index) {
        if evidence.position == archive.position
            && evidence.archived_signatures.is_empty()
            && valid_signatures(evidence, &archive.signatures)
        {
            evidence.archived_signatures = archive.signatures;
            control::save_control_state(tx, &state)?;
        }
    }
    Ok(())
}

impl SqliteStore {
    /// Verify and replicate signatures for an exact retained edge. Callers
    /// gather signatures out of band and retry finalization after this commits.
    pub async fn archive_trust_checkpoint(
        &self,
        archive: TrustCheckpointArchive,
    ) -> Result<(), MembershipError> {
        let cluster = self
            .replication
            .as_ref()
            .ok_or(MembershipError::Unavailable)?;
        let evidence = self.committed_trust_evidence(archive.position).await?;
        if !valid_signatures(&evidence, &archive.signatures) {
            return Err(MembershipError::InvalidConfiguration);
        }
        if !evidence.archived_signatures.is_empty() {
            return Ok(());
        }
        let writer = cluster.clone();
        let position = archive.position;
        let task = tokio::spawn(async move { writer.submit_archive(archive).await });
        super::transport::deadline(cluster.clock(), super::RPC_TIMEOUT, async {
            task.await.map_err(std::io::Error::other)?
        })
        .await
        .map_err(|_| MembershipError::Unavailable)?;
        self.committed_trust_evidence(position)
            .await
            .and_then(|evidence| {
                (!evidence.archived_signatures.is_empty())
                    .then_some(())
                    .ok_or(MembershipError::EvidenceUnavailable)
            })
    }
}

impl Replication {
    async fn submit_archive(&self, archive: TrustCheckpointArchive) -> std::io::Result<()> {
        self.allow_local(&[]).await?;
        let (mut responses, first) = self
            .submit_batch(vec![Prepared::ArchiveTrust(Box::new(archive))])
            .await?;
        match first {
            Some(first) => first,
            None => responses.next().await,
        }
        .and_then(Result::ok)
        .and_then(Result::ok)
        .map(|_| ())
        .ok_or_else(super::unavailable)
    }
}
