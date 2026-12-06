use super::*;
use std::num::NonZeroU64;
use std::os::unix::fs::PermissionsExt;
use std::sync::{Arc, Mutex};

#[derive(Clone, Copy)]
struct Object {
    root: Uuid,
    owner: Execution,
    stamp: Uuid,
    state: EngineMember,
}

#[derive(Default)]
struct Fixture {
    objects: BTreeMap<String, Object>,
    calls: Vec<Effect>,
    stop_after: Option<usize>,
    lose_reply: bool,
    removed: BTreeSet<String>,
    unavailable: bool,
}

#[derive(Clone, Default)]
struct Fake(Arc<Mutex<Fixture>>);

impl Engine for Fake {
    fn probe(&mut self, target: &Target<'_>) -> Result<Probe, Error> {
        let fixture = self.0.lock().unwrap();
        if fixture.unavailable {
            return Err(Error::EngineUnavailable);
        }
        let states = target
            .spec
            .containers
            .iter()
            .map(|member| {
                let name = target.execution.object(&member.name);
                match fixture.objects.get(&name) {
                    None if fixture.removed.contains(&name) => EngineMember::Removed,
                    None => EngineMember::Missing,
                    Some(object)
                        if object.root != target.root
                            || object.owner != target.execution
                            || target.namespace_owner.is_none_or(|owner| {
                                object.owner.organisation != owner.organisation
                            }) =>
                    {
                        EngineMember::Foreign
                    }
                    Some(object) if object.stamp != target.stamp => EngineMember::Unknown,
                    Some(object) => object.state,
                }
            })
            .collect();
        Ok(Probe {
            states,
            other: fixture.objects.keys().cloned().collect(),
        })
    }

    fn prune(&mut self, _: Uuid, _: Execution, _: &ImageDigest) -> Result<(), Error> {
        Ok(())
    }

    fn dispatch(
        &mut self,
        target: &Target<'_>,
        prior: Option<Uuid>,
        effect: Effect,
    ) -> Result<(), Error> {
        let mut fixture = self.0.lock().unwrap();
        if fixture.unavailable {
            return Err(Error::EngineUnavailable);
        }
        let ids: Vec<_> = target
            .spec
            .containers
            .iter()
            .map(|member| target.execution.object(&member.name))
            .collect();
        for id in &ids {
            let eligible = match (fixture.objects.get(id), prior, effect) {
                (None, None, Effect::Create) => true,
                (Some(object), Some(prior), _)
                    if object.stamp == prior
                        && object.root == target.root
                        && object.owner == target.execution =>
                {
                    match effect {
                        Effect::Start => object.state == EngineMember::Prepared,
                        Effect::Stop => matches!(
                            object.state,
                            EngineMember::Prepared
                                | EngineMember::Running
                                | EngineMember::Exited(_)
                        ),
                        Effect::Destroy => object.state == EngineMember::Stopped,
                        Effect::Create => false,
                    }
                }
                _ => false,
            };
            if !eligible {
                return Err(Error::EngineUnavailable);
            }
        }
        fixture.calls.push(effect);
        let limit = fixture.stop_after.take().unwrap_or(ids.len());
        let lost = fixture.lose_reply;
        fixture.lose_reply = false;
        for id in ids.iter().take(limit) {
            let state = match effect {
                Effect::Create => EngineMember::Prepared,
                Effect::Start => EngineMember::Running,
                Effect::Stop => EngineMember::Stopped,
                Effect::Destroy => {
                    fixture.objects.remove(id);
                    fixture.removed.insert(id.clone());
                    continue;
                }
            };
            fixture.objects.insert(
                id.clone(),
                Object {
                    root: target.root,
                    owner: target.execution,
                    stamp: target.stamp,
                    state,
                },
            );
        }
        if lost || limit < ids.len() {
            Err(Error::EngineUnavailable)
        } else {
            Ok(())
        }
    }
}

fn req(id: u64) -> Request {
    let n = |value| NonZeroU64::new(value).unwrap();
    let uid = |value| Id::try_from(Uuid::from_u128(value)).unwrap();
    Request {
        operation: n(id),
        execution: Execution {
            organisation: uid(1),
            workload: uid(2),
            generation: n(1),
            slot: 0,
            node_incarnation: n(1),
            permit: uid(3),
        },
    }
}

