use super::*;

pub const RECEIPT_REPLAY_WINDOW: Timestamp = 24 * 60 * 60;
pub const RECEIPT_QUOTA: u16 = 256;
pub const PRUNE_LIMIT: usize = 32;
pub const SCHEDULER_RECEIPT_WINDOW: Timestamp = 5 * 60;
pub const SCHEDULER_RECEIPT_QUOTA: u16 = 60_000;

pub(super) fn quota(budget: ReceiptBudget) -> Option<u16> {
    match budget {
        ReceiptBudget::Ordinary(_) => Some(RECEIPT_QUOTA),
        ReceiptBudget::Scheduler(_) | ReceiptBudget::Observation(_) => {
            Some(SCHEDULER_RECEIPT_QUOTA)
        }
        ReceiptBudget::Terminal => None,
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum PruneTarget {
    HostnameEpoch {
        hostname: String,
        generation: Version,
    },
    Receipt {
        key: ReceiptKey,
        budget: ReceiptBudget,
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

pub(super) fn count(reader: &impl Reader, budget: ReceiptBudget) -> StorageResult<u16> {
    match reader.get(&RecordKey::ReceiptCount(budget))? {
        None => Ok(0),
        Some(Record::ReceiptCount(count)) => Ok(count),
        _ => Err(StoreError::Corrupt),
    }
}

fn prune(tx: &mut impl Transaction, target: PruneTarget) -> StorageResult<()> {
    match target {
        PruneTarget::HostnameEpoch {
            hostname,
            generation,
        } => {
            let key = RecordKey::HostnameEpoch(hostname);
            if tx.get(&key)? == Some(Record::ExecutionRevision(generation)) {
                tx.put(key, Record::Pruned)?;
            }
        }
        PruneTarget::Receipt { key, budget } => {
            if quota(budget).is_some() {
                let previous = count(tx, budget)?
                    .checked_sub(1)
                    .ok_or(StoreError::Corrupt)?;
                let counter = if previous == 0 {
                    Record::Pruned
                } else {
                    Record::ReceiptCount(previous)
                };
                tx.put(RecordKey::ReceiptCount(budget), counter)?;
            }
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
    advance_queue(tx, at, Queue::Ordinary, RECEIPT_REPLAY_WINDOW)?;
    advance_queue(tx, at, Queue::Scheduler, SCHEDULER_RECEIPT_WINDOW)?;
    advance_queue(tx, at, Queue::HostnameEpoch, HOSTNAME_PROOF_MAX_AGE + 1)?;
    Ok(at)
}

fn queue_state(reader: &impl Reader, key: &RecordKey) -> StorageResult<Maintenance> {
    match reader.get(key)? {
        None => Ok(Maintenance::default()),
        Some(Record::Maintenance(state)) => Ok(state),
        _ => Err(StoreError::Corrupt),
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Queue {
    Ordinary,
    Scheduler,
    HostnameEpoch,
}

impl Queue {
    fn key(self, position: u64) -> RecordKey {
        match self {
            Self::Ordinary => RecordKey::PruneQueue(position),
            Self::Scheduler => RecordKey::SchedulerPruneQueue(position),
            Self::HostnameEpoch => RecordKey::HostnameEpochPruneQueue(position),
        }
    }

    fn state_key(self) -> RecordKey {
        match self {
            Self::Ordinary => RecordKey::Maintenance,
            Self::Scheduler => RecordKey::SchedulerMaintenance,
            Self::HostnameEpoch => RecordKey::HostnameEpochMaintenance,
        }
    }
}

fn advance_queue(
    tx: &mut impl Transaction,
    at: Timestamp,
    queue: Queue,
    window: Timestamp,
) -> StorageResult<()> {
    let state_key = queue.state_key();
    let mut state = queue_state(tx, &state_key)?;
    let previous = state.clone();
    if queue == Queue::Ordinary {
        state.at = at;
    }
    for _ in 0..PRUNE_LIMIT {
        if state.head == state.tail {
            break;
        }
        let key = queue.key(state.head);
        let Some(Record::PruneEntry { at: issued, target }) = tx.get(&key)? else {
            return Err(StoreError::Corrupt);
        };
        // Epochs compare only committed timestamps. The proof window is inclusive.
        let deadline = if queue == Queue::HostnameEpoch {
            issued.checked_add(window)
        } else {
            issuer_deadline(issued, window)
        };
        if deadline.is_none_or(|deadline| at < deadline) {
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
        let queue = match &target {
            PruneTarget::HostnameEpoch { .. } => Queue::HostnameEpoch,
            PruneTarget::Receipt { budget, .. }
                if !matches!(budget, ReceiptBudget::Ordinary(_)) =>
            {
                Queue::Scheduler
            }
            _ => Queue::Ordinary,
        };
        let state_key = queue.state_key();
        let mut state = queue_state(tx, &state_key)?;
        let next = state.tail.checked_add(1).ok_or(StoreError::Corrupt)?;
        tx.put(queue.key(state.tail), Record::PruneEntry { at, target })?;
        state.tail = next;
        tx.put(state_key, Record::Maintenance(state))?;
    }
    Ok(())
}
