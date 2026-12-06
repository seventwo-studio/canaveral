//! Verification over committed control checkpoints. A caller must obtain
//! signing input from committed store evidence, never from a network request.
use canaveral_domain::PublicControlCa;
use canaveral_store::{
    replication::{CommittedTrustEvidence, LogPosition, MembershipError, Peer, Revision},
    SqliteStore,
};
use rcgen::{KeyPair, PublicKeyData, SigningKey};
use ring::{digest, signature};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    future::Future,
    net::SocketAddr,
};
use uuid::Uuid;

const CONTEXT: &[u8] = b"canaveral/committed-control-checkpoint/1\0";
const MAX_VOTERS: usize = 32;
pub const RETAINED_STEPS: usize = 16;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Position {
    pub index: u64,
    pub term: u64,
    pub leader: Uuid,
}

impl From<Revision> for Position {
    fn from(revision: Revision) -> Self {
        Self {
            index: revision.index,
            term: revision.term,
            leader: revision.leader,
        }
    }
}

impl From<Position> for LogPosition {
    fn from(position: Position) -> Self {
        Self {
            index: position.index,
            term: position.term,
            leader: position.leader,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Checkpoint {
    pub installation_id: Uuid,
    pub epoch: u64,
    pub position: Position,
    pub predecessor: Option<[u8; 32]>,
    pub voter_sets: Vec<BTreeSet<Uuid>>,
    pub authorities: BTreeMap<Uuid, PublicControlCa>,
    pub endpoints: BTreeMap<Uuid, Vec<SocketAddr>>,
    pub peers: BTreeMap<Uuid, Peer>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub leaf_pins: BTreeMap<Uuid, Vec<u8>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub final_disposition: Option<BTreeMap<Uuid, canaveral_store::replication::DepartingVoter>>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub alternate_leaf_pins: BTreeMap<Uuid, Vec<u8>>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Proof {
    pub checkpoint: Checkpoint,
    pub signatures: BTreeMap<Uuid, Vec<u8>>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Refusal {
    Invalid,
    Fork,
    InsufficientQuorum,
    EvidenceUnavailable,
}

/// Adapter for the store's exact committed-evidence query. Implementations
/// must not substitute a current view for the requested durable position.
pub trait CheckpointEvidence {
    fn committed_trust_evidence(
        &self,
        position: Position,
    ) -> impl Future<Output = Result<Option<Checkpoint>, Refusal>> + Send;
}

impl CheckpointEvidence for SqliteStore {
    async fn committed_trust_evidence(
        &self,
        position: Position,
    ) -> Result<Option<Checkpoint>, Refusal> {
        let Some(evidence) = exact_evidence(self, position).await? else {
            return Ok(None);
        };
        let predecessor = match (&evidence.predecessor, &evidence.predecessor_trust_bundle) {
            (Some(previous), Some(authorities)) => {
                let position = previous.revision.ok_or(Refusal::Invalid)?.into();
                let anchor = Checkpoint {
                    installation_id: evidence.installation_id,
                    epoch: evidence.epoch,
                    position,
                    predecessor: None,
                    voter_sets: previous.voter_sets.clone(),
                    authorities: authorities.clone(),
                    endpoints: previous.endpoints.clone(),
                    peers: previous.peers.clone(),
                    leaf_pins: previous.leaf_pins.clone(),
                    final_disposition: evidence.predecessor_disposition.clone(),
                    alternate_leaf_pins: previous.alternate_leaf_pins.clone(),
                };
                anchor.validate()?;
                Some(anchor.id()?)
            }
            (None, None) => None,
            _ => return Err(Refusal::Invalid),
        };
        project(evidence, predecessor).map(Some)
    }
}

async fn exact_evidence(
    store: &SqliteStore,
    position: Position,
) -> Result<Option<CommittedTrustEvidence>, Refusal> {
    match store.committed_trust_evidence(position.into()).await {
        Ok(evidence) => Ok(Some(evidence)),
        Err(MembershipError::EvidenceUnavailable) => Ok(None),
        Err(_) => Err(Refusal::EvidenceUnavailable),
    }
}

fn project(
    evidence: CommittedTrustEvidence,
    predecessor: Option<[u8; 32]>,
) -> Result<Checkpoint, Refusal> {
    let canonical = evidence
        .checkpoint_bytes(predecessor)
        .map_err(|_| Refusal::Invalid)?;
    let position: Position = evidence
        .configuration
        .revision
        .ok_or(Refusal::Invalid)?
        .into();
    if LogPosition::from(position) != evidence.position {
        return Err(Refusal::Invalid);
    }
    let checkpoint = Checkpoint {
        installation_id: evidence.installation_id,
        epoch: evidence.epoch,
        position,
        predecessor,
        voter_sets: evidence.configuration.voter_sets,
        authorities: evidence.trust_bundle,
        endpoints: evidence.configuration.endpoints,
        peers: evidence.configuration.peers,
        leaf_pins: evidence.configuration.leaf_pins,
        final_disposition: evidence.final_disposition,
        alternate_leaf_pins: evidence.configuration.alternate_leaf_pins,
    };
    checkpoint.validate()?;
    if checkpoint.message()? != canonical {
        return Err(Refusal::Invalid);
    }
    Ok(checkpoint)
}

pub async fn attest(
    source: &impl CheckpointEvidence,
    requested: &Checkpoint,
    signer: Uuid,
    key: &KeyPair,
) -> Result<Vec<u8>, Refusal> {
    let committed = source
        .committed_trust_evidence(requested.position)
        .await?
        .ok_or(Refusal::EvidenceUnavailable)?;
    requested.sign_committed(&committed, signer, key)
}

pub async fn current(store: &SqliteStore) -> Result<Checkpoint, Refusal> {
    let snapshot = store
        .read_control_snapshot()
        .await
        .map_err(|_| Refusal::EvidenceUnavailable)?
        .ok_or(Refusal::EvidenceUnavailable)?;
    CheckpointEvidence::committed_trust_evidence(store, snapshot.membership.into())
        .await?
        .ok_or(Refusal::EvidenceUnavailable)
}

/// Return the immediate successor within the bounded retained history.
/// A claim outside the retained range must start with an independent pin.
pub async fn successor(
    store: &SqliteStore,
    anchor: Position,
) -> Result<Option<Checkpoint>, Refusal> {
    let mut position = current(store).await?.position;
    if position == anchor {
        return Ok(None);
    }
    for _ in 0..RETAINED_STEPS {
        let evidence = exact_evidence(store, position)
            .await?
            .ok_or(Refusal::EvidenceUnavailable)?;
        let prior: Position = evidence
            .predecessor
            .as_ref()
            .and_then(|configuration| configuration.revision)
            .ok_or(Refusal::Fork)?
            .into();
        if prior == anchor {
            return CheckpointEvidence::committed_trust_evidence(store, position).await;
        }
        if prior.index < anchor.index || prior.index >= position.index {
            return Err(Refusal::Fork);
        }
        position = prior;
    }
    Err(Refusal::EvidenceUnavailable)
}

impl Checkpoint {
    fn message(&self) -> Result<Vec<u8>, Refusal> {
        let mut bytes = CONTEXT.to_vec();
        serde_json::to_writer(&mut bytes, self).map_err(|_| Refusal::Invalid)?;
        Ok(bytes)
    }

    pub fn id(&self) -> Result<[u8; 32], Refusal> {
        // The position and configuration identify the anchor. Signatures also
        // cover its predecessor, which does not participate in this digest.
        let mut anchor = self.clone();
        anchor.predecessor = None;
        digest::digest(&digest::SHA256, &anchor.message()?)
            .as_ref()
            .try_into()
            .map_err(|_| Refusal::Invalid)
    }

    pub fn validates_pins(&self, installation: Uuid, pins: &[PublicControlCa]) -> bool {
        let voters = self.voter_sets.iter().flatten().collect::<BTreeSet<_>>();
        self.installation_id == installation
            && self.validate().is_ok()
            && voters.len() == pins.len()
            && voters
                .iter()
                .all(|node| pins.contains(&self.authorities[node]))
    }

    pub fn enrolment_material(&self) -> (Vec<SocketAddr>, Vec<PublicControlCa>) {
        let voters = self
            .voter_sets
            .iter()
            .flatten()
            .copied()
            .collect::<BTreeSet<_>>();
        let mut endpoints = Vec::new();
        let mut authorities = Vec::new();
        for node in voters {
            if let Some(ca) = self.authorities.get(&node) {
                authorities.push(ca.clone());
            }
            if let Some(advertised) = self.endpoints.get(&node) {
                for &address in advertised {
                    if endpoints.len() < 16 && !endpoints.contains(&address) {
                        endpoints.push(address);
                    }
                }
            }
        }
        (endpoints, authorities)
    }

    pub fn voter_endpoints(&self) -> Vec<Vec<SocketAddr>> {
        self.voter_sets
            .iter()
            .flatten()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .filter_map(|voter| self.endpoints.get(voter))
            .filter(|addresses| !addresses.is_empty())
            .cloned()
            .collect()
    }

    fn validate(&self) -> Result<(), Refusal> {
        let voters = self.voter_sets.as_slice();
        if self.epoch == 0
            || !matches!(voters, [_] | [_, _])
            || voters.iter().any(|set| {
                set.is_empty()
                    || set.len() > MAX_VOTERS
                    || !set.iter().all(|node| self.authorities.contains_key(node))
            })
            || self.authorities.len() > MAX_VOTERS
            || self.peers.len() > MAX_VOTERS
            || self.peers.iter().any(|(node, peer)| {
                peer.identity.installation_id != self.installation_id
                    || peer.identity.epoch != self.epoch
                    || peer.identity.node_id != *node
                    || peer.identity.incarnation == 0
                    || peer.addresses.len() > 4
                    || peer
                        .addresses
                        .iter()
                        .any(|addr| addr.port() == 0 || addr.ip().is_unspecified())
            })
            || self.endpoints.len() > MAX_VOTERS
            || self.endpoints.iter().any(|(node, addresses)| {
                !self.authorities.contains_key(node)
                    || addresses.len() > 16
                    || addresses
                        .iter()
                        .any(|address| address.port() == 0 || address.ip().is_unspecified())
            })
        {
            return Err(Refusal::Invalid);
        }
        match (voters, &self.final_disposition) {
            ([_], None) => {}
            ([old, target], Some(plan))
                if old.difference(target).copied().eq(plan.keys().copied()) => {}
            _ => return Err(Refusal::Invalid),
        }
        let mut distinct_pins = BTreeSet::new();
        if self.leaf_pins.iter().any(|(node, pin)| {
            !self.peers.contains_key(node)
                || pin.is_empty()
                || pin.len() > 512
                || !distinct_pins.insert(pin)
        }) {
            return Err(Refusal::Invalid);
        }
        if self.alternate_leaf_pins.iter().any(|(node, pin)| {
            !self.leaf_pins.contains_key(node)
                || pin.is_empty()
                || pin.len() > 512
                || !distinct_pins.insert(pin)
        }) {
            return Err(Refusal::Invalid);
        }
        let mut distinct = BTreeSet::new();
        for ca in self.authorities.values() {
            if !distinct.insert(ca_public_key(ca)?) {
                return Err(Refusal::Invalid);
            }
        }
        Ok(())
    }

    /// The caller passes the exact checkpoint reconstructed from the local
    /// committed evidence. Failed or unavailable evidence yields no signature.
    fn sign_committed(
        &self,
        committed: &Self,
        signer: Uuid,
        key: &KeyPair,
    ) -> Result<Vec<u8>, Refusal> {
        self.validate()?;
        let ca = self.authorities.get(&signer).ok_or(Refusal::Invalid)?;
        if self != committed
            || key.algorithm() != &rcgen::PKCS_ECDSA_P256_SHA256
            || ca_public_key(ca)? != key.der_bytes()
        {
            return Err(Refusal::Invalid);
        }
        key.sign(&self.message()?).map_err(|_| Refusal::Invalid)
    }
}

impl Proof {
    pub fn has_valid_signature(&self, trusted: &Checkpoint, signer: Uuid) -> bool {
        let Some(signature) = self.signatures.get(&signer) else {
            return false;
        };
        let Some(authority) = trusted.authorities.get(&signer) else {
            return false;
        };
        let (Ok(key), Ok(message)) = (ca_public_key(authority), self.checkpoint.message()) else {
            return false;
        };
        signature::UnparsedPublicKey::new(&signature::ECDSA_P256_SHA256_ASN1, key)
            .verify(&message, signature)
            .is_ok()
    }

    pub fn verify(&self, trusted: &Checkpoint) -> Result<(), Refusal> {
        trusted.validate()?;
        self.checkpoint.validate()?;
        let next = &self.checkpoint;
        if next.installation_id != trusted.installation_id || next.epoch != trusted.epoch {
            return Err(Refusal::Invalid);
        }
        if next == trusted {
            return Ok(());
        }
        if next.position.index <= trusted.position.index
            || next.position.term < trusted.position.term
            || next.predecessor != Some(trusted.id()?)
        {
            return Err(Refusal::Fork);
        }
        let signers = match (trusted.voter_sets.as_slice(), next.voter_sets.as_slice()) {
            (old, new) if old == new => old,
            ([old], [first, _]) if old == first => trusted.voter_sets.as_slice(),
            ([old, pending], [final_set]) if pending == final_set => {
                use canaveral_store::replication::DepartingVoter;
                let plan = trusted.final_disposition.as_ref().ok_or(Refusal::Invalid)?;
                if !old.difference(pending).copied().eq(plan.keys().copied()) {
                    return Err(Refusal::Fork);
                }
                let removed: BTreeSet<_> = plan
                    .iter()
                    .filter_map(|(id, disposition)| {
                        (*disposition == DepartingVoter::Remove).then_some(*id)
                    })
                    .collect();
                let untrusted: BTreeSet<_> = plan
                    .iter()
                    .filter_map(|(id, disposition)| {
                        matches!(
                            disposition,
                            DepartingVoter::Remove
                                | DepartingVoter::RetainLearner { keep_ca: false }
                        )
                        .then_some(*id)
                    })
                    .collect();
                if next.final_disposition.is_some()
                    || !final_projection(&trusted.peers, &next.peers, &removed)
                    || !final_projection(&trusted.authorities, &next.authorities, &untrusted)
                    || !final_projection(&trusted.endpoints, &next.endpoints, &untrusted)
                    || !final_projection(&trusted.leaf_pins, &next.leaf_pins, &removed)
                    || !final_projection(
                        &trusted.alternate_leaf_pins,
                        &next.alternate_leaf_pins,
                        &removed,
                    )
                {
                    return Err(Refusal::Fork);
                }
                next.voter_sets.as_slice()
            }
            _ => return Err(Refusal::Fork),
        };
        if self.signatures.len() > 2 * MAX_VOTERS {
            return Err(Refusal::Invalid);
        }
        let message = next.message()?;
        // The verified joint checkpoint has already authorized the target.
        // Its final projection introduces no keys or addresses. A target
        // quorum can attest it even if departed voters did not apply it.
        for voters in signers {
            let mut verified = 0;
            for voter in voters {
                let Some(sig) = self.signatures.get(voter) else {
                    continue;
                };
                let authority = &trusted.authorities[voter];
                let key = ca_public_key(authority)?;
                if signature::UnparsedPublicKey::new(&signature::ECDSA_P256_SHA256_ASN1, key)
                    .verify(&message, sig)
                    .is_ok()
                {
                    verified += 1;
                }
            }
            if verified <= voters.len() / 2 {
                return Err(Refusal::InsufficientQuorum);
            }
        }
        Ok(())
    }
}

fn final_projection<V: PartialEq>(
    old: &BTreeMap<Uuid, V>,
    next: &BTreeMap<Uuid, V>,
    departing: &BTreeSet<Uuid>,
) -> bool {
    old.iter()
        .filter(|(id, _)| !departing.contains(id))
        .eq(next.iter())
}

/// Validate the entire chain before exposing any replacement for the pinned
/// checkpoint. A rejected chain leaves the caller's current anchor intact.
pub fn follow(trusted: &Checkpoint, chain: &[Proof]) -> Result<Checkpoint, Refusal> {
    if chain.len() > RETAINED_STEPS {
        return Err(Refusal::EvidenceUnavailable);
    }
    let mut verified = trusted;
    for proof in chain {
        proof.verify(verified)?;
        verified = &proof.checkpoint;
    }
    Ok(verified.clone())
}

fn ca_public_key(ca: &PublicControlCa) -> Result<Vec<u8>, Refusal> {
    use base64::{engine::general_purpose::STANDARD, Engine};
    let der = STANDARD
        .decode(ca.certificate())
        .map_err(|_| Refusal::Invalid)?;
    let (tail, parsed) = x509_parser::parse_x509_certificate(&der).map_err(|_| Refusal::Invalid)?;
    if !tail.is_empty() || !parsed.is_ca() {
        return Err(Refusal::Invalid);
    }
    Ok(parsed.public_key().subject_public_key.data.to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::{engine::general_purpose::STANDARD, Engine};

    fn setup() -> (Vec<KeyPair>, Checkpoint) {
        let keys: Vec<_> = (0..4)
            .map(|_| KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap())
            .collect();
        let authorities = keys
            .iter()
            .enumerate()
            .map(|(index, key)| {
                let mut cert = rcgen::CertificateParams::default();
                cert.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Constrained(0));
                let ca = cert.self_signed(key).unwrap();
                (
                    Uuid::from_u128(index as u128 + 1),
                    PublicControlCa::from_base64(&STANDARD.encode(ca.der())).unwrap(),
                )
            })
            .collect();
        let initial = Checkpoint {
            installation_id: Uuid::from_u128(42),
            epoch: 1,
            position: Position {
                term: 1,
                index: 10,
                leader: Uuid::from_u128(1),
            },
            predecessor: None,
            voter_sets: [vec![1, 2, 3].into_iter().map(Uuid::from_u128).collect()].into(),
            authorities,
            endpoints: BTreeMap::new(),
            peers: BTreeMap::new(),
            leaf_pins: Default::default(),
            final_disposition: None,
            alternate_leaf_pins: Default::default(),
        };
        (keys, initial)
    }

    fn update(trusted: &Checkpoint) -> Checkpoint {
        let mut next = trusted.clone();
        next.position.index += 1;
        next.predecessor = Some(trusted.id().unwrap());
        next
    }

    fn signed(checkpoint: Checkpoint, keys: &[KeyPair], signers: &[u128]) -> Proof {
        let signatures = signers
            .iter()
            .copied()
            .map(|id| {
                let signer = Uuid::from_u128(id);
                (
                    signer,
                    checkpoint
                        .sign_committed(&checkpoint, signer, &keys[id as usize - 1])
                        .unwrap(),
                )
            })
            .collect();
        Proof {
            checkpoint,
            signatures,
        }
    }

    #[test]
    fn rejects_one_former_control_and_conflicting_same_position() {
        let (keys, initial) = setup();
        let mut genuine = update(&initial);
        genuine
            .endpoints
            .insert(Uuid::from_u128(1), vec!["127.0.0.1:8000".parse().unwrap()]);
        let mut forged = genuine.clone();
        forged.endpoints.clear();
        let forgery = signed(forged, &keys, &[1]);
        assert_eq!(forgery.verify(&initial), Err(Refusal::InsufficientQuorum));
        let committed = signed(genuine, &keys, &[2, 3]);
        assert_eq!(committed.verify(&initial), Ok(()));
        assert_eq!(forgery.verify(&committed.checkpoint), Err(Refusal::Fork));
    }

    #[test]
    fn final_projection_needs_target_majority_and_refuses_a_skipped_step() {
        let (keys, initial) = setup();
        let mut joint = update(&initial);
        joint
            .voter_sets
            .push([2, 3, 4].into_iter().map(Uuid::from_u128).collect());
        joint.final_disposition = Some(
            [(
                Uuid::from_u128(1),
                canaveral_store::replication::DepartingVoter::RetainLearner { keep_ca: false },
            )]
            .into_iter()
            .collect(),
        );
        assert_eq!(
            signed(joint.clone(), &keys, &[1, 2]).verify(&initial),
            Ok(())
        );
        assert_eq!(
            signed(joint.clone(), &keys, &[2, 3]).verify(&initial),
            Ok(())
        );
        let mut final_config = update(&joint);
        final_config.voter_sets.remove(0);
        final_config.final_disposition = None;
        final_config.authorities.remove(&Uuid::from_u128(1));
        assert_eq!(
            signed(final_config.clone(), &keys, &[2]).verify(&joint),
            Err(Refusal::InsufficientQuorum)
        );
        assert_eq!(
            signed(final_config.clone(), &keys, &[3, 4]).verify(&joint),
            Ok(())
        );
        let mut forged = final_config.clone();
        forged
            .endpoints
            .insert(Uuid::from_u128(3), vec!["127.0.0.1:8123".parse().unwrap()]);
        assert_eq!(
            signed(forged, &keys, &[3, 4]).verify(&joint),
            Err(Refusal::Fork)
        );
        final_config.predecessor = Some(initial.id().unwrap());
        assert_eq!(
            signed(final_config, &keys, &[2, 3]).verify(&initial),
            Err(Refusal::Fork)
        );
    }

    #[test]
    fn sole_pin_authorizes_expansion_and_a_fork_preserves_the_anchor() {
        let (keys, initial) = setup();
        let mut sole = initial.clone();
        sole.voter_sets[0].retain(|voter| *voter == Uuid::from_u128(1));
        let mut joint = update(&sole);
        joint.voter_sets.push(initial.voter_sets[0].clone());
        joint.final_disposition = Some(BTreeMap::new());
        assert_eq!(
            signed(joint.clone(), &keys, &[2, 3]).verify(&sole),
            Err(Refusal::InsufficientQuorum)
        );
        assert_eq!(signed(joint, &keys, &[1]).verify(&sole), Ok(()));

        let next = update(&initial);
        let accepted = signed(next.clone(), &keys, &[1, 2]);
        let mut fork = next.clone();
        fork.endpoints
            .insert(Uuid::from_u128(1), vec!["127.0.0.1:8000".parse().unwrap()]);
        assert_eq!(
            fork.sign_committed(&next, Uuid::from_u128(1), &keys[0]),
            Err(Refusal::Invalid)
        );
        assert_eq!(
            follow(&initial, &[accepted.clone(), signed(fork, &keys, &[1, 2])]),
            Err(Refusal::Fork)
        );
        assert_eq!(follow(&initial, &[accepted]), Ok(next));
    }

    #[tokio::test]
    async fn signer_requires_matching_evidence_at_the_requested_position() {
        struct Evidence(Checkpoint);
        impl CheckpointEvidence for Evidence {
            async fn committed_trust_evidence(
                &self,
                position: Position,
            ) -> Result<Option<Checkpoint>, Refusal> {
                Ok((self.0.position == position).then(|| self.0.clone()))
            }
        }

        let (keys, initial) = setup();
        let source = Evidence(update(&initial));
        let voter = Uuid::from_u128(1);
        assert!(attest(&source, &source.0, voter, &keys[0]).await.is_ok());
        assert_eq!(
            attest(&source, &initial, voter, &keys[0]).await,
            Err(Refusal::EvidenceUnavailable)
        );
        let mut uncommitted = source.0.clone();
        uncommitted
            .endpoints
            .insert(voter, vec!["127.0.0.1:8000".parse().unwrap()]);
        assert_eq!(
            attest(&source, &uncommitted, voter, &keys[0]).await,
            Err(Refusal::Invalid)
        );
    }
}