fn replica() -> ReplicaSpec {
    let member = |name: &str| ContainerSpec {
        name: name.to_owned().try_into().unwrap(),
        image: format!("registry.example/test/image@sha256:{}", "a".repeat(64))
            .try_into()
            .unwrap(),
        command: vec!["/bin/process".into()],
        environment: BTreeMap::new(),
        limits: Limits {
            cpu_millis: 100,
            memory_bytes: 16 << 20,
            processes: 10,
        },
        ports: vec![Port {
            number: 8080,
            protocol: Protocol::Tcp,
        }],
        volumes: Vec::new(),
        secrets: Vec::new(),
    };
    ReplicaSpec {
        containers: vec![member("web"), member("sidecar")],
    }
}

fn fixture() -> (tempfile::TempDir, Fake, Runtime) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().canonicalize().unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
    let fake = Fake::default();
    let driver = reopen(&dir, &fake);
    (dir, fake, driver)
}

fn reopen(dir: &tempfile::TempDir, fake: &Fake) -> Runtime {
    Runtime::build(
        &dir.path().canonicalize().unwrap(),
        req(1).execution.organisation,
        &AuthorityFloors::default(),
        Box::new(fake.clone()),
    )
    .unwrap()
}

fn run(driver: &mut Runtime, effect: Effect, request: Request) -> Result<Outcome, Error> {
    match effect {
        Effect::Create => driver.create(request, replica(), &AuthorityFloors::default()),
        Effect::Start => driver.start(request, &AuthorityFloors::default()),
        Effect::Stop => driver.stop(request, &AuthorityFloors::default()),
        Effect::Destroy => driver.destroy(request, &AuthorityFloors::default()),
    }
}

const EFFECTS: [Effect; 4] = [Effect::Create, Effect::Start, Effect::Stop, Effect::Destroy];

fn advance(driver: &mut Runtime, count: usize) {
    for (index, effect) in EFFECTS.into_iter().take(count).enumerate() {
        assert_eq!(
            run(driver, effect, req(1 + index as u64)).unwrap(),
            Outcome::Applied(effect)
        );
    }
}

fn observe(driver: &mut Runtime, operation: u64, readiness: Readiness) -> Observation {
    let Outcome::Observed(observed) = driver
        .observe(req(operation), readiness, &AuthorityFloors::default())
        .unwrap()
    else {
        panic!("observation was refused");
    };
    observed
}

#[test]
fn every_operation_replays_and_conflicts_are_refused() {
    let (dir, fake, mut driver) = fixture();
    for (index, effect) in EFFECTS.into_iter().enumerate() {
        let request = req(index as u64 + 1);
        assert_eq!(
            run(&mut driver, effect, request).unwrap(),
            Outcome::Applied(effect)
        );
        drop(driver);
        driver = reopen(&dir, &fake);
        assert_eq!(
            run(&mut driver, effect, request).unwrap(),
            Outcome::Applied(effect)
        );
        let mut conflict = request;
        conflict.execution.slot = 3;
        assert_eq!(
            run(&mut driver, effect, conflict).unwrap(),
            Outcome::Refused(Refusal::OperationConflict)
        );
        if effect == Effect::Create {
            let mut changed = replica();
            changed.containers[0]
                .environment
                .insert("NEW".into(), "arg".into());
            assert_eq!(
                driver
                    .create(request, changed, &AuthorityFloors::default())
                    .unwrap(),
                Outcome::Refused(Refusal::OperationConflict)
            );
        }
    }
    let expected = observe(&mut driver, 5, Readiness::Ready);
    assert_eq!(observe(&mut driver, 5, Readiness::Ready), expected);
    assert_eq!(
        driver
            .observe(req(5), Readiness::Unready, &AuthorityFloors::default())
            .unwrap(),
        Outcome::Refused(Refusal::OperationConflict)
    );
    driver
        .seal_operations_through(req(5).operation, &AuthorityFloors::default())
        .unwrap();
    drop(driver);
    let mut driver = reopen(&dir, &fake);
    for effect in EFFECTS {
        assert_eq!(
            run(&mut driver, effect, req(1)).unwrap(),
            Outcome::Refused(Refusal::OperationSealed)
        );
    }
    assert_eq!(
        driver
            .observe(req(5), Readiness::Ready, &AuthorityFloors::default())
            .unwrap(),
        Outcome::Refused(Refusal::OperationSealed)
    );
    assert_eq!(fake.0.lock().unwrap().calls, EFFECTS);
}

