use super::*;

pub const RECEIPT_REPLAY_WINDOW: Timestamp = 24 * 60 * 60;
pub const RECEIPT_QUOTA: u16 = 256;
pub const PRUNE_LIMIT: usize = 32;
pub const SCHEDULER_RECEIPT_WINDOW: Timestamp = 5 * 60;
pub const SCHEDULER_RECEIPT_QUOTA: u16 = 60_000;

pub(super) fn quota(principal: ReceiptPrincipal) -> u16 {
    if matches!(
        principal,
        ReceiptPrincipal::Scheduler(_)
            | ReceiptPrincipal::SchedulerTerminal(_)
            | ReceiptPrincipal::SchedulerObservation(_)
    ) {
        SCHEDULER_RECEIPT_QUOTA
    } else {
        RECEIPT_QUOTA
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum PruneTarget {
    Receipt {
        key: ReceiptKey,
    },
    Session {
        verifier: Verifier,
        account_id: Uuid,
        session_id: Uuid,
    },
    Setup {
        verifier: Verifier,
    },
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Maintenance {
    pub at: Timestamp,
    pub head: u64,
    pub tail: u64,
}

pub(super) fn clock(reader: &impl Reader) -> StorageResult<Maintenance> {
    queue_state(reader, &RecordKey::Maintenance)
}

pub(super) fn count(reader: &impl Reader, principal: ReceiptPrincipal) -> StorageResult<u16> {
    match reader.get(&RecordKey::ReceiptCount(principal))? {
        None => Ok(0),
        Some(Record::ReceiptCount(count)) => Ok(count),
        _ => Err(StoreError::Corrupt),
    }
}

fn prune(tx: &mut impl Transaction, target: PruneTarget) -> StorageResult<()> {
    match target {
        PruneTarget::Receipt { key } => {
            let count = count(tx, key.principal)?;
            let previous = count.checked_sub(1).ok_or(StoreError::Corrupt)?;
            let counter = if previous == 0 {
                Record::Pruned
            } else {
                Record::ReceiptCount(previous)
            };
            tx.put(RecordKey::ReceiptCount(key.principal), counter)?;
            tx.put(RecordKey::Receipt(key), Record::Pruned)?;
        }
        PruneTarget::Session {
            verifier,
            account_id,
            session_id,
        } => {
            tx.put(RecordKey::Session(verifier), Record::Pruned)?;
            tx.put(RecordKey::SessionId(account_id, session_id), Record::Pruned)?;
        }
        PruneTarget::Setup { verifier } => {
            let key = RecordKey::Setup(verifier);
            let Some(Record::Setup(setup)) = tx.get(&key)? else {
                return Err(StoreError::Corrupt);
            };
            if let Some(member) = setup.member {
                let pending = RecordKey::PendingSetup(member);
                if tx.get(&pending)? == Some(Record::PendingSetup(verifier)) {
                    tx.put(pending, Record::Pruned)?;
                }
            }
            tx.put(key, Record::Pruned)?;
        }
    }
    Ok(())
}

pub(super) fn advance(tx: &mut impl Transaction, timestamp: Timestamp) -> StorageResult<Timestamp> {
    let at = timestamp;
    advance_queue(tx, at, false, RECEIPT_REPLAY_WINDOW)?;
    advance_queue(tx, at, true, SCHEDULER_RECEIPT_WINDOW)?;
    Ok(at)
}

fn queue_state(reader: &impl Reader, key: &RecordKey) -> StorageResult<Maintenance> {
    match reader.get(key)? {
        None => Ok(Maintenance::default()),
        Some(Record::Maintenance(state)) => Ok(state),
        _ => Err(StoreError::Corrupt),
    }
}

fn queue_key(scheduler: bool, position: u64) -> RecordKey {
    if scheduler {
        RecordKey::SchedulerPruneQueue(position)
    } else {
        RecordKey::PruneQueue(position)
    }
}

fn queue_state_key(scheduler: bool) -> RecordKey {
    if scheduler {
        RecordKey::SchedulerMaintenance
    } else {
        RecordKey::Maintenance
    }
}

fn advance_queue(
    tx: &mut impl Transaction,
    at: Timestamp,
    scheduler: bool,
    window: Timestamp,
) -> StorageResult<()> {
    let state_key = queue_state_key(scheduler);
    let mut state = queue_state(tx, &state_key)?;
    let previous = state.clone();
    if !scheduler {
        state.at = at;
    }
    for _ in 0..PRUNE_LIMIT {
        if state.head == state.tail {
            break;
        }
        let key = queue_key(scheduler, state.head);
        let Some(Record::PruneEntry { at: issued, target }) = tx.get(&key)? else {
            return Err(StoreError::Corrupt);
        };
        if at.saturating_sub(issued) < window {
            break;
        }
        prune(tx, target)?;
        tx.put(key, Record::Pruned)?;
        state.head += 1;
    }
    if previous != state {
        tx.put(state_key, Record::Maintenance(state))?;
    }
    Ok(())
}

pub(super) fn schedule(
    tx: &mut impl Transaction,
    targets: Vec<PruneTarget>,
    at: Timestamp,
) -> StorageResult<()> {
    for target in targets {
        let scheduler = matches!(&target, PruneTarget::Receipt { key }
            if matches!(key.principal, ReceiptPrincipal::Scheduler(_) | ReceiptPrincipal::SchedulerTerminal(_) | ReceiptPrincipal::SchedulerObservation(_)));
        let state_key = queue_state_key(scheduler);
        let mut state = queue_state(tx, &state_key)?;
        let next = state.tail.checked_add(1).ok_or(StoreError::Corrupt)?;
        tx.put(
            queue_key(scheduler, state.tail),
            Record::PruneEntry { at, target },
        )?;
        state.tail = next;
        tx.put(state_key, Record::Maintenance(state))?;
    }
    Ok(())
}
