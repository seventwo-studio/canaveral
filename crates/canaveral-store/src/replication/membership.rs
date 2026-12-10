use super::{
    transport::deadline, valid_peer, voter_authority, GateEntry, Peer, Replication, MAX_PEERS,
    RPC_TIMEOUT,
};
use crate::{
    raft::{LogId, Member, Membership},
    SqliteStore,
};
use openraft::{raft::Precondition, vote::RaftLeaderId, EntryPayload};
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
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
    async fn memberships(
        &self,
        require_voter: bool,
    ) -> Result<(Membership, Membership), MembershipError> {
        let local = self.local;
        deadline(self.clock(), RPC_TIMEOUT, async {
            self.node()?
                .with_raft_state(move |state| {
                    (!require_voter || voter_authority(local, state)).then(|| {
                        (
                            state.membership_state.committed().as_ref().clone(),
                            state.membership_state.effective().as_ref().clone(),
                        )
                    })
                })
                .await
                .map_err(|_| super::unavailable())?
                .ok_or_else(super::refused)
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
        let (committed, effective) = self.memberships(false).await?;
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
    pub async fn view(&self) -> Result<MembershipView, MembershipError> {
        let cluster = self
            .replication
            .as_ref()
            .ok_or(MembershipError::Unavailable)?;
        let (committed, effective) = cluster.memberships(true).await?;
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
        super::timeout(cluster, cluster.require_voter())
            .await
            .map_err(|_| MembershipError::Unavailable)?;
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

        // A Raft leader from one set may finish only the exact pending joint transition.
        if observed.get_joint_config().len() == 1 {
            super::timeout(cluster, cluster.require_voter())
                .await
                .map_err(|_| MembershipError::Unavailable)?;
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