#[test]
fn flushes_precede_each_effect_and_receipt() {
    use Boundary::*;
    let publication = [
        FileFlushed,
        StageDirectoryFlushed,
        WatermarkFlushed,
        Renamed,
        PublicationFlushed,
    ];
    let (_dir, fake, mut driver) = fixture();
    for (index, effect) in EFFECTS.into_iter().enumerate() {
        driver.journal.trace.clear();
        assert_eq!(
            run(&mut driver, effect, req(index as u64 + 1)).unwrap(),
            Outcome::Applied(effect)
        );
        let expected = [publication.as_slice(), &[Dispatch], publication.as_slice()].concat();
        assert_eq!(driver.journal.trace, expected, "{effect:?}");
        assert_eq!(fake.0.lock().unwrap().calls[index], effect);
    }
    driver.journal.trace.clear();
    observe(&mut driver, 5, Readiness::Ready);
    assert_eq!(driver.journal.trace, publication);
    driver.journal.trace.clear();
    driver
        .seal_operations_through(req(5).operation, &AuthorityFloors::default())
        .unwrap();
    assert_eq!(driver.journal.trace, publication);
}

#[test]
fn every_journal_cut_fences_or_recovers_without_redispatch() {
    for (index, effect) in EFFECTS.into_iter().enumerate() {
        for cut in 0..11 {
            let (dir, fake, mut driver) = fixture();
            advance(&mut driver, index);
            driver.journal.cut = Some(cut);
            let request = req(index as u64 + 1);
            let result = run(&mut driver, effect, request);
            assert!(
                matches!(result, Err(Error::Io(ref error)) if error.kind() == std::io::ErrorKind::Interrupted),
                "{effect:?} cut {cut}: {result:?}"
            );
            drop(driver);
            let mut driver = reopen(&dir, &fake);
            let observed = observe(&mut driver, 100, Readiness::Unknown);
            let replay = run(&mut driver, effect, request).unwrap();
            let reached_effect = cut >= 6;
            let can_replay = cut < 2 || reached_effect || effect != Effect::Create;
            if can_replay {
                assert_eq!(replay, Outcome::Applied(effect), "{effect:?} cut {cut}");
            } else {
                assert_eq!(replay, Outcome::Held, "{effect:?} cut {cut}");
                assert!(observed.held, "{effect:?} cut {cut}");
            }
            assert_eq!(
                fake.0.lock().unwrap().calls.len(),
                index + usize::from(can_replay)
            );
        }
    }
}

#[test]
fn restoring_checkpoint_or_removing_it_refuses_reopen() {
    let (dir, fake, mut driver) = fixture();
    advance(&mut driver, 1);
    let checkpoint = dir.path().join(crate::journal::NAME);
    let predecessor = std::fs::read(&checkpoint).unwrap();
    fake.0.lock().unwrap().lose_reply = true;
    assert_eq!(
        driver.start(req(2), &AuthorityFloors::default()).unwrap(),
        Outcome::Held
    );
    let successor = std::fs::read(&checkpoint).unwrap();
    drop(driver);
    std::fs::write(&checkpoint, predecessor).unwrap();
    let path = dir.path().canonicalize().unwrap();
    assert!(matches!(
        Runtime::build(
            &path,
            req(1).execution.organisation,
            &AuthorityFloors::default(),
            Box::new(fake.clone())
        ),
        Err(Error::Journal)
    ));
    std::fs::write(&checkpoint, successor).unwrap();
    std::fs::remove_file(&checkpoint).unwrap();
    assert!(matches!(
        Runtime::build(
            &path,
            req(1).execution.organisation,
            &AuthorityFloors::default(),
            Box::new(fake)
        ),
        Err(Error::Journal)
    ));
}

