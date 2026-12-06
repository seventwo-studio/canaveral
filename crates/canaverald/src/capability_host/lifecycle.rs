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

const LEDGER_FORMAT: u16 = 1;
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

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct LifecycleStatus {
    pub execution: Uuid,
    pub power: LifecyclePower,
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

#[derive(Clone, Copy, Serialize, Deserialize)]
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

#[derive(Clone, Serialize, Deserialize)]
struct Ledger {
    format: u16,
    target: LeaseTarget,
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
                    && !attempt.execution.is_nil()
            })
    }
}

struct State {
    ledger: Ledger,
    applying: bool,
    failed: bool,
    observing: bool,
}

/// Open this inside the supervisor's private, durable per-lease directory.
/// Keep it through daemon restarts. Remove it with the lease's confirmed
/// destruction, never on a temporary stop.
pub struct LifecycleProvider {
    directory: PathBuf,
    lock: File,
    driver: Arc<dyn LifecycleDriver>,
    state: Mutex<State>,
}

pub(super) enum Admission {
    Replay(CapabilityResult<()>),
    Apply(Prepared),
}

impl LifecycleProvider {
    pub fn open(
        directory: &Path,
        target: LeaseTarget,
        driver: Arc<dyn LifecycleDriver>,
    ) -> io::Result<Arc<Self>> {
        let lock = File::from(rustix::fs::open(
            directory,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )?);
        rustix::fs::flock(&lock, rustix::fs::FlockOperation::NonBlockingLockExclusive)?;
        let ledger = match rustix::fs::openat(
            &lock,
            "lifecycle.json",
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        ) {
            Ok(file) => {
                let file = File::from(file);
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
                ledger
            }
            Err(rustix::io::Errno::NOENT) => Ledger {
                format: LEDGER_FORMAT,
                target,
                receipts: BTreeMap::new(),
                last_power: None,
            },
            Err(error) => return Err(error.into()),
        };
        if ledger.pending().is_some() && tokio::runtime::Handle::try_current().is_err() {
            return Err(io::Error::other(
                "Lifecycle recovery requires a running node executor",
            ));
        }
        let provider = Arc::new(Self {
            directory: directory.to_owned(),
            lock,
            driver,
            state: Mutex::new(State {
                ledger,
                applying: false,
                failed: false,
                observing: false,
            }),
        });
        provider.spawn_observer();
        Ok(provider)
    }

    fn save(&self, state: &mut State, next: Ledger) -> CapabilityResult<()> {
        let persist = || -> io::Result<()> {
            let bytes = serde_json::to_vec(&next)?;
            if bytes.len() as u64 > MAX_LIFECYCLE_LEDGER_BYTES {
                return Err(io::Error::other("Lifecycle ledger exceeds its bound"));
            }
            let mut file = tempfile::NamedTempFile::new_in(&self.directory)?;
            file.write_all(&bytes)?;
            file.as_file().sync_all()?;
            file.persist(self.directory.join("lifecycle.json"))?;
            self.lock.sync_all()
        };
        if persist().is_err() {
            state.failed = true;
            return Err(ErrorCode::CapabilityUnavailable);
        }
        state.ledger = next;
        Ok(())
    }

    fn admission(
        state: &State,
        id: Uuid,
        operation: LifecycleOperation,
    ) -> CapabilityResult<Option<Admission>> {
        if state.failed {
            return Err(ErrorCode::CapabilityUnavailable);
        }
        if let Some(receipt) = state.ledger.receipts.get(&id) {
            if receipt.attempt().operation != operation {
                return Err(ErrorCode::OperationConflict);
            }
            return match receipt {
                Receipt::Pending(_) => Err(ErrorCode::CapabilityUnavailable),
                Receipt::Complete { result, .. } => Ok(Some(Admission::Replay(*result))),
            };
        }
        if state.ledger.pending().is_some() {
            return Err(ErrorCode::CapabilityUnavailable);
        }
        if state.ledger.receipts.len() >= MAX_LIFECYCLE_RECEIPTS {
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
        {
            let state = self.state.lock().map_err(|_| ErrorCode::Internal)?;
            if target != state.ledger.target || id.is_nil() {
                return Err(ErrorCode::InvalidRequest);
            }
            if let Some(replay) = Self::admission(&state, id, operation)? {
                return Ok(replay);
            }
        }
        let status = timeout(CAPABILITY_CONNECT_TIMEOUT, self.driver.status(target))
            .await
            .map_err(|_| ErrorCode::CapabilityUnavailable)??;
        if status.execution.is_nil() {
            return Err(ErrorCode::CapabilityUnavailable);
        }
        let mut state = self.state.lock().map_err(|_| ErrorCode::Internal)?;
        if let Some(replay) = Self::admission(&state, id, operation)? {
            return Ok(replay);
        }
        if state
            .ledger
            .last_power
            .is_some_and(|(execution, _)| execution != status.execution)
        {
            return Err(ErrorCode::CapabilityUnavailable);
        }
        let attempt = LifecycleAttempt {
            target,
            execution: status.execution,
            operation_id: id,
            operation,
            before: status.power,
        };
        let mut ledger = state.ledger.clone();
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
        if state.failed || state.ledger.pending() != Some(attempt) || observed.attempt != attempt {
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
        let mut ledger = state.ledger.clone();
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
        let status = timeout(CAPABILITY_CONNECT_TIMEOUT, self.driver.status(target))
            .await
            .ok()?
            .ok()?;
        let state = self.state.lock().ok()?;
        if state.failed || target != state.ledger.target || state.ledger.pending().is_some() {
            return None;
        }
        if state
            .ledger
            .last_power
            .is_some_and(|expected| expected != (status.execution, status.power))
        {
            return None;
        }
        status.power.agent()
    }

    fn spawn_observer(self: &Arc<Self>) {
        {
            let Ok(mut state) = self.state.lock() else {
                return;
            };
            if state.observing || state.failed || state.ledger.pending().is_none() {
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
                    let Some(attempt) = state.ledger.pending().filter(|_| !state.failed) else {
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
