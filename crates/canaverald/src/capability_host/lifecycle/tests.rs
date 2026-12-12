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
                ledger_sequence: LifecycleSequence::Uninitialized,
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

    fn record_sequence(
        &self,
        _: LeaseTarget,
        execution: Uuid,
        expected: LifecycleSequence,
        next: LifecycleSequence,
    ) -> CapabilityResult<()> {
        let mut status = self.status.lock().unwrap();
        if status.execution != execution || status.ledger_sequence != expected {
            return Err(ErrorCode::CapabilityUnavailable);
        }
        status.ledger_sequence = next;
        Ok(())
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
    let provider = LifecycleProvider::create(directory.path(), target(), driver.clone())
        .await
        .unwrap();
    conformance::lifecycle::replay(&mut Harness(provider)).await;
    assert_eq!(driver.applied.load(Ordering::SeqCst), 3);
}

#[tokio::test]
async fn unknown_effect_requires_definite_observation_of_the_same_attempt() {
    let directory = tempfile::tempdir().unwrap();
    let driver = Arc::new(Fake::new(true));
    let provider = LifecycleProvider::create(directory.path(), target(), driver.clone())
        .await
        .unwrap();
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
        execution,
        sequence: (2 * MAX_LIFECYCLE_RECEIPTS) as u64,
        receipts,
        last_power: Some((execution, running())),
    };
    let path = directory.path().join("lifecycle.json");
    std::fs::write(&path, serde_json::to_vec(&ledger).unwrap()).unwrap();
    driver.status.lock().unwrap().ledger_sequence = LifecycleSequence::Committed(ledger.sequence);
    let provider = LifecycleProvider::open(directory.path(), target(), driver.clone())
        .await
        .unwrap();
    assert!(
        LifecycleProvider::open(directory.path(), target(), driver.clone())
            .await
            .is_err()
    );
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
    let held = LifecycleProvider::open(directory.path(), target(), driver.clone())
        .await
        .unwrap();
    assert_eq!(
        invoke(&held, LifecycleOperation::Start, 1).await,
        Err(ErrorCode::CapabilityUnavailable)
    );
    drop(held);
    let oversized = std::fs::File::create(path).unwrap();
    oversized.set_len(MAX_LIFECYCLE_LEDGER_BYTES + 1).unwrap();
    let held = LifecycleProvider::open(directory.path(), target(), driver)
        .await
        .unwrap();
    assert_eq!(
        invoke(&held, LifecycleOperation::Start, 1).await,
        Err(ErrorCode::CapabilityUnavailable)
    );
}

struct Silent(Fake);
impl LifecycleDriver for Silent {
    fn status(&self, target: LeaseTarget) -> CapabilityFuture<'_, LifecycleStatus> {
        self.0.status(target)
    }
    fn record_sequence(
        &self,
        target: LeaseTarget,
        execution: Uuid,
        expected: LifecycleSequence,
        next: LifecycleSequence,
    ) -> CapabilityResult<()> {
        self.0.record_sequence(target, execution, expected, next)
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
    let provider = LifecycleProvider::create(
        directory.path(),
        target(),
        Arc::new(Silent(Fake::new(false))),
    )
    .await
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

#[tokio::test]
async fn lifecycle_reopen_holds_missing_and_rolled_back_ledgers() {
    for rollback in [false, true] {
        let directory = tempfile::tempdir().unwrap();
        let driver = Arc::new(Fake::new(true));
        let provider = LifecycleProvider::create(directory.path(), target(), driver.clone())
            .await
            .unwrap();
        let path = directory.path().join("lifecycle.json");
        let before = std::fs::read(&path).unwrap();
        assert_eq!(
            invoke(&provider, LifecycleOperation::Restart, 1).await,
            Err(ErrorCode::CapabilityUnavailable)
        );
        assert_eq!(provider.agent(target()).await, None);
        drop(provider);
        if rollback {
            std::fs::write(&path, &before).unwrap();
        } else {
            std::fs::remove_file(&path).unwrap();
        }
        use tracing::instrument::WithSubscriber;
        let output = Arc::new(Mutex::new(Vec::new()));
        struct Capture(Arc<Mutex<Vec<u8>>>);
        impl std::io::Write for Capture {
            fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(data);
                Ok(data.len())
            }

            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let capture = output.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::WARN)
            .json()
            .with_writer(move || Capture(capture.clone()))
            .finish();
        let held = LifecycleProvider::open(directory.path(), target(), driver.clone())
            .with_subscriber(subscriber)
            .await
            .unwrap();
        {
            let output = output.lock().unwrap();
            let mut lines = output
                .split(|byte| *byte == b'\n')
                .filter(|line| !line.is_empty());
            let warning: serde_json::Value =
                serde_json::from_slice(lines.next().expect("ledger hold warning")).unwrap();
            assert_eq!(warning["level"], "WARN");
            assert_eq!(warning["fields"]["condition"], "lifecycle_ledger_held");
            assert_eq!(
                warning["fields"]["lease_id"],
                target().scope.lease_id.to_string()
            );
            assert!(lines.next().is_none());
        }
        assert!(held.ledger_held());
        assert_eq!(held.agent(target()).await, None);
        for (operation, id) in [
            (LifecycleOperation::Restart, 1),
            (LifecycleOperation::Start, 2),
        ] {
            assert_eq!(
                invoke(&held, operation, id).await,
                Err(ErrorCode::CapabilityUnavailable)
            );
        }
        assert_eq!(driver.applied.load(Ordering::SeqCst), 1);
        drop(held);
        assert!(
            LifecycleProvider::create(directory.path(), target(), driver.clone())
                .await
                .is_err()
        );
    }
}

