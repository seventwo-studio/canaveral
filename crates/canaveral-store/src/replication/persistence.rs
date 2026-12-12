use super::{ConsensusGate, GateDecision, GateEntry, GateRequest, PeerIdentity};
use crate::{
    database,
    raft::{self, Entry, LogId, Vote},
    Database,
};
use canaveral_domain::StorageResult;
use openraft::raft::AppendEntriesRequest;
use rusqlite::{Connection, OptionalExtension};
use std::{io, sync::Arc};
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
                crate::raft::Payload::Normal(raft::Prepared::Command { command, .. }) => {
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

pub(crate) fn entry_identity_at(
    tx: &Connection,
    id: LogId,
) -> StorageResult<Option<super::EntryIdentity>> {
    if let Some(bytes) = log_bytes(tx, id.index)? {
        return Ok((database::decode::<Entry>(&bytes)?.log_id == id)
            .then(|| super::loss_history::entry_identity(id, &bytes)));
    }
    let boundary: Option<super::EntryIdentity> =
        database::raft_state(tx, crate::snapshot::SNAPSHOT_BOUNDARY)?;
    Ok(boundary.filter(|boundary| boundary.position == LogPosition::from_log_id(&id)))
}

pub(super) fn log_bytes(tx: &Connection, index: u64) -> StorageResult<Option<Vec<u8>>> {
    tx.query_row(
        "SELECT entry FROM raft_log WHERE position = ?1",
        [database::sql_index(index)?],
        |row| row.get(0),
    )
    .optional()
    .map_err(database::sql_error)
}

pub(super) fn log_at(tx: &Connection, index: u64) -> StorageResult<Option<LogId>> {
    if let Some(bytes) = log_bytes(tx, index)? {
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
    let database = db.clone();
    let gate = db.gate().expect("replicated store gate").1.clone();
    db.run(move |handle| {
        let tx = handle
            .connection
            .transaction()
            .map_err(database::sql_error)?;
        let Some(tail) = raft::durable_tail(&tx)? else {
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
        super::loss_retention::admit_local(&tx, &entries, database.loss_retention_limits())?;
        let allowed = super::loss_history::admit(
            &tx,
            &database,
            gate.as_ref(),
            Some(tail),
            &entries,
            Some(vote),
        )? && permits(
            &tx,
            gate.as_ref(),
            &DurableChange::Append {
                local,
                previous: Some(LogPosition::from_log_id(&tail)),
                entries: &gate_entries(&entries),
            },
        )?;
        let loss = entries
            .iter()
            .any(|entry| super::loss_history::classified(gate.as_ref(), entry).is_some());
        let anchor = loss.then(|| super::loss_history::anchor(&tx)).transpose()?;
        tx.rollback().map_err(database::sql_error)?;
        if let Some(anchor) = anchor {
            // Only keep local clock and admission state. Gate writes, append
            // evidence and pins wait for the real append.
            super::loss_history::save_preflight(&handle.connection, anchor, allowed)?;
        }
        Ok(allowed.then(|| (tail, entries.last().expect("nonempty write batch").log_id)))
    })
    .await
    .map_err(raft::io_error)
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

/// Derive the writable suffix under the same writer and dispatch guard as
/// durable admission. Only Raft can acknowledge a successfully matched prefix.
pub(super) enum AppendRefusal {
    Conflict(LogId),
    Compacted { through: LogId, anchor: LogId },
    Deferred,
}

pub(super) async fn admit_append(
    db: &Database,
    gate: Arc<dyn ConsensusGate>,
    local: PeerIdentity,
    leader: PeerIdentity,
    mut request: AppendEntriesRequest<raft::Types>,
    committed: Option<LogId>,
) -> io::Result<Result<AppendEntriesRequest<raft::Types>, AppendRefusal>> {
    let database = db.clone();
    db.run(move |handle| {
        let tx = handle
            .connection
            .transaction()
            .map_err(database::sql_error)?;
        let result = check_append(
            &tx,
            gate.as_ref(),
            local,
            leader,
            &mut request,
            committed,
            &database,
        );
        tx.rollback().map_err(database::sql_error)?;
        Ok(match result? {
            Some(response) => Err(response),
            None => Ok(request),
        })
    })
    .await
    .map_err(raft::io_error)
}

enum AppendSplice<'a> {
    ProbeConflict(LogId),
    AppliedConflict(LogId),
    Suffix(&'a [Entry]),
}

fn append_splice<'a>(
    tx: &Connection,
    request: &'a AppendEntriesRequest<raft::Types>,
    committed: Option<LogId>,
) -> StorageResult<AppendSplice<'a>> {
    let applied = raft::last_applied(tx)?;
    let immutable = committed
        .into_iter()
        .chain(applied)
        .map(|id| id.index)
        .max();
    if let Some(previous) = request.prev_log_id {
        if log_at(tx, previous.index)? != Some(previous) {
            return Ok(if immutable.is_some_and(|index| previous.index <= index) {
                AppendSplice::AppliedConflict(previous)
            } else {
                AppendSplice::ProbeConflict(previous)
            });
        }
    }

    for (offset, entry) in request.entries.iter().enumerate() {
        let id = entry.log_id;
        if let Some(bytes) = log_bytes(tx, id.index)? {
            if database::decode::<Entry>(&bytes)?.log_id == id {
                if bytes != database::encode(entry)? {
                    return Ok(AppendSplice::AppliedConflict(id));
                }
                continue;
            }
        }
        if immutable.is_some_and(|index| id.index <= index) {
            return Ok(AppendSplice::AppliedConflict(id));
        }
        return Ok(AppendSplice::Suffix(&request.entries[offset..]));
    }
    Ok(AppendSplice::Suffix(&[]))
}

/// Discard bodies that compaction made unverifiable only when the segment
/// reaches the exact durable purge anchor and can be checked from there.
fn anchor_compacted_prefix(
    tx: &Connection,
    request: &mut AppendEntriesRequest<raft::Types>,
) -> StorageResult<Option<AppendRefusal>> {
    let Some(purged): Option<LogId> = database::raft_state(tx, raft::PURGED)? else {
        return Ok(None);
    };
    if request
        .prev_log_id
        .is_some_and(|previous| previous.index >= purged.index)
    {
        return Ok(None);
    }
    let Some(through) = append_through(request) else {
        return Ok(None);
    };
    if through.index < purged.index {
        return Ok(Some(AppendRefusal::Compacted {
            through,
            anchor: purged,
        }));
    }
    let anchor = request
        .entries
        .iter()
        .position(|entry| entry.log_id.index == purged.index)
        .ok_or(canaveral_domain::StoreError::Corrupt)?;
    if request.entries[anchor].log_id != purged {
        return Ok(Some(AppendRefusal::Conflict(
            request.entries[anchor].log_id,
        )));
    }
    request.prev_log_id = Some(purged);
    request.entries.drain(..=anchor);
    Ok(None)
}

fn append_through(request: &AppendEntriesRequest<raft::Types>) -> Option<LogId> {
    request
        .entries
        .last()
        .map(|entry| entry.log_id)
        .or(request.prev_log_id)
}

fn check_append(
    tx: &Connection,
    gate: &dyn ConsensusGate,
    local: PeerIdentity,
    leader: PeerIdentity,
    request: &mut AppendEntriesRequest<raft::Types>,
    committed: Option<LogId>,
    db: &Database,
) -> StorageResult<Option<AppendRefusal>> {
    let vote = request.vote;
    let current: Option<Vote> = database::raft_state(tx, raft::VOTE)?;
    if current.is_some_and(|current| current > vote) {
        // Raft returns HigherVote before considering the entries.
        return Ok(None);
    }
    if let Some(refusal) = anchor_compacted_prefix(tx, request)? {
        return Ok(Some(refusal));
    }
    let (conflicting_previous, suffix) = match append_splice(tx, request, committed)? {
        AppendSplice::AppliedConflict(id) => return Ok(Some(AppendRefusal::Conflict(id))),
        AppendSplice::ProbeConflict(id) => (Some(id), &[][..]),
        AppendSplice::Suffix(entries) => (None, entries),
    };
    let loss_offset = suffix
        .iter()
        .position(|entry| super::loss_history::classified(gate, entry).is_some());
    if loss_offset.is_some() && db.gate().is_none() {
        return Ok(Some(AppendRefusal::Deferred));
    }
    // Let Raft match the ordinary prefix before it consumes a loss entry.
    // A loss entry then travels alone so its predecessor can apply first.
    let (suffix, limit) = if let Some(offset) = loss_offset {
        let kept = offset.max(1);
        (&suffix[..kept], request.entries.len() - suffix.len() + kept)
    } else {
        (suffix, request.entries.len())
    };
    let entries = gate_entries(suffix);
    let term = vote.leader_id().term;
    if (entries.iter().any(|entry| entry.voter_sets.is_some())
        && super::renewal::roster_pinned(tx)?)
        || gate.check(GateRequest::Append {
            leader,
            term,
            committed_index: request.leader_commit.map(|id| id.index),
            entries: &entries,
        }) == GateDecision::Refuse
    {
        return Ok(Some(AppendRefusal::Deferred));
    }
    if db.gate().is_none() {
        return Ok(None);
    }
    if !admits_leader_vote(tx, gate, local, vote)? {
        return Ok(Some(AppendRefusal::Deferred));
    }
    if let Some(id) = conflicting_previous.or_else(|| suffix.first().map(|entry| entry.log_id)) {
        let tail = raft::durable_tail(tx)?;
        let previous = if tail.is_some_and(|tail| tail.index >= id.index) {
            let previous = match id.index.checked_sub(1) {
                Some(index) => log_at(tx, index)?,
                None => None,
            };
            if !permits(
                tx,
                gate,
                &DurableChange::Truncate {
                    keep: previous.as_ref().map(LogPosition::from_log_id),
                },
            )? {
                return Ok(Some(AppendRefusal::Deferred));
            }
            previous
        } else {
            tail
        };
        if conflicting_previous.is_some() {
            return Ok(None);
        }
        if !super::loss_history::admit(tx, db, gate, previous, suffix, Some(vote))? {
            return Ok(Some(AppendRefusal::Deferred));
        }
        if !permits(
            tx,
            gate,
            &DurableChange::Append {
                local,
                previous: previous.as_ref().map(LogPosition::from_log_id),
                entries: &entries,
            },
        )? {
            return Ok(Some(AppendRefusal::Deferred));
        }
    }
    let allowed = permits(
        tx,
        gate,
        &DurableChange::AppendAcknowledgement {
            leader,
            term,
            through: request.entries[..limit]
                .last()
                .map(|entry| entry.log_id)
                .or(request.prev_log_id)
                .as_ref()
                .map(LogPosition::from_log_id),
        },
    )?;
    if allowed {
        request.entries.truncate(limit);
    }
    Ok((!allowed).then_some(AppendRefusal::Deferred))
}

pub(super) fn admits_snapshot(
    tx: &Connection,
    gate: &dyn super::ConsensusGate,
    local: PeerIdentity,
    vote: Vote,
    through: LogId,
    committed: Option<LogId>,
) -> StorageResult<bool> {
    if super::loss_history::pins_in(tx, 0, through.index)?
        || !admits_leader_vote(tx, gate, local, vote)?
    {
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
