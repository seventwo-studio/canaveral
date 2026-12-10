use crate::{
    database::{decode, encode, raft_state, save_raft_state, sql_error, Database},
    records::Rows,
    snapshot::{self, SNAPSHOT_META},
};
use canaveral_domain::{apply, Command, Outcome, StorageResult, StoreError};
use futures_util::{Stream, TryStreamExt};
use openraft::{
    async_runtime::WatchReceiver,
    errors::{RPCError, ReplicationClosed, StreamingError, Unreachable},
    network::{RPCOption, RaftNetworkFactory, RaftNetworkV2},
    raft::{AppendEntriesRequest, AppendResult, SnapshotResponse, VoteRequest, VoteResponse},
    storage::{EntryResponder, IOFlushed, LogState, RaftLogStorage, RaftStateMachine},
    type_config::alias::{
        EntryOf, LogIdOf, SnapshotMetaOf, SnapshotOf, StoredMembershipOf, VoteOf,
    },
    Config, EntryPayload, Raft, RaftLogReader, RaftSnapshotBuilder, SnapshotPolicy,
};
use rusqlite::{params, Connection, OptionalExtension};
use std::{
    collections::BTreeMap,
    fmt::Debug,
    fs::File,
    future::Future,
    io,
    ops::{Bound, RangeBounds},
    time::Duration,
};
use uuid::Uuid;

openraft::declare_raft_types!(
    pub(crate) Types:
        D = Prepared,
        R = Option<Outcome>,
        NodeId = Uuid,
        Node = Member,
);

pub(crate) type Node = Raft<Types, Backend>;
type Entry = EntryOf<Types>;
pub(crate) type LogId = LogIdOf<Types>;
type Vote = VoteOf<Types>;
pub(crate) type Membership = StoredMembershipOf<Types>;

#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub(crate) struct Member {
    pub(crate) node_id: Uuid,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    addresses: Option<Vec<String>>,
}

impl Member {
    pub(crate) fn new(node_id: Uuid) -> Self {
        Self {
            node_id,
            addresses: None,
        }
    }
}

pub(crate) async fn initialize(raft: &Node, id: Uuid) -> Result<(), crate::OpenError> {
    raft.initialize(BTreeMap::from([(id, Member::new(id))]))
        .await
        .map_err(|_| crate::OpenError::RaftStartup)
}

pub(crate) async fn is_only_voter(raft: &Node, id: Uuid) -> Result<bool, crate::OpenError> {
    raft.with_raft_state(move |state| state.membership_state.effective().voter_ids().eq([id]))
        .await
        .map_err(|_| crate::OpenError::RaftStartup)
}

pub(crate) fn running(raft: &Node) -> bool {
    let metrics = raft.metrics();
    let metrics = metrics.borrow_watched();
    metrics.running_state.is_ok() && metrics.state != openraft::ServerState::Shutdown
}

const VOTE: &str = "vote";
pub(crate) const APPLIED: &str = "applied";
pub(crate) const MEMBERSHIP: &str = "membership";
pub(crate) const PURGED: &str = "purged";

pub(crate) fn config(options: crate::CompactionOptions) -> Config {
    Config {
        snapshot_policy: options
            .entries
            .map_or(SnapshotPolicy::Never, SnapshotPolicy::LogsSinceLast),
        max_in_snapshot_log_to_keep: options.retained_entries,
        ..Config::default()
    }
}

pub(crate) struct SizeMonitor(tokio::task::JoinHandle<()>);

impl SizeMonitor {
    pub(crate) fn start(raft: &Node, db: &Database, threshold: Option<u64>) -> Self {
        let raft = raft.clone();
        let db = db.clone();
        Self(tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_secs(2));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            // Start sampling after the first interval.
            tick.tick().await;
            loop {
                tick.tick().await;
                #[cfg(test)]
                if db
                    .size_probe_held()
                    .load(std::sync::atomic::Ordering::Acquire)
                {
                    continue;
                }
                let ready = db.snapshot_build().ready_for_trigger();
                let sized = if !ready {
                    if let Some(threshold) = threshold {
                        match db.unsnapshotted_log_bytes().await {
                            Ok(bytes) => bytes > 0 && bytes >= threshold,
                            Err(_) => {
                                #[cfg(test)]
                                db.size_probe_failures()
                                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                                eprintln!("Raft snapshot size probe failed; retrying");
                                false
                            }
                        }
                    } else {
                        false
                    }
                } else {
                    false
                };
                if (ready || sized) && raft.trigger().snapshot().await.is_err() {
                    eprintln!("Raft snapshot trigger failed; retrying");
                }
            }
        }))
    }
}

impl Drop for SizeMonitor {
    fn drop(&mut self) {
        self.0.abort();
    }
}

#[derive(Clone)]
pub(crate) struct Backend(pub(crate) Database);

