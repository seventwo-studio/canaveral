use super::{
    control::{control_state, trust_configuration},
    Configuration, LeaderCommand, LeaderCommandAuthority, LeaderCommandReceipt, LogPosition,
    PeerIdentity, Replication, Revision,
};
use crate::{
    database::{decode, encode, raft_state, save_raft_state, sql_error, sql_index},
    raft::{Entry, LogId, Membership, Payload, Prepared, Types, Vote, MEMBERSHIP, VOTE},
    records::Rows,
    Database, SqliteStore,
};
use canaveral_domain::{Actor, Applied, Command, ErrorCode, Outcome, StorageResult, StoreError};
use openraft::{vote::RaftLeaderId, RaftState, ReadPolicy};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use uuid::Uuid;

const STATE: &str = "renewal";
const HISTORY: &str = "renewal_history";
const RETAINED_CONFIRMATIONS: usize = 64;
const MAX_CONFIRMATION_BYTES: usize = 16 * 1024;
/// Full, exact receipts retained for at most this many active executions.
pub const MAX_ACTIVE_RENEWAL_CONFIRMATIONS: usize = 512;

/// A local suspend-counting clock sample. Replace the origin after reboot or
/// whenever continuity of the elapsed clock cannot be established.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct RenewalInstant {
    pub origin: Uuid,
    pub elapsed_nanos: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct RenewalCutoff {
    pub through: LogPosition,
    pub at: RenewalInstant,
}

/// The exact confirmation and the current-term quorum frontier that covers it.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct RenewalCommitEvidence {
    pub issuer: PeerIdentity,
    pub committing_term: u64,
    pub membership: Revision,
    pub confirmation: LogPosition,
    pub committed_through: LogPosition,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RenewalError {
    Unavailable,
    SigningLaneTimeout,
    RenewalMembershipChanged,
    ClockUnavailable,
    ConfirmationUnavailable,
}

#[derive(Eq, PartialEq, Serialize, Deserialize)]
struct Roster {
    raft: Membership,
    control: Configuration,
}

#[derive(Clone, Serialize, Deserialize)]
struct Grant {
    authority: LeaderCommandAuthority,
    intent: LogPosition,
    confirmation: LogPosition,
    command: Command,
    outcome: Outcome,
}

impl Grant {
    fn receipt(&self) -> LeaderCommandReceipt {
        LeaderCommandReceipt {
            authority: self.authority,
            intent: self.intent,
            applied: self.confirmation,
            outcome: self.outcome.clone(),
        }
    }

    fn bounded(&self) -> bool {
        super::wire::encode(self, MAX_CONFIRMATION_BYTES).is_ok()
    }
}

/// Replicated confirmation history. Local clock samples and local quorum
/// attribution stay outside snapshots.
#[derive(Default, Clone, Serialize, Deserialize)]
pub(crate) struct History {
    recent: VecDeque<Grant>,
    active: BTreeMap<Uuid, Grant>,
}

impl History {
    pub(crate) fn valid(&self, marker: crate::StoreMarker, through: LogId) -> bool {
        if self.recent.len() > RETAINED_CONFIRMATIONS
            || self.active.len() > MAX_ACTIVE_RENEWAL_CONFIRMATIONS
            || self.active.keys().any(Uuid::is_nil)
        {
            return false;
        }
        let mut previous = None;
        if !self.recent.iter().enumerate().all(|(offset, grant)| {
            previous
                .replace(grant.confirmation.index)
                .is_none_or(|index| index < grant.confirmation.index)
                && !self.recent.iter().take(offset).any(|prior| {
                    prior.authority.term == grant.authority.term && prior.command == grant.command
                })
        }) {
            return false;
        }
        let mut positions = BTreeSet::new();
        self.recent.iter().chain(self.active.values()).all(|grant| {
            let Command::V2(body) = &grant.command;
            let position = grant.confirmation;
            positions.insert(position.index)
                && position.index <= through.index
                && position.term <= through.committed_leader_id().term
                && grant.intent.index < position.index
                && grant.authority.membership.index < grant.intent.index
                && position.leader == grant.authority.leader.node_id
                && grant.intent.leader == position.leader
                && position.term == grant.authority.term
                && grant.intent.term == position.term
                && grant.authority.leader.installation_id == marker.installation_id
                && grant.authority.leader.epoch == marker.epoch
                && grant.authority.leader.valid()
                && body.actor == Actor::Internal
                && !matches!(grant.outcome, Outcome::V1(Applied::Rejected(_)))
                && grant.bounded()
        })
    }

