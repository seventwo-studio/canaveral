#![forbid(unsafe_code)]
#![doc = include_str!("../README.md")]

mod database;
mod raft;
mod records;

#[cfg(test)]
mod tests;

use canaveral_domain::{
    read_view, scan_changes, Actor, Applied, Batch, Command, Cursor, ErrorCode, Mutation, Outcome,
    Query, ReadResult, Scope, StorageResult, Store, StoreError, Versioned, View,
};
use database::{Database, OpenMode};
use std::{fmt, path::Path, sync::Arc, time::Duration};
use uuid::Uuid;

const STARTUP_TIMEOUT: Duration = Duration::from_secs(10);

/// IDs to assign to a fresh database and require on reopen. Absent IDs are
/// generated on first open and read from SQLite on subsequent opens.
#[derive(Clone, Copy, Debug, Default)]
pub struct OpenOptions {
    pub installation_id: Option<Uuid>,
    pub node_id: Option<Uuid>,
}

/// The on-disk format this build reads and writes. It changes only when an
/// older build could no longer open the state, independently of the release
/// version, so an installer can refuse an upgrade that would strand state.
pub const STATE_FORMAT_VERSION: u32 = database::SCHEMA_VERSION;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Identity {
    pub installation_id: Uuid,
    pub node_id: Uuid,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct StoreHealth {
    /// Index of the most recently applied Raft entry, including internal entries.
    pub last_applied: Option<u64>,
    pub schema_version: u32,
    pub raft_running: bool,
    /// Length of the database and any WAL and shared-memory sidecars.
    pub size_bytes: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OpenError {
    InUse,
    DatabaseExists,
    MissingDatabase,
    EmptyDatabase,
    ForeignDatabase,
    CorruptDatabase,
    ForeignNode { expected: Uuid, found: Uuid },
    ForeignInstallation { expected: Uuid, found: Uuid },
    NewerSchema { found: u32, supported: u32 },
    UnsupportedRaftFormat { found: u32, supported: u32 },
    InvalidSchema,
    Storage(StoreError),
    RaftStartup,
}

impl fmt::Display for OpenError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InUse => f.write_str("store is already open"),
            Self::DatabaseExists => f.write_str("store database already exists"),
            Self::MissingDatabase => f.write_str("existing store database is missing"),
            Self::EmptyDatabase => f.write_str("existing store database is empty"),
            Self::ForeignDatabase => f.write_str("database is not a Canaveral store"),
            Self::CorruptDatabase => f.write_str("Canaveral store database is corrupt"),
            Self::ForeignNode { expected, found } => {
                write!(f, "store belongs to node {found}, expected {expected}")
            }
            Self::ForeignInstallation { expected, found } => {
                write!(
                    f,
                    "store belongs to installation {found}, expected {expected}"
                )
            }
            Self::NewerSchema { found, supported } => {
                write!(
                    f,
                    "store schema {found} is newer than supported schema {supported}"
                )
            }
            Self::InvalidSchema => f.write_str("invalid Canaveral store schema"),
            Self::UnsupportedRaftFormat { found, supported } => {
                write!(
                    f,
                    "store Raft format {found} is incompatible with supported format {supported}"
                )
            }
            Self::Storage(error) => write!(f, "could not open store: {error:?}"),
            Self::RaftStartup => f.write_str("single-voter Raft did not become ready"),
        }
    }
}

impl std::error::Error for OpenError {}

/// Durable implementation of the phase 0 domain store. Share it through an
/// `Arc` when needed, and drain callers before shutting it down.
pub struct SqliteStore {
    raft: raft::Node,
    database: Database,
    identity: Identity,
}

impl SqliteStore {
    /// Create a new database. Its parent directory must already exist.
    /// Call from a Tokio runtime with time enabled.
    pub async fn create(path: impl AsRef<Path>, options: OpenOptions) -> Result<Self, OpenError> {
        Self::start(path.as_ref(), options, OpenMode::Create).await
    }