pub(crate) fn last_applied(db: &Connection) -> StorageResult<Option<LogId>> {
    raft_state(db, APPLIED)
}

impl RaftLogReader<Types> for Backend {
    async fn try_get_log_entries<R: RangeBounds<u64> + Clone + Debug + Send>(
        &mut self,
        range: R,
    ) -> io::Result<Vec<Entry>> {
        let start = match range.start_bound() {
            Bound::Included(&n) => Some(n),
            Bound::Excluded(&n) => n.checked_add(1),
            Bound::Unbounded => Some(0),
        }
        .and_then(|n| i64::try_from(n).ok());
        let end = match range.end_bound() {
            Bound::Included(&n) => Some(n),
            Bound::Excluded(&n) => n.checked_sub(1),
            Bound::Unbounded => Some(u64::MAX),
        }
        .map(|n| i64::try_from(n).unwrap_or(i64::MAX));
        let (Some(start), Some(end)) = (start, end) else {
            return Ok(Vec::new());
        };
        self.0.run(move |handle| {
            let mut statement = handle.connection.prepare(
                "SELECT position, entry FROM raft_log WHERE position BETWEEN ?1 AND ?2 ORDER BY position",
            ).map_err(sql_error)?;
            let mut rows = statement.query(params![start, end]).map_err(sql_error)?;
            let mut entries: Vec<Entry> = Vec::new();
            while let Some(row) = rows.next().map_err(sql_error)? {
                let position = u64::try_from(row.get::<_, i64>(0).map_err(sql_error)?).map_err(|_| StoreError::Corrupt)?;
                let entry: Entry = decode(&row.get::<_, Vec<u8>>(1).map_err(sql_error)?)?;
                if entry.log_id.index != position || entries.last().is_some_and(|last| last.log_id.index + 1 != position) {
                    return Err(StoreError::Corrupt);
                }
                entries.push(entry);
            }
            Ok(entries)
        }).await.map_err(io_error)
    }

    async fn read_vote(&mut self) -> io::Result<Option<Vote>> {
        self.0
            .run(|handle| raft_state(&handle.connection, VOTE))
            .await
            .map_err(io_error)
    }
}

impl RaftLogStorage<Types> for Backend {
    type LogReader = Self;

    async fn get_log_state(&mut self) -> io::Result<LogState<Types>> {
        self.0
            .run(|handle| {
                let last = handle
                    .connection
                    .query_row(
                        "SELECT position, entry FROM raft_log ORDER BY position DESC LIMIT 1",
                        [],
                        |row| Ok((row.get::<_, i64>(0)?, row.get::<_, Vec<u8>>(1)?)),
                    )
                    .optional()
                    .map_err(sql_error)?;
                let last_log_id = last
                    .map(|(position, bytes)| {
                        let entry: Entry = decode(&bytes)?;
                        if i64::try_from(entry.log_id.index).ok() != Some(position) {
                            return Err(StoreError::Corrupt);
                        }
                        Ok(entry.log_id)
                    })
                    .transpose()?;
                let last_purged_log_id = raft_state(&handle.connection, PURGED)?;
                Ok(LogState {
                    last_log_id: last_log_id.or(last_purged_log_id),
                    last_purged_log_id,
                })
            })
            .await
            .map_err(io_error)
    }

    async fn get_log_reader(&mut self) -> Self {
        self.clone()
    }

    async fn save_vote(&mut self, vote: &Vote) -> io::Result<()> {
        let vote = *vote;
        self.0
            .run(move |handle| save_raft_state(&handle.connection, VOTE, &vote))
            .await
            .map_err(io_error)
    }

    async fn append<I>(&mut self, entries: I, callback: IOFlushed<Types>) -> io::Result<()>
    where
        I: IntoIterator<Item = Entry> + Send,
        I::IntoIter: Send,
    {
        let entries: Vec<_> = entries.into_iter().collect();
        let written = self
            .0
            .run(move |handle| {
                #[cfg(test)]
                let fault = handle.fault.as_ref().filter(|_| {
                    entries
                        .iter()
                        .any(|e| matches!(e.payload, EntryPayload::Normal(_)))
                });
                #[cfg(test)]
                if let Some(fault) = fault {
                    fault.reach(crate::tests::Point::BeforeAppend);
                }
                let tx = handle.connection.transaction().map_err(sql_error)?;
                let tail: Option<i64> = tx
                    .query_row("SELECT max(position) FROM raft_log", [], |row| row.get(0))
                    .map_err(sql_error)?;
                let purged: Option<LogId> = raft_state(&tx, PURGED)?;
                let next_after_purge = purged.map_or(0, |id| id.index + 1);
                let mut next = tail.map_or(next_after_purge, |index| index as u64 + 1);
                {
                    let mut statement = tx
                        .prepare("INSERT INTO raft_log VALUES (?1, ?2)")
                        .map_err(sql_error)?;
                    for entry in entries {
                        if entry.log_id.index != next {
                            return Err(StoreError::Corrupt);
                        }
                        statement
                            .execute(params![crate::database::sql_index(next)?, encode(&entry)?])
                            .map_err(sql_error)?;
                        next += 1;
                    }
                }
                tx.commit().map_err(sql_error)?;
                #[cfg(test)]
                if let Some(fault) = fault {
                    fault.reach(crate::tests::Point::AfterAppend);
                }
                Ok(())
            })
            .await;
        // The apply watermark must never get ahead of the durable log.
        callback.io_completed(written.map_err(io_error));
        written.map_err(io_error)
    }

