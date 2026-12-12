#![forbid(unsafe_code)]
#![doc = include_str!("../README.md")]

mod database;
mod format;
mod raft;
mod records;
pub mod replication;
mod snapshot;

#[cfg(test)]
mod tests;

use canaveral_domain::{
    read_view, scan_changes, Actor, Applied, Batch, Command, Cursor, ErrorCode, Mutation, Outcome,
    Query, QueryKind, ReadResult, Scope, StorageResult, Store, StoreError, Versioned, View,
};
use database::{Database, OpenMode};
use std::{fmt, path::Path, sync::Arc, time::Duration};
use uuid::Uuid;

const STARTUP_TIMEOUT: Duration = Duration::from_secs(10);

/// The store did not become ready within `STARTUP_TIMEOUT`.
pub const STARTUP_TIMED_OUT: &str = "raft_store_startup_timed_out";
/// The store's startup checks refused before `STARTUP_TIMEOUT`.
pub const STARTUP_REFUSED: &str = "raft_store_startup_refused";
/// Something still held the replication lane, and through it the Raft
/// handle, when `shutdown` returned.
pub const TASK_OUTLIVED_SHUTDOWN: &str = "raft_store_task_outlived_shutdown";

/// What still holds the replication lane once the store has let go of it.
fn lane_holders(lane: Option<std::sync::Weak<replication::Replication>>) -> Option<usize> {
    lane.map(|lane| lane.strong_count())
        .filter(|holders| *holders > 0)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Startup {
    Ready,
    Refused,
    TimedOut,
}

/// Why the store most likely answered `Unavailable` just now, read from its
/// state at the time of asking. Diagnostic only: nothing decides on it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum UnavailableCause {
    /// A consensus gate refused at persistence; Raft is stopping.
    GateFault,
    /// Raft is not running.
    RaftStopped,
    /// The SQLite writer has been held for at least a second, now or within
    /// the last five seconds.
    WriterBusy,
    /// Raft knows no leader.
    NoLeader,
    /// None of the above holds.
    Unclassified,
}

impl UnavailableCause {
    pub fn name(self) -> &'static str {
        match self {
            Self::GateFault => "gate_fault",
            Self::RaftStopped => "raft_stopped",
            Self::WriterBusy => "writer_busy",
            Self::NoLeader => "no_leader",
            Self::Unclassified => "unclassified",
        }
    }
}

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