#[test]
fn partial_replica_and_lost_engine_are_held() {
    for effect in [Effect::Create, Effect::Start] {
        let (dir, fake, mut driver) = fixture();
        let count = usize::from(effect == Effect::Start);
        advance(&mut driver, count);
        fake.0.lock().unwrap().stop_after = Some(1);
        assert_eq!(run(&mut driver, effect, req(4)).unwrap(), Outcome::Held);
        drop(driver);
        let mut driver = reopen(&dir, &fake);
        let observed = observe(&mut driver, 5, Readiness::Ready);
        assert!(observed.held);
        assert_eq!(observed.replica, Lifecycle::Unknown);
        assert_eq!(run(&mut driver, effect, req(4)).unwrap(), Outcome::Held);
        assert_eq!(
            driver.stop(req(6), &AuthorityFloors::default()).unwrap(),
            Outcome::Held
        );
        fake.0.lock().unwrap().objects.clear();
        let observed = observe(&mut driver, 7, Readiness::Ready);
        assert!(observed.held);
        assert_eq!(observed.replica, Lifecycle::Unknown);
        assert_eq!(
            driver
                .create(req(8), replica(), &AuthorityFloors::default())
                .unwrap(),
            Outcome::Refused(Refusal::StaleExecution)
        );
        assert_eq!(fake.0.lock().unwrap().calls.len(), count + 1);
    }
}

#[test]
fn matching_object_stamp_is_required_to_clear_a_hold() {
    let (dir, fake, mut driver) = fixture();
    advance(&mut driver, 1);
    fake.0.lock().unwrap().lose_reply = true;
    assert_eq!(
        driver.start(req(2), &AuthorityFloors::default()).unwrap(),
        Outcome::Held
    );
    let id = req(2).execution.object(&replica().containers[0].name);
    let actual = fake.0.lock().unwrap().objects[&id];
    fake.0.lock().unwrap().objects.get_mut(&id).unwrap().stamp = Uuid::nil();
    drop(driver);
    let mut driver = reopen(&dir, &fake);
    assert!(observe(&mut driver, 3, Readiness::Unknown).held);
    assert_eq!(
        driver.stop(req(4), &AuthorityFloors::default()).unwrap(),
        Outcome::Held
    );
    fake.0.lock().unwrap().objects.insert(id, actual);
    let observed = observe(&mut driver, 5, Readiness::Unknown);
    assert!(!observed.held);
    assert_eq!(observed.replica, Lifecycle::Running);
    assert_eq!(
        driver.start(req(2), &AuthorityFloors::default()).unwrap(),
        Outcome::Applied(Effect::Start)
    );
    assert_eq!(
        driver.stop(req(6), &AuthorityFloors::default()).unwrap(),
        Outcome::Applied(Effect::Stop)
    );
}

#[test]
fn ownership_substitutions_and_foreign_objects_are_never_mutated() {
    let (_dir, fake, mut driver) = fixture();
    advance(&mut driver, 1);
    let id = req(1).execution.object(&replica().containers[0].name);
    let root = driver.root;
    fake.0.lock().unwrap().objects.get_mut(&id).unwrap().root = Uuid::nil();
    fake.0.lock().unwrap().objects.insert(
        "unsolicited".into(),
        Object {
            root,
            owner: req(1).execution,
            stamp: Uuid::nil(),
            state: EngineMember::Running,
        },
    );
    let observed = observe(&mut driver, 5, Readiness::Ready);
    assert!(observed.held);
    assert_eq!(observed.foreign, [id, "unsolicited".into()]);
    assert_eq!(
        driver.start(req(6), &AuthorityFloors::default()).unwrap(),
        Outcome::Refused(Refusal::Ownership)
    );
    assert_eq!(fake.0.lock().unwrap().calls, [Effect::Create]);
}

#[test]
fn restart_evidence_is_monotonic_and_readiness_only_reports() {
    let (dir, fake, mut driver) = fixture();
    assert_eq!(
        observe(&mut driver, 10, Readiness::Unknown).replica,
        Lifecycle::Unknown
    );
    advance(&mut driver, 2);
    assert_eq!(
        observe(&mut driver, 11, Readiness::Unready).replica,
        Lifecycle::Running
    );
    let id = req(1).execution.object(&replica().containers[0].name);
    fake.0.lock().unwrap().objects.get_mut(&id).unwrap().state = EngineMember::Exited(17);
    let sibling = req(1).execution.object(&replica().containers[1].name);
    fake.0
        .lock()
        .unwrap()
        .objects
        .get_mut(&sibling)
        .unwrap()
        .state = EngineMember::Exited(0);
    let Lifecycle::Exited {
        status: 17,
        sequence,
    } = observe(&mut driver, 12, Readiness::Unready).replica
    else {
        panic!("expected persisted exit");
    };
    assert_eq!(
        fake.0.lock().unwrap().calls,
        [Effect::Create, Effect::Start]
    );
    drop(driver);
    let mut driver = reopen(&dir, &fake);
    assert_eq!(
        observe(&mut driver, 13, Readiness::Ready).replica,
        Lifecycle::Exited {
            status: 17,
            sequence
        }
    );
    assert_eq!(
        driver.stop(req(14), &AuthorityFloors::default()).unwrap(),
        Outcome::Applied(Effect::Stop)
    );
    assert_eq!(
        driver
            .destroy(req(15), &AuthorityFloors::default())
            .unwrap(),
        Outcome::Applied(Effect::Destroy)
    );
    let Lifecycle::Absent { sequence: absent } =
        observe(&mut driver, 16, Readiness::Unknown).replica
    else {
        panic!("expected absence with evidence");
    };
    assert!(absent > sequence);
}