    async fn truncate_after(&mut self, keep: Option<LogId>) -> io::Result<()> {
        self.0
            .run(move |handle| {
                let tx = handle.connection.transaction().map_err(sql_error)?;
                let boundary = keep.map(|id| id.index);
                if last_applied(&tx)?.map(|id| id.index) > boundary {
                    return Err(StoreError::Corrupt);
                }
                if let Some(index) = boundary {
                    tx.execute(
                        "DELETE FROM raft_log WHERE position > ?1",
                        [crate::database::sql_index(index)?],
                    )
                    .map_err(sql_error)?;
                } else {
                    tx.execute("DELETE FROM raft_log", []).map_err(sql_error)?;
                }
                tx.commit().map_err(sql_error)
            })
            .await
            .map_err(io_error)
    }

    async fn purge(&mut self, through: LogId) -> io::Result<()> {
        self.0
            .run(move |handle| {
                let tx = handle.connection.transaction().map_err(sql_error)?;
                let previous: Option<LogId> = raft_state(&tx, PURGED)?;
                if let Some(previous) = previous.filter(|id| id.index >= through.index) {
                    if through.index == previous.index && through != previous {
                        return Err(StoreError::Corrupt);
                    }
                    return Ok(());
                }
                let meta: snapshot::Meta =
                    raft_state(&tx, SNAPSHOT_META)?.ok_or(StoreError::Corrupt)?;
                let covered = meta.last_log_id.ok_or(StoreError::Corrupt)?;
                // Openraft's startup hole cleanup can ask to purge beyond the
                // snapshot if applied is ahead of durable log. Replication
                // must never acknowledge a flush or apply before commit.
                if through.index > covered.index || through > covered {
                    return Err(StoreError::Corrupt);
                }
                if through != covered {
                    let bytes: Vec<u8> = tx
                        .query_row(
                            "SELECT entry FROM raft_log WHERE position = ?1",
                            [crate::database::sql_index(through.index)?],
                            |row| row.get(0),
                        )
                        .map_err(sql_error)?;
                    if decode::<Entry>(&bytes)?.log_id != through {
                        return Err(StoreError::Corrupt);
                    }
                }
                tx.execute(
                    "DELETE FROM raft_log WHERE position <= ?1",
                    [crate::database::sql_index(through.index)?],
                )
                .map_err(sql_error)?;
                // Associate the purge boundary with the current durable publication.
                save_raft_state(&tx, SNAPSHOT_META, &meta)?;
                save_raft_state(&tx, PURGED, &through)?;
                #[cfg(test)]
                if let Some(fault) = &handle.fault {
                    fault.reach(crate::tests::Point::SnapshotPurge);
                }
                tx.commit().map_err(sql_error)
            })
            .await
            .map_err(io_error)
    }
}

impl RaftStateMachine<Types> for Backend {
    type SnapshotData = File;
    type SnapshotBuilder = snapshot::Builder;

    async fn applied_state(&mut self) -> io::Result<(Option<LogId>, Membership)> {
        self.0
            .run(move |handle| {
                let db = &handle.connection;
                let position = last_applied(db)?;
                let membership: Option<Membership> = raft_state(db, MEMBERSHIP)?;
                if position.is_some() && membership.is_none() {
                    return Err(StoreError::Corrupt);
                }
                Ok((position, membership.unwrap_or_default()))
            })
            .await
            .map_err(io_error)
    }

