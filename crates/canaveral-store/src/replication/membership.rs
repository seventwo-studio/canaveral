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
    pub(crate) fn from_log_id(log: LogId) -> Self {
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
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub leaf_pins: BTreeMap<Uuid, Vec<u8>>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub alternate_leaf_pins: BTreeMap<Uuid, Vec<u8>>,
    pub endpoints: BTreeMap<Uuid, Vec<std::net::SocketAddr>>,
}

impl Configuration {
    /// Build the exact voter SPKI pins for an empty learner from a verified
    /// checkpoint. A missing pin makes the checkpoint unsuitable as a seed.
    pub fn seed_pins(&self) -> Result<super::EnrolledPeers, MembershipError> {
        self.voter_sets
            .iter()
            .flatten()
            .map(|id| {
                let peer = self
                    .peers
                    .get(id)
                    .ok_or(MembershipError::EvidenceUnavailable)?;
                let pin = self
                    .leaf_pins
                    .get(id)
                    .ok_or(MembershipError::EvidenceUnavailable)?;
                Ok((peer.identity, pin.clone()))
            })
            .collect()
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MembershipView {
    pub epoch: u64,
    pub committed: Configuration,
    pub effective: Configuration,
    pub progress: BTreeMap<Uuid, PeerProgress>,
    pub pending: Option<super::PendingMembership>,
    pub checkpoint_blocker: Option<LogPosition>,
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
pub struct LeaderBarrier {
    pub leader: super::PeerIdentity,
    pub through: LogPosition,
    pub api_address: Option<std::net::SocketAddr>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LeaderBarrierError {
    QuorumUnavailable,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MembershipError {
    Unavailable,
    StaleRevision,
    InProgress,
    InvalidConfiguration,
    LearnerBehind,
    StaleLearner,
    PolicyRefused,
    IntentConflict,
    EvidenceUnavailable,
    CheckpointRequired(LogPosition),
    LeafKeyInactive,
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
        self: &std::sync::Arc<Self>,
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
        // A committed joint entry already authorized its final configuration.
        if step != MembershipStep::Final {
            self.check_membership_policy(
                step,
                Some(old),
                Some(&proposed),
                intent.map(|(pending, _)| &pending.intent),
            )?;
        }
        let base = intent.map_or(Payload::Blank, |(pending, previous)| {
            Payload::ControlProposal(MembershipEffect {
                operation_id: pending.intent.operation_id,
                intent_position: pending.position,
                previous,
                step,
                domain_effect: self
                    .database
                    .membership_domain_effect()
                    .map(|effect| effect.version().to_owned()),
            })
        });
        let entries = [GateEntry {
            index: None,
            position: None,
            command: None,
            voter_sets: Some(proposed.get_joint_config()),
            leader_command: None,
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
        if let Some((pending, _)) = intent {
            match &pending.intent.change {
                super::MembershipChange::UpdateEndpoints {
                    leaf_spki: Some(_), ..
                } => {
                    self.wait_pin_overlap(old, pending.position).await?;
                }
                super::MembershipChange::RetireLeafPin { identity, .. } => {
                    self.check_active_leaf_pin(old, *identity).await?;
                }
                _ => {}
            }
        }
        let progress = if step == MembershipStep::Joint {
            let [_, target] = proposed.get_joint_config().as_slice() else {
                return Err(MembershipError::InvalidConfiguration);
            };
            self.catch_up_sample(old, target).await?
        } else {
            Vec::new()
        };
        if let Some((pending, _)) = intent.filter(|_| step != MembershipStep::Final) {
            let request = pending.intent.clone();
            let database = self.database.clone();
            let eligible = self
                .database
                .run(move |handle| {
                    let tx = handle
                        .connection
                        .transaction()
                        .map_err(crate::database::sql_error)?;
                    control::eligible_admission(
                        &tx,
                        database.marker(),
                        &request,
                        database.membership_domain_effect(),
                    )
                })
                .await
                .map_err(|_| MembershipError::Unavailable)?;
            if !eligible {
                return Err(MembershipError::PolicyRefused);
            }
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
        if progress.iter().any(|(position, floor, promotion)| {
            position.index < *floor
                || (*promotion && position.index.saturating_add(64) < tail.index)
        }) {
            return Err(MembershipError::LearnerBehind);
        }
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
                let control = rows.control_state()?;
                Ok(Some(ControlSnapshot {
                    applied: Revision::from_log_id(applied),
                    membership: position,
                    voters: membership.get_joint_config().clone(),
                    peers: control::trust_configuration(local, &membership, &control).peers,
                    installation_id,
                    epoch: local.epoch,
                    cursor: observation.cursor,
                    nodes,
                }))
            })
            .await
    }

    /// The node's routed project slices at the applied position a mesh plan
    /// was built from, or `None` when the store has applied another entry
    /// since: the caller's plan no longer matches and must be built again.
    pub async fn mesh_project_slices(
        &self,
        expected_applied: u64,
        node: canaveral_domain::NodeActor,
    ) -> StorageResult<Option<Vec<canaveral_domain::ProjectNetworkSlice>>> {
        self.database
            .snapshot(move |rows| {
                if rows
                    .applied_membership()?
                    .is_none_or(|(applied, _)| applied.index != expected_applied)
                {
                    return Ok(None);
                }
                canaveral_domain::routed_project_slices(rows, node).map(Some)
            })
            .await
    }

    pub async fn host_project_networks(
        &self,
        node: canaveral_domain::NodeActor,
        member: Option<canaveral_domain::PermanentWork>,
    ) -> StorageResult<(
        Vec<canaveral_domain::HostProjectNetwork>,
        Option<std::net::Ipv4Addr>,
    )> {
        self.database
            .snapshot(move |rows| {
                let networks = canaveral_domain::host_project_networks(rows, node)?;
                let address = match member {
                    Some(work) => canaveral_domain::project_member_address(rows, node, work)?,
                    None => None,
                };
                Ok((networks, address))
            })
            .await
    }

    /// One scoped local read for the stable, enrolled single-voter executor.
    /// Regular Store::read follows ReadIndex on every membership.
    pub async fn read_project_endpoints(
        &self,
        expected: Revision,
        caller: canaveral_domain::NodeActor,
        consumer: canaveral_domain::PermanentWork,
    ) -> canaveral_domain::ReadResult<canaveral_domain::ProjectEndpointSnapshot> {
        use canaveral_domain::ErrorCode;
        let unavailable = ErrorCode::ServiceClockUnavailable;
        let Some(lane) = &self.replication else {
            return Ok(Err(unavailable));
        };
        let _authority = lane.authority.lock().await;
        if !lane
            .local_leader()
            .await
            .map_err(|_| StoreError::Unavailable)?
            || lane.allow_local(&[]).await.is_err()
        {
            return Ok(Err(unavailable));
        }
        let (committed, effective) = lane
            .memberships()
            .await
            .map_err(|_| StoreError::Unavailable)?;
        let local = lane.local.node_id;
        if committed != effective
            || effective.log_id().map(Revision::from_log_id) != Some(expected)
            || !matches!(effective.get_joint_config().as_slice(), [sole] if sole.len() == 1 && sole.contains(&local))
            || effective.nodes().count() != 1
        {
            return Ok(Err(unavailable));
        }
        self.database
            .snapshot(move |rows| {
                let Some((_, applied)) = rows.applied_membership()? else {
                    return Ok(Err(unavailable));
                };
                if applied != effective || rows.control_state()?.pending.is_some() {
                    return Ok(Err(unavailable));
                }
                match read_view(
                    rows,
                    Query {
                        actor: Actor::Node(caller),
                        at: 0,
                        kind: QueryKind::ProjectEndpoints { consumer },
                    },
                )? {
                    Ok(page) => match page.value {
                        View::ProjectEndpoints(snapshot) => Ok(Ok(snapshot)),
                        _ => Err(StoreError::Corrupt),
                    },
                    Err(error) => Ok(Err(error)),
                }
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
        let state = self.read_control_state().await?;
        let config_view = |membership: &Membership| {
            state
                .evidence
                .last_key_value()
                .map(|(_, evidence)| &evidence.configuration)
                .filter(|configuration| {
                    configuration.revision == membership.log_id().map(Revision::from_log_id)
                })
                .cloned()
                .unwrap_or_else(|| cluster.config_view(membership))
        };
        let configuration = config_view(&effective);
        let progress =
            cluster.peer_progress(&configuration, committed.log_id() != effective.log_id());
        Ok(MembershipView {
            epoch: self.marker().epoch,
            committed: config_view(&committed),
            effective: configuration,
            progress,
            checkpoint_blocker: state
                .pending
                .as_ref()
                .and_then(|pending| pending.joint)
                .and_then(|_| super::archive::missing_checkpoint(&state)),
            pending: state.pending,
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
    pub(super) async fn read_control_state(
        &self,
    ) -> Result<control::ControlState, MembershipError> {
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
        if let super::MembershipChange::Transition { voters, .. } = &intent.change {
            if voters
                .iter()
                .any(|id| state.revoked_learner_cas.contains(id))
            {
                return Err(MembershipError::InvalidConfiguration);
            }
        }
        control::check_pin_change(&old, &state, &intent.change)?;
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
            let reply = match first {
                Some(first) => first,
                None => responses.next().await,
            }
            .and_then(Result::ok)
            .and_then(Result::ok)
            .ok_or_else(super::unavailable)?;
            Ok(reply.response)
        });
        let outcome = deadline(cluster.clock(), RPC_TIMEOUT, async {
            task.await.map_err(std::io::Error::other)?
        })
        .await
        .map_err(|_| MembershipError::Unavailable)?;
        if matches!(
            outcome,
            Some(canaveral_domain::Outcome::V1(
                canaveral_domain::Applied::Rejected(canaveral_domain::ErrorCode::Forbidden)
            ))
        ) {
            return Err(MembershipError::PolicyRefused);
        }
        let pending = self
            .read_control_state()
            .await?
            .pending
            .ok_or(MembershipError::StaleRevision)?;
        (pending.intent == intent)
            .then_some(pending.position)
            .ok_or(MembershipError::IntentConflict)
    }

    /// Withdraw this exact prepared intent before the joint configuration.
    /// The caller must authorize the operator.
    pub async fn withdraw_membership(
        &self,
        operation_id: Uuid,
        intent_position: LogPosition,
    ) -> Result<MembershipReceipt, MembershipError> {
        use futures_util::StreamExt;
        let cluster = self
            .replication
            .as_ref()
            .ok_or(MembershipError::Unavailable)?;
        let operation = cluster
            .membership_operation
            .clone()
            .try_lock_owned()
            .map_err(|_| MembershipError::InProgress)?;
        let state = self.read_control_state().await?;
        if let Some((_, _, receipt)) = state.receipts.values().find(|(_, prepared, receipt)| {
            receipt.operation_id == operation_id
                && *prepared == intent_position
                && receipt.withdrawn
        }) {
            return Ok(*receipt);
        }
        let pending = state
            .pending
            .filter(|pending| {
                pending.intent.operation_id == operation_id && pending.position == intent_position
            })
            .ok_or(MembershipError::IntentConflict)?;
        if pending.joint.is_some() {
            return Err(MembershipError::InProgress);
        }
        // A detached membership submission may still be reaching storage.
        // Confirm the original membership again after that admission leaves.
        let guard = cluster.authority.clone().lock_owned().await;
        let old = cluster
            .at_revision(pending.intent.expected_revision)
            .await?;
        cluster.check_membership_policy(
            MembershipStep::Withdraw,
            Some(&old),
            None,
            Some(&pending.intent),
        )?;
        cluster
            .allow_local(&[])
            .await
            .map_err(|_| MembershipError::Unavailable)?;
        drop(guard);
        let writer = cluster.clone();
        let task = tokio::spawn(async move {
            let _operation = operation;
            let (mut responses, first) = writer
                .submit_batch(vec![Prepared::WithdrawMembership {
                    operation_id,
                    intent_position,
                }])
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
        self.read_control_state()
            .await?
            .receipts
            .values()
            .find_map(|(_, prepared, receipt)| {
                (receipt.operation_id == operation_id
                    && *prepared == intent_position
                    && receipt.withdrawn)
                    .then_some(*receipt)
            })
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
        self.barrier()
            .await
            .map_err(|_| MembershipError::Unavailable)?;
        let state = self.read_control_state().await?;
        if let Some((_, _, receipt)) = state
            .receipts
            .values()
            .find(|(_, _, receipt)| receipt.operation_id == operation_id)
        {
            return if receipt.withdrawn {
                Err(MembershipError::IntentConflict)
            } else {
                Ok(*receipt)
            };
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
            if step == MembershipStep::Final {
                if let Some(position) =
                    super::archive::missing_checkpoint(&self.read_control_state().await?)
                {
                    return Err(MembershipError::CheckpointRequired(position));
                }
            }
            revision = cluster
                .append_config(&old, proposed, step, Some((&pending, revision)))
                .await?;
            if step != MembershipStep::Joint {
                return Ok(MembershipReceipt {
                    operation_id,
                    withdrawn: false,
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

    /// Confirm a quorum read and bind its producing leadership to a
    /// committed HTTP API endpoint when configured. Daemons own forwarding.
    pub async fn leader_barrier(&self) -> Result<LeaderBarrier, LeaderBarrierError> {
        let cluster = self
            .replication
            .as_ref()
            .ok_or(LeaderBarrierError::QuorumUnavailable)?;
        let unavailable = |_| LeaderBarrierError::QuorumUnavailable;
        let leader = super::timeout(cluster, cluster.local_leader())
            .await
            .map_err(unavailable)?;
        let (identity, through) = if leader {
            deadline(cluster.clock(), RPC_TIMEOUT, async {
                cluster.allow_local(&[]).await?;
                let node = cluster.node()?;
                let (boundary, _) = node
                    .get_read_log_id(openraft::ReadPolicy::ReadIndex)
                    .await
                    .map_err(|_| super::unavailable())?;
                node.wait(None)
                    .applied_index_at_least(Some(boundary.index()), "local leader read boundary")
                    .await
                    .map_err(|_| super::unavailable())?;
                Ok((cluster.local, LogPosition::from_log_id(boundary.log_id())))
            })
            .await
            .map_err(|_| LeaderBarrierError::QuorumUnavailable)?
        } else {
            cluster.forward_read_boundary().await.map_err(unavailable)?
        };
        let observed = self.applied_trust();
        let observed = observed.borrow();
        let api_address = observed
            .issuers
            .get(&identity.node_id)
            .filter(|(peer, _)| *peer == identity)
            .and_then(|_| observed.endpoints.get(&identity.node_id))
            .and_then(|endpoints| endpoints.api);
        Ok(LeaderBarrier {
            leader: identity,
            through,
            api_address,
        })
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
    async fn wait_pin_overlap(
        self: &std::sync::Arc<Self>,
        old: &Membership,
        staged: LogPosition,
    ) -> Result<(), MembershipError> {
        let peers = self.database.applied_trust();
        let identities = peers.borrow().issuers.keys().copied().collect::<Vec<_>>();
        let checks = identities
            .into_iter()
            .filter(|id| *id != self.local.node_id)
            .map(|id| async move {
                let member = old.get_node(&id).ok_or(MembershipError::StaleRevision)?;
                let response = self
                    .rpc(
                        &member.peer(self.local),
                        super::Request::Progress,
                        RPC_TIMEOUT,
                    )
                    .await;
                match response {
                    Ok(super::Response::Progress(Some(position)))
                        if position.index >= staged.index =>
                    {
                        Ok(())
                    }
                    _ => Err(MembershipError::LearnerBehind),
                }
            });
        futures_util::future::try_join_all(checks).await.map(|_| ())
    }

    async fn check_active_leaf_pin(
        self: &std::sync::Arc<Self>,
        old: &Membership,
        identity: super::PeerIdentity,
    ) -> Result<(), MembershipError> {
        let expected = self
            .database
            .applied_trust()
            .borrow()
            .leaf_pins
            .get(&identity.node_id)
            .cloned()
            .ok_or(MembershipError::LeafKeyInactive)?;
        let active = if identity == self.local {
            self.options.transport.active_leaf_pin()
        } else {
            let member = old
                .get_node(&identity.node_id)
                .ok_or(MembershipError::StaleRevision)?;
            match self
                .rpc(
                    &member.peer(self.local),
                    super::Request::ActiveLeafPin,
                    RPC_TIMEOUT,
                )
                .await
            {
                Ok(super::Response::ActiveLeafPin(pin)) => pin,
                _ => None,
            }
        };
        (active.as_ref() == Some(&expected))
            .then_some(())
            .ok_or(MembershipError::LeafKeyInactive)
    }

    pub(super) async fn catch_up_sample(
        self: &std::sync::Arc<Self>,
        old: &Membership,
        target: &BTreeSet<Uuid>,
    ) -> Result<Vec<(LogPosition, u64, bool)>, MembershipError> {
        let revision = old.log_id().ok_or(MembershipError::StaleRevision)?.index;
        let old_voters: BTreeSet<_> = old.voter_ids().collect();
        let promotions: BTreeSet<_> = target.difference(&old_voters).copied().collect();
        let removing = !old_voters.is_subset(target);
        let managed = control::trusted(old);
        let observes_old_quorum = managed && !promotions.is_empty();
        let old_majority = old_voters.len() / 2 + 1;
        let mut informed_old_voters = usize::from(old_voters.contains(&self.local.node_id));
        let mut observations = Vec::new();
        for (id, member) in old.nodes() {
            if *id == self.local.node_id {
                continue;
            }
            let promotion = promotions.contains(id);
            let old_voter = old_voters.contains(id);
            // Retained voters must authenticate a possible new leader. A departing
            // voter is needed only if its observation completes the old majority.
            let retained = observes_old_quorum && old_voter && target.contains(id);
            let departing = observes_old_quorum && old_voter && !retained;
            let learner = managed && removing && !old_voter && !promotion;
            if !promotion
                && !retained
                && !learner
                && (!departing || informed_old_voters >= old_majority)
            {
                continue;
            }
            let response = self
                .rpc(
                    &member.peer(self.local),
                    super::Request::Progress,
                    RPC_TIMEOUT,
                )
                .await;
            let Ok(super::Response::Progress(Some(position))) = response else {
                if departing {
                    continue;
                }
                return Err(MembershipError::LearnerBehind);
            };
            if position.index < revision && departing {
                continue;
            }
            if old_voter {
                informed_old_voters += 1;
            }
            observations.push((LogPosition::from_log_id(&position), revision, promotion));
        }
        if observes_old_quorum && informed_old_voters < old_majority {
            return Err(MembershipError::LearnerBehind);
        }
        Ok(observations)
    }
}
