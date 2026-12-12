use super::*;
use std::num::NonZeroU64;
use std::os::unix::fs::PermissionsExt;
use std::sync::{Arc, Mutex};

#[test]
fn retained_exit_survives_missing_task_without_faking_stop_proof() {
    use EngineMember::*;
    assert_eq!(retain_member_exit(Unknown, Some(0), true), Exited(0));
    assert_eq!(retain_member_exit(Stopped, Some(17), true), Exited(17));
    assert_eq!(retain_member_exit(Unknown, None, true), Unknown);
    assert_eq!(retain_member_exit(Unknown, Some(0), false), Unknown);
    assert_eq!(retain_member_exit(Running, Some(0), true), Running);
    assert_eq!(retain_member_exit(Foreign, Some(0), true), Foreign);
    assert_eq!(retain_member_exit(Exited(42), Some(0), true), Exited(42));
}

#[test]
fn containment_exit_is_excluded_by_membership_and_not_by_status_code() {
    let execution = req(1).execution;
    let members = replica().containers;
    let live = BTreeSet::from([execution.object(&members[1].name)]);
    let exited = |first, second| vec![EngineMember::Exited(first), EngineMember::Exited(second)];
    assert_eq!(
        natural_exits_at_cutoff(execution, &members, exited(0, 137), &live),
        vec![(0, 0)],
    );
    assert_eq!(
        natural_exits_at_cutoff(execution, &members, exited(137, 137), &live),
        vec![(0, 137)],
    );
    assert_eq!(
        natural_exits_at_cutoff(execution, &members, exited(0, 17), &BTreeSet::new()),
        vec![(0, 0), (1, 17)],
    );
}

#[derive(Clone, PartialEq, Eq, Debug)]
struct Object {
    root: Uuid,
    owner: Execution,
    stamp: Uuid,
    state: EngineMember,
    image: ImageDigest,
}

#[derive(Default)]
struct Fixture {
    objects: BTreeMap<String, Object>,
    calls: Vec<Effect>,
    networks: Vec<Option<AttachedNetwork>>,
    stop_after: Option<usize>,
    lose_reply: bool,
    removed: BTreeSet<String>,
    unavailable: bool,
    fail_without_effect: bool,
    prune_unavailable: bool,
    extra_owned_artifact: bool,
    start_preflight_unavailable: bool,
    interrupt_start_after_prepare: bool,
    replica_groups: BTreeSet<Execution>,
    contained: bool,
    require_registry: bool,
    preparer: bool,
    prepared: Vec<(Uuid, Execution, Execution, usize)>,
    /// The journal root on the organisation namespace, as native labels it.
    namespace: Option<Uuid>,
}

#[derive(Clone, Default)]
struct Fake(Arc<Mutex<Fixture>>);

