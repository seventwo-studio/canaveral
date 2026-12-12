use crate::{
    records::Rows, snapshot, OpenError, OpenIdentity, OpenOptions, SnapshotLimits, StoreMarker,
};
use canaveral_domain::{Reader, Record, RecordKey, Resource, StorageResult, StoreError, Subject};
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde::{de::DeserializeOwned, Serialize};
use std::{
    ffi::OsString,
    fs::{self, File, TryLockError},
    io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, PoisonError},
};
use uuid::Uuid;

const APPLICATION_ID: u32 = 0x434e5653; // CNVS
pub(crate) use crate::format::{RAFT_FORMAT, SCHEMA_VERSION};

#[derive(Clone, Copy)]
pub(crate) enum OpenMode {
    Bootstrap(OpenOptions),
    EmptyMember(StoreMarker),
    Existing(OpenIdentity),
}

#[derive(Clone)]
pub(crate) struct Database {
    identity: StoreMarker,
    path: Arc<PathBuf>,
    connections: Arc<Connections>,
}

struct Connections {
    // Drop the reader before the writer and its ownership lock.
    reader: Mutex<Option<Connection>>,
    snapshot_reader: Mutex<Option<Connection>>,
    writer: Mutex<Option<Handle>>,
    loss_retention_limits: Mutex<crate::replication::LossRetentionLimits>,
    snapshot_limits: Mutex<SnapshotLimits>,
    snapshot_build: snapshot::BuildQueue,
    gate: std::sync::OnceLock<(
        crate::replication::PeerIdentity,
        Arc<dyn crate::replication::ConsensusGate>,
    )>,
    vote_context:
        Mutex<std::collections::VecDeque<(crate::raft::Vote, Option<crate::raft::LogId>)>>,
    trust_transport: std::sync::OnceLock<std::sync::Weak<dyn crate::replication::Transport>>,
    membership_domain_effect:
        std::sync::OnceLock<Arc<dyn crate::replication::MembershipDomainEffect>>,
    trust: tokio::sync::watch::Sender<crate::replication::AppliedTrust>,
    gate_fault: std::sync::atomic::AtomicBool,
    writer_holds: WriterHolds,
    renewal_commit_pending: std::sync::atomic::AtomicBool,
    loss_commit_pending: std::sync::atomic::AtomicBool,
    loss_prefix_held: tokio::sync::watch::Sender<bool>,
    append_flushed: tokio::sync::watch::Sender<Option<crate::raft::LogId>>,
    #[cfg(test)]
    size_probe_failures: std::sync::atomic::AtomicUsize,
    #[cfg(test)]
    size_probe_held: std::sync::atomic::AtomicBool,
    /// Milliseconds by which apply holds the replies of membership entries.
    #[cfg(test)]
    membership_reply_delay: std::sync::atomic::AtomicU64,
}

/// A writer hold at least this long counts as a busy writer.
pub(crate) const WRITER_BUSY: std::time::Duration = std::time::Duration::from_secs(1);
/// A busy hold is still named this long after it ends.
pub(crate) const WRITER_BUSY_RECENT: std::time::Duration = std::time::Duration::from_secs(5);

/// Times writer holds for diagnostics only; nothing waits on them.
pub(crate) struct WriterHolds {
    base: std::time::Instant,
    // Milliseconds since `base` plus one; zero when not held or never.
    since: std::sync::atomic::AtomicU64,
    slow_end: std::sync::atomic::AtomicU64,
}

impl WriterHolds {
    pub(crate) fn new() -> Self {
        Self {
            base: std::time::Instant::now(),
            since: Default::default(),
            slow_end: Default::default(),
        }
    }

    fn now(&self) -> u64 {
        u64::try_from(self.base.elapsed().as_millis())
            .unwrap_or(u64::MAX - 1)
            .saturating_add(1)
    }

    pub(crate) fn hold(&self) -> WriterHold<'_> {
        self.since
            .store(self.now(), std::sync::atomic::Ordering::Release);
        WriterHold(self)
    }

    pub(crate) fn busy(&self) -> bool {
        self.busy_at(self.now())
    }

    fn busy_at(&self, now: u64) -> bool {
        use std::sync::atomic::Ordering::Acquire;
        let busy = WRITER_BUSY.as_millis() as u64;
        let recent = WRITER_BUSY_RECENT.as_millis() as u64;
        let since = self.since.load(Acquire);
        let slow_end = self.slow_end.load(Acquire);
        (since != 0 && now.saturating_sub(since) >= busy)
            || (slow_end != 0 && now.saturating_sub(slow_end) < recent)
    }

    fn release(&self, now: u64) {
        use std::sync::atomic::Ordering::{AcqRel, Release};
        let since = self.since.swap(0, AcqRel);
        if since != 0 && now.saturating_sub(since) >= WRITER_BUSY.as_millis() as u64 {
            self.slow_end.store(now, Release);
        }
    }
}

pub(crate) struct WriterHold<'a>(&'a WriterHolds);

impl Drop for WriterHold<'_> {
    fn drop(&mut self) {
        self.0.release(self.0.now());
    }
}

pub(crate) struct Handle {
    pub(crate) connection: Connection,
    // Struct field drop order closes SQLite before releasing the file lock.
    lock: StoreLock,
    path: PathBuf,
    #[cfg(test)]
    pub(crate) fault: Option<crate::tests::Fault>,
}

