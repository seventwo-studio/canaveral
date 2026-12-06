use super::{
    control::{control_state, trust_configuration},
    Configuration, LeaderCommand, LeaderCommandAuthority, LeaderCommandReceipt, LogPosition,
    PeerIdentity, Replication, Revision,
};
use crate::{
    database::{raft_state, save_raft_state, sql_error},
    raft::{LogId, Membership, Types, MEMBERSHIP},
    records::Rows,
    Database, SqliteStore,
};
use canaveral_domain::{Command, StorageResult};
use openraft::{vote::RaftLeaderId, RaftState, ReadPolicy};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

const STATE: &str = "renewal";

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
    RenewalMembershipChanged,
    ClockUnavailable,
    ConfirmationUnavailable,
}

#[derive(Eq, PartialEq, Serialize, Deserialize)]
struct Roster {
    raft: Membership,
    control: Configuration,
}

#[derive(Serialize, Deserialize)]
struct Grant {
    authority: LeaderCommandAuthority,
    intent: LogPosition,
    confirmation: LogPosition,
    command: Command,
}

#[derive(Default, Serialize, Deserialize)]
struct State {
    pinned: Option<Roster>,
    installed: Option<Roster>,
    membership_changed: bool,
    floor: Option<LogPosition>,
    cutoff: Option<RenewalInstant>,
    grant: Option<Grant>,
    evidence: Option<RenewalCommitEvidence>,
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

fn recover(state: &mut State, now: Option<RenewalInstant>) {
    if state.floor.is_some()
        && !matches!((state.cutoff, now), (Some(cutoff), Some(now)) if continuous(cutoff, now))
    {
        state.cutoff = now;
    }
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
        if let Some(mut state) = raft_state::<State>(&tx, STATE)? {
            if state.pinned.is_some() && database.gate().is_none() {
                return Err(canaveral_domain::StoreError::Unavailable);
            }
            observe(&mut state, applied_roster(&tx, &database)?.as_ref());
            recover(&mut state, clock(&database));
            save_raft_state(&tx, STATE, &state)?;
        }
        tx.commit().map_err(sql_error)
    })
    .await
}

pub(super) async fn membership_fenced(db: &Database) -> std::io::Result<bool> {
    db.run(|handle| Ok(read(&handle.connection)?.pinned.is_some()))
        .await
        .map_err(crate::raft::io_error)
}

