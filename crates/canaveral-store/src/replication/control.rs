use super::{Configuration, LogPosition, MembershipError, Peer, PeerIdentity, Revision, MAX_PEERS};
use crate::{
    database::{raft_state, save_raft_state},
    raft::{LogId, Member, Membership, Voters, MEMBERSHIP},
    StoreMarker,
};
use canaveral_domain::{PublicControlCa, StorageResult, StoreError};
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

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum MembershipChange {
    AddLearner {
        peer: Peer,
        ca: PublicControlCa,
        endpoints: Vec<SocketAddr>,
    },
    RemoveLearner {
        identity: PeerIdentity,
    },
    Transition {
        voters: BTreeSet<Uuid>,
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
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum MembershipStep {
    Bootstrap,
    Prepare,
    AddLearner,
    RemoveLearner,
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
        let mut previous = None;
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
                || previous.is_some_and(|expected| evidence.predecessor.as_ref() != Some(expected))
            {
                return false;
            }
            previous = Some(&evidence.configuration);
        }
        let Some(last) = self.evidence.last_key_value().map(|(_, evidence)| evidence) else {
            return !trusted(membership) && self.pending.is_none() && self.receipts.is_empty();
        };
        let local = PeerIdentity::from_marker(identity, 1);
        let trust: BTreeMap<_, _> = membership
            .nodes()
            .filter_map(|(id, member)| member.ca.clone().map(|ca| (*id, ca)))
            .collect();
        if last.configuration != configuration(local, membership) || last.trust_bundle != trust {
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
        endpoints: membership
            .nodes()
            .filter(|(_, member)| member.ca.is_some())
            .map(|(id, member)| (*id, member.control_endpoints.clone()))
            .collect(),
    }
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
        } => {
            if old.get_joint_config().len() != 1
                || !local.same_group(peer.identity)
                || !peer.identity.valid()
                || peer.addresses.len() > 4
                || !valid_control_endpoints(endpoints)
                || members.len() >= MAX_PEERS
                || members.contains_key(&peer.identity.node_id)
                || members
                    .values()
                    .any(|member| member.ca.as_ref() == Some(ca))
            {
                return Err(invalid);
            }
            let mut member = Member::from_peer(peer);
            member.ca = Some(ca.clone());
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
        MembershipChange::Transition { voters } => {
            if voters.is_empty() || voters.iter().any(|id| !members.contains_key(id)) {
                return Err(invalid);
            }
            match old.get_joint_config().as_slice() {
                [before] if before != voters => {
                    (MembershipStep::Joint, vec![before.clone(), voters.clone()])
                }
                [before, target] if target == voters => {
                    members.retain(|id, _| !before.contains(id) || target.contains(id));
                    (MembershipStep::Final, vec![target.clone()])
                }
                _ => return Err(invalid),
            }
        }
    };
    Ok((step, Voters::new(voter_sets, members).map_err(|_| invalid)?))
}

pub(crate) fn commit_control_intent(
    tx: &Connection,
    id: LogId,
    intent: MembershipIntent,
) -> StorageResult<()> {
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
    Ok(())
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
    if let Some(effect) = effect {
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
                predecessor: old.as_ref().map(|old| configuration(local, old)),
                configuration: configuration(local, membership),
                trust_bundle: membership
                    .nodes()
                    .filter_map(|(id, member)| member.ca.clone().map(|ca| (*id, ca)))
                    .collect(),
            },
        );
        if state.evidence.len() > RETAINED_EVIDENCE {
            state.evidence.pop_first();
        }
        save_control_state(tx, &state)?;
    }
    Ok(())
}