#[cfg(test)]
impl Handle {
    pub(crate) fn duplicate_lock(&self) -> std::io::Result<File> {
        self.lock.0.as_ref().unwrap().try_clone()
    }
}

struct StoreLock(Option<File>);

impl StoreLock {
    fn release(&mut self) -> StorageResult<()> {
        if let Some(file) = self.0.take() {
            // A fork can retain an inherited descriptor until exec even with
            // CLOEXEC. Closing only our descriptor would leave its flock held.
            file.unlock().map_err(|_| StoreError::Unavailable)?;
        }
        Ok(())
    }
}

impl Drop for StoreLock {
    fn drop(&mut self) {
        let _ = self.release();
    }
}

pub(crate) fn sql_error(error: rusqlite::Error) -> StoreError {
    use rusqlite::{Error, ErrorCode};
    match error {
        Error::SqliteFailure(code, _) => match code.code {
            ErrorCode::DatabaseCorrupt | ErrorCode::NotADatabase => StoreError::Corrupt,
            _ => StoreError::Unavailable,
        },
        _ => StoreError::Corrupt,
    }
}

pub(crate) fn encode<T: Serialize>(value: &T) -> StorageResult<Vec<u8>> {
    serde_json::to_vec(value).map_err(|_| StoreError::Corrupt)
}

pub(crate) fn decode<T: DeserializeOwned>(data: &[u8]) -> StorageResult<T> {
    serde_json::from_slice(data).map_err(|_| StoreError::Corrupt)
}