    fn positions(&self) -> BTreeMap<u64, LogPosition> {
        self.recent
            .iter()
            .chain(self.active.values())
            .map(|grant| (grant.confirmation.index, grant.confirmation))
            .collect()
    }
}

pub(crate) fn history(tx: &Connection) -> StorageResult<History> {
    let mut statement = tx
        .prepare("SELECT execution_id, grant FROM renewal_confirmations")
        .map_err(sql_error)?;
    let records = statement
        .query_map([], |row| {
            Ok((row.get::<_, Vec<u8>>(0)?, row.get::<_, Vec<u8>>(1)?))
        })
        .map_err(sql_error)?;
    let active = records
        .map(|record| {
            let (key, grant) = record.map_err(sql_error)?;
            Ok((
                Uuid::from_slice(&key).map_err(|_| StoreError::Corrupt)?,
                decode(&grant)?,
            ))
        })
        .collect::<StorageResult<_>>()?;
    Ok(History {
        recent: recent(tx)?,
        active,
    })
}

fn recent(tx: &Connection) -> StorageResult<VecDeque<Grant>> {
    Ok(raft_state(tx, HISTORY)?.unwrap_or_default())
}

fn active_grant(tx: &Connection, key: Uuid) -> StorageResult<Option<Grant>> {
    let bytes: Option<Vec<u8>> = tx
        .query_row(
            "SELECT grant FROM renewal_confirmations WHERE execution_id = ?1",
            [key.as_bytes().as_slice()],
            |row| row.get(0),
        )
        .optional()
        .map_err(sql_error)?;
    bytes.as_deref().map(decode).transpose()
}

fn confirmation_at(tx: &Connection, position: LogPosition) -> StorageResult<Option<Grant>> {
    let bytes: Option<Vec<u8>> = tx
        .query_row(
            "SELECT grant FROM renewal_confirmations WHERE position = ?1",
            [sql_index(position.index)?],
            |row| row.get(0),
        )
        .optional()
        .map_err(sql_error)?;
    if let Some(grant) = bytes.as_deref().map(decode::<Grant>).transpose()? {
        return Ok((grant.confirmation == position).then_some(grant));
    }
    Ok(recent(tx)?
        .into_iter()
        .find(|grant| grant.confirmation == position))
}

fn exact(
    tx: &Connection,
    key: Option<Uuid>,
    term: u64,
    command: &Command,
) -> StorageResult<Option<Grant>> {
    let matches = |grant: &Grant| grant.authority.term == term && grant.command == *command;
    if let Some(key) = key {
        return Ok(active_grant(tx, key)?.filter(matches));
    }
    Ok(recent(tx)?.into_iter().find(matches))
}

pub(crate) fn retention_refusal(
    tx: &Connection,
    key: Option<Uuid>,
) -> StorageResult<Option<ErrorCode>> {
    let Some(key) = key else {
        return Ok(None);
    };
    if key.is_nil() {
        return Ok(Some(ErrorCode::InvalidRequest));
    }
    let at_capacity = tx.query_row(
        "SELECT count(*) >= ?1 AND NOT EXISTS (SELECT 1 FROM renewal_confirmations WHERE execution_id = ?2) FROM renewal_confirmations",
        params![MAX_ACTIVE_RENEWAL_CONFIRMATIONS as i64, key.as_bytes().as_slice()],
        |row| row.get::<_, bool>(0),
    ).map_err(sql_error)?;
    Ok(at_capacity.then_some(ErrorCode::ReceiptQuotaExceeded))
}

#[test]
fn active_renewal_retention_refuses_new_keys_at_bound() {
    let mut db = Connection::open_in_memory().unwrap();
    db.execute_batch(include_str!("../schema_leader_command.sql"))
        .unwrap();
    let tx = db.transaction().unwrap();
    for number in 1..=MAX_ACTIVE_RENEWAL_CONFIRMATIONS {
        tx.execute(
            "INSERT INTO renewal_confirmations VALUES (?1, ?2, x'00')",
            params![
                Uuid::from_u128(number as u128).as_bytes().as_slice(),
                number as i64
            ],
        )
        .unwrap();
    }
    assert_eq!(
        retention_refusal(&tx, Some(Uuid::from_u128(1))).unwrap(),
        None
    );
    assert_eq!(
        retention_refusal(
            &tx,
            Some(Uuid::from_u128(
                MAX_ACTIVE_RENEWAL_CONFIRMATIONS as u128 + 1
            ))
        )
        .unwrap(),
        Some(ErrorCode::ReceiptQuotaExceeded)
    );
}

