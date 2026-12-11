//! Verification over signed control checkpoints.
use canaveral_domain::PublicControlCa;
use ring::{digest, signature};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    net::SocketAddr,
};
use uuid::Uuid;

const CONTEXT: &[u8] = b"canaveral/committed-control-checkpoint/1\0";
const MAX_VOTERS: usize = 32;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Position {
    pub index: u64,
    pub term: u64,
    pub leader: Uuid,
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
    IndependentPinRequired,
}

impl Checkpoint {
    fn message(&self) -> Result<Vec<u8>, Refusal> {
        let mut bytes = CONTEXT.to_vec();
        serde_json::to_writer(&mut bytes, self).map_err(|_| Refusal::Invalid)?;
        Ok(bytes)
    }

    pub fn id(&self) -> Result<[u8; 32], Refusal> {
        digest::digest(&digest::SHA256, &self.message()?)
            .as_ref()
            .try_into()
            .map_err(|_| Refusal::Invalid)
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
            || self.endpoints.len() > MAX_VOTERS
            || self.endpoints.iter().any(|(node, addresses)| {
                !self.authorities.contains_key(node)
                    || addresses.len() > 4
                    || addresses
                        .iter()
                        .any(|address| address.port() == 0 || address.ip().is_unspecified())
            })
        {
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

impl Proof {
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
        if matches!(trusted.voter_sets.as_slice(), [sole] if sole.len() == 1) {
            return Err(Refusal::IndependentPinRequired);
        }
        if next.position.index <= trusted.position.index
            || next.position.term < trusted.position.term
            || next.predecessor != Some(trusted.id()?)
        {
            return Err(Refusal::Fork);
        }
        match (trusted.voter_sets.as_slice(), next.voter_sets.as_slice()) {
            (old, new) if old == new => {}
            ([old], [first, _]) if old == first => {}
            ([_, pending], [final_set]) if pending == final_set => {}
            _ => return Err(Refusal::Fork),
        }
        if self.signatures.len() > 2 * MAX_VOTERS {
            return Err(Refusal::Invalid);
        }
        let message = next.message()?;
        // First check the already-pinned configurations. Only that quorum
        // can introduce new keys. For joint consensus, require both sets.
        for configuration in [&trusted, &next] {
            for voters in &configuration.voter_sets {
                let mut verified = 0;
                for voter in voters {
                    let Some(sig) = self.signatures.get(voter) else {
                        continue;
                    };
                    let authority = &configuration.authorities[voter];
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
        }
        Ok(())
    }
}

/// Validate the entire chain before exposing any replacement for the pinned
/// checkpoint. A rejected chain leaves the caller's current anchor intact.
pub fn follow(trusted: &Checkpoint, chain: &[Proof]) -> Result<Checkpoint, Refusal> {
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
    let raw_key = &parsed.public_key().subject_public_key.data;
    if raw_key.len() != 65 || raw_key.first() != Some(&0x04) {
        return Err(Refusal::Invalid);
    }
    Ok(raw_key.to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;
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
    fn verifies_both_joint_majorities_and_refuses_a_skipped_joint_step() {
        let (keys, initial) = setup();
        let mut joint = update(&initial);
        joint
            .voter_sets
            .push([2, 3, 4].into_iter().map(Uuid::from_u128).collect());
        assert_eq!(
            signed(joint.clone(), &keys, &[1, 2]).verify(&initial),
            Err(Refusal::InsufficientQuorum)
        );
        assert_eq!(
            signed(joint.clone(), &keys, &[2, 3]).verify(&initial),
            Ok(())
        );
        let mut final_config = update(&joint);
        final_config.voter_sets.remove(0);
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
    fn refuses_sole_pin_expansion_and_preserves_anchor_on_a_fork() {
        let (keys, initial) = setup();
        let mut sole = initial.clone();
        sole.voter_sets[0].retain(|voter| *voter == Uuid::from_u128(1));
        let mut joint = update(&sole);
        joint.voter_sets.push(initial.voter_sets[0].clone());
        assert_eq!(
            signed(joint, &keys, &[1, 2, 3]).verify(&sole),
            Err(Refusal::IndependentPinRequired)
        );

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
