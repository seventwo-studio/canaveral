use super::{GateEntry, PeerIdentity};
use crate::{
    database,
    raft::{self, Entry, LogId, Vote},
    Database,
};
use canaveral_domain::StorageResult;
use openraft::raft::AppendEntriesRequest;
use rusqlite::{Connection, OptionalExtension};
use std::io;
use uuid::Uuid;

#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct LogPosition {
    pub term: u64,
    pub leader: Uuid,
    pub index: u64,
}

impl LogPosition {
    pub(crate) fn from_log_id(id: &LogId) -> Self {
        Self {
            term: id.committed_leader_id().term,
            leader: id.committed_leader_id().node_id,
            index: id.index,
        }
    }
}

/// The exact mutation to be persisted. A nested option distinguishes a
/// candidate with an empty log from a vote learned without its log position.
pub enum DurableChange<'a> {
    Vote {
        local: PeerIdentity,
        candidate: Uuid,
        term: u64,
        committed: bool,
        candidate_last: Option<Option<LogPosition>>,
    },
    Append {
        local: PeerIdentity,
        previous: Option<LogPosition>,
        entries: &'a [GateEntry<'a>],
    },
    AppendAcknowledgement {
        leader: PeerIdentity,
        term: u64,
        through: Option<LogPosition>,
    },
    Truncate {
        keep: Option<LogPosition>,
    },
    Purge {
        through: LogPosition,
    },
    Snapshot {
        through: LogPosition,
    },
}

/// A private namespace in the same SQLite transaction as the guarded write.
/// The writer serializes this with changes made through update_gate_state.
pub struct GateState<'a> {
    connection: &'a Connection,
}

impl<'a> GateState<'a> {
    pub(crate) fn new(connection: &'a Connection) -> Self {
        Self { connection }
    }

    pub fn applied_index(&self) -> io::Result<Option<u64>> {
        crate::raft::last_applied(self.connection)
            .map(|id| id.map(|id| id.index))
            .map_err(crate::raft::io_error)
    }

    pub fn get(&self, name: &str) -> io::Result<Option<Vec<u8>>> {
        database::raft_state(self.connection, &key(name)?).map_err(crate::raft::io_error)
    }