fn save_active(tx: &Connection, key: Uuid, grant: &Grant) -> StorageResult<()> {
    tx.execute(
        "INSERT INTO renewal_confirmations VALUES (?1, ?2, ?3) ON CONFLICT(execution_id) DO UPDATE SET position = excluded.position, grant = excluded.grant",
        params![key.as_bytes().as_slice(), sql_index(grant.confirmation.index)?, encode(grant)?],
    ).map_err(sql_error)?;
    Ok(())
}

pub(crate) fn retire(tx: &Connection, key: Uuid) -> StorageResult<()> {
    let Some(grant) = active_grant(tx, key)? else {
        return Ok(());
    };
    tx.execute(
        "DELETE FROM renewal_confirmations WHERE execution_id = ?1",
        [key.as_bytes().as_slice()],
    )
    .map_err(sql_error)?;
    discard_evidence(tx, grant.confirmation)
}

#[derive(Default, Serialize, Deserialize)]
struct State {
    pinned: Option<Roster>,
    installed: Option<Roster>,
    membership_changed: bool,
    floor: Option<LogPosition>,
    cutoff: Option<RenewalInstant>,
    cutoff_revision: u64,
    candidates: BTreeMap<u64, LeaderCommandAuthority>,
    evidence: BTreeMap<u64, RenewalCommitEvidence>,
    recover_committed: Option<LogId>,
}

fn read(tx: &Connection) -> StorageResult<State> {
    Ok(raft_state(tx, STATE)?.unwrap_or_default())
}

fn roster(tx: &Connection, db: &Database, raft: Membership) -> StorageResult<Roster> {
    // All peer incarnations come from membership. The local marker supplies
    // the installation and epoch for the roster projection.
    let local = PeerIdentity::from_marker(db.marker(), 1);
    let control = trust_configuration(local, &raft, &control_state(tx)?);
    Ok(Roster { raft, control })
}

fn applied_roster(tx: &Connection, db: &Database) -> StorageResult<Option<Roster>> {
    raft_state(tx, MEMBERSHIP)?
        .map(|raft| roster(tx, db, raft))
        .transpose()
}

fn clock(db: &Database) -> Option<RenewalInstant> {
    db.gate()?.1.renewal_clock()
}

fn continuous(cutoff: RenewalInstant, now: RenewalInstant) -> bool {
    cutoff.origin == now.origin && cutoff.elapsed_nanos <= now.elapsed_nanos
}

enum SigningClock {
    Advanced,
    Stationary,
    Discontinuous,
}

fn signing_clock(
    before: Option<RenewalInstant>,
    cutoff: RenewalInstant,
    after: Option<RenewalInstant>,
) -> SigningClock {
    let (Some(before), Some(after)) = (before, after) else {
        return SigningClock::Discontinuous;
    };
    if !continuous(before, after) || !continuous(cutoff, after) {
        SigningClock::Discontinuous
    } else if after.elapsed_nanos == before.elapsed_nanos
        || after.elapsed_nanos == cutoff.elapsed_nanos
    {
        SigningClock::Stationary
    } else {
        SigningClock::Advanced
    }
}

fn recover(state: &mut State, now: Option<RenewalInstant>) -> bool {
    let Some(now) = now else { return false };
    // Keep the durable sample across a clock failure and same-boot restart.
    // A lower sample in that origin does not start a new wait.
    if let Some(cutoff) = state.cutoff.filter(|cutoff| cutoff.origin == now.origin) {
        return continuous(cutoff, now);
    }
    if state.floor.is_some() {
        set_cutoff(state, Some(now));
    }
    true
}

fn stamp(state: &mut State, now: Option<RenewalInstant>) {
    // If a later floor arrives while this clock is behind its last cutoff,
    // the full wait starts no earlier than when the clock catches up.
    let at = now.map(|now| match state.cutoff {
        Some(previous)
            if previous.origin == now.origin && previous.elapsed_nanos > now.elapsed_nanos =>
        {
            previous
        }
        _ => now,
    });
    set_cutoff(state, at);
}

fn set_cutoff(state: &mut State, at: Option<RenewalInstant>) {
    state.cutoff = at;
    state.cutoff_revision = state.cutoff_revision.saturating_add(1);
}

pub(super) fn loss_cutoff(
    tx: &Connection,
    sample: Option<RenewalInstant>,
    rebase: bool,
) -> StorageResult<(u64, Option<RenewalCutoff>, bool)> {
    let mut state = read(tx)?;
    let before = state.cutoff_revision;
    if rebase {
        recover(&mut state, sample);
        if state.cutoff_revision != before {
            save_raft_state(tx, STATE, &state)?;
        }
    }
    let cutoff = state
        .floor
        .zip(state.cutoff)
        .map(|(through, at)| RenewalCutoff { through, at });
    Ok((state.cutoff_revision, cutoff, state.floor.is_some()))
}

