use super::{
    admission, raft_voter, transport::deadline, valid_peer, GateEntry, Peer, Replication,
    MAX_PEERS, RPC_TIMEOUT,
};
use crate::{
    raft::{LogId, Member, Membership},
    SqliteStore,
};
use openraft::{raft::Precondition, vote::RaftLeaderId, EntryPayload};
use std::{
    collections::{BTreeMap, BTreeSet},
    io,
    sync::Arc,
    time::Duration,
};
use uuid::Uuid;

/// How often a leader looks for a joint configuration to finish. It acts on
/// the second poll that sees the same one, leaving the first to a caller.
pub(super) const RESUME_POLL: Duration = Duration::from_secs(1);
/// The longest wait between failed attempts to finish a joint configuration.
pub(super) const RESUME_BACKOFF_MAX: Duration = Duration::from_secs(16);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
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

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Configuration {
    pub revision: Option<Revision>,
    pub voter_sets: Vec<BTreeSet<Uuid>>,
    pub learners: BTreeMap<Uuid, Peer>,
}

/// A transition whose joint configuration is in the log and whose final
/// configuration has not committed.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PendingTransition {
    /// The joint configuration. `transition` with this revision and `target`
    /// finishes the change.
    pub revision: Revision,
    /// The final voter set.
    pub target: BTreeSet<Uuid>,
    /// Whether the joint configuration has committed on this replica. Until
    /// it has, and while a final configuration awaits commit, resuming
    /// returns `InProgress`.
    pub joint_committed: bool,
    /// On the Raft leader: the voters of `target`, other than itself, that
    /// it has not yet seen store the joint configuration durably. The final
    /// configuration waits until this is empty. `None` on any other node,
    /// which cannot tell.
    pub lagging: Option<BTreeSet<Uuid>>,
}

/// This replica's membership. It holds no domain state.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MembershipView {
    pub epoch: u64,
    pub committed: Configuration,
    pub effective: Configuration,
    pub pending: Option<PendingTransition>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MembershipError {
    Unavailable,
    StaleRevision,
    InProgress,
    InvalidConfiguration,
    LearnerBehind,
    /// The joint configuration at this revision committed, and the final
    /// configuration has not. Call `transition` again with this revision and
    /// the same target, or let the Raft leader finish it.
    Interrupted(Revision),
}

/// The joint configuration a transition left pending, if any, and whether
/// it has committed on this replica.
fn pending_joint<'a>(
    committed: &'a Membership,
    effective: &'a Membership,
) -> Option<(&'a Membership, bool)> {
    if effective.get_joint_config().len() == 2 {
        Some((effective, committed.log_id() == effective.log_id()))
    } else if committed.get_joint_config().len() == 2 {
        // The final configuration is appended and awaits commit.
        Some((committed, true))
    } else {
        None
    }
}

/// The voters of the target set of `joint` that must store the joint entry
/// before the final configuration: all of them but `local`, the leader,
/// whose log holds it. A target voter that lacks the joint entry holds an
/// older configuration in which the target's other new voters are learners
/// or unknown, and it admits Raft traffic only from voters it lists. Once the
/// old voters leave, none it lists may remain to lead it or vouch for those
/// that do. Confirming every target voter keeps each voter of a committed
/// configuration listing every other one.
fn confirming(joint: &Membership, local: Uuid) -> BTreeSet<Uuid> {
    match joint.get_joint_config().as_slice() {
        [_, target] => target.iter().filter(|id| **id != local).copied().collect(),
        _ => BTreeSet::new(),
    }
}

/// The joint configuration with `voter_sets` that follows `observed` and
/// has committed on this replica. A `transition` whose joint append fails
/// reports it as `Interrupted`.
pub(super) fn committed_joint(
    observed: &Membership,
    committed: &Membership,
    voter_sets: &[BTreeSet<Uuid>],
) -> Option<Revision> {
    if committed.log_id() <= observed.log_id()
        || committed.get_joint_config().as_slice() != voter_sets
    {
        return None;
    }
    committed.log_id().map(Revision::from_log_id)
}