    pub fn put(&mut self, name: &str, value: &[u8]) -> io::Result<()> {
        if value.len() > 64 * 1024 {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        database::save_raft_state(self.connection, &key(name)?, &value)
            .map_err(crate::raft::io_error)
    }

    pub fn remove(&mut self, name: &str) -> io::Result<()> {
        self.connection
            .execute("DELETE FROM raft_state WHERE key = ?1", [key(name)?])
            .map(|_| ())
            .map_err(|error| crate::raft::io_error(database::sql_error(error)))
    }
}

fn key(name: &str) -> io::Result<String> {
    if name.is_empty() || name.len() > 128 {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    Ok(format!("gate:{name}"))
}

impl crate::SqliteStore {
    pub async fn update_gate_state<T: Send + 'static>(
        &self,
        edit: impl FnOnce(&mut GateState<'_>) -> io::Result<T> + Send + 'static,
    ) -> io::Result<T> {
        let admission = if let Some(lane) = &self.replication {
            Some(lane.authority.clone().lock_owned().await)
        } else {
            None
        };
        self.database
            .run(move |handle| {
                let _admission = admission;
                let tx = handle
                    .connection
                    .transaction()
                    .map_err(database::sql_error)?;
                let result = edit(&mut GateState::new(&tx));
                if result.is_ok() {
                    tx.commit().map_err(database::sql_error)?;
                }
                Ok(result)
            })
            .await
            .map_err(crate::raft::io_error)?
    }
}

pub(crate) fn gate_entries(entries: &[Entry]) -> Vec<GateEntry<'_>> {
    entries
        .iter()
        .map(|entry| {
            let (command, voter_sets, leader_command) = match &entry.payload {
                crate::raft::Payload::Normal(raft::Prepared::Command(command)) => {
                    (Some(command.as_ref()), None, None)
                }
                crate::raft::Payload::Normal(raft::Prepared::LeaderIntent(request)) => (
                    Some(request.command()),
                    None,
                    Some(super::LeaderCommandPhase::Intent),
                ),
                crate::raft::Payload::Normal(raft::Prepared::LeaderConfirmation {
                    intent,
                    request,
                }) => (
                    Some(request.command()),
                    None,
                    Some(super::LeaderCommandPhase::Confirmation { intent: *intent }),
                ),
                crate::raft::Payload::Membership(membership)
                | crate::raft::Payload::Control(membership, _) => {
                    (None, Some(membership.get_joint_config().as_slice()), None)
                }
                _ => (None, None, None),
            };
            GateEntry {
                index: Some(entry.log_id.index),
                position: Some(LogPosition::from_log_id(&entry.log_id)),
                command,
                voter_sets,
                leader_command,
            }
        })
        .collect()
}

fn log_at(tx: &Connection, index: u64) -> StorageResult<Option<LogId>> {
    let bytes: Option<Vec<u8>> = tx
        .query_row(
            "SELECT entry FROM raft_log WHERE position = ?1",
            [database::sql_index(index)?],
            |row| row.get(0),
        )
        .optional()
        .map_err(database::sql_error)?;
    if let Some(bytes) = bytes {
        return Ok(Some(database::decode::<Entry>(&bytes)?.log_id));
    }
    let purged: Option<LogId> = database::raft_state(tx, raft::PURGED)?;
    Ok(purged.filter(|id| id.index == index))
}

/// Evaluate the same policy that will run in storage, with gate writes visible
/// to subsequent checks in this admission and rolled back before dispatch.
pub(super) async fn admit<T: Send + 'static>(
    db: &Database,
    evaluate: impl FnOnce(&Connection, &dyn super::ConsensusGate) -> StorageResult<T> + Send + 'static,
) -> io::Result<T> {
    let gate = db.gate().expect("replicated store gate").1.clone();
    db.run(move |handle| {
        let tx = handle
            .connection
            .transaction()
            .map_err(database::sql_error)?;
        let result = evaluate(&tx, gate.as_ref());
        tx.rollback().map_err(database::sql_error)?;
        result
    })
    .await
    .map_err(raft::io_error)
}

pub(super) async fn admit_local(
    db: &Database,
    local: PeerIdentity,
    vote: Vote,
    payloads: Vec<raft::Payload>,
) -> io::Result<Option<(LogId, LogId)>> {
    use openraft::vote::RaftLeaderId;
    admit(db, move |tx, gate| {
        let Some(tail) = raft::durable_tail(tx)? else {
            return Ok(None);
        };
        let next = tail.index + 1;
        let leader = vote.leader_id().to_committed();
        let entries = payloads
            .into_iter()
            .enumerate()
            .map(|(offset, payload)| Entry {
                log_id: LogId::new(leader, next + offset as u64),
                payload,
            })
            .collect::<Vec<_>>();
        let allowed = permits(
            tx,
            gate,
            &DurableChange::Append {
                local,
                previous: Some(LogPosition::from_log_id(&tail)),
                entries: &gate_entries(&entries),
            },
        )?;
        Ok(allowed.then(|| (tail, entries.last().expect("nonempty write batch").log_id)))
    })
    .await
}

pub(super) fn permits(
    tx: &Connection,
    gate: &dyn super::ConsensusGate,
    change: &DurableChange<'_>,
) -> StorageResult<bool> {
    gate.authorize(change, &mut GateState::new(tx))
        .map(|decision| decision == super::GateDecision::Allow)
        .map_err(|_| canaveral_domain::StoreError::Unavailable)
}