impl Database {
    pub(crate) fn open(path: PathBuf, mode: OpenMode, replicated: bool) -> Result<Self, OpenError> {
        let path = match fs::canonicalize(&path) {
            Ok(path) => path,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                if matches!(mode, OpenMode::Existing(_)) {
                    return Err(OpenError::MissingDatabase);
                }
                let name = path.file_name().ok_or_else(unavailable)?;
                let parent = path.parent().filter(|dir| !dir.as_os_str().is_empty());
                fs::canonicalize(parent.unwrap_or_else(|| Path::new(".")))
                    .map_err(|_| unavailable())?
                    .join(name)
            }
            Err(_) => return Err(unavailable()),
        };
        let mut file_options = fs::OpenOptions::new();
        file_options
            .read(true)
            .write(true)
            .create(true)
            .truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            file_options.mode(0o600);
        }
        // SQLite can use flock internally on macOS, so lock a separate file.
        let lock_path = sidecar(&path, "-lock");
        // Inspect the checkpointed identity before creating a lock sidecar.
        // Recovery SQLite opens must hold the ownership lock. The immutable
        // read can reject a checkpointed old format without opening its WAL.
        let preflight = !lock_path.try_exists().map_err(|_| unavailable())?
            && path.try_exists().map_err(|_| unavailable())?
            && !matches!(mode, OpenMode::EmptyMember(_));
        if preflight {
            inspect_checkpointed_format(&path)?;
            if !lock_path.try_exists().map_err(|_| unavailable())? {
                for suffix in ["-wal", "-journal", "-shm"] {
                    if sidecar(&path, suffix)
                        .try_exists()
                        .map_err(|_| unavailable())?
                    {
                        return Err(OpenError::OrphanedRecoveryFiles);
                    }
                }
            }
        }
        let lock = file_options.open(&lock_path).map_err(|_| unavailable())?;
        match lock.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => return Err(OpenError::InUse),
            Err(TryLockError::Error(_)) => return Err(unavailable()),
        }
        let lock = StoreLock(Some(lock));

        let existing = path.try_exists().map_err(|_| unavailable())?;
        let fresh = match mode {
            OpenMode::Bootstrap(options) if !existing => Some(StoreMarker {
                installation_id: options.installation_id.unwrap_or_else(Uuid::new_v4),
                node_id: options.node_id.unwrap_or_else(Uuid::new_v4),
                epoch: 1,
            }),
            OpenMode::EmptyMember(identity) => Some(identity),
            _ => None,
        };
        if let Some(identity) = fresh {
            if identity.epoch == 0 || i64::try_from(identity.epoch).is_err() {
                return Err(OpenError::InvalidSchema);
            }
            for suffix in ["-wal", "-shm", "-journal"] {
                if sidecar(&path, suffix)
                    .try_exists()
                    .map_err(|_| unavailable())?
                {
                    return Err(OpenError::DatabaseExists);
                }
            }
            if path.try_exists().map_err(|_| unavailable())? {
                return Err(OpenError::DatabaseExists);
            }
            for entry in
                fs::read_dir(path.parent().ok_or_else(unavailable)?).map_err(|_| unavailable())?
            {
                if entry.map_err(|_| unavailable())?.path() != lock_path {
                    return Err(OpenError::NonEmptyDirectory);
                }
            }
            file_options.create_new(true).open(&path).map_err(|error| {
                if error.kind() == std::io::ErrorKind::AlreadyExists {
                    OpenError::DatabaseExists
                } else {
                    unavailable()
                }
            })?;
        } else if fs::metadata(&path)
            .map_err(|error| {
                if error.kind() == std::io::ErrorKind::NotFound {
                    OpenError::MissingDatabase
                } else {
                    unavailable()
                }
            })?
            .len()
            == 0
        {
            return Err(if matches!(mode, OpenMode::Bootstrap(_)) {
                OpenError::DatabaseExists
            } else {
                OpenError::EmptyDatabase
            });
        }
        if fresh.is_none() {
            inspect_checkpointed_format(&path)?;
        }
        let mut connection =
            Connection::open_with_flags(&path, rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE)
                .map_err(open_sql)?;
        connection
            .execute_batch(
                "PRAGMA synchronous=FULL; PRAGMA fullfsync=ON; PRAGMA checkpoint_fullfsync=ON;
                 PRAGMA temp_store=MEMORY; PRAGMA secure_delete=ON;",
            )
            .map_err(open_sql)?;
        let (version, identity) = if let Some(identity) = fresh {
            (0, identity)
        } else {
            match mode {
                OpenMode::Existing(expected) => {
                    let found = inspect_existing(&connection, expected)?;
                    require_store_mode(&connection, replicated)?;
                    if bootstrap_pending(&connection, found.0)? {
                        return Err(OpenError::BootstrapPending);
                    }
                    found
                }
                OpenMode::Bootstrap(options) => {
                    let version = pragma(&connection, "user_version")?;
                    if !bootstrap_pending(&connection, version)? {
                        return Err(OpenError::DatabaseExists);
                    }
                    let found = inspect_existing(&connection, OpenIdentity::InitialEpoch(options))?;
                    require_store_mode(&connection, replicated)?;
                    found
                }
                OpenMode::EmptyMember(_) => unreachable!("checked as fresh"),
            }
        };

        let journal_mode: String = connection
            .query_row("PRAGMA journal_mode=WAL", [], |row| row.get(0))
            .map_err(open_sql)?;
        if journal_mode != "wal" {
            return Err(OpenError::InvalidSchema);
        }
        if version < SCHEMA_VERSION {
            migrate(
                &mut connection,
                version,
                identity,
                matches!(mode, OpenMode::Bootstrap(_)),
                replicated,
            )?;
        }
        let directory = path.parent().ok_or_else(unavailable)?;
        for entry in fs::read_dir(directory).map_err(|_| unavailable())? {
            let entry = entry.map_err(|_| unavailable())?;
            if entry
                .file_name()
                .to_str()
                .is_some_and(|name| name.starts_with(".snapshot-receive-"))
                && entry.file_type().map_err(|_| unavailable())?.is_file()
            {
                fs::remove_file(entry.path()).map_err(|_| unavailable())?;
            }
        }
        let reader = || {
            Connection::open_with_flags(&path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
                .map_err(open_sql)
        };
        let (reader, snapshot_reader) = (reader()?, reader()?);
        let database_path = Arc::new(path.clone());
        let handle = Handle {
            connection,
            lock,
            path,
            #[cfg(test)]
            fault: None,
        };
        Ok(Self {
            identity,
            path: database_path,
            connections: Arc::new(Connections {
                reader: Mutex::new(Some(reader)),
                snapshot_reader: Mutex::new(Some(snapshot_reader)),
                writer: Mutex::new(Some(handle)),
                loss_retention_limits: Mutex::default(),
                snapshot_limits: Mutex::default(),
                snapshot_build: snapshot::BuildQueue::default(),
                gate: Default::default(),
                vote_context: Default::default(),
                trust_transport: Default::default(),
                membership_domain_effect: Default::default(),
                trust: tokio::sync::watch::Sender::new(crate::replication::AppliedTrust::default()),
                gate_fault: Default::default(),
                writer_holds: WriterHolds::new(),
                renewal_commit_pending: Default::default(),
                loss_commit_pending: Default::default(),
                loss_prefix_held: tokio::sync::watch::Sender::new(false),
                append_flushed: tokio::sync::watch::Sender::new(None),
                #[cfg(test)]
                size_probe_failures: Default::default(),
                #[cfg(test)]
                size_probe_held: Default::default(),
                #[cfg(test)]
                membership_reply_delay: Default::default(),
            }),
        })
    }

    pub(crate) fn marker(&self) -> StoreMarker {
        self.identity
    }

    /// Holds the apply replies of membership entries for `delay`, after
    /// they commit and apply, so a caller's deadline can pass first.
    #[cfg(test)]
    pub(crate) fn delay_membership_replies(&self, delay: std::time::Duration) {
        self.connections.membership_reply_delay.store(
            u64::try_from(delay.as_millis()).unwrap(),
            std::sync::atomic::Ordering::Release,
        );
    }

    #[cfg(test)]
    pub(crate) fn membership_reply_delay(&self) -> std::time::Duration {
        std::time::Duration::from_millis(
            self.connections
                .membership_reply_delay
                .load(std::sync::atomic::Ordering::Acquire),
        )
    }

    pub(crate) fn loss_retention_limits(&self) -> crate::replication::LossRetentionLimits {
        *self
            .connections
            .loss_retention_limits
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn set_loss_retention_limits(
        &self,
        limits: crate::replication::LossRetentionLimits,
    ) {
        *self
            .connections
            .loss_retention_limits
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = limits;
    }

    pub(crate) fn snapshot_limits(&self) -> SnapshotLimits {
        *self
            .connections
            .snapshot_limits
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn set_snapshot_limits(&self, limits: SnapshotLimits) {
        *self
            .connections
            .snapshot_limits
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = limits;
    }

    pub(crate) fn snapshot_build(&self) -> &snapshot::BuildQueue {
        &self.connections.snapshot_build
    }

    pub(crate) async fn run<T: Send + 'static>(
        &self,
        work: impl FnOnce(&mut Handle) -> StorageResult<T> + Send + 'static,
    ) -> StorageResult<T> {
        let connections = self.connections.clone();
        tokio::task::spawn_blocking(move || {
            let mut writer = connections
                .writer
                .lock()
                .map_err(|_| StoreError::Unavailable)?;
            let handle = writer.as_mut().ok_or(StoreError::Unavailable)?;
            let _held = connections.writer_holds.hold();
            work(handle)
        })
        .await
        .map_err(|_| StoreError::Unavailable)?
    }

    pub(crate) async fn close(self) -> StorageResult<()> {
        tokio::task::spawn_blocking(move || {
            let close = |slot: &Mutex<Option<Connection>>| {
                slot.lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .take()
                    .map_or(Ok(()), |reader| {
                        reader.close().map_err(|(_, error)| sql_error(error))
                    })
            };
            let reader_closed = close(&self.connections.reader);
            let builder_closed = close(&self.connections.snapshot_reader);
            let handle = self
                .connections
                .writer
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take();
            let writer_closed = handle.map_or(
                Ok(()),
                |Handle {
                     connection,
                     mut lock,
                     ..
                 }| {
                    let closed = connection.close().map_err(|(_, error)| sql_error(error));
                    closed.and(lock.release())
                },
            );
            reader_closed.and(builder_closed).and(writer_closed)
        })
        .await
        .map_err(|_| StoreError::Unavailable)?
    }

    pub(crate) async fn snapshot<T: Send + 'static>(
        &self,
        read: impl FnOnce(&Rows<'_>) -> StorageResult<T> + Send + 'static,
    ) -> StorageResult<T> {
        let connections = self.connections.clone();
        tokio::task::spawn_blocking(move || {
            let mut reader = connections
                .reader
                .lock()
                .map_err(|_| StoreError::Unavailable)?;
            let reader = reader.as_mut().ok_or(StoreError::Unavailable)?;
            let tx = reader.transaction().map_err(sql_error)?;
            read(&Rows::new(
                &tx,
                #[cfg(test)]
                None,
            ))
        })
        .await
        .map_err(|_| StoreError::Unavailable)?
    }

    pub(crate) fn set_membership_domain_effect(
        &self,
        effect: Arc<dyn crate::replication::MembershipDomainEffect>,
    ) {
        let _ = self.connections.membership_domain_effect.set(effect);
    }

    pub(crate) fn membership_domain_effect(
        &self,
    ) -> Option<&dyn crate::replication::MembershipDomainEffect> {
        self.connections
            .membership_domain_effect
            .get()
            .map(AsRef::as_ref)
    }

    pub(crate) async fn set_trust_transport(
        &self,
        transport: Arc<dyn crate::replication::Transport>,
    ) -> StorageResult<()> {
        self.connections
            .trust_transport
            .set(Arc::downgrade(&transport))
            .map_err(|_| StoreError::Corrupt)?;
        let database = self.clone();
        self.run(move |handle| database.reconcile_trust(&handle.connection))
            .await
    }

    pub(crate) fn is_replicated(&self) -> bool {
        self.connections.trust_transport.get().is_some()
    }

    pub(crate) fn applied_trust(
        &self,
    ) -> tokio::sync::watch::Receiver<crate::replication::AppliedTrust> {
        self.connections.trust.subscribe()
    }

    /// Publish the committed trust view to the transport after a state change.
    pub(crate) fn reconcile_trust(&self, connection: &Connection) -> StorageResult<()> {
        let Some(transport) = self
            .connections
            .trust_transport
            .get()
            .and_then(std::sync::Weak::upgrade)
        else {
            return Ok(());
        };
        let next = crate::replication::applied_trust(connection, self.marker())?;
        if *self.connections.trust.borrow() != next {
            transport
                .apply_trust(&next)
                .map_err(|_| StoreError::Unavailable)?;
            self.connections.trust.send_replace(next);
        }
        Ok(())
    }

    pub(crate) fn set_gate(
        &self,
        local: crate::replication::PeerIdentity,
        gate: Arc<dyn crate::replication::ConsensusGate>,
    ) {
        let _ = self.connections.gate.set((local, gate));
    }

    /// Whether the writer is held now, or was released within
    /// `WRITER_BUSY_RECENT`, after a hold of at least `WRITER_BUSY`.
    pub(crate) fn writer_busy(&self) -> bool {
        self.connections.writer_holds.busy()
    }

    pub(crate) fn gate_faulted(&self) -> bool {
        self.connections
            .gate_fault
            .load(std::sync::atomic::Ordering::Acquire)
    }

    pub(crate) fn mark_gate_fault(&self) {
        if !self
            .connections
            .gate_fault
            .swap(true, std::sync::atomic::Ordering::AcqRel)
        {
            eprintln!("consensus gate refused at persistence; Raft is stopping");
        }
    }

    pub(crate) fn flushed_appends(
        &self,
    ) -> tokio::sync::watch::Receiver<Option<crate::raft::LogId>> {
        self.connections.append_flushed.subscribe()
    }

    pub(crate) fn append_flushed(&self, id: crate::raft::LogId) {
        self.connections.append_flushed.send_replace(Some(id));
    }

    pub(crate) fn renewal_commit_pending(&self) -> bool {
        self.connections
            .renewal_commit_pending
            .load(std::sync::atomic::Ordering::Acquire)
    }

    pub(crate) fn set_renewal_commit_pending(&self, pending: bool) {
        self.connections
            .renewal_commit_pending
            .store(pending, std::sync::atomic::Ordering::Release);
    }

    pub(crate) fn loss_commit_pending(&self) -> bool {
        self.connections
            .loss_commit_pending
            .load(std::sync::atomic::Ordering::Acquire)
    }

    pub(crate) fn set_loss_commit_pending(&self, pending: bool) {
        self.connections
            .loss_commit_pending
            .store(pending, std::sync::atomic::Ordering::Release);
    }

    pub(crate) fn loss_prefix_held(&self) -> tokio::sync::watch::Receiver<bool> {
        self.connections.loss_prefix_held.subscribe()
    }

    pub(crate) fn has_loss_prefix_hold(&self) -> bool {
        *self.connections.loss_prefix_held.borrow()
    }

    pub(crate) fn set_loss_prefix_held(&self, held: bool) {
        self.connections
            .loss_prefix_held
            .send_if_modified(|previous| {
                let changed = *previous != held;
                *previous = held;
                changed
            });
    }

    pub(crate) fn gate(
        &self,
    ) -> Option<&(
        crate::replication::PeerIdentity,
        Arc<dyn crate::replication::ConsensusGate>,
    )> {
        self.connections.gate.get()
    }

    pub(crate) fn remember_candidate(
        &self,
        vote: crate::raft::Vote,
        position: Option<crate::raft::LogId>,
    ) {
        let mut recent = self.connections.vote_context.lock().unwrap();
        recent.retain(|(candidate, _)| *candidate != vote);
        if recent.len() >= 64 {
            recent.pop_front();
        }
        recent.push_back((vote, position));
    }

    pub(crate) fn candidate_last(
        &self,
        vote: crate::raft::Vote,
    ) -> Option<Option<crate::raft::LogId>> {
        self.connections
            .vote_context
            .lock()
            .unwrap()
            .iter()
            .find(|(candidate, _)| *candidate == vote)
            .map(|(_, position)| *position)
    }

    pub(crate) fn directory(&self) -> PathBuf {
        self.path.parent().expect("store directory").to_owned()
    }

    pub(crate) async fn snapshot_io<T: Send + 'static>(
        &self,
        read: impl FnOnce(&mut Connection, &Path) -> io::Result<T> + Send + 'static,
    ) -> io::Result<T> {
        let connections = self.connections.clone();
        let path = self.path.clone();
        tokio::task::spawn_blocking(move || {
            let mut reader = connections
                .snapshot_reader
                .lock()
                .map_err(|_| io::Error::other("snapshot reader unavailable"))?;
            let reader = reader
                .as_mut()
                .ok_or_else(|| io::Error::other("store closed"))?;
            read(
                reader,
                path.parent()
                    .ok_or_else(|| io::Error::other("snapshot directory missing"))?,
            )
        })
        .await
        .map_err(|_| io::Error::other("snapshot reader stopped"))?
    }

    pub(crate) async fn unsnapshotted_log_bytes(&self) -> StorageResult<u64> {
        let connections = self.connections.clone();
        tokio::task::spawn_blocking(move || {
            let mut reader = connections.reader.lock().map_err(|_| StoreError::Unavailable)?;
            let reader = reader.as_mut().ok_or(StoreError::Unavailable)?;
            let tx = reader.transaction().map_err(sql_error)?;
            let Some(applied) = crate::raft::last_applied(&tx)? else { return Ok(0); };
            let snapshot: Option<snapshot::Meta> = raft_state(&tx, snapshot::SNAPSHOT_META)?;
            let covered = snapshot.and_then(|m| m.last_log_id).map_or(-1, |id| id.index as i64);
            let bytes: i64 = tx.query_row(
                "SELECT coalesce(sum(length(entry)), 0) FROM raft_log WHERE position > ?1 AND position <= ?2",
                params![covered, sql_index(applied.index)?],
                |row| row.get(0),
            ).map_err(sql_error)?;
            u64::try_from(bytes).map_err(|_| StoreError::Corrupt)
        }).await.map_err(|_| StoreError::Unavailable)?
    }

    #[cfg(test)]
    pub(crate) fn size_probe_failures(&self) -> &std::sync::atomic::AtomicUsize {
        &self.connections.size_probe_failures
    }

    #[cfg(test)]
    pub(crate) fn size_probe_held(&self) -> &std::sync::atomic::AtomicBool {
        &self.connections.size_probe_held
    }

    pub(crate) async fn health(
        &self,
    ) -> StorageResult<(Option<u64>, u32, u64, Option<u64>, Option<u64>)> {
        self.run(|handle| {
            let connection = &handle.connection;
            let position = crate::raft::last_applied(connection)?;
            let schema_version = connection
                .pragma_query_value(None, "user_version", |row| row.get(0))
                .map_err(sql_error)?;
            let main = fs::metadata(&handle.path)
                .map_err(|_| StoreError::Unavailable)?
                .len();
            let mut size_bytes = main;
            for suffix in ["-wal", "-shm"] {
                match fs::metadata(sidecar(&handle.path, suffix)) {
                    Ok(metadata) => size_bytes += metadata.len(),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(_) => return Err(StoreError::Unavailable),
                }
            }
            let snapshot_size = raft_state(connection, snapshot::SNAPSHOT_SIZE)?;
            let snapshot_index = raft_state::<snapshot::Meta>(connection, snapshot::SNAPSHOT_META)?
                .and_then(|meta| meta.last_log_id.map(|id| id.index));
            Ok((
                position.map(|pos| pos.index),
                schema_version,
                size_bytes,
                snapshot_size,
                snapshot_index,
            ))
        })
        .await
    }
}