fn observe(state: &mut State, applied: Option<&Roster>) {
    if let Some(pinned) = &state.pinned {
        state.membership_changed |= applied != Some(pinned)
            || state
                .installed
                .as_ref()
                .is_some_and(|image| image != pinned);
    }
}

pub(crate) async fn startup(db: &Database) -> StorageResult<()> {
    let database = db.clone();
    db.run(move |handle| {
        let tx = handle.connection.transaction().map_err(sql_error)?;
        super::loss_history::startup(&tx, &database)?;
        if let Some(mut state) = raft_state::<State>(&tx, STATE)? {
            if state.pinned.is_some() && database.gate().is_none() {
                return Err(canaveral_domain::StoreError::Unavailable);
            }
            observe(&mut state, applied_roster(&tx, &database)?.as_ref());
            recover(&mut state, clock(&database));
            database.set_renewal_commit_pending(!state.candidates.is_empty());
            save_raft_state(&tx, STATE, &state)?;
        }
        tx.commit().map_err(sql_error)
    })
    .await
}

pub(super) fn fixed_configuration(
    tx: &Connection,
    db: &Database,
) -> StorageResult<Option<Configuration>> {
    let state = read(tx)?;
    let Some(pinned) = state.pinned else {
        return Ok(None);
    };
    if state.membership_changed
        || applied_roster(tx, db)?.as_ref() != Some(&pinned)
        || state.installed.is_some_and(|image| image != pinned)
        || control_state(tx)?.pending.is_some()
    {
        return Ok(None);
    }
    Ok(Some(pinned.control))
}

pub(super) fn roster_pinned(tx: &Connection) -> StorageResult<bool> {
    Ok(read(tx)?.pinned.is_some())
}

pub(super) async fn membership_fenced(db: &Database) -> std::io::Result<bool> {
    db.run(|handle| roster_pinned(&handle.connection))
        .await
        .map_err(crate::raft::io_error)
}

/// This also covers a suffix introduced outside the normal dispatch path.
/// Truncation does not clear a persisted refusal.
pub(crate) fn appended(tx: &Connection, db: &Database, entries: &[Entry]) -> StorageResult<bool> {
    let membership_changed = entries
        .iter()
        .any(|entry| matches!(entry.payload, Payload::Membership(_) | Payload::Control(..)));
    let candidates: Vec<_> = db
        .gate()
        .into_iter()
        .flat_map(|(local, gate)| {
            entries.iter().filter_map(|entry| {
                let Payload::Normal(Prepared::LeaderConfirmation { request, .. }) = &entry.payload
                else {
                    return None;
                };
                let at = LogPosition::from_log_id(&entry.log_id);
                (request.authority.leader == *local
                    && request.authority.term == at.term
                    && at.leader == local.node_id
                    && gate.is_renewal(&request.command))
                .then_some((at.index, request.authority))
            })
        })
        .collect();
    if candidates.is_empty() && !membership_changed {
        return Ok(false);
    }
    let mut state = read(tx)?;
    let fence = state.pinned.is_some() && membership_changed && !state.membership_changed;
    if candidates.is_empty() && !fence {
        return Ok(false);
    }
    state.membership_changed |= fence;
    if let Some((_, authority)) = candidates.first() {
        state
            .candidates
            .retain(|_, candidate| candidate.term == authority.term);
    }
    let staged = !candidates.is_empty();
    state.candidates.extend(candidates);
    save_raft_state(tx, STATE, &state)?;
    Ok(staged)
}

pub(crate) fn truncate(tx: &Connection, keep: Option<u64>) -> StorageResult<()> {
    if let Some(mut state) = raft_state::<State>(tx, STATE)? {
        let before = state.candidates.len();
        state.candidates.retain(|index, _| Some(*index) <= keep);
        if state.candidates.len() != before {
            save_raft_state(tx, STATE, &state)?;
        }
    }
    Ok(())
}

pub(crate) fn recover_committed(tx: &Connection) -> StorageResult<Option<LogId>> {
    Ok(read(tx)?.recover_committed)
}

