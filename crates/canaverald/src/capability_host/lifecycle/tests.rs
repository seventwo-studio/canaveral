use super::*;
use canaveral_capability::{conformance, Error, Operation};
use canaveral_domain::{LeaseScope, NodeActor, ProjectScope};
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::sync::Notify;

const WAIT: std::time::Duration = std::time::Duration::from_secs(8);

fn target() -> LeaseTarget {
    LeaseTarget {
        scope: LeaseScope {
            project: ProjectScope {
                organisation_id: Uuid::from_u128(1),
                project_id: Uuid::from_u128(2),
            },
            request_id: Uuid::from_u128(3),
            lease_id: Uuid::from_u128(4),
        },
        node: NodeActor {
            node_id: Uuid::from_u128(5),
            incarnation: 1,
        },
    }
}

fn running() -> LifecyclePower {
    LifecyclePower::Running {
        agent: NonZeroU64::new(1),
    }
}

struct Authority;
impl LifecycleAuthority for Authority {
    fn check(&self) -> CapabilityFuture<'_, ()> {
        Box::pin(async { Ok(()) })
    }
}

struct Fake {
    status: Mutex<LifecycleStatus>,
    pending: Mutex<Option<LifecycleAttempt>>,
    observation: Mutex<Option<LifecycleObservation>>,
    observing: Notify,
    applied: AtomicUsize,
    uncertain: bool,
}

impl Fake {
    fn new(uncertain: bool) -> Self {
        Self {
            status: Mutex::new(LifecycleStatus {
                execution: Uuid::from_u128(6),
                power: running(),
            }),
            pending: Mutex::new(None),
            observation: Mutex::new(None),
            observing: Notify::new(),
            applied: AtomicUsize::new(0),
            uncertain,
        }
    }
}

impl LifecycleDriver for Fake {
    fn status(&self, _: LeaseTarget) -> CapabilityFuture<'_, LifecycleStatus> {
        Box::pin(async { Ok(*self.status.lock().unwrap()) })
    }

    fn apply<'a>(
        &'a self,
        attempt: LifecycleAttempt,
        authority: &'a dyn LifecycleAuthority,
    ) -> CapabilityFuture<'a, Option<LifecycleObservation>> {
        Box::pin(async move {
            authority.check().await?;
            self.applied.fetch_add(1, Ordering::SeqCst);
            *self.pending.lock().unwrap() = Some(attempt);
            if self.uncertain {
                return Ok(None);
            }
            let mut status = self.status.lock().unwrap();
            let power = match attempt.operation {
                LifecycleOperation::Stop => LifecyclePower::Stopped,
                LifecycleOperation::Start => running(),
                LifecycleOperation::Restart => LifecyclePower::Running {
                    agent: NonZeroU64::new(2),
                },
            };
            status.power = power;
            Ok(Some(LifecycleObservation {
                attempt,
                power,
                result: Ok(()),
            }))
        })
    }

    fn observe(&self, _: LifecycleAttempt) -> CapabilityFuture<'_, Option<LifecycleObservation>> {
        Box::pin(async {
            let observation = *self.observation.lock().unwrap();
            self.observing.notify_one();
            Ok(observation)
        })
    }
}

async fn invoke(
    provider: &Arc<LifecycleProvider>,
    operation: LifecycleOperation,
    id: u128,
) -> CapabilityResult<()> {
    match provider
        .prepare(target(), Uuid::from_u128(id), operation)
        .await?
    {
        Admission::Replay(reply) => reply,
        Admission::Apply(prepared) => prepared.execute(&Authority).await,
    }
}

struct Harness(Arc<LifecycleProvider>);

impl conformance::lifecycle::Harness for Harness {
    async fn invoke(
        &mut self,
        operation: Operation,
        operation_id: u128,
    ) -> canaveral_capability::Result<()> {
        invoke(
            &self.0,
            LifecycleOperation::from_operation(operation).unwrap(),
            operation_id,
        )
        .await
        .map_err(|error| {
            assert_eq!(error, ErrorCode::OperationConflict);
            Error::Conflict
        })
    }
}

#[tokio::test]
async fn lifecycle_conformance_against_fake_driver() {
    let directory = tempfile::tempdir().unwrap();
    let driver = Arc::new(Fake::new(false));
    let provider = LifecycleProvider::open(directory.path(), target(), driver.clone()).unwrap();
    conformance::lifecycle::replay(&mut Harness(provider)).await;
    assert_eq!(driver.applied.load(Ordering::SeqCst), 3);
}