impl Engine for Fake {
    fn image_preparer(&self) -> Option<Arc<dyn PrepareImages>> {
        self.0
            .lock()
            .unwrap()
            .preparer
            .then(|| Arc::new(self.clone()) as Arc<dyn PrepareImages>)
    }
    fn needs_registry_images(&self) -> bool {
        self.0.lock().unwrap().require_registry
    }
    fn containment_confirmed(&self, _: &Target<'_>) -> Result<bool, Error> {
        Ok(self.0.lock().unwrap().contained)
    }
    fn probe(&mut self, target: &Target<'_>) -> Result<Probe, Error> {
        let fixture = self.0.lock().unwrap();
        if fixture.unavailable {
            return Err(Error::EngineUnavailable);
        }
        if fixture.namespace.is_some_and(|root| root != target.root) {
            return Ok(Probe {
                states: vec![EngineMember::Foreign; target.spec.containers.len()],
                other: Vec::new(),
                owned_artifacts: false,
            });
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
            owned_artifacts: fixture.extra_owned_artifact,
        })
    }

    fn namespace_claim(&mut self, root: Uuid, _: Execution) -> Result<NamespaceClaim, Error> {
        Ok(match self.0.lock().unwrap().namespace {
            None => NamespaceClaim::Absent,
            Some(label) if label == root => NamespaceClaim::ThisJournal,
            Some(label) => NamespaceClaim::OtherJournal(label),
        })
    }

    fn remove_namespace(
        &mut self,
        root: Uuid,
        _: Id,
    ) -> Result<Result<usize, ClearRefusal>, Error> {
        let mut fixture = self.0.lock().unwrap();
        if fixture.unavailable {
            return Err(Error::EngineUnavailable);
        }
        match fixture.namespace {
            None => return Ok(Err(ClearRefusal::Absent)),
            Some(label) if label != root => return Ok(Err(ClearRefusal::OtherLabel(Some(label)))),
            Some(_) => {}
        }
        if !fixture.objects.is_empty() {
            return Ok(Err(ClearRefusal::Present(
                fixture.objects.keys().cloned().collect(),
            )));
        }
        fixture.namespace = None;
        Ok(Ok(0))
    }

    fn prune(
        &mut self,
        _: Uuid,
        execution: Execution,
        image: &ImageDigest,
    ) -> Result<PruneResult, Error> {
        let fixture = self.0.lock().unwrap();
        if fixture.unavailable || fixture.prune_unavailable {
            Err(Error::EngineUnavailable)
        } else if fixture.objects.values().any(|object| {
            object.owner.organisation == execution.organisation && &object.image == image
        }) {
            Ok(PruneResult::Failed(PruneFailure::ImageReferenced))
        } else {
            Ok(PruneResult::Pruned)
        }
    }

    fn exclusion_inventory(&mut self, target: &Target<'_>) -> Result<ExclusionInventory, Error> {
        let Ok(probe) = self.probe(target) else {
            return Ok(ExclusionInventory::Unreachable);
        };
        Ok(
            if !probe.owned_artifacts
                && probe
                    .states
                    .iter()
                    .all(|member| matches!(member, EngineMember::Missing | EngineMember::Removed))
            {
                ExclusionInventory::Absent
            } else {
                ExclusionInventory::Present
            },
        )
    }

    fn converge(
        &mut self,
        target: &Target<'_>,
        preceding: Uuid,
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
        if ids.iter().any(|id| {
            fixture.objects.get(id).is_some_and(|object| {
                object.root != target.root
                    || object.owner != target.execution
                    || ![preceding, target.stamp].contains(&object.stamp)
                    || matches!(object.state, EngineMember::Unknown | EngineMember::Foreign)
            })
        }) {
            return Err(Error::EngineUnavailable);
        }
        fixture.calls.push(effect);
        let limit = fixture.stop_after.take().unwrap_or(ids.len());
        for id in ids.iter().take(limit) {
            if effect == Effect::Destroy || !fixture.objects.contains_key(id) {
                fixture.objects.remove(id);
                fixture.removed.insert(id.clone());
            } else if let Some(object) = fixture.objects.get_mut(id) {
                object.stamp = target.stamp;
                object.state = EngineMember::Stopped;
            }
        }
        if limit >= ids.len() {
            fixture.replica_groups.remove(&target.execution);
        }
        if std::mem::take(&mut fixture.lose_reply) || limit < ids.len() {
            Err(Error::EngineUnavailable)
        } else {
            Ok(())
        }
    }

    fn dispatch(
        &mut self,
        target: &Target<'_>,
        prior: Option<Uuid>,
        effect: Effect,
    ) -> Result<(), Error> {
        let mut fixture = self.0.lock().unwrap();
        fixture.networks.push(target.network.cloned());
        if fixture.unavailable {
            return Err(Error::EngineUnavailable);
        }
        if std::mem::take(&mut fixture.fail_without_effect) {
            return Err(Error::NoEffect);
        }
        if effect == Effect::Start && fixture.start_preflight_unavailable {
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
        if effect == Effect::Create {
            fixture.namespace.get_or_insert(target.root);
        }
        fixture.calls.push(effect);
        match effect {
            Effect::Start => {
                fixture.replica_groups.insert(target.execution);
                if std::mem::take(&mut fixture.interrupt_start_after_prepare) {
                    return Err(Error::EngineUnavailable);
                }
            }
            Effect::Stop | Effect::Destroy => {
                fixture.replica_groups.remove(&target.execution);
            }
            Effect::Create => {}
        }
        let limit = fixture.stop_after.take().unwrap_or(ids.len());
        let lost = fixture.lose_reply;
        fixture.lose_reply = false;
        for (id, member) in ids.iter().zip(&target.spec.containers).take(limit) {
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
                    image: member.image.clone(),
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

fn committed(operation: u64) -> AuthorityFloors {
    AuthorityFloors::new(
        Some(req(operation).operation),
        BTreeMap::new(),
        BTreeSet::new(),
        BTreeMap::new(),
    )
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
        &AuthorityFloors::empty(),
        Box::new(fake.clone()),
        None,
    )
    .unwrap()
}

fn run(driver: &mut Runtime, effect: Effect, request: Request) -> Result<Outcome, Error> {
    match effect {
        Effect::Create => driver.create(request, replica(), &AuthorityFloors::empty()),
        Effect::Start => driver.start(request, &AuthorityFloors::empty()),
        Effect::Stop => driver.stop(request, &AuthorityFloors::empty()),
        Effect::Destroy => driver.destroy(request, &AuthorityFloors::empty()),
    }
}

const EFFECTS: [Effect; 4] = [Effect::Create, Effect::Start, Effect::Stop, Effect::Destroy];

#[test]
fn unreleased_proof_requires_prepared_inventory_and_containment() {
    let (dir, fake, mut runtime) = fixture();
    let floors = AuthorityFloors::empty();
    let execution = req(1).execution;
    assert_eq!(
        runtime.create(req(1), replica(), &floors).unwrap(),
        Outcome::Applied(Effect::Create)
    );
    assert!(!runtime.prove_unreleased(execution).unwrap());
    fake.0.lock().unwrap().contained = true;
    assert!(runtime.prove_unreleased(execution).unwrap());
    fake.0.lock().unwrap().unavailable = true;
    assert!(matches!(
        runtime.prove_unreleased(execution),
        Err(Error::EngineUnavailable)
    ));
    fake.0.lock().unwrap().unavailable = false;
    fake.0.lock().unwrap().stop_after = Some(1);
    assert_eq!(runtime.start(req(2), &floors).unwrap(), Outcome::Held);
    drop(runtime);
    let mut runtime = reopen(&dir, &fake);
    assert!(!runtime.prove_unreleased(execution).unwrap());
    assert_eq!(
        runtime.stop(req(3), &floors).unwrap(),
        Outcome::Applied(Effect::Stop)
    );
    assert!(!runtime.prove_unreleased(execution).unwrap());
    assert_eq!(
        runtime.destroy(req(4), &floors).unwrap(),
        Outcome::Applied(Effect::Destroy)
    );
}

#[test]
fn create_replay_binds_exact_network_and_restart_retains_it() {
    let (dir, fake, mut runtime) = fixture();
    let floors = AuthorityFloors::empty();
    let uid = |id| Id::try_from(Uuid::from_u128(id)).unwrap();
    let scope = RegistryProject {
        organisation: req(1).execution.organisation,
        project: uid(4),
    };
    let pins =
        |inode| crate::attached_network::fixture_network(scope.project, req(1).execution, inode);
    let network = pins(5);
    let create = |runtime: &mut Runtime, network| {
        runtime.create_with_registry_images_and_network(
            scope,
            req(1),
            replica(),
            Vec::new(),
            network,
            &floors,
        )
    };
    assert_eq!(
        create(&mut runtime, network.clone()).unwrap(),
        Outcome::Applied(Effect::Create)
    );
    drop(runtime);
    let mut runtime = reopen(&dir, &fake);
    assert_eq!(
        create(&mut runtime, pins(6)).unwrap(),
        Outcome::Refused(Refusal::OperationConflict)
    );
    assert_eq!(
        runtime.create(req(1), replica(), &floors).unwrap(),
        Outcome::Refused(Refusal::OperationConflict)
    );
    assert_eq!(
        create(
            &mut runtime,
            crate::attached_network::fixture_network(uid(9), req(1).execution, 5)
        )
        .unwrap(),
        Outcome::Refused(Refusal::Ownership)
    );
    assert_eq!(
        create(&mut runtime, network.clone()).unwrap(),
        Outcome::Applied(Effect::Create)
    );
    assert_eq!(
        runtime.start(req(2), &floors).unwrap(),
        Outcome::Applied(Effect::Start)
    );
    let fixture = fake.0.lock().unwrap();
    assert_eq!(fixture.calls, [Effect::Create, Effect::Start]);
    assert_eq!(
        fixture.networks,
        [Some(network.clone()), Some(network.clone())]
    );

    let (crash_dir, crash_engine, mut crashed) = self::fixture();
    crashed.journal.cut = Some(5);
    assert!(matches!(
        create(&mut crashed, network.clone()),
        Err(Error::Io(error)) if error.kind() == std::io::ErrorKind::Interrupted
    ));
    assert_eq!(crashed.journal.trace.last(), Some(&Boundary::Dispatch));
    drop(crashed);
    let reopened = reopen(&crash_dir, &crash_engine);
    assert_eq!(reopened.state.replicas[0].network.as_ref(), Some(&network));
    assert!(crash_engine.0.lock().unwrap().calls.is_empty());
}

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
        .observe(req(operation), readiness, &AuthorityFloors::empty())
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
                    .create(request, changed, &AuthorityFloors::empty())
                    .unwrap(),
                Outcome::Refused(Refusal::OperationConflict)
            );
        }
    }
    let expected = observe(&mut driver, 5, Readiness::Ready);
    assert_eq!(observe(&mut driver, 5, Readiness::Ready), expected);
    assert_eq!(
        driver
            .observe(req(5), Readiness::Unready, &AuthorityFloors::empty())
            .unwrap(),
        Outcome::Refused(Refusal::OperationConflict)
    );
    driver
        .seal_operations_through(req(5).operation, &committed(5))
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
            .observe(req(5), Readiness::Ready, &AuthorityFloors::empty())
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
        .seal_operations_through(req(5).operation, &committed(5))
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
        driver.start(req(2), &AuthorityFloors::empty()).unwrap(),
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
            &AuthorityFloors::empty(),
            Box::new(fake.clone()),
            None
        ),
        Err(Error::Journal)
    ));
    std::fs::write(&checkpoint, successor).unwrap();
    std::fs::remove_file(&checkpoint).unwrap();
    assert!(matches!(
        Runtime::build(
            &path,
            req(1).execution.organisation,
            &AuthorityFloors::empty(),
            Box::new(fake),
            None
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
        fake.0.lock().unwrap().unavailable = true;
        assert_eq!(
            driver.stop(req(6), &AuthorityFloors::empty()).unwrap(),
            Outcome::Held
        );
        let observed = observe(&mut driver, 7, Readiness::Ready);
        assert!(observed.held);
        assert_eq!(observed.replica, Lifecycle::Unknown);
        assert_eq!(
            driver
                .create(req(8), replica(), &AuthorityFloors::empty())
                .unwrap(),
            Outcome::Refused(Refusal::StaleExecution)
        );
        assert_eq!(fake.0.lock().unwrap().calls.len(), count + 1);
        fake.0.lock().unwrap().unavailable = false;
        assert_eq!(
            driver.stop(req(6), &AuthorityFloors::empty()).unwrap(),
            Outcome::Applied(Effect::Stop)
        );
        assert_eq!(
            driver.destroy(req(9), &AuthorityFloors::empty()).unwrap(),
            Outcome::Applied(Effect::Destroy)
        );
    }
}

#[test]
fn matching_object_stamp_is_required_to_clear_a_hold() {
    let (dir, fake, mut driver) = fixture();
    advance(&mut driver, 1);
    fake.0.lock().unwrap().lose_reply = true;
    assert_eq!(
        driver.start(req(2), &AuthorityFloors::empty()).unwrap(),
        Outcome::Held
    );
    let id = req(2).execution.object(&replica().containers[0].name);
    let actual = fake.0.lock().unwrap().objects[&id].clone();
    fake.0.lock().unwrap().objects.get_mut(&id).unwrap().stamp = Uuid::nil();
    drop(driver);
    let mut driver = reopen(&dir, &fake);
    assert!(observe(&mut driver, 3, Readiness::Unknown).held);
    assert_eq!(
        driver.stop(req(4), &AuthorityFloors::empty()).unwrap(),
        Outcome::Held
    );
    fake.0.lock().unwrap().objects.insert(id, actual);
    assert_eq!(
        driver.start(req(2), &AuthorityFloors::empty()).unwrap(),
        Outcome::Superseded
    );
    assert_eq!(
        driver.stop(req(4), &AuthorityFloors::empty()).unwrap(),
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
            image: replica().containers[0].image.clone(),
        },
    );
    let observed = observe(&mut driver, 5, Readiness::Ready);
    assert!(observed.held);
    assert_eq!(observed.foreign, [id, "unsolicited".into()]);
    assert_eq!(
        driver.start(req(6), &AuthorityFloors::empty()).unwrap(),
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
        driver.stop(req(14), &AuthorityFloors::empty()).unwrap(),
        Outcome::Applied(Effect::Stop)
    );
    assert_eq!(
        driver.destroy(req(15), &AuthorityFloors::empty()).unwrap(),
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
            &AuthorityFloors::empty(),
            Box::new(fake.clone()),
            None
        ),
        Err(Error::PrivateDirectory)
    ));
    assert!(matches!(
        Runtime::build(
            &dir.path().canonicalize().unwrap(),
            req(1).execution.organisation,
            &AuthorityFloors::empty(),
            Box::new(fake.clone()),
            None
        ),
        Err(Error::Io(_))
    ));
    assert_eq!(
        driver.start(req(1), &AuthorityFloors::empty()).unwrap(),
        Outcome::Refused(Refusal::StaleExecution)
    );
    let mut invalid = replica();
    invalid.containers[0].limits.cpu_millis = 0;
    assert_eq!(
        driver
            .create(req(2), invalid, &AuthorityFloors::empty())
            .unwrap(),
        Outcome::Refused(Refusal::InvalidSpec)
    );
    let mut oversized = replica();
    oversized.containers[0]
        .command
        .extend(vec!["x".repeat(4096); 5]);
    assert_eq!(
        driver
            .create(req(20), oversized, &AuthorityFloors::empty())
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
                .create(req(21 + index as u64), invalid, &AuthorityFloors::empty())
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
            .create(req(3), unsupported, &AuthorityFloors::empty())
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
            .create(req(30), secret, &AuthorityFloors::empty())
            .unwrap(),
        Outcome::Refused(Refusal::UnsupportedInput)
    );
    assert_eq!(
        driver
            .create(req(4), replica(), &AuthorityFloors::empty())
            .unwrap(),
        Outcome::Applied(Effect::Create)
    );
    assert_eq!(
        driver.destroy(req(5), &AuthorityFloors::empty()).unwrap(),
        Outcome::Refused(Refusal::WrongPhase)
    );
    fake.0.lock().unwrap().unavailable = true;
    assert_eq!(
        driver.start(req(6), &AuthorityFloors::empty()).unwrap(),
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
        driver.start(req(8), &AuthorityFloors::empty()).unwrap(),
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
        driver.stop(req(3), &AuthorityFloors::empty()),
        Err(Error::Io(_))
    ));
    assert_eq!(
        fake.0.lock().unwrap().calls,
        [Effect::Create, Effect::Start]
    );
    drop(driver);
    let mut driver = reopen(&dir, &fake);
    assert_eq!(
        driver.stop(req(3), &AuthorityFloors::empty()).unwrap(),
        Outcome::Applied(Effect::Stop)
    );
}

