use super::*;

pub const RECEIPT_REPLAY_WINDOW: Timestamp = 24 * 60 * 60;
pub const RECEIPT_QUOTA: u16 = 256;
pub const PRUNE_LIMIT: usize = 32;
pub const SCHEDULER_RECEIPT_WINDOW: Timestamp = 5 * 60;
pub const SCHEDULER_RECEIPT_QUOTA: u16 = 60_000;
/// Expired receipts a budget prunes from its own queue each time it records
/// one. Two per record means its expired backlog can only shrink while it
/// keeps recording.
pub const RECORD_PRUNE_LIMIT: usize = 2;

/// The receipts a metered budget may hold, or `None` for the terminal budgets,
/// whose receipts are bounded by the facts they record instead.
pub(super) fn quota(budget: ReceiptBudget) -> Option<u16> {
    match budget {
        ReceiptBudget::Ordinary(_) => Some(RECEIPT_QUOTA),
        ReceiptBudget::Scheduler(_) | ReceiptBudget::Observation(_) => {
            Some(SCHEDULER_RECEIPT_QUOTA)
        }
        ReceiptBudget::Terminal(_) => None,
    }
}

/// How long a budget's receipts replay before they may be pruned.
pub(super) fn window(budget: ReceiptBudget) -> Timestamp {
    match budget {
        ReceiptBudget::Ordinary(_) => RECEIPT_REPLAY_WINDOW,
        _ => SCHEDULER_RECEIPT_WINDOW,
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
    /// Visit one budget's own receipt queue. A budget is listed at most once
    /// while it holds receipts.
    Budget {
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

/// One budget's own receipts, oldest first, at positions `head..tail`.
/// `listed` records that the shared queue holds a visit for this budget.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReceiptQueue {
    pub head: u64,
    pub tail: u64,
    pub listed: bool,
}

impl ReceiptQueue {
    pub fn len(&self) -> u64 {
        self.tail - self.head
    }

    pub fn is_empty(&self) -> bool {
        self.head == self.tail
    }
}

pub(super) fn clock(reader: &impl Reader) -> StorageResult<Maintenance> {
    queue_state(reader, &RecordKey::Maintenance)
}

pub(super) fn receipt_queue(
    reader: &impl Reader,
    budget: ReceiptBudget,
) -> StorageResult<ReceiptQueue> {
    match reader.get(&RecordKey::ReceiptQueue(budget))? {
        None => Ok(ReceiptQueue::default()),
        Some(Record::ReceiptQueue(queue)) if queue.head <= queue.tail => Ok(queue),
        _ => Err(StoreError::Corrupt),
    }
}

/// The receipts `budget` holds, pruned or not yet.
pub(super) fn count(reader: &impl Reader, budget: ReceiptBudget) -> StorageResult<u64> {
    Ok(receipt_queue(reader, budget)?.len())
}

fn put_queue(
    tx: &mut impl Transaction,
    budget: ReceiptBudget,
    queue: ReceiptQueue,
) -> StorageResult<()> {
    let row = if queue.is_empty() && !queue.listed {
        Record::Pruned
    } else {
        Record::ReceiptQueue(queue)
    };
    tx.put(RecordKey::ReceiptQueue(budget), row)
}

/// Prunes up to `limit` of `budget`'s receipts that have left its window,
/// oldest first. Returns how many it pruned and whether another expired
/// receipt is left for a later call.
fn drain(
    tx: &mut impl Transaction,
    budget: ReceiptBudget,
    at: Timestamp,
    limit: usize,
) -> StorageResult<(usize, bool)> {
    let mut queue = receipt_queue(tx, budget)?;
    let before = queue;
    let mut pruned = 0;
    let mut more = false;
    while !queue.is_empty() {
        let entry = RecordKey::BudgetReceipt(budget, queue.head);
        let Some(Record::BudgetReceipt { at: issued, key }) = tx.get(&entry)? else {
            return Err(StoreError::Corrupt);
        };
        if issuer_deadline(issued, window(budget)).is_none_or(|deadline| at < deadline) {
            break;
        }
        if pruned == limit {
            more = true;
            break;
        }
        tx.put(RecordKey::Receipt(key), Record::Pruned)?;
        tx.put(entry, Record::Pruned)?;
        queue.head += 1;
        pruned += 1;
    }
    if queue != before {
        put_queue(tx, budget, queue)?;
    }
    Ok((pruned, more))
}

/// Whether a metered `budget` has room for one more receipt. A full budget
/// first prunes its own oldest receipt if that has left the window, so its
/// admission depends only on its own receipts' ages, never on how far the
/// shared queue has got with other budgets.
pub(super) fn admit(
    tx: &mut impl Transaction,
    budget: ReceiptBudget,
    at: Timestamp,
) -> StorageResult<bool> {
    let Some(quota) = quota(budget) else {
        return Ok(true);
    };
    if count(tx, budget)? >= u64::from(quota) {
        drain(tx, budget, at, 1)?;
    }
    Ok(count(tx, budget)? < u64::from(quota))
}

/// Accounts a receipt the command just wrote: prunes up to
/// [`RECORD_PRUNE_LIMIT`] of the budget's expired receipts, appends this one
/// and returns a visit for the shared queue if the budget is not listed yet.
pub(super) fn record(
    tx: &mut impl Transaction,
    key: ReceiptKey,
    budget: ReceiptBudget,
    at: Timestamp,
) -> StorageResult<Option<PruneTarget>> {
    drain(tx, budget, at, RECORD_PRUNE_LIMIT)?;
    let mut queue = receipt_queue(tx, budget)?;
    tx.put(
        RecordKey::BudgetReceipt(budget, queue.tail),
        Record::BudgetReceipt { at, key },
    )?;
    queue.tail = queue.tail.checked_add(1).ok_or(StoreError::Corrupt)?;
    let visit = !queue.listed;
    queue.listed = true;
    put_queue(tx, budget, queue)?;
    Ok(visit.then_some(PruneTarget::Budget { budget }))
}

fn prune(tx: &mut impl Transaction, target: PruneTarget) -> StorageResult<()> {
    match target {
        PruneTarget::Budget { .. } => return Err(StoreError::Corrupt),
        PruneTarget::HostnameEpoch {
            hostname,
            generation,
        } => {
            let key = RecordKey::HostnameEpoch(hostname);
            if tx.get(&key)? == Some(Record::ExecutionRevision(generation)) {
                tx.put(key, Record::Pruned)?;
            }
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

/// One tick of background pruning on a shared queue: at most [`PRUNE_LIMIT`]
/// rows. A budget visit drains that budget's expired receipts; if more remain
/// than the tick allows, the visit stays at the head for the next tick. A
/// budget that still holds receipts afterwards is visited again one window
/// later, and an empty one leaves the queue.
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
    let mut revisit = Vec::new();
    let mut work = 0;
    while work < PRUNE_LIMIT && state.head != state.tail {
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
        match target {
            PruneTarget::Budget { budget } => {
                let (pruned, more) = drain(tx, budget, at, PRUNE_LIMIT - work)?;
                work += pruned.max(1);
                if more {
                    break;
                }
                let mut queue = receipt_queue(tx, budget)?;
                if queue.is_empty() {
                    queue.listed = false;
                    put_queue(tx, budget, queue)?;
                } else {
                    revisit.push(PruneTarget::Budget { budget });
                }
            }
            target => {
                prune(tx, target)?;
                work += 1;
            }
        }
        tx.put(key, Record::Pruned)?;
        state.head += 1;
    }
    if previous != state {
        tx.put(state_key, Record::Maintenance(state))?;
    }
    schedule(tx, revisit, at)
}

pub(super) fn schedule(
    tx: &mut impl Transaction,
    targets: Vec<PruneTarget>,
    at: Timestamp,
) -> StorageResult<()> {
    for target in targets {
        let queue = match &target {
            PruneTarget::HostnameEpoch { .. } => Queue::HostnameEpoch,
            PruneTarget::Budget { budget } if !matches!(budget, ReceiptBudget::Ordinary(_)) => {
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

/// Checks receipt accounting: every receipt is in exactly one budget queue,
/// each queue's positions are contiguous, no metered budget holds more than
/// its quota, and every budget holding receipts is listed in its shared
/// queue exactly once.
#[cfg(any(test, feature = "testing"))]
pub(super) fn check_receipts(tx: &crate::store::MemoryTransaction) -> Result<(), String> {
    use std::collections::{BTreeMap, BTreeSet};
    let rows = tx.rows();
    let mut receipts = BTreeSet::new();
    let mut queues = BTreeMap::new();
    let mut entries = BTreeMap::<ReceiptBudget, Vec<(u64, ReceiptKey)>>::new();
    let mut visits = BTreeMap::<ReceiptBudget, usize>::new();
    for (key, row) in rows {
        match (key, row) {
            (RecordKey::Receipt(key), Record::Receipt { .. }) => {
                receipts.insert(key.clone());
            }
            (RecordKey::ReceiptQueue(budget), Record::ReceiptQueue(queue)) => {
                queues.insert(*budget, *queue);
            }
            (RecordKey::BudgetReceipt(budget, position), Record::BudgetReceipt { key, .. }) => {
                entries
                    .entry(*budget)
                    .or_default()
                    .push((*position, key.clone()));
            }
            (
                RecordKey::PruneQueue(_) | RecordKey::SchedulerPruneQueue(_),
                Record::PruneEntry {
                    target: PruneTarget::Budget { budget },
                    ..
                },
            ) => *visits.entry(*budget).or_default() += 1,
            (
                RecordKey::Receipt(_) | RecordKey::ReceiptQueue(_) | RecordKey::BudgetReceipt(..),
                row,
            ) => return Err(format!("{key:?} holds {row:?}")),
            _ => {}
        }
    }
    let mut queued = BTreeSet::new();
    for (budget, queue) in &queues {
        let held = entries.remove(budget).unwrap_or_default();
        let positions: Vec<_> = held.iter().map(|(position, _)| *position).collect();
        if positions != (queue.head..queue.tail).collect::<Vec<_>>() {
            return Err(format!("{budget:?} queue {queue:?} holds {positions:?}"));
        }
        if quota(*budget).is_some_and(|quota| queue.len() > u64::from(quota)) {
            return Err(format!("{budget:?} holds {} receipts", queue.len()));
        }
        if visits.remove(budget).unwrap_or(0) != usize::from(queue.listed) {
            return Err(format!("{budget:?} listing disagrees with {queue:?}"));
        }
        if queue.is_empty() && !queue.listed {
            return Err(format!("{budget:?} keeps an empty unlisted queue"));
        }
        for (_, key) in held {
            if !queued.insert(key.clone()) {
                return Err(format!("receipt {key:?} is queued twice"));
            }
        }
    }
    if let Some((budget, _)) = entries.into_iter().next() {
        return Err(format!("{budget:?} holds entries without a queue"));
    }
    if let Some((budget, _)) = visits.into_iter().next() {
        return Err(format!("{budget:?} is visited without a queue"));
    }
    if receipts != queued {
        return Err("receipts and budget queues differ".into());
    }
    Ok(())
}
