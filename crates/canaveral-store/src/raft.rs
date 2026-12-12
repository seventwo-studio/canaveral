use crate::{
    database::{decode, encode, raft_state, save_raft_state, sql_error, Database},
    records::Rows,
    snapshot::{self, SNAPSHOT_META},
};
use canaveral_domain::{apply, Applied, Command, ErrorCode, Outcome, StorageResult, StoreError};
use futures_util::{Stream, TryStreamExt};
use openraft::{
    async_runtime::WatchReceiver,
    storage::{EntryResponder, IOFlushed, LogState, RaftLogStorage, RaftStateMachine},
    type_config::alias::{EntryOf, LogIdOf, SnapshotMetaOf, StoredMembershipOf, VoteOf},
    Config, Raft, RaftLogReader, RaftSnapshotBuilder, SnapshotPolicy,
};
use rusqlite::{params, Connection, OptionalExtension};
use std::{
    collections::BTreeMap,
    fmt::Debug,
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
        Payload = Payload,
);

pub(crate) type Node = Raft<Types, Backend>;
pub(crate) type Entry = EntryOf<Types>;
pub(crate) type Voters = openraft::Membership<Uuid, Member>;

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub(crate) enum Payload {
    Blank,
    Normal(Prepared),
    Membership(Voters),
    Control(Voters, crate::replication::MembershipEffect),
    ControlProposal(crate::replication::MembershipEffect),
}

impl std::fmt::Display for Payload {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Blank => "blank",
            Self::Normal(_) => "application command",
            Self::Membership(_) | Self::Control(..) | Self::ControlProposal(_) => "membership",
        })
    }
}

impl openraft::entry::RaftPayload for Payload {
    type D = Prepared;
    type Membership = Voters;

    fn blank() -> Self {
        Self::Blank
    }

    fn with_normal(self, data: Prepared) -> Self {
        Self::Normal(data)
    }

    fn with_membership(self, membership: Voters) -> Self {
        match self {
            Self::ControlProposal(effect) | Self::Control(_, effect) => {
                Self::Control(membership, effect)
            }
            _ => Self::Membership(membership),
        }
    }

    fn get_membership(&self) -> Option<Voters> {
        match self {
            Self::Membership(membership) | Self::Control(membership, _) => Some(membership.clone()),
            _ => None,
        }
    }
}
pub(crate) type LogId = LogIdOf<Types>;
pub(crate) type Vote = VoteOf<Types>;
pub(crate) type Membership = StoredMembershipOf<Types>;

#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub(crate) struct Member {
    pub(crate) node_id: Uuid,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    addresses: Option<Vec<String>>,
    #[serde(
        default = "initial_incarnation",
        skip_serializing_if = "is_initial_incarnation"
    )]
    incarnation: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) ca: Option<canaveral_domain::PublicControlCa>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) control_endpoints: Vec<std::net::SocketAddr>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) api_address: Option<std::net::SocketAddr>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) leaf_spki: Option<Vec<u8>>,
}

impl Member {
    pub(crate) fn new(node_id: Uuid) -> Self {
        Self {
            node_id,
            addresses: None,
            incarnation: initial_incarnation(),
            ca: None,
            control_endpoints: Vec::new(),
            api_address: None,
            leaf_spki: None,
        }
    }

    #[cfg(test)]
    pub(crate) fn with_incarnation(self, incarnation: u64) -> Self {
        Self {
            incarnation,
            ..self
        }
    }
}

const fn initial_incarnation() -> u64 {
    1
}

fn is_initial_incarnation(incarnation: &u64) -> bool {
    *incarnation == initial_incarnation()
}

impl Member {
    pub(crate) fn valid_metadata(&self) -> bool {
        self.incarnation > 0
            && crate::replication::valid_control_endpoints(&self.control_endpoints)
            && crate::replication::valid_control_endpoints(self.api_address.as_slice())
            && self
                .leaf_spki
                .as_deref()
                .is_none_or(crate::replication::valid_pin)
            && self.addresses.as_ref().is_none_or(|addresses| {
                addresses.len() <= 4
                    && addresses
                        .iter()
                        .all(|address| address.parse::<std::net::SocketAddr>().is_ok())
            })
    }

    pub(crate) fn incarnation(&self) -> u64 {
        self.incarnation
    }

    pub(crate) fn from_peer(peer: &crate::replication::Peer) -> Self {
        Self {
            node_id: peer.identity.node_id,
            addresses: (!peer.addresses.is_empty())
                .then(|| peer.addresses.iter().map(ToString::to_string).collect()),
            incarnation: peer.identity.incarnation,
            ca: None,
            control_endpoints: Vec::new(),
            api_address: None,
            leaf_spki: None,
        }
    }

    pub(crate) fn peer(&self, local: crate::replication::PeerIdentity) -> crate::replication::Peer {
        crate::replication::Peer {
            identity: crate::replication::PeerIdentity {
                node_id: self.node_id,
                incarnation: self.incarnation,
                ..local
            },
            addresses: self
                .addresses
                .iter()
                .flatten()
                .filter_map(|addr| addr.parse().ok())
                .collect(),
        }
    }
}

pub(crate) async fn initialize(raft: &Node, member: Member) -> Result<(), crate::OpenError> {
    raft.initialize(BTreeMap::from([(member.node_id, member)]))
        .await
        .map_err(|_| crate::OpenError::RaftStartup)
}

/// An internal clock tick, the only command that moves committed time.
pub(crate) fn is_tick(Command::V2(command): &Command) -> bool {
    command.actor == canaveral_domain::Actor::Internal
        && matches!(
            command.mutation,
            canaveral_domain::Mutation::AdvanceClock { .. }
        )
}