/// OpenRaft calls this with its committed apply frontier before submitting
/// apply. Attribute only an exact local confirmation covered by a frontier
/// of the same durable, committed self vote.
pub(crate) fn committed(tx: &Connection, upto: LogId) -> StorageResult<bool> {
    let mut state = read(tx)?;
    if state.candidates.is_empty() {
        return Ok(false);
    }
    let through = LogPosition::from_log_id(&upto);
    let vote: Option<Vote> = raft_state(tx, VOTE)?;
    let own_frontier = vote.is_some_and(|vote| {
        vote.is_committed()
            && vote.leader_id().term() == through.term
            && *vote.leader_id().node_id() == through.leader
    });
    state.candidates.retain(|index, authority| {
        if *index > through.index {
            return true;
        }
        if own_frontier
            && authority.term == through.term
            && authority.leader.node_id == through.leader
        {
            let confirmation = LogPosition {
                index: *index,
                ..through
            };
            state.evidence.insert(
                *index,
                RenewalCommitEvidence {
                    issuer: authority.leader,
                    committing_term: through.term,
                    membership: authority.membership,
                    confirmation,
                    committed_through: through,
                },
            );
            state.recover_committed = Some(upto);
        }
        false
    });
    save_raft_state(tx, STATE, &state)?;
    Ok(!state.candidates.is_empty())
}

pub(crate) fn observe_applied(tx: &Connection, db: &Database) -> StorageResult<()> {
    if let Some(mut state) = raft_state::<State>(tx, STATE)? {
        let prior = state.membership_changed;
        observe(&mut state, applied_roster(tx, db)?.as_ref());
        if prior != state.membership_changed {
            save_raft_state(tx, STATE, &state)?;
        }
    }
    Ok(())
}

pub(crate) fn discard_evidence(tx: &Connection, position: LogPosition) -> StorageResult<()> {
    let mut state = read(tx)?;
    if state
        .evidence
        .get(&position.index)
        .is_some_and(|proof| proof.confirmation == position)
    {
        state.evidence.remove(&position.index);
        save_raft_state(tx, STATE, &state)?;
    }
    Ok(())
}

pub(crate) fn installed(
    tx: &Connection,
    db: &Database,
    through: LogId,
    membership: &Membership,
    history: &History,
) -> StorageResult<()> {
    let mut state = read(tx)?;
    let image = roster(tx, db, membership.clone())?;
    observe(&mut state, Some(&image));
    state.installed = Some(image);
    // A snapshot can cover grants this replica never applied. Charge the
    // receiver a full wait from installation using its own elapsed clock.
    state.floor = Some(LogPosition::from_log_id(&through));
    stamp(&mut state, clock(db));
    state.candidates.retain(|index, _| *index > through.index);
    let positions = history.positions();
    state.evidence.retain(|index, proof| {
        *index > through.index || positions.get(index) == Some(&proof.confirmation)
    });
    tx.execute("DELETE FROM renewal_confirmations", [])
        .map_err(sql_error)?;
    for (key, grant) in &history.active {
        if db
            .gate()
            .and_then(|(_, gate)| gate.renewal_execution_key(&grant.command))
            != Some(*key)
        {
            return Err(StoreError::Corrupt);
        }
        save_active(tx, *key, grant)?;
    }
    save_raft_state(tx, HISTORY, &history.recent)?;
    save_raft_state(tx, STATE, &state)
}

pub(crate) fn replay(
    tx: &Connection,
    key: Option<Uuid>,
    request: &LeaderCommand,
) -> StorageResult<Option<Outcome>> {
    Ok(exact(tx, key, request.authority.term, &request.command)?.map(|grant| grant.outcome))
}

/// False means the keyed receipt would exceed its quota. The caller must
/// roll back the corresponding domain changes before rejecting the command.
pub(crate) fn applied(
    tx: &Connection,
    db: &Database,
    intent: LogPosition,
    confirmation: LogPosition,
    request: &LeaderCommand,
    outcome: &Outcome,
    key: Option<Uuid>,
) -> StorageResult<bool> {
    let mut state = read(tx)?;
    state.floor = Some(confirmation);
    stamp(&mut state, clock(db));
    let grant = Grant {
        authority: request.authority,
        intent,
        confirmation,
        command: request.command.clone(),
        outcome: outcome.clone(),
    };
    let removed = if let Some(key) = key {
        if !grant.bounded() {
            return Ok(false);
        }
        let prior = active_grant(tx, key)?;
        save_active(tx, key, &grant)?;
        prior.map(|grant| grant.confirmation)
    } else if grant.bounded() {
        let mut history = recent(tx)?;
        history.push_back(grant);
        let evicted = (history.len() > RETAINED_CONFIRMATIONS)
            .then(|| history.pop_front().unwrap().confirmation);
        save_raft_state(tx, HISTORY, &history)?;
        evicted
    } else {
        Some(confirmation)
    };
    if let Some(position) = removed {
        state.evidence.remove(&position.index);
    }
    save_raft_state(tx, STATE, &state)?;
    Ok(true)
}

