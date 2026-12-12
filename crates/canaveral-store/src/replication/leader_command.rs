use super::{
    bounded_command, refused, timeout, unavailable, GateEntry, LogPosition, PeerIdentity,
    Replication, Revision,
};
use crate::{
    database::{raft_state, save_raft_state},
    raft::{LogId, Membership, Prepared, MEMBERSHIP},
    SqliteStore,
};
use canaveral_domain::{Actor, Applied, Command, ErrorCode, Outcome, StorageResult, StoreError};
use futures_util::StreamExt;
use openraft::vote::RaftLeaderId;
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use std::{io, sync::Arc};

const PENDING: &str = "leader_command_pending";

/// The local control identity, term and Raft roster that must accept the command.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct LeaderCommandAuthority {
    pub leader: PeerIdentity,
    pub term: u64,
    pub membership: Revision,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LeaderCommandPhase {
    Intent,
    Confirmation { intent: LogPosition },
}

/// Whether the caller can rule out admission of a failed submission.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LeaderCommandError {
    /// This call did not enter the store's queue.
    QueueFull,
    /// The caller must allow for an uncertain outcome.
    Unavailable,
}

#[derive(Debug)]
pub struct LeaderCommandReceipt {
    pub authority: LeaderCommandAuthority,
    pub intent: LogPosition,
    pub applied: LogPosition,
    pub outcome: Outcome,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct LeaderCommand {
    pub(crate) authority: LeaderCommandAuthority,
    pub(crate) command: Command,
}

impl LeaderCommand {
    pub(super) fn command(&self) -> &Command {
        &self.command
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct PendingLeaderCommand {
    position: LogPosition,
    request: LeaderCommand,
}

impl PendingLeaderCommand {
    pub(crate) fn valid(
        &self,
        marker: crate::StoreMarker,
        applied: LogId,
        membership: &Membership,
    ) -> bool {
        let leader = self.request.authority.leader;
        let applied = LogPosition::from_log_id(&applied);
        self.position.index > self.request.authority.membership.index
            && self.position.index <= applied.index
            && self.position.term == applied.term
            && self.position.leader == applied.leader
            && leader.installation_id == marker.installation_id
            && leader.epoch == marker.epoch
            && self.request.matches(self.position, membership)
            && bounded_command(&self.request.command)
    }
}

impl LeaderCommand {
    fn matches(&self, position: LogPosition, membership: &Membership) -> bool {
        let leader = self.authority.leader;
        let Command::V2(command) = &self.command;
        command.actor == Actor::Internal
            && self.authority.term == position.term
            && leader.node_id == position.leader
            && membership.log_id().map(Revision::from_log_id) == Some(self.authority.membership)
            && membership.voter_ids().any(|id| id == leader.node_id)
            && membership
                .get_node(&leader.node_id)
                .is_some_and(|member| member.incarnation() == leader.incarnation)
    }
}

pub(crate) fn pending(connection: &Connection) -> StorageResult<Option<PendingLeaderCommand>> {
    Ok(raft_state(connection, PENDING)?.flatten())
}

pub(crate) fn save_pending(
    connection: &Connection,
    pending: &Option<PendingLeaderCommand>,
) -> StorageResult<()> {
    save_raft_state(connection, PENDING, pending)
}

pub(crate) fn pending_survives(pending: &PendingLeaderCommand, id: LogId) -> bool {
    let through = LogPosition::from_log_id(&id);
    pending.position.term == through.term && pending.position.leader == through.leader
}

pub(crate) fn stage(
    tx: &Connection,
    id: LogId,
    marker: crate::StoreMarker,
    request: LeaderCommand,
) -> StorageResult<Option<PendingLeaderCommand>> {
    let next = PendingLeaderCommand {
        position: LogPosition::from_log_id(&id),
        request,
    };
    let membership = raft_state(tx, MEMBERSHIP)?.ok_or(StoreError::Corrupt)?;
    Ok(next.valid(marker, id, &membership).then_some(next))
}

pub(crate) fn confirmed(
    tx: &Connection,
    id: LogId,
    marker: crate::StoreMarker,
    intent: LogPosition,
    request: &LeaderCommand,
    pending: Option<&PendingLeaderCommand>,
) -> StorageResult<bool> {
    let Some(pending) = pending else {
        return Ok(false);
    };
    let membership = raft_state(tx, MEMBERSHIP)?.ok_or(StoreError::Corrupt)?;
    Ok(pending.position == intent
        && pending.position.index < id.index
        && pending.valid(marker, id, &membership)
        && pending.request.authority == request.authority
        && pending.request.command == request.command)
}

pub(crate) fn rejected() -> Outcome {
    Applied::Rejected(ErrorCode::InvalidRequest).into()
}

impl SqliteStore {
    /// Sample a token for the local term and effective roster. The submit
    /// path revalidates the token. This observation alone confers no authority.
    pub async fn leader_command_authority(&self) -> StorageResult<LeaderCommandAuthority> {
        let lane = self.replication.as_ref().ok_or(StoreError::Unavailable)?;
        timeout(lane, lane.command_authority()).await
    }

    /// Submit an internal command registered by the durable gate. This call
    /// never forwards. It consumes a separate commit and apply for the intent
    /// before it can append the confirmation with the same leader condition.
    /// Up to eight calls can wait or run locally. Dropping a queued call
    /// withdraws it. Once running, the command keeps its guards until it finishes.
    pub async fn propose_leader_command(
        &self,
        authority: LeaderCommandAuthority,
        command: Command,
    ) -> StorageResult<LeaderCommandReceipt> {
        self.propose_leader_command_with_guard(authority, command, ())
            .await
            .map(|(_, receipt)| receipt)
            .map_err(|_| StoreError::Unavailable)
    }

    /// Keep a caller's guard until this command leaves the queue or finishes.
    /// Cancellation while queued withdraws the command. Cancellation after
    /// dispatch leaves the guard with the store's writer until it completes.
    /// Success returns the guard with the receipt. Only `QueueFull` proves
    /// that this call could not enter the queue.
    pub async fn propose_leader_command_with_guard<G: Send + 'static>(
        &self,
        authority: LeaderCommandAuthority,
        command: Command,
        guard: G,
    ) -> Result<(G, LeaderCommandReceipt), LeaderCommandError> {
        let lane = self
            .replication
            .as_ref()
            .ok_or(LeaderCommandError::Unavailable)?;
        lane.write_leader_command(authority, command, guard).await
    }
}

impl Replication {
    pub(super) async fn command_authority(&self) -> io::Result<LeaderCommandAuthority> {
        let local = self.local;
        self.node()?
            .with_raft_state(move |state| {
                let vote = state.vote_ref();
                let membership = state.membership_state.effective();
                if !state.server_state.is_leader()
                    || !super::raft_voter(local, state.membership_state.effective())
                    || !vote.is_committed()
                    || *vote.leader_id().node_id() != local.node_id
                {
                    return None;
                }
                Some(LeaderCommandAuthority {
                    leader: local,
                    term: vote.leader_id().term(),
                    membership: Revision::from_log_id((*membership.log_id())?),
                })
            })
            .await
            .map_err(|_| unavailable())?
            .ok_or_else(unavailable)
    }

