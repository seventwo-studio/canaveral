#![forbid(unsafe_code)]
#![doc = include_str!("../README.md")]

mod database;
mod raft;
mod records;
mod snapshot;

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
/// generated on creation and read from SQLite on subsequent opens.
#[derive(Clone, Copy, Debug, Default)]
pub struct OpenOptions {
    pub installation_id: Option<Uuid>,
    pub node_id: Option<Uuid>,
}

/// The on-disk format this build reads and writes. It changes only when an
/// older build could no longer open the state, independently of the release
/// version, so an installer can refuse an upgrade that would strand state.
pub const STATE_FORMAT_VERSION: u32 = database::SCHEMA_VERSION;

/// The Raft log entry encoding this build reads and writes. An installer
/// gates upgrades on it together with the schema and snapshot formats.
pub const RAFT_FORMAT_VERSION: u32 = database::RAFT_FORMAT;

/// The snapshot stream format this build reads and writes.
pub const SNAPSHOT_FORMAT: &str = snapshot::FORMAT;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Identity {
    pub installation_id: Uuid,
    pub node_id: Uuid,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct StoreMarker {
    pub installation_id: Uuid,
    pub node_id: Uuid,
    #[serde(default = "initial_epoch")]
    pub epoch: u64,
}

const fn initial_epoch() -> u64 {
    1
}

/// Identity expected when reopening a store. Phase 0 callers can pass
/// `OpenOptions` and check against the initial epoch.
#[derive(Clone, Copy, Debug)]
pub enum OpenIdentity {
    InitialEpoch(OpenOptions),
    Marker(StoreMarker),
}

impl From<OpenOptions> for OpenIdentity {
    fn from(options: OpenOptions) -> Self {
        Self::InitialEpoch(options)
    }
}

impl From<StoreMarker> for OpenIdentity {
    fn from(identity: StoreMarker) -> Self {
        Self::Marker(identity)
    }
}

#[derive(Clone, Copy, Debug)]
pub struct CompactionOptions {
    /// Applied entries since the last snapshot. `None` turns off this trigger.
    pub entries: Option<u64>,
    /// Encoded applied log bytes since the last snapshot. `None` turns off this trigger.
    pub bytes: Option<u64>,
    /// Keep this many entries already covered by a snapshot available for catch-up.
    pub retained_entries: u64,
}

impl Default for CompactionOptions {
    fn default() -> Self {
        Self {
            entries: Some(16_384),
            bytes: Some(64 * 1024 * 1024),
            retained_entries: 1024,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct StartupOptions<T> {
    pub identity: T,
    pub compaction: CompactionOptions,
}

impl<T> From<T> for StartupOptions<T> {
    fn from(identity: T) -> Self {
        Self {
            identity,
            compaction: CompactionOptions::default(),
        }
    }
}

impl From<OpenOptions> for StartupOptions<OpenIdentity> {
    fn from(identity: OpenOptions) -> Self {
        OpenIdentity::from(identity).into()
    }
}

impl From<StoreMarker> for StartupOptions<OpenIdentity> {
    fn from(identity: StoreMarker) -> Self {
        OpenIdentity::from(identity).into()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct StoreHealth {
    /// Index of the most recently applied Raft entry, including internal entries.
    pub last_applied: Option<u64>,
    pub schema_version: u32,
    pub raft_running: bool,
    /// Length of the database and any WAL and shared-memory sidecars.
    pub size_bytes: u64,
    pub snapshot_size_bytes: Option<u64>,
    pub snapshot_install_limit_bytes: u64,
    pub snapshot_approaching_limit: bool,
    /// Consecutive failures of the optional local builder in this process.
    pub snapshot_build_failures: u32,
    /// Last log index covered by the latest durable snapshot.
    pub snapshot_last_index: Option<u64>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SnapshotLimits {
    pub total_bytes: u64,
    pub frame_bytes: u64,
}

impl Default for SnapshotLimits {
    fn default() -> Self {
        Self {
            total_bytes: snapshot::MAX_BYTES,
            frame_bytes: snapshot::MAX_FRAME,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OpenError {
    InUse,
    DatabaseExists,
    NonEmptyDirectory,
    MissingDatabase,
    EmptyDatabase,
    BootstrapPending,
    ForeignDatabase,
    CorruptDatabase,
    ForeignNode {
        expected: Uuid,
        found: Uuid,
    },
    ForeignInstallation {
        expected: Uuid,
        found: Uuid,
    },
    ForeignEpoch {
        expected: u64,
        found: u64,
    },
    NewerSchema {
        found: u32,
        supported: u32,
    },
    UnsupportedRaftFormat {
        found_schema: u32,
        expected_schema: u32,
        found_format: u32,
        expected_format: u32,
    },
    InvalidSchema,
    Storage(StoreError),
    RaftStartup,
}

impl fmt::Display for OpenError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InUse => f.write_str("store is already open"),
            Self::DatabaseExists => f.write_str("store database already exists"),
            Self::NonEmptyDirectory => f.write_str("new store requires an empty directory"),
            Self::MissingDatabase => f.write_str("existing store database is missing"),
            Self::EmptyDatabase => f.write_str("existing store database is empty"),
            Self::BootstrapPending => f.write_str("store bootstrap is pending; resume with create"),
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
            Self::ForeignEpoch { expected, found } => {
                write!(f, "store belongs to epoch {found}, expected {expected}")
            }
            Self::NewerSchema { found, supported } => {
                write!(
                    f,
                    "store schema {found} is newer than supported schema {supported}"
                )
            }
            Self::InvalidSchema => f.write_str("invalid Canaveral store schema"),
            Self::UnsupportedRaftFormat {
                found_schema,
                expected_schema,
                found_format,
                expected_format,
            } => {
                write!(
                    f,
                    "store has schema {found_schema} and Raft format {found_format}, expected schema {expected_schema} and Raft format {expected_format}. Recreate the store in a fresh state directory."
                )
            }
            Self::Storage(error) => write!(f, "could not open store: {error:?}"),
            Self::RaftStartup => f.write_str("Raft store could not start"),
        }
    }
}

impl std::error::Error for OpenError {}

/// Durable implementation of the phase 0 domain store. Share it through an
/// `Arc` when needed, and drain callers before shutting it down.
pub struct SqliteStore {
    compaction: Option<raft::SizeMonitor>,
    raft: raft::Node,
    database: Database,
    marker: StoreMarker,
}

impl SqliteStore {
    /// Create a new database. Its parent directory must already exist.
    /// Call from a Tokio runtime with time enabled.
    pub async fn create(
        path: impl AsRef<Path>,
        options: impl Into<StartupOptions<OpenOptions>>,
    ) -> Result<Self, OpenError> {
        let StartupOptions {
            identity: options,
            compaction,
        } = options.into();
        Self::start(path.as_ref(), OpenMode::Bootstrap(options), compaction).await
    }

    /// Open an existing database. Missing and empty files are refused.
    pub async fn open(
        path: impl AsRef<Path>,
        options: impl Into<StartupOptions<OpenIdentity>>,
    ) -> Result<Self, OpenError> {
        let options = options.into();
        Self::start(
            path.as_ref(),
            OpenMode::Existing(options.identity),
            options.compaction,
        )
        .await
    }

    /// Create a member with no Raft log or domain state, ready for replication.
    pub async fn create_empty_member(
        path: impl AsRef<Path>,
        options: impl Into<StartupOptions<StoreMarker>>,
    ) -> Result<Self, OpenError> {
        let options = options.into();
        Self::start(
            path.as_ref(),
            OpenMode::EmptyMember(options.identity),
            options.compaction,
        )
        .await
    }

    async fn start(
        path: &Path,
        mode: OpenMode,
        compaction: CompactionOptions,
    ) -> Result<Self, OpenError> {
        let config = raft::config(compaction)
            .validate()
            .map_err(|_| OpenError::RaftStartup)?;
        let path = path.to_owned();
        let database = tokio::task::spawn_blocking(move || Database::open(path, mode))
            .await
            .map_err(|_| OpenError::Storage(StoreError::Unavailable))??;
        #[cfg(feature = "test-bootstrap-crash")]
        if matches!(mode, OpenMode::Bootstrap(_))
            && std::env::var_os("CANAVERAL_TEST_PARK_BOOTSTRAP").is_some()
        {
            eprintln!("test fixture parked after durable store identity");
            std::future::pending::<()>().await;
        }
        let marker = database.marker();
        let backend = raft::Backend(database.clone());
        let raft = raft::Node::new(
            marker.node_id,
            Arc::new(config),
            raft::NoNetwork,
            backend.clone(),
            backend,
        )
        .await
        .map_err(|_| OpenError::RaftStartup)?;
        let mut store = Self {
            compaction: None,
            raft,
            database,
            marker,
        };
        if !matches!(
            tokio::time::timeout(STARTUP_TIMEOUT, store.ready(mode)).await,
            Ok(Ok(()))
        ) {
            let _ = store.shutdown().await;
            return Err(OpenError::RaftStartup);
        }
        store.compaction = Some(raft::SizeMonitor::start(
            &store.raft,
            &store.database,
            compaction.bytes,
        ));
        Ok(store)
    }

    async fn ready(&self, mode: OpenMode) -> Result<(), OpenError> {
        if matches!(mode, OpenMode::Bootstrap(_))
            && !self
                .raft
                .is_initialized()
                .await
                .map_err(|_| OpenError::RaftStartup)?
        {
            raft::initialize(&self.raft, self.marker.node_id)
                .await
                .map_err(|_| OpenError::RaftStartup)?;
        }
        if !matches!(mode, OpenMode::Bootstrap(_))
            && !raft::is_only_voter(&self.raft, self.marker.node_id).await?
        {
            return Ok(());
        }
        self.raft
            .wait(None)
            .current_leader(self.marker.node_id, "single voter ready")
            .await
            .map_err(|_| OpenError::RaftStartup)?;
        self.raft
            .wait_for_recovery(None)
            .await
            .map_err(|_| OpenError::RaftStartup)?;
        self.barrier().await.map_err(OpenError::Storage)
    }

    pub fn identity(&self) -> Identity {
        Identity {
            installation_id: self.marker.installation_id,
            node_id: self.marker.node_id,
        }
    }

    pub fn marker(&self) -> StoreMarker {
        self.marker
    }

    /// Return the receive limits configured for this process.
    pub fn snapshot_limits(&self) -> SnapshotLimits {
        self.database.snapshot_limits()
    }

    /// Change this node's receive limits. Local snapshot builds are unbounded.
    pub fn set_snapshot_limits(&self, limits: SnapshotLimits) {
        self.database.set_snapshot_limits(limits);
    }

    /// Reports local persistence state. This is diagnostic and takes no Raft barrier.
    pub async fn health(&self) -> StorageResult<StoreHealth> {
        let (last_applied, schema_version, size_bytes, snapshot_size_bytes, snapshot_last_index) =
            self.database.health().await?;
        let snapshot_install_limit_bytes = self.database.snapshot_limits().total_bytes;
        Ok(StoreHealth {
            last_applied,
            schema_version,
            raft_running: raft::running(&self.raft),
            size_bytes,
            snapshot_size_bytes,
            snapshot_last_index,
            snapshot_build_failures: self.database.snapshot_build().consecutive_failures(),
            snapshot_install_limit_bytes,
            snapshot_approaching_limit: snapshot_size_bytes.is_some_and(|size| {
                size >= snapshot_install_limit_bytes - snapshot_install_limit_bytes / 5
            }),
        })
    }

    /// Stop Raft, then close SQLite and release ownership of the file.
    pub async fn shutdown(mut self) -> StorageResult<()> {
        drop(self.compaction.take());
        self.database.snapshot_build().stop();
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
    async fn ephemeral_clock_available(&self) -> StorageResult<bool> {
        raft::is_only_voter(&self.raft, self.marker.node_id)
            .await
            .map_err(|_| StoreError::Unavailable)
    }

    async fn propose(&self, command: Command) -> StorageResult<Outcome> {
        // Clock advancement currently has no authenticated proposer and
        // accepting term in the replicated command. Only the single-voter
        // store may submit an internal tick, directly to its local Raft.
        let internal_tick = matches!(&command, Command::V2(command) if command.actor == Actor::Internal
                && matches!(command.mutation, Mutation::AdvanceClock { .. }));
        let local_clock = internal_tick && self.ephemeral_clock_available().await?;
        if !local_clock && !matches_identity(&command, self.identity()) {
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

fn matches_identity(Command::V2(command): &Command, identity: Identity) -> bool {
    match (command.actor, &command.mutation) {
        // Forwarded proposals use the same identity check.
        (_, Mutation::AdvanceClock { .. }) => false,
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