pub(crate) fn raft_state<T: DeserializeOwned>(
    db: &Connection,
    key: &str,
) -> StorageResult<Option<T>> {
    db.query_row("SELECT data FROM raft_state WHERE key = ?1", [key], |row| {
        row.get::<_, Vec<u8>>(0)
    })
    .optional()
    .map_err(sql_error)?
    .map(|value| decode(&value))
    .transpose()
}

pub(crate) fn save_raft_state<T: Serialize>(
    db: &Connection,
    key: &str,
    value: &T,
) -> StorageResult<()> {
    db.execute(
        "INSERT INTO raft_state(key, data) VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET data = excluded.data",
        params![key, encode(value)?],
    ).map_err(sql_error)?;
    Ok(())
}

fn unavailable() -> OpenError {
    OpenError::Storage(StoreError::Unavailable)
}

fn open_sql(error: rusqlite::Error) -> OpenError {
    use rusqlite::{Error, ErrorCode};
    match &error {
        Error::SqliteFailure(code, _) if code.code == ErrorCode::NotADatabase => {
            OpenError::ForeignDatabase
        }
        _ => match sql_error(error) {
            StoreError::Corrupt => OpenError::CorruptDatabase,
            error => OpenError::Storage(error),
        },
    }
}

fn sidecar(path: &Path, suffix: &str) -> PathBuf {
    let mut name = OsString::from(path.as_os_str());
    name.push(suffix);
    name.into()
}