#[test]
fn reviewed_lost_destroy_reply_finishes_from_positive_inventory() {
    let (dir, fake, mut driver) = fixture();
    advance(&mut driver, 3);
    fake.0.lock().unwrap().lose_reply = true;
    assert_eq!(
        driver.destroy(req(4), &AuthorityFloors::empty()).unwrap(),
        Outcome::Held
    );
    drop(driver);
    let mut driver = reopen(&dir, &fake);
    observe(&mut driver, 5, Readiness::Unknown);
    assert_eq!(
        driver.destroy(req(4), &AuthorityFloors::empty()).unwrap(),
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
        .seal_operations_through(req(1).operation, &committed(1))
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
    let floors = committed(1);
    let mut driver = Runtime::build(
        &dir.path().canonicalize().unwrap(),
        request.execution.organisation,
        &floors,
        Box::new(fake),
        None,
    )
    .unwrap();
    assert_eq!(
        driver
            .create(request, replica(), &AuthorityFloors::empty())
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
fn replica_exit_status_is_the_maximum_in_either_member_order() {
    for statuses in [[17, 23], [23, 17]] {
        let (_dir, fake, mut driver) = fixture();
        advance(&mut driver, 2);
        for (member, status) in replica().containers.iter().zip(statuses) {
            let id = req(1).execution.object(&member.name);
            fake.0.lock().unwrap().objects.get_mut(&id).unwrap().state =
                EngineMember::Exited(status);
        }
        let observed = observe(&mut driver, 3, Readiness::Unknown);
        assert!(matches!(
            observed.replica,
            Lifecycle::Exited { status: 23, .. }
        ));
    }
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
            .create(request, replica(), &AuthorityFloors::empty())
            .unwrap(),
        Outcome::Refused(Refusal::Capacity)
    );
    driver
        .seal_operations_through(
            req(MAX_RECEIPTS as u64).operation,
            &committed(MAX_RECEIPTS as u64),
        )
        .unwrap();
    let mut changed = replica();
    changed.containers[0].command.push("changed".into());
    assert_eq!(
        driver
            .create(request, changed, &AuthorityFloors::empty())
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
            .create(request, replica(), &AuthorityFloors::empty())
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
    use ring::signature::{Ed25519KeyPair, KeyPair};
    let (dir, fake, driver) = fixture();
    let signer = Ed25519KeyPair::from_seed_unchecked(&[7; 32]).unwrap();
    let key = signer.public_key().as_ref().try_into().unwrap();
    let floors = AuthorityFloors::empty();
    drop(driver);
    let mut driver = Runtime::build(
        &dir.path().canonicalize().unwrap(),
        req(1).execution.organisation,
        &floors,
        Box::new(fake.clone()),
        Some(key),
    )
    .unwrap();
    advance(&mut driver, 1);
    fake.0.lock().unwrap().lose_reply = true;
    assert_eq!(driver.start(req(2), &floors).unwrap(), Outcome::Held);
    assert_eq!(
        driver
            .record_attested_exclusion(req(3), None, &floors)
            .unwrap(),
        Outcome::Refused(Refusal::WrongPhase)
    );
    fake.0.lock().unwrap().unavailable = true;
    assert_eq!(driver.destroy(req(4), &floors).unwrap(), Outcome::Held);
    let execution = req(4).execution;
    let challenge = driver
        .exclusion_challenge(execution, &floors)
        .unwrap()
        .unwrap();
    let evidence = execution.permit;
    let signed = |signer: &Ed25519KeyPair, challenge: StopChallenge| {
        let signature = signer.sign(&challenge.signing_bytes(evidence));
        SupervisorStopProof::new(evidence, signature.as_ref().try_into().unwrap())
    };
    let other = StopChallenge {
        execution: Execution {
            slot: execution.slot + 1,
            ..execution
        },
        ..challenge
    };
    let wrong_key = Ed25519KeyPair::from_seed_unchecked(&[8; 32]).unwrap();
    for invalid in [
        None,
        Some(signed(&signer, other)),
        Some(signed(&wrong_key, challenge)),
    ] {
        assert_eq!(
            driver
                .record_attested_exclusion(req(5), invalid, &floors)
                .unwrap(),
            Outcome::Refused(Refusal::InvalidProof)
        );
    }
    let proof = Some(signed(&signer, challenge));
    fake.0.lock().unwrap().unavailable = false;
    assert_eq!(
        driver
            .record_attested_exclusion(req(5), proof, &floors)
            .unwrap(),
        Outcome::Refused(Refusal::ExclusionVisible)
    );
    assert_eq!(
        fake.0
            .lock()
            .unwrap()
            .objects
            .values()
            .filter(|object| object.state == EngineMember::Running)
            .count(),
        2
    );

    let mut engine = fake.0.lock().unwrap();
    engine.objects.clear();
    engine.extra_owned_artifact = true;
    drop(engine);
    assert_eq!(
        driver
            .record_attested_exclusion(req(5), proof, &floors)
            .unwrap(),
        Outcome::Refused(Refusal::ExclusionVisible)
    );
    // Independent supervisor containment, followed by loss of the engine.
    let mut engine = fake.0.lock().unwrap();
    engine.extra_owned_artifact = false;
    engine.unavailable = true;
    drop(engine);
    assert_eq!(
        driver
            .record_attested_exclusion(req(5), proof, &floors)
            .unwrap(),
        Outcome::ExclusionRecorded
    );
    driver
        .seal_operations_through(req(5).operation, &committed(5))
        .unwrap();
    drop(driver);
    let driver = reopen(&dir, &fake);
    assert!(driver.state.replicas[0].exclusion == Some(ExclusionProof::Supervisor(evidence)));
}

#[test]
fn per_call_authority_floor_refuses_destroyed_and_keeps_highest_seal() {
    let (_dir, fake, mut driver) = fixture();
    advance(&mut driver, 1);
    let request = req(12);
    let floors = AuthorityFloors {
        sealed_through: None,
        slot_floors: BTreeMap::new(),
        sealed: BTreeMap::from([(request.execution, request.operation)]),
        destroyed: BTreeSet::new(),
    };
    assert_eq!(
        driver.create(request, replica(), &floors).unwrap(),
        Outcome::Refused(Refusal::OperationSealed)
    );
    assert_eq!(
        driver
            .create(request, replica(), &AuthorityFloors::empty())
            .unwrap(),
        Outcome::Refused(Refusal::OperationSealed)
    );
    let mut retired = req(13);
    retired.execution.slot += 1;
    let floors = AuthorityFloors {
        sealed_through: None,
        slot_floors: BTreeMap::new(),
        sealed: BTreeMap::new(),
        destroyed: BTreeSet::from([retired.execution]),
    };
    assert_eq!(
        driver.create(retired, replica(), &floors).unwrap(),
        Outcome::Refused(Refusal::StaleExecution)
    );
    assert_eq!(fake.0.lock().unwrap().calls, [Effect::Create]);
}

#[test]
fn prune_is_journaled_and_refuses_referenced_digest() {
    let (dir, fake, mut driver) = fixture();
    let image = replica().containers[0].image.clone();
    advance(&mut driver, 1);
    let floors = AuthorityFloors::empty();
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
fn prune_failure_after_supervisor_exclusion_releases_creates_and_sealing() {
    use ring::signature::{Ed25519KeyPair, KeyPair};

    let (dir, fake, driver) = fixture();
    drop(driver);
    let signer = Ed25519KeyPair::from_seed_unchecked(&[7; 32]).unwrap();
    let floors = AuthorityFloors::empty();
    let mut driver = Runtime::build(
        &dir.path().canonicalize().unwrap(),
        req(1).execution.organisation,
        &floors,
        Box::new(fake.clone()),
        Some(signer.public_key().as_ref().try_into().unwrap()),
    )
    .unwrap();
    advance(&mut driver, 3);
    fake.0.lock().unwrap().stop_after = Some(0);
    assert_eq!(driver.destroy(req(4), &floors).unwrap(), Outcome::Held);
    fake.0.lock().unwrap().unavailable = true;
    let challenge = driver
        .exclusion_challenge(req(4).execution, &floors)
        .unwrap()
        .unwrap();
    let evidence = req(4).execution.permit;
    let signature = signer.sign(&challenge.signing_bytes(evidence));
    let proof = SupervisorStopProof::new(evidence, signature.as_ref().try_into().unwrap());
    assert_eq!(
        driver
            .record_attested_exclusion(req(5), Some(proof), &floors)
            .unwrap(),
        Outcome::ExclusionRecorded
    );

    let image = replica().containers[0].image.clone();
    assert_eq!(
        driver
            .prune_cached_image(req(6), image.clone(), &floors)
            .unwrap(),
        Outcome::Held
    );
    let mut fresh = req(7);
    fresh.execution.slot += 1;
    assert_eq!(
        driver.create(fresh, replica(), &floors).unwrap(),
        Outcome::Refused(Refusal::PruneInFlight)
    );

    drop(driver);
    let mut driver = reopen(&dir, &fake);
    let leftovers = {
        let mut engine = fake.0.lock().unwrap();
        engine.unavailable = false;
        assert_eq!(engine.objects.len(), 2);
        engine.objects.clone()
    };
    assert_eq!(
        driver
            .prune_cached_image(req(6), image.clone(), &floors)
            .unwrap(),
        Outcome::PruneFailed(PruneFailure::ImageReferenced)
    );
    assert_eq!(fake.0.lock().unwrap().objects, leftovers);
    drop(driver);
    let mut driver = reopen(&dir, &fake);
    assert_eq!(
        driver.prune_cached_image(req(6), image, &floors).unwrap(),
        Outcome::PruneFailed(PruneFailure::ImageReferenced)
    );
    driver
        .seal_operations_through(req(6).operation, &committed(6))
        .unwrap();
    assert_eq!(
        driver.create(fresh, replica(), &floors).unwrap(),
        Outcome::Applied(Effect::Create)
    );
}

#[test]
fn interrupted_start_retries_with_the_prepared_replica_cgroup() {
    let (dir, fake, mut driver) = fixture();
    advance(&mut driver, 1);
    let prepared = fake.0.lock().unwrap().objects.clone();
    fake.0.lock().unwrap().interrupt_start_after_prepare = true;
    assert_eq!(
        run(&mut driver, Effect::Start, req(2)).unwrap(),
        Outcome::Held
    );
    {
        let engine = fake.0.lock().unwrap();
        assert!(engine.replica_groups.contains(&req(2).execution));
        assert_eq!(engine.objects, prepared);
    }

    drop(driver);
    let mut driver = reopen(&dir, &fake);
    assert_eq!(
        run(&mut driver, Effect::Start, req(2)).unwrap(),
        Outcome::Applied(Effect::Start)
    );
    assert_eq!(
        fake.0.lock().unwrap().calls,
        [Effect::Create, Effect::Start, Effect::Start]
    );
}

#[test]
fn transient_start_predecessor_lookup_keeps_receipt_retryable() {
    let (dir, fake, mut driver) = fixture();
    advance(&mut driver, 1);
    fake.0.lock().unwrap().start_preflight_unavailable = true;
    assert_eq!(
        run(&mut driver, Effect::Start, req(2)).unwrap(),
        Outcome::Held
    );
    assert_eq!(fake.0.lock().unwrap().calls, [Effect::Create]);

    drop(driver);
    let mut driver = reopen(&dir, &fake);
    fake.0.lock().unwrap().start_preflight_unavailable = false;
    assert_eq!(
        run(&mut driver, Effect::Start, req(2)).unwrap(),
        Outcome::Applied(Effect::Start)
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
        driver.create(req(filled + 1), replica(), &AuthorityFloors::empty()),
        Err(Error::ReceiptCapacity)
    ));
    assert!(fake.0.lock().unwrap().calls.is_empty());
}

#[test]
fn already_stopped_tasks_need_complete_cgroup_witness() {
    let (dir, fake, mut driver) = fixture();
    advance(&mut driver, 2);
    fake.0.lock().unwrap().lose_reply = true;
    let floors = AuthorityFloors::empty();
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
            &AuthorityFloors::empty(),
            Box::new(fake),
            None
        ),
        Err(Error::PrivateDirectory)
    ));
}

