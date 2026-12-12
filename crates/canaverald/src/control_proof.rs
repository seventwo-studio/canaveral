//! Verification over signed control checkpoints.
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
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub api_endpoints: BTreeMap<Uuid, SocketAddr>,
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
        Ok(Some(proof_from_evidence(evidence)?.checkpoint))
    }
}

pub fn proof_from_evidence(mut evidence: CommittedTrustEvidence) -> Result<Proof, Refusal> {
    let predecessor = predecessor_checkpoint(&evidence)?
        .map(|anchor| anchor.id())
        .transpose()?;
    let signatures = std::mem::take(&mut evidence.archived_signatures);
    let checkpoint = project(evidence, predecessor)?;
    Ok(Proof {
        checkpoint,
        signatures,
    })
}

pub fn predecessor_checkpoint(
    evidence: &CommittedTrustEvidence,
) -> Result<Option<Checkpoint>, Refusal> {
    match (&evidence.predecessor, &evidence.predecessor_trust_bundle) {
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
                api_endpoints: previous.api_endpoints.clone(),
                peers: previous.peers.clone(),
                leaf_pins: previous.leaf_pins.clone(),
                final_disposition: evidence.predecessor_disposition.clone(),
                alternate_leaf_pins: previous.alternate_leaf_pins.clone(),
            };
            anchor.validate()?;
            Ok(Some(anchor))
        }
        (None, None) => Ok(None),
        _ => Err(Refusal::Invalid),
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
    let checkpoint = compose_checkpoint(evidence, predecessor)?;
    checkpoint.validate()?;
    Ok(checkpoint)
}

fn compose_checkpoint(
    evidence: CommittedTrustEvidence,
    predecessor: Option<[u8; 32]>,
) -> Result<Checkpoint, Refusal> {
    let position: Position = evidence
        .configuration
        .revision
        .ok_or(Refusal::Invalid)?
        .into();
    if LogPosition::from(position) != evidence.position {
        return Err(Refusal::Invalid);
    }
    Ok(Checkpoint {
        installation_id: evidence.installation_id,
        epoch: evidence.epoch,
        position,
        predecessor,
        voter_sets: evidence.configuration.voter_sets,
        authorities: evidence.trust_bundle,
        endpoints: evidence.configuration.endpoints,
        api_endpoints: evidence.configuration.api_endpoints,
        peers: evidence.configuration.peers,
        leaf_pins: evidence.configuration.leaf_pins,
        final_disposition: evidence.final_disposition,
        alternate_leaf_pins: evidence.configuration.alternate_leaf_pins,
    })
}