fn pragma(db: &Connection, name: &str) -> Result<u32, OpenError> {
    db.pragma_query_value(None, name, |row| row.get(0))
        .map_err(open_sql)
}

pub(crate) fn quick_check(db: &Connection) -> Result<(), OpenError> {
    let result: String = db
        .query_row("PRAGMA quick_check", [], |row| row.get(0))
        .map_err(open_sql)?;
    if result == "ok" {
        Ok(())
    } else {
        Err(OpenError::CorruptDatabase)
    }
}

fn inspect_checkpointed_format(path: &Path) -> Result<(), OpenError> {
    use std::fmt::Write as _;
    let mut uri = String::from("file:");
    for byte in path.as_os_str().as_encoded_bytes() {
        write!(uri, "%{byte:02X}").expect("writing to a string");
    }
    uri.push_str("?immutable=1");
    let inspection = Connection::open_with_flags(
        uri,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_URI,
    )
    .map_err(open_sql)?;
    if pragma(&inspection, "application_id")? == APPLICATION_ID {
        inspect_format(&inspection, pragma(&inspection, "user_version")?)?;
    }
    Ok(())
}

fn inspect_format(db: &Connection, version: u32) -> Result<(), OpenError> {
    require_supported_schema(version, SCHEMA_VERSION)?;
    let raft_format: u32 = match version {
        0 => return Err(OpenError::InvalidSchema),
        1 => 0,
        _ => db
            .query_row(
                "SELECT raft_format FROM identity WHERE singleton = 1",
                [],
                |row| row.get(0),
            )
            .map_err(open_sql)?,
    };
    if version < SCHEMA_VERSION || raft_format != RAFT_FORMAT {
        return Err(OpenError::UnsupportedRaftFormat {
            found_schema: version,
            expected_schema: SCHEMA_VERSION,
            found_format: raft_format,
            expected_format: RAFT_FORMAT,
        });
    }
    Ok(())
}