#[test]
fn conflicting_destroy_floor_and_unacknowledged_seal_fail_closed() {
    let (dir, fake, mut driver) = fixture();
    advance(&mut driver, 2);
    fake.0.lock().unwrap().lose_reply = true;
    assert_eq!(
        driver.stop(req(3), &AuthorityFloors::empty()).unwrap(),
        Outcome::Held
    );
    assert!(matches!(
        driver.seal_operations_through(req(3).operation, &committed(2)),
        Err(Error::UncommittedSeal)
    ));
    assert!(matches!(
        driver.seal_operations_through(req(3).operation, &committed(3)),
        Err(Error::UnacknowledgedOperation)
    ));
    let execution = req(3).execution;
    let floors = AuthorityFloors::new(
        None,
        BTreeMap::new(),
        BTreeSet::from([execution]),
        BTreeMap::new(),
    );
    drop(driver);
    let mut driver = Runtime::build(
        &dir.path().canonicalize().unwrap(),
        execution.organisation,
        &floors,
        Box::new(fake),
        None,
    )
    .unwrap();
    assert!(
        matches!(driver.stop(req(3), &floors), Err(Error::DestroyFloorConflict(owner)) if owner == execution)
    );
    let mut other = req(4);
    other.execution.slot += 1;
    assert_eq!(
        driver.create(other, replica(), &floors).unwrap(),
        Outcome::Applied(Effect::Create)
    );
}

