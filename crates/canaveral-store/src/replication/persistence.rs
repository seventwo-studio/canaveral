use super::{GateEntry, PeerIdentity};
use crate::{database, raft::LogId};
use rusqlite::Connection;
use std::io;
use uuid::Uuid;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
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
        self.database
            .run(move |handle| {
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