fn inspect_existing(
    db: &Connection,
    expected: OpenIdentity,
) -> Result<(u32, StoreMarker), OpenError> {
    let app_id: u32 = pragma(db, "application_id")?;
    let version: u32 = pragma(db, "user_version")?;
    if app_id != APPLICATION_ID {
        if app_id == 0 && version == 0 {
            let has_schema = db
                .query_row("SELECT EXISTS(SELECT 1 FROM sqlite_schema)", [], |row| {
                    row.get::<_, bool>(0)
                })
                .map_err(open_sql)?;
            if !has_schema {
                return Err(OpenError::EmptyDatabase);
            }
        }
        return Err(OpenError::ForeignDatabase);
    }
    require_supported_schema(version, SCHEMA_VERSION)?;
    quick_check(db)?;
    let raft_format: u32 = match version {
        0 => return Err(OpenError::InvalidSchema),
        1 => 0,
        _ => db
            .query_row(
                "SELECT raft_format FROM identity WHERE singleton = 1",
                [],
                |row| row.get(0),
            )
            .map_err(open_sql)?,
    };
    if version < SCHEMA_VERSION || raft_format != RAFT_FORMAT {
        return Err(OpenError::UnsupportedRaftFormat {
            found_schema: version,
            expected_schema: SCHEMA_VERSION,
            found_format: raft_format,
            expected_format: RAFT_FORMAT,
        });
    }
    let identity = read_identity(db, version)?;
    let (options, epoch) = match expected {
        OpenIdentity::InitialEpoch(options) => (options, 1),
        OpenIdentity::Marker(marker) => (
            OpenOptions {
                installation_id: Some(marker.installation_id),
                node_id: Some(marker.node_id),
            },
            marker.epoch,
        ),
    };
    check_identity(identity, options)?;
    if identity.epoch != epoch {
        return Err(OpenError::ForeignEpoch {
            expected: epoch,
            found: identity.epoch,
        });
    }
    check_local_state(db, identity)?;
    Ok((version, identity))
}

pub(crate) fn require_supported_schema(found: u32, supported: u32) -> Result<(), OpenError> {
    if found > supported {
        return Err(OpenError::NewerSchema { found, supported });
    }
    Ok(())
}

