use super::{
    CapabilityFuture, CapabilityResult, CAPABILITY_CONNECT_TIMEOUT, CAPABILITY_REVOCATION_POLL,
};
use canaveral_capability::Operation;
use canaveral_domain::{ErrorCode, LeaseTarget};
use rustix::fs::{Mode, OFlags};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{self, Read, Write};
use std::num::NonZeroU64;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use tokio::time::{interval, timeout, MissedTickBehavior};
use uuid::Uuid;

const LEDGER_FORMAT: u16 = 2;
const MAX_LIFECYCLE_RECEIPTS: usize = 128;
const MAX_LIFECYCLE_LEDGER_BYTES: u64 = 128 * 1024;
const LIFECYCLE_EFFECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LifecycleOperation {
    Start,
    Stop,
    Restart,
}

impl LifecycleOperation {
    pub(super) const OPERATIONS: [Operation; 3] = [
        Operation::LifecycleStart,
        Operation::LifecycleStop,
        Operation::LifecycleRestart,
    ];

    pub fn from_operation(operation: Operation) -> Option<Self> {
        match operation {
            Operation::LifecycleStart => Some(Self::Start),
            Operation::LifecycleStop => Some(Self::Stop),
            Operation::LifecycleRestart => Some(Self::Restart),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LifecyclePower {
    Stopped,
    Running { agent: Option<NonZeroU64> },
}

impl LifecyclePower {
    fn agent(self) -> Option<NonZeroU64> {
        match self {
            Self::Stopped => None,
            Self::Running { agent } => agent,
        }
    }
}

/// Durable checkpoint in the supervisor's execution record, separate from
/// the daemon's ledger. Updating is an interrupted write until confirmed.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LifecycleSequence {
    Uninitialized,
    Updating(u64),
    Committed(u64),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct LifecycleStatus {
    pub execution: Uuid,
    pub power: LifecyclePower,
    pub ledger_sequence: LifecycleSequence,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct LifecycleAttempt {
    pub target: LeaseTarget,
    pub execution: Uuid,
    pub operation_id: Uuid,
    pub operation: LifecycleOperation,
    before: LifecyclePower,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct LifecycleObservation {
    pub attempt: LifecycleAttempt,
    pub power: LifecyclePower,
    pub result: CapabilityResult<()>,
}

/// The lease fence must be checked at the effect boundary. A driver that
/// delegates or queues work passes the fence through to the eventual owner.
pub trait LifecycleAuthority: Send + Sync {
    fn check(&self) -> CapabilityFuture<'_, ()>;
}

/// One supervisor-owned execution generation for a lease. The driver
/// persists or observes the identity of an effect before reporting it as
/// definite. A refusal must prove that this attempt has no pending effects.
/// Dropping apply must cancel unfenced work. A driver with detached work
/// must fence that work against lease termination independently.
pub trait LifecycleDriver: Send + Sync {
    fn status(&self, target: LeaseTarget) -> CapabilityFuture<'_, LifecycleStatus>;

    /// Atomically compare and durably replace the sequence in the execution
    /// record. Refuse an execution or expected-sequence mismatch. A retired
    /// execution must never become uninitialized again.
    fn record_sequence(
        &self,
        target: LeaseTarget,
        execution: Uuid,
        expected: LifecycleSequence,
        next: LifecycleSequence,
    ) -> CapabilityResult<()>;

    /// Recheck the attempt's execution and the lease authority immediately
    /// before the effect, including when a separate worker performs it.
    fn apply<'a>(
        &'a self,
        attempt: LifecycleAttempt,
        authority: &'a dyn LifecycleAuthority,
    ) -> CapabilityFuture<'a, Option<LifecycleObservation>>;

    fn observe(
        &self,
        attempt: LifecycleAttempt,
    ) -> CapabilityFuture<'_, Option<LifecycleObservation>>;
}

#[derive(Clone, Copy, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Receipt {
    Pending(LifecycleAttempt),
    Complete {
        attempt: LifecycleAttempt,
        power: LifecyclePower,
        result: CapabilityResult<()>,
    },
}

impl Receipt {
    fn attempt(self) -> LifecycleAttempt {
        match self {
            Self::Pending(attempt) | Self::Complete { attempt, .. } => attempt,
        }
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
struct Ledger {
    format: u16,
    target: LeaseTarget,
    execution: Uuid,
    sequence: u64,
    receipts: BTreeMap<Uuid, Receipt>,
    last_power: Option<(Uuid, LifecyclePower)>,
}

impl Ledger {
    fn pending(&self) -> Option<LifecycleAttempt> {
        self.receipts.values().find_map(|receipt| match receipt {
            Receipt::Pending(attempt) => Some(*attempt),
            _ => None,
        })
    }

    fn validate(&self, target: LeaseTarget) -> bool {
        self.format == LEDGER_FORMAT
            && self.target == target
            && !self.execution.is_nil()
            && self
                .last_power
                .is_none_or(|(execution, _)| execution == self.execution)
            && self.receipts.len() <= MAX_LIFECYCLE_RECEIPTS
            && self
                .receipts
                .values()
                .filter(|receipt| matches!(receipt, Receipt::Pending(_)))
                .count()
                <= 1
            && self.receipts.iter().all(|(id, receipt)| {
                let attempt = receipt.attempt();
                attempt.target == target
                    && attempt.operation_id == *id
                    && !id.is_nil()
                    && attempt.execution == self.execution
            })
    }
}

struct State {
    ledger: Option<Ledger>,
    applying: bool,
    observing: bool,
}

/// Open this inside the supervisor's private, durable per-lease directory.
/// Keep it through daemon restarts. Remove it with the lease's confirmed
/// destruction, never on a temporary stop.
pub struct LifecycleProvider {
    target: LeaseTarget,
    directory: PathBuf,
    lock: Option<DirectoryLock>,
    driver: Arc<dyn LifecycleDriver>,
    state: Mutex<State>,
}

/// The exclusive flock on the per-lease directory, released on drop.
struct DirectoryLock(File);

impl std::ops::Deref for DirectoryLock {
    type Target = File;

    fn deref(&self) -> &File {
        &self.0
    }
}

impl Drop for DirectoryLock {
    fn drop(&mut self) {
        // A concurrent spawn can inherit the open file description before
        // exec closes its CLOEXEC descriptor. Release this guard's lock now.
        let _ = rustix::fs::flock(&self.0, rustix::fs::FlockOperation::Unlock);
    }
}

pub(super) enum Admission {
    Replay(CapabilityResult<()>),
    Apply(Prepared),
}

impl LifecycleProvider {
    /// Provision the ledger once while creating an execution. The caller
    /// keeps the execution unavailable until this has durably returned.
    pub async fn create(
        directory: &Path,
        target: LeaseTarget,
        driver: Arc<dyn LifecycleDriver>,
    ) -> io::Result<Arc<Self>> {
        let lock = Self::lock(directory)?;
        let path = directory.join("lifecycle.json");
        match std::fs::symlink_metadata(&path) {
            Ok(_) => return Err(io::Error::from(io::ErrorKind::AlreadyExists)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        let status = Self::status(&*driver, target)
            .await
            .map_err(|error| io::Error::other(error.code()))?;
        if status.execution.is_nil() || status.ledger_sequence != LifecycleSequence::Uninitialized {
            return Err(io::Error::other(
                "Lifecycle execution already checkpointed or invalid",
            ));
        }
        let ledger = Ledger {
            format: LEDGER_FORMAT,
            target,
            execution: status.execution,
            sequence: 0,
            receipts: BTreeMap::new(),
            last_power: Some((status.execution, status.power)),
        };
        let updating = LifecycleSequence::Updating(0);
        driver
            .record_sequence(
                target,
                status.execution,
                LifecycleSequence::Uninitialized,
                updating,
            )
            .map_err(|error| io::Error::other(error.code()))?;
        Self::persist(directory, &lock, &ledger, true)?;
        driver
            .record_sequence(
                target,
                status.execution,
                updating,
                LifecycleSequence::Committed(0),
            )
            .map_err(|error| io::Error::other(error.code()))?;
        Ok(Self::new(
            directory,
            Some(lock),
            target,
            driver,
            Some(ledger),
        ))
    }

    /// Reattach an existing execution. A missing, rolled-back or interrupted
    /// ledger still returns a provider, so its guest admission also stays held.
    pub async fn open(
        directory: &Path,
        target: LeaseTarget,
        driver: Arc<dyn LifecycleDriver>,
    ) -> io::Result<Arc<Self>> {
        let lock = match Self::lock(directory) {
            Ok(lock) => Some(lock),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Err(error),
            Err(_) => None,
        };
        let status = Self::status(&*driver, target).await;
        let ledger = lock
            .as_ref()
            .and_then(|lock| Self::load(lock, target).ok())
            .filter(|ledger| {
                status.is_ok_and(|status| {
                    ledger.execution == status.execution
                        && status.ledger_sequence == LifecycleSequence::Committed(ledger.sequence)
                })
            });
        if ledger.is_none() {
            tracing::warn!(lease_id = %target.scope.lease_id, condition = "lifecycle_ledger_held", "Lifecycle checkpoint requires operator recovery");
        }
        let provider = Self::new(directory, lock, target, driver, ledger);
        provider.spawn_observer();
        Ok(provider)
    }

    /// True when the supervisor needs to recover the execution checkpoint.
    pub fn ledger_held(&self) -> bool {
        self.state
            .lock()
            .map_or(true, |state| state.ledger.is_none())
    }

    fn new(
        directory: &Path,
        lock: Option<DirectoryLock>,
        target: LeaseTarget,
        driver: Arc<dyn LifecycleDriver>,
        ledger: Option<Ledger>,
    ) -> Arc<Self> {
        Arc::new(Self {
            target,
            directory: directory.to_owned(),
            lock,
            driver,
            state: Mutex::new(State {
                ledger,
                applying: false,
                observing: false,
            }),
        })
    }

    fn lock(directory: &Path) -> io::Result<DirectoryLock> {
        let lock = File::from(rustix::fs::open(
            directory,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )?);
        rustix::fs::flock(&lock, rustix::fs::FlockOperation::NonBlockingLockExclusive)?;
        Ok(DirectoryLock(lock))
    }

    fn load(lock: &File, target: LeaseTarget) -> io::Result<Ledger> {
        let file = File::from(rustix::fs::openat(
            lock,
            "lifecycle.json",
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        )?);
        if !file.metadata()?.is_file() {
            return Err(io::Error::other("Lifecycle ledger is not a regular file"));
        }
        let mut bytes = Vec::new();
        file.take(MAX_LIFECYCLE_LEDGER_BYTES + 1)
            .read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX_LIFECYCLE_LEDGER_BYTES {
            return Err(io::Error::other("Lifecycle ledger exceeds its bound"));
        }
        let ledger: Ledger = serde_json::from_slice(&bytes)?;
        if !ledger.validate(target) {
            return Err(io::Error::other("invalid Lifecycle ledger"));
        }
        Ok(ledger)
    }

    fn read_ledger(&self) -> Option<Ledger> {
        Self::load(self.lock.as_ref()?, self.target).ok()
    }

    async fn status(
        driver: &dyn LifecycleDriver,
        target: LeaseTarget,
    ) -> CapabilityResult<LifecycleStatus> {
        timeout(CAPABILITY_CONNECT_TIMEOUT, driver.status(target))
            .await
            .map_err(|_| ErrorCode::CapabilityUnavailable)?
    }

    fn persist(directory: &Path, lock: &File, ledger: &Ledger, create: bool) -> io::Result<()> {
        let bytes = serde_json::to_vec(ledger)?;
        if bytes.len() as u64 > MAX_LIFECYCLE_LEDGER_BYTES {
            return Err(io::Error::other("Lifecycle ledger exceeds its bound"));
        }
        let mut file = tempfile::NamedTempFile::new_in(directory)?;
        file.write_all(&bytes)?;
        file.as_file().sync_all()?;
        let path = directory.join("lifecycle.json");
        if create {
            file.persist_noclobber(path)?;
        } else {
            file.persist(path)?;
        }
        lock.sync_all()
    }

    fn verify<'a>(
        &self,
        state: &'a State,
        status: LifecycleStatus,
    ) -> CapabilityResult<&'a Ledger> {
        let ledger = state
            .ledger
            .as_ref()
            .ok_or(ErrorCode::CapabilityUnavailable)?;
        if ledger.execution != status.execution
            || status.ledger_sequence != LifecycleSequence::Committed(ledger.sequence)
            || self.read_ledger().as_ref() != Some(ledger)
        {
            return Err(ErrorCode::CapabilityUnavailable);
        }
        Ok(ledger)
    }

    fn save(&self, state: &mut State, mut next: Ledger) -> CapabilityResult<()> {
        let current = state
            .ledger
            .take()
            .ok_or(ErrorCode::CapabilityUnavailable)?;
        if self.read_ledger().as_ref() != Some(&current) {
            return Err(ErrorCode::CapabilityUnavailable);
        }
        next.sequence = current
            .sequence
            .checked_add(1)
            .ok_or(ErrorCode::CapabilityUnavailable)?;
        let updating = LifecycleSequence::Updating(next.sequence);
        self.driver.record_sequence(
            self.target,
            next.execution,
            LifecycleSequence::Committed(current.sequence),
            updating,
        )?;
        let lock = self.lock.as_ref().ok_or(ErrorCode::CapabilityUnavailable)?;
        Self::persist(&self.directory, lock, &next, false)
            .map_err(|_| ErrorCode::CapabilityUnavailable)?;
        self.driver.record_sequence(
            self.target,
            next.execution,
            updating,
            LifecycleSequence::Committed(next.sequence),
        )?;
        state.ledger = Some(next);
        Ok(())
    }

    fn admission(
        ledger: &Ledger,
        id: Uuid,
        operation: LifecycleOperation,
    ) -> CapabilityResult<Option<Admission>> {
        if let Some(receipt) = ledger.receipts.get(&id) {
            if receipt.attempt().operation != operation {
                return Err(ErrorCode::OperationConflict);
            }
            return match receipt {
                Receipt::Pending(_) => Err(ErrorCode::CapabilityUnavailable),
                Receipt::Complete { result, .. } => Ok(Some(Admission::Replay(*result))),
            };
        }
        if ledger.pending().is_some() {
            return Err(ErrorCode::CapabilityUnavailable);
        }
        if ledger.receipts.len() >= MAX_LIFECYCLE_RECEIPTS {
            return Err(ErrorCode::CapabilityLimitExceeded);
        }
        Ok(None)
    }

    pub(super) async fn prepare(
        self: &Arc<Self>,
        target: LeaseTarget,
        id: Uuid,
        operation: LifecycleOperation,
    ) -> CapabilityResult<Admission> {
        if target != self.target || id.is_nil() {
            return Err(ErrorCode::InvalidRequest);
        }
        let status = Self::status(&*self.driver, target).await?;
        let mut state = self.state.lock().map_err(|_| ErrorCode::Internal)?;
        let ledger = self.verify(&state, status)?;
        if let Some(replay) = Self::admission(ledger, id, operation)? {
            return Ok(replay);
        }
        let attempt = LifecycleAttempt {
            target,
            execution: status.execution,
            operation_id: id,
            operation,
            before: status.power,
        };
        let mut ledger = ledger.clone();
        ledger.receipts.insert(id, Receipt::Pending(attempt));
        self.save(&mut state, ledger)?;
        // Observation cannot race a live effect. It resumes even if the
        // handler or daemon loses the effect's reply.
        state.applying = true;
        Ok(Admission::Apply(Prepared {
            provider: self.clone(),
            attempt,
        }))
    }

    fn settle(
        &self,
        attempt: LifecycleAttempt,
        observed: LifecycleObservation,
    ) -> CapabilityResult<()> {
        let mut state = self.state.lock().map_err(|_| ErrorCode::Internal)?;
        let ledger = state
            .ledger
            .as_ref()
            .ok_or(ErrorCode::CapabilityUnavailable)?;
        if ledger.pending() != Some(attempt) || observed.attempt != attempt {
            return Err(ErrorCode::CapabilityUnavailable);
        }
        if observed.result.is_ok() {
            let valid = match (attempt.operation, observed.power) {
                (LifecycleOperation::Stop, LifecyclePower::Stopped) => true,
                (LifecycleOperation::Start, LifecyclePower::Running { .. }) => true,
                (LifecycleOperation::Restart, LifecyclePower::Running { agent }) => attempt
                    .before
                    .agent()
                    .is_none_or(|old| agent.is_some_and(|new| old != new)),
                _ => false,
            };
            if !valid {
                return Err(ErrorCode::CapabilityUnavailable);
            }
        }
        let mut ledger = ledger.clone();
        ledger.last_power = Some((attempt.execution, observed.power));
        ledger.receipts.insert(
            attempt.operation_id,
            Receipt::Complete {
                attempt,
                power: observed.power,
                result: observed.result,
            },
        );
        self.save(&mut state, ledger)
    }

    pub(super) async fn agent(&self, target: LeaseTarget) -> Option<NonZeroU64> {
        if target != self.target {
            return None;
        }
        let status = Self::status(&*self.driver, target).await.ok()?;
        let state = self.state.lock().ok()?;
        let ledger = self.verify(&state, status).ok()?;
        if ledger.pending().is_some()
            || ledger
                .last_power
                .is_some_and(|(_, expected)| expected != status.power)
        {
            return None;
        }
        status.power.agent()
    }

    async fn check_attempt(&self, attempt: LifecycleAttempt) -> CapabilityResult<()> {
        let status = Self::status(&*self.driver, attempt.target).await?;
        let state = self.state.lock().map_err(|_| ErrorCode::Internal)?;
        if self.verify(&state, status)?.pending() != Some(attempt) {
            return Err(ErrorCode::CapabilityUnavailable);
        }
        Ok(())
    }

    fn spawn_observer(self: &Arc<Self>) {
        {
            let Ok(mut state) = self.state.lock() else {
                return;
            };
            if state.observing || state.ledger.as_ref().and_then(Ledger::pending).is_none() {
                return;
            }
            state.observing = true;
        }
        let weak = Arc::downgrade(self);
        tokio::spawn(async move {
            let mut ticks = interval(CAPABILITY_REVOCATION_POLL);
            ticks.set_missed_tick_behavior(MissedTickBehavior::Skip);
            loop {
                ticks.tick().await;
                let Some(provider) = weak.upgrade() else {
                    break;
                };
                let attempt = {
                    let Ok(mut state) = provider.state.lock() else {
                        break;
                    };
                    let Some(attempt) = state.ledger.as_ref().and_then(Ledger::pending) else {
                        state.observing = false;
                        break;
                    };
                    (!state.applying).then_some(attempt)
                };
                if let Some(attempt) = attempt {
                    if let Ok(Ok(Some(observed))) =
                        timeout(CAPABILITY_CONNECT_TIMEOUT, provider.driver.observe(attempt)).await
                    {
                        let _ = provider.settle(attempt, observed);
                    }
                }
            }
        });
    }
}

pub(super) struct Prepared {
    provider: Arc<LifecycleProvider>,
    attempt: LifecycleAttempt,
}

impl Prepared {
    pub(super) async fn execute(self, authority: &dyn LifecycleAuthority) -> CapabilityResult<()> {
        self.provider.check_attempt(self.attempt).await?;
        authority.check().await?;
        let observed = timeout(
            LIFECYCLE_EFFECT_TIMEOUT,
            self.provider.driver.apply(self.attempt, authority),
        )
        .await
        .map_err(|_| ErrorCode::CapabilityUnavailable)??
        .ok_or(ErrorCode::CapabilityUnavailable)?;
        self.provider.settle(self.attempt, observed)?;
        observed.result
    }
}

impl Drop for Prepared {
    fn drop(&mut self) {
        if let Ok(mut state) = self.provider.state.lock() {
            state.applying = false;
        }
        self.provider.spawn_observer();
    }
}

#[cfg(test)]
mod tests;
