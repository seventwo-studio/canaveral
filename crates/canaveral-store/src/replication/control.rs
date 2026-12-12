use super::{Configuration, LogPosition, MembershipError, Peer, PeerIdentity, Revision, MAX_PEERS};
use crate::{
    database::{raft_state, save_raft_state},
    raft::{LogId, Member, Membership, Voters, MEMBERSHIP},
    StoreMarker,
};
use canaveral_domain::{ErrorCode, Node, NodeState, PublicControlCa, StorageResult, StoreError};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    net::SocketAddr,
};
use uuid::Uuid;

const CONTROL: &str = "control";
const RETAINED_EVIDENCE: usize = 16;
const RETAINED_RECEIPTS: usize = 128;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum DepartingVoter {
    Remove,
    RetainLearner { keep_ca: bool },
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct ControlEndpoints {
    pub replication: Vec<SocketAddr>,
    pub enrolment: Vec<SocketAddr>,
    pub api: Option<SocketAddr>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum MembershipChange {
    AddLearner {
        peer: Peer,
        ca: PublicControlCa,
        endpoints: Vec<SocketAddr>,
        leaf_spki: Option<Vec<u8>>,
    },
    RemoveLearner {
        identity: PeerIdentity,
    },
    UpdateEndpoints {
        identity: PeerIdentity,
        endpoints: ControlEndpoints,
        leaf_spki: Option<Vec<u8>>,
    },
    RetireLeafPin {
        identity: PeerIdentity,
        rotation: Revision,
    },
    Transition {
        voters: BTreeSet<Uuid>,
        departing: BTreeMap<Uuid, DepartingVoter>,
    },
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct MembershipIntent {
    pub operation_id: Uuid,
    pub expected_revision: Revision,
    pub change: MembershipChange,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct MembershipReceipt {
    pub operation_id: Uuid,
    pub position: LogPosition,
    #[serde(default)]
    pub aborted: bool,
}

/// The predecessor and result let a verifier advance from a configuration
/// it already trusts, evaluating each constituent majority in a joint step.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct CommittedTrustEvidence {
    pub installation_id: Uuid,
    pub epoch: u64,
    pub position: LogPosition,
    pub predecessor: Option<Configuration>,
    pub configuration: Configuration,
    pub trust_bundle: BTreeMap<Uuid, PublicControlCa>,
    /// The public keys at the predecessor anchor, even when its detailed
    /// evidence has left the retention window.
    pub predecessor_trust_bundle: Option<BTreeMap<Uuid, PublicControlCa>>,
    pub final_disposition: Option<BTreeMap<Uuid, DepartingVoter>>,
    pub predecessor_disposition: Option<BTreeMap<Uuid, DepartingVoter>>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub archived_signatures: BTreeMap<Uuid, Vec<u8>>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct AppliedTrust {
    pub revision: Option<Revision>,
    pub issuers: BTreeMap<Uuid, (PeerIdentity, PublicControlCa)>,
    pub pending_learner: Option<(PeerIdentity, PublicControlCa)>,
    pub endpoints: BTreeMap<Uuid, ControlEndpoints>,
    pub leaf_pins: BTreeMap<Uuid, Vec<u8>>,
    pub alternate_leaf_pins: BTreeMap<Uuid, Vec<u8>>,
    pub staged_key: Option<Uuid>,
}

pub(crate) fn applied_trust(db: &Connection, marker: StoreMarker) -> StorageResult<AppliedTrust> {
    let membership: Option<Membership> = raft_state(db, MEMBERSHIP)?;
    let Some(membership) = membership else {
        return Ok(AppliedTrust::default());
    };
    let local = PeerIdentity::from_marker(marker, 1);
    let control = control_state(db)?;
    let mut trust = AppliedTrust {
        revision: membership.log_id().map(Revision::from_log_id),
        pending_learner: None,
        leaf_pins: leaf_pins(&membership, &control),
        staged_key: None,
        alternate_leaf_pins: control
            .retiring_leaf_pins
            .iter()
            .map(|(id, (_, pin))| (*id, pin.clone()))
            .collect(),
        endpoints: membership
            .nodes()
            .map(|(id, member)| {
                let peer = member.peer(local);
                (
                    *id,
                    control
                        .endpoint_overrides
                        .get(id)
                        .cloned()
                        .unwrap_or(ControlEndpoints {
                            replication: peer.addresses,
                            enrolment: member.control_endpoints.clone(),
                            api: member.api_address,
                        }),
                )
            })
            .collect(),
        issuers: membership
            .nodes()
            .filter(|(id, _)| !control.revoked_learner_cas.contains(id))
            .filter_map(|(id, member)| {
                member
                    .ca
                    .clone()
                    .map(|ca| (*id, (member.peer(local).identity, ca)))
            })
            .collect(),
    };
    if let Some(PendingMembership {
        intent:
            MembershipIntent {
                change:
                    MembershipChange::AddLearner {
                        peer,
                        ca,
                        leaf_spki,
                        ..
                    },
                ..
            },
        ..
    }) = control.pending.clone()
    {
        trust.pending_learner = Some((peer.identity, ca));
        if let Some(key) = leaf_spki {
            trust.leaf_pins.insert(peer.identity.node_id, key);
        }
    }
    if let Some(PendingMembership {
        intent:
            MembershipIntent {
                change:
                    MembershipChange::UpdateEndpoints {
                        identity,
                        leaf_spki: Some(pin),
                        ..
                    },
                ..
            },
        ..
    }) = &control.pending
    {
        if trust
            .leaf_pins
            .get(&identity.node_id)
            .is_some_and(|old| old != pin)
        {
            trust
                .alternate_leaf_pins
                .insert(identity.node_id, pin.clone());
            trust.staged_key = Some(identity.node_id);
        }
    }
    Ok(trust)
}

impl CommittedTrustEvidence {
    /// Canonical signing bytes. The predecessor is the SHA-256 anchor
    /// digest of the predecessor checkpoint with its predecessor set to null.
    pub fn checkpoint_bytes(&self, predecessor: Option<[u8; 32]>) -> serde_json::Result<Vec<u8>> {
        #[derive(Serialize)]
        #[serde(rename_all = "camelCase")]
        struct Checkpoint<'a> {
            installation_id: Uuid,
            epoch: u64,
            position: Position,
            predecessor: Option<[u8; 32]>,
            voter_sets: &'a [BTreeSet<Uuid>],
            authorities: &'a BTreeMap<Uuid, PublicControlCa>,
            endpoints: &'a BTreeMap<Uuid, Vec<SocketAddr>>,
            #[serde(skip_serializing_if = "BTreeMap::is_empty")]
            api_endpoints: &'a BTreeMap<Uuid, SocketAddr>,
            peers: &'a BTreeMap<Uuid, Peer>,
            #[serde(skip_serializing_if = "BTreeMap::is_empty")]
            leaf_pins: &'a BTreeMap<Uuid, Vec<u8>>,
            #[serde(skip_serializing_if = "Option::is_none")]
            final_disposition: &'a Option<BTreeMap<Uuid, DepartingVoter>>,
            #[serde(skip_serializing_if = "BTreeMap::is_empty")]
            alternate_leaf_pins: &'a BTreeMap<Uuid, Vec<u8>>,
        }

        #[derive(Serialize)]
        struct Position {
            index: u64,
            term: u64,
            leader: Uuid,
        }

        let mut bytes = b"canaveral/committed-control-checkpoint/1\0".to_vec();
        serde_json::to_writer(
            &mut bytes,
            &Checkpoint {
                installation_id: self.installation_id,
                epoch: self.epoch,
                position: Position {
                    index: self.position.index,
                    term: self.position.term,
                    leader: self.position.leader,
                },
                predecessor,
                voter_sets: &self.configuration.voter_sets,
                authorities: &self.trust_bundle,
                endpoints: &self.configuration.endpoints,
                api_endpoints: &self.configuration.api_endpoints,
                peers: &self.configuration.peers,
                leaf_pins: &self.configuration.leaf_pins,
                final_disposition: &self.final_disposition,
                alternate_leaf_pins: &self.configuration.alternate_leaf_pins,
            },
        )?;
        Ok(bytes)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum MembershipStep {
    Bootstrap,
    Prepare,
    Abort,
    AddLearner,
    RemoveLearner,
    UpdateEndpoints,
    RetireLeafPin,
    Joint,
    Final,
    Unchanged,
}

pub trait MembershipPolicy: Send + Sync {
    fn allow(
        &self,
        step: MembershipStep,
        current: Option<&Configuration>,
        proposed: Option<&Configuration>,
        intent: Option<&MembershipIntent>,
    ) -> bool;
}

/// A deterministic domain projection of a committed control membership change.
/// Implementations run inside the SQLite apply transaction. They must use
/// only these inputs and the supplied rows and must not perform authorization,
/// networking or clock reads. All replicas must provision the same version.
pub trait MembershipDomainEffect: Send + Sync {
    fn version(&self) -> &str;

    /// Check the exact node row before granting a learner trust or a vote.
    /// Only the supplied values may determine the result. A missing row can
    /// be eligible only for a domain that explicitly permits it.
    fn eligible_learner(
        &self,
        node: Option<&Node>,
        peer: &Peer,
        ca: &PublicControlCa,
        leaf_spki: Option<&[u8]>,
    ) -> bool;
    fn remove_control_authority(
        &self,
        rows: &mut dyn canaveral_domain::Transaction,
        identity: PeerIdentity,
        position: LogPosition,
    ) -> StorageResult<()>;
}

pub(super) struct AllowMembership;

impl MembershipPolicy for AllowMembership {
    fn allow(
        &self,
        _: MembershipStep,
        _: Option<&Configuration>,
        _: Option<&Configuration>,
        _: Option<&MembershipIntent>,
    ) -> bool {
        true
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct MembershipEffect {
    pub(super) operation_id: Uuid,
    pub(super) intent_position: LogPosition,
    pub(super) previous: Revision,
    pub(crate) step: MembershipStep,
    pub(crate) domain_effect: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PendingMembership {
    pub intent: MembershipIntent,
    pub position: LogPosition,
    pub joint: Option<Revision>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub(crate) struct ControlState {
    pub(super) pending: Option<PendingMembership>,
    pub(super) receipts: BTreeMap<u64, (MembershipIntent, LogPosition, MembershipReceipt)>,
    pub(super) evidence: BTreeMap<u64, CommittedTrustEvidence>,
    pub(super) revoked_learner_cas: BTreeSet<Uuid>,
    endpoint_overrides: BTreeMap<Uuid, ControlEndpoints>,
    pin_overrides: BTreeMap<Uuid, Vec<u8>>,
    retiring_leaf_pins: BTreeMap<Uuid, (Revision, Vec<u8>)>,
}

impl ControlState {
    pub(crate) fn valid_snapshot(
        &self,
        identity: StoreMarker,
        applied: LogId,
        membership: &Membership,
    ) -> bool {
        if self.evidence.len() > RETAINED_EVIDENCE || self.receipts.len() > RETAINED_RECEIPTS {
            return false;
        }
        if self.retiring_leaf_pins.iter().any(|(id, (rotation, pin))| {
            membership.get_node(id).is_none() || !valid_pin(pin) || rotation.index > applied.index
        }) || self.endpoint_overrides.iter().any(|(id, endpoints)| {
            membership.get_node(id).is_none()
                || endpoints.replication.len() > 4
                || !valid_control_endpoints(&endpoints.replication)
                || !valid_control_endpoints(&endpoints.enrolment)
                || !valid_control_endpoints(endpoints.api.as_slice())
        }) || self
            .pin_overrides
            .iter()
            .any(|(id, key)| membership.get_node(id).is_none() || !valid_pin(key))
        {
            return false;
        }
        let mut previous: Option<&CommittedTrustEvidence> = None;
        for (index, evidence) in &self.evidence {
            let position = evidence.position;
            if evidence.installation_id != identity.installation_id
                || evidence.epoch != identity.epoch
                || position.index != *index
                || position.index > applied.index
                || evidence.configuration.revision
                    != Some(Revision {
                        term: position.term,
                        leader: position.leader,
                        index: position.index,
                    })
                || evidence.predecessor.is_some() != evidence.predecessor_trust_bundle.is_some()
                || evidence.predecessor.as_ref().is_some_and(|predecessor| {
                    predecessor
                        .revision
                        .is_none_or(|revision| revision.index >= position.index)
                })
                || (!evidence.archived_signatures.is_empty()
                    && !super::archive::valid_signatures(evidence, &evidence.archived_signatures))
                || previous.is_some_and(|expected| {
                    evidence.predecessor.as_ref() != Some(&expected.configuration)
                        || evidence.predecessor_trust_bundle.as_ref()
                            != Some(&expected.trust_bundle)
                        || evidence.predecessor_disposition != expected.final_disposition
                })
            {
                return false;
            }
            previous = Some(evidence);
        }
        let Some(last) = self.evidence.last_key_value().map(|(_, evidence)| evidence) else {
            return !trusted(membership) && self.pending.is_none() && self.receipts.is_empty();
        };
        let local = PeerIdentity::from_marker(identity, 1);
        if self.revoked_learner_cas.iter().any(|id| {
            membership.get_node(id).is_none() || membership.voter_ids().any(|voter| voter == *id)
        }) {
            return false;
        }
        let trust = trust_bundle(membership, &self.revoked_learner_cas);
        if last.configuration != trust_configuration(local, membership, self)
            || last.trust_bundle != trust
        {
            return false;
        }
        if let [_, target] = last.configuration.voter_sets.as_slice() {
            let Some(pending) = &self.pending else {
                return false;
            };
            let MembershipChange::Transition { voters, departing } = &pending.intent.change else {
                return false;
            };
            if pending.joint != last.configuration.revision
                || voters != target
                || last.final_disposition.as_ref() != Some(departing)
            {
                return false;
            }
        } else if last.final_disposition.is_some() {
            return false;
        }
        self.pending.as_ref().is_none_or(|pending| {
            pending.position.index <= applied.index
                && pending.joint.or(Some(pending.intent.expected_revision))
                    == last.configuration.revision
        }) && self
            .receipts
            .iter()
            .all(|(index, (intent, prepared, receipt))| {
                *index == receipt.position.index
                    && *index <= applied.index
                    && prepared.index < *index
                    && intent.operation_id == receipt.operation_id
            })
    }
}

pub(crate) fn control_state(db: &Connection) -> StorageResult<ControlState> {
    Ok(raft_state(db, CONTROL)?.unwrap_or_default())
}

pub(crate) fn save_control_state(db: &Connection, state: &ControlState) -> StorageResult<()> {
    save_raft_state(db, CONTROL, state)
}

pub(super) fn configuration(local: PeerIdentity, membership: &Membership) -> Configuration {
    let peers: BTreeMap<_, _> = membership
        .nodes()
        .map(|(id, member)| (*id, member.peer(local)))
        .collect();
    let voters = membership.voter_ids().collect::<BTreeSet<_>>();
    Configuration {
        revision: membership.log_id().map(Revision::from_log_id),
        voter_sets: membership.get_joint_config().clone(),
        learners: peers
            .iter()
            .filter(|(id, _)| !voters.contains(id))
            .map(|(id, peer)| (*id, peer.clone()))
            .collect(),
        peers,
        leaf_pins: membership
            .nodes()
            .filter_map(|(id, member)| member.leaf_spki.clone().map(|key| (*id, key)))
            .collect(),
        alternate_leaf_pins: Default::default(),
        api_endpoints: membership
            .nodes()
            .filter(|(_, member)| member.ca.is_some())
            .filter_map(|(id, member)| member.api_address.map(|address| (*id, address)))
            .collect(),
        endpoints: membership
            .nodes()
            .filter(|(_, member)| member.ca.is_some())
            .map(|(id, member)| (*id, member.control_endpoints.clone()))
            .collect(),
    }
}

pub(super) fn trust_configuration(
    local: PeerIdentity,
    membership: &Membership,
    state: &ControlState,
) -> Configuration {
    let mut configuration = configuration(local, membership);
    for (id, endpoints) in &state.endpoint_overrides {
        if let Some(peer) = configuration.peers.get_mut(id) {
            peer.addresses.clone_from(&endpoints.replication);
        }
        if let Some(peer) = configuration.learners.get_mut(id) {
            peer.addresses.clone_from(&endpoints.replication);
        }
        if let Some(current) = configuration.endpoints.get_mut(id) {
            current.clone_from(&endpoints.enrolment);
            if let Some(address) = endpoints.api {
                configuration.api_endpoints.insert(*id, address);
            } else {
                configuration.api_endpoints.remove(id);
            }
        }
    }
    configuration.leaf_pins = leaf_pins(membership, state);
    configuration.alternate_leaf_pins = state
        .retiring_leaf_pins
        .iter()
        .map(|(id, (_, pin))| (*id, pin.clone()))
        .collect();
    configuration
        .endpoints
        .retain(|id, _| !state.revoked_learner_cas.contains(id));
    configuration
        .api_endpoints
        .retain(|id, _| !state.revoked_learner_cas.contains(id));
    configuration
}

fn leaf_pins(membership: &Membership, state: &ControlState) -> BTreeMap<Uuid, Vec<u8>> {
    membership
        .nodes()
        .filter_map(|(id, member)| {
            state
                .pin_overrides
                .get(id)
                .or(member.leaf_spki.as_ref())
                .cloned()
                .map(|key| (*id, key))
        })
        .collect()
}

pub(crate) fn valid_pin(key: &[u8]) -> bool {
    use x509_parser::prelude::FromDer;
    key.len() <= 512
        && x509_parser::prelude::SubjectPublicKeyInfo::from_der(key)
            .is_ok_and(|(tail, _)| tail.is_empty())
}

pub(super) fn check_pin_change(
    membership: &Membership,
    state: &ControlState,
    change: &MembershipChange,
) -> Result<(), MembershipError> {
    let (subject, pin, adding) = match change {
        MembershipChange::AddLearner {
            peer, leaf_spki, ..
        } => (peer.identity, leaf_spki, true),
        MembershipChange::UpdateEndpoints {
            identity,
            leaf_spki,
            ..
        } => (*identity, leaf_spki, false),
        MembershipChange::RetireLeafPin { identity, rotation } => {
            return state
                .retiring_leaf_pins
                .get(&identity.node_id)
                .filter(|(began, _)| began == rotation)
                .map(|_| ())
                .ok_or(MembershipError::StaleRevision);
        }
        _ => return Ok(()),
    };
    let pins = leaf_pins(membership, state);
    let valid = match pin {
        Some(pin) => {
            // Installing a first pin on a live member has no enrolled
            // key to overlap. Bootstrap and learner admission set it.
            (adding || pins.contains_key(&subject.node_id))
                && valid_pin(pin)
                && !state.retiring_leaf_pins.contains_key(&subject.node_id)
                && !state
                    .retiring_leaf_pins
                    .values()
                    .any(|(_, existing)| existing == pin)
                && !pins
                    .iter()
                    .any(|(id, existing)| *id != subject.node_id && existing == pin)
        }
        None => !adding || pins.is_empty(),
    };
    valid
        .then_some(())
        .ok_or(MembershipError::InvalidConfiguration)
}

fn trust_bundle(
    membership: &Membership,
    revoked: &BTreeSet<Uuid>,
) -> BTreeMap<Uuid, PublicControlCa> {
    membership
        .nodes()
        .filter(|(id, _)| !revoked.contains(id))
        .filter_map(|(id, member)| member.ca.clone().map(|ca| (*id, ca)))
        .collect()
}

pub(super) fn trusted(membership: &Membership) -> bool {
    membership.nodes().any(|(_, member)| member.ca.is_some())
}

pub(crate) fn valid_control_endpoints(endpoints: &[SocketAddr]) -> bool {
    endpoints.len() <= 16
        && endpoints
            .iter()
            .all(|endpoint| endpoint.port() != 0 && !endpoint.ip().is_unspecified())
}

pub(super) fn next_config(
    old: &Membership,
    change: &MembershipChange,
    local: PeerIdentity,
) -> Result<(MembershipStep, Voters), MembershipError> {
    let mut members: BTreeMap<_, _> = old.nodes().map(|(id, node)| (*id, node.clone())).collect();
    let invalid = MembershipError::InvalidConfiguration;
    let (step, voter_sets) = match change {
        MembershipChange::AddLearner {
            peer,
            ca,
            endpoints,
            leaf_spki,
        } => {
            if old.get_joint_config().len() != 1
                || !local.same_group(peer.identity)
                || !peer.identity.valid()
                || peer.addresses.len() > 4
                || !valid_control_endpoints(endpoints)
                || !super::archive::can_sign_checkpoints(ca)
                || members.len() >= MAX_PEERS
                || members.contains_key(&peer.identity.node_id)
                || members.values().any(|member| {
                    member
                        .ca
                        .as_ref()
                        .is_some_and(|existing| existing.shares_key_with(ca))
                })
            {
                return Err(invalid);
            }
            let mut member = Member::from_peer(peer);
            member.ca = Some(ca.clone());
            member.leaf_spki.clone_from(leaf_spki);
            member.control_endpoints.clone_from(endpoints);
            members.insert(peer.identity.node_id, member);
            (MembershipStep::AddLearner, old.get_joint_config().clone())
        }
        MembershipChange::RemoveLearner { identity } => {
            if old.get_joint_config().len() != 1
                || !local.same_group(*identity)
                || old.voter_ids().any(|id| id == identity.node_id)
                || members
                    .get(&identity.node_id)
                    .is_none_or(|member| member.incarnation() != identity.incarnation)
            {
                return Err(invalid);
            }
            members.remove(&identity.node_id);
            (
                MembershipStep::RemoveLearner,
                old.get_joint_config().clone(),
            )
        }
        MembershipChange::UpdateEndpoints {
            identity,
            endpoints,
            ..
        } => {
            if old.get_joint_config().len() != 1
                || !local.same_group(*identity)
                || members
                    .get(&identity.node_id)
                    .is_none_or(|member| member.incarnation() != identity.incarnation)
                || endpoints.replication.len() > 4
                || !valid_control_endpoints(&endpoints.replication)
                || !valid_control_endpoints(&endpoints.enrolment)
                || !valid_control_endpoints(endpoints.api.as_slice())
            {
                return Err(invalid);
            }
            (
                MembershipStep::UpdateEndpoints,
                old.get_joint_config().clone(),
            )
        }
        MembershipChange::RetireLeafPin { identity, .. } => {
            if old.get_joint_config().len() != 1
                || !local.same_group(*identity)
                || members
                    .get(&identity.node_id)
                    .is_none_or(|member| member.incarnation() != identity.incarnation)
            {
                return Err(invalid);
            }
            (
                MembershipStep::RetireLeafPin,
                old.get_joint_config().clone(),
            )
        }
        MembershipChange::Transition { voters, departing } => {
            if voters.is_empty() || voters.iter().any(|id| !members.contains_key(id)) {
                return Err(invalid);
            }
            let before = old.get_joint_config().first().ok_or(invalid)?;
            if !before
                .difference(voters)
                .copied()
                .eq(departing.keys().copied())
            {
                return Err(invalid);
            }
            match old.get_joint_config().as_slice() {
                [before] if before != voters => {
                    let rotates = !before.is_subset(voters);
                    let promotes = !voters.is_subset(before);
                    if rotates
                        && (members.iter().any(|(id, member)| {
                            member.ca.is_some() && !before.contains(id) && !voters.contains(id)
                        }) || (promotes
                            && departing.values().any(|disposition| {
                                *disposition == (DepartingVoter::RetainLearner { keep_ca: true })
                            })))
                    {
                        return Err(MembershipError::StaleLearner);
                    }
                    (MembershipStep::Joint, vec![before.clone(), voters.clone()])
                }
                [_, target] if target == voters => {
                    members.retain(|id, _| departing.get(id) != Some(&DepartingVoter::Remove));
                    (MembershipStep::Final, vec![target.clone()])
                }
                _ => return Err(invalid),
            }
        }
    };
    Ok((step, Voters::new(voter_sets, members).map_err(|_| invalid)?))
}

pub(super) fn eligible_admission(
    tx: &Connection,
    marker: StoreMarker,
    intent: &MembershipIntent,
    effect: Option<&dyn MembershipDomainEffect>,
) -> StorageResult<bool> {
    let Some(effect) = effect else {
        return Ok(true);
    };
    let rows = crate::records::Rows::new(
        tx,
        #[cfg(test)]
        None,
    );
    match &intent.change {
        MembershipChange::AddLearner {
            peer,
            ca,
            leaf_spki,
            ..
        } => Ok(effect.eligible_learner(
            rows.node(peer.identity.node_id)?.as_ref(),
            peer,
            ca,
            leaf_spki.as_deref(),
        )),
        MembershipChange::Transition { voters, .. } => {
            let membership: Membership = raft_state(tx, MEMBERSHIP)?.ok_or(StoreError::Corrupt)?;
            let previous: BTreeSet<_> = membership.voter_ids().collect();
            let state = control_state(tx)?;
            let configuration =
                trust_configuration(PeerIdentity::from_marker(marker, 1), &membership, &state);
            let authorities = trust_bundle(&membership, &state.revoked_learner_cas);
            for id in voters.difference(&previous) {
                let (Some(peer), Some(ca)) = (configuration.peers.get(id), authorities.get(id))
                else {
                    return Ok(false);
                };
                if !effect.eligible_learner(
                    rows.node(*id)?.as_ref(),
                    peer,
                    ca,
                    configuration.leaf_pins.get(id).map(Vec::as_slice),
                ) {
                    return Ok(false);
                }
            }
            Ok(true)
        }
        _ => Ok(true),
    }
}

pub(crate) fn node_write_rejection(
    tx: &Connection,
    marker: StoreMarker,
    rows: &crate::records::Rows<'_>,
    effect: Option<&dyn MembershipDomainEffect>,
) -> StorageResult<Option<ErrorCode>> {
    let Some(writes) = rows.node_writes().filter(|writes| !writes.is_empty()) else {
        return Ok(None);
    };
    let Some(membership): Option<Membership> = raft_state(tx, MEMBERSHIP)? else {
        return Ok(None);
    };
    let state = control_state(tx)?;
    let voters: BTreeSet<_> = membership.voter_ids().collect();
    for (id, before) in writes {
        let Some(member) = membership.get_node(id) else {
            continue;
        };
        let Some(after) = rows.node(*id)? else {
            return Ok(Some(ErrorCode::ControlMembershipRequired));
        };
        if after.cluster.incarnation != member.incarnation()
            || before.as_ref().is_some_and(|before| {
                before.cluster.incarnation != after.cluster.incarnation
                    || (before.cluster.state != NodeState::Removed
                        && after.cluster.state == NodeState::Removed)
            })
        {
            return Ok(Some(ErrorCode::ControlMembershipRequired));
        }
        let protects_authority = effect.is_some()
            && (voters.contains(id)
                || (member.ca.is_some() && !state.revoked_learner_cas.contains(id)));
        if protects_authority
            && before.as_ref().is_some_and(|before| {
                (before.cluster.state == NodeState::Active
                    && after.cluster.state != NodeState::Active)
                    || (before.cluster.roles.control && !after.cluster.roles.control)
                    || (before.cluster.control_ca.is_some()
                        && before.cluster.control_ca != after.cluster.control_ca)
            })
        {
            return Ok(Some(ErrorCode::ControlMembershipRequired));
        }
    }
    if let Some(pending) = state
        .pending
        .as_ref()
        .filter(|pending| pending.joint.is_none())
    {
        let touches_admission = match &pending.intent.change {
            MembershipChange::AddLearner { peer, .. } => {
                writes.contains_key(&peer.identity.node_id)
            }
            MembershipChange::Transition { voters: target, .. } => {
                target.difference(&voters).any(|id| writes.contains_key(id))
            }
            _ => false,
        };
        if touches_admission {
            let eligible = eligible_admission(tx, marker, &pending.intent, effect)?;
            return Ok((!eligible).then_some(ErrorCode::Forbidden));
        }
    }
    Ok(None)
}

pub(crate) fn commit_control_intent(
    tx: &Connection,
    id: LogId,
    marker: StoreMarker,
    intent: MembershipIntent,
    effect: Option<&dyn MembershipDomainEffect>,
) -> StorageResult<bool> {
    if !eligible_admission(tx, marker, &intent, effect)? {
        return Ok(false);
    }
    let mut state = control_state(tx)?;
    let old: Membership = raft_state(tx, MEMBERSHIP)?.ok_or(StoreError::Corrupt)?;
    // Concurrent, replayed and stale client intents leave the first intent intact.
    if state.pending.is_none()
        && !state
            .receipts
            .values()
            .any(|(done, ..)| done.operation_id == intent.operation_id)
        && old.log_id().map(Revision::from_log_id) == Some(intent.expected_revision)
    {
        state.pending = Some(PendingMembership {
            intent,
            position: LogPosition::from_log_id(&id),
            joint: None,
        });
        save_control_state(tx, &state)?;
    }
    Ok(true)
}

pub(crate) fn abort_control_intent(
    tx: &Connection,
    id: LogId,
    operation_id: Uuid,
    intent_position: LogPosition,
) -> StorageResult<()> {
    let mut state = control_state(tx)?;
    if state.pending.as_ref().is_some_and(|pending| {
        pending.intent.operation_id == operation_id
            && pending.position == intent_position
            && pending.joint.is_none()
    }) {
        state.complete(id, true)?;
        save_control_state(tx, &state)?;
    }
    Ok(())
}

impl ControlState {
    fn complete(&mut self, id: LogId, aborted: bool) -> StorageResult<()> {
        let pending = self.pending.take().ok_or(StoreError::Corrupt)?;
        let operation_id = pending.intent.operation_id;
        self.receipts.insert(
            id.index,
            (
                pending.intent,
                pending.position,
                MembershipReceipt {
                    operation_id,
                    position: LogPosition::from_log_id(&id),
                    aborted,
                },
            ),
        );
        if self.receipts.len() > RETAINED_RECEIPTS {
            self.receipts.pop_first();
        }
        Ok(())
    }
}

pub(crate) fn apply_control_membership(
    tx: &Connection,
    marker: StoreMarker,
    membership: &Membership,
    effect: Option<&MembershipEffect>,
) -> StorageResult<()> {
    let mut state = control_state(tx)?;
    let old: Option<Membership> = raft_state(tx, MEMBERSHIP)?;
    let local = PeerIdentity::from_marker(marker, 1);
    let id = membership.log_id().ok_or(StoreError::Corrupt)?;
    let position = LogPosition::from_log_id(&id);
    let previous_bundle = old
        .as_ref()
        .map(|old| trust_bundle(old, &state.revoked_learner_cas));
    let previous_configuration = old
        .as_ref()
        .map(|old| trust_configuration(local, old, &state));

    let predecessor_disposition = state
        .evidence
        .last_key_value()
        .and_then(|(_, evidence)| evidence.final_disposition.clone());
    let mut final_disposition = None;
    if let Some(effect) = effect {
        if effect.step == MembershipStep::Final
            && super::archive::missing_checkpoint(&state).is_some()
        {
            return Err(StoreError::Corrupt);
        }
        if let (Some(pending), Some(old)) = (&state.pending, &old) {
            check_pin_change(old, &state, &pending.intent.change)
                .map_err(|_| StoreError::Corrupt)?;
        }
        let old_pins = old
            .as_ref()
            .map(|old| leaf_pins(old, &state))
            .unwrap_or_default();
        let pending = state.pending.as_mut().ok_or(StoreError::Corrupt)?;
        let old = old.as_ref().ok_or(StoreError::Corrupt)?;
        if effect.operation_id != pending.intent.operation_id
            || effect.intent_position != pending.position
            || old.log_id().map(Revision::from_log_id) != Some(effect.previous)
            || pending.joint.unwrap_or(pending.intent.expected_revision) != effect.previous
        {
            return Err(StoreError::Corrupt);
        }
        let (step, expected) =
            next_config(old, &pending.intent.change, local).map_err(|_| StoreError::Corrupt)?;
        if step != effect.step || membership.membership() != &expected {
            return Err(StoreError::Corrupt);
        }
        if let MembershipChange::Transition { voters, departing } = &pending.intent.change {
            if voters
                .iter()
                .any(|id| state.revoked_learner_cas.contains(id))
            {
                return Err(StoreError::Corrupt);
            }
            if step == MembershipStep::Joint {
                final_disposition = Some(departing.clone());
            }
            if step == MembershipStep::Final {
                for (id, disposition) in departing {
                    if *disposition == (DepartingVoter::RetainLearner { keep_ca: false }) {
                        state.revoked_learner_cas.insert(*id);
                    }
                }
            }
        }
        if let MembershipChange::UpdateEndpoints {
            identity,
            endpoints,
            leaf_spki,
        } = &pending.intent.change
        {
            state
                .endpoint_overrides
                .insert(identity.node_id, endpoints.clone());
            if let Some(pin) = leaf_spki {
                if let Some(old) = old_pins
                    .get(&identity.node_id)
                    .cloned()
                    .filter(|old| old != pin)
                {
                    state
                        .retiring_leaf_pins
                        .insert(identity.node_id, (Revision::from_log_id(id), old));
                }
                state.pin_overrides.insert(identity.node_id, pin.clone());
            }
        }
        if let MembershipChange::RetireLeafPin { identity, .. } = &pending.intent.change {
            state.retiring_leaf_pins.remove(&identity.node_id);
        }
        state
            .retiring_leaf_pins
            .retain(|id, _| membership.get_node(id).is_some());
        state
            .pin_overrides
            .retain(|id, _| membership.get_node(id).is_some());
        state
            .endpoint_overrides
            .retain(|id, _| membership.get_node(id).is_some());
        state
            .revoked_learner_cas
            .retain(|id| membership.get_node(id).is_some());
        if step == MembershipStep::Joint {
            pending.joint = Some(Revision::from_log_id(id));
        } else {
            state.complete(id, false)?;
        }
    } else if old.as_ref().is_some_and(trusted) {
        return Err(StoreError::Corrupt);
    }

    if trusted(membership) {
        state.evidence.insert(
            position.index,
            CommittedTrustEvidence {
                installation_id: marker.installation_id,
                epoch: marker.epoch,
                position,
                predecessor: previous_configuration,
                configuration: trust_configuration(local, membership, &state),
                trust_bundle: trust_bundle(membership, &state.revoked_learner_cas),
                predecessor_trust_bundle: previous_bundle,
                final_disposition,
                predecessor_disposition,
                archived_signatures: Default::default(),
            },
        );
        if state.evidence.len() > RETAINED_EVIDENCE {
            state.evidence.pop_first();
        }
        save_control_state(tx, &state)?;
    }
    Ok(())
}

#[test]
fn checkpoint_bytes_golden() {
    let identity = Uuid::nil();
    let mut evidence = CommittedTrustEvidence {
        installation_id: identity,
        epoch: 1,
        position: LogPosition {
            index: 0,
            term: 1,
            leader: identity,
        },
        predecessor: None,
        configuration: Configuration {
            revision: None,
            voter_sets: vec![BTreeSet::from([identity])],
            learners: BTreeMap::new(),
            peers: BTreeMap::new(),
            leaf_pins: BTreeMap::new(),
            alternate_leaf_pins: BTreeMap::new(),
            endpoints: BTreeMap::new(),
            api_endpoints: BTreeMap::new(),
        },
        trust_bundle: BTreeMap::new(),
        predecessor_trust_bundle: None,
        final_disposition: None,
        predecessor_disposition: None,
        archived_signatures: Default::default(),
    };
    assert_eq!(
        evidence.checkpoint_bytes(None).unwrap(),
        concat!(
            "canaveral/committed-control-checkpoint/1\0",
            r#"{"installationId":"00000000-0000-0000-0000-000000000000","epoch":1,"position":{"index":0,"term":1,"leader":"00000000-0000-0000-0000-000000000000"},"predecessor":null,"voterSets":[["00000000-0000-0000-0000-000000000000"]],"authorities":{},"endpoints":{},"peers":{}}"#
        ).as_bytes()
    );
    let issuer =
        PublicControlCa::from_base64(include_str!("tests/control-ca-3.b64").trim()).unwrap();
    let address = "127.0.0.1:7612".parse().unwrap();
    let peer = PeerIdentity {
        installation_id: identity,
        node_id: identity,
        epoch: 1,
        incarnation: 1,
    };
    evidence.trust_bundle.insert(identity, issuer);
    evidence.configuration.peers.insert(
        identity,
        Peer {
            identity: peer,
            addresses: vec![address],
        },
    );
    evidence
        .configuration
        .endpoints
        .insert(identity, vec![address]);
    evidence
        .configuration
        .leaf_pins
        .insert(identity, vec![11, 12]);
    evidence
        .configuration
        .alternate_leaf_pins
        .insert(identity, vec![21, 22]);
    let encoded = evidence.checkpoint_bytes(Some([0x42; 32])).unwrap();
    assert_eq!(
        canaveral_domain::Fingerprint::of(&encoded).bytes(),
        [
            235, 52, 201, 47, 168, 79, 172, 207, 222, 169, 112, 183, 224, 236, 2, 36, 145, 227,
            190, 121, 181, 178, 7, 216, 2, 166, 20, 191, 113, 138, 236, 25
        ]
    );
}