    pub(super) async fn write_leader_command<G: Send + 'static>(
        self: &Arc<Self>,
        authority: LeaderCommandAuthority,
        command: Command,
        guard: G,
    ) -> Result<(G, LeaderCommandReceipt), LeaderCommandError> {
        let Command::V2(body) = &command;
        if self.database.gate().is_none()
            || body.actor != Actor::Internal
            || !bounded_command(&command)
            || !(crate::raft::is_tick(&command)
                || crate::matches_identity(
                    &command,
                    crate::Identity {
                        installation_id: self.local.installation_id,
                        node_id: self.local.node_id,
                    },
                ))
            || !self.requires_leader_proof(&command)
        {
            return Err(LeaderCommandError::Unavailable);
        }
        let slot = self
            .leader_command_slots
            .clone()
            .try_acquire_owned()
            .map_err(|_| LeaderCommandError::QueueFull)?;
        // Waiting is cancelable. After admission the writer owns the guards so
        // dropping the caller cannot split the two append phases.
        let operation = self.leader_command_operation.clone().lock_owned().await;
        let writer = self.clone();
        tokio::spawn(async move {
            let reply = writer.execute_leader_command(authority, command).await;
            drop((operation, slot));
            reply
                .map(|receipt| (guard, receipt))
                .map_err(|_| LeaderCommandError::Unavailable)
        })
        .await
        .map_err(|_| LeaderCommandError::Unavailable)?
    }