/// Check the canonical wire layout once before accepting membership traffic.
pub fn check_signing_encoding() -> Result<(), Refusal> {
    use canaveral_store::replication::{Configuration, DepartingVoter};
    let first = Uuid::from_u128(1);
    let next = Uuid::from_u128(2);
    let revision = Revision {
        term: 2,
        leader: first,
        index: 3,
    };
    let configuration = Configuration {
        revision: Some(revision),
        voter_sets: vec![BTreeSet::from([first]), BTreeSet::from([next])],
        learners: BTreeMap::new(),
        peers: BTreeMap::new(),
        endpoints: BTreeMap::from([(first, vec![SocketAddr::from(([127, 0, 0, 1], 8080))])]),
        api_endpoints: BTreeMap::from([(first, SocketAddr::from(([127, 0, 0, 1], 8081)))]),
        leaf_pins: BTreeMap::from([(first, vec![1, 2, 3])]),
        alternate_leaf_pins: BTreeMap::from([(first, vec![4, 5, 6])]),
    };
    let evidence = CommittedTrustEvidence {
        installation_id: Uuid::from_u128(3),
        epoch: 1,
        position: Position::from(revision).into(),
        predecessor: Some(configuration.clone()),
        configuration,
        trust_bundle: BTreeMap::new(),
        predecessor_trust_bundle: Some(BTreeMap::new()),
        final_disposition: Some(BTreeMap::from([(first, DepartingVoter::Remove)])),
        predecessor_disposition: None,
        archived_signatures: BTreeMap::new(),
    };
    let predecessor = Some([7; 32]);
    let canonical = evidence
        .checkpoint_bytes(predecessor)
        .map_err(|_| Refusal::Invalid)?;
    if compose_checkpoint(evidence, predecessor)?.message()? != canonical {
        return Err(Refusal::Invalid);
    }
    Ok(())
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
pub async fn successor(store: &SqliteStore, anchor: Position) -> Result<Option<Proof>, Refusal> {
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
            return proof_from_evidence(evidence).map(Some);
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

    pub fn validate(&self) -> Result<(), Refusal> {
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
            || self.api_endpoints.len() > MAX_VOTERS
            || self.api_endpoints.iter().any(|(node, address)| {
                !self.peers.contains_key(node)
                    || address.port() == 0
                    || address.ip().is_unspecified()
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
}

impl Checkpoint {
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
                    || !final_projection(&trusted.api_endpoints, &next.api_endpoints, &untrusted)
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

pub(crate) fn ca_public_key(ca: &PublicControlCa) -> Result<Vec<u8>, Refusal> {
    use base64::{engine::general_purpose::STANDARD, Engine};
    let der = STANDARD
        .decode(ca.certificate())
        .map_err(|_| Refusal::Invalid)?;
    let (tail, parsed) = x509_parser::parse_x509_certificate(&der).map_err(|_| Refusal::Invalid)?;
    if !tail.is_empty() || !parsed.is_ca() {
        return Err(Refusal::Invalid);
    }
    let raw_key = &parsed.public_key().subject_public_key.data;
    if raw_key.len() != 65 || raw_key.first() != Some(&0x04) {
        return Err(Refusal::Invalid);
    }
    Ok(raw_key.to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn joint_checkpoint_encoding_matches_store() {
        assert_eq!(check_signing_encoding(), Ok(()));
    }

    #[test]
    fn checkpoint_signatures_bind_committed_api_addresses() {
        let (keys, mut anchor) = setup();
        let voter = Uuid::from_u128(1);
        anchor.peers.insert(
            voter,
            Peer {
                identity: canaveral_store::replication::PeerIdentity {
                    installation_id: anchor.installation_id,
                    node_id: voter,
                    incarnation: 1,
                    epoch: anchor.epoch,
                },
                addresses: vec![],
            },
        );
        anchor
            .api_endpoints
            .insert(voter, "127.0.0.1:8080".parse().unwrap());
        let mut next = update(&anchor);
        next.api_endpoints
            .insert(voter, "127.0.0.1:8081".parse().unwrap());
        let mut proof = signed(next, &keys, &[1, 2]);
        assert_eq!(proof.verify(&anchor), Ok(()));
        proof
            .checkpoint
            .api_endpoints
            .insert(voter, "127.0.0.1:8082".parse().unwrap());
        assert_eq!(proof.verify(&anchor), Err(Refusal::InsufficientQuorum));
        proof
            .checkpoint
            .api_endpoints
            .insert(voter, "0.0.0.0:8082".parse().unwrap());
        assert_eq!(proof.verify(&anchor), Err(Refusal::Invalid));
    }
    use base64::{engine::general_purpose::STANDARD, Engine};
    use rcgen::{KeyPair, SigningKey};

    #[test]
    fn rejects_ca_with_a_non_p256_public_key() {
        let key = KeyPair::generate_for(&rcgen::PKCS_ECDSA_P384_SHA384).unwrap();
        let mut cert = rcgen::CertificateParams::default();
        cert.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Constrained(0));
        let ca = cert.self_signed(&key).unwrap();
        let ca = PublicControlCa::from_base64(&STANDARD.encode(ca.der())).unwrap();
        assert_eq!(ca_public_key(&ca), Err(Refusal::Invalid));
    }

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
            api_endpoints: BTreeMap::new(),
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

    #[test]
    fn renewal_projection_pins_only_the_verified_stable_voters() {
        use crate::control_renewal::HostRenewalTrust;
        let (keys, mut checkpoint) = setup();
        let trust = HostRenewalTrust::from_verified_checkpoint(&checkpoint).unwrap();
        let input = trust.configuration();
        assert_eq!(input.roster.keys.len(), 3);
        for (index, key) in keys.iter().take(3).enumerate() {
            assert_eq!(
                input.roster.keys[&Uuid::from_u128(index as u128 + 1)],
                key.public_key_raw()
            );
        }
        assert_eq!(
            input.authenticated_digest,
            input.roster.configuration_digest(input.duration)
        );
        checkpoint
            .voter_sets
            .push(BTreeSet::from([Uuid::from_u128(4)]));
        assert!(HostRenewalTrust::from_verified_checkpoint(&checkpoint).is_none());
        checkpoint.voter_sets.pop();
        checkpoint.epoch += 1;
        assert!(HostRenewalTrust::from_verified_checkpoint(&checkpoint).is_none());
    }

    fn signed(checkpoint: Checkpoint, keys: &[KeyPair], signers: &[u128]) -> Proof {
        let signatures = signers
            .iter()
            .copied()
            .map(|id| {
                let signer = Uuid::from_u128(id);
                (
                    signer,
                    keys[id as usize - 1]
                        .sign(&checkpoint.message().unwrap())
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
    fn archived_successor_is_verifiable_without_contacting_its_signers() {
        use canaveral_store::replication::{Configuration, DepartingVoter};

        let (keys, anchor) = setup();
        let mut joint = update(&anchor);
        joint
            .voter_sets
            .push([2, 3, 4].into_iter().map(Uuid::from_u128).collect());
        joint.final_disposition = Some(BTreeMap::from([(
            Uuid::from_u128(1),
            DepartingVoter::Remove,
        )]));
        let signed = signed(joint.clone(), &keys, &[1, 2]);
        let configuration = |checkpoint: &Checkpoint| Configuration {
            revision: Some(Revision {
                index: checkpoint.position.index,
                term: checkpoint.position.term,
                leader: checkpoint.position.leader,
            }),
            voter_sets: checkpoint.voter_sets.clone(),
            learners: BTreeMap::new(),
            peers: checkpoint.peers.clone(),
            leaf_pins: checkpoint.leaf_pins.clone(),
            alternate_leaf_pins: checkpoint.alternate_leaf_pins.clone(),
            endpoints: checkpoint.endpoints.clone(),
            api_endpoints: checkpoint.api_endpoints.clone(),
        };
        let returned = proof_from_evidence(CommittedTrustEvidence {
            installation_id: joint.installation_id,
            epoch: joint.epoch,
            position: joint.position.into(),
            predecessor: Some(configuration(&anchor)),
            configuration: configuration(&joint),
            trust_bundle: joint.authorities.clone(),
            predecessor_trust_bundle: Some(anchor.authorities.clone()),
            final_disposition: joint.final_disposition.clone(),
            predecessor_disposition: None,
            archived_signatures: signed.signatures,
        })
        .unwrap();
        assert_eq!(returned.checkpoint, joint);
        assert!(returned.verify(&anchor).is_ok());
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
    #[test]
    fn verifies_both_joint_majorities_and_refuses_a_skipped_joint_step() {
        let (keys, initial) = setup();
        let mut joint = update(&initial);
        joint
            .voter_sets
            .push([2, 3, 4].into_iter().map(Uuid::from_u128).collect());
        joint.final_disposition = Some(BTreeMap::from([(
            Uuid::from_u128(1),
            canaveral_store::replication::DepartingVoter::Remove,
        )]));
        let joint_update = update(&joint);
        assert_eq!(
            signed(joint_update.clone(), &keys, &[1, 2]).verify(&joint),
            Err(Refusal::InsufficientQuorum)
        );
        assert_eq!(signed(joint_update, &keys, &[2, 3]).verify(&joint), Ok(()));
        let mut final_config = update(&joint);
        final_config.voter_sets.remove(0);
        final_config.final_disposition = None;
        final_config.authorities.remove(&Uuid::from_u128(1));
        assert_eq!(
            signed(final_config.clone(), &keys, &[2, 3]).verify(&joint),
            Ok(())
        );
        final_config.predecessor = Some(initial.id().unwrap());
        assert_eq!(
            signed(final_config, &keys, &[2, 3]).verify(&initial),
            Err(Refusal::Fork)
        );
    }

    #[test]
    fn majority_of_one_expansion_preserves_anchor_on_a_fork() {
        let (keys, initial) = setup();
        let mut sole = initial.clone();
        sole.voter_sets[0].retain(|voter| *voter == Uuid::from_u128(1));
        let mut joint = update(&sole);
        joint.voter_sets.push(initial.voter_sets[0].clone());
        joint.final_disposition = Some(BTreeMap::new());
        assert_eq!(signed(joint, &keys, &[1, 2, 3]).verify(&sole), Ok(()));

        let next = update(&initial);
        let accepted = signed(next.clone(), &keys, &[1, 2]);
        let mut fork = next.clone();
        fork.endpoints
            .insert(Uuid::from_u128(1), vec!["127.0.0.1:8000".parse().unwrap()]);
        assert_eq!(
            follow(&initial, &[accepted.clone(), signed(fork, &keys, &[1, 2])]),
            Err(Refusal::Fork)
        );
        assert_eq!(follow(&initial, &[accepted]), Ok(next));
    }
}