    /// Open an existing database. Missing and empty files are refused.
    pub async fn open(path: impl AsRef<Path>, options: OpenOptions) -> Result<Self, OpenError> {
        Self::start(path.as_ref(), options, OpenMode::Existing).await
    }

    async fn start(path: &Path, options: OpenOptions, mode: OpenMode) -> Result<Self, OpenError> {
        let path = path.to_owned();
        let database = tokio::task::spawn_blocking(move || Database::open(path, options, mode))
            .await
            .map_err(|_| OpenError::Storage(StoreError::Unavailable))??;
        let identity = database.identity();
        let backend = raft::Backend(database.clone());
        let raft = raft::Node::new(
            identity.node_id,
            Arc::new(raft::config()),
            raft::NoNetwork,
            backend.clone(),
            backend,
        )
        .await
        .map_err(|_| OpenError::RaftStartup)?;
        let store = Self {
            raft,
            database,
            identity,
        };
        if !matches!(
            tokio::time::timeout(STARTUP_TIMEOUT, store.ready()).await,
            Ok(Ok(()))
        ) {
            let _ = store.shutdown().await;
            return Err(OpenError::RaftStartup);
        }
        Ok(store)
    }

    async fn ready(&self) -> Result<(), OpenError> {
        let startup_error = |_| OpenError::RaftStartup;
        if !self.raft.is_initialized().await.map_err(startup_error)? {
            raft::initialize(&self.raft, self.identity.node_id)
                .await
                .map_err(|_| OpenError::RaftStartup)?;
        }
        self.raft
            .wait(None)
            .current_leader(self.identity.node_id, "single voter ready")
            .await
            .map_err(|_| OpenError::RaftStartup)?;
        self.raft
            .wait_for_recovery(None)
            .await
            .map_err(|_| OpenError::RaftStartup)?;
        self.barrier().await.map_err(OpenError::Storage)
    }

    pub fn identity(&self) -> Identity {
        self.identity
    }

    /// Reports local persistence state. This is diagnostic and takes no Raft barrier.
    pub async fn health(&self) -> StorageResult<StoreHealth> {
        let (last_applied, schema_version, size_bytes) = self.database.health().await?;
        Ok(StoreHealth {
            last_applied,
            schema_version,
            raft_running: raft::running(&self.raft),
            size_bytes,
        })
    }

    /// Stop Raft, then close SQLite and release ownership of the file.
    pub async fn shutdown(self) -> StorageResult<()> {
        let result = self.raft.try_shutdown().await;
        self.database.close().await?;
        result.map_err(|_| StoreError::Unavailable)
    }

    async fn barrier(&self) -> StorageResult<()> {
        self.raft
            .ensure_linearizable(openraft::ReadPolicy::ReadIndex)
            .await
            .map(|_| ())
            .map_err(|_| StoreError::Unavailable)
    }
}

impl Store for SqliteStore {
    async fn propose(&self, command: Command) -> StorageResult<Outcome> {
        if !matches_identity(&command, self.identity) {
            return Ok(Applied::Rejected(ErrorCode::InvalidRequest).into());
        }
        self.raft
            .client_write(raft::Prepared(command))
            .await
            .map_err(|_| StoreError::Unavailable)?
            .data
            .ok_or(StoreError::Corrupt)
    }

    async fn read(&self, query: Query) -> ReadResult<Versioned<View>> {
        self.barrier().await?;
        self.database
            .snapshot(move |rows| read_view(rows, query))
            .await
    }

    async fn changes(&self, scope: Scope, cursor: Cursor) -> ReadResult<Batch> {
        self.barrier().await?;
        self.database
            .snapshot(move |rows| scan_changes(rows, scope, cursor))
            .await
    }
}

fn matches_identity(Command::V1(command): &Command, identity: Identity) -> bool {
    match (command.actor, &command.mutation) {
        (
            Actor::Internal,
            Mutation::Initialise {
                installation_id,
                node_id,
                ..
            },
        ) => *installation_id == identity.installation_id && *node_id == identity.node_id,
        _ => true,
    }
}