#[test]
fn definite_no_effect_is_durable_and_a_fresh_operation_can_proceed() {
    for (count, effect) in EFFECTS.into_iter().enumerate() {
        let (dir, fake, mut driver) = fixture();
        advance(&mut driver, count);
        fake.0.lock().unwrap().fail_without_effect = true;
        assert_eq!(
            run(&mut driver, effect, req(8)).unwrap(),
            Outcome::Failed(effect)
        );
        drop(driver);
        let mut driver = reopen(&dir, &fake);
        assert_eq!(
            run(&mut driver, effect, req(8)).unwrap(),
            Outcome::Failed(effect)
        );
        assert_eq!(
            run(&mut driver, effect, req(9)).unwrap(),
            Outcome::Applied(effect)
        );
        assert_eq!(fake.0.lock().unwrap().calls, EFFECTS[..=count]);
    }
}

#[test]
fn partial_start_cannot_redispatch_when_only_one_member_has_the_predecessor() {
    let (dir, fake, mut driver) = fixture();
    advance(&mut driver, 1);
    fake.0.lock().unwrap().stop_after = Some(1);
    assert_eq!(
        run(&mut driver, Effect::Start, req(2)).unwrap(),
        Outcome::Held
    );
    drop(driver);
    let mut driver = reopen(&dir, &fake);
    driver.journal.trace.clear();
    assert_eq!(
        run(&mut driver, Effect::Start, req(2)).unwrap(),
        Outcome::Held
    );
    assert!(!driver.journal.trace.contains(&Boundary::Dispatch));
    assert_eq!(
        fake.0.lock().unwrap().calls,
        [Effect::Create, Effect::Start]
    );
}

