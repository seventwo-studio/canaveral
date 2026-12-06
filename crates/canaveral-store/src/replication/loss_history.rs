use super::{
    Configuration, ConsensusGate, GateDecision, GateState, LeaderCommandPhase, LogPosition,
};
use crate::{
    database::{decode, encode, sql_error, sql_index},
    raft::{Entry, LogId, Payload, Prepared},
    Database, SqliteStore,
};
use canaveral_domain::{Actor, Command, Fingerprint, StorageResult, StoreError};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Exact identity of a retained Raft entry in this store format.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct EntryIdentity {
    pub position: LogPosition,
    pub digest: Fingerprint,
}

/// Configuration checked against the locally pinned stable roster at append.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AssignedConfiguration {
    pub installation_id: Uuid,
    pub epoch: u64,
    pub entry: EntryIdentity,
    pub predecessor: EntryIdentity,
    pub configuration: Configuration,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct LossSubject {
    pub node_id: Uuid,
    pub incarnation: u64,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct HistoricalLossPin {
    pub subject: LossSubject,
    pub assigned: AssignedConfiguration,
}

fn entry_identity(id: LogId, bytes: &[u8]) -> EntryIdentity {
    EntryIdentity {
        position: LogPosition::from_log_id(&id),
        digest: Fingerprint::of(bytes),
    }
}

/// Run under the guarded SQLite writer for both rollback preflight and append.
/// The enclosing commit controls when the evidence and pin become visible.
pub(crate) fn admit(
    tx: &Connection,
    db: &Database,
    gate: &dyn ConsensusGate,
    previous: Option<LogId>,
    entries: &[Entry],
) -> StorageResult<bool> {
    let mut classified = entries
        .iter()
        .enumerate()
        .filter_map(|(offset, entry)| {
            let (request, phase) = match &entry.payload {
                Payload::Normal(Prepared::LeaderIntent(request)) => {
                    (request, LeaderCommandPhase::Intent)
                }
                Payload::Normal(Prepared::LeaderConfirmation { intent, request }) => (
                    request,
                    LeaderCommandPhase::Confirmation { intent: *intent },
                ),
                _ => return None,
            };
            let subject = gate.loss_subject(request.command())?;
            Some((offset, entry, request, phase, subject))
        })
        .peekable();
    if classified.peek().is_none() {
        return Ok(true);
    }
    if entries.iter().any(|entry| {
        matches!(
            entry.payload,
            Payload::Membership(_)
                | Payload::Control(..)
                | Payload::Normal(
                    Prepared::MembershipIntent(_) | Prepared::WithdrawMembership { .. }
                )
        )
    }) {
        return Ok(false);
    }
    let Some(configuration) = super::renewal::fixed_configuration(tx, db)? else {
        return Ok(false);
    };
    let marker = db.marker();
    for (offset, entry, request, phase, subject) in classified {
        let Command::V2(body) = request.command();
        if body.actor != Actor::Internal
            || subject.node_id.is_nil()
            || subject.incarnation == 0
            || configuration.peers.contains_key(&subject.node_id)
            || configuration.revision != Some(request.authority.membership)
            || !configuration.voter_sets[0].contains(&request.authority.leader.node_id)
            || configuration
                .peers
                .get(&request.authority.leader.node_id)
                .map(|peer| peer.identity)
                != Some(request.authority.leader)
            || request.authority.leader.installation_id != marker.installation_id
            || request.authority.leader.epoch != marker.epoch
            || request.authority.term != entry.log_id.committed_leader_id().term
            || request.authority.leader.node_id != entry.log_id.committed_leader_id().node_id
        {
            return Ok(false);
        }
        let predecessor = if offset == 0 {
            let Some(id) = previous else {
                return Ok(false);
            };
            let Some(bytes) = super::persistence::log_bytes(tx, id.index)? else {
                return Ok(false);
            };
            if decode::<Entry>(&bytes)?.log_id != id {
                return Ok(false);
            }
            entry_identity(id, &bytes)
        } else {
            let prior = &entries[offset - 1];
            entry_identity(prior.log_id, &encode(prior)?)
        };
        if predecessor.position.index.checked_add(1) != Some(entry.log_id.index) {
            return Ok(false);
        }
        let assigned = AssignedConfiguration {
            installation_id: marker.installation_id,
            epoch: marker.epoch,
            entry: entry_identity(entry.log_id, &encode(entry)?),
            predecessor,
            configuration: configuration.clone(),
        };
        if gate
            .authorize_loss_append(
                &assigned,
                phase,
                subject,
                request.command(),
                &mut GateState::new(tx),
            )
            .map_err(|_| StoreError::Unavailable)?
            != GateDecision::Allow
        {
            return Ok(false);
        }
        let position = sql_index(entry.log_id.index)?;
        tx.execute(
            "INSERT INTO loss_positions VALUES (?1, ?2) ON CONFLICT(position) DO UPDATE SET evidence = excluded.evidence",
            params![position, encode(&assigned)?],
        ).map_err(sql_error)?;
        if matches!(phase, LeaderCommandPhase::Confirmation { .. })
            && configuration.voter_sets[0].contains(&marker.node_id)
        {
            let digest = assigned.entry.digest.into_bytes();
            let pin = HistoricalLossPin { subject, assigned };
            tx.execute(
                "INSERT INTO loss_pins VALUES (?1, ?2, ?3) ON CONFLICT DO NOTHING",
                params![position, digest.as_slice(), encode(&pin)?],
            )
            .map_err(sql_error)?;
        }
    }
    Ok(true)
}

pub(crate) fn truncate_evidence(tx: &Connection, keep: Option<u64>) -> StorageResult<()> {
    match keep {
        Some(keep) => tx.execute(
            "DELETE FROM loss_positions WHERE position > ?1",
            [sql_index(keep)?],
        ),
        None => tx.execute("DELETE FROM loss_positions", []),
    }
    .map_err(sql_error)?;
    Ok(())
}

pub(crate) fn discard_evidence(tx: &Connection, through: u64) -> StorageResult<()> {
    tx.execute(
        "DELETE FROM loss_positions WHERE position <= ?1",
        [sql_index(through)?],
    )
    .map_err(sql_error)?;
    Ok(())
}

pub(crate) fn pins_in(tx: &Connection, first: u64, last: u64) -> StorageResult<bool> {
    tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM loss_pins WHERE position BETWEEN ?1 AND ?2)",
        [sql_index(first)?, sql_index(last)?],
        |row| row.get(0),
    )
    .map_err(sql_error)
}

