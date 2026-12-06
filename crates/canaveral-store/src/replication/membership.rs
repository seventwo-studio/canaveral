use super::{
    transport::deadline, valid_peer, GateEntry, Peer, Replication, MAX_PEERS, RPC_TIMEOUT,
};
use crate::{
    database::raft_state,
    raft::{last_applied, LogId, Member, Membership, MEMBERSHIP},
    SqliteStore,
};
use canaveral_domain::{
    read_view, Actor, Cursor, Query, QueryKind, StorageResult, StoreError, View,
};
use openraft::{raft::Precondition, vote::RaftLeaderId, EntryPayload};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Revision {
    pub term: u64,
    pub leader: Uuid,
    pub index: u64,
}

impl Revision {
    fn from_log_id(log: LogId) -> Self {
        Self {
            term: log.committed_leader_id().term(),
            leader: *log.committed_leader_id().node_id(),
            index: log.index,
        }
    }
}

/// Locally applied membership and domain nodes from the same SQLite view.
/// This makes no claim that the replica has seen the latest committed entry.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ControlSnapshot {
    pub applied: Revision,
    pub membership: Revision,
    pub voters: Vec<BTreeSet<Uuid>>,
    pub peers: BTreeMap<Uuid, Peer>,
    pub installation_id: Uuid,
    pub epoch: u64,
    pub cursor: Cursor,
    pub nodes: Vec<canaveral_domain::Node>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Configuration {
    pub revision: Option<Revision>,
    pub voter_sets: Vec<BTreeSet<Uuid>>,
    pub learners: BTreeMap<Uuid, Peer>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MembershipView {
    pub epoch: u64,
    pub committed: Configuration,
    pub effective: Configuration,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MembershipError {
    Unavailable,
    StaleRevision,
    InProgress,
    InvalidConfiguration,
    LearnerBehind,
}

impl Replication {
    async fn memberships(&self) -> Result<(Membership, Membership), MembershipError> {
        deadline(self.clock(), RPC_TIMEOUT, async {
            self.node()?
                .with_raft_state(|state| {
                    (
                        state.membership_state.committed().as_ref().clone(),
                        state.membership_state.effective().as_ref().clone(),
                    )
                })
                .await
                .map_err(|_| super::unavailable())
        })
        .await
        .map_err(|_| MembershipError::Unavailable)
    }

    fn config_view(&self, membership: &Membership) -> Configuration {
        let voters = membership.voter_ids().collect::<BTreeSet<_>>();
        let learners = membership
            .nodes()
            .filter(|(id, _)| !voters.contains(id))
            .map(|(id, member)| (*id, member.peer(self.local)))
            .collect();
        Configuration {
            revision: membership.log_id().map(Revision::from_log_id),
            voter_sets: membership.get_joint_config().clone(),
            learners,
        }
    }

    async fn at_revision(&self, expected: Revision) -> Result<Membership, MembershipError> {
        let (committed, effective) = self.memberships().await?;
        if effective.log_id().map(Revision::from_log_id) != Some(expected) {
            return Err(MembershipError::StaleRevision);
        }
        if committed.log_id() != effective.log_id() {
            return Err(MembershipError::InProgress);
        }
        Ok(effective)
    }

    async fn append_config(
        &self,
        old: &Membership,
        voters: Vec<BTreeSet<Uuid>>,
        members: BTreeMap<Uuid, Member>,
    ) -> Result<Revision, MembershipError> {
        let proposed = openraft::Membership::new(voters.clone(), members)
            .map_err(|_| MembershipError::InvalidConfiguration)?;
        let entries = [GateEntry {
            index: None,
            position: None,
            command: None,
            voter_sets: Some(&voters),
        }];
        let last_membership_log_id = *old.log_id();
        let reply = deadline(self.clock(), RPC_TIMEOUT, async {
            self.allow_local(&entries).await?;
            Ok(self
                .node()?
                .append_membership(
                    proposed,
                    EntryPayload::Blank,
                    [Precondition::LastMembershipLogId {
                        last_membership_log_id,
                    }],
                )
                .await)
        })
        .await
        .map_err(|_| MembershipError::Unavailable)?;
        let reply = match reply {
            Ok(reply) => reply,
            Err(error)
                if matches!(
                    error.api_error(),
                    Some(openraft::errors::ClientWriteError::PreconditionFailed(_))
                ) =>
            {
                return Err(MembershipError::StaleRevision);
            }
            Err(_) => return Err(MembershipError::Unavailable),
        };
        Ok(Revision::from_log_id(reply.log_id))
    }
}

impl SqliteStore {
    /// Local applied trust view for network admission and restart. An empty
    /// learner has no view until it applies the installation command.
    pub async fn applied_control_snapshot(&self) -> StorageResult<Option<ControlSnapshot>> {
        let lane = self.replication.as_ref().ok_or(StoreError::Unavailable)?;
        let local = lane.local;
        self.database
            .snapshot(move |rows| {
                let Some(applied) = last_applied(rows.connection())? else {
                    return Ok(None);
                };
                let Some(membership) = raft_state::<Membership>(rows.connection(), MEMBERSHIP)?
                else {
                    return Err(StoreError::Corrupt);
                };
                let position = membership
                    .log_id()
                    .map(Revision::from_log_id)
                    .ok_or(StoreError::Corrupt)?;
                let observation = read_view(
                    rows,
                    Query {
                        actor: Actor::Internal,
                        at: 0,
                        kind: QueryKind::LocalCluster,
                    },
                )?;
                let observation = match observation {
                    Ok(observation) => observation,
                    Err(canaveral_domain::ErrorCode::NotFound) => return Ok(None),
                    Err(_) => return Err(StoreError::Corrupt),
                };
                let View::LocalCluster {
                    installation_id,
                    nodes,
                } = observation.value
                else {
                    return Err(StoreError::Corrupt);
                };
                if installation_id != local.installation_id || position.index > applied.index {
                    return Err(StoreError::Corrupt);
                }
                Ok(Some(ControlSnapshot {
                    applied: Revision::from_log_id(applied),
                    membership: position,
                    voters: membership.get_joint_config().clone(),
                    peers: membership
                        .nodes()
                        .map(|(id, member)| (*id, member.peer(local)))
                        .collect(),
                    installation_id,
                    epoch: local.epoch,
                    cursor: observation.cursor,
                    nodes,
                }))
            })
            .await
    }

    /// A ReadIndex-backed observation for control API and trust proof signing.
    pub async fn read_control_snapshot(&self) -> StorageResult<Option<ControlSnapshot>> {
        self.barrier().await?;
        self.applied_control_snapshot().await
    }

    pub async fn view(&self) -> Result<MembershipView, MembershipError> {
        let cluster = self
            .replication
            .as_ref()
            .ok_or(MembershipError::Unavailable)?;
        let (committed, effective) = cluster.memberships().await?;
        Ok(MembershipView {
            epoch: self.marker().epoch,
            committed: cluster.config_view(&committed),
            effective: cluster.config_view(&effective),
        })
    }

    pub async fn add_learner(
        &self,
        peer: Peer,
        expected_revision: Revision,
    ) -> Result<Revision, MembershipError> {
        let cluster = self
            .replication
            .as_ref()
            .ok_or(MembershipError::Unavailable)?;
        let _guard = cluster
            .authority
            .try_lock()
            .map_err(|_| MembershipError::InProgress)?;
        if !valid_peer(cluster.local, &peer) {
            return Err(MembershipError::InvalidConfiguration);
        }
        let old = cluster.at_revision(expected_revision).await?;
        let mut members = old
            .nodes()
            .map(|(id, node)| (*id, node.clone()))
            .collect::<BTreeMap<_, _>>();
        if old.get_joint_config().len() != 1 {
            return Err(MembershipError::InProgress);
        }
        if members.len() >= MAX_PEERS || members.contains_key(&peer.identity.node_id) {
            return Err(MembershipError::InvalidConfiguration);
        }
        members.insert(peer.identity.node_id, Member::from_peer(&peer));
        cluster
            .append_config(&old, old.get_joint_config().clone(), members)
            .await
    }

    /// The caller supplies one final voter set. A resumed transition must pass
    /// the committed joint revision and the same final set.
    pub async fn transition(
        &self,
        voter_sets: Vec<BTreeSet<Uuid>>,
        expected_revision: Revision,
    ) -> Result<Revision, MembershipError> {
        let cluster = self
            .replication
            .as_ref()
            .ok_or(MembershipError::Unavailable)?;
        let _guard = cluster
            .authority
            .try_lock()
            .map_err(|_| MembershipError::InProgress)?;
        let [target] = voter_sets.as_slice() else {
            return Err(MembershipError::InvalidConfiguration);
        };
        let observed = cluster.at_revision(expected_revision).await?;
        if target.is_empty() || target.iter().any(|id| observed.get_node(id).is_none()) {
            return Err(MembershipError::InvalidConfiguration);
        }

        let old_voters = match observed.get_joint_config().as_slice() {
            [current] if target == current => {
                deadline(cluster.clock(), RPC_TIMEOUT, async {
                    cluster.allow_local(&[]).await?;
                    cluster
                        .node()?
                        .ensure_linearizable(openraft::ReadPolicy::ReadIndex)
                        .await
                        .map_err(|_| super::unavailable())?;
                    Ok(())
                })
                .await
                .map_err(|_| MembershipError::Unavailable)?;
                cluster.at_revision(expected_revision).await?;
                return Ok(expected_revision);
            }
            [current] | [current, _] => current.clone(),
            _ => return Err(MembershipError::InvalidConfiguration),
        };
        let members = observed
            .nodes()
            .map(|(id, node)| (*id, node.clone()))
            .collect::<BTreeMap<_, _>>();
        let joint = match observed.get_joint_config().as_slice() {
            [_] => {
                let tail = deadline(cluster.clock(), RPC_TIMEOUT, async {
                    cluster
                        .node()?
                        .with_raft_state(|state| state.log_ids.last().map(|id| id.index))
                        .await
                        .map_err(|_| super::unavailable())
                })
                .await
                .map_err(|_| MembershipError::Unavailable)?;
                for id in target.difference(&old_voters) {
                    let peer = members[id].peer(cluster.local);
                    let response = cluster
                        .rpc(&peer, super::Request::Progress, RPC_TIMEOUT)
                        .await;
                    let Ok(super::Response::Progress(Some(position))) = response else {
                        return Err(MembershipError::LearnerBehind);
                    };
                    if position.index < expected_revision.index
                        || tail.is_some_and(|last| position.index.saturating_add(64) < last)
                    {
                        return Err(MembershipError::LearnerBehind);
                    }
                }
                let revision = cluster
                    .append_config(
                        &observed,
                        vec![old_voters.clone(), target.clone()],
                        members.clone(),
                    )
                    .await?;
                cluster.at_revision(revision).await?
            }
            [_, pending] if pending == target => observed,
            _ => return Err(MembershipError::InProgress),
        };

        // Remove former voters from the configuration instead of granting
        // learner access after their removal. Keep unrelated learners.
        let remaining = members
            .into_iter()
            .filter(|(id, _)| !old_voters.contains(id) || target.contains(id))
            .collect();
        cluster.append_config(&joint, voter_sets, remaining).await
    }
}