#[test]
fn interrupted_stop_can_be_superseded_by_destroy() {
    let (dir, fake, mut driver) = fixture();
    advance(&mut driver, 2);
    fake.0.lock().unwrap().stop_after = Some(1);
    assert_eq!(
        run(&mut driver, Effect::Stop, req(3)).unwrap(),
        Outcome::Held
    );
    assert!(fake
        .0
        .lock()
        .unwrap()
        .objects
        .values()
        .any(|object| object.state == EngineMember::Running));
    drop(driver);
    let mut driver = reopen(&dir, &fake);
    assert_eq!(
        run(&mut driver, Effect::Destroy, req(4)).unwrap(),
        Outcome::Applied(Effect::Destroy)
    );
    assert!(fake.0.lock().unwrap().objects.is_empty());
    assert_eq!(
        run(&mut driver, Effect::Stop, req(3)).unwrap(),
        Outcome::Superseded
    );
}

#[test]
fn in_flight_prune_does_not_bind_create_operation() {
    let (_dir, fake, mut driver) = fixture();
    let floors = AuthorityFloors::empty();
    let image = replica().containers[0].image.clone();
    fake.0.lock().unwrap().prune_unavailable = true;
    assert_eq!(
        driver
            .prune_cached_image(req(1), image.clone(), &floors)
            .unwrap(),
        Outcome::Held
    );
    assert_eq!(
        driver.create(req(2), replica(), &floors).unwrap(),
        Outcome::Refused(Refusal::PruneInFlight)
    );
    assert!(!driver.state.receipts.contains_key(&req(2).operation));
    fake.0.lock().unwrap().prune_unavailable = false;
    assert_eq!(
        driver.prune_cached_image(req(1), image, &floors).unwrap(),
        Outcome::CachePruned
    );
    assert_eq!(
        driver.create(req(2), replica(), &floors).unwrap(),
        Outcome::Applied(Effect::Create)
    );
}