/// The membership of main's standalone store: exactly one voter, no
/// learners, no joint change.
fn standalone(membership: &Membership) -> bool {
    let membership = membership.membership();
    membership.get_joint_config().len() == 1
        && membership.voter_ids().count() == 1
        && membership.nodes().count() == 1
}

pub(crate) async fn is_only_voter(raft: &Node, id: Uuid) -> Result<bool, crate::OpenError> {
    raft.with_raft_state(move |state| state.membership_state.effective().voter_ids().eq([id]))
        .await
        .map_err(|_| crate::OpenError::RaftStartup)
}

pub(crate) async fn sole_voter(raft: &Node, id: Uuid) -> StorageResult<bool> {
    raft.with_raft_state(move |state| {
        [
            state.membership_state.committed(),
            state.membership_state.effective(),
        ]
        .into_iter()
        .all(|membership| standalone(membership) && membership.voter_ids().eq([id]))
    })
    .await
    .map_err(|_| StoreError::Unavailable)
}

// Diagnostic only, like `running`: no decision reads it.
pub(crate) fn has_leader(raft: &Node) -> bool {
    let metrics = raft.metrics();
    let leader = metrics.borrow_watched().current_leader;
    leader.is_some()
}

pub(crate) fn running(raft: &Node) -> bool {
    let metrics = raft.metrics();
    let metrics = metrics.borrow_watched();
    metrics.running_state.is_ok() && metrics.state != openraft::ServerState::Shutdown
}

/// Of `targets`, those that this node, leading in `term`, has not seen store
/// its log through `index`. `None` unless the metrics show this node leading
/// in `term`.
///
/// The progress is the matched log id of the leader's own replication. A
/// follower replies to an append only once the entries are flushed
/// (openraft's `IOFlushed` reply condition, which this store's `append`
/// signals after its SQLite commit), and a leader starts every term with no
/// match, so a match is this leader's confirmation in this term. Its log
/// holds every committed entry and is not truncated while it leads, so a
/// match at or past a committed entry's index means the follower stores that
/// entry. This reads acknowledged replication, not a lease or the clock.
pub(crate) fn unmatched(
    raft: &Node,
    local: Uuid,
    term: u64,
    targets: &std::collections::BTreeSet<Uuid>,
    index: u64,
) -> Option<std::collections::BTreeSet<Uuid>> {
    let metrics = raft.metrics();
    let lagging = unmatched_in(&metrics.borrow_watched(), local, term, targets, index);
    lagging
}

fn unmatched_in(
    metrics: &openraft::RaftMetrics<Types>,
    local: Uuid,
    term: u64,
    targets: &std::collections::BTreeSet<Uuid>,
    index: u64,
) -> Option<std::collections::BTreeSet<Uuid>> {
    use openraft::vote::RaftLeaderId;
    let vote = &metrics.vote;
    let leading = metrics.state == openraft::ServerState::Leader
        && vote.is_committed()
        && vote.leader_id().term() == term
        && *vote.leader_id().node_id() == local;
    let matched = metrics.replication.as_ref().filter(|_| leading)?;
    Some(
        targets
            .iter()
            .filter(|id| {
                !matched
                    .get(id)
                    .and_then(Option::as_ref)
                    .is_some_and(|log| log.index >= index)
            })
            .copied()
            .collect(),
    )
}

/// Returns once [`unmatched`] is empty. The caller bounds the wait.
pub(crate) async fn await_matched(
    raft: &Node,
    local: Uuid,
    term: u64,
    targets: &std::collections::BTreeSet<Uuid>,
    index: u64,
) {
    let mut changes = raft.metrics();
    loop {
        let done = unmatched_in(&changes.borrow_watched(), local, term, targets, index)
            .is_some_and(|lagging| lagging.is_empty());
        if done || changes.changed().await.is_err() {
            return;
        }
    }
}