pub(crate) fn vote_change(
    local: PeerIdentity,
    vote: Vote,
    candidate_last: Option<Option<LogId>>,
) -> DurableChange<'static> {
    DurableChange::Vote {
        local,
        candidate: vote.leader_id().node_id,
        term: vote.leader_id().term,
        committed: vote.is_committed(),
        candidate_last: candidate_last.map(|id| id.as_ref().map(LogPosition::from_log_id)),
    }
}

fn admits_leader_vote(
    tx: &Connection,
    gate: &dyn super::ConsensusGate,
    local: PeerIdentity,
    vote: Vote,
) -> StorageResult<bool> {
    let current: Option<Vote> = database::raft_state(tx, raft::VOTE)?;
    Ok(current.is_some_and(|current| current >= vote)
        || permits(tx, gate, &vote_change(local, vote, None))?)
}

pub(super) fn admits_append(
    tx: &Connection,
    gate: &dyn super::ConsensusGate,
    local: PeerIdentity,
    leader: PeerIdentity,
    request: &AppendEntriesRequest<raft::Types>,
    committed: Option<LogId>,
) -> StorageResult<bool> {
    let vote = request.vote;
    let current: Option<Vote> = database::raft_state(tx, raft::VOTE)?;
    if current.is_some_and(|current| current > vote) {
        return Ok(true);
    }
    if !admits_leader_vote(tx, gate, local, vote)? {
        return Ok(false);
    }
    let matches = |id: LogId| -> StorageResult<bool> {
        Ok(committed.is_some_and(|through| id.index <= through.index)
            || log_at(tx, id.index)? == Some(id))
    };
    let tail = raft::durable_tail(tx)?;
    let truncate = |at: u64| -> StorageResult<(Option<LogId>, bool)> {
        if tail.is_none_or(|tail| tail.index < at) {
            return Ok((tail, true));
        }
        let keep = match at.checked_sub(1) {
            Some(index) => log_at(tx, index)?,
            None => None,
        };
        let allowed = permits(
            tx,
            gate,
            &DurableChange::Truncate {
                keep: keep.as_ref().map(LogPosition::from_log_id),
            },
        )?;
        Ok((keep, allowed))
    };
    if let Some(previous) = request.prev_log_id {
        if !matches(previous)? {
            return truncate(previous.index).map(|(_, allowed)| allowed);
        }
    }
    for (offset, entry) in request.entries.iter().enumerate() {
        if !matches(entry.log_id)? {
            let (previous, allowed) = truncate(entry.log_id.index)?;
            if !allowed
                || !permits(
                    tx,
                    gate,
                    &DurableChange::Append {
                        local,
                        previous: previous.as_ref().map(LogPosition::from_log_id),
                        entries: &gate_entries(&request.entries[offset..]),
                    },
                )?
            {
                return Ok(false);
            }
            break;
        }
    }
    permits(
        tx,
        gate,
        &DurableChange::AppendAcknowledgement {
            leader,
            term: vote.leader_id().term,
            through: request
                .entries
                .last()
                .map(|entry| entry.log_id)
                .or(request.prev_log_id)
                .as_ref()
                .map(LogPosition::from_log_id),
        },
    )
}

pub(super) fn admits_snapshot(
    tx: &Connection,
    gate: &dyn super::ConsensusGate,
    local: PeerIdentity,
    vote: Vote,
    through: LogId,
    committed: Option<LogId>,
) -> StorageResult<bool> {
    if !admits_leader_vote(tx, gate, local, vote)? {
        return Ok(false);
    }
    if Some(through) > committed
        && log_at(tx, through.index)?.is_some_and(|id| id != through)
        && !permits(
            tx,
            gate,
            &DurableChange::Truncate {
                keep: committed.as_ref().map(LogPosition::from_log_id),
            },
        )?
    {
        return Ok(false);
    }
    permits(
        tx,
        gate,
        &DurableChange::Snapshot {
            through: LogPosition::from_log_id(&through),
        },
    )
}