#[tokio::test]
async fn lifecycle_prepare_refuses_a_replaced_execution() {
    let directory = tempfile::tempdir().unwrap();
    let driver = Arc::new(Fake::new(false));
    let provider = LifecycleProvider::create(directory.path(), target(), driver.clone())
        .await
        .unwrap();
    let original = std::fs::read(directory.path().join("lifecycle.json")).unwrap();
    driver.status.lock().unwrap().execution = Uuid::from_u128(77);
    // Keep the checkpoint number and contents otherwise identical. The
    // execution check must refuse before trying to advance the driver record.
    let result = provider
        .prepare(target(), Uuid::from_u128(1), LifecycleOperation::Stop)
        .await;
    assert!(matches!(result, Err(ErrorCode::CapabilityUnavailable)));
    assert!(provider.state.lock().unwrap().ledger.is_some());
    assert_eq!(provider.agent(target()).await, None);
    assert_eq!(
        std::fs::read(directory.path().join("lifecycle.json")).unwrap(),
        original
    );
    assert_eq!(driver.applied.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn lifecycle_execution_rechecks_the_persisted_pending_record_before_effect() {
    let directory = tempfile::tempdir().unwrap();
    let driver = Arc::new(Fake::new(false));
    let provider = LifecycleProvider::create(directory.path(), target(), driver.clone())
        .await
        .unwrap();
    let path = directory.path().join("lifecycle.json");
    let before = std::fs::read(&path).unwrap();
    let Admission::Apply(prepared) = provider
        .prepare(target(), Uuid::from_u128(1), LifecycleOperation::Stop)
        .await
        .unwrap()
    else {
        panic!("fresh intent must prepare");
    };
    std::fs::write(path, before).unwrap();
    assert_eq!(
        prepared.execute(&Authority).await,
        Err(ErrorCode::CapabilityUnavailable)
    );
    assert_eq!(driver.applied.load(Ordering::SeqCst), 0);
    assert_eq!(provider.agent(target()).await, None);
}

#[test]
fn dropping_the_directory_lock_releases_an_inherited_description() {
    let directory = tempfile::tempdir().unwrap();
    let held = LifecycleProvider::lock(directory.path()).unwrap();
    assert_eq!(
        LifecycleProvider::lock(directory.path())
            .err()
            .unwrap()
            .kind(),
        io::ErrorKind::WouldBlock
    );
    // Like a fork before exec, a duplicate keeps the same open file
    // description alive after the provider's descriptor is closed.
    let inherited = held.try_clone().unwrap();
    drop(held);
    let _reopened = LifecycleProvider::lock(directory.path()).unwrap();
    drop(inherited);
}
