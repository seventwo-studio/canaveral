use super::*;

pub const RECEIPT_REPLAY_WINDOW: Timestamp = 24 * 60 * 60;
pub const RECEIPT_QUOTA: u16 = 256;
pub const PRUNE_LIMIT: usize = 32;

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
    match reader.get(&RecordKey::Maintenance)? {
        None => Ok(Maintenance::default()),
        Some(Record::Maintenance(state)) => Ok(state),
        _ => Err(StoreError::Corrupt),
    }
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
    let mut state = clock(tx)?;
    let previous = state.clone();
    state.at = state.at.max(timestamp);
    for _ in 0..PRUNE_LIMIT {
        if state.head == state.tail {
            break;
        }
        let key = RecordKey::PruneQueue(state.head);
        let Some(Record::PruneEntry { at, target }) = tx.get(&key)? else {
            return Err(StoreError::Corrupt);
        };
        if state.at.saturating_sub(at) < RECEIPT_REPLAY_WINDOW {
            break;
        }
        prune(tx, target)?;
        tx.put(key, Record::Pruned)?;
        state.head += 1;
    }
    let at = state.at;
    if previous != state {
        tx.put(RecordKey::Maintenance, Record::Maintenance(state))?;
    }
    Ok(at)
}

pub(super) fn schedule(
    tx: &mut impl Transaction,
    targets: Vec<PruneTarget>,
    at: Timestamp,
) -> StorageResult<()> {
    if targets.is_empty() {
        return Ok(());
    }
    let mut state = clock(tx)?;
    for target in targets {
        let next = state.tail.checked_add(1).ok_or(StoreError::Corrupt)?;
        tx.put(
            RecordKey::PruneQueue(state.tail),
            Record::PruneEntry { at, target },
        )?;
        state.tail = next;
    }
    tx.put(RecordKey::Maintenance, Record::Maintenance(state))
}