#[test]
fn invalid_inputs_and_wrong_phase_have_no_effect() {
    let (dir, fake, mut driver) = fixture();
    assert!(matches!(
        Runtime::build(
            Path::new("."),
            req(1).execution.organisation,
            &AuthorityFloors::default(),
            Box::new(fake.clone())
        ),
        Err(Error::PrivateDirectory)
    ));
    assert!(matches!(
        Runtime::build(
            &dir.path().canonicalize().unwrap(),
            req(1).execution.organisation,
            &AuthorityFloors::default(),
            Box::new(fake.clone())
        ),
        Err(Error::Io(_))
    ));
    assert_eq!(
        driver.start(req(1), &AuthorityFloors::default()).unwrap(),
        Outcome::Refused(Refusal::StaleExecution)
    );
    let mut invalid = replica();
    invalid.containers[0].limits.cpu_millis = 0;
    assert_eq!(
        driver
            .create(req(2), invalid, &AuthorityFloors::default())
            .unwrap(),
        Outcome::Refused(Refusal::InvalidSpec)
    );
    let mut oversized = replica();
    oversized.containers[0]
        .command
        .extend(vec!["x".repeat(4096); 5]);
    assert_eq!(
        driver
            .create(req(20), oversized, &AuthorityFloors::default())
            .unwrap(),
        Outcome::Refused(Refusal::InvalidSpec)
    );
    let limits = replica().containers[0].limits;
    for (index, limits) in [
        Limits {
            memory_bytes: 0,
            ..limits
        },
        Limits {
            processes: 0,
            ..limits
        },
    ]
    .into_iter()
    .enumerate()
    {
        let mut invalid = replica();
        invalid.containers[0].limits = limits;
        assert_eq!(
            driver
                .create(req(21 + index as u64), invalid, &AuthorityFloors::default())
                .unwrap(),
            Outcome::Refused(Refusal::InvalidSpec)
        );
    }
    let mut unsupported = replica();
    unsupported.containers[0].volumes.push(VolumeMount {
        attachment: AttachmentId(req(1).execution.permit),
        destination: "/db".into(),
        read_only: false,
    });
    assert_eq!(
        driver
            .create(req(3), unsupported, &AuthorityFloors::default())
            .unwrap(),
        Outcome::Refused(Refusal::UnsupportedInput)
    );
    let mut secret = replica();
    secret.containers[0].secrets.push(SecretReference {
        secret: SecretId(req(1).execution.permit),
        destination: "/run/secret".into(),
    });
    assert_eq!(
        driver
            .create(req(30), secret, &AuthorityFloors::default())
            .unwrap(),
        Outcome::Refused(Refusal::UnsupportedInput)
    );
    assert_eq!(
        driver
            .create(req(4), replica(), &AuthorityFloors::default())
            .unwrap(),
        Outcome::Applied(Effect::Create)
    );
    assert_eq!(
        driver.destroy(req(5), &AuthorityFloors::default()).unwrap(),
        Outcome::Refused(Refusal::WrongPhase)
    );
    fake.0.lock().unwrap().unavailable = true;
    assert_eq!(
        driver.start(req(6), &AuthorityFloors::default()).unwrap(),
        Outcome::Held
    );
    assert_eq!(
        observe(&mut driver, 7, Readiness::Unknown).replica,
        Lifecycle::Unknown
    );
    driver
        .state
        .receipts
        .extend((100..100 + MAX_RECEIPTS as u64).map(|id| {
            (
                req(id).operation,
                Receipt {
                    execution: req(1).execution,
                    operation: Operation::Mutate(Effect::Stop),
                    outcome: Outcome::Held,
                },
            )
        }));
    assert_eq!(
        driver.start(req(8), &AuthorityFloors::default()).unwrap(),
        Outcome::Refused(Refusal::Capacity)
    );
    assert_eq!(fake.0.lock().unwrap().calls, [Effect::Create]);
}