pub(super) fn agrees(state: &RaftState<Types>, roster: &Membership) -> bool {
    state.membership_state.effective().as_ref() == roster
        && state.membership_state.committed().as_ref() == roster
}

fn frontier(
    state: &RaftState<Types>,
    local: PeerIdentity,
    confirmation: LogPosition,
) -> Option<LogPosition> {
    let vote = state.vote_ref();
    let through = LogPosition::from_log_id(state.cluster_committed()?);
    (state.server_state.is_leader()
        && super::raft_voter(local, state.membership_state.effective())
        && vote.is_committed()
        && *vote.leader_id().node_id() == local.node_id
        && vote.leader_id().term() == confirmation.term
        && confirmation.leader == local.node_id
        && through.term == confirmation.term
        && through.leader == local.node_id
        && through.index >= confirmation.index)
        .then_some(through)
}

fn unavailable(_: impl std::fmt::Debug) -> RenewalError {
    RenewalError::Unavailable
}

impl SqliteStore {
    /// Pin exactly one stable, durably applied roster for this epoch.
    /// The first pin waits for pending membership to finish. Later calls
    /// preserve the pinned roster and any durable refusal.
    pub async fn pin_renewal_roster(&self, expected: Revision) -> Result<(), RenewalError> {
        let lane = self.replication.as_ref().ok_or(RenewalError::Unavailable)?;
        if self.database.gate().is_none() {
            return Err(RenewalError::Unavailable);
        }
        let guard = lane.authority.clone().lock_owned().await;
        let engine = lane
            .node()
            .map_err(unavailable)?
            .with_raft_state(|state| {
                let effective = state.membership_state.effective();
                (effective.get_joint_config().as_slice().len() == 1 && agrees(state, effective))
                    .then(|| effective.as_ref().clone())
            })
            .await
            .map_err(unavailable)?;
        let db = self.database.clone();
        self.database
            .run(move |handle| {
                let _guard = guard;
                let tx = handle.connection.transaction().map_err(sql_error)?;
                let mut state = read(&tx)?;
                let applied = applied_roster(&tx, &db)?;
                observe(&mut state, applied.as_ref());
                let matches = applied.as_ref().is_some_and(|roster| {
                    Some(&roster.raft) == engine.as_ref()
                        && roster.control.revision == Some(expected)
                });
                if state.pinned.is_some()
                    && state.pinned.as_ref().map(|r| &r.raft) != engine.as_ref()
                {
                    state.membership_changed = true;
                }
                let result = if state.membership_changed {
                    Err(RenewalError::RenewalMembershipChanged)
                } else if matches {
                    if state.pinned.is_none() {
                        if control_state(&tx)?.pending.is_some() {
                            return Ok(Err(RenewalError::Unavailable));
                        }
                        // A pre-pin image can precede legitimately applied
                        // membership entries. Track snapshot agreement from
                        // this pin onward.
                        state.installed = None;
                    }
                    state.pinned = applied;
                    Ok(())
                } else {
                    Err(RenewalError::Unavailable)
                };
                save_raft_state(&tx, STATE, &state)?;
                tx.commit().map_err(sql_error)?;
                Ok(result)
            })
            .await
            .map_err(unavailable)?
    }

    /// Check or rebase a persisted local cutoff. An absent sample fences
    /// consumers until a fresh cutoff has reached FULL durability.
    pub async fn renewal_cutoff(&self) -> Result<Option<RenewalCutoff>, RenewalError> {
        let db = self.database.clone();
        self.database
            .run(move |handle| {
                let tx = handle.connection.transaction().map_err(sql_error)?;
                let mut state = read(&tx)?;
                let available = recover(&mut state, clock(&db));
                let cutoff = state
                    .floor
                    .zip(state.cutoff)
                    .filter(|_| available)
                    .map(|(through, at)| RenewalCutoff { through, at });
                save_raft_state(&tx, STATE, &state)?;
                tx.commit().map_err(sql_error)?;
                Ok(cutoff)
            })
            .await
            .map_err(unavailable)
    }

    /// Look up the exact applied renewal in its originating term. A miss
    /// (including an evicted confirmation) is a refusal. Use this for
    /// same-term retries; a new term needs a fresh proposal.
    pub async fn lookup_renewal_confirmation(
        &self,
        term: u64,
        command: &Command,
    ) -> Result<LeaderCommandReceipt, RenewalError> {
        retained_confirmation(&self.database, term, command.clone())
            .await
            .map_err(unavailable)?
            .ok_or(RenewalError::ConfirmationUnavailable)
    }