/// This also covers a suffix introduced outside the normal dispatch path.
/// Truncation does not clear a persisted refusal.
pub(crate) fn appended(tx: &Connection, entries: &[crate::raft::Entry]) -> StorageResult<()> {
    use crate::raft::Payload;
    if entries
        .iter()
        .any(|entry| matches!(entry.payload, Payload::Membership(_) | Payload::Control(..)))
    {
        if let Some(mut state) = raft_state::<State>(tx, STATE)? {
            if state.pinned.is_some() && !state.membership_changed {
                state.membership_changed = true;
                save_raft_state(tx, STATE, &state)?;
            }
        }
    }
    Ok(())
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

pub(crate) fn installed(
    tx: &Connection,
    db: &Database,
    through: LogId,
    membership: &Membership,
) -> StorageResult<()> {
    let mut state = read(tx)?;
    // A snapshot can cover grants this replica never applied. Charge the
    // receiver a full wait from installation, using only its elapsed clock.
    let image = roster(tx, db, membership.clone())?;
    observe(&mut state, Some(&image));
    state.installed = Some(image);
    state.floor = Some(LogPosition::from_log_id(&through));
    state.cutoff = clock(db);
    state.grant = None;
    state.evidence = None;
    save_raft_state(tx, STATE, &state)
}

pub(crate) fn applied(
    tx: &Connection,
    db: &Database,
    intent: LogPosition,
    confirmation: LogPosition,
    request: &LeaderCommand,
) -> StorageResult<()> {
    let mut state = read(tx)?;
    state.floor = Some(confirmation);
    state.cutoff = clock(db);
    state.grant = Some(Grant {
        authority: request.authority,
        intent,
        confirmation,
        command: request.command.clone(),
    });
    state.evidence = None;
    save_raft_state(tx, STATE, &state)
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
        && super::local_voter(local, state)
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
    /// Pin exactly one stable roster for this epoch on this replica.
    /// Calling again cannot clear a refusal or choose another roster.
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
                        && state.installed.as_ref().is_none_or(|image| image == roster)
                });
                if state.pinned.is_some()
                    && state.pinned.as_ref().map(|r| &r.raft) != engine.as_ref()
                {
                    state.membership_changed = true;
                }
                let result = if state.membership_changed {
                    Err(RenewalError::RenewalMembershipChanged)
                } else if matches {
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
                recover(&mut state, clock(&db));
                let cutoff = state
                    .floor
                    .zip(state.cutoff)
                    .map(|(through, at)| RenewalCutoff { through, at });
                save_raft_state(&tx, STATE, &state)?;
                tx.commit().map_err(sql_error)?;
                Ok(cutoff)
            })
            .await
            .map_err(unavailable)
    }

    /// Return local durable attribution for the latest verified confirmation.
    /// This read carries no authority to sign.
    pub async fn renewal_commit_evidence(
        &self,
        confirmation: LogPosition,
    ) -> Result<Option<RenewalCommitEvidence>, RenewalError> {
        self.database
            .run(move |handle| {
                Ok(read(&handle.connection)?
                    .evidence
                    .filter(|proof| proof.confirmation == confirmation))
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
        let lane = self.replication.as_ref().ok_or(RenewalError::Unavailable)?;
        let authority = receipt.authority;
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
        let through = through.ok_or(RenewalError::ConfirmationUnavailable)?;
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
        let evidence = RenewalCommitEvidence {
            issuer: local,
            committing_term: through.term,
            membership: authority.membership,
            confirmation,
            committed_through: through,
        };
        let db = self.database.clone();
        let (command, applied, cutoff) = self
            .database
            .run(move |handle| {
                let tx = handle.connection.transaction().map_err(sql_error)?;
                let mut state = read(&tx)?;
                observe(&mut state, applied_roster(&tx, &db)?.as_ref());
                recover(&mut state, clock(&db));
                let result = prepare_signing(&tx, &db, &state, authority, intent, evidence)?;
                if result.is_ok() {
                    state.evidence = Some(evidence);
                }
                save_raft_state(&tx, STATE, &state)?;
                tx.commit().map_err(sql_error)?;
                Ok(result)
            })
            .await
            .map_err(unavailable)??;
        let db = self.database.clone();
        let (guard, result) = node
            .with_raft_state(move |state| {
                let result = if !agrees(state, &pinned) {
                    Err(RenewalError::RenewalMembershipChanged)
                } else if frontier(state, local, confirmation).is_none()
                    || state.local_committed() != Some(&applied)
                {
                    Err(RenewalError::ConfirmationUnavailable)
                } else if !clock(&db).is_some_and(|now| continuous(cutoff, now)) {
                    Err(RenewalError::ClockUnavailable)
                } else {
                    Ok(sign(evidence, &command))
                };
                (guard, result)
            })
            .await
            .map_err(unavailable)?;
        let _guard = guard;
        match result {
            Err(RenewalError::RenewalMembershipChanged) => {
                lane.refuse_renewal().await?;
                Err(RenewalError::RenewalMembershipChanged)
            }
            Err(RenewalError::ClockUnavailable) => {
                self.database
                    .run(|handle| {
                        let mut state = read(&handle.connection)?;
                        state.cutoff = None;
                        save_raft_state(&handle.connection, STATE, &state)
                    })
                    .await
                    .map_err(unavailable)?;
                Err(RenewalError::ClockUnavailable)
            }
            result => result,
        }
    }
}

fn prepare_signing(
    tx: &Connection,
    db: &Database,
    state: &State,
    authority: LeaderCommandAuthority,
    intent: LogPosition,
    evidence: RenewalCommitEvidence,
) -> StorageResult<Result<(Command, LogId, RenewalInstant), RenewalError>> {
    if state.membership_changed {
        return Ok(Err(RenewalError::RenewalMembershipChanged));
    }
    let (Some(grant), Some(roster), Some(applied)) =
        (&state.grant, &state.pinned, crate::raft::last_applied(tx)?)
    else {
        return Ok(Err(RenewalError::ConfirmationUnavailable));
    };
    if grant.authority != authority
        || grant.intent != intent
        || grant.confirmation != evidence.confirmation
        || authority.leader != evidence.issuer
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
    Ok(Ok((grant.command.clone(), applied, cutoff)))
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