/// Only contiguous committed local apply resolves a slot, including conflicts.
pub(crate) fn resolve(tx: &Connection, position: u64) -> StorageResult<()> {
    tx.execute(
        "DELETE FROM loss_pins WHERE position = ?1",
        [sql_index(position)?],
    )
    .map_err(sql_error)?;
    Ok(())
}

impl SqliteStore {
    /// Recover local append evidence by exact identity. Overwritten, compacted
    /// and snapshot-only positions return None. This read confers no authority.
    pub async fn assigned_configuration(
        &self,
        entry: EntryIdentity,
    ) -> StorageResult<Option<AssignedConfiguration>> {
        self.database
            .run(move |handle| {
                let bytes: Option<Vec<u8>> = handle
                    .connection
                    .query_row(
                        "SELECT evidence FROM loss_positions WHERE position = ?1",
                        [sql_index(entry.position.index)?],
                        |row| row.get(0),
                    )
                    .optional()
                    .map_err(sql_error)?;
                let evidence = bytes
                    .as_deref()
                    .map(decode::<AssignedConfiguration>)
                    .transpose()?;
                Ok(evidence.filter(|evidence| evidence.entry == entry))
            })
            .await
    }

    /// Read this replica's unresolved historical loss pins at an index.
    /// A suffix overwrite can leave more than one historical entry here.
    pub async fn historical_loss_pins(&self, index: u64) -> StorageResult<Vec<HistoricalLossPin>> {
        self.database
            .run(move |handle| {
                let mut query = handle
                    .connection
                    .prepare("SELECT evidence FROM loss_pins WHERE position = ?1 ORDER BY digest")
                    .map_err(sql_error)?;
                let rows = query
                    .query_map([sql_index(index)?], |row| row.get::<_, Vec<u8>>(0))
                    .map_err(sql_error)?;
                rows.map(|row| decode(&row.map_err(sql_error)?)).collect()
            })
            .await
    }
}