impl Replication {
    /// This replica's committed and effective membership. With
    /// `require_member`, the local incarnation must be a committed member.
    async fn memberships(
        &self,
        require_member: bool,
    ) -> Result<(Membership, Membership), MembershipError> {
        let local = self.local;
        deadline(self.clock(), RPC_TIMEOUT, async {
            self.node()?
                .with_raft_state(move |state| {
                    let committed = state.membership_state.committed();
                    (!require_member || admission::member(local, committed)).then(|| {
                        (
                            committed.as_ref().clone(),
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

    pub(crate) async fn pending_transition(&self) -> io::Result<Option<PendingTransition>> {
        let (committed, effective) = self
            .memberships(false)
            .await
            .map_err(|_| super::unavailable())?;
        Ok(self.report(&committed, &effective).await)
    }

    /// The pending transition, with the target voters this node has not
    /// seen store the joint configuration if it is the Raft leader.
    async fn report(
        &self,
        committed: &Membership,
        effective: &Membership,
    ) -> Option<PendingTransition> {
        let (joint, joint_committed) = pending_joint(committed, effective)?;
        let log = (*joint.log_id())?;
        let lagging = match (self.leading_term().await, self.node()) {
            (Ok(Some(term)), Ok(node)) => crate::raft::unmatched(
                node,
                self.local.node_id,
                term,
                &confirming(joint, self.local.node_id),
                log.index,
            ),
            _ => None,
        };
        Some(PendingTransition {
            revision: Revision::from_log_id(log),
            target: joint.get_joint_config()[1].clone(),
            joint_committed,
            lagging,
        })
    }

    /// This node's term while it is the Raft leader.
    async fn leading_term(&self) -> Result<Option<u64>, MembershipError> {
        let local = self.local.node_id;
        deadline(self.clock(), RPC_TIMEOUT, async {
            self.node()?
                .with_raft_state(move |state| {
                    let leader = state.vote_ref().leader_id();
                    (state.server_state.is_leader() && *leader.node_id() == local)
                        .then(|| leader.term())
                })
                .await
                .map_err(|_| super::unavailable())
        })
        .await
        .map_err(|_| MembershipError::Unavailable)
    }

    async fn at_revision(&self, expected: Revision) -> Result<Membership, MembershipError> {
        let (committed, effective) = self.memberships(false).await?;
        if effective.log_id().map(Revision::from_log_id) == Some(expected) {
            if committed.log_id() != effective.log_id() {
                return Err(MembershipError::InProgress);
            }
            return Ok(effective);
        }
        // A later configuration follows the expected one and awaits commit.
        if committed.log_id().map(Revision::from_log_id) == Some(expected) {
            return Err(MembershipError::InProgress);
        }
        Err(MembershipError::StaleRevision)
    }

    /// Append the final configuration of a committed joint configuration.
    /// Former voters leave the membership instead of staying on as
    /// learners; unrelated learners stay.
    ///
    /// Every other voter of the target set must first be seen, by this
    /// leader in its current term, to store the joint entry durably; this
    /// waits up to `wait` for that (see `confirming`). Otherwise the change
    /// stays pending with `InProgress`, and `lagging` in the pending report
    /// names the voters. The confirmation stays true after a leader change:
    /// the entry has committed, so no leader truncates it. The membership
    /// precondition ties the append to the joint configuration checked here.
    async fn finish(
        &self,
        joint: &Membership,
        wait: Duration,
    ) -> Result<Revision, MembershipError> {
        let [old, target] = joint.get_joint_config().as_slice() else {
            return Err(MembershipError::InvalidConfiguration);
        };
        let index = joint
            .log_id()
            .map(|log| log.index)
            .ok_or(MembershipError::Unavailable)?;
        let local = self.local.node_id;
        #[cfg(not(test))]
        let confirming = confirming(joint, local);
        #[cfg(test)]
        let confirming = if self
            .confirmation_disabled
            .load(std::sync::atomic::Ordering::Acquire)
        {
            BTreeSet::new()
        } else {
            confirming(joint, local)
        };
        if !confirming.is_empty() {
            let term = self
                .leading_term()
                .await?
                .ok_or(MembershipError::Unavailable)?;
            let node = self.node().map_err(|_| MembershipError::Unavailable)?;
            if !wait.is_zero() {
                let _ = deadline(self.clock(), wait, async {
                    crate::raft::await_matched(node, local, term, &confirming, index).await;
                    Ok(())
                })
                .await;
            }
            match crate::raft::unmatched(node, local, term, &confirming, index) {
                Some(lagging) if lagging.is_empty() => {}
                Some(_) => return Err(MembershipError::InProgress),
                None => return Err(MembershipError::Unavailable),
            }
        }
        let remaining = joint
            .nodes()
            .filter(|(id, _)| !old.contains(id) || target.contains(id))
            .map(|(id, node)| (*id, node.clone()))
            .collect();
        self.append_config(joint, vec![target.clone()], remaining)
            .await
    }

    /// Finish committed joint configurations that this node leads. A
    /// `transition` call that fails after the joint configuration commits,
    /// or a leader change, would otherwise leave it for an operator.
    pub(super) async fn resume_transitions(self: Arc<Self>) {
        let mut seen = None;
        let mut wait = RESUME_POLL;
        loop {
            self.clock().sleep(wait).await;
            wait = match self.resume_once(&mut seen).await {
                Ok(()) => RESUME_POLL,
                Err(_) => wait.saturating_mul(2).min(RESUME_BACKOFF_MAX),
            };
        }
    }

    async fn resume_once(&self, seen: &mut Option<Revision>) -> Result<(), MembershipError> {
        #[cfg(test)]
        if self
            .resume_disabled
            .load(std::sync::atomic::Ordering::Acquire)
        {
            *seen = None;
            return Ok(());
        }
        let local = self.local;
        let joint = deadline(self.clock(), RPC_TIMEOUT, async {
            self.node()?
                .with_raft_state(move |state| {
                    let committed = state.membership_state.committed();
                    let effective = state.membership_state.effective();
                    (state.server_state.is_leader()
                        && raft_voter(local, effective)
                        && committed.log_id() == effective.log_id()
                        && effective.get_joint_config().len() == 2)
                        .then(|| effective.as_ref().clone())
                })
                .await
                .map_err(|_| super::unavailable())
        })
        .await
        .map_err(|_| MembershipError::Unavailable)?;
        let Some((revision, joint)) =
            joint.and_then(|joint| Some((Revision::from_log_id((*joint.log_id())?), joint)))
        else {
            *seen = None;
            return Ok(());
        };
        if seen.replace(revision) != Some(revision) {
            return Ok(());
        }
        // A caller of `transition` on this node holds the guard. The
        // membership precondition refuses a second final configuration.
        let Ok(_guard) = self.authority.try_lock() else {
            return Ok(());
        };
        // No wait: holding the guard would block an operator's `transition`
        // on this node, and the backoff paces the next check.
        self.finish(&joint, Duration::ZERO).await.map(|_| ())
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
            pending: cluster.report(&committed, &effective).await,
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
    /// the committed joint revision and the same final set: the revision from
    /// `MembershipError::Interrupted`, or `pending` in `view` or `health`.
    /// With the committed joint revision and another final set, the Raft
    /// leader replaces the joint configuration with one from the same old
    /// set to the new target, for example to leave out a target voter that
    /// never stores the joint entry. The new target may hold only voters of
    /// the joint configuration, so every member that stored it still lists
    /// every voter that can lead afterwards.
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
        // A re-target adds no outsider. A member that stored the joint
        // configuration, then missed the re-target, lists only its voters as
        // Raft senders; a voter from outside them could lead afterwards
        // without that member admitting it.
        if observed.get_joint_config().len() == 2
            && target
                .iter()
                .any(|id| !observed.voter_ids().any(|voter| voter == *id))
        {
            return Err(MembershipError::InvalidConfiguration);
        }

        // From a joint configuration, a Raft leader of either set may finish
        // it or re-target it; Raft leadership is the authority there.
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
            [_, pending] if pending == target => observed,
            // From one voter set, or from a committed joint configuration to
            // another target: the escape when a target voter never stores
            // the joint entry. The new joint configuration keeps the old
            // voter set, so its majorities meet those of the current one.
            [_] | [_, _] => {
                let tail = deadline(cluster.clock(), RPC_TIMEOUT, async {
                    cluster
                        .node()?
                        .with_raft_state(|state| state.log_ids.last().map(|id| id.index))
                        .await
                        .map_err(|_| super::unavailable())
                })
                .await
                .map_err(|_| MembershipError::Unavailable)?;
                // Voters of the observed configuration already replicate as
                // voters; the joint entry's own check in `finish` covers them.
                let current_voters = observed.voter_ids().collect::<BTreeSet<_>>();
                for id in target.difference(&current_voters) {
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
                let voters = vec![old_voters.clone(), target.clone()];
                let revision = match cluster
                    .append_config(&observed, voters.clone(), members)
                    .await
                {
                    // The reply waits for the local apply, so the deadline
                    // can pass after Raft has committed the joint entry.
                    Err(MembershipError::Unavailable) => {
                        let committed = cluster.memberships(false).await?.0;
                        return Err(committed_joint(&observed, &committed, &voters)
                            .map_or(MembershipError::Unavailable, MembershipError::Interrupted));
                    }
                    result => result?,
                };
                cluster
                    .at_revision(revision)
                    .await
                    .map_err(|_| MembershipError::Interrupted(revision))?
            }
            _ => return Err(MembershipError::InvalidConfiguration),
        };
        let joint_revision = joint
            .log_id()
            .map(Revision::from_log_id)
            .ok_or(MembershipError::Unavailable)?;
        match cluster.finish(&joint, RPC_TIMEOUT).await {
            // Another leader appended a configuration after the joint one.
            Err(MembershipError::StaleRevision) => Err(MembershipError::StaleRevision),
            // A target voter has not stored the joint entry; `lagging` in
            // the pending report names it.
            Err(MembershipError::InProgress) => Err(MembershipError::InProgress),
            Err(_) => Err(MembershipError::Interrupted(joint_revision)),
            Ok(revision) => Ok(revision),
        }
    }
}