#[test]
fn reviewed_predispatch_stop_replays_after_restart() {
    let (dir, fake, mut driver) = fixture();
    advance(&mut driver, 2);
    driver.journal.cut = Some(5);
    assert!(matches!(
        driver.stop(req(3), &AuthorityFloors::default()),
        Err(Error::Io(_))
    ));
    assert_eq!(
        fake.0.lock().unwrap().calls,
        [Effect::Create, Effect::Start]
    );
    drop(driver);
    let mut driver = reopen(&dir, &fake);
    assert_eq!(
        driver.stop(req(3), &AuthorityFloors::default()).unwrap(),
        Outcome::Applied(Effect::Stop)
    );
}

#[test]
fn reviewed_lost_destroy_reply_finishes_from_positive_inventory() {
    let (dir, fake, mut driver) = fixture();
    advance(&mut driver, 3);
    fake.0.lock().unwrap().lose_reply = true;
    assert_eq!(
        driver.destroy(req(4), &AuthorityFloors::default()).unwrap(),
        Outcome::Held
    );
    drop(driver);
    let mut driver = reopen(&dir, &fake);
    observe(&mut driver, 5, Readiness::Unknown);
    assert_eq!(
        driver.destroy(req(4), &AuthorityFloors::default()).unwrap(),
        Outcome::Applied(Effect::Destroy)
    );
}

#[test]
fn reviewed_restore_cannot_reopen_committed_seal() {
    let (dir, fake, mut driver) = fixture();
    let checkpoint = dir.path().join(crate::journal::NAME);
    let root = std::fs::File::open(dir.path()).unwrap();
    let mut attr = [0; 1024];
    let len = rustix::fs::fgetxattr(&root, "user.canaveral.replica-v2", &mut attr[..]).unwrap();
    let old = std::fs::read(&checkpoint).unwrap();
    driver
        .seal_operations_through(req(1).operation, &AuthorityFloors::default())
        .unwrap();
    drop(driver);
    std::fs::write(&checkpoint, old).unwrap();
    rustix::fs::fsetxattr(
        &root,
        "user.canaveral.replica-v2",
        &attr[..len],
        rustix::fs::XattrFlags::REPLACE,
    )
    .unwrap();
    let request = req(1);
    let floors = AuthorityFloors {
        sealed: BTreeMap::from([(request.execution, request.operation)]),
        destroyed: BTreeSet::new(),
    };
    let mut driver = Runtime::build(
        &dir.path().canonicalize().unwrap(),
        request.execution.organisation,
        &floors,
        Box::new(fake),
    )
    .unwrap();
    assert_eq!(
        driver
            .create(request, replica(), &AuthorityFloors::default())
            .unwrap(),
        Outcome::Refused(Refusal::OperationSealed)
    );
}

#[test]
fn reviewed_exited_member_does_not_report_replica_exit() {
    let (_dir, fake, mut driver) = fixture();
    advance(&mut driver, 2);
    let id = req(1).execution.object(&replica().containers[0].name);
    fake.0.lock().unwrap().objects.get_mut(&id).unwrap().state = EngineMember::Exited(11);
    let observed = observe(&mut driver, 3, Readiness::Ready);
    assert_eq!(observed.replica, Lifecycle::Degraded);
}

#[test]
fn reviewed_capacity_refusal_binds_operation() {
    let (_dir, _fake, mut driver) = fixture();
    driver
        .state
        .receipts
        .extend((1..=MAX_RECEIPTS as u64).map(|id| {
            (
                req(id).operation,
                Receipt {
                    execution: req(1).execution,
                    operation: Operation::Mutate(Effect::Stop),
                    outcome: Outcome::Held,
                },
            )
        }));
    let request = req(MAX_RECEIPTS as u64 + 1);
    assert_eq!(
        driver
            .create(request, replica(), &AuthorityFloors::default())
            .unwrap(),
        Outcome::Refused(Refusal::Capacity)
    );
    driver
        .seal_operations_through(
            req(MAX_RECEIPTS as u64).operation,
            &AuthorityFloors::default(),
        )
        .unwrap();
    let mut changed = replica();
    changed.containers[0].command.push("changed".into());
    assert_eq!(
        driver
            .create(request, changed, &AuthorityFloors::default())
            .unwrap(),
        Outcome::Refused(Refusal::OperationConflict)
    );
}