    /// Return local durable attribution for a retained applied confirmation.
    /// This read carries no authority to sign.
    pub async fn renewal_commit_evidence(
        &self,
        confirmation: LogPosition,
    ) -> Result<Option<RenewalCommitEvidence>, RenewalError> {
        self.database
            .run(move |handle| {
                let proof = read(&handle.connection)?
                    .evidence
                    .get(&confirmation.index)
                    .copied()
                    .filter(|proof| proof.confirmation == confirmation);
                let retained = confirmation_at(&handle.connection, confirmation)?.is_some();
                Ok(proof.filter(|_| retained))
            })
            .await
            .map_err(unavailable)
    }

    /// Run a short, synchronous local signer after a fresh quorum read and
    /// the final Raft leadership check. The exact applied command is supplied
    /// by the store. Timeout or leadership change requires a fresh renewal.
    pub async fn sign_renewal<T: Send + 'static>(
        &self,
        receipt: &LeaderCommandReceipt,
        sign: impl FnOnce(RenewalCommitEvidence, &Command) -> T + Send + 'static,
    ) -> Result<T, RenewalError> {
        self.sign_renewal_with_check(receipt, async { Ok(()) }, move |evidence, command, ()| {
            sign(evidence, command)
        })
        .await
    }

    /// Run a bounded local check after quorum and durable confirmation checks,
    /// then revalidate authority and invoke the signer synchronously.
    pub async fn sign_renewal_with_check<P: Send + 'static, T: Send + 'static>(
        &self,
        receipt: &LeaderCommandReceipt,
        check: impl std::future::Future<Output = Result<P, RenewalError>> + Send,
        sign: impl FnOnce(RenewalCommitEvidence, &Command, P) -> T + Send + 'static,
    ) -> Result<T, RenewalError> {
        let lane = self.replication.as_ref().ok_or(RenewalError::Unavailable)?;
        let authority = receipt.authority;
        // Confirmation releases the writer lane before signing can enter it.
        // Another leader-proven write may already own the lane. Wait within
        // the store budget, then perform every fresh signing check in the lane.
        let _operation = super::timeout(lane, async {
            Ok(lane.leader_command_operation.lock().await)
        })
        .await
        .map_err(|_| RenewalError::SigningLaneTimeout)?;
        let intent = receipt.intent;
        let confirmation = receipt.applied;
        let node = lane.node().map_err(unavailable)?;
        let guard = lane.authority.clone().lock_owned().await;
        let pinned = lane.signing_roster().await?;
        let local = lane.local;
        let (matching, through) = node
            .with_raft_state({
                let pinned = pinned.clone();
                move |state| (agrees(state, &pinned), frontier(state, local, confirmation))
            })
            .await
            .map_err(unavailable)?;
        if !matching {
            lane.refuse_renewal().await?;
            return Err(RenewalError::RenewalMembershipChanged);
        }
        through.ok_or(RenewalError::ConfirmationUnavailable)?;
        let before = clock(&self.database);
        super::timeout(lane, async {
            let (boundary, _) = node
                .get_read_log_id(ReadPolicy::ReadIndex)
                .await
                .map_err(|_| super::unavailable())?;
            node.wait(None)
                .applied_index_at_least(Some(boundary.index()), "renewal signing boundary")
                .await
                .map_err(|_| super::unavailable())?;
            Ok(())
        })
        .await
        .map_err(unavailable)?;
        let db = self.database.clone();
        let Signing {
            command,
            applied,
            cutoff,
            cutoff_revision,
            evidence,
        } = self
            .database
            .run(move |handle| {
                let tx = handle.connection.transaction().map_err(sql_error)?;
                let mut state = read(&tx)?;
                observe(&mut state, applied_roster(&tx, &db)?.as_ref());
                let result = if recover(&mut state, clock(&db)) {
                    prepare_signing(&tx, &db, &state, authority, intent, confirmation)?
                } else {
                    Err(RenewalError::ClockUnavailable)
                };
                save_raft_state(&tx, STATE, &state)?;
                tx.commit().map_err(sql_error)?;
                Ok(result)
            })
            .await
            .map_err(unavailable)??;
        let progress = super::timeout(lane, async { Ok(check.await) })
            .await
            .map_err(unavailable)??;
        let db = self.database.clone();
        let (guard, result, clock_discontinuous) = node
            .with_raft_state(move |state| {
                let (result, clock_discontinuous) = if !agrees(state, &pinned) {
                    (Err(RenewalError::RenewalMembershipChanged), false)
                } else if frontier(state, local, confirmation).is_none()
                    || state.local_committed() != Some(&applied)
                {
                    (Err(RenewalError::ConfirmationUnavailable), false)
                } else {
                    match signing_clock(before, cutoff, clock(&db)) {
                        SigningClock::Advanced => (Ok(sign(evidence, &command, progress)), false),
                        SigningClock::Stationary => (Err(RenewalError::ClockUnavailable), false),
                        SigningClock::Discontinuous => (Err(RenewalError::ClockUnavailable), true),
                    }
                };
                (guard, result, clock_discontinuous)
            })
            .await
            .map_err(unavailable)?;
        let _guard = guard;
        match result {
            Err(RenewalError::RenewalMembershipChanged) => {
                lane.refuse_renewal().await?;
                Err(RenewalError::RenewalMembershipChanged)
            }
            Err(RenewalError::ClockUnavailable) if clock_discontinuous => {
                self.database
                    .run(move |handle| {
                        let tx = handle.connection.transaction().map_err(sql_error)?;
                        let mut state = read(&tx)?;
                        if state.cutoff_revision == cutoff_revision {
                            // Invalidate timed loss admission without erasing
                            // the same-boot elapsed high-water mark.
                            let retained = state.cutoff;
                            set_cutoff(&mut state, retained);
                            save_raft_state(&tx, STATE, &state)?;
                            super::loss_history::save_anchor(&tx, None)?;
                        }
                        tx.commit().map_err(sql_error)
                    })
                    .await
                    .map_err(unavailable)?;
                Err(RenewalError::ClockUnavailable)
            }
            result => result,
        }
    }
}