fn check_local_state(db: &Connection, identity: StoreMarker) -> Result<(), OpenError> {
    let rows = Rows::new(
        db,
        #[cfg(test)]
        None,
    );
    let installation = rows
        .get(&RecordKey::Subject(Subject::Installation))
        .map_err(OpenError::Storage)?;
    match installation {
        None => Ok(()),
        Some(Record::Resource(Resource::Installation(installation)))
            if installation.id == identity.installation_id =>
        {
            Ok(())
        }
        _ => Err(OpenError::CorruptDatabase),
    }
}

fn read_identity(db: &Connection, version: u32) -> Result<StoreMarker, OpenError> {
    let (installation_id, node_id): (Vec<u8>, Vec<u8>) = db
        .query_row(
            "SELECT installation_id, node_id FROM identity WHERE singleton = 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .map_err(|_| OpenError::InvalidSchema)?;
    Ok(StoreMarker {
        installation_id: Uuid::from_slice(&installation_id)
            .map_err(|_| OpenError::InvalidSchema)?,
        node_id: Uuid::from_slice(&node_id).map_err(|_| OpenError::InvalidSchema)?,
        epoch: if version < 3 {
            1
        } else {
            let epoch = db
                .query_row(
                    "SELECT epoch FROM identity WHERE singleton = 1",
                    [],
                    |row| row.get::<_, i64>(0),
                )
                .map_err(open_sql)?;
            u64::try_from(epoch).map_err(|_| OpenError::InvalidSchema)?
        },
    })
}

fn check_identity(identity: StoreMarker, options: OpenOptions) -> Result<(), OpenError> {
    if let Some(expected) = options.node_id.filter(|id| *id != identity.node_id) {
        return Err(OpenError::ForeignNode {
            expected,
            found: identity.node_id,
        });
    }
    if let Some(expected) = options
        .installation_id
        .filter(|id| *id != identity.installation_id)
    {
        return Err(OpenError::ForeignInstallation {
            expected,
            found: identity.installation_id,
        });
    }
    Ok(())
}

fn bootstrap_pending(db: &Connection, version: u32) -> Result<bool, OpenError> {
    if version < 4 {
        return Ok(false);
    }
    db.query_row(
        "SELECT bootstrap_pending FROM identity WHERE singleton = 1",
        [],
        |row| row.get(0),
    )
    .map_err(open_sql)
}

fn require_store_mode(db: &Connection, replicated: bool) -> Result<(), OpenError> {
    let recorded: bool = db
        .query_row(
            "SELECT replicated FROM identity WHERE singleton = 1",
            [],
            |row| row.get(0),
        )
        .map_err(open_sql)?;
    if recorded != replicated {
        return Err(OpenError::StoreModeMismatch);
    }
    Ok(())
}

fn migrate(
    db: &mut Connection,
    version: u32,
    identity: StoreMarker,
    bootstrap: bool,
    replicated: bool,
) -> Result<(), OpenError> {
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Exclusive)
        .map_err(open_sql)?;
    // Schema IDs 10 through 37 belong to other drafts.
    // Existing stores must pass the format check before this initializer runs.
    for next in (version + 1..=9).chain([
        38,
        39,
        40,
        41,
        42,
        43,
        44,
        45,
        46,
        47,
        48,
        49,
        SCHEMA_VERSION,
    ]) {
        match next {
            1 => {
                tx.execute_batch(include_str!("schema_v1.sql"))
                    .map_err(open_sql)?;
                tx.execute(
                    "INSERT INTO identity VALUES (1, ?1, ?2)",
                    params![
                        identity.installation_id.as_bytes().as_slice(),
                        identity.node_id.as_bytes().as_slice()
                    ],
                )
                .map_err(open_sql)?;
                tx.pragma_update(None, "application_id", APPLICATION_ID)
                    .map_err(open_sql)?;
            }
            2 => {
                tx.execute_batch(
                    "ALTER TABLE identity ADD COLUMN raft_format INTEGER NOT NULL DEFAULT 0;",
                )
                .map_err(open_sql)?;
                tx.execute("UPDATE identity SET raft_format = 1", [])
                    .map_err(open_sql)?;
            }
            5 => {}
            6 => {
                tx.execute("UPDATE identity SET raft_format = 3", [])
                    .map_err(open_sql)?;
            }
            // Placement holds, assignment commands, the scheduler receipt queue
            // and assignment tenancy change the replicated values: Raft format 4.
            7 => {
                tx.execute("UPDATE identity SET raft_format = 4", [])
                    .map_err(open_sql)?;
            }
            // The ordinary reservation limit and stored failover provenance
            // change how a committed assignment applies: Raft format 5.
            8 => {
                tx.execute("UPDATE identity SET raft_format = 5", [])
                    .map_err(open_sql)?;
            }
            // Ephemeral requests, leases, quotas and the replicated clock change
            // the replicated values: Raft format 6.
            9 => {
                tx.execute("UPDATE identity SET raft_format = 6", [])
                    .map_err(open_sql)?;
            }
            // Format 38 / Raft 35 records the standalone or replicated store mode.
            38 => {
                tx.execute_batch("ALTER TABLE identity ADD COLUMN replicated INTEGER NOT NULL DEFAULT 0 CHECK (replicated IN (0,1));")
                    .map_err(open_sql)?;
                tx.execute("UPDATE identity SET replicated = ?1", [replicated])
                    .map_err(open_sql)?;
                tx.execute("UPDATE identity SET raft_format = 35", [])
                    .map_err(open_sql)?;
            }
            // Format 39 adds durable volume records in the existing records table.
            39 => {
                tx.execute("UPDATE identity SET raft_format = 36", [])
                    .map_err(open_sql)?;
            }
            // Format 40 adds control membership intents, effects, receipts and evidence.
            40 => {
                tx.execute("UPDATE identity SET raft_format = 37", [])
                    .map_err(open_sql)?;
            }
            // Format 41 adds service replica health, retiring spans and restart
            // streaks, and the service probe, readiness and scale-down commands.
            41 => {
                tx.execute("UPDATE identity SET raft_format = 38", [])
                    .map_err(open_sql)?;
            }
            // Format 42 adds leaf pins, endpoint updates, departing-voter
            // dispositions, domain-effect versions and trust checkpoint archives.
            42 => {
                tx.execute("UPDATE identity SET raft_format = 39", [])
                    .map_err(open_sql)?;
            }
            // Format 43 adds leader-proven internal commands: retained
            // loss positions and pins, and durable renewal confirmations.
            43 => {
                tx.execute_batch(include_str!("schema_leader_command.sql"))
                    .map_err(open_sql)?;
                tx.execute("UPDATE identity SET raft_format = 40", [])
                    .map_err(open_sql)?;
            }
            // Format 44 adds protected execution admission and renewal records.
            44 => {
                tx.execute("UPDATE identity SET raft_format = 41", [])
                    .map_err(open_sql)?;
            }
            // Format 45 adds remote placement progress and committed-clock margins.
            45 => {
                tx.execute("UPDATE identity SET raft_format = 42", [])
                    .map_err(open_sql)?;
            }
            // Format 46 records contact for each enrolled host incarnation.
            46 => {
                tx.execute("UPDATE identity SET raft_format = 43", [])
                    .map_err(open_sql)?;
            }
            // Format 47 persists remote execution and retirement evidence.
            47 => {
                tx.execute("UPDATE identity SET raft_format = 44", [])
                    .map_err(open_sql)?;
            }
            // Format 48 persists project network allocations.
            48 => {
                tx.execute("UPDATE identity SET raft_format = 45", [])
                    .map_err(open_sql)?;
            }
            // Format 49 adds ingress delegations, claims and attachments.
            49 => {
                tx.execute("UPDATE identity SET raft_format = 46", [])
                    .map_err(open_sql)?;
            }
            // Format 50 adds hostname claims and certificate orders.
            SCHEMA_VERSION => {
                tx.execute("UPDATE identity SET raft_format = ?1", [RAFT_FORMAT])
                    .map_err(open_sql)?;
            }
            3 => {
                tx.execute_batch(include_str!("schema_v3.sql"))
                    .map_err(open_sql)?;
                tx.execute(
                    "UPDATE identity SET epoch = ?1",
                    [sql_index(identity.epoch).map_err(OpenError::Storage)?],
                )
                .map_err(open_sql)?;
            }
            4 => {
                tx.execute_batch("ALTER TABLE identity ADD COLUMN bootstrap_pending INTEGER NOT NULL DEFAULT 0 CHECK (bootstrap_pending IN (0,1));").map_err(open_sql)?;
                if bootstrap {
                    tx.execute("UPDATE identity SET bootstrap_pending = 1", [])
                        .map_err(open_sql)?;
                }
                let old_size: i64 = tx
                    .query_row(
                        "SELECT coalesce(sum(length(data)), 0) FROM snapshot_chunks",
                        [],
                        |row| row.get(0),
                    )
                    .map_err(open_sql)?;
                if old_size > 0 {
                    save_raft_state(&tx, snapshot::SNAPSHOT_SIZE, &(old_size as u64))
                        .map_err(OpenError::Storage)?;
                }
            }
            _ => return Err(OpenError::InvalidSchema),
        }
        tx.pragma_update(None, "user_version", next)
            .map_err(open_sql)?;
    }
    tx.commit().map_err(open_sql)?;
    Ok(())
}