#[test]
fn reviewed_second_organisation_cannot_create() {
    let (_dir, _fake, mut driver) = fixture();
    advance(&mut driver, 1);
    let mut request = req(2);
    request.execution.organisation = Id::try_from(Uuid::from_u128(42)).unwrap();
    assert_eq!(
        driver
            .create(request, replica(), &AuthorityFloors::default())
            .unwrap(),
        Outcome::Refused(Refusal::Ownership)
    );
}

#[test]
fn reviewed_parser_guards_refuse_hash_parent_and_env_injection() {
    for digest in ["g".repeat(64), "a".repeat(63), "A".repeat(64)] {
        assert!(ImageDigest::try_from(format!("registry.example/test@sha256:{digest}")).is_err());
    }
    assert!(
        ImageDigest::try_from(format!("-registry.example/test@sha256:{}", "a".repeat(64))).is_err()
    );
    let mut invalid = replica();
    invalid.containers[0].command[0] = "/tmp/../bin/process".into();
    assert!(!invalid.validate());
    invalid.containers[0].command[0] = "/bin/process".into();
    invalid.containers[0]
        .environment
        .insert("X=Y".into(), "value".into());
    assert!(!invalid.validate());
}

#[test]
fn exclusion_is_scoped_durable_and_survives_sealing() {
    let (dir, fake, mut driver) = fixture();
    advance(&mut driver, 3);
    fake.0.lock().unwrap().lose_reply = true;
    assert_eq!(
        driver.destroy(req(4), &AuthorityFloors::default()).unwrap(),
        Outcome::Held
    );
    fake.0.lock().unwrap().removed.clear();
    let mut wrong = req(4).execution;
    wrong.slot += 1;
    let proof = ExclusionProof {
        execution: wrong,
        evidence: wrong.permit,
    };
    assert_eq!(
        driver
            .record_attested_exclusion(req(5), proof, &AuthorityFloors::default())
            .unwrap(),
        Outcome::Refused(Refusal::InvalidProof)
    );
    let execution = req(4).execution;
    let proof = ExclusionProof {
        execution,
        evidence: execution.permit,
    };
    assert_eq!(
        driver
            .record_attested_exclusion(req(6), proof, &AuthorityFloors::default())
            .unwrap(),
        Outcome::ExclusionRecorded
    );
    driver
        .seal_operations_through(req(6).operation, &AuthorityFloors::default())
        .unwrap();
    drop(driver);
    let driver = reopen(&dir, &fake);
    assert_eq!(driver.state.replicas[0].exclusion, Some(proof));
}

#[test]
fn per_call_authority_floor_refuses_destroyed_and_keeps_highest_seal() {
    let (_dir, fake, mut driver) = fixture();
    let request = req(12);
    let floors = AuthorityFloors {
        sealed: BTreeMap::from([(request.execution, request.operation)]),
        destroyed: BTreeSet::new(),
    };
    assert_eq!(
        driver.create(request, replica(), &floors).unwrap(),
        Outcome::Refused(Refusal::OperationSealed)
    );
    assert_eq!(
        driver
            .create(request, replica(), &AuthorityFloors::default())
            .unwrap(),
        Outcome::Refused(Refusal::OperationSealed)
    );
    let floors = AuthorityFloors {
        sealed: BTreeMap::new(),
        destroyed: BTreeSet::from([request.execution]),
    };
    assert_eq!(
        driver.create(req(13), replica(), &floors).unwrap(),
        Outcome::Refused(Refusal::StaleExecution)
    );
    assert!(fake.0.lock().unwrap().calls.is_empty());
}

