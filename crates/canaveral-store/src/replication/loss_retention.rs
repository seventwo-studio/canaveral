use super::{
    deadline, LeaderCommandAuthority, LogPosition, Replication, Request, Response, RPC_TIMEOUT,
};
use crate::{
    database::{raft_state, save_raft_state},
    raft::{last_applied, Entry, LogId, Membership, Prepared, MEMBERSHIP},
    SqliteStore,
};
use canaveral_domain::{StorageResult, StoreError};
use openraft::async_runtime::WatchReceiver;
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, io, sync::Arc, time::Duration};
use uuid::Uuid;

const KEY: &str = "loss_retention";
const MAX_HELD_ENTRIES: u64 = 4096;

#[derive(Clone, Copy, Serialize, Deserialize)]
struct Hold {
    /// A snapshot ending at this intent can lose the predecessor of a pin.
    first_intent: u64,
    /// Applying this slot resolves even a confirmation subsequently overwritten.
    last_slot: u64,
}

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Release {
    authority: LeaderCommandAuthority,
    through: LogId,
    witnesses: BTreeMap<Uuid, Progress>,
}

#[derive(Clone, Copy, Serialize, Deserialize)]
struct Progress {
    matched: LogId,
    applied: LogId,
}

fn hold(tx: &Connection) -> StorageResult<Option<Hold>> {
    Ok(raft_state(tx, KEY)?.flatten())
}

pub(crate) fn retain(tx: &Connection, intent: u64) -> StorageResult<()> {
    let last_slot = intent.checked_add(1).ok_or(StoreError::Corrupt)?;
    let first_intent = hold(tx)?.map_or(intent, |held| held.first_intent);
    save_raft_state(
        tx,
        KEY,
        &Some(Hold {
            first_intent,
            last_slot,
        }),
    )
}

pub(super) fn can_start(tx: &Connection, next: u64) -> StorageResult<bool> {
    Ok(hold(tx)?.is_none_or(|held| next.saturating_sub(held.first_intent) < MAX_HELD_ENTRIES))
}

pub(crate) fn blocks_compaction(tx: &Connection, through: u64) -> StorageResult<bool> {
    Ok(hold(tx)?.is_some_and(|held| through >= held.first_intent))
}

pub(crate) fn installed(tx: &Connection, through: u64) -> StorageResult<()> {
    if let Some(held) = hold(tx)?.filter(|held| through >= held.first_intent) {
        // Only a same-format, leader-supplied snapshot published after release
        // can cross the hold. The separate local pin veto still applies.
        if through < held.last_slot {
            return Err(StoreError::Corrupt);
        }
        save_raft_state(tx, KEY, &None::<Hold>)?;
    }
    Ok(())
}

pub(crate) fn apply_release(tx: &Connection, entry: LogId, release: Release) -> StorageResult<()> {
    let id = LogPosition::from_log_id(&entry);
    let membership: Membership = raft_state(tx, MEMBERSHIP)?.ok_or(StoreError::Corrupt)?;
    let [voters] = membership.get_joint_config().as_slice() else {
        return Err(StoreError::Corrupt);
    };
    if release.authority.term != id.term
        || release.authority.leader.node_id != id.leader
        || membership.log_id().map(super::Revision::from_log_id)
            != Some(release.authority.membership)
        || release.through.index >= id.index
        || !voters.iter().eq(release.witnesses.keys())
        || release.witnesses.values().any(|progress| {
            !covers(progress.matched, release.through) || !covers(progress.applied, release.through)
        })
    {
        return Err(StoreError::Corrupt);
    }
    // A newer intent may have been committed while the leader gathered proof.
    if hold(tx)?.is_some_and(|held| held.last_slot <= release.through.index) {
        if super::persistence::log_at(tx, release.through.index)? != Some(release.through) {
            return Err(StoreError::Corrupt);
        }
        save_raft_state(tx, KEY, &None::<Hold>)?;
    }
    Ok(())
}

fn covers(progress: LogId, boundary: LogId) -> bool {
    progress.index > boundary.index || progress == boundary
}

impl Replication {
    pub(super) async fn release_loss_prefix(self: Arc<Self>) {
        let mut held = self.database.loss_prefix_held();
        while held.wait_for(|held| *held).await.is_ok() {
            self.clock().sleep(Duration::from_secs(1)).await;
            if *held.borrow() {
                let _ = deadline(self.clock(), RPC_TIMEOUT, self.release_loss_prefix_once()).await;
            }
        }
    }