#[derive(Clone, Debug, Eq, PartialEq)]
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
    /// A replicated store's membership transition whose final configuration
    /// has not committed, from this replica's Raft state.
    pub pending_transition: Option<replication::PendingTransition>,
    pub peer_progress: std::collections::BTreeMap<Uuid, replication::PeerProgress>,
    pub loss_retention: Option<replication::LossRetentionHealth>,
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
    OrphanedRecoveryFiles,
    MissingDatabase,
    EmptyDatabase,
    BootstrapPending,
    /// A database can only start in the mode in which it was provisioned.
    StoreModeMismatch,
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
            Self::OrphanedRecoveryFiles => {
                f.write_str("database recovery files exist without the store ownership lock")
            }
            Self::MissingDatabase => f.write_str("existing store database is missing"),
            Self::EmptyDatabase => f.write_str("existing store database is empty"),
            Self::StoreModeMismatch => {
                f.write_str("store replication mode does not match local provisioning")
            }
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
    replication_workers: Option<replication::Workers>,
    replication: Option<Arc<replication::Replication>>,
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
        Self::start(
            path.as_ref(),
            OpenMode::Bootstrap(options),
            compaction,
            None,
        )
        .await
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
            None,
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
            None,
        )
        .await
    }

    /// Bootstrap the first voter with an explicitly provisioned transport.
    pub async fn create_replicated(
        path: impl AsRef<Path>,
        options: impl Into<StartupOptions<OpenOptions>>,
        replication: replication::ReplicationOptions,
    ) -> Result<Self, OpenError> {
        let mut options = options.into();
        let identity = replication.transport.identity();
        if identity.epoch != initial_epoch()
            || options
                .identity
                .installation_id
                .is_some_and(|id| id != identity.installation_id)
            || options
                .identity
                .node_id
                .is_some_and(|id| id != identity.node_id)
        {
            return Err(OpenError::RaftStartup);
        }
        options.identity.installation_id = Some(identity.installation_id);
        options.identity.node_id = Some(identity.node_id);
        Self::start(
            path.as_ref(),
            OpenMode::Bootstrap(options.identity),
            options.compaction,
            Some(replication),
        )
        .await
    }

    /// Reopen a replicated store with the same durable identity.
    pub async fn open_replicated(
        path: impl AsRef<Path>,
        options: impl Into<StartupOptions<OpenIdentity>>,
        replication: replication::ReplicationOptions,
    ) -> Result<Self, OpenError> {
        let options = options.into();
        Self::start(
            path.as_ref(),
            OpenMode::Existing(options.identity),
            options.compaction,
            Some(replication),
        )
        .await
    }

    /// Start a learner without creating a Raft group.
    pub async fn create_replicated_learner(
        path: impl AsRef<Path>,
        options: impl Into<StartupOptions<StoreMarker>>,
        replication: replication::ReplicationOptions,
    ) -> Result<Self, OpenError> {
        if replication.seed_peers.is_empty() {
            return Err(OpenError::RaftStartup);
        }
        let options = options.into();
        Self::start(
            path.as_ref(),
            OpenMode::EmptyMember(options.identity),
            options.compaction,
            Some(replication),
        )
        .await
    }

    fn start(
        path: &Path,
        mode: OpenMode,
        compaction: CompactionOptions,
        replication: Option<replication::ReplicationOptions>,
    ) -> replication::Task<'_, Result<Self, OpenError>> {
        // Keep Raft's transport startup out of the caller's async state layout.
        Box::pin(async move {
            let mut config = raft::config(compaction);
            if replication.is_some() {
                config.enable_tick = false;
                config.enable_elect = false;
                config.enable_leader_restore = Some(false);
                config.max_payload_entries = replication::MAX_APPEND_ENTRIES as u64;
                config.install_snapshot_timeout = 180_000;
            }
            let config = config.validate().map_err(|_| OpenError::RaftStartup)?;
            let path = path.to_owned();
            let replicated = replication.is_some();
            let database =
                tokio::task::spawn_blocking(move || Database::open(path, mode, replicated))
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
            if let Some(options) = &replication {
                if let Some(effect) = &options.membership_domain_effect {
                    database.set_membership_domain_effect(Arc::clone(effect));
                }
                database
                    .set_trust_transport(Arc::clone(&options.transport))
                    .await
                    .map_err(OpenError::Storage)?;
            }
            let replication = replication
                .map(|options| replication::Replication::new(database.clone(), options))
                .transpose()
                .map_err(|_| OpenError::RaftStartup)?;
            replication::renewal::startup(&database)
                .await
                .map_err(OpenError::Storage)?;
            let backend = raft::Backend(database.clone());
            let raft = raft::Node::new(
                marker.node_id,
                Arc::new(config),
                replication::Network(replication.clone()),
                backend.clone(),
                backend,
            )
            .await
            .map_err(|_| OpenError::RaftStartup)?;
            let replication_workers = replication.as_ref().map(|lane| lane.start(raft.clone()));
            let mut store = Self {
                compaction: None,
                raft,
                database,
                marker,
                replication,
                replication_workers,
            };
            let startup = if let Some(lane) = &store.replication {
                replication::startup(lane, store.ready(mode)).await
            } else {
                match tokio::time::timeout(STARTUP_TIMEOUT, store.ready(mode)).await {
                    Ok(Ok(())) => Startup::Ready,
                    Ok(Err(_)) => Startup::Refused,
                    Err(_) => Startup::TimedOut,
                }
            };
            if startup != Startup::Ready {
                let condition = if startup == Startup::TimedOut {
                    STARTUP_TIMED_OUT
                } else {
                    STARTUP_REFUSED
                };
                tracing::warn!(
                    condition,
                    limit_ms = STARTUP_TIMEOUT.as_millis() as u64,
                    "Raft store did not start"
                );
                let _ = store.shutdown().await;
                return Err(OpenError::RaftStartup);
            }
            store.compaction = Some(raft::SizeMonitor::start(
                &store.raft,
                &store.database,
                compaction.bytes,
                store.replication.as_ref().map(|lane| lane.clock_source()),
            ));
            Ok(store)
        })
    }

    async fn ready(&self, mode: OpenMode) -> Result<(), OpenError> {
        if let Some(lane) = &self.replication {
            lane.verify_local_incarnation()
                .await
                .map_err(|_| OpenError::RaftStartup)?;
        }
        if matches!(mode, OpenMode::Bootstrap(_))
            && !self
                .raft
                .is_initialized()
                .await
                .map_err(|_| OpenError::RaftStartup)?
        {
            let member = if let Some(lane) = &self.replication {
                let member = lane.bootstrap_member();
                let voters = raft::Voters::new(
                    vec![std::collections::BTreeSet::from([self.marker.node_id])],
                    std::collections::BTreeMap::from([(self.marker.node_id, member.clone())]),
                )
                .map_err(|_| OpenError::RaftStartup)?;
                lane.check_membership_policy(
                    replication::MembershipStep::Bootstrap,
                    None,
                    Some(&voters),
                    None,
                )
                .map_err(|_| OpenError::RaftStartup)?;
                lane.allow_campaign()
                    .await
                    .map_err(|_| OpenError::RaftStartup)?;
                member
            } else {
                raft::Member::new(self.marker.node_id)
            };
            raft::initialize(&self.raft, member).await?;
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

    /// Confirm bootstrap is still the sole committed voter with no learner or joint change.
    pub async fn is_sole_voter(&self) -> StorageResult<bool> {
        raft::sole_voter(&self.raft, self.marker.node_id).await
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

    /// The committed control trust view: issuers, leaf pins and endpoints.
    /// It changes only when a membership or control entry applies.
    pub fn applied_trust(&self) -> tokio::sync::watch::Receiver<replication::AppliedTrust> {
        self.database.applied_trust()
    }

    /// Return the receive limits configured for this process.
    pub fn snapshot_limits(&self) -> SnapshotLimits {
        self.database.snapshot_limits()
    }

    /// Change this node's receive limits. Local snapshot builds are unbounded.
    pub fn set_snapshot_limits(&self, limits: SnapshotLimits) {
        self.database.set_snapshot_limits(limits);
    }

    /// Indicates a gate refusal at a persistence boundary in this process.
    pub fn gate_faulted(&self) -> bool {
        self.database.gate_faulted()
    }

    /// Names the most likely reason for an `Unavailable` answer given just
    /// now. Diagnostic only; it takes no lock a write waits on.
    pub fn unavailable_cause(&self) -> UnavailableCause {
        if self.database.gate_faulted() {
            UnavailableCause::GateFault
        } else if !raft::running(&self.raft) {
            UnavailableCause::RaftStopped
        } else if self.database.writer_busy() {
            UnavailableCause::WriterBusy
        } else if !raft::has_leader(&self.raft) {
            UnavailableCause::NoLeader
        } else {
            UnavailableCause::Unclassified
        }
    }

    /// Reports local persistence state. This is diagnostic and takes no Raft barrier.
    pub async fn health(&self) -> StorageResult<StoreHealth> {
        let (last_applied, schema_version, size_bytes, snapshot_size_bytes, snapshot_last_index) =
            self.database.health().await?;
        let snapshot_install_limit_bytes = self.database.snapshot_limits().total_bytes;
        let pending_transition = match &self.replication {
            Some(lane) => replication::timeout(lane, lane.pending_transition())
                .await
                .ok()
                .flatten(),
            None => None,
        };
        let peer_progress = if let Some(lane) = &self.replication {
            match lane.memberships(false).await {
                Ok((committed, effective)) => lane.peer_progress(
                    &lane.config_view(&effective),
                    committed.log_id() != effective.log_id(),
                ),
                Err(_) => Default::default(),
            }
        } else {
            Default::default()
        };
        Ok(StoreHealth {
            loss_retention: self.loss_retention_health().await?,
            peer_progress,
            pending_transition,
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
        let lane = self.replication.as_ref().map(Arc::downgrade);
        if let Some(lane) = &self.replication {
            lane.stop();
        }
        if let Some(workers) = self.replication_workers.take() {
            workers.stop().await;
        }
        self.database.snapshot_build().stop();
        let result = self.raft.try_shutdown().await;
        let closed = self.database.close().await;
        // Only diagnostics follow; the outcome is already decided.
        drop(self.replication.take());
        if let Some(holders) = lane_holders(lane) {
            tracing::warn!(
                condition = TASK_OUTLIVED_SHUTDOWN,
                holders,
                "a task still holds the Raft store's replication lane after shutdown"
            );
        }
        closed?;
        result.map_err(|_| StoreError::Unavailable)
    }

    async fn barrier(&self) -> StorageResult<()> {
        if let Some(lane) = &self.replication {
            return Box::pin(async {
                replication::timeout(lane, lane.require_voter()).await?;
                if !replication::timeout(lane, lane.local_leader()).await? {
                    return lane.forward_read().await;
                }
                replication::timeout(lane, async {
                    lane.allow_local(&[]).await?;
                    self.raft
                        .ensure_linearizable(openraft::ReadPolicy::ReadIndex)
                        .await
                        .map_err(std::io::Error::other)?;
                    lane.require_voter().await
                })
                .await
            })
            .await;
        }
        self.raft
            .ensure_linearizable(openraft::ReadPolicy::ReadIndex)
            .await
            .map(|_| ())
            .map_err(|_| StoreError::Unavailable)
    }
}

impl SqliteStore {
    pub async fn ingress_fence_maintenance_issue(&self) -> StorageResult<Option<u64>> {
        self.database
            .snapshot(|rows| {
                match canaveral_domain::Reader::get(
                    rows,
                    &canaveral_domain::RecordKey::IngressFenceMaintenanceIssue,
                )? {
                    None => Ok(None),
                    Some(canaveral_domain::Record::ExecutionRevision(position)) => {
                        Ok(Some(position))
                    }
                    _ => Err(StoreError::Corrupt),
                }
            })
            .await
    }

    pub async fn ingress_limits(&self) -> StorageResult<canaveral_domain::IngressLimits> {
        self.database
            .snapshot(|rows| canaveral_domain::ingress_limits(rows))
            .await
    }
}

impl Store for SqliteStore {
    /// Replicated time advances only with same-term evidence on a stable
    /// single voter. Ordinary proposals may tick only on a standalone store.
    async fn ephemeral_clock_available(&self) -> StorageResult<bool> {
        if let Some(lane) = &self.replication {
            if self.database.gate().is_none() {
                return Ok(false);
            }
            let Some(applied) = self.read_control_snapshot().await? else {
                return Ok(false);
            };
            let (committed, effective) = lane
                .memberships(true)
                .await
                .map_err(|_| StoreError::Unavailable)?;
            let revision = (*effective.log_id()).map(replication::Revision::from_log_id);
            return Ok(revision == Some(applied.membership)
                && effective.log_id() == committed.log_id()
                && matches!(effective.get_joint_config().as_slice(), [voters] if voters.len() == 1));
        }
        raft::is_only_voter(&self.raft, self.marker.node_id)
            .await
            .map_err(|_| StoreError::Unavailable)
    }

    async fn propose(&self, command: Command) -> StorageResult<Outcome> {
        let local_clock = raft::is_tick(&command)
            && self.replication.is_none()
            && self.ephemeral_clock_available().await?;
        if !local_clock && !matches_identity(&command, self.identity()) {
            return Ok(Applied::Rejected(ErrorCode::InvalidRequest).into());
        }
        if let Some(lane) = &self.replication {
            if !replication::bounded_command(&command) || lane.requires_leader_proof(&command) {
                return Ok(Applied::Rejected(ErrorCode::InvalidRequest).into());
            }
            return Box::pin(async move {
                use replication::ProposalRoute;
                match replication::timeout(lane, lane.proposal_route(&command)).await? {
                    ProposalRoute::Local => {
                        replication::timeout(lane, lane.write_local(command)).await
                    }
                    ProposalRoute::Forward => lane.forward_write(command).await,
                    ProposalRoute::VoterRequired => {
                        Ok(Applied::Rejected(ErrorCode::VoterRequired).into())
                    }
                    ProposalRoute::Refused => Err(StoreError::Unavailable),
                }
            })
            .await;
        }
        self.raft
            .client_write(raft::Prepared::local(command))
            .await
            .map_err(|_| StoreError::Unavailable)?
            .data
            .ok_or(StoreError::Corrupt)
    }

    async fn read(&self, query: Query) -> ReadResult<Versioned<View>> {
        if matches!(query.kind, QueryKind::ServiceEndpoints { .. })
            && !self.ephemeral_clock_available().await?
        {
            return Ok(Err(ErrorCode::ServiceClockUnavailable));
        }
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
        (Actor::Internal, Mutation::RemotePlacement { controller, .. }) => {
            controller.node_id == identity.node_id
        }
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