    async fn execute_leader_command(
        &self,
        authority: LeaderCommandAuthority,
        command: Command,
    ) -> io::Result<LeaderCommandReceipt> {
        let renewal = self.options.gate.is_renewal(&command);
        let loss = self.options.gate.loss_subject(&command).is_some();
        let _membership = if loss {
            if renewal
                || super::single_voter_command(self.options.gate.as_ref(), &command)
                || !super::loss_history::has_operation(&command)
            {
                return Err(refused());
            }
            if self.command_authority().await? != authority {
                return Err(unavailable());
            }
            let guard = self
                .membership_operation
                .try_lock()
                .map_err(|_| unavailable())?;
            let prepared = super::transport::deadline(
                self.clock(),
                super::RPC_TIMEOUT,
                self.prepare_loss(authority),
            )
            .await;
            if let Err(error) = prepared {
                self.database
                    .run(|handle| super::loss_history::save_anchor(&handle.connection, None))
                    .await
                    .map_err(crate::raft::io_error)?;
                return Err(error);
            }
            Some(guard)
        } else {
            None
        };
        if renewal {
            if self.command_authority().await? != authority {
                return Err(unavailable());
            }
            self.signing_roster().await.map_err(|_| refused())?;
            if let Some(receipt) = super::renewal::retained_confirmation(
                &self.database,
                authority.term,
                command.clone(),
            )
            .await
            .map_err(crate::raft::io_error)?
            {
                if self.command_authority().await? != authority {
                    return Err(unavailable());
                }
                return Ok(receipt);
            }
        }
        let request = Box::new(LeaderCommand { authority, command });
        let result = self
            .submit_leader_command(
                &request,
                Prepared::LeaderIntent(request.clone()),
                LeaderCommandPhase::Intent,
            )
            .await?;
        let intent = LogPosition::from_log_id(&result.log_id);
        #[cfg(test)]
        super::tests::pause(&self.pause_leader_confirmation).await;
        let proof = self
            .submit_leader_command(
                &request,
                Prepared::LeaderConfirmation {
                    intent,
                    request: request.clone(),
                },
                LeaderCommandPhase::Confirmation { intent },
            )
            .await?;
        let receipt =
            if renewal && !matches!(&proof.response, Some(Outcome::V1(Applied::Rejected(_)))) {
                super::renewal::retained_confirmation(
                    &self.database,
                    authority.term,
                    request.command.clone(),
                )
                .await
                .map_err(crate::raft::io_error)?
                .ok_or_else(unavailable)?
            } else {
                LeaderCommandReceipt {
                    authority,
                    intent,
                    applied: LogPosition::from_log_id(&proof.log_id),
                    outcome: proof.response.ok_or_else(unavailable)?,
                }
            };
        if self.command_authority().await? != authority {
            return Err(unavailable());
        }
        Ok(receipt)
    }

    async fn submit_leader_command(
        &self,
        request: &LeaderCommand,
        prepared: Prepared,
        phase: LeaderCommandPhase,
    ) -> io::Result<openraft::raft::WriteResponse<crate::raft::Types>> {
        self.allow_local(&[GateEntry {
            index: None,
            position: None,
            command: Some(&request.command),
            voter_sets: None,
            leader_command: Some(phase),
        }])
        .await?;
        let (mut responses, first) = self
            .submit_batch_bound(vec![prepared], Some(request.authority))
            .await?;
        super::transport::deadline(self.clock(), super::RPC_TIMEOUT, async {
            match first {
                Some(first) => first,
                None => responses.next().await,
            }
            .and_then(Result::ok)
            .and_then(Result::ok)
            .ok_or_else(unavailable)
        })
        .await
    }
}