    async fn release_loss_prefix_once(self: &Arc<Self>) -> io::Result<()> {
        let node = self.node()?;
        let authority = self.command_authority().await?;
        let local = self.local;
        let database = self.database.clone();
        let candidate = self
            .database
            .run(move |handle| {
                let tx = &handle.connection;
                let (Some(held), Some(applied)) = (hold(tx)?, last_applied(tx)?) else {
                    return Ok(None);
                };
                if applied.index < held.last_slot {
                    return Ok(None);
                }
                let membership: Membership =
                    raft_state(tx, MEMBERSHIP)?.ok_or(StoreError::Corrupt)?;
                let Some(roster) = super::renewal::fixed_configuration(tx, &database)?
                    .filter(|roster| roster.revision == Some(authority.membership))
                else {
                    return Ok(None);
                };
                let bytes = super::persistence::log_bytes(tx, held.last_slot)?
                    .ok_or(StoreError::Corrupt)?;
                let through = crate::database::decode::<Entry>(&bytes)?.log_id;
                let peers = roster.voter_sets[0]
                    .iter()
                    .filter(|id| **id != local.node_id)
                    .map(|id| {
                        membership
                            .get_node(id)
                            .ok_or(StoreError::Corrupt)
                            .map(|member| member.peer(local))
                    })
                    .collect::<StorageResult<Vec<_>>>()?;
                Ok(Some((through, applied, peers)))
            })
            .await
            .map_err(crate::raft::io_error)?;
        let Some((through, local_applied, peers)) = candidate else {
            return Ok(());
        };
        let matches = {
            let metrics = node.metrics();
            let state = metrics.borrow_watched();
            if state.current_term != authority.term || state.current_leader != Some(local.node_id) {
                return Ok(());
            }
            state.replication.clone().ok_or_else(super::unavailable)?
        };
        let checks = peers.iter().map(|peer| async {
            let id = peer.identity.node_id;
            let matched = matches
                .get(&id)
                .copied()
                .flatten()
                .filter(|matched| covers(*matched, through))
                .ok_or_else(super::unavailable)?;
            match self.rpc(peer, Request::Progress, RPC_TIMEOUT).await? {
                Response::Progress(Some(applied)) if covers(applied, through) => {
                    Ok((id, Progress { matched, applied }))
                }
                _ => Err(super::unavailable()),
            }
        });
        let mut witnesses: BTreeMap<_, _> = futures_util::future::try_join_all(checks)
            .await?
            .into_iter()
            .collect();
        witnesses.insert(
            local.node_id,
            Progress {
                matched: local_applied,
                applied: local_applied,
            },
        );
        let release = Release {
            authority,
            through,
            witnesses,
        };
        let _command = self
            .leader_command_operation
            .try_lock()
            .map_err(|_| super::unavailable())?;
        let _membership = self
            .membership_operation
            .try_lock()
            .map_err(|_| super::unavailable())?;
        self.allow_local(&[]).await?;
        let _submitted = self
            .submit_batch_bound(
                vec![Prepared::ReleaseLossRetention(Box::new(release))],
                Some(authority),
            )
            .await?;
        Ok(())
    }
}

impl SqliteStore {
    /// Oldest possible loss confirmation that still needs a resolving log
    /// entry available cluster-wide, even when this node has no local pin.
    pub async fn oldest_retained_loss_slot(&self) -> StorageResult<Option<u64>> {
        self.database
            .run(|handle| Ok(hold(&handle.connection)?.map(|held| held.first_intent + 1)))
            .await
    }
}

#[test]
fn watermark_refuses_only_fresh_loss_intents() {
    let tx = Connection::open_in_memory().unwrap();
    tx.execute_batch("CREATE TABLE raft_state (key TEXT PRIMARY KEY, data BLOB NOT NULL)")
        .unwrap();
    let intent = 7;
    retain(&tx, intent).unwrap();
    assert!(can_start(&tx, intent + MAX_HELD_ENTRIES - 1).unwrap());
    assert!(!can_start(&tx, intent + MAX_HELD_ENTRIES).unwrap());
    assert!(blocks_compaction(&tx, intent).unwrap());
    assert!(!blocks_compaction(&tx, intent - 1).unwrap());
    assert!(installed(&tx, intent).is_err());
    installed(&tx, intent + 1).unwrap();
    assert!(can_start(&tx, intent + MAX_HELD_ENTRIES + 1).unwrap());
}
