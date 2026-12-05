use crate::{
    database::{decode, encode, raft_state, save_raft_state, sql_error, Database},
    records::Rows,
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
    future::Future,
    io,
    ops::{Bound, RangeBounds},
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
type LogId = LogIdOf<Types>;
type Vote = VoteOf<Types>;
type Membership = StoredMembershipOf<Types>;
type Voters = openraft::Membership<Uuid, Member>;

#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub(crate) struct Member {
    node_id: Uuid,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    addresses: Option<Vec<String>>,
}

// Phase 0 membership policy. Replace this when membership changes are added.
struct PhaseZeroVoter(Uuid);

impl PhaseZeroVoter {
    fn initial(self) -> BTreeMap<Uuid, Member> {
        BTreeMap::from([(
            self.0,
            Member {
                node_id: self.0,
                addresses: None,
            },
        )])
    }

    fn check(&self, membership: &Voters, index: u64) -> StorageResult<()> {
        if index != 0
            || !membership.voter_ids().eq([self.0])
            || !membership
                .nodes()
                .map(|(id, member)| (*id, member.node_id))
                .eq([(self.0, self.0)])
        {
            return Err(StoreError::Corrupt);
        }
        Ok(())
    }
}

pub(crate) async fn initialize(raft: &Node, id: Uuid) -> Result<(), crate::OpenError> {
    raft.initialize(PhaseZeroVoter(id).initial())
        .await
        .map_err(|_| crate::OpenError::RaftStartup)
}

pub(crate) fn running(raft: &Node) -> bool {
    let metrics = raft.metrics();
    let metrics = metrics.borrow_watched();
    metrics.running_state.is_ok() && metrics.state != openraft::ServerState::Shutdown
}

const VOTE: &str = "vote";
const APPLIED: &str = "applied";
const MEMBERSHIP: &str = "membership";

pub(crate) fn config() -> Config {
    Config {
        snapshot_policy: SnapshotPolicy::Never,
        ..Config::default()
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
                Ok(LogState {
                    last_log_id,
                    last_purged_log_id: None,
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
                let mut next = tail.map_or(0, |index| index as u64 + 1);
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

    async fn purge(&mut self, _: LogId) -> io::Result<()> {
        Err(unsupported("log compaction"))
    }
}

impl RaftStateMachine<Types> for Backend {
    type SnapshotData = ();
    type SnapshotBuilder = DisabledSnapshots;

    async fn applied_state(&mut self) -> io::Result<(Option<LogId>, Membership)> {
        let voter = PhaseZeroVoter(self.0.identity().node_id);
        self.0
            .run(move |handle| {
                let db = &handle.connection;
                let position = last_applied(db)?;
                let membership: Option<Membership> = raft_state(db, MEMBERSHIP)?;
                match &membership {
                    Some(stored) => {
                        let index = stored.log_id().as_ref().ok_or(StoreError::Corrupt)?.index;
                        voter.check(stored.membership(), index)?;
                    }
                    None if position.is_none() => {}
                    _ => return Err(StoreError::Corrupt),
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
        let voter = PhaseZeroVoter(self.0.identity().node_id);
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
                            voter.check(&membership, entry.log_id.index)?;
                            let stored = Membership::new(Some(entry.log_id), membership);
                            save_raft_state(&tx, MEMBERSHIP, &stored)?;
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

    async fn try_create_snapshot_builder(&mut self, force: bool) -> Option<DisabledSnapshots> {
        force.then_some(DisabledSnapshots)
    }

    async fn get_snapshot_builder(&mut self) -> DisabledSnapshots {
        DisabledSnapshots
    }

    async fn install_snapshot(&mut self, _: &SnapshotMetaOf<Types>, _: ()) -> io::Result<()> {
        Err(unsupported("snapshot installation"))
    }

    async fn get_current_snapshot(&mut self) -> io::Result<Option<SnapshotOf<Types, ()>>> {
        Ok(None)
    }
}

pub(crate) struct DisabledSnapshots;

impl RaftSnapshotBuilder<Types> for DisabledSnapshots {
    type SnapshotData = ();

    async fn build_snapshot(&mut self) -> io::Result<SnapshotOf<Types, ()>> {
        Err(unsupported("snapshot creation"))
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
    type SnapshotData = ();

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
        _: SnapshotOf<Types, ()>,
        _: impl Future<Output = ReplicationClosed> + Send + 'static,
        _: RPCOption,
    ) -> Result<SnapshotResponse<Types>, StreamingError<Types>> {
        Err(no_network().into())
    }
}

fn no_network() -> Unreachable<Types> {
    Unreachable::from_string("phase 0 has no peer transport")
}

fn io_error(error: StoreError) -> io::Error {
    match error {
        StoreError::Corrupt => {
            io::Error::new(io::ErrorKind::InvalidData, "invalid durable store data")
        }
        StoreError::Unavailable => io::Error::other("durable store unavailable"),
    }
}

fn unsupported(operation: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::Unsupported,
        format!("{operation} is disabled in phase 0"),
    )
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