#[test]
fn prune_is_journaled_and_refuses_referenced_digest() {
    let (dir, fake, mut driver) = fixture();
    let image = replica().containers[0].image.clone();
    advance(&mut driver, 1);
    let floors = AuthorityFloors::default();
    assert_eq!(
        driver
            .prune_cached_image(req(10), image.clone(), &floors)
            .unwrap(),
        Outcome::Refused(Refusal::WrongPhase)
    );
    driver.stop(req(2), &floors).unwrap();
    driver.destroy(req(3), &floors).unwrap();
    driver.journal.cut = Some(3);
    assert!(matches!(
        driver.prune_cached_image(req(11), image.clone(), &floors),
        Err(Error::Io(_))
    ));
    drop(driver);
    let mut driver = reopen(&dir, &fake);
    assert_eq!(
        driver
            .prune_cached_image(req(11), image.clone(), &floors)
            .unwrap(),
        Outcome::CachePruned
    );
    assert_eq!(
        driver.prune_cached_image(req(11), image, &floors).unwrap(),
        Outcome::CachePruned
    );
}

#[test]
fn refusal_reserve_exhaustion_is_transport_backpressure() {
    let (_dir, fake, mut driver) = fixture();
    let filled = (MAX_RECEIPTS + RESERVED_REFUSALS) as u64;
    driver.state.receipts.extend((1..=filled).map(|id| {
        (
            req(id).operation,
            Receipt {
                execution: req(1).execution,
                operation: Operation::Mutate(Effect::Stop),
                outcome: Outcome::Held,
            },
        )
    }));
    assert!(matches!(
        driver.create(req(filled + 1), replica(), &AuthorityFloors::default()),
        Err(Error::ReceiptCapacity)
    ));
    assert!(fake.0.lock().unwrap().calls.is_empty());
}

#[test]
fn already_stopped_tasks_need_complete_cgroup_witness() {
    let (dir, fake, mut driver) = fixture();
    advance(&mut driver, 2);
    fake.0.lock().unwrap().lose_reply = true;
    let floors = AuthorityFloors::default();
    assert_eq!(driver.stop(req(3), &floors).unwrap(), Outcome::Held);
    let id = req(3).execution.object(&replica().containers[0].name);
    fake.0.lock().unwrap().objects.get_mut(&id).unwrap().state = EngineMember::Unknown;
    drop(driver);
    let mut driver = reopen(&dir, &fake);
    assert_eq!(driver.stop(req(3), &floors).unwrap(), Outcome::Held);
    assert!(observe(&mut driver, 4, Readiness::Ready).held);
    fake.0.lock().unwrap().objects.get_mut(&id).unwrap().state = EngineMember::Stopped;
    assert!(matches!(
        observe(&mut driver, 5, Readiness::Unknown).replica,
        Lifecycle::Absent { .. }
    ));
    assert_eq!(
        driver.stop(req(3), &floors).unwrap(),
        Outcome::Applied(Effect::Stop)
    );
    assert_eq!(
        fake.0.lock().unwrap().calls,
        [Effect::Create, Effect::Start, Effect::Stop]
    );
}

#[test]
fn root_organisation_is_checked_at_reopen() {
    let (dir, fake, driver) = fixture();
    let other = Id::try_from(Uuid::from_u128(42)).unwrap();
    drop(driver);
    assert!(matches!(
        Runtime::build(
            &dir.path().canonicalize().unwrap(),
            other,
            &AuthorityFloors::default(),
            Box::new(fake)
        ),
        Err(Error::PrivateDirectory)
    ));
}

#[test]
fn conflicting_destroy_floor_and_unacknowledged_seal_fail_closed() {
    let (dir, fake, mut driver) = fixture();
    advance(&mut driver, 2);
    fake.0.lock().unwrap().lose_reply = true;
    let floors = AuthorityFloors::default();
    assert_eq!(driver.stop(req(3), &floors).unwrap(), Outcome::Held);
    assert!(matches!(
        driver.seal_operations_through(req(3).operation, &floors),
        Err(Error::UnacknowledgedOperation)
    ));
    let floors = AuthorityFloors {
        sealed: BTreeMap::new(),
        destroyed: BTreeSet::from([req(3).execution]),
    };
    assert!(matches!(
        driver.stop(req(3), &floors),
        Err(Error::AuthorityFloor)
    ));
    drop(driver);
    let path = dir.path().canonicalize().unwrap();
    assert!(matches!(
        Runtime::build(
            &path,
            req(3).execution.organisation,
            &floors,
            Box::new(fake)
        ),
        Err(Error::AuthorityFloor)
    ));
}