#[test]
fn committed_slot_floor_compacts_tombstones_and_rejects_retired_permits() {
    let (dir, fake, mut driver) = fixture();
    advance(&mut driver, 4);
    let old = req(4).execution;
    let min = NonZeroU64::new(old.generation.get() + 1).unwrap();
    let mut floors = committed(4);
    floors.slot_floors.insert(
        ExecutionSlot {
            organisation: old.organisation,
            workload: old.workload,
            slot: old.slot,
        },
        SlotFloor {
            minimum_generation: min,
            minimum_node_incarnation: old.node_incarnation,
        },
    );
    driver
        .seal_operations_through(req(4).operation, &floors)
        .unwrap();
    assert!(driver.state.replicas.is_empty());
    assert_eq!(driver.namespace_owner(old), Some(old));
    drop(driver);
    let mut driver = reopen(&dir, &fake);
    assert_eq!(
        driver.create(req(5), replica(), &floors).unwrap(),
        Outcome::Refused(Refusal::StaleExecution)
    );
    let mut fresh = req(6);
    fresh.execution.generation = min;
    assert_eq!(
        driver.create(fresh, replica(), &floors).unwrap(),
        Outcome::Applied(Effect::Create)
    );
}

#[test]
fn seal_refuses_to_retire_an_id_beyond_committed_authority() {
    let (_dir, fake, mut driver) = fixture();
    assert!(matches!(
        driver.seal_operations_through(req(2).operation, &committed(1)),
        Err(Error::UncommittedSeal)
    ));
    assert_eq!(driver.state.floor, None);
    assert_eq!(
        driver.create(req(2), replica(), &committed(1)).unwrap(),
        Outcome::Applied(Effect::Create)
    );
    assert_eq!(fake.0.lock().unwrap().calls, [Effect::Create]);
}

#[test]
fn verified_project_images_are_required_and_effect_follows_durable_intent() {
    use crate::registry::fixture_image;
    use Boundary::*;

    let project = RegistryProject {
        organisation: req(1).execution.organisation,
        project: Uuid::from_u128(22).try_into().unwrap(),
    };
    let other = RegistryProject {
        project: Uuid::from_u128(23).try_into().unwrap(),
        ..project
    };
    let spec = replica();
    let digest = spec.containers[0].image.clone();
    let floors = AuthorityFloors::empty();
    let (_dir, fake, mut driver) = fixture();
    fake.0.lock().unwrap().require_registry = true;
    for (caller, images) in [
        (project, vec![]),
        (project, vec![fixture_image(other, digest.clone())]),
        (other, vec![fixture_image(project, digest.clone())]),
        (
            project,
            vec![fixture_image(
                project,
                format!("registry.example/test/image@sha256:{}", "b".repeat(64))
                    .try_into()
                    .unwrap(),
            )],
        ),
    ] {
        assert_eq!(
            driver
                .create_with_registry_images(caller, req(1), spec.clone(), images, &floors)
                .unwrap(),
            Outcome::Refused(Refusal::ImageNotPrepared)
        );
    }
    assert_eq!(
        driver.create(req(1), spec.clone(), &floors).unwrap(),
        Outcome::Refused(Refusal::ImageNotPrepared)
    );
    assert!(fake.0.lock().unwrap().calls.is_empty());

    driver.journal.trace.clear();
    assert_eq!(
        driver
            .create_with_registry_images(
                project,
                req(1),
                spec.clone(),
                vec![fixture_image(project, digest.clone())],
                &floors
            )
            .unwrap(),
        Outcome::Applied(Effect::Create)
    );
    let before = [
        FileFlushed,
        StageDirectoryFlushed,
        WatermarkFlushed,
        Renamed,
        PublicationFlushed,
        Dispatch,
    ];
    assert_eq!(driver.journal.trace[..before.len()], before);
    assert_eq!(fake.0.lock().unwrap().calls, [Effect::Create]);

    for cut in 0..11 {
        let (dir, fake, mut driver) = fixture();
        fake.0.lock().unwrap().require_registry = true;
        driver.journal.cut = Some(cut);
        let result = driver.create_with_registry_images(
            project,
            req(1),
            spec.clone(),
            vec![fixture_image(project, digest.clone())],
            &floors,
        );
        assert!(
            matches!(result, Err(Error::Io(ref err)) if err.kind() == std::io::ErrorKind::Interrupted)
        );
        drop(driver);
        let mut reopened = reopen(&dir, &fake);
        assert_eq!(
            fake.0.lock().unwrap().calls.len(),
            usize::from(cut >= 6),
            "cut {cut}"
        );
        observe(&mut reopened, 100, Readiness::Unknown);
        let attempt = reopened
            .create_with_registry_images(
                project,
                req(1),
                spec.clone(),
                vec![fixture_image(project, digest.clone())],
                &floors,
            )
            .unwrap();
        assert_eq!(
            attempt,
            if (2..6).contains(&cut) {
                Outcome::Held
            } else {
                Outcome::Applied(Effect::Create)
            },
            "cut {cut}"
        );
        assert!(fake.0.lock().unwrap().calls.len() <= 1, "cut {cut}");
    }
}

impl PrepareImages for Fake {
    fn prepare(
        &self,
        root: Uuid,
        owner: Execution,
        execution: Execution,
        images: &[PulledImage],
    ) -> Result<(), Error> {
        self.0
            .lock()
            .unwrap()
            .prepared
            .push((root, owner, execution, images.len()));
        Ok(())
    }
}

/// Images unpack before create without the runtime, so another execution
/// waiting on the runtime to observe its task is never held behind an
/// unpack. A preparer is offered only into the namespace this runtime owns
/// for the organisation; before that, the first create unpacks itself.
#[test]
fn images_unpack_outside_the_runtime_only_into_its_owned_namespace() {
    let (_dir, fake, runtime) = fixture();
    let floors = AuthorityFloors::empty();
    let first = req(1).execution;
    let runtime = Mutex::new(runtime);
    assert!(runtime.lock().unwrap().image_preparer(first).is_none());
    fake.0.lock().unwrap().preparer = true;
    assert!(runtime.lock().unwrap().image_preparer(first).is_none());
    assert_eq!(
        runtime
            .lock()
            .unwrap()
            .create(req(1), replica(), &floors)
            .unwrap(),
        Outcome::Applied(Effect::Create)
    );
    let second = Execution {
        slot: 1,
        permit: Id::try_from(Uuid::from_u128(4)).unwrap(),
        ..first
    };
    let preparer = runtime.lock().unwrap().image_preparer(second).unwrap();
    let root = runtime.lock().unwrap().root;
    {
        // Another execution holds the runtime throughout.
        let _held = runtime.lock().unwrap();
        preparer.prepare(&[]).unwrap();
    }
    assert_eq!(fake.0.lock().unwrap().prepared, [(root, first, second, 0)]);
    let foreign = Execution {
        organisation: Id::try_from(Uuid::from_u128(9)).unwrap(),
        ..second
    };
    assert!(runtime.lock().unwrap().image_preparer(foreign).is_none());
}

