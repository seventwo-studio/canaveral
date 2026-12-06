use super::{
    control, persistence, transport::deadline, valid_peer, CommittedTrustEvidence, GateEntry,
    LogPosition, MembershipEffect, MembershipIntent, MembershipReceipt, MembershipStep, Peer,
    Replication, MAX_PEERS, RPC_TIMEOUT,
};
use crate::{
    raft::{LogId, Member, Membership, Payload, Prepared, Voters},
    SqliteStore,
};
use canaveral_domain::{
    read_view, Actor, Cursor, Query, QueryKind, StorageResult, StoreError, View,
};
use openraft::{raft::Precondition, vote::RaftLeaderId};
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Revision {
    pub term: u64,
    pub leader: Uuid,
    pub index: u64,
}

impl Revision {
    pub(super) fn from_log_id(log: LogId) -> Self {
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

#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Configuration {
    pub revision: Option<Revision>,
    pub voter_sets: Vec<BTreeSet<Uuid>>,
    pub learners: BTreeMap<Uuid, Peer>,
    pub peers: BTreeMap<Uuid, Peer>,
    pub endpoints: BTreeMap<Uuid, Vec<std::net::SocketAddr>>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MembershipView {
    pub epoch: u64,
    pub committed: Configuration,
    pub effective: Configuration,
    pub progress: BTreeMap<Uuid, PeerProgress>,
    pub pending: Option<super::PendingMembership>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PeerProgress {
    pub matched: Option<LogPosition>,
    pub applied: Option<LogPosition>,
    pub last_contact_age: Option<std::time::Duration>,
    pub promotion_blocker: Option<PromotionBlocker>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PromotionBlocker {
    ConfigurationChanging,
    UnknownProgress,
    EnrollmentNotApplied,
    BehindLeader,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MembershipError {
    Unavailable,
    StaleRevision,
    InProgress,
    InvalidConfiguration,
    LearnerBehind,
    PolicyRefused,
    IntentConflict,
    EvidenceUnavailable,
}

impl Replication {
    pub(crate) async fn memberships(&self) -> Result<(Membership, Membership), MembershipError> {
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

    pub(crate) fn config_view(&self, membership: &Membership) -> Configuration {
        super::control::configuration(self.local, membership)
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

    pub(crate) fn check_membership_policy(
        &self,
        step: MembershipStep,
        old: Option<&Membership>,
        proposed: Option<&Voters>,
        intent: Option<&MembershipIntent>,
    ) -> Result<(), MembershipError> {
        let old = old.map(|old| self.config_view(old));
        let proposed =
            proposed.map(|proposed| self.config_view(&Membership::new(None, proposed.clone())));
        self.options
            .membership_policy
            .allow(step, old.as_ref(), proposed.as_ref(), intent)
            .then_some(())
            .ok_or(MembershipError::PolicyRefused)
    }

    async fn append_config(
        &self,
        old: &Membership,
        proposed: Voters,
        step: MembershipStep,
        intent: Option<(&super::PendingMembership, Revision)>,
    ) -> Result<Revision, MembershipError> {
        let guard = deadline(self.clock(), RPC_TIMEOUT, async {
            Ok(self.authority.clone().lock_owned().await)
        })
        .await
        .map_err(|_| MembershipError::Unavailable)?;
        self.check_membership_policy(
            step,
            Some(old),
            Some(&proposed),
            intent.map(|(pending, _)| &pending.intent),
        )?;
        let base = intent.map_or(Payload::Blank, |(pending, previous)| {
            Payload::ControlProposal(MembershipEffect {
                operation_id: pending.intent.operation_id,
                intent_position: pending.position,
                previous,
                step,
            })
        });
        let entries = [GateEntry {
            index: None,
            position: None,
            command: None,
            voter_sets: Some(proposed.get_joint_config()),
        }];
        let last_membership_log_id = *old.log_id();
        self.allow_local(&entries)
            .await
            .map_err(|_| MembershipError::Unavailable)?;
        let node = self
            .node()
            .map_err(|_| MembershipError::Unavailable)?
            .clone();
        let mut preconditions = vec![Precondition::LastMembershipLogId {
            last_membership_log_id,
        }];
        let vote = node
            .with_raft_state(|state| *state.vote_ref())
            .await
            .map_err(|_| MembershipError::Unavailable)?;
        if !vote.is_committed() || *vote.leader_id().node_id() != self.local.node_id {
            return Err(MembershipError::Unavailable);
        }
        let mut flushed = self.database.flushed_appends();
        flushed.borrow_and_update();
        let leader = vote.leader_id().to_committed();
        let (tail, expected) = if self.database.gate().is_some() {
            persistence::admit_local(
                &self.database,
                self.local,
                vote,
                vec![openraft::entry::RaftPayload::with_membership(
                    base.clone(),
                    proposed.clone(),
                )],
            )
            .await
            .map_err(|_| MembershipError::Unavailable)?
            .ok_or(MembershipError::Unavailable)?
        } else {
            let tail = self
                .database
                .run(|handle| crate::raft::durable_tail(&handle.connection))
                .await
                .map_err(|_| MembershipError::Unavailable)?
                .ok_or(MembershipError::Unavailable)?;
            (tail, LogId::new(leader, tail.index + 1))
        };
        #[cfg(test)]
        super::tests::pause(&self.pause_membership_submission).await;
        preconditions.push(Precondition::CommittedLeaderId {
            committed_leader_id: leader,
        });
        preconditions.push(Precondition::LastLogId {
            last_log_id: Some(tail),
        });
        // Once submitted, a timeout must not free the admission guard before
        // the engine rejects the entry or storage durably appends it.
        let task = tokio::spawn(async move {
            let append = node.append_membership(proposed, base, preconditions);
            tokio::pin!(append);
            tokio::select! {
                reply = &mut append => return reply,
                _ = flushed.wait_for(|id| id.is_some_and(|id| {
                    id.index >= expected.index && id.committed_leader_id() == expected.committed_leader_id()
                })) => {}
            }
            drop(guard);
            append.await
        });
        let reply = deadline(self.clock(), RPC_TIMEOUT, async {
            task.await.map_err(std::io::Error::other)
        })
        .await
        .map_err(|_| MembershipError::Unavailable)?;
        let reply = match reply {
            Ok(reply) => reply,
            Err(error)
                if matches!(
                    error.api_error(),
                    Some(openraft::errors::ClientWriteError::PreconditionFailed(
                        openraft::errors::PreconditionFailed::LastMembershipLogIdMismatch { .. }
                    ))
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
                let Some((applied, membership)) = rows.applied_membership()? else {
                    return Ok(None);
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
        let configuration = cluster.config_view(&effective);
        let progress =
            cluster.peer_progress(&configuration, committed.log_id() != effective.log_id());
        Ok(MembershipView {
            epoch: self.marker().epoch,
            committed: cluster.config_view(&committed),
            effective: configuration,
            progress,
            pending: self.read_control_state().await?.pending,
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
            .membership_operation
            .try_lock()
            .map_err(|_| MembershipError::InProgress)?;
        if !valid_peer(cluster.local, &peer) {
            return Err(MembershipError::InvalidConfiguration);
        }
        let old = cluster.at_revision(expected_revision).await?;
        self.require_unmanaged(&old).await?;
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
            .append_config(
                &old,
                Voters::new(old.get_joint_config().clone(), members)
                    .map_err(|_| MembershipError::InvalidConfiguration)?,
                MembershipStep::AddLearner,
                None,
            )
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
            .membership_operation
            .try_lock()
            .map_err(|_| MembershipError::InProgress)?;
        let [target] = voter_sets.as_slice() else {
            return Err(MembershipError::InvalidConfiguration);
        };
        let observed = cluster.at_revision(expected_revision).await?;
        self.require_unmanaged(&observed).await?;
        if target.is_empty() || target.iter().any(|id| observed.get_node(id).is_none()) {
            return Err(MembershipError::InvalidConfiguration);
        }

        let old_voters = match observed.get_joint_config().as_slice() {
            [current] if target == current => {
                cluster.check_membership_policy(
                    MembershipStep::Unchanged,
                    Some(&observed),
                    None,
                    None,
                )?;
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
                cluster
                    .require_caught_up(&observed, target, expected_revision)
                    .await?;
                let revision = cluster
                    .append_config(
                        &observed,
                        Voters::new(vec![old_voters.clone(), target.clone()], members.clone())
                            .map_err(|_| MembershipError::InvalidConfiguration)?,
                        MembershipStep::Joint,
                        None,
                    )
                    .await?;
                cluster.at_revision(revision).await?
            }
            [_, pending] if pending == target => observed,
            _ => return Err(MembershipError::InProgress),
        };

        // Remove former voters from the configuration instead of granting
        // learner access after their removal. Keep unrelated learners.
        let remaining: BTreeMap<_, _> = members
            .into_iter()
            .filter(|(id, _)| !old_voters.contains(id) || target.contains(id))
            .collect();
        cluster
            .append_config(
                &joint,
                Voters::new(voter_sets, remaining)
                    .map_err(|_| MembershipError::InvalidConfiguration)?,
                MembershipStep::Final,
                None,
            )
            .await
    }
    async fn read_control_state(&self) -> Result<control::ControlState, MembershipError> {
        self.database
            .run(|handle| control::control_state(&handle.connection))
            .await
            .map_err(|_| MembershipError::Unavailable)
    }

    async fn require_unmanaged(&self, membership: &Membership) -> Result<(), MembershipError> {
        if control::trusted(membership) || self.read_control_state().await?.pending.is_some() {
            return Err(MembershipError::IntentConflict);
        }
        Ok(())
    }

    /// The caller authenticates and authorizes the operator before submitting an intent.
    pub async fn prepare_membership(
        &self,
        intent: MembershipIntent,
    ) -> Result<LogPosition, MembershipError> {
        use futures_util::StreamExt;
        let cluster = self
            .replication
            .as_ref()
            .ok_or(MembershipError::Unavailable)?;
        let _operation = cluster
            .membership_operation
            .try_lock()
            .map_err(|_| MembershipError::InProgress)?;
        let state = self.read_control_state().await?;
        if let Some((existing, position, _)) = state
            .receipts
            .values()
            .find(|(request, ..)| request.operation_id == intent.operation_id)
        {
            return (existing == &intent)
                .then_some(*position)
                .ok_or(MembershipError::IntentConflict);
        }
        if let Some(pending) = state.pending {
            return (pending.intent == intent)
                .then_some(pending.position)
                .ok_or(MembershipError::IntentConflict);
        }
        let old = cluster.at_revision(intent.expected_revision).await?;
        if !control::trusted(&old)
            || old.get_joint_config().len() != 1
            || intent.operation_id.is_nil()
        {
            return Err(MembershipError::InvalidConfiguration);
        }
        let (_, proposed) = control::next_config(&old, &intent.change, cluster.local)?;
        cluster.check_membership_policy(
            MembershipStep::Prepare,
            Some(&old),
            Some(&proposed),
            Some(&intent),
        )?;
        let request = intent.clone();
        let writer = cluster.clone();
        let task = tokio::spawn(async move {
            writer.allow_local(&[]).await?;
            let (mut responses, first) = writer
                .submit_batch(vec![Prepared::MembershipIntent(Box::new(request))])
                .await?;
            match first {
                Some(first) => first,
                None => responses.next().await,
            }
            .and_then(Result::ok)
            .and_then(Result::ok)
            .ok_or_else(super::unavailable)?;
            Ok(())
        });
        deadline(cluster.clock(), RPC_TIMEOUT, async {
            task.await.map_err(std::io::Error::other)?
        })
        .await
        .map_err(|_| MembershipError::Unavailable)?;
        let pending = self
            .read_control_state()
            .await?
            .pending
            .ok_or(MembershipError::StaleRevision)?;
        (pending.intent == intent)
            .then_some(pending.position)
            .ok_or(MembershipError::IntentConflict)
    }

    /// Execute a committed intent or resume it with the committed joint revision.
    pub async fn apply_membership(
        &self,
        operation_id: Uuid,
        expected_revision: Revision,
    ) -> Result<MembershipReceipt, MembershipError> {
        let cluster = self
            .replication
            .as_ref()
            .ok_or(MembershipError::Unavailable)?;
        let _operation = cluster
            .membership_operation
            .try_lock()
            .map_err(|_| MembershipError::InProgress)?;
        let state = self.read_control_state().await?;
        if let Some((_, _, receipt)) = state
            .receipts
            .values()
            .find(|(_, _, receipt)| receipt.operation_id == operation_id)
        {
            return Ok(*receipt);
        }
        let mut pending = state
            .pending
            .filter(|pending| pending.intent.operation_id == operation_id)
            .ok_or(MembershipError::IntentConflict)?;
        let mut revision = expected_revision;
        loop {
            let old = cluster.at_revision(revision).await?;
            if pending.joint.unwrap_or(pending.intent.expected_revision) != revision {
                return Err(MembershipError::StaleRevision);
            }
            let (step, proposed) =
                control::next_config(&old, &pending.intent.change, cluster.local)?;
            if let (MembershipStep::Joint, super::MembershipChange::Transition { voters }) =
                (step, &pending.intent.change)
            {
                cluster.require_caught_up(&old, voters, revision).await?;
            }
            revision = cluster
                .append_config(&old, proposed, step, Some((&pending, revision)))
                .await?;
            if step != MembershipStep::Joint {
                return Ok(MembershipReceipt {
                    operation_id,
                    position: LogPosition {
                        term: revision.term,
                        leader: revision.leader,
                        index: revision.index,
                    },
                });
            }
            pending.joint = Some(revision);
        }
    }

    /// Returns local durable evidence for this exact applied membership entry.
    /// No evidence is synthesized from the effective membership or a log index alone.
    pub async fn committed_trust_evidence(
        &self,
        position: LogPosition,
    ) -> Result<CommittedTrustEvidence, MembershipError> {
        self.database
            .run(move |handle| {
                let tx = handle
                    .connection
                    .transaction()
                    .map_err(crate::database::sql_error)?;
                let state = control::control_state(&tx)?;
                let applied = crate::raft::last_applied(&tx)?;
                Ok(state
                    .evidence
                    .get(&position.index)
                    .filter(|evidence| {
                        evidence.position == position
                            && applied.is_some_and(|id| id.index >= position.index)
                    })
                    .cloned())
            })
            .await
            .map_err(|_| MembershipError::Unavailable)?
            .ok_or(MembershipError::EvidenceUnavailable)
    }
}

impl Replication {
    async fn require_caught_up(
        self: &std::sync::Arc<Self>,
        old: &Membership,
        target: &BTreeSet<Uuid>,
        revision: Revision,
    ) -> Result<(), MembershipError> {
        let tail = deadline(self.clock(), RPC_TIMEOUT, async {
            self.node()?
                .with_raft_state(|state| state.log_ids.last().map(|id| id.index))
                .await
                .map_err(|_| super::unavailable())
        })
        .await
        .map_err(|_| MembershipError::Unavailable)?;
        for id in target.difference(&old.voter_ids().collect()) {
            let member = old
                .get_node(id)
                .ok_or(MembershipError::InvalidConfiguration)?;
            let response = self
                .rpc(
                    &member.peer(self.local),
                    super::Request::Progress,
                    RPC_TIMEOUT,
                )
                .await;
            let Ok(super::Response::Progress(Some(position))) = response else {
                return Err(MembershipError::LearnerBehind);
            };
            if position.index < revision.index
                || tail.is_some_and(|last| position.index.saturating_add(64) < last)
            {
                return Err(MembershipError::LearnerBehind);
            }
        }
        Ok(())
    }
}