pub(crate) fn sql_index(value: u64) -> StorageResult<i64> {
    i64::try_from(value).map_err(|_| StoreError::Corrupt)
}

#[cfg(test)]
mod writer_hold_tests {
    use super::*;

    #[test]
    fn a_long_writer_hold_is_named_busy_while_held_and_for_five_seconds_after() {
        let holds = WriterHolds::new();
        let ms = |duration: std::time::Duration| duration.as_millis() as u64;
        assert!(!holds.busy_at(1));
        holds.since.store(1, std::sync::atomic::Ordering::Release);
        assert!(!holds.busy_at(ms(WRITER_BUSY)));
        assert!(holds.busy_at(1 + ms(WRITER_BUSY)));
        // A short hold leaves nothing behind.
        holds.release(500);
        assert!(!holds.busy_at(501));
        holds
            .since
            .store(1_000, std::sync::atomic::Ordering::Release);
        let end = 1_000 + ms(WRITER_BUSY) + 2_000;
        holds.release(end);
        assert!(holds.busy_at(end));
        assert!(holds.busy_at(end + ms(WRITER_BUSY_RECENT) - 1));
        assert!(!holds.busy_at(end + ms(WRITER_BUSY_RECENT)));
        // A real hold through the guard starts and ends cleanly.
        drop(holds.hold());
        assert_eq!(holds.since.load(std::sync::atomic::Ordering::Acquire), 0);
    }
}