    async fn apply<S>(&mut self, entries: S) -> io::Result<()>
    where
        S: Stream<Item = io::Result<EntryResponder<Types>>> + Unpin + Send,
    {
        let entries: Vec<_> = entries.try_collect().await?;
        if entries.is_empty() {
            return Ok(());
        }
        let responses = self
            .0
            .run(move |handle| {
                let tx = handle.connection.transaction().map_err(sql_error)?;
                let mut previous = last_applied(&tx)?;
                let mut responses = Vec::with_capacity(entries.len());
                for (entry, responder) in entries {
                    if previous.map_or(0, |id| id.index + 1) != entry.log_id.index {
                        return Err(StoreError::Corrupt);
                    }
                    let outcome = match entry.payload {
                        EntryPayload::Normal(Prepared(command)) => Some(apply(
                            &mut Rows::new(
                                &tx,
                                #[cfg(test)]
                                handle.fault.as_ref(),
                            ),
                            command,
                        )?),
                        EntryPayload::Membership(membership) => {
                            let stored = Membership::new(Some(entry.log_id), membership);
                            save_raft_state(&tx, MEMBERSHIP, &stored)?;
                            if entry.log_id.index == 0 {
                                tx.execute("UPDATE identity SET bootstrap_pending = 0 WHERE bootstrap_pending = 1", []).map_err(sql_error)?;
                            }
                            None
                        }
                        EntryPayload::Blank => None,
                    };
                    previous = Some(entry.log_id);
                    responses.push((outcome, responder));
                }
                save_raft_state(&tx, APPLIED, &previous.ok_or(StoreError::Corrupt)?)?;
                tx.commit().map_err(sql_error)?;
                #[cfg(test)]
                if let Some(fault) = handle
                    .fault
                    .as_ref()
                    .filter(|_| responses.iter().any(|(outcome, _)| outcome.is_some()))
                {
                    fault.reach(crate::tests::Point::AfterApply);
                }
                Ok(responses)
            })
            .await
            .map_err(io_error)?;
        for (outcome, responder) in responses {
            if let Some(responder) = responder {
                responder.send(outcome);
            }
        }
        Ok(())
    }

    async fn try_create_snapshot_builder(&mut self, force: bool) -> Option<snapshot::Builder> {
        if force {
            return Some(snapshot::Builder::Required(self.0.clone()));
        }
        self.0
            .snapshot_build()
            .take_or_start(&self.0)
            .await
            .map(|image| snapshot::Builder::Ready(Some(image)))
    }

    async fn get_snapshot_builder(&mut self) -> snapshot::Builder {
        snapshot::Builder::Required(self.0.clone())
    }

    async fn install_snapshot(
        &mut self,
        meta: &SnapshotMetaOf<Types>,
        data: File,
    ) -> io::Result<()> {
        snapshot::install(&self.0, meta.clone(), data).await
    }

    async fn get_current_snapshot(&mut self) -> io::Result<Option<snapshot::Snapshot>> {
        snapshot::current(&self.0).await
    }
}

impl RaftSnapshotBuilder<Types> for snapshot::Builder {
    type SnapshotData = File;

    async fn build_snapshot(&mut self) -> io::Result<snapshot::Snapshot> {
        match self {
            Self::Ready(snapshot) => snapshot
                .take()
                .ok_or_else(|| io::Error::other("snapshot builder already consumed")),
            Self::Required(db) => snapshot::build(db).await,
        }
    }
}

pub(crate) struct NoNetwork;

impl RaftNetworkFactory<Types> for NoNetwork {
    type Network = Self;

    async fn new_client(&mut self, _: Uuid, _: &Member) -> Self {
        Self
    }
}

impl RaftNetworkV2<Types> for NoNetwork {
    type SnapshotData = File;

    async fn append_entries(
        &mut self,
        _: AppendEntriesRequest<Types>,
        _: RPCOption,
    ) -> Result<AppendResult<Types>, RPCError<Types>> {
        Err(no_network().into())
    }

    async fn vote(
        &mut self,
        _: VoteRequest<Types>,
        _: RPCOption,
    ) -> Result<VoteResponse<Types>, RPCError<Types>> {
        Err(no_network().into())
    }

    async fn pre_vote(
        &mut self,
        _: VoteRequest<Types>,
        _: RPCOption,
    ) -> Result<VoteResponse<Types>, RPCError<Types>> {
        Err(no_network().into())
    }

    async fn full_snapshot(
        &mut self,
        _: Vote,
        _: SnapshotOf<Types, File>,
        _: impl Future<Output = ReplicationClosed> + Send + 'static,
        _: RPCOption,
    ) -> Result<SnapshotResponse<Types>, StreamingError<Types>> {
        Err(no_network().into())
    }
}

fn no_network() -> Unreachable<Types> {
    Unreachable::from_string("no peer transport configured")
}

pub(crate) fn io_error(error: StoreError) -> io::Error {
    match error {
        StoreError::Corrupt => {
            io::Error::new(io::ErrorKind::InvalidData, "invalid durable store data")
        }
        StoreError::Unavailable => io::Error::other("durable store unavailable"),
    }
}

/// Serialize the domain command, but never render it into Raft diagnostics.
#[derive(Clone, serde::Serialize, serde::Deserialize)]
#[serde(transparent)]
pub(crate) struct Prepared(pub(crate) Command);

impl std::fmt::Display for Prepared {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("prepared domain command")
    }
}

impl Debug for Prepared {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(self, f)
    }
}