pub(crate) const VOTE: &str = "vote";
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
    pub(crate) fn start(
        raft: &Node,
        db: &Database,
        threshold: Option<u64>,
        clock: Option<std::sync::Arc<dyn crate::replication::Clock>>,
    ) -> Self {
        let raft = raft.clone();
        let db = db.clone();
        let clock = clock.unwrap_or_else(|| std::sync::Arc::new(crate::replication::TokioClock));
        Self(tokio::spawn(async move {
            loop {
                clock.sleep(Duration::from_secs(2)).await;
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

pub(crate) fn durable_tail(db: &Connection) -> StorageResult<Option<LogId>> {
    let entry = db
        .query_row(
            "SELECT entry FROM raft_log ORDER BY position DESC LIMIT 1",
            [],
            |row| row.get::<_, Vec<u8>>(0),
        )
        .optional()
        .map_err(sql_error)?;
    match entry {
        Some(entry) => Ok(Some(decode::<Entry>(&entry)?.log_id)),
        None => raft_state(db, PURGED),
    }
}

pub(crate) fn authorize_storage(
    db: &Database,
    tx: &Connection,
    change: &crate::replication::DurableChange<'_>,
) -> StorageResult<()> {
    use crate::replication::{GateDecision, GateState};
    if let Some((_, gate)) = db.gate() {
        let decision = gate
            .authorize(change, &mut GateState::new(tx))
            .map_err(|_| StoreError::Unavailable)?;
        if decision != GateDecision::Allow {
            db.mark_gate_fault();
            return Err(StoreError::Unavailable);
        }
    }
    Ok(())
}

pub(crate) fn notify_storage(db: &Database, change: &crate::replication::DurableChange<'_>) {
    if let Some((_, gate)) = db.gate() {
        gate.persisted(change);
    }
}

pub(crate) fn last_applied(db: &Connection) -> StorageResult<Option<LogId>> {
    raft_state(db, APPLIED)
}

impl Backend {
    async fn fetch_entries<R: RangeBounds<u64> + Clone + Debug + Send>(
        &mut self,
        range: R,
        bounded: bool,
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
                "SELECT position, entry FROM raft_log WHERE position BETWEEN ?1 AND ?2 ORDER BY position LIMIT ?3",
            ).map_err(sql_error)?;
            let limit = if bounded { crate::replication::MAX_APPEND_ENTRIES as i64 } else { -1 };
            let mut rows = statement.query(params![start, end, limit]).map_err(sql_error)?;
            let mut size = 0;
            let mut entries: Vec<Entry> = Vec::new();
            while let Some(row) = rows.next().map_err(sql_error)? {
                let position = u64::try_from(row.get::<_, i64>(0).map_err(sql_error)?).map_err(|_| StoreError::Corrupt)?;
                let bytes = row.get_ref(1).map_err(sql_error)?.as_blob().map_err(|_| StoreError::Corrupt)?;
                size += bytes.len();
                if bounded && !entries.is_empty() && size > crate::replication::MAX_APPEND_BYTES - 4096 {
                    break;
                }
                let entry: Entry = decode(bytes)?;
                if entry.log_id.index != position || entries.last().is_some_and(|last| last.log_id.index + 1 != position) {
                    return Err(StoreError::Corrupt);
                }
                entries.push(entry);
            }
            Ok(entries)
        }).await.map_err(io_error)
    }
}

impl RaftLogReader<Types> for Backend {
    async fn try_get_log_entries<R: RangeBounds<u64> + Clone + Debug + Send>(
        &mut self,
        range: R,
    ) -> io::Result<Vec<Entry>> {
        self.fetch_entries(range, false).await
    }

    async fn limited_get_log_entries(&mut self, start: u64, end: u64) -> io::Result<Vec<Entry>> {
        self.fetch_entries(start..end, true).await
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

    async fn save_committed(&mut self, upto: Option<LogId>) -> io::Result<()> {
        let Some(upto) =
            upto.filter(|_| self.0.renewal_commit_pending() || self.0.loss_commit_pending())
        else {
            return Ok(());
        };
        let database = self.0.clone();
        self.0
            .run(move |handle| {
                let tx = handle.connection.transaction().map_err(sql_error)?;
                let renewal_pending = database.renewal_commit_pending();
                let renewal_pending =
                    renewal_pending && crate::replication::renewal::committed(&tx, upto)?;
                let (loss_pending, _covered_loss) = if database.loss_commit_pending() {
                    crate::replication::loss_history::committed(&tx, &database, upto)?
                } else {
                    (false, false)
                };
                #[cfg(test)]
                if let Some(fault) = handle.fault.as_ref().filter(|_| _covered_loss) {
                    fault.reach(crate::tests::Point::BeforeLossMatchCommit);
                }
                tx.commit().map_err(sql_error)?;
                database.set_renewal_commit_pending(renewal_pending);
                database.set_loss_commit_pending(loss_pending);
                #[cfg(test)]
                if let Some(fault) = handle.fault.as_ref().filter(|_| _covered_loss) {
                    fault.reach(crate::tests::Point::AfterLossMatchCommit);
                }
                #[cfg(test)]
                if let Some(fault) = &handle.fault {
                    fault.reach(crate::tests::Point::AfterRenewalCommit);
                }
                Ok(())
            })
            .await
            .map_err(io_error)
    }

    async fn read_committed(&mut self) -> io::Result<Option<LogId>> {
        self.0
            .run(|handle| {
                let connection = &handle.connection;
                Ok(
                    crate::replication::renewal::recover_committed(connection)?.max(
                        crate::replication::loss_history::recover_committed(connection)?,
                    ),
                )
            })
            .await
            .map_err(io_error)
    }

    async fn save_vote(&mut self, vote: &Vote) -> io::Result<()> {
        let vote = *vote;
        let db = self.0.clone();
        self.0
            .run(move |handle| {
                let tx = handle.connection.transaction().map_err(sql_error)?;
                let change = if let Some((local, _)) = db.gate() {
                    let candidate = vote.leader_id().node_id;
                    let candidate_last = if candidate == local.node_id {
                        Some(durable_tail(&tx)?)
                    } else {
                        db.candidate_last(vote)
                    };
                    let change = crate::replication::vote_change(*local, vote, candidate_last);
                    authorize_storage(&db, &tx, &change)?;
                    Some(change)
                } else {
                    None
                };
                save_raft_state(&tx, VOTE, &vote)?;
                tx.commit().map_err(sql_error)?;
                if let Some(change) = change {
                    notify_storage(&db, &change);
                }
                Ok(())
            })
            .await
            .map_err(io_error)
    }

    async fn append<I>(&mut self, entries: I, callback: IOFlushed<Types>) -> io::Result<()>
    where
        I: IntoIterator<Item = Entry> + Send,
        I::IntoIter: Send,
    {
        let entries: Vec<_> = entries.into_iter().collect();
        let db = self.0.clone();
        let written = self
            .0
            .run(move |handle| {
                #[cfg(test)]
                let fault = handle.fault.as_ref().filter(|_| {
                    entries
                        .iter()
                        .any(|e| matches!(e.payload, Payload::Normal(_)))
                });
                #[cfg(test)]
                if let Some(fault) = fault {
                    fault.reach(crate::tests::Point::BeforeAppend);
                }
                #[cfg(test)]
                if let Some(fault) = handle.fault.as_ref().filter(|_| {
                    entries.iter().any(|entry| {
                        matches!(entry.payload, Payload::Membership(_) | Payload::Control(..))
                    })
                }) {
                    fault.reach(crate::tests::Point::BeforeMembershipAppend);
                }
                let tx = handle.connection.transaction().map_err(sql_error)?;
                let gate_entries = db
                    .gate()
                    .map(|_| crate::replication::gate_entries(&entries));
                let change = if let Some(((local, gate), gate_entries)) =
                    db.gate().zip(gate_entries.as_ref())
                {
                    let previous = durable_tail(&tx)?;
                    if !crate::replication::loss_history::admit(
                        &tx,
                        &db,
                        gate.as_ref(),
                        previous,
                        &entries,
                        None,
                    )? {
                        db.mark_gate_fault();
                        return Err(StoreError::Unavailable);
                    }
                    let change = crate::replication::DurableChange::Append {
                        local: *local,
                        previous: previous
                            .as_ref()
                            .map(crate::replication::LogPosition::from_log_id),
                        entries: gate_entries,
                    };
                    authorize_storage(&db, &tx, &change)?;
                    Some(change)
                } else {
                    None
                };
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
                    for entry in &entries {
                        if entry.log_id.index != next {
                            return Err(StoreError::Corrupt);
                        }
                        statement
                            .execute(params![crate::database::sql_index(next)?, encode(entry)?])
                            .map_err(sql_error)?;
                        next += 1;
                    }
                }
                let staged = crate::replication::renewal::appended(&tx, &db, &entries)?;
                let loss_staged = db.gate().is_some_and(|(_, gate)| {
                    entries.iter().any(|entry| {
                        matches!(
                            crate::replication::loss_history::classified(gate.as_ref(), entry),
                            Some((
                                _,
                                crate::replication::LeaderCommandPhase::Confirmation { .. },
                                _
                            ))
                        )
                    })
                });
                tx.commit().map_err(sql_error)?;
                if staged {
                    db.set_renewal_commit_pending(true);
                }
                if loss_staged {
                    db.set_loss_commit_pending(true);
                }
                if let Some(change) = change {
                    notify_storage(&db, &change);
                }
                if let Some(entry) = entries.last() {
                    db.append_flushed(entry.log_id);
                }
                #[cfg(test)]
                if let Some(fault) = handle.fault.as_ref().filter(|_| {
                    entries.iter().any(|entry| {
                        matches!(&entry.payload, Payload::Control(_, effect)
                        if effect.step == crate::replication::MembershipStep::Joint)
                    })
                }) {
                    fault.reach(crate::tests::Point::AfterJointFlush);
                }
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
        let db = self.0.clone();
        self.0
            .run(move |handle| {
                let tx = handle.connection.transaction().map_err(sql_error)?;
                let boundary = keep.map(|id| id.index);
                if last_applied(&tx)?.map(|id| id.index) > boundary {
                    return Err(StoreError::Corrupt);
                }
                let change = crate::replication::DurableChange::Truncate {
                    keep: keep
                        .as_ref()
                        .map(crate::replication::LogPosition::from_log_id),
                };
                authorize_storage(&db, &tx, &change)?;
                if let Some(index) = boundary {
                    tx.execute(
                        "DELETE FROM raft_log WHERE position > ?1",
                        [crate::database::sql_index(index)?],
                    )
                    .map_err(sql_error)?;
                } else {
                    tx.execute("DELETE FROM raft_log", []).map_err(sql_error)?;
                }
                crate::replication::loss_history::truncate_evidence(&tx, boundary)?;
                if db.renewal_commit_pending() {
                    crate::replication::renewal::truncate(&tx, boundary)?;
                }
                tx.commit().map_err(sql_error)?;
                notify_storage(&db, &change);
                Ok(())
            })
            .await
            .map_err(io_error)
    }

    async fn purge(&mut self, through: LogId) -> io::Result<()> {
        let db = self.0.clone();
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
                if through.index > covered.index
                    || through > covered
                    || crate::replication::loss_retention::blocks_compaction(&tx, through.index)?
                {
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
                let change = crate::replication::DurableChange::Purge {
                    through: crate::replication::LogPosition::from_log_id(&through),
                };
                authorize_storage(&db, &tx, &change)?;
                tx.execute(
                    "DELETE FROM raft_log WHERE position <= ?1",
                    [crate::database::sql_index(through.index)?],
                )
                .map_err(sql_error)?;
                crate::replication::loss_history::discard_evidence(&tx, through.index)?;
                // Associate the purge boundary with the current durable publication.
                save_raft_state(&tx, SNAPSHOT_META, &meta)?;
                save_raft_state(&tx, PURGED, &through)?;
                #[cfg(test)]
                if let Some(fault) = &handle.fault {
                    fault.reach(crate::tests::Point::SnapshotPurge);
                }
                tx.commit().map_err(sql_error)?;
                notify_storage(&db, &change);
                Ok(())
            })
            .await
            .map_err(io_error)
    }
}

fn apply_domain_command(
    database: &Database,
    tx: &Connection,
    mut rows: Rows<'_>,
    command: Command,
    loss: Option<(
        &dyn crate::replication::ConsensusGate,
        &crate::replication::LossApplyEvidence,
    )>,
) -> StorageResult<Outcome> {
    if !database.is_replicated() {
        return apply(&mut rows, command);
    }
    let effect = database.membership_domain_effect();
    let retirement = database
        .gate()
        .and_then(|(_, gate)| gate.retired_renewal_execution_key(&command));
    let terminal_work = canaveral_domain::terminal_remote_work(&command);
    tx.execute_batch("SAVEPOINT control_command")
        .map_err(sql_error)?;
    rows.track_node_writes();
    let custom = loss
        .map(|(gate, evidence)| gate.apply_loss_command(evidence, &command, &mut rows))
        .transpose()?
        .flatten();
    if let Some(outcome @ Outcome::V1(Applied::Rejected(_))) = custom {
        tx.execute_batch("ROLLBACK TO control_command; RELEASE control_command")
            .map_err(sql_error)?;
        return Ok(outcome);
    }
    let outcome = match custom {
        Some(outcome) => outcome,
        None => apply(&mut rows, command)?,
    };
    if let Some(code) =
        crate::replication::node_write_rejection(tx, database.marker(), &rows, effect)?
    {
        tx.execute_batch("ROLLBACK TO control_command; RELEASE control_command")
            .map_err(sql_error)?;
        return Ok(Applied::Rejected(code).into());
    }
    tx.execute_batch("RELEASE control_command")
        .map_err(sql_error)?;
    if !matches!(outcome, Outcome::V1(Applied::Rejected(_))) {
        let retirement = match terminal_work {
            Some(work) => canaveral_domain::retired_container_execution(&rows, work)?,
            None => retirement,
        };
        if let Some(key) = retirement {
            crate::replication::renewal::retire(tx, key)?;
        }
    }
    Ok(outcome)
}

impl RaftStateMachine<Types> for Backend {
    type SnapshotData = snapshot::SnapshotFile;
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
        #[cfg(test)]
        let control_step = entries.iter().find_map(|(entry, _)| match &entry.payload {
            Payload::Control(_, effect) => Some(effect.step),
            _ => None,
        });
        let database = self.0.clone();
        let trust_changed = entries.iter().any(|(entry, _)| {
            matches!(
                entry.payload,
                Payload::Membership(_)
                    | Payload::Control(..)
                    | Payload::Normal(
                        Prepared::MembershipIntent(_) | Prepared::MembershipAbort { .. }
                    )
            )
        });
        let marker = self.0.marker();
        let replayable = self.0.gate().is_some_and(|(_, gate)| {
            entries.iter().all(|(entry, _)| {
                matches!(&entry.payload, Payload::Normal(Prepared::Command { command, .. })
                    if gate.retired_renewal_execution_key(command).is_none()
                        && canaveral_domain::terminal_remote_work(command).is_none())
            })
        });
        #[cfg(test)]
        let reply_delay = entries
            .iter()
            .any(|(entry, _)| matches!(entry.payload, Payload::Membership(_)))
            .then(|| self.0.membership_reply_delay())
            .filter(|delay| !delay.is_zero());
        let responses = self
            .0
            .run(move |handle| {
                let first = entries[0].0.log_id.index;
                let last = entries.last().expect("nonempty apply").0.log_id.index;
                let resolve_pins = database.gate().is_some()
                    && crate::replication::loss_history::pins_in(&handle.connection, first, last)?;
                // Even a conflicting ordinary command can resolve a possible
                // loss slot. Every voter's reported apply through that slot
                // must survive power loss, including on voters with no pin.
                let replayable = replayable && !resolve_pins && !database.has_loss_prefix_hold();
                if replayable {
                    let through = entries.last().expect("nonempty apply").0.log_id;
                    if durable_tail(&handle.connection)?.is_none_or(|tail| tail.index < through.index || tail < through) {
                        return Err(StoreError::Corrupt);
                    }
                    handle.connection.pragma_update(None, "synchronous", "NORMAL").map_err(sql_error)?;
                }
                let result = (|| {
                let tx = handle.connection.transaction().map_err(sql_error)?;
                let mut previous = last_applied(&tx)?;
                let mut pending = crate::replication::pending(&tx)?;
                let mut changed_pending = false;
                let mut retention_changed = false;
                let mut responses = Vec::with_capacity(entries.len());
                for (entry, responder) in entries {
                    if previous.map_or(0, |id| id.index + 1) != entry.log_id.index {
                        return Err(StoreError::Corrupt);
                    }
                    if resolve_pins {
                        crate::replication::loss_history::resolve(&tx, entry.log_id.index)?;
                    }
                    if pending.as_ref().is_some_and(|pending| {
                        matches!(entry.payload, Payload::Membership(_) | Payload::Control(..))
                            || !crate::replication::pending_survives(pending, entry.log_id)
                    }) {
                        pending = None;
                        changed_pending = true;
                    }
                    let roster_may_change = matches!(
                        entry.payload,
                        Payload::Membership(_) | Payload::Control(..)
                            | Payload::Normal(Prepared::MembershipIntent(_) | Prepared::MembershipAbort { .. })
                    );
                    let outcome = match entry.payload {
                        Payload::Normal(Prepared::Command { command, forwarded_by }) => {
                            let admitted = match forwarded_by {
                                // Replicated ticks require a confirmed leader command.
                                None if is_tick(&command) && database.is_replicated() => false,
                                None if is_tick(&command) => {
                                    let membership: Option<Membership> =
                                        raft_state(&tx, MEMBERSHIP)?;
                                    membership.is_some_and(|membership| standalone(&membership))
                                }
                                None => true,
                                Some(peer) => {
                                    let membership: Membership = raft_state(&tx, MEMBERSHIP)?
                                        .ok_or(StoreError::Corrupt)?;
                                    crate::replication::admission::permitted(
                                        &command,
                                        peer,
                                        &membership,
                                    )
                                }
                            };
                            Some(if database.gate().is_some_and(|(_, gate)| gate.requires_leader_proof(&command) || gate.requires_single_voter(&command) || gate.is_renewal(&command) || gate.loss_subject(&command).is_some()) {
                                // A command that needs leader proof applies
                                // only through its confirmation entry.
                                crate::replication::rejected_leader_command()
                            } else if admitted {
                                let outcome = apply_domain_command(&database, &tx, Rows::new(&tx, #[cfg(test)] handle.fault.as_ref()), *command, None)?;
                                // Every test checks the whole ephemeral state
                                // after each command, as the domain does.
                                #[cfg(test)]
                                crate::tests::assert_ephemeral_invariants(&tx, &outcome);
                                outcome
                            } else {
                                // The forwarding member lost the authority it
                                // was admitted with. Nothing applies.
                                Applied::Rejected(ErrorCode::Forbidden).into()
                            })
                        }
                        Payload::Normal(Prepared::LeaderIntent(request)) => {
                            if database.gate().is_some_and(|(_, gate)| gate.loss_subject(&request.command).is_some()) {
                                crate::replication::loss_retention::retain(&tx, entry.log_id.index)?;
                                retention_changed = true;
                            }
                            pending = crate::replication::stage(&tx, entry.log_id, marker, *request)?;
                            changed_pending = true;
                            None
                        }
                        Payload::Normal(Prepared::LeaderConfirmation { intent, request }) => {
                            let matches = crate::replication::confirmed(&tx, entry.log_id, marker, intent, &request, pending.as_ref())?;
                            let position = crate::replication::LogPosition::from_log_id(&entry.log_id);
                            if !matches {
                                if database.gate().is_some_and(|(_, gate)| gate.is_renewal(&request.command)) {
                                    crate::replication::renewal::discard_evidence(&tx, position)?;
                                }
                                Some(crate::replication::rejected_leader_command())
                            } else {
                                let (_, gate) = database.gate().ok_or(StoreError::Unavailable)?;
                                let renewal = gate.is_renewal(&request.command);
                                let loss = gate.loss_subject(&request.command);
                                let single_voter = crate::replication::single_voter_command(gate.as_ref(), &request.command);
                                if !gate.requires_leader_proof(&request.command) && !single_voter && !renewal && loss.is_none() {
                                    return Err(StoreError::Unavailable);
                                }
                                if single_voter {
                                    let membership: Membership = raft_state(&tx, MEMBERSHIP)?.ok_or(StoreError::Corrupt)?;
                                    if !matches!(membership.get_joint_config().as_slice(), [voters] if voters.len() == 1) {
                                        previous = Some(entry.log_id);
                                        responses.push((Some(crate::replication::rejected_leader_command()), responder));
                                        continue;
                                    }
                                }
                                let rows = Rows::new(&tx, #[cfg(test)] handle.fault.as_ref());
                                let loss_operation = crate::replication::loss_history::has_operation(&request.command);
                                let renewal_key = renewal.then(|| gate.renewal_execution_key(&request.command)).flatten();
                                let replay = if loss.is_some() && loss_operation {
                                    gate.lookup_loss_outcome(&request.command, &rows)?
                                } else if renewal {
                                    crate::replication::renewal::replay(&tx, renewal_key, &request)?
                                } else {
                                    None
                                };
                                let mut retained = false;
                                let outcome = if let Some(outcome) = replay {
                                    outcome
                                } else if let Some(subject) = loss {
                                    if !loss_operation || renewal
                                        || single_voter
                                        || !crate::replication::loss_history::apply_eligible(&tx, subject)?
                                        || !gate.validate_loss_target(subject, &request.command, &rows)
                                    {
                                        crate::replication::rejected_leader_command()
                                    } else {
                                        let evidence = crate::replication::loss_history::apply_evidence(
                                            &tx, &database, entry.log_id, intent, &request, subject,
                                        )?;
                                        apply_domain_command(&database, &tx, rows, request.command.clone(), Some((gate.as_ref(), &evidence)))?
                                    }
                                } else if let Some(code) = crate::replication::renewal::retention_refusal(&tx, renewal_key)? {
                                    Applied::Rejected(code).into()
                                } else {
                                    // The exact receipt size includes the domain outcome.
                                    if renewal_key.is_some() {
                                        tx.execute_batch("SAVEPOINT keyed_renewal").map_err(sql_error)?;
                                    }
                                    let mut quota_refused = false;
                                    let mut outcome = apply_domain_command(&database, &tx, rows, request.command.clone(), None)?;
                                    if renewal && !matches!(outcome, Outcome::V1(Applied::Rejected(_))) {
                                        retained = crate::replication::renewal::applied(
                                            &tx, &database, intent,
                                            position, &request, &outcome, renewal_key,
                                        )?;
                                        if !retained {
                                            tx.execute_batch("ROLLBACK TO keyed_renewal").map_err(sql_error)?;
                                            quota_refused = true;
                                            outcome = Applied::Rejected(canaveral_domain::ErrorCode::ReceiptQuotaExceeded).into();
                                        }
                                    }
                                    if renewal_key.is_some() {
                                        tx.execute_batch("RELEASE keyed_renewal").map_err(sql_error)?;
                                    }
                                    if !quota_refused {
                                        gate.apply_leader_command(
                                            request.authority,
                                            crate::replication::LogPosition::from_log_id(&entry.log_id),
                                            &request.command,
                                            &outcome,
                                            &mut crate::replication::GateState::new(&tx),
                                        ).map_err(|_| StoreError::Unavailable)?;
                                    }
                                    outcome
                                };
                                if renewal && !retained {
                                    crate::replication::renewal::discard_evidence(&tx, position)?;
                                }
                                pending = None;
                                changed_pending = true;
                                Some(outcome)
                            }
                        }
                        Payload::Normal(Prepared::ReleaseLossRetention(release)) => {
                            crate::replication::loss_retention::apply_release(&tx, entry.log_id, *release)?;
                            retention_changed = true;
                            None
                        }
                        Payload::Normal(Prepared::ArchiveTrust(archive)) => {
                            crate::replication::apply_trust_archive(&tx, *archive)?;
                            None
                        }
                        Payload::Normal(Prepared::MembershipAbort {
                            operation_id,
                            intent_position,
                        }) => {
                            crate::replication::abort_control_intent(
                                &tx, entry.log_id, operation_id, intent_position,
                            )?;
                            None
                        }
                        Payload::Normal(Prepared::MembershipIntent(intent)) => {
                            let eligible = crate::replication::commit_control_intent(
                                &tx, entry.log_id, marker, *intent, database.membership_domain_effect(),
                            )?;
                            (!eligible).then(|| Applied::Rejected(ErrorCode::Forbidden).into())
                        }
                        Payload::Membership(ref membership) | Payload::Control(ref membership, _) => {
                            let effect = match entry.payload {
                                Payload::Control(_, ref effect) => Some(effect),
                                _ => None,
                            };
                            let stored = Membership::new(Some(entry.log_id), membership.clone());
                            let prior = if let Some(effect) = effect {
                                let handler = database.membership_domain_effect();
                                if effect.domain_effect.as_deref() != handler.map(|handler| handler.version()) {
                                    return Err(StoreError::Corrupt);
                                }
                                handler.map(|handler| {
                                    crate::replication::applied_trust(&tx, marker).map(|trust| (handler, trust))
                                }).transpose()?
                            } else {
                                None
                            };
                            crate::replication::apply_control_membership(&tx, marker, &stored, effect)?;
                            save_raft_state(&tx, MEMBERSHIP, &stored)?;
                            if let Some((handler, prior)) = prior {
                                let after = crate::replication::applied_trust(&tx, marker)?;
                                let position = crate::replication::LogPosition::from_log_id(&entry.log_id);
                                let mut rows = Rows::new(&tx, #[cfg(test)] handle.fault.as_ref());
                                for (id, (identity, _)) in prior.issuers {
                                    if !after.issuers.contains_key(&id) {
                                        handler.remove_control_authority(&mut rows, identity, position)?;
                                    }
                                }
                            }
                            if entry.log_id.index == 0 {
                                tx.execute("UPDATE identity SET bootstrap_pending = 0 WHERE bootstrap_pending = 1", []).map_err(sql_error)?;
                            }
                            None
                        }
                        Payload::Blank => None,
                        Payload::ControlProposal(_) => return Err(StoreError::Corrupt),
                    };
                    if roster_may_change {
                        crate::replication::renewal::observe_applied(&tx, &database)?;
                    }
                    previous = Some(entry.log_id);
                    responses.push((outcome, responder));
                }
                if changed_pending {
                    crate::replication::save_pending(&tx, &pending)?;
                }
                save_raft_state(&tx, APPLIED, &previous.ok_or(StoreError::Corrupt)?)?;
                #[cfg(test)]
                if let Some(fault) = handle.fault.as_ref() {
                    if control_step == Some(crate::replication::MembershipStep::Final) {
                        fault.reach(crate::tests::Point::BeforeFinalCommit);
                    }
                }
                #[cfg(test)]
                if let Some(fault) = handle.fault.as_ref().filter(|_| resolve_pins) {
                    fault.reach(crate::tests::Point::BeforeLossResolutionCommit);
                }
                let held = retention_changed.then(|| {
                    crate::replication::loss_retention::blocks_compaction(&tx, u64::MAX)
                }).transpose()?;
                tx.commit().map_err(sql_error)?;
                if let Some(held) = held {
                    database.set_loss_prefix_held(held);
                }
                #[cfg(test)]
                if let Some(fault) = handle.fault.as_ref().filter(|_| resolve_pins) {
                    fault.reach(crate::tests::Point::AfterLossResolutionCommit);
                }
                if trust_changed {
                    database.reconcile_trust(&handle.connection)?;
                }

                #[cfg(test)]
                if let Some(fault) = handle.fault.as_ref() {
                    match control_step {
                        Some(crate::replication::MembershipStep::Joint) => fault.reach(crate::tests::Point::AfterJointCommit),
                        Some(crate::replication::MembershipStep::Final) => fault.reach(crate::tests::Point::AfterFinalCommit),
                        _ => {}
                    }
                }
                #[cfg(test)]
                if let Some(fault) = handle
                    .fault
                    .as_ref()
                    .filter(|_| responses.iter().any(|(outcome, _)| outcome.is_some()))
                {
                    fault.reach(crate::tests::Point::AfterApply);
                }
                Ok(responses)
                })();
                if replayable {
                    // The writer is still held. Votes, log, membership, purge
                    // and snapshot transactions can only start after FULL.
                    handle.connection.pragma_update(None, "synchronous", "FULL").map_err(sql_error)?;
                }
                result
            })
            .await
            .map_err(io_error)?;
        #[cfg(test)]
        if let Some(delay) = reply_delay {
            tokio::time::sleep(delay).await;
        }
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
        data: snapshot::SnapshotFile,
    ) -> io::Result<()> {
        snapshot::install(&self.0, meta.clone(), data).await
    }

    async fn get_current_snapshot(&mut self) -> io::Result<Option<snapshot::Snapshot>> {
        snapshot::current(&self.0).await
    }
}

impl RaftSnapshotBuilder<Types> for snapshot::Builder {
    type SnapshotData = snapshot::SnapshotFile;

    async fn build_snapshot(&mut self) -> io::Result<snapshot::Snapshot> {
        match self {
            Self::Ready(snapshot) => snapshot
                .take()
                .ok_or_else(|| io::Error::other("snapshot builder already consumed")),
            Self::Required(db) => snapshot::build(db).await,
        }
    }
}

pub(crate) fn io_error(error: StoreError) -> io::Error {
    match error {
        StoreError::Corrupt => {
            io::Error::new(io::ErrorKind::InvalidData, "invalid durable store data")
        }
        StoreError::Unavailable => io::Error::other("durable store unavailable"),
        StoreError::LossRetentionFull => io::Error::other(crate::replication::loss_retention::Full),
    }
}

/// A domain command in the log, with the replication member that forwarded
/// it. Serialize it, but never render it into Raft diagnostics.
#[derive(Clone, serde::Serialize, serde::Deserialize)]
#[serde(from = "EncodedCommand", into = "EncodedCommand")]
pub(crate) enum Prepared {
    Command {
        command: Box<Command>,
        forwarded_by: Option<crate::replication::PeerIdentity>,
    },
    LeaderIntent(Box<crate::replication::LeaderCommand>),
    LeaderConfirmation {
        intent: crate::replication::LogPosition,
        request: Box<crate::replication::LeaderCommand>,
    },
    MembershipIntent(Box<crate::replication::MembershipIntent>),
    ArchiveTrust(Box<crate::replication::TrustCheckpointArchive>),
    ReleaseLossRetention(Box<crate::replication::loss_retention::Release>),
    MembershipAbort {
        operation_id: Uuid,
        intent_position: crate::replication::LogPosition,
    },
}

impl Prepared {
    pub(crate) fn local(command: Command) -> Self {
        Self::Command {
            command: Box::new(command),
            forwarded_by: None,
        }
    }
}

/// A local command keeps the bare command encoding.
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(untagged)]
enum EncodedCommand {
    Forwarded {
        forwarded_by: crate::replication::PeerIdentity,
        command: Command,
    },
    Local(Command),
    LeaderIntent {
        leader_intent: Box<crate::replication::LeaderCommand>,
    },
    LeaderConfirmation {
        leader_confirmation: (
            crate::replication::LogPosition,
            Box<crate::replication::LeaderCommand>,
        ),
    },
    ArchiveTrust {
        archive_trust: Box<crate::replication::TrustCheckpointArchive>,
    },
    ReleaseLossRetention {
        release_loss_retention: Box<crate::replication::loss_retention::Release>,
    },
    MembershipAbort {
        membership_abort: (Uuid, crate::replication::LogPosition),
    },
    MembershipIntent {
        membership_intent: Box<crate::replication::MembershipIntent>,
    },
}

impl From<EncodedCommand> for Prepared {
    fn from(encoded: EncodedCommand) -> Self {
        match encoded {
            EncodedCommand::Forwarded {
                forwarded_by,
                command,
            } => Self::Command {
                command: Box::new(command),
                forwarded_by: Some(forwarded_by),
            },
            EncodedCommand::Local(command) => Self::local(command),
            EncodedCommand::LeaderIntent { leader_intent } => Self::LeaderIntent(leader_intent),
            EncodedCommand::LeaderConfirmation {
                leader_confirmation: (intent, request),
            } => Self::LeaderConfirmation { intent, request },
            EncodedCommand::ArchiveTrust { archive_trust } => Self::ArchiveTrust(archive_trust),
            EncodedCommand::ReleaseLossRetention {
                release_loss_retention,
            } => Self::ReleaseLossRetention(release_loss_retention),
            EncodedCommand::MembershipAbort {
                membership_abort: (operation_id, intent_position),
            } => Self::MembershipAbort {
                operation_id,
                intent_position,
            },
            EncodedCommand::MembershipIntent { membership_intent } => {
                Self::MembershipIntent(membership_intent)
            }
        }
    }
}

impl From<Prepared> for EncodedCommand {
    fn from(prepared: Prepared) -> Self {
        match prepared {
            Prepared::Command {
                command,
                forwarded_by: Some(forwarded_by),
            } => Self::Forwarded {
                forwarded_by,
                command: *command,
            },
            Prepared::Command {
                command,
                forwarded_by: None,
            } => Self::Local(*command),
            Prepared::LeaderIntent(leader_intent) => Self::LeaderIntent { leader_intent },
            Prepared::LeaderConfirmation { intent, request } => Self::LeaderConfirmation {
                leader_confirmation: (intent, request),
            },
            Prepared::ArchiveTrust(archive_trust) => Self::ArchiveTrust { archive_trust },
            Prepared::ReleaseLossRetention(release_loss_retention) => Self::ReleaseLossRetention {
                release_loss_retention,
            },
            Prepared::MembershipAbort {
                operation_id,
                intent_position,
            } => Self::MembershipAbort {
                membership_abort: (operation_id, intent_position),
            },
            Prepared::MembershipIntent(membership_intent) => {
                Self::MembershipIntent { membership_intent }
            }
        }
    }
}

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