#[test]
fn a_namespace_left_by_another_journal_is_named_and_refuses_create() {
    let (_dir, fake, mut previous) = fixture();
    assert_eq!(
        previous.namespace_claim(req(1).execution).unwrap(),
        NamespaceClaim::Absent
    );
    advance(&mut previous, EFFECTS.len());
    assert_eq!(
        previous.namespace_claim(req(1).execution).unwrap(),
        NamespaceClaim::ThisJournal
    );
    // A re-joined host opens a fresh journal against the same engine.
    let rejoined = tempfile::tempdir().unwrap();
    std::fs::set_permissions(rejoined.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let mut driver = reopen(&rejoined, &fake);
    assert_ne!(driver.root, previous.root);
    assert_eq!(
        driver
            .create(req(1), replica(), &AuthorityFloors::empty())
            .unwrap(),
        Outcome::Refused(Refusal::Ownership)
    );
    assert_eq!(
        driver.namespace_claim(req(1).execution).unwrap(),
        NamespaceClaim::OtherJournal(previous.root)
    );
    assert_eq!(fake.0.lock().unwrap().calls.len(), EFFECTS.len());
}

#[test]
fn an_operator_clears_only_an_empty_namespace_another_journal_labelled() {
    let (_dir, fake, mut previous) = fixture();
    advance(&mut previous, EFFECTS.len());
    let rejoined = tempfile::tempdir().unwrap();
    std::fs::set_permissions(rejoined.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let mut driver = reopen(&rejoined, &fake);
    let live = driver.root;
    assert_eq!(
        driver.clear_foreign_namespace(live).unwrap(),
        Err(ClearRefusal::LiveJournal)
    );
    assert_eq!(
        driver.clear_foreign_namespace(Uuid::from_u128(99)).unwrap(),
        Err(ClearRefusal::OtherLabel(Some(previous.root)))
    );
    // Anything left in the namespace refuses the clear and survives it.
    let stray = Object {
        image: replica().containers[0].image.clone(),
        root: previous.root,
        owner: req(1).execution,
        stamp: Uuid::nil(),
        state: EngineMember::Stopped,
    };
    fake.0.lock().unwrap().objects.insert("stray".into(), stray);
    assert_eq!(
        driver.clear_foreign_namespace(previous.root).unwrap(),
        Err(ClearRefusal::Present(vec!["stray".into()]))
    );
    assert_eq!(fake.0.lock().unwrap().namespace, Some(previous.root));
    fake.0.lock().unwrap().objects.clear();
    assert_eq!(
        driver.clear_foreign_namespace(previous.root).unwrap(),
        Ok(0)
    );
    assert_eq!(
        driver.namespace_claim(req(1).execution).unwrap(),
        NamespaceClaim::Absent
    );
    assert_eq!(
        driver.clear_foreign_namespace(previous.root).unwrap(),
        Err(ClearRefusal::Absent)
    );
    // The re-joined host now creates in a namespace of its own.
    assert_eq!(
        run(&mut driver, Effect::Create, req(1)).unwrap(),
        Outcome::Applied(Effect::Create)
    );
    assert_eq!(
        driver.namespace_claim(req(1).execution).unwrap(),
        NamespaceClaim::ThisJournal
    );
}

#[test]
fn an_emptied_namespace_is_retired_only_after_the_last_destroy() {
    let (dir, fake, mut driver) = fixture();
    assert_eq!(driver.retire_empty_namespace().unwrap(), None);
    advance(&mut driver, 1);
    assert_eq!(
        driver.retire_empty_namespace().unwrap(),
        Some(Err(ClearRefusal::ReplicasRemain))
    );
    assert_eq!(fake.0.lock().unwrap().namespace, Some(driver.root));
    for (index, effect) in EFFECTS.into_iter().enumerate().skip(1) {
        assert_eq!(
            run(&mut driver, effect, req(1 + index as u64)).unwrap(),
            Outcome::Applied(effect)
        );
    }
    // A stray object keeps the namespace and its owner for a later retry.
    let stray = Object {
        image: replica().containers[0].image.clone(),
        root: driver.root,
        owner: req(1).execution,
        stamp: Uuid::nil(),
        state: EngineMember::Stopped,
    };
    fake.0.lock().unwrap().objects.insert("stray".into(), stray);
    assert_eq!(
        driver.retire_empty_namespace().unwrap(),
        Some(Err(ClearRefusal::Present(vec!["stray".into()])))
    );
    fake.0.lock().unwrap().objects.clear();
    fake.0.lock().unwrap().unavailable = true;
    assert!(driver.retire_empty_namespace().is_err());
    fake.0.lock().unwrap().unavailable = false;
    assert_eq!(driver.state.namespace_owner, Some(req(1).execution));
    assert_eq!(driver.retire_empty_namespace().unwrap(), Some(Ok(0)));
    assert_eq!(fake.0.lock().unwrap().namespace, None);
    drop(driver);
    // The forgotten owner is durable, and the next execution founds a new one.
    let mut driver = reopen(&dir, &fake);
    assert_eq!(driver.state.namespace_owner, None);
    assert_eq!(driver.retire_empty_namespace().unwrap(), None);
    let mut next = req(EFFECTS.len() as u64 + 1);
    next.execution.workload = Id::try_from(Uuid::from_u128(77)).unwrap();
    assert_eq!(
        run(&mut driver, Effect::Create, next).unwrap(),
        Outcome::Applied(Effect::Create)
    );
    assert_eq!(driver.state.namespace_owner, Some(next.execution));
    assert_eq!(fake.0.lock().unwrap().namespace, Some(driver.root));
}