pub(super) async fn retained_confirmation(
    database: &Database,
    term: u64,
    command: Command,
) -> StorageResult<Option<LeaderCommandReceipt>> {
    let key = database
        .gate()
        .and_then(|(_, gate)| gate.renewal_execution_key(&command));
    database
        .run(move |handle| {
            Ok(exact(&handle.connection, key, term, &command)?
                .as_ref()
                .map(Grant::receipt))
        })
        .await
}

struct Signing {
    command: Command,
    applied: LogId,
    cutoff: RenewalInstant,
    cutoff_revision: u64,
    evidence: RenewalCommitEvidence,
}

fn prepare_signing(
    tx: &Connection,
    db: &Database,
    state: &State,
    authority: LeaderCommandAuthority,
    intent: LogPosition,
    confirmation: LogPosition,
) -> StorageResult<Result<Signing, RenewalError>> {
    if state.membership_changed {
        return Ok(Err(RenewalError::RenewalMembershipChanged));
    }
    let (Some(grant), Some(roster), Some(applied), Some(evidence)) = (
        confirmation_at(tx, confirmation)?,
        &state.pinned,
        crate::raft::last_applied(tx)?,
        state.evidence.get(&confirmation.index).copied(),
    ) else {
        return Ok(Err(RenewalError::ConfirmationUnavailable));
    };
    if grant.authority != authority
        || grant.intent != intent
        || grant.confirmation != evidence.confirmation
        || evidence.issuer != authority.leader
        || evidence.membership != authority.membership
        || authority.term != evidence.committing_term
        || roster.control.revision != Some(authority.membership)
        || applied.index < evidence.committed_through.index
    {
        return Ok(Err(RenewalError::ConfirmationUnavailable));
    }
    let Some(cutoff) = state.cutoff else {
        return Ok(Err(RenewalError::ClockUnavailable));
    };
    let rows = Rows::new(
        tx,
        #[cfg(test)]
        None,
    );
    if !db
        .gate()
        .is_some_and(|(_, gate)| gate.validate_renewal_signing(&grant.command, &rows))
    {
        return Ok(Err(RenewalError::ConfirmationUnavailable));
    }
    Ok(Ok(Signing {
        command: grant.command.clone(),
        applied,
        cutoff,
        cutoff_revision: state.cutoff_revision,
        evidence,
    }))
}

impl Replication {
    pub(super) async fn signing_roster(&self) -> Result<Membership, RenewalError> {
        self.database
            .run(|handle| {
                let state = read(&handle.connection)?;
                Ok(if state.membership_changed {
                    Err(RenewalError::RenewalMembershipChanged)
                } else {
                    state
                        .pinned
                        .map(|r| r.raft)
                        .ok_or(RenewalError::Unavailable)
                })
            })
            .await
            .map_err(unavailable)?
    }

    pub(super) async fn refuse_renewal(&self) -> Result<(), RenewalError> {
        self.database
            .run(|handle| {
                let mut state = read(&handle.connection)?;
                state.membership_changed = true;
                save_raft_state(&handle.connection, STATE, &state)
            })
            .await
            .map_err(unavailable)
    }
}