#[tokio::test]
async fn unknown_effect_requires_definite_observation_of_the_same_attempt() {
    let directory = tempfile::tempdir().unwrap();
    let driver = Arc::new(Fake::new(true));
    let provider = LifecycleProvider::open(directory.path(), target(), driver.clone()).unwrap();
    assert_eq!(
        invoke(&provider, LifecycleOperation::Restart, 1).await,
        Err(ErrorCode::CapabilityUnavailable)
    );
    let attempt = driver.pending.lock().unwrap().unwrap();
    assert_eq!(
        invoke(&provider, LifecycleOperation::Restart, 1).await,
        Err(ErrorCode::CapabilityUnavailable)
    );
    assert_eq!(
        invoke(&provider, LifecycleOperation::Start, 1).await,
        Err(ErrorCode::OperationConflict)
    );
    assert_eq!(
        invoke(&provider, LifecycleOperation::Start, 2).await,
        Err(ErrorCode::CapabilityUnavailable)
    );
    assert_eq!(provider.agent(target()).await, None);

    let new_power = LifecyclePower::Running {
        agent: NonZeroU64::new(2),
    };
    for wrong in [
        LifecycleAttempt {
            execution: Uuid::from_u128(999),
            ..attempt
        },
        LifecycleAttempt {
            operation_id: Uuid::from_u128(999),
            ..attempt
        },
    ] {
        let observed = LifecycleObservation {
            attempt: wrong,
            power: new_power,
            result: Ok(()),
        };
        assert_eq!(
            provider.settle(attempt, observed),
            Err(ErrorCode::CapabilityUnavailable)
        );
        assert_eq!(
            invoke(&provider, LifecycleOperation::Start, 2).await,
            Err(ErrorCode::CapabilityUnavailable)
        );
    }
    let stale = LifecycleObservation {
        attempt,
        power: running(),
        result: Ok(()),
    };
    assert_eq!(
        provider.settle(attempt, stale),
        Err(ErrorCode::CapabilityUnavailable)
    );
    assert_eq!(
        invoke(&provider, LifecycleOperation::Restart, 1).await,
        Err(ErrorCode::CapabilityUnavailable)
    );

    *driver.observation.lock().unwrap() = Some(LifecycleObservation {
        attempt,
        power: new_power,
        result: Ok(()),
    });
    driver.status.lock().unwrap().power = new_power;
    timeout(WAIT, driver.observing.notified()).await.unwrap();
    timeout(WAIT, async {
        while invoke(&provider, LifecycleOperation::Restart, 1).await
            == Err(ErrorCode::CapabilityUnavailable)
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(provider.agent(target()).await, NonZeroU64::new(2));
    assert_eq!(driver.applied.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn lifecycle_receipts_remain_replayable_at_the_ledger_limit() {
    let directory = tempfile::tempdir().unwrap();
    let driver = Arc::new(Fake::new(false));
    let execution = driver.status.lock().unwrap().execution;
    let receipts = (1..=MAX_LIFECYCLE_RECEIPTS as u128)
        .map(|number| {
            let operation_id = Uuid::from_u128(number);
            let attempt = LifecycleAttempt {
                target: target(),
                execution,
                operation_id,
                operation: LifecycleOperation::Start,
                before: running(),
            };
            (
                operation_id,
                Receipt::Complete {
                    attempt,
                    power: running(),
                    result: Ok(()),
                },
            )
        })
        .collect();
    let ledger = Ledger {
        format: LEDGER_FORMAT,
        target: target(),
        receipts,
        last_power: Some((execution, running())),
    };
    let path = directory.path().join("lifecycle.json");
    std::fs::write(&path, serde_json::to_vec(&ledger).unwrap()).unwrap();
    let provider = LifecycleProvider::open(directory.path(), target(), driver.clone()).unwrap();
    assert!(LifecycleProvider::open(directory.path(), target(), driver.clone()).is_err());
    assert_eq!(
        invoke(&provider, LifecycleOperation::Start, 1).await,
        Ok(())
    );
    assert_eq!(
        invoke(
            &provider,
            LifecycleOperation::Stop,
            MAX_LIFECYCLE_RECEIPTS as u128 + 1
        )
        .await,
        Err(ErrorCode::CapabilityLimitExceeded)
    );
    assert_eq!(driver.applied.load(Ordering::SeqCst), 0);
    drop(provider);

    let future = Ledger {
        format: LEDGER_FORMAT + 1,
        ..ledger
    };
    std::fs::write(&path, serde_json::to_vec(&future).unwrap()).unwrap();
    assert!(LifecycleProvider::open(directory.path(), target(), driver.clone()).is_err());
    let oversized = std::fs::File::create(path).unwrap();
    oversized.set_len(MAX_LIFECYCLE_LEDGER_BYTES + 1).unwrap();
    assert!(LifecycleProvider::open(directory.path(), target(), driver).is_err());
}

struct Silent(Fake);
impl LifecycleDriver for Silent {
    fn status(&self, target: LeaseTarget) -> CapabilityFuture<'_, LifecycleStatus> {
        self.0.status(target)
    }
    fn apply<'a>(
        &'a self,
        _: LifecycleAttempt,
        _: &'a dyn LifecycleAuthority,
    ) -> CapabilityFuture<'a, Option<LifecycleObservation>> {
        Box::pin(std::future::pending())
    }
    fn observe(&self, _: LifecycleAttempt) -> CapabilityFuture<'_, Option<LifecycleObservation>> {
        Box::pin(async { Ok(None) })
    }
}

#[tokio::test(start_paused = true)]
async fn lifecycle_effect_deadline_preserves_the_hold() {
    let directory = tempfile::tempdir().unwrap();
    let provider = LifecycleProvider::open(
        directory.path(),
        target(),
        Arc::new(Silent(Fake::new(false))),
    )
    .unwrap();
    let now = tokio::time::Instant::now();
    assert_eq!(
        invoke(&provider, LifecycleOperation::Stop, 1).await,
        Err(ErrorCode::CapabilityUnavailable)
    );
    assert_eq!(now.elapsed(), LIFECYCLE_EFFECT_TIMEOUT);
    assert_eq!(
        invoke(&provider, LifecycleOperation::Start, 2).await,
        Err(ErrorCode::CapabilityUnavailable)
    );
}
