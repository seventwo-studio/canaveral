use super::*;
use std::cell::Cell;

fn spec(kind: PermanentKind, cpu: u64) -> PermanentSpec {
    let image = ImageRef { id: id(990) };
    let resources = amounts([cpu, 0, 0, 0]);
    let workload = match kind {
        PermanentKind::Vm => PermanentConfig::Vm(VmSpec {
            architecture: "aarch64".into(),
            resources,
            boot: VmBoot::Linux { image },
            volumes: vec![],
            secrets: vec![SecretRef { id: id(992) }],
        }),
        PermanentKind::Service => PermanentConfig::Service(ServiceSpec {
            architecture: "aarch64".into(),
            replicas: 2,
            containers: ["web", "worker"]
                .into_iter()
                .map(|name| ServiceContainer {
                    name: name.into(),
                    image,
                    resources,
                    ports: vec![],
                    health_check: None,
                    restart_policy: RestartPolicy::OnFailure,
                    volumes: vec![],
                    secrets: vec![],
                    command: None,
                    args: None,
                })
                .collect(),
        }),
        PermanentKind::Route => PermanentConfig::Route(RouteSpec {
            listener: RouteListener::Tcp { port: 8080 },
            backend: RouteBackend::Service {
                service_id: id(993),
                port: "http".into(),
            },
            audience: RouteAudience::MeshOnly,
        }),
    };
    PermanentSpec {
        schema_version: 1,
        name: "fixture".into(),
        workload,
    }
}

fn object(project: ProjectScope, kind: PermanentKind, number: u128) -> Object {
    obj(
        Collection::Permanent {
            project,
            resource_kind: kind,
        },
        id(number),
    )
}

fn read_resource(tx: &impl Reader, actor: Actor, object: Object) -> Result<View, ErrorCode> {
    read_as(tx, actor, QueryKind::Get(Subject::Object(object)))
}

fn stored(tx: &impl Reader, object: Object) -> PermanentResource {
    let Ok(Resource::Permanent(value)) = required(tx, object) else {
        panic!("missing permanent {object:?}");
    };
    *value
}

fn resource_reply(outcome: Applied) -> PermanentResource {
    let Applied::Resource(Resource::Permanent(value)) = outcome else {
        panic!("expected permanent resource, got {outcome:?}");
    };
    *value
}

fn fixture_with_project() -> (MemoryTransaction, Actor, Actor, ProjectScope) {
    let (mut tx, operator) = fixture();
    let (owner, account) = put_person(&mut tx, 20, false);
    let project = ProjectScope {
        organisation_id: id(130),
        project_id: id(131),
    };
    put_tenant(
        &mut tx,
        project,
        &[(account, OrganisationRole::Owner, ProjectRole::Owner)],
    );
    (tx, operator, owner, project)
}

fn create(object: Object, spec: PermanentSpec, manager: PermanentManager) -> Mutation {
    Mutation::CreatePermanent {
        object,
        spec: Box::new(spec),
        manager,
    }
}

fn assign(
    tx: &mut MemoryTransaction,
    object: Object,
    spec: &PermanentSpec,
    project: ProjectScope,
    seq: u64,
) -> Uuid {
    let workload_id = permanent_assignment(object, 0);
    let node = fixture_node(tx, HOST);
    let ledger = mutation::node_ledger(tx, HOST.node_id).unwrap();
    let request = spec.placement_for(project, &node).unwrap();
    assert!(matches!(
        place(PlacementSnapshot {
            request: &request,
            nodes: &[PlacementNode {
                node: &node,
                ledger: &ledger
            }],
            assignment_reserved: false
        }),
        PlacementDecision::Place { node: HOST, .. }
    ));
    let outcome = run(
        tx,
        command(
            Actor::Node(CONTROL),
            seq,
            None,
            Mutation::Assign {
                node: HOST,
                expected_revision: ledger.revision,
                workload_id,
                request,
                slot: Some(PermanentSlot {
                    object,
                    replica: 0,
                    generation: stored(tx, object).generation,
                }),
            },
        ),
    );
    assert!(!matches!(outcome, Applied::Rejected(_)), "{outcome:?}");
    workload_id
}

#[test]
fn permanent_lifecycle_matrix_uses_real_apply_and_observation_authority() {
    for kind in [
        PermanentKind::Vm,
        PermanentKind::Service,
        PermanentKind::Route,
    ] {
        let (mut tx, operator, owner, project) = fixture_with_project();
        let mut host = fixture_node(&tx, HOST);
        host.cluster
            .roles
            .host
            .extend([HostRole::Container, HostRole::Ingress]);
        host.cluster.tenancy = NodeTenancy::Dedicated {
            organisation_id: project.organisation_id,
        };
        put_node(&mut tx, host);
        let object = object(project, kind, 1_000);
        let manager = PermanentManager::Stack { id: id(1_001) };
        let mut spec = spec(kind, 25);
        let command_create = command(owner, 1, None, create(object, spec.clone(), manager));
        let created = resource_reply(run(&mut tx, command_create.clone()));
        assert_eq!(created.generation, 1);
        // Nothing claims an unresolved reference until resolution fails.
        assert!(!created
            .conditions
            .iter()
            .any(|condition| condition.kind == PermanentConditionType::ReferenceUnresolved));
        assert_eq!(created.spec, spec);
        assert_eq!(
            read_resource(&tx, operator, object),
            Err(ErrorCode::NotFound)
        );
        let edit = |spec: PermanentSpec, manager| Mutation::EditPermanent {
            object,
            patch: serde_json::to_value(spec).unwrap(),
            manager,
        };
        spec.name = "edited-directly".into();
        assert_eq!(
            run(
                &mut tx,
                command(owner, 2, None, edit(spec.clone(), PermanentManager::Direct))
            ),
            Applied::Rejected(ErrorCode::PreconditionRequired)
        );
        assert_eq!(
            run(
                &mut tx,
                command(
                    owner,
                    3,
                    Some(99),
                    edit(spec.clone(), PermanentManager::Direct)
                )
            ),
            Applied::PermanentVersionConflict { version: 1 }
        );
        let edited = resource_reply(run(
            &mut tx,
            command(
                owner,
                4,
                Some(1),
                edit(spec.clone(), PermanentManager::Direct),
            ),
        ));
        assert_eq!(edited.generation, 2);
        assert_eq!(edited.managed_by, manager);
        assert_eq!(edited.drift, Some(PermanentManager::Direct));
        assert!(edited
            .conditions
            .iter()
            .any(|condition| condition.kind == PermanentConditionType::ManagementDrift));
        assert_eq!(
            run(
                &mut tx,
                command(owner, 5, Some(2), edit(spec.clone(), manager))
            ),
            Applied::Rejected(ErrorCode::PermanentManagementConflict)
        );
        assert_eq!(
            run(&mut tx, command_create),
            Applied::Resource(Resource::Permanent(Box::new(created)))
        );
        let managed = resource_reply(run(
            &mut tx,
            command(
                owner,
                6,
                Some(2),
                Mutation::ManagePermanent {
                    object,
                    manager: PermanentManager::Direct,
                },
            ),
        ));
        assert_eq!(managed.generation, 2);
        assert_eq!(managed.drift, None);
        let assignment =
            (kind != PermanentKind::Route).then(|| assign(&mut tx, object, &spec, project, 7));
        assert_eq!(
            run(
                &mut tx,
                command(
                    Actor::Node(CONTROL),
                    8,
                    None,
                    Mutation::PermitPermanentReport {
                        object,
                        replica: 0,
                        generation: 2,
                        node: HOST
                    }
                )
            ),
            Applied::PermanentPermit(ReportPermit {
                id: 1,
                node: HOST,
                generation: 2,
                reservation_revision: assignment.map(|_| 2),
                protection: PermanentProtection::Local
            })
        );
        let report = ReplicaReport {
            permit_id: 1,
            replica: 0,
            generation: 2,
            sequence: 1,
            state: ReplicaState::Ready,
            exits: 0,
            restarts: 0,
            stop_evidence: None,
        };
        let mutation = |report| Mutation::ReportPermanent { object, report };
        let change_before = tx.change_bounds().unwrap();
        for (i, actor) in [
            owner,
            Actor::Node(SECOND),
            Actor::Node(NodeActor {
                incarnation: 0,
                ..HOST
            }),
        ]
        .into_iter()
        .enumerate()
        {
            assert_eq!(
                run(
                    &mut tx,
                    command(actor, 10 + i as u64, None, mutation(report.clone()))
                ),
                Applied::Rejected(ErrorCode::PermanentReportAuthority)
            );
        }
        assert_eq!(
            run(
                &mut tx,
                command(
                    Actor::Node(HOST),
                    14,
                    None,
                    mutation(ReplicaReport {
                        generation: 1,
                        ..report.clone()
                    })
                )
            ),
            Applied::Rejected(ErrorCode::PermanentReportStale)
        );
        assert_eq!(tx.change_bounds().unwrap(), change_before);
        let starting = resource_reply(run(
            &mut tx,
            command(
                Actor::Node(HOST),
                15,
                None,
                mutation(ReplicaReport {
                    state: ReplicaState::Starting,
                    ..report.clone()
                }),
            ),
        ));
        assert!(starting
            .conditions
            .iter()
            .any(|condition| condition.kind == PermanentConditionType::ReadinessPending));
        let report = ReplicaReport {
            sequence: 2,
            ..report
        };
        let service_work = (kind == PermanentKind::Service).then_some(PermanentWork {
            object,
            replica: 0,
            permit: ReportPermit {
                id: report.permit_id,
                node: HOST,
                generation: report.generation,
                reservation_revision: assignment.map(|_| 2),
                protection: PermanentProtection::Local,
            },
        });
        let ready = if let Some(work) = service_work {
            for (serial, update) in [
                (30, PermanentRunUpdate::Track { retiring: false }),
                (
                    31,
                    PermanentRunUpdate::MarkDispatched {
                        operation_id: id(1_001),
                        unstarted: false,
                    },
                ),
            ] {
                assert!(!matches!(
                    run(
                        &mut tx,
                        command(
                            Actor::Node(HOST),
                            serial,
                            None,
                            Mutation::UpdatePermanentRun { work, update }
                        )
                    ),
                    Applied::Rejected(_)
                ));
            }
            command(
                Actor::Node(HOST),
                16,
                None,
                Mutation::UpdatePermanentRun {
                    work,
                    update: PermanentRunUpdate::Observe(PermanentObservation {
                        sequence: 1,
                        exits: 0,
                        restarts: 0,
                        uncertain_if_live: false,
                        state: PermanentObservationState::Running { ready: true },
                    }),
                },
            )
        } else {
            command(Actor::Node(HOST), 16, None, mutation(report.clone()))
        };
        let running = resource_reply(run(&mut tx, ready.clone()));
        assert_eq!(running.observed, vec![report.clone()]);
        let ledger = mutation::node_ledger(&tx, HOST.node_id).unwrap();
        let unhealthy = resource_reply(run(
            &mut tx,
            command(
                Actor::Node(HOST),
                116,
                None,
                mutation(ReplicaReport {
                    sequence: 3,
                    state: ReplicaState::NotReady,
                    ..report.clone()
                }),
            ),
        ));
        assert!(unhealthy
            .conditions
            .iter()
            .any(|condition| condition.kind == PermanentConditionType::NotReady));
        assert_eq!(unhealthy.observed[0].restarts, 0);
        assert_eq!(mutation::node_ledger(&tx, HOST.node_id).unwrap(), ledger);
        assert_eq!(
            run(&mut tx, ready),
            Applied::Resource(Resource::Permanent(Box::new(running)))
        );
        spec.name = "next-generation".into();
        let desired = resource_reply(run(
            &mut tx,
            command(
                owner,
                117,
                Some(unhealthy.version),
                edit(spec.clone(), PermanentManager::Direct),
            ),
        ));
        assert_eq!(desired.generation, 3);
        assert_eq!(desired.observed, unhealthy.observed);
        assert_eq!(
            run(
                &mut tx,
                command(
                    Actor::Node(HOST),
                    118,
                    None,
                    mutation(ReplicaReport {
                        sequence: 4,
                        ..report.clone()
                    })
                )
            ),
            Applied::Rejected(ErrorCode::PermanentReportStale)
        );
        let deleting = resource_reply(run(
            &mut tx,
            command(
                owner,
                17,
                Some(desired.version),
                Mutation::DeletePermanent { object },
            ),
        ));
        assert_eq!(deleting.state, PermanentState::Deleting);
        assert!(deleting
            .conditions
            .iter()
            .any(|condition| condition.kind == PermanentConditionType::DeletionPending));
        assert_eq!(
            run(
                &mut tx,
                command(
                    Actor::Node(CONTROL),
                    18,
                    None,
                    Mutation::ConfirmPermanentRemoval { object }
                )
            ),
            Applied::Rejected(ErrorCode::PermanentBusy)
        );
        let stop = run(
            &mut tx,
            command(
                Actor::Node(HOST),
                19,
                None,
                mutation(ReplicaReport {
                    sequence: 4,
                    state: ReplicaState::Stopped,
                    stop_evidence: Some(StopEvidence::AbsenceConfirmed),
                    ..report
                }),
            ),
        );
        let stopped = resource_reply(expand(&tx, object, stop));
        assert!(stopped.version > deleting.version);
        if let Some(work) = service_work {
            for (serial, update) in [
                (32, PermanentRunUpdate::Track { retiring: true }),
                (
                    33,
                    PermanentRunUpdate::Observe(PermanentObservation {
                        sequence: 2,
                        exits: 0,
                        restarts: 0,
                        uncertain_if_live: false,
                        state: PermanentObservationState::Absent,
                    }),
                ),
                (34, PermanentRunUpdate::Cleaned),
            ] {
                let result = run(
                    &mut tx,
                    command(
                        Actor::Node(HOST),
                        serial,
                        None,
                        Mutation::UpdatePermanentRun { work, update },
                    ),
                );
                assert!(!matches!(result, Applied::Rejected(_)), "{result:?}");
            }
        }
        if let Some(workload_id) = assignment {
            let removed = run(
                &mut tx,
                command(
                    Actor::Node(CONTROL),
                    20,
                    None,
                    Mutation::Unassign {
                        node: HOST,
                        expected_revision: ledger.revision,
                        workload_id,
                    },
                ),
            );
            assert!(!matches!(removed, Applied::Rejected(_)));
        }
        let confirm = command(
            Actor::Node(CONTROL),
            21,
            None,
            Mutation::ConfirmPermanentRemoval { object },
        );
        assert_eq!(run(&mut tx, confirm.clone()), Applied::Empty);
        assert_eq!(run(&mut tx, confirm), Applied::Empty);
        assert_eq!(read_resource(&tx, owner, object), Err(ErrorCode::NotFound));
        assert_eq!(
            run(
                &mut tx,
                command(
                    owner,
                    22,
                    None,
                    create(object, spec, PermanentManager::Direct)
                )
            ),
            Applied::Rejected(ErrorCode::AlreadyExists)
        );
    }
}

#[test]
fn whole_service_replica_charges_one_reservation_and_isolation_overhead() {
    let (mut tx, _, owner, project) = fixture_with_project();
    let mut host = fixture_node(&tx, HOST);
    host.cluster.roles.host.insert(HostRole::Container);
    host.inventory.memory_bytes = 1 << 30;
    host.inventory.virtualisation = Some(VirtualisationInventory {
        kvm: Some(true),
        apple_virtualization: None,
        nested: None,
        windows_uefi: None,
        windows_vtpm: None,
    });
    host.cluster.budgets.permanent.memory_bytes = 512 << 20;
    put_node(&mut tx, host.clone());
    let object = object(project, PermanentKind::Service, 1_003);
    let service = spec(PermanentKind::Service, 30);
    assert_eq!(service.replica_count(), 2);
    let placement = service.placement_for(project, &host).unwrap();
    assert_eq!(placement.resources.cpu_millicores, 160);
    assert_eq!(placement.resources.memory_bytes, 128 << 20);
    assert_eq!(placement.workload_kind, WorkloadKind::IsolatedService);
    resource_reply(run(
        &mut tx,
        command(
            owner,
            1,
            None,
            create(object, service.clone(), PermanentManager::Direct),
        ),
    ));
    let workload = assign(&mut tx, object, &service, project, 2);
    let ledger = mutation::node_ledger(&tx, HOST.node_id).unwrap();
    assert_eq!(ledger.reservations.len(), 1);
    assert_eq!(
        ledger.reservations[&workload].resources,
        placement.resources
    );
    assert_ne!(workload, permanent_assignment(object, 1));

    let mut windows = spec(PermanentKind::Vm, 1);
    let PermanentConfig::Vm(vm) = &mut windows.workload else {
        unreachable!()
    };
    vm.architecture = "x86_64".into();
    vm.boot = VmBoot::Windows {
        install_media: ImageRef { id: id(990) },
        uefi: true,
        vtpm: false,
    };
    assert_eq!(windows.validate(), Err(ErrorCode::InvalidRequest));
    let PermanentConfig::Vm(vm) = &mut windows.workload else {
        unreachable!()
    };
    vm.boot = VmBoot::Windows {
        install_media: ImageRef { id: id(990) },
        uefi: true,
        vtpm: true,
    };
    assert_eq!(windows.validate(), Ok(()));
    host.inventory.architecture = "x86_64".into();
    let request = windows.placement_for(project, &host).unwrap();
    let valid = |host: &Node| {
        place(PlacementSnapshot {
            request: &request,
            nodes: &[PlacementNode {
                node: host,
                ledger: &ledger,
            }],
            assignment_reserved: false,
        })
    };
    assert!(matches!(
        valid(&host),
        PlacementDecision::Blocked {
            reason: ErrorCode::PlatformMismatch,
            ..
        }
    ));
    let caps = host.inventory.virtualisation.as_mut().unwrap();
    caps.windows_uefi = Some(true);
    caps.windows_vtpm = Some(true);
    assert!(matches!(valid(&host), PlacementDecision::Place { .. }));
}

#[test]
fn generated_permanent_intent_preserves_quota_versions_and_project_parents() {
    for seed in permanent_seeds([107, 108, 109, 110]) {
        eprintln!("permanent simulation seed {seed}");
        let mut rng = Rng(seed);
        let (mut tx, operator, owner, first) = fixture_with_project();
        let (_, account) = put_person(&mut tx, 20, false);
        let second = ProjectScope {
            project_id: id(132),
            ..first
        };
        put_tenant(
            &mut tx,
            second,
            &[(account, OrganisationRole::Owner, ProjectRole::Owner)],
        );
        let mut ceiling = EphemeralPolicy::default();
        ceiling.held.count = 8;
        let result = run(
            &mut tx,
            command(
                operator,
                1,
                None,
                Mutation::SetEphemeralCeiling {
                    organisation_id: first.organisation_id,
                    policy: ceiling,
                },
            ),
        );
        assert!(matches!(result, Applied::EphemeralPolicyChanged { .. }));
        let mut active = BTreeMap::<Object, PermanentResource>::new();
        for step in 0..96u64 {
            let project = [first, second][rng.next(2) as usize];
            let kind = [
                PermanentKind::Vm,
                PermanentKind::Service,
                PermanentKind::Route,
            ][rng.next(3) as usize];
            let indexed = active
                .keys()
                .copied()
                .nth(rng.next(active.len().max(1) as u64) as usize);
            let (actor, version, mutation, target) = match indexed.filter(|_| rng.next(2) == 1) {
                Some(object) => {
                    let before = &active[&object];
                    if before.state == PermanentState::Deleting {
                        (
                            Actor::Node(CONTROL),
                            None,
                            Mutation::ConfirmPermanentRemoval { object },
                            object,
                        )
                    } else if rng.next(2) == 0 {
                        (
                            owner,
                            Some(before.version),
                            Mutation::DeletePermanent { object },
                            object,
                        )
                    } else {
                        let mut spec = before.spec.clone();
                        spec.name = format!("fixture-{step}");
                        if let PermanentConfig::Vm(vm) = &mut spec.workload {
                            vm.resources.cpu_millicores = 1 + rng.next(99);
                            vm.resources.memory_bytes = rng.next(64);
                        }
                        (
                            owner,
                            Some(before.version),
                            Mutation::EditPermanent {
                                object,
                                patch: serde_json::to_value(spec).unwrap(),
                                manager: PermanentManager::Direct,
                            },
                            object,
                        )
                    }
                }
                None => {
                    let object = object(project, kind, u128::from(step) + 10_000);
                    (
                        owner,
                        None,
                        create(
                            object,
                            spec(kind, rng.next(50) + 1),
                            PermanentManager::Direct,
                        ),
                        object,
                    )
                }
            };
            let command = command(actor, step + 3, version, mutation);
            let result = run(&mut tx, command.clone());
            assert_eq!(run(&mut tx, command), result);
            match result {
                Applied::Resource(Resource::Permanent(value)) => {
                    if let Some(last) = active.get(&target) {
                        assert!(
                            value.version > last.version && value.generation >= last.generation
                        );
                    }
                    assert!(value
                        .observed
                        .iter()
                        .all(|report| report.generation <= value.generation));
                    active.insert(target, *value);
                }
                Applied::Empty => {
                    active.remove(&target);
                }
                Applied::Rejected(ErrorCode::PermanentQuota) => {}
                _ => panic!("{result:?}"),
            }
            for scope in [
                EphemeralScope::Organisation {
                    organisation_id: first.organisation_id,
                },
                EphemeralScope::Project { project: first },
                EphemeralScope::Project { project: second },
            ] {
                let expected = active
                    .values()
                    .filter(|value| match scope {
                        EphemeralScope::Organisation { .. } => true,
                        EphemeralScope::Project { project } => project == value.project,
                    })
                    .map(|value| oracle(&value.spec))
                    .fold(EphemeralCapacity::default(), |total, charge| {
                        EphemeralCapacity {
                            count: total.count + charge.count,
                            resources: total.resources.add(charge.resources),
                        }
                    });
                assert_eq!(permanent::usage(&tx, scope).unwrap(), expected);
                assert!(expected.count <= 8);
            }
            for value in active.values() {
                assert!(object_resource(&tx, project_object(value.project))
                    .unwrap()
                    .is_some());
            }
        }
        for (index, (object, value)) in active.into_iter().enumerate() {
            let seq = 300 + 2 * index as u64;
            if value.state == PermanentState::Desired {
                assert_eq!(
                    resource_reply(run(
                        &mut tx,
                        command(
                            owner,
                            seq,
                            Some(value.version),
                            Mutation::DeletePermanent { object }
                        )
                    ))
                    .state,
                    PermanentState::Deleting
                );
            }
            assert_eq!(
                run(
                    &mut tx,
                    command(
                        Actor::Node(CONTROL),
                        seq + 1,
                        None,
                        Mutation::ConfirmPermanentRemoval { object }
                    )
                ),
                Applied::Empty
            );
        }
        assert_eq!(
            permanent::usage(
                &tx,
                EphemeralScope::Organisation {
                    organisation_id: first.organisation_id
                }
            )
            .unwrap()
            .count,
            0
        );
    }
}

struct Counted<'a> {
    rows: &'a MemoryTransaction,
    object_rows: Cell<usize>,
    change_rows: Cell<usize>,
}

impl Reader for Counted<'_> {
    fn get(&self, key: &RecordKey) -> StorageResult<Option<Record>> {
        self.rows.get(key)
    }
    fn objects(
        &self,
        collection: Collection,
        after: Option<Uuid>,
        limit: usize,
    ) -> StorageResult<Vec<(Object, Record)>> {
        let rows = self.rows.objects(collection, after, limit)?;
        self.object_rows.set(self.object_rows.get() + rows.len());
        Ok(rows)
    }
    fn change_bounds(&self) -> StorageResult<(Cursor, Cursor)> {
        self.rows.change_bounds()
    }
    fn change_rows(&self, after: Cursor, limit: usize) -> StorageResult<Vec<ChangeRecord>> {
        let rows = self.rows.change_rows(after, limit)?;
        self.change_rows.set(self.change_rows.get() + rows.len());
        Ok(rows)
    }
}

impl Transaction for Counted<'_> {
    fn put(&mut self, _: RecordKey, _: Record) -> StorageResult<()> {
        panic!("unexpected row write in a read-only transaction")
    }

    fn append_change(&mut self, _: Subject, _: Change) -> StorageResult<()> {
        panic!("unexpected change in a read-only transaction")
    }
}

#[test]
fn permanent_project_list_and_watch_are_bounded_at_scale() {
    // Checking the whole state after each of 10,000 creates is quadratic;
    // the state is checked once after the last create instead.
    skip_ephemeral_invariants();
    let (mut tx, _) = fixture();
    let mut last = None;
    for member in 5..55 {
        let (owner, account) = put_person(&mut tx, member, false);
        for child in 0..20u128 {
            let number = u128::from(member) * 20 + child;
            let project = ProjectScope {
                organisation_id: id(100_000 + number),
                project_id: id(number),
            };
            put_tenant(
                &mut tx,
                project,
                &[(account, OrganisationRole::Owner, ProjectRole::Owner)],
            );
            for i in 0..10u64 {
                let object = object(project, PermanentKind::Vm, u128::from(i + 1));
                resource_reply(run(
                    &mut tx,
                    command(
                        owner,
                        (child as u64 * 10) + i + 1,
                        None,
                        create(
                            object,
                            spec(PermanentKind::Vm, 10),
                            PermanentManager::Direct,
                        ),
                    ),
                ));
            }
            last = Some((owner, project));
        }
    }
    let (owner, project) = last.unwrap();
    assert_invariants(&tx, &"the last create");
    let reader = Counted {
        rows: &tx,
        object_rows: Cell::new(0),
        change_rows: Cell::new(0),
    };
    let started = std::time::Instant::now();
    let collection = Collection::Permanent {
        project,
        resource_kind: PermanentKind::Vm,
    };
    let View::Page(page) = read_as(
        &reader,
        owner,
        QueryKind::List {
            collection,
            after: None,
            limit: 6,
        },
    )
    .unwrap() else {
        unreachable!()
    };
    let list_time = started.elapsed();
    assert_eq!(page.items.len(), 6);
    assert_eq!(reader.object_rows.get(), 10);
    let (watch, grant) = page.watch.unwrap();
    let (floor, _) = reader.change_bounds().unwrap();
    let started = std::time::Instant::now();
    let batch = scan_changes(
        &reader,
        Scope {
            actor: owner,
            at: 0,
            watch,
            grant,
            limit: 20,
        },
        floor,
    )
    .unwrap()
    .unwrap();
    let watch_time = started.elapsed();
    assert_eq!(batch.records.len(), 10);
    assert!(reader.change_rows.get() <= 4096);
    assert!(batch.records.iter().all(|record| matches!(record.subject, Subject::Object(object) if object.collection == collection)));
    eprintln!("10,000 permanent resources across 1,000 projects: {list_time:?} list / {} rows, {watch_time:?} watch / {} retained rows",
        reader.object_rows.get(), reader.change_rows.get());
}

#[test]
fn permanent_and_ephemeral_compete_for_the_same_held_quota() {
    let (mut tx, operator, owner, project) = fixture_with_project();
    let mut ceiling = EphemeralPolicy::default();
    ceiling.held.count = 1;
    assert!(matches!(
        run(
            &mut tx,
            command(
                operator,
                1,
                None,
                Mutation::SetEphemeralCeiling {
                    organisation_id: project.organisation_id,
                    policy: ceiling,
                }
            )
        ),
        Applied::EphemeralPolicyChanged { .. }
    ));
    let site = object(project, PermanentKind::Route, 992);
    let route = spec(PermanentKind::Route, 0);
    resource_reply(run(
        &mut tx,
        command(
            owner,
            2,
            None,
            create(site, route.clone(), PermanentManager::Direct),
        ),
    ));
    assert_eq!(
        run(
            &mut tx,
            command(
                owner,
                3,
                Some(1),
                Mutation::Delete {
                    object: project_object(project)
                }
            )
        ),
        Applied::Rejected(ErrorCode::ParentNotEmpty)
    );
    let waiting = run(
        &mut tx,
        command(
            owner,
            4,
            None,
            Mutation::SubmitEphemeral {
                project,
                request_id: id(993),
                spec: EphemeralSpec {
                    kind: EphemeralKind::LinuxSandbox,
                    image: "fixture:1".into(),
                    image_source: ImageSource::Installation,
                    architecture: "aarch64".into(),
                    workload_kind: WorkloadKind::General,
                    resources: amounts([25, 0, 0, 0]),
                    duration_seconds: 50,
                    access: BTreeSet::new(),
                    priority: 1,
                    preemptible: false,
                    queue_deadline: 500,
                },
            },
        ),
    );
    assert!(
        matches!(waiting, Applied::Resource(Resource::Ephemeral(value)) if value.state == EphemeralState::Waiting)
    );
    let peek = |tx: &MemoryTransaction| {
        read_as(tx, Actor::Node(CONTROL), QueryKind::PlanEphemeralAdmission).unwrap()
    };
    assert_eq!(peek(&tx), View::EphemeralAdmission(None));
    resource_reply(run(
        &mut tx,
        command(
            owner,
            5,
            Some(1),
            Mutation::DeletePermanent { object: site },
        ),
    ));
    assert_eq!(peek(&tx), View::EphemeralAdmission(None));
    assert_eq!(
        run(
            &mut tx,
            command(
                Actor::Node(CONTROL),
                6,
                None,
                Mutation::ConfirmPermanentRemoval { object: site }
            )
        ),
        Applied::Empty
    );
    let View::EphemeralAdmission(Some(expected)) = peek(&tx) else {
        panic!("slot was not returned")
    };
    assert!(matches!(
        run(
            &mut tx,
            command(
                Actor::Node(CONTROL),
                7,
                None,
                Mutation::AdmitEphemeral {
                    expected,
                    lease_id: id(994)
                }
            )
        ),
        Applied::Resource(Resource::Ephemeral(_))
    ));
    assert_eq!(
        run(
            &mut tx,
            command(
                owner,
                8,
                None,
                create(
                    object(project, PermanentKind::Route, 995),
                    route,
                    PermanentManager::Direct
                )
            )
        ),
        Applied::Rejected(ErrorCode::PermanentQuota)
    );
}

#[test]
fn independent_permanent_writes_have_the_same_state_when_permuted() {
    let (base, _, owner, project) = fixture_with_project();
    let templates = [
        PermanentKind::Vm,
        PermanentKind::Service,
        PermanentKind::Route,
    ]
    .map(|kind| spec(kind, 25));
    let run_order = |order: [usize; 3]| {
        let mut tx = base.clone();
        let mut replies = BTreeMap::new();
        for index in order {
            let resource = &templates[index];
            let object = object(project, resource.kind(), 20 + index as u128);
            let create = command(
                owner,
                1 + index as u64,
                None,
                create(object, resource.clone(), PermanentManager::Direct),
            );
            let out = resource_reply(run(&mut tx, create.clone()));
            assert_eq!(resource_reply(run(&mut tx, create)), out);
            replies.insert(object, out);
        }
        let usage = permanent::usage(&tx, EphemeralScope::Project { project }).unwrap();
        (replies, usage)
    };
    assert_eq!(run_order([0, 1, 2]), run_order([2, 0, 1]));
}

#[test]
fn permanent_invariant_check_detects_drifted_copies_and_orphans() {
    let (base, _, owner, project) = fixture_with_project();
    let object = object(project, PermanentKind::Vm, 30);
    let mut tx = base.clone();
    let created = resource_reply(run(
        &mut tx,
        command(
            owner,
            1,
            None,
            create(
                object,
                spec(PermanentKind::Vm, 25),
                PermanentManager::Direct,
            ),
        ),
    ));
    assert_eq!(permanent::check_invariants(&tx), Ok(()));
    let broken = |change: &dyn Fn(&mut MemoryTransaction)| {
        let mut copy = tx.clone();
        change(&mut copy);
        permanent::check_invariants(&copy).unwrap_err()
    };
    // The quota total no longer matches the intent it charges.
    broken(&|tx| {
        tx.put(
            RecordKey::PermanentUsage(EphemeralScope::Project { project }),
            Record::Pruned,
        )
        .unwrap();
    });
    // The canonical record moved on without its live-list copy.
    broken(&|tx| {
        let mut changed = created.clone();
        changed.version += 1;
        tx.put(
            RecordKey::Subject(Subject::Object(object)),
            Record::Resource(Resource::Permanent(Box::new(changed))),
        )
        .unwrap();
    });
    // A permit for a slot the resource does not have.
    broken(&|tx| {
        tx.put(
            RecordKey::PermanentPermit(object, 1),
            Record::PermanentPermit(ReportPermit {
                id: 1,
                reservation_revision: None,
                node: HOST,
                generation: 1,
                protection: PermanentProtection::Local,
            }),
        )
        .unwrap();
        tx.put(
            RecordKey::PermanentPermitSequence,
            Record::ExecutionRevision(1),
        )
        .unwrap();
    });
    // An execution fence naming no current permit.
    broken(&|tx| {
        tx.put(
            RecordKey::PermanentExecutionFence(9),
            Record::ExecutionRevision(9),
        )
        .unwrap();
    });
    // An assignment without the revision it was placed at.
    broken(&|tx| {
        tx.put(
            RecordKey::AssignmentNode(permanent_assignment(object, 0)),
            Record::AssignmentNode(HOST.node_id),
        )
        .unwrap();
    });
}

#[test]
fn generated_host_report_sequences_reject_stale_versions_without_changes() {
    for seed in permanent_seeds([481, 482, 483]) {
        eprintln!("permanent observation seed {seed}");
        let mut rng = Rng(seed);
        let (mut tx, _, owner, project) = fixture_with_project();
        let mut host = fixture_node(&tx, HOST);
        host.cluster.roles.host.insert(HostRole::Ingress);
        put_node(&mut tx, host);
        let object = object(project, PermanentKind::Route, 700);
        let mut current = resource_reply(run(
            &mut tx,
            command(
                owner,
                1,
                None,
                create(
                    object,
                    spec(PermanentKind::Route, 0),
                    PermanentManager::Direct,
                ),
            ),
        ));
        assert_eq!(
            run(
                &mut tx,
                command(
                    Actor::Node(CONTROL),
                    2,
                    None,
                    Mutation::PermitPermanentReport {
                        object,
                        replica: 0,
                        generation: 1,
                        node: HOST,
                    }
                )
            ),
            Applied::PermanentPermit(ReportPermit {
                id: 1,
                node: HOST,
                generation: 1,
                reservation_revision: None,
                protection: PermanentProtection::Local
            })
        );
        let mut last_sequence = 0;
        for index in 3..35 {
            let sequence = 1 + rng.next(32);
            let generation = 1 + rng.next(2);
            let report = ReplicaReport {
                permit_id: 1,
                replica: 0,
                generation,
                sequence,
                state: [
                    ReplicaState::Ready,
                    ReplicaState::NotReady,
                    ReplicaState::Uncertain,
                ][rng.next(3) as usize],
                exits: 0,
                restarts: 0,
                stop_evidence: None,
            };
            let at = tx.change_bounds().unwrap();
            let command = command(
                Actor::Node(HOST),
                index,
                None,
                Mutation::ReportPermanent {
                    object,
                    report: report.clone(),
                },
            );
            let outcome = run(&mut tx, command.clone());
            assert_eq!(run(&mut tx, command), outcome);
            if generation == current.generation && sequence > last_sequence {
                let next = resource_reply(outcome);
                assert!(next.version > current.version);
                assert_eq!(next.observed[0], report);
                last_sequence = sequence;
                current = next;
            } else {
                assert_eq!(outcome, Applied::Rejected(ErrorCode::PermanentReportStale));
                assert_eq!(tx.change_bounds().unwrap(), at);
                assert_eq!(
                    read_resource(&tx, owner, object),
                    Ok(View::Resource(Resource::Permanent(Box::new(
                        current.clone()
                    ))))
                );
            }
        }
        assert!(last_sequence > 0);
    }
}

#[test]
fn permanent_macos_guest_uses_the_same_mac_only_two_guest_limit() {
    let (mut tx, _, owner, project) = fixture_with_project();
    let mut host = fixture_node(&tx, HOST);
    let mut macos = spec(PermanentKind::Vm, 1);
    let PermanentConfig::Vm(vm) = &mut macos.workload else {
        unreachable!()
    };
    vm.boot = VmBoot::Macos {
        image: ImageRef { id: id(990) },
    };
    assert_eq!(macos.validate(), Ok(()));
    let request = macos.placement_for(project, &host).unwrap();
    let decision = |host: &Node, ledger: &CapacityLedger| {
        place(PlacementSnapshot {
            request: &request,
            nodes: &[PlacementNode { node: host, ledger }],
            assignment_reserved: false,
        })
    };
    assert!(matches!(
        decision(&host, &CapacityLedger::default()),
        PlacementDecision::Blocked {
            reason: ErrorCode::PlatformMismatch,
            ..
        }
    ));
    host.inventory.platform = HostPlatform::Macos;
    put_node(&mut tx, host.clone());
    for i in [1u64, 3] {
        let object = object(project, PermanentKind::Vm, u128::from(i + 1990));
        resource_reply(run(
            &mut tx,
            command(
                owner,
                i,
                None,
                create(object, macos.clone(), PermanentManager::Direct),
            ),
        ));
        assign(&mut tx, object, &macos, project, i + 1);
    }
    let ledger = mutation::node_ledger(&tx, HOST.node_id).unwrap();
    assert!(matches!(
        decision(&host, &ledger),
        PlacementDecision::Blocked {
            reason: ErrorCode::MacosGuestLimit,
            ..
        }
    ));
}

fn permit(
    tx: &mut MemoryTransaction,
    object: Object,
    node: NodeActor,
    replica: u16,
    generation: u64,
    op: u64,
) -> ReportPermit {
    let Applied::PermanentPermit(permit) = run(
        tx,
        command(
            Actor::Node(CONTROL),
            op,
            None,
            Mutation::PermitPermanentReport {
                object,
                node,
                replica,
                generation,
            },
        ),
    ) else {
        panic!("permit refused");
    };
    permit
}

fn observe(
    tx: &mut MemoryTransaction,
    object: Object,
    permit: ReportPermit,
    replica: u16,
    sequence: u64,
    state: ReplicaState,
    op: u64,
) -> Applied {
    let result = run(
        tx,
        command(
            Actor::Node(permit.node),
            op,
            None,
            Mutation::ReportPermanent {
                object,
                report: ReplicaReport {
                    permit_id: permit.id,
                    replica,
                    sequence,
                    generation: permit.generation,
                    state,
                    exits: 0,
                    restarts: 0,
                    stop_evidence: (state == ReplicaState::Stopped)
                        .then_some(StopEvidence::AbsenceConfirmed),
                },
            },
        ),
    );
    expand(tx, object, result)
}

/// A stop report replies with a fixed-size outcome. Expand it to the stored
/// resource, at exactly the recorded version, so a test can read its state.
fn expand(tx: &MemoryTransaction, object: Object, result: Applied) -> Applied {
    let Applied::Recorded { version } = result else {
        return result;
    };
    let value = stored(tx, object);
    assert_eq!(value.version, version, "recorded version");
    Applied::Resource(Resource::Permanent(Box::new(value)))
}

fn route_hosts(tx: &mut MemoryTransaction) {
    for actor in [HOST, SECOND] {
        let mut node = fixture_node(tx, actor);
        node.cluster.roles.host.insert(HostRole::Ingress);
        put_node(tx, node);
    }
}

fn patch_spec(object: Object, patch: serde_json::Value) -> Mutation {
    Mutation::EditPermanent {
        object,
        patch,
        manager: PermanentManager::Direct,
    }
}

#[test]
fn execution_evidence_does_not_transfer_between_permits() {
    let (mut tx, _, owner, project) = fixture_with_project();
    route_hosts(&mut tx);
    let route = object(project, PermanentKind::Route, 1000);
    run(
        &mut tx,
        command(
            owner,
            1,
            None,
            create(
                route,
                spec(PermanentKind::Route, 0),
                PermanentManager::Direct,
            ),
        ),
    );
    let first = permit(&mut tx, route, HOST, 0, 1, 2);
    let copied = ReportPermit {
        node: SECOND,
        ..first
    };
    assert_eq!(
        observe(&mut tx, route, copied, 0, 21, ReplicaState::Stopped, 101),
        Applied::Rejected(ErrorCode::PermanentReportAuthority)
    );
    resource_reply(observe(
        &mut tx,
        route,
        first,
        0,
        20,
        ReplicaState::Stopped,
        3,
    ));
    let second = permit(&mut tx, route, SECOND, 0, 1, 4);
    assert_ne!(first.id, second.id);
    let View::Resource(Resource::Permanent(replaced)) = read_resource(&tx, owner, route).unwrap()
    else {
        unreachable!()
    };
    assert!(replaced.observed.is_empty());
    let deleting = resource_reply(run(
        &mut tx,
        command(
            owner,
            5,
            Some(replaced.version),
            Mutation::DeletePermanent { object: route },
        ),
    ));
    assert_eq!(deleting.state, PermanentState::Deleting);
    let confirm = |tx: &mut MemoryTransaction, op| {
        run(
            tx,
            command(
                Actor::Node(CONTROL),
                op,
                None,
                Mutation::ConfirmPermanentRemoval { object: route },
            ),
        )
    };
    assert_eq!(
        confirm(&mut tx, 6),
        Applied::Rejected(ErrorCode::PermanentBusy)
    );
    assert_eq!(
        observe(&mut tx, route, first, 0, 21, ReplicaState::Stopped, 7),
        Applied::Rejected(ErrorCode::PermanentReportAuthority)
    );
    resource_reply(observe(
        &mut tx,
        route,
        second,
        0,
        1,
        ReplicaState::Stopped,
        8,
    ));
    assert_eq!(confirm(&mut tx, 9), Applied::Empty);
}

#[test]
fn retiring_permit_cannot_observe_a_new_generation() {
    let (mut tx, _, owner, project) = fixture_with_project();
    route_hosts(&mut tx);
    let route = object(project, PermanentKind::Route, 1001);
    run(
        &mut tx,
        command(
            owner,
            1,
            None,
            create(
                route,
                spec(PermanentKind::Route, 0),
                PermanentManager::Direct,
            ),
        ),
    );
    let grant = permit(&mut tx, route, HOST, 0, 1, 2);
    run(
        &mut tx,
        command(
            owner,
            3,
            Some(1),
            patch_spec(route, serde_json::json!({"name":"renamed"})),
        ),
    );
    let forged = ReportPermit {
        generation: 2,
        ..grant
    };
    assert_eq!(
        observe(&mut tx, route, forged, 0, 1, ReplicaState::Stopped, 4),
        Applied::Rejected(ErrorCode::PermanentReportStale)
    );
    resource_reply(observe(
        &mut tx,
        route,
        grant,
        0,
        1,
        ReplicaState::Stopped,
        5,
    ));
    assert_eq!(
        observe(&mut tx, route, forged, 0, 2, ReplicaState::Ready, 6),
        Applied::Rejected(ErrorCode::PermanentReportStale)
    );
    let new = permit(&mut tx, route, HOST, 0, 2, 7);
    resource_reply(observe(&mut tx, route, new, 0, 1, ReplicaState::Ready, 8));
}

#[test]
fn node_removal_and_incarnation_changes_are_not_fence_evidence() {
    let (mut tx, operator, owner, project) = fixture_with_project();
    route_hosts(&mut tx);
    let route = object(project, PermanentKind::Route, 1002);
    run(
        &mut tx,
        command(
            owner,
            1,
            None,
            create(
                route,
                spec(PermanentKind::Route, 0),
                PermanentManager::Direct,
            ),
        ),
    );
    let old = permit(&mut tx, route, HOST, 0, 1, 2);
    let work = track_run(&mut tx, route, old, 9);
    assert_eq!(
        run(
            &mut tx,
            command(
                operator,
                3,
                Some(1),
                Mutation::RemoveNode {
                    node: HOST,
                    force: false
                }
            )
        ),
        Applied::Empty
    );
    run(
        &mut tx,
        command(
            owner,
            4,
            Some(1),
            Mutation::DeletePermanent { object: route },
        ),
    );
    let confirm = |tx: &mut MemoryTransaction, op| {
        run(
            tx,
            command(
                Actor::Node(CONTROL),
                op,
                None,
                Mutation::ConfirmPermanentRemoval { object: route },
            ),
        )
    };
    assert_eq!(
        confirm(&mut tx, 5),
        Applied::Rejected(ErrorCode::PermanentBusy)
    );
    let mut host = fixture_node(&tx, HOST);
    host.cluster.incarnation += 1;
    host.cluster.state = NodeState::Active;
    put_node(&mut tx, host);
    assert_eq!(
        run(
            &mut tx,
            command(
                Actor::Node(HOST),
                10,
                None,
                Mutation::UpdatePermanentRun {
                    work,
                    update: PermanentRunUpdate::Cleaned,
                },
            ),
        ),
        Applied::Rejected(ErrorCode::StaleIncarnation)
    );
    assert_eq!(
        confirm(&mut tx, 6),
        Applied::Rejected(ErrorCode::PermanentBusy)
    );
    assert_eq!(
        run(
            &mut tx,
            command(
                Actor::Node(CONTROL),
                7,
                None,
                Mutation::FencePermanentExecution {
                    object: route,
                    replica: 0,
                    permit_id: old.id
                }
            )
        ),
        Applied::Empty
    );
    assert_eq!(confirm(&mut tx, 8), Applied::Empty);
    assert_run_pruned(&tx, work);
}

fn track_run(
    tx: &mut MemoryTransaction,
    object: Object,
    permit: ReportPermit,
    seq: u64,
) -> PermanentWork {
    let work = PermanentWork {
        object,
        replica: 0,
        permit,
    };
    assert_eq!(
        run(
            tx,
            command(
                Actor::Node(permit.node),
                seq,
                None,
                Mutation::UpdatePermanentRun {
                    work,
                    update: PermanentRunUpdate::Track { retiring: false },
                },
            ),
        ),
        Applied::Empty
    );
    work
}

fn assert_run_pruned(tx: &MemoryTransaction, work: PermanentWork) {
    assert_eq!(
        tx.get(&RecordKey::PermanentRuns(work.object)).unwrap(),
        None
    );
    let collection = Collection::PermanentRuns { node: work.node() };
    assert_eq!(
        tx.get(&RecordKey::Subject(Subject::Object(obj(
            collection,
            id(u128::from(work.permit.id)),
        ))))
        .unwrap(),
        None
    );
}

fn detached_cleanup_run(
    tx: &mut MemoryTransaction,
    owner: Actor,
    route: Object,
    node: NodeActor,
    seq: u64,
) -> PermanentWork {
    resource_reply(run(
        tx,
        command(
            owner,
            seq,
            None,
            create(
                route,
                spec(PermanentKind::Route, 0),
                PermanentManager::Direct,
            ),
        ),
    ));
    let grant = permit(tx, route, node, 0, 1, seq + 1);
    let work = track_run(tx, route, grant, seq + 2);
    assert_eq!(
        run(
            tx,
            command(
                Actor::Node(CONTROL),
                seq + 3,
                None,
                Mutation::FencePermanentExecution {
                    object: route,
                    replica: 0,
                    permit_id: grant.id,
                },
            ),
        ),
        Applied::Empty
    );
    resource_reply(run(
        tx,
        command(
            owner,
            seq + 4,
            Some(1),
            Mutation::DeletePermanent { object: route },
        ),
    ));
    assert_eq!(
        run(
            tx,
            command(
                Actor::Node(CONTROL),
                seq + 5,
                None,
                Mutation::ConfirmPermanentRemoval { object: route },
            ),
        ),
        Applied::Empty
    );
    assert!(matches!(
        read_as(
            tx,
            Actor::Node(node),
            QueryKind::PermanentCleanupRun { work }
        ),
        Ok(View::PermanentCleanupRun { .. })
    ));
    work
}

#[test]
fn node_removal_clears_only_its_detached_cleanup_runs() {
    let (mut tx, operator, owner, project) = fixture_with_project();
    route_hosts(&mut tx);
    let work = detached_cleanup_run(
        &mut tx,
        owner,
        object(project, PermanentKind::Route, 1002),
        HOST,
        1,
    );
    let other = detached_cleanup_run(
        &mut tx,
        owner,
        object(project, PermanentKind::Route, 1003),
        SECOND,
        10,
    );
    let version = fixture_node(&tx, HOST).version;
    assert_eq!(
        run(
            &mut tx,
            command(
                operator,
                20,
                Some(version),
                Mutation::RemoveNode {
                    node: HOST,
                    force: false
                }
            ),
        ),
        Applied::Empty
    );
    assert_run_pruned(&tx, work);
    assert!(matches!(
        read_as(
            &tx,
            Actor::Node(SECOND),
            QueryKind::PermanentCleanupRun { work: other }
        ),
        Ok(View::PermanentCleanupRun { .. })
    ));
}

#[test]
fn node_reenrolment_clears_previous_incarnation_cleanup_runs() {
    let (mut tx, _, owner, project) = fixture_with_project();
    route_hosts(&mut tx);
    let work = detached_cleanup_run(
        &mut tx,
        owner,
        object(project, PermanentKind::Route, 1002),
        HOST,
        1,
    );
    // Reproduce a removal recorded before removal pruned this index.
    let mut node = fixture_node(&tx, HOST);
    node.cluster.state = NodeState::Removed;
    put_node(&mut tx, node);
    let actor = token(&mut tx, 40, JoinTokenState::Available, 1000);
    assert!(matches!(
        run(&mut tx, command(actor, 10, None, join_claim(HOST.node_id, "new-host-key"))),
        Applied::Resource(Resource::Node(node)) if node.cluster.incarnation == HOST.incarnation + 1
    ));
    assert_run_pruned(&tx, work);
}

#[test]
fn removed_node_run_can_be_pruned_after_stop_proof() {
    let (mut tx, operator, owner, project) = fixture_with_project();
    route_hosts(&mut tx);
    let route = object(project, PermanentKind::Route, 1002);
    resource_reply(run(
        &mut tx,
        command(
            owner,
            1,
            None,
            create(
                route,
                spec(PermanentKind::Route, 0),
                PermanentManager::Direct,
            ),
        ),
    ));
    let grant = permit(&mut tx, route, HOST, 0, 1, 2);
    let work = track_run(&mut tx, route, grant, 3);
    resource_reply(observe(
        &mut tx,
        route,
        grant,
        0,
        1,
        ReplicaState::Stopped,
        4,
    ));
    let version = stored(&tx, route).version;
    resource_reply(run(
        &mut tx,
        command(
            owner,
            5,
            Some(version),
            Mutation::DeletePermanent { object: route },
        ),
    ));
    let confirm = |tx: &mut MemoryTransaction, seq| {
        run(
            tx,
            command(
                Actor::Node(CONTROL),
                seq,
                None,
                Mutation::ConfirmPermanentRemoval { object: route },
            ),
        )
    };
    // Stop proof alone does not clear a run on a current, unfenced node.
    assert_eq!(
        confirm(&mut tx, 6),
        Applied::Rejected(ErrorCode::PermanentBusy)
    );
    let version = fixture_node(&tx, HOST).version;
    assert_eq!(
        run(
            &mut tx,
            command(
                operator,
                7,
                Some(version),
                Mutation::RemoveNode {
                    node: HOST,
                    force: false
                }
            ),
        ),
        Applied::Empty
    );
    assert_eq!(confirm(&mut tx, 8), Applied::Empty);
    assert_run_pruned(&tx, work);
}

#[test]
fn routine_observations_leave_receipts_for_stop_and_release_needs_unassign() {
    let (mut tx, _, owner, project) = fixture_with_project();
    let vm = object(project, PermanentKind::Vm, 1003);
    let spec = spec(PermanentKind::Vm, 10);
    run(
        &mut tx,
        command(
            owner,
            1,
            None,
            create(vm, spec.clone(), PermanentManager::Direct),
        ),
    );
    let workload_id = assign(&mut tx, vm, &spec, project, 2);
    let grant = permit(&mut tx, vm, HOST, 0, 1, 3);
    for seq in 1..=256 {
        resource_reply(observe(
            &mut tx,
            vm,
            grant,
            0,
            seq,
            ReplicaState::Ready,
            seq + 3,
        ));
    }
    // Saturate every metered node budget.
    for node in [HOST, CONTROL] {
        for budget in [
            ReceiptBudget::Ordinary(ReceiptPrincipal::Node(node)),
            ReceiptBudget::Scheduler(node),
            ReceiptBudget::Observation(node),
        ] {
            fill_budget(&mut tx, budget, AT + 260);
        }
    }
    assert_eq!(
        observe(&mut tx, vm, grant, 0, 257, ReplicaState::Ready, 269),
        Applied::Rejected(ErrorCode::ReceiptQuotaExceeded)
    );
    resource_reply(observe(
        &mut tx,
        vm,
        grant,
        0,
        257,
        ReplicaState::Stopped,
        260,
    ));
    run(
        &mut tx,
        command(
            owner,
            261,
            Some(258),
            Mutation::DeletePermanent { object: vm },
        ),
    );
    assert_eq!(
        run(
            &mut tx,
            command(
                Actor::Node(CONTROL),
                270,
                None,
                Mutation::FencePermanentExecution {
                    object: vm,
                    replica: 0,
                    permit_id: grant.id,
                },
            ),
        ),
        Applied::Empty
    );
    let confirm = |tx: &mut MemoryTransaction, op| {
        run(
            tx,
            command(
                Actor::Node(CONTROL),
                op,
                None,
                Mutation::ConfirmPermanentRemoval { object: vm },
            ),
        )
    };
    assert_eq!(
        confirm(&mut tx, 262),
        Applied::Rejected(ErrorCode::PermanentBusy)
    );
    run(
        &mut tx,
        command(
            Actor::Node(CONTROL),
            263,
            None,
            Mutation::Unassign {
                node: HOST,
                expected_revision: 2,
                workload_id,
            },
        ),
    );
    assert_eq!(maintenance::quota(ReceiptBudget::Terminal(CONTROL)), None);
    assert_eq!(confirm(&mut tx, 264), Applied::Empty);
}

#[test]
fn tenancy_cannot_share_a_node_that_runs_direct_containers() {
    let (mut tx, operator, owner, project) = fixture_with_project();
    let mut host = fixture_node(&tx, HOST);
    host.cluster.roles.host.insert(HostRole::Container);
    host.cluster.tenancy = NodeTenancy::Dedicated {
        organisation_id: project.organisation_id,
    };
    put_node(&mut tx, host.clone());
    let other = ProjectScope {
        organisation_id: id(140),
        project_id: id(141),
    };
    put_tenant(&mut tx, other, &[]);
    let service = object(project, PermanentKind::Service, 1004);
    let spec = spec(PermanentKind::Service, 10);
    run(
        &mut tx,
        command(
            owner,
            1,
            None,
            create(service, spec.clone(), PermanentManager::Direct),
        ),
    );
    let workload_id = assign(&mut tx, service, &spec, project, 2);
    let grant = permit(&mut tx, service, HOST, 0, 1, 3);
    let configure = |tx: &mut MemoryTransaction, op, tenancy| {
        let version = fixture_node(tx, HOST).version;
        run(
            tx,
            command(
                operator,
                op,
                Some(version),
                Mutation::ConfigureNode {
                    node: HOST,
                    name: None,
                    roles: None,
                    budgets: None,
                    tenancy: Some(tenancy),
                },
            ),
        )
    };
    // A4: the service's containers run outside any VM, so sharing the node
    // would put another organisation beside them. The operator drains first.
    assert_eq!(
        configure(&mut tx, 4, NodeTenancy::Shared),
        Applied::Rejected(ErrorCode::NodeHasDirectReservations)
    );
    // Handing the node to another organisation is refused too.
    assert_eq!(
        configure(
            &mut tx,
            5,
            NodeTenancy::Dedicated {
                organisation_id: other.organisation_id,
            },
        ),
        Applied::Rejected(ErrorCode::NodeHasReservations)
    );
    assert_eq!(
        fixture_node(&tx, HOST).cluster.tenancy,
        host.cluster.tenancy
    );
    // The permit keeps reporting from its still dedicated node.
    resource_reply(observe(
        &mut tx,
        service,
        grant,
        0,
        1,
        ReplicaState::Starting,
        6,
    ));
    // No placement puts a direct container on a shared node either.
    let mut second = fixture_node(&tx, SECOND);
    second.cluster.roles.host.insert(HostRole::Container);
    put_node(&mut tx, second.clone());
    let mut direct = spec.placement_for(project, &host).unwrap();
    direct.required_node = Some(SECOND.node_id);
    assert_eq!(direct.workload_kind, WorkloadKind::General);
    let second_revision = mutation::node_ledger(&tx, SECOND.node_id).unwrap().revision;
    assert_eq!(
        run(
            &mut tx,
            command(
                Actor::Node(CONTROL),
                7,
                None,
                Mutation::Assign {
                    node: SECOND,
                    expected_revision: second_revision,
                    workload_id: id(1_005),
                    request: direct,
                    slot: None,
                },
            ),
        ),
        Applied::Rejected(ErrorCode::NodeTenancyMismatch)
    );
    // A shared node holding a direct reservation breaks the state invariant.
    let mut bypass = tx.clone();
    let mut shared = host.clone();
    shared.cluster.tenancy = NodeTenancy::Shared;
    put_node(&mut bypass, shared);
    assert!(crate::apply::permanent::check_invariants(&bypass)
        .unwrap_err()
        .contains("holds direct reservation"));
    // Once the replica has stopped and its reservation is gone, the node
    // can be shared.
    resource_reply(observe(
        &mut tx,
        service,
        grant,
        0,
        2,
        ReplicaState::Stopped,
        8,
    ));
    let host_revision = mutation::node_ledger(&tx, HOST.node_id).unwrap().revision;
    run(
        &mut tx,
        command(
            Actor::Node(CONTROL),
            9,
            None,
            Mutation::Unassign {
                node: HOST,
                expected_revision: host_revision,
                workload_id,
            },
        ),
    );
    assert!(matches!(
        configure(&mut tx, 10, NodeTenancy::Shared),
        Applied::Resource(Resource::Node(_))
    ));
}

#[test]
fn permit_pins_its_compute_reservation_and_not_a_reused_one() {
    let (mut tx, _, owner, project) = fixture_with_project();
    let mut host = fixture_node(&tx, HOST);
    host.cluster.roles.host.insert(HostRole::Container);
    host.cluster.tenancy = NodeTenancy::Dedicated {
        organisation_id: project.organisation_id,
    };
    put_node(&mut tx, host.clone());
    let service = object(project, PermanentKind::Service, 1004);
    let spec = spec(PermanentKind::Service, 10);
    run(
        &mut tx,
        command(
            owner,
            1,
            None,
            create(service, spec.clone(), PermanentManager::Direct),
        ),
    );
    let workload_id = assign(&mut tx, service, &spec, project, 2);
    let grant = permit(&mut tx, service, HOST, 0, 1, 3);
    resource_reply(observe(
        &mut tx,
        service,
        grant,
        0,
        1,
        ReplicaState::Starting,
        4,
    ));
    run(
        &mut tx,
        command(
            Actor::Node(CONTROL),
            5,
            None,
            Mutation::Unassign {
                node: HOST,
                expected_revision: 2,
                workload_id,
            },
        ),
    );
    assign(&mut tx, service, &spec, project, 6);
    assert_eq!(
        observe(&mut tx, service, grant, 0, 2, ReplicaState::Starting, 7),
        Applied::Rejected(ErrorCode::PermanentReportAuthority)
    );
}

#[test]
fn scale_checks_only_retired_slots_and_placement_changes_check_live_slots() {
    let (mut tx, _, owner, project) = fixture_with_project();
    let mut host = fixture_node(&tx, HOST);
    host.cluster.roles.host.insert(HostRole::Container);
    host.cluster.tenancy = NodeTenancy::Dedicated {
        organisation_id: project.organisation_id,
    };
    put_node(&mut tx, host);
    let service = object(project, PermanentKind::Service, 1005);
    let spec = spec(PermanentKind::Service, 10);
    run(
        &mut tx,
        command(
            owner,
            1,
            None,
            create(service, spec.clone(), PermanentManager::Direct),
        ),
    );
    assign(&mut tx, service, &spec, project, 2);
    let edit = |tx: &mut MemoryTransaction, op, version, config| {
        run(
            tx,
            command(
                owner,
                op,
                Some(version),
                patch_spec(service, serde_json::json!({"workload":{"config":config}})),
            ),
        )
    };
    assert_eq!(
        resource_reply(edit(&mut tx, 3, 1, serde_json::json!({"replicas":3})))
            .spec
            .replica_count(),
        3
    );
    assert_eq!(
        edit(&mut tx, 4, 2, serde_json::json!({"architecture":"x86_64"})),
        Applied::Rejected(ErrorCode::PermanentBusy)
    );
    assert_eq!(
        resource_reply(edit(&mut tx, 5, 2, serde_json::json!({"replicas":1})))
            .spec
            .replica_count(),
        1
    );
}

#[test]
fn overlimit_components_can_drain_and_new_resources_check_max_size() {
    let (mut tx, operator, owner, project) = fixture_with_project();
    let vm = object(project, PermanentKind::Vm, 1006);
    run(
        &mut tx,
        command(
            owner,
            1,
            None,
            create(vm, spec(PermanentKind::Vm, 100), PermanentManager::Direct),
        ),
    );
    let mut ceiling = EphemeralPolicy::default();
    ceiling.max_size.cpu_millicores = 50;
    run(
        &mut tx,
        command(
            operator,
            2,
            None,
            Mutation::SetEphemeralCeiling {
                organisation_id: project.organisation_id,
                policy: ceiling,
            },
        ),
    );
    resource_reply(run(
        &mut tx,
        command(
            owner,
            3,
            Some(1),
            patch_spec(vm, serde_json::json!({"name":"renamed"})),
        ),
    ));
    let resize = |cpu| {
        patch_spec(
            vm,
            serde_json::json!({"workload":{"config":{"resources":{"cpuMillicores":cpu}}}}),
        )
    };
    resource_reply(run(&mut tx, command(owner, 4, Some(2), resize(80))));
    assert_eq!(
        run(&mut tx, command(owner, 5, Some(3), resize(81))),
        Applied::Rejected(ErrorCode::PermanentQuota)
    );
    assert_eq!(
        run(
            &mut tx,
            command(
                owner,
                6,
                None,
                create(
                    object(project, PermanentKind::Vm, 1007),
                    spec(PermanentKind::Vm, 51),
                    PermanentManager::Direct
                )
            )
        ),
        Applied::Rejected(ErrorCode::PermanentQuota)
    );
}

#[test]
fn report_sequence_stays_within_the_wire_limit() {
    let (mut tx, _, owner, project) = fixture_with_project();
    route_hosts(&mut tx);
    let route = object(project, PermanentKind::Route, 1008);
    run(
        &mut tx,
        command(
            owner,
            1,
            None,
            create(
                route,
                spec(PermanentKind::Route, 0),
                PermanentManager::Direct,
            ),
        ),
    );
    let grant = permit(&mut tx, route, HOST, 0, 1, 2);
    resource_reply(observe(
        &mut tx,
        route,
        grant,
        0,
        MAX_API_INTEGER,
        ReplicaState::Ready,
        3,
    ));
    assert_eq!(
        observe(
            &mut tx,
            route,
            grant,
            0,
            MAX_API_INTEGER + 1,
            ReplicaState::Ready,
            4
        ),
        Applied::Rejected(ErrorCode::PermanentReportStale)
    );
}

fn permanent_seeds<const N: usize>(fixed: [u64; N]) -> Vec<u64> {
    match std::env::var("CANAVERAL_TEST_SEED") {
        Ok(seed) => vec![seed
            .parse::<u64>()
            .expect("CANAVERAL_TEST_SEED is a u64")
            .max(1)],
        Err(_) => fixed.into(),
    }
}

fn oracle(spec: &PermanentSpec) -> EphemeralCapacity {
    let (copies, groups) = match &spec.workload {
        PermanentConfig::Vm(vm) => (1, vec![vm.resources]),
        PermanentConfig::Service(service) => (
            u32::from(service.replicas),
            service
                .containers
                .iter()
                .map(|container| container.resources)
                .collect(),
        ),
        PermanentConfig::Route(_) => (1, Vec::new()),
    };
    let sum = |get: fn(&Resources) -> u64| groups.iter().map(get).sum::<u64>() * u64::from(copies);
    EphemeralCapacity {
        count: copies,
        resources: Resources {
            cpu_millicores: sum(|r| r.cpu_millicores),
            memory_bytes: sum(|r| r.memory_bytes),
            disk_bytes: sum(|r| r.disk_bytes),
            gpu_memory_bytes: sum(|r| r.gpu_memory_bytes),
        },
    }
}

#[test]
fn service_limits_and_duplicate_ports_are_pinned() {
    let mut value = spec(PermanentKind::Service, 25);
    for replicas in [0, 1, 17, 32, 33] {
        let PermanentConfig::Service(service) = &mut value.workload else {
            unreachable!()
        };
        service.replicas = replicas;
        let expected = if (1..=MAX_SERVICE_REPLICAS).contains(&replicas) {
            Ok(())
        } else {
            Err(ErrorCode::InvalidRequest)
        };
        assert_eq!(value.validate(), expected);
    }
    let PermanentConfig::Service(service) = &mut value.workload else {
        unreachable!()
    };
    service.replicas = 2;
    service.containers[0].ports = vec![ServicePort {
        name: "web".into(),
        port: 8080,
    }];
    service.containers[1].ports = vec![ServicePort {
        name: "worker".into(),
        port: 8080,
    }];
    assert_eq!(value.validate(), Err(ErrorCode::InvalidRequest));

    let mut value = spec(PermanentKind::Service, 25);
    for count in [MAX_SERVICE_CONTAINERS, MAX_SERVICE_CONTAINERS + 1] {
        let PermanentConfig::Service(service) = &mut value.workload else {
            unreachable!()
        };
        let template = service.containers[0].clone();
        service.containers = (0..count)
            .map(|index| ServiceContainer {
                name: format!("container-{index}"),
                ..template.clone()
            })
            .collect();
        assert_eq!(value.validate().is_ok(), count <= MAX_SERVICE_CONTAINERS);
    }
    let mut value = spec(PermanentKind::Service, 25);
    let defaulted: HealthCheck = serde_json::from_value(serde_json::json!({
        "port":"http", "intervalSeconds":10, "timeoutSeconds":2, "failureThreshold":3,
    }))
    .unwrap();
    assert_eq!(defaulted.success_threshold, 2);
    for threshold in [0, 1, 20, 21] {
        let PermanentConfig::Service(service) = &mut value.workload else {
            unreachable!()
        };
        service.containers[0].ports = vec![ServicePort {
            name: "http".into(),
            port: 8080,
        }];
        service.containers[0].health_check = Some(HealthCheck {
            port: "http".into(),
            interval_seconds: 10,
            timeout_seconds: 2,
            success_threshold: threshold,
            failure_threshold: threshold,
        });
        assert_eq!(value.validate().is_ok(), (1..=20).contains(&threshold));
    }
}

#[test]
fn mac_hypervisor_capability_is_required_for_isolated_service() {
    let (tx, _, _, project) = fixture_with_project();
    let mut host = fixture_node(&tx, HOST);
    host.inventory.platform = HostPlatform::Macos;
    host.inventory.memory_bytes = 512 << 20;
    host.cluster.budgets.permanent.memory_bytes = 256 << 20;
    host.cluster.roles.host.insert(HostRole::Container);
    let request = spec(PermanentKind::Service, 25)
        .placement_for(project, &host)
        .unwrap();
    let ledger = CapacityLedger::default();
    for capability in [None, Some(false), Some(true)] {
        host.inventory.virtualisation = Some(VirtualisationInventory {
            kvm: None,
            apple_virtualization: capability,
            nested: None,
            windows_uefi: None,
            windows_vtpm: None,
        });
        let result = place(PlacementSnapshot {
            request: &request,
            nodes: &[PlacementNode {
                node: &host,
                ledger: &ledger,
            }],
            assignment_reserved: false,
        });
        assert_eq!(
            matches!(result, PlacementDecision::Place { .. }),
            capability == Some(true)
        );
    }
}

#[test]
fn drift_allows_only_the_recorded_drifter_and_blocks_delete() {
    let (mut tx, _, owner, project) = fixture_with_project();
    let vm = object(project, PermanentKind::Vm, 1009);
    let stack = PermanentManager::Stack { id: id(91) };
    let other = PermanentManager::Stack { id: id(92) };
    run(
        &mut tx,
        command(
            owner,
            1,
            None,
            create(vm, spec(PermanentKind::Vm, 10), stack),
        ),
    );
    resource_reply(run(
        &mut tx,
        command(
            owner,
            2,
            Some(1),
            patch_spec(vm, serde_json::json!({"name":"drift"})),
        ),
    ));
    assert_eq!(
        run(
            &mut tx,
            command(
                owner,
                3,
                Some(2),
                Mutation::EditPermanent {
                    object: vm,
                    patch: serde_json::json!({"name":"third"}),
                    manager: other,
                }
            )
        ),
        Applied::Rejected(ErrorCode::PermanentManagementConflict)
    );
    assert_eq!(
        run(
            &mut tx,
            command(owner, 4, Some(2), Mutation::DeletePermanent { object: vm })
        ),
        Applied::Rejected(ErrorCode::PermanentManagementConflict)
    );
    resource_reply(run(
        &mut tx,
        command(
            owner,
            5,
            Some(2),
            patch_spec(vm, serde_json::json!({"name":"still-drifting"})),
        ),
    ));
    let direct = object(project, PermanentKind::Vm, 1011);
    resource_reply(run(
        &mut tx,
        command(
            owner,
            6,
            None,
            create(
                direct,
                spec(PermanentKind::Vm, 10),
                PermanentManager::Direct,
            ),
        ),
    ));
    let drifted = resource_reply(run(
        &mut tx,
        command(
            owner,
            7,
            Some(1),
            Mutation::EditPermanent {
                object: direct,
                patch: serde_json::json!({"name":"stack-edit"}),
                manager: stack,
            },
        ),
    ));
    assert_eq!(drifted.managed_by, PermanentManager::Direct);
    assert_eq!(
        run(
            &mut tx,
            command(
                owner,
                8,
                Some(2),
                Mutation::DeletePermanent { object: direct }
            )
        ),
        Applied::Rejected(ErrorCode::PermanentManagementConflict)
    );
}

#[test]
fn fenced_scale_down_clears_the_retired_replica_and_its_uncertainty() {
    let (mut tx, _, owner, project) = fixture_with_project();
    let mut host = fixture_node(&tx, HOST);
    host.cluster.roles.host.insert(HostRole::Container);
    host.cluster.tenancy = NodeTenancy::Dedicated {
        organisation_id: project.organisation_id,
    };
    put_node(&mut tx, host.clone());
    let service = object(project, PermanentKind::Service, 1010);
    let intent = spec(PermanentKind::Service, 10);
    run(
        &mut tx,
        command(
            owner,
            1,
            None,
            create(service, intent.clone(), PermanentManager::Direct),
        ),
    );
    run(
        &mut tx,
        command(
            Actor::Node(CONTROL),
            2,
            None,
            Mutation::Assign {
                node: HOST,
                expected_revision: 1,
                workload_id: permanent_assignment(service, 1),
                request: intent.placement_for(project, &host).unwrap(),
                slot: Some(PermanentSlot {
                    object: service,
                    replica: 1,
                    generation: 1,
                }),
            },
        ),
    );
    let grant = permit(&mut tx, service, HOST, 1, 1, 3);
    let uncertain = resource_reply(observe(
        &mut tx,
        service,
        grant,
        1,
        1,
        ReplicaState::Uncertain,
        4,
    ));
    let downscale = patch_spec(
        service,
        serde_json::json!({"workload":{"config":{"replicas":1}}}),
    );
    let pending = resource_reply(run(
        &mut tx,
        command(owner, 5, Some(uncertain.version), downscale),
    ));
    assert_eq!(pending.observed.len(), 1);
    let finish = Mutation::FinishServiceScaleDown {
        object: service,
        replica: 1,
    };
    assert_eq!(
        run(
            &mut tx,
            command(Actor::Node(CONTROL), 9, None, finish.clone())
        ),
        Applied::Rejected(ErrorCode::PermanentBusy)
    );
    run(
        &mut tx,
        command(
            Actor::Node(CONTROL),
            6,
            None,
            Mutation::SetPlacementHold {
                node: HOST,
                expected_revision: 2,
                hold: PlacementHold {
                    fenced: true,
                    draining: false,
                },
            },
        ),
    );
    run(
        &mut tx,
        command(
            Actor::Node(CONTROL),
            7,
            None,
            Mutation::SetPlacementHold {
                node: HOST,
                expected_revision: 3,
                hold: PlacementHold::default(),
            },
        ),
    );
    // A terminal command answers with the version it recorded.
    assert!(matches!(
        run(&mut tx, command(Actor::Node(CONTROL), 8, None, finish)),
        Applied::Recorded { .. }
    ));
    let downscaled = stored(&tx, service);
    assert!(downscaled.observed.is_empty());
    assert!(!downscaled
        .conditions
        .iter()
        .any(|condition| condition.kind == PermanentConditionType::HostUncertain));
}

#[test]
fn same_host_replacement_rejects_stale_reports_and_foreign_stop_evidence() {
    let (mut tx, _, owner, project) = fixture_with_project();
    route_hosts(&mut tx);
    let route = object(project, PermanentKind::Route, 1010);
    run(
        &mut tx,
        command(
            owner,
            1,
            None,
            create(
                route,
                spec(PermanentKind::Route, 0),
                PermanentManager::Direct,
            ),
        ),
    );
    let first = permit(&mut tx, route, HOST, 0, 1, 2);
    let stopped = resource_reply(observe(
        &mut tx,
        route,
        first,
        0,
        1,
        ReplicaState::Stopped,
        3,
    ));
    let second = permit(&mut tx, route, HOST, 0, 1, 4);
    assert_ne!(first.id, second.id);
    assert_eq!(
        observe(&mut tx, route, first, 0, 2, ReplicaState::Stopped, 5),
        Applied::Rejected(ErrorCode::PermanentReportAuthority)
    );
    let View::Resource(Resource::Permanent(mut current)) =
        read_resource(&tx, owner, route).unwrap()
    else {
        panic!("route missing");
    };
    // Inject persisted evidence independently of replacement's observation
    // clearing. The invariant check refuses this state, which is the point.
    skip_ephemeral_invariants();
    current.observed = stopped.observed;
    tx.put(
        RecordKey::Subject(Subject::Object(route)),
        Record::Resource(Resource::Permanent(current.clone())),
    )
    .unwrap();
    resource_reply(run(
        &mut tx,
        command(
            owner,
            6,
            Some(current.version),
            Mutation::DeletePermanent { object: route },
        ),
    ));
    assert_eq!(
        run(
            &mut tx,
            command(
                Actor::Node(CONTROL),
                7,
                None,
                Mutation::ConfirmPermanentRemoval { object: route }
            )
        ),
        Applied::Rejected(ErrorCode::PermanentBusy)
    );
}

#[test]
fn internal_permanent_commands_refuse_authority_before_existence() {
    let (mut tx, _, owner, project) = fixture_with_project();
    route_hosts(&mut tx);
    let existing = object(project, PermanentKind::Route, 1011);
    let missing = object(project, PermanentKind::Route, 1012);
    run(
        &mut tx,
        command(
            owner,
            1,
            None,
            create(
                existing,
                spec(PermanentKind::Route, 0),
                PermanentManager::Direct,
            ),
        ),
    );
    let permit = permit(&mut tx, existing, HOST, 0, 1, 2);
    let report = |state| ReplicaReport {
        permit_id: permit.id,
        replica: 0,
        sequence: 1,
        generation: 1,
        state,
        exits: 0,
        restarts: 0,
        stop_evidence: (state == ReplicaState::Stopped).then_some(StopEvidence::AbsenceConfirmed),
    };
    for object in [existing, missing] {
        for (index, mutation) in [
            Mutation::PermitPermanentReport {
                object,
                replica: 0,
                generation: 1,
                node: HOST,
            },
            Mutation::FencePermanentExecution {
                object,
                replica: 0,
                permit_id: permit.id,
            },
            Mutation::ConfirmPermanentRemoval { object },
            Mutation::ReportPermanent {
                object,
                report: report(ReplicaState::Ready),
            },
            Mutation::ReportPermanent {
                object,
                report: report(ReplicaState::Stopped),
            },
        ]
        .into_iter()
        .enumerate()
        {
            let code = if index < 3 {
                ErrorCode::Unauthenticated
            } else {
                ErrorCode::PermanentReportAuthority
            };
            assert_eq!(
                run(
                    &mut tx,
                    command(Actor::Anonymous, 10 + index as u64, None, mutation.clone())
                ),
                Applied::Rejected(code)
            );
            let code = if index < 3 {
                ErrorCode::Forbidden
            } else {
                ErrorCode::PermanentReportAuthority
            };
            assert_eq!(
                run(
                    &mut tx,
                    command(Actor::Node(SECOND), 20 + index as u64, None, mutation)
                ),
                Applied::Rejected(code)
            );
        }
    }
}

#[test]
fn ready_and_stopped_share_operation_identity_in_both_directions() {
    for state in [ReplicaState::Ready, ReplicaState::Stopped] {
        let (mut tx, _, owner, project) = fixture_with_project();
        route_hosts(&mut tx);
        let route = object(project, PermanentKind::Route, 1013);
        run(
            &mut tx,
            command(
                owner,
                1,
                None,
                create(
                    route,
                    spec(PermanentKind::Route, 0),
                    PermanentManager::Direct,
                ),
            ),
        );
        let permit = permit(&mut tx, route, HOST, 0, 1, 2);
        let first = observe(&mut tx, route, permit, 0, 1, state, 3);
        resource_reply(first.clone());
        let next = if state == ReplicaState::Ready {
            ReplicaState::Stopped
        } else {
            ReplicaState::Ready
        };
        let mut changed = command(
            Actor::Node(HOST),
            4,
            None,
            Mutation::ReportPermanent {
                object: route,
                report: ReplicaReport {
                    permit_id: permit.id,
                    replica: 0,
                    sequence: 2,
                    generation: 1,
                    state: next,
                    exits: 0,
                    restarts: 0,
                    stop_evidence: (next == ReplicaState::Stopped)
                        .then_some(StopEvidence::AbsenceConfirmed),
                },
            },
        );
        changed.operation.as_mut().unwrap().id = id(3);
        assert_eq!(
            run(&mut tx, changed),
            Applied::Rejected(ErrorCode::OperationConflict)
        );
        assert_eq!(observe(&mut tx, route, permit, 0, 1, state, 3), first);
    }
}

#[test]
fn node_receipt_conflicts_ignore_every_pair_of_accounting_classes() {
    let principal = ReceiptPrincipal::Node(CONTROL);
    let rows = |route| {
        let report = |state| Mutation::ReportPermanent {
            object: route,
            report: ReplicaReport {
                permit_id: 1,
                replica: 0,
                sequence: 1,
                generation: 1,
                state,
                exits: 0,
                restarts: 0,
                stop_evidence: None,
            },
        };
        [
            (
                ReceiptBudget::Ordinary(principal),
                Mutation::RotateNodeIdentity {
                    node: CONTROL,
                    identity: node_fixture_identity(CONTROL),
                },
            ),
            (
                ReceiptBudget::Scheduler(CONTROL),
                Mutation::PermitPermanentReport {
                    object: route,
                    replica: 0,
                    generation: 1,
                    node: CONTROL,
                },
            ),
            (
                ReceiptBudget::Observation(CONTROL),
                report(ReplicaState::Ready),
            ),
            (
                ReceiptBudget::Terminal(CONTROL),
                report(ReplicaState::Stopped),
            ),
        ]
    };
    let route = object(fixture_with_project().3, PermanentKind::Route, 1014);
    for (incoming, mutation) in rows(route) {
        for (prior, _) in rows(route) {
            if prior == incoming {
                continue;
            }
            let (mut tx, _, _, _) = fixture_with_project();
            assert_eq!(receipt_budget(&tx, principal, &mutation).unwrap(), incoming);
            let caller = command(Actor::Node(CONTROL), 2, None, mutation.clone());
            let access = mutation_access(&mutation).unwrap_or_else(|_| panic!("missing scope"));
            // Ready and Stopped exercise a shared scope directly. Seed the
            // other pairings under one scope to test accounting independence.
            let key = ReceiptKey {
                principal,
                method: access.method.unwrap().into(),
                path: access.path,
                operation_id: caller.operation.as_ref().unwrap().id,
            };
            tx.put(
                RecordKey::Receipt(key.clone()),
                Record::Receipt {
                    at: AT,
                    fingerprint: Fingerprint::of(b"previous intent"),
                    outcome: Applied::Empty.into(),
                },
            )
            .unwrap();
            let visit = maintenance::record(&mut tx, key.clone(), prior, AT).unwrap();
            maintenance::schedule(&mut tx, visit.into_iter().collect(), AT).unwrap();
            assert_eq!(
                run(&mut tx, caller),
                Applied::Rejected(ErrorCode::OperationConflict)
            );
            maintenance::advance(
                &mut tx,
                issuer_deadline(AT, maintenance::RECEIPT_REPLAY_WINDOW).unwrap(),
            )
            .unwrap();
            assert!(tx.get(&RecordKey::Receipt(key)).unwrap().is_none());
            assert_eq!(maintenance::count(&tx, prior).unwrap(), 0);
        }
    }
}

#[test]
fn placement_commits_only_for_a_live_slot_at_its_generation() {
    let (mut tx, _, owner, project) = fixture_with_project();
    let vm = object(project, PermanentKind::Vm, 1_020);
    let intent = spec(PermanentKind::Vm, 10);
    run(
        &mut tx,
        command(
            owner,
            1,
            None,
            create(vm, intent.clone(), PermanentManager::Direct),
        ),
    );
    let host = fixture_node(&tx, HOST);
    let request = intent.placement_for(project, &host).unwrap();
    let place = |tx: &mut MemoryTransaction,
                 op: u64,
                 replica: u16,
                 slot: Option<PermanentSlot>,
                 request: PlacementRequest| {
        let revision = mutation::node_ledger(tx, HOST.node_id).unwrap().revision;
        run(
            tx,
            command(
                Actor::Node(CONTROL),
                op,
                None,
                Mutation::Assign {
                    node: HOST,
                    expected_revision: revision,
                    workload_id: permanent_assignment(vm, replica),
                    request,
                    slot,
                },
            ),
        )
    };
    let slot = |replica, generation| {
        Some(PermanentSlot {
            object: vm,
            replica,
            generation,
        })
    };
    // A slot identity is reserved only through the slot it belongs to.
    assert_eq!(
        place(&mut tx, 2, 0, None, request.clone()),
        Applied::Rejected(ErrorCode::InvalidRequest)
    );
    assert_eq!(
        place(&mut tx, 3, 1, slot(0, 1), request.clone()),
        Applied::Rejected(ErrorCode::InvalidRequest)
    );
    // Outside the replica count, or with a request other than the spec's
    // placement on this node now, the slot is not live.
    assert_eq!(
        place(&mut tx, 4, 1, slot(1, 1), request.clone()),
        Applied::Rejected(ErrorCode::PermanentPlacementStale)
    );
    let mut larger = request.clone();
    larger.resources.cpu_millicores += 1;
    assert_eq!(
        place(&mut tx, 5, 0, slot(0, 1), larger),
        Applied::Rejected(ErrorCode::PermanentPlacementStale)
    );
    // An edit moves the slot to a new generation: a placement computed
    // before it is refused, one for the new generation commits.
    let version = stored(&tx, vm).version;
    let edited = resource_reply(run(
        &mut tx,
        command(
            owner,
            6,
            Some(version),
            patch_spec(vm, serde_json::json!({"name": "renamed"})),
        ),
    ));
    assert_eq!(edited.generation, 2);
    assert_eq!(
        place(&mut tx, 7, 0, slot(0, 1), request.clone()),
        Applied::Rejected(ErrorCode::PermanentPlacementStale)
    );
    let mut excluded = request.clone();
    excluded.excluded_nodes.insert(HOST.node_id);
    assert_eq!(
        place(&mut tx, 8, 0, slot(0, 2), excluded),
        Applied::Rejected(ErrorCode::NodeExcluded)
    );
    let mut excluded = request.clone();
    excluded.excluded_nodes.insert(SECOND.node_id);
    assert!(matches!(
        place(&mut tx, 9, 0, slot(0, 2), excluded),
        Applied::Resource(Resource::Node(_))
    ));
    let revision = mutation::node_ledger(&tx, HOST.node_id).unwrap().revision;
    assert!(matches!(
        run(
            &mut tx,
            command(
                Actor::Node(CONTROL),
                10,
                None,
                Mutation::Unassign {
                    node: HOST,
                    expected_revision: revision,
                    workload_id: permanent_assignment(vm, 0),
                },
            ),
        ),
        Applied::Recorded { .. }
    ));
    // Deletion invalidates every pending placement for the resource.
    let version = stored(&tx, vm).version;
    run(
        &mut tx,
        command(
            owner,
            11,
            Some(version),
            Mutation::DeletePermanent { object: vm },
        ),
    );
    assert_eq!(
        place(&mut tx, 12, 0, slot(0, 2), request.clone()),
        Applied::Rejected(ErrorCode::PermanentPlacementStale)
    );
    // So does confirmed removal, after the tenant's quota was returned: the
    // tombstoned slot is never reserved again.
    assert_eq!(
        run(
            &mut tx,
            command(
                Actor::Node(CONTROL),
                13,
                None,
                Mutation::ConfirmPermanentRemoval { object: vm },
            ),
        ),
        Applied::Empty
    );
    for scope in EphemeralScope::for_project(project) {
        assert_eq!(tx.get(&RecordKey::PermanentUsage(scope)).unwrap(), None);
    }
    assert_eq!(
        place(&mut tx, 14, 0, slot(0, 2), request),
        Applied::Rejected(ErrorCode::PermanentPlacementStale)
    );
    assert!(mutation::node_ledger(&tx, HOST.node_id)
        .unwrap()
        .reservations
        .is_empty());
    assert_eq!(
        tx.get(&RecordKey::AssignmentNode(permanent_assignment(vm, 0)))
            .unwrap(),
        None
    );
}

#[test]
fn permanent_slot_can_claim_failover_reserve_after_fencing() {
    let (mut tx, _, owner, project) = fixture_with_project();
    let vm = object(project, PermanentKind::Vm, 1_021);
    let intent = spec(PermanentKind::Vm, 10);
    resource_reply(run(
        &mut tx,
        command(
            owner,
            1,
            None,
            create(vm, intent.clone(), PermanentManager::Direct),
        ),
    ));
    let workload_id = assign(&mut tx, vm, &intent, project, 2);
    let original = permit(&mut tx, vm, HOST, 0, 1, 3);
    let work = track_run(&mut tx, vm, original, 7);
    assert!(matches!(fence_host(&mut tx, 4), Applied::Recorded { .. }));

    let mut replacement = fixture_node(&tx, SECOND);
    let reserve = amounts([10, 0, 0, 0]);
    replacement.cluster.budgets = NodeBudgets {
        volume_bytes: 0,
        permanent: Resources::default(),
        ephemeral: reserve,
        headroom: Resources::default(),
        failover_reserve: Some(reserve),
    };
    put_node(&mut tx, replacement.clone());
    let mut request = intent.placement_for(project, &replacement).unwrap();
    request.failover = true;
    let ledger = mutation::node_ledger(&tx, SECOND.node_id).unwrap();
    assert!(matches!(
        run(
            &mut tx,
            command(
                Actor::Node(CONTROL),
                5,
                None,
                Mutation::Assign {
                    node: SECOND,
                    expected_revision: ledger.revision,
                    workload_id,
                    request,
                    slot: Some(PermanentSlot {
                        object: vm,
                        replica: 0,
                        generation: 1
                    }),
                },
            ),
        ),
        Applied::Resource(Resource::Node(_))
    ));
    let ledger = mutation::node_ledger(&tx, SECOND.node_id).unwrap();
    assert!(ledger.reservations[&workload_id].failover);
    assert_eq!(ledger.reservations[&workload_id].borrowed, reserve);
    let grant = permit(&mut tx, vm, SECOND, 0, 1, 6);
    assert_ne!(grant.id, original.id);
    let View::PermanentExecution(view) = read_as(
        &tx,
        Actor::Node(SECOND),
        QueryKind::PermanentExecution {
            object: vm,
            replica: 0,
        },
    )
    .unwrap() else {
        panic!("missing replacement execution");
    };
    assert!(view.runnable);
    assert!(view.runs.is_empty());
    assert_eq!(tx.get(&RecordKey::PermanentRuns(vm)).unwrap(), None);

    let revision = mutation::node_ledger(&tx, HOST.node_id).unwrap().revision;
    assert!(matches!(
        run(
            &mut tx,
            command(
                Actor::Node(CONTROL),
                8,
                None,
                Mutation::SetPlacementHold {
                    node: HOST,
                    expected_revision: revision,
                    hold: PlacementHold::default(),
                },
            ),
        ),
        Applied::Resource(Resource::Node(_))
    ));
    let scan = QueryKind::PermanentRunScan { after: None };
    assert!(matches!(
        read_as(&tx, Actor::Node(HOST), scan.clone()).unwrap(),
        View::PermanentRunScan { work: Some(found), .. } if found == work
    ));
    let query = QueryKind::PermanentCleanupRun { work };
    let View::PermanentCleanupRun {
        run: cleanup,
        revision,
        ..
    } = read_as(&tx, Actor::Node(HOST), query.clone()).unwrap()
    else {
        panic!("missing cleanup run");
    };
    assert_eq!(cleanup.work, work);
    assert!(cleanup.retiring);
    assert_eq!(
        read_as(&tx, Actor::Node(SECOND), query),
        Err(ErrorCode::PermanentReportAuthority)
    );

    let update = |tx: &mut MemoryTransaction, seq, version, update| {
        run(
            tx,
            command(
                Actor::Node(HOST),
                seq,
                version,
                Mutation::UpdatePermanentRun { work, update },
            ),
        )
    };
    assert_eq!(
        update(&mut tx, 9, None, PermanentRunUpdate::Cleaned),
        Applied::Rejected(ErrorCode::PreconditionRequired)
    );
    assert_eq!(
        update(
            &mut tx,
            10,
            Some(revision),
            PermanentRunUpdate::Observe(PermanentObservation {
                sequence: 1,
                exits: 0,
                restarts: 0,
                state: PermanentObservationState::Running { ready: true },
                uncertain_if_live: false,
            })
        ),
        Applied::PermanentReceipt {
            version: revision + 1
        }
    );
    assert_eq!(
        update(&mut tx, 11, Some(revision), PermanentRunUpdate::Cleaned),
        Applied::PermanentVersionConflict {
            version: revision + 1
        }
    );
    assert_eq!(
        update(&mut tx, 12, Some(revision + 1), PermanentRunUpdate::Cleaned),
        Applied::Rejected(ErrorCode::PermanentBusy)
    );
    assert_eq!(
        update(
            &mut tx,
            13,
            Some(revision + 1),
            PermanentRunUpdate::Observe(PermanentObservation {
                sequence: 2,
                exits: 0,
                restarts: 0,
                state: PermanentObservationState::Absent,
                uncertain_if_live: true,
            })
        ),
        Applied::PermanentReceipt {
            version: revision + 2
        }
    );
    assert_eq!(
        update(&mut tx, 14, Some(revision + 2), PermanentRunUpdate::Cleaned),
        Applied::Empty
    );
    assert_run_pruned(&tx, work);
    assert!(matches!(
        read_as(&tx, Actor::Node(HOST), scan).unwrap(),
        View::PermanentRunScan { work: None, .. }
    ));
}

/// Receipts a node principal holds, and the encoded size in bytes of every
/// row that stores or accounts for them.
fn receipt_storage(tx: &MemoryTransaction, node: NodeActor) -> (usize, usize) {
    let principal = ReceiptPrincipal::Node(node);
    let owned = |budget: &ReceiptBudget| match budget {
        ReceiptBudget::Ordinary(owner) => *owner == principal,
        ReceiptBudget::Scheduler(owner)
        | ReceiptBudget::Observation(owner)
        | ReceiptBudget::Terminal(owner) => *owner == node,
    };
    let mut count = 0;
    let mut bytes = 0;
    for (key, row) in tx.rows() {
        let counted = match key {
            RecordKey::Receipt(receipt) if receipt.principal == principal => {
                count += 1;
                true
            }
            RecordKey::BudgetReceipt(budget, _) | RecordKey::ReceiptQueue(budget) => owned(budget),
            _ => false,
        };
        if counted {
            bytes +=
                serde_json::to_vec(key).unwrap().len() + serde_json::to_vec(row).unwrap().len();
        }
    }
    (count, bytes)
}

/// The documented ceiling on the encoded rows of one terminal receipt.
const TERMINAL_RECEIPT_BYTES: usize = 2_048;

#[test]
fn terminal_reports_record_each_fact_once_and_leave_budgets_free() {
    let (mut tx, _, owner, project) = fixture_with_project();
    let vm = object(project, PermanentKind::Vm, 1_021);
    let intent = spec(PermanentKind::Vm, 10);
    run(
        &mut tx,
        command(
            owner,
            1,
            None,
            create(vm, intent.clone(), PermanentManager::Direct),
        ),
    );
    let workload_id = assign(&mut tx, vm, &intent, project, 2);
    let grant = permit(&mut tx, vm, HOST, 0, 1, 3);
    let report = |sequence, permit_id, evidence| Mutation::ReportPermanent {
        object: vm,
        report: ReplicaReport {
            permit_id,
            replica: 0,
            sequence,
            generation: 1,
            state: ReplicaState::Stopped,
            exits: 0,
            restarts: 0,
            stop_evidence: evidence,
        },
    };
    let stop = |sequence| report(sequence, grant.id, Some(StopEvidence::AbsenceConfirmed));
    let fence = Mutation::FencePermanentExecution {
        object: vm,
        replica: 0,
        permit_id: grant.id,
    };
    // The first stop and the first fence complete without quota, each with
    // one fixed-size receipt.
    let first = run(&mut tx, command(Actor::Node(HOST), 4, None, stop(1)));
    assert_eq!(
        first,
        Applied::Recorded {
            version: stored(&tx, vm).version
        }
    );
    assert_eq!(
        run(
            &mut tx,
            command(Actor::Node(CONTROL), 5, None, fence.clone())
        ),
        Applied::Empty
    );
    // The receipt is a fixed-size record: it names a version, not the resource.
    let access = mutation_access(&stop(1)).unwrap_or_else(|_| panic!("missing scope"));
    let receipt = RecordKey::Receipt(ReceiptKey {
        principal: ReceiptPrincipal::Node(HOST),
        method: access.method.unwrap().into(),
        path: access.path,
        operation_id: id(4),
    });
    assert!(matches!(
        tx.get(&receipt).unwrap(),
        Some(Record::Receipt { outcome, .. }) if outcome == first.clone().into()
    ));
    let terminal_host = ReceiptBudget::Terminal(HOST);
    let terminal_control = ReceiptBudget::Terminal(CONTROL);
    assert_eq!(maintenance::count(&tx, terminal_host).unwrap(), 1);
    assert_eq!(maintenance::count(&tx, terminal_control).unwrap(), 1);
    let host_storage = receipt_storage(&tx, HOST);
    let control_storage = receipt_storage(&tx, CONTROL);
    let resource = stored(&tx, vm);
    // Redundant stops with fresh operation IDs and rising sequences, refused
    // stops, redundant fences and refused releases write nothing.
    let mut op = 100;
    for n in 0..2_000 {
        let mut send = |actor: NodeActor, mutation: Mutation| {
            op += 1;
            run(&mut tx, command(Actor::Node(actor), op, None, mutation))
        };
        assert_eq!(
            send(HOST, stop(2 + n)),
            Applied::Recorded {
                version: resource.version
            }
        );
        assert_eq!(
            send(
                HOST,
                report(2 + n, grant.id + 1, Some(StopEvidence::AbsenceConfirmed))
            ),
            Applied::Rejected(ErrorCode::PermanentReportAuthority)
        );
        assert_eq!(
            send(HOST, report(2 + n, grant.id, None)),
            Applied::Rejected(ErrorCode::InvalidRequest)
        );
        assert_eq!(send(CONTROL, fence.clone()), Applied::Empty);
        assert_eq!(
            send(
                CONTROL,
                Mutation::Unassign {
                    node: HOST,
                    expected_revision: 1_000 + n,
                    workload_id,
                },
            ),
            Applied::Rejected(ErrorCode::VersionConflict)
        );
        // Storage never grows: the first receipts only age out.
        for (node, first) in [(HOST, host_storage), (CONTROL, control_storage)] {
            let now = receipt_storage(&tx, node);
            assert!(
                now.0 <= first.0 && now.1 <= first.1,
                "{n}: {now:?} after {first:?}"
            );
        }
    }
    assert_eq!(stored(&tx, vm), resource);
    assert!(host_storage.1 <= host_storage.0 * TERMINAL_RECEIPT_BYTES);
    assert!(control_storage.1 <= control_storage.0 * TERMINAL_RECEIPT_BYTES);
    // The release is a new fact: it completes once.
    let revision = mutation::node_ledger(&tx, HOST.node_id).unwrap().revision;
    let release = Mutation::Unassign {
        node: HOST,
        expected_revision: revision,
        workload_id,
    };
    let released = maintenance::count(&tx, terminal_control).unwrap();
    op += 1;
    assert!(matches!(
        run(
            &mut tx,
            command(Actor::Node(CONTROL), op, None, release.clone())
        ),
        Applied::Recorded { .. }
    ));
    op += 1;
    assert_eq!(
        run(&mut tx, command(Actor::Node(CONTROL), op, None, release)),
        Applied::Rejected(ErrorCode::VersionConflict)
    );
    assert_eq!(
        maintenance::count(&tx, terminal_control).unwrap(),
        released + 1
    );
    // The scheduler budget recovers on its own window: a full budget admits
    // again as soon as its oldest receipt leaves the window.
    let now = maintenance::clock(&tx).unwrap().at;
    fill_budget(&mut tx, ReceiptBudget::Scheduler(CONTROL), now);
    let host = fixture_node(&tx, HOST);
    let place = |op, at| {
        let mut command = command(
            Actor::Node(CONTROL),
            op,
            None,
            Mutation::Assign {
                node: HOST,
                expected_revision: revision + 1,
                workload_id,
                request: intent.placement_for(project, &host).unwrap(),
                slot: Some(PermanentSlot {
                    object: vm,
                    replica: 0,
                    generation: 1,
                }),
            },
        );
        command.at = at;
        command
    };
    assert_eq!(
        run(&mut tx, place(op + 1, now)),
        Applied::Rejected(ErrorCode::ReceiptQuotaExceeded)
    );
    assert!(matches!(
        run(
            &mut tx,
            place(
                op + 2,
                issuer_deadline(now, maintenance::SCHEDULER_RECEIPT_WINDOW).unwrap()
            )
        ),
        Applied::Resource(Resource::Node(_))
    ));
}

#[test]
fn runnable_grant_requires_the_exact_declarative_reservation_revision() {
    let (mut tx, _, owner, project) = fixture_with_project();
    let vm = object(project, PermanentKind::Vm, 1050);
    let intent = spec(PermanentKind::Vm, 10);
    resource_reply(run(
        &mut tx,
        command(
            owner,
            1,
            None,
            create(vm, intent.clone(), PermanentManager::Direct),
        ),
    ));
    let id = assign(&mut tx, vm, &intent, project, 2);
    let key = RecordKey::PermanentReservation(id);
    tx.put(
        key,
        Record::PermanentReservation(PermanentReservation {
            object: vm,
            replica: 0,
            generation: 1,
            node: HOST,
        }),
    )
    .unwrap();
    let grant = permit(&mut tx, vm, HOST, 0, 1, 3);
    let query = QueryKind::PermanentExecution {
        object: vm,
        replica: 0,
    };
    let View::PermanentExecution(view) = read_as(&tx, Actor::Node(HOST), query.clone()).unwrap()
    else {
        panic!("no execution");
    };
    assert!(view.runnable);
    tx.put(
        RecordKey::AssignmentRevision(id),
        Record::ExecutionRevision(grant.reservation_revision.unwrap() + 1),
    )
    .unwrap();
    let View::PermanentExecution(view) = read_as(&tx, Actor::Node(HOST), query).unwrap() else {
        panic!("no execution");
    };
    assert!(!view.runnable);
}

#[test]
fn granting_refuses_wrong_reservation_generation_or_incarnation() {
    let (mut tx, _, owner, project) = fixture_with_project();
    let vm = object(project, PermanentKind::Vm, 1051);
    let intent = spec(PermanentKind::Vm, 10);
    resource_reply(run(
        &mut tx,
        command(
            owner,
            1,
            None,
            create(vm, intent.clone(), PermanentManager::Direct),
        ),
    ));
    let id = assign(&mut tx, vm, &intent, project, 2);
    let key = RecordKey::PermanentReservation(id);
    for (offset, (generation, incarnation)) in [(2, HOST.incarnation), (1, HOST.incarnation + 1)]
        .into_iter()
        .enumerate()
    {
        tx.put(
            key.clone(),
            Record::PermanentReservation(PermanentReservation {
                object: vm,
                replica: 0,
                generation,
                node: NodeActor {
                    incarnation,
                    ..HOST
                },
            }),
        )
        .unwrap();
        assert_eq!(
            run(
                &mut tx,
                command(
                    Actor::Node(CONTROL),
                    3 + offset as u64,
                    None,
                    Mutation::PermitPermanentReport {
                        object: vm,
                        replica: 0,
                        generation: 1,
                        node: HOST
                    }
                )
            ),
            Applied::Rejected(ErrorCode::PermanentReportAuthority)
        );
    }
}

#[test]
fn report_permit_captures_the_committed_protection_class() {
    let (mut tx, _, owner, project) = fixture_with_project();
    route_hosts(&mut tx);
    let route = object(project, PermanentKind::Route, 1052);
    resource_reply(run(
        &mut tx,
        command(
            owner,
            1,
            None,
            create(
                route,
                spec(PermanentKind::Route, 0),
                PermanentManager::Direct,
            ),
        ),
    ));
    let protected = resource_reply(run(
        &mut tx,
        command(
            Actor::Node(CONTROL),
            2,
            None,
            Mutation::SetPermanentProtection {
                object: route,
                protection: PermanentProtection::FailoverProtected,
            },
        ),
    ));
    assert_eq!(protected.generation, 2);
    let permit = permit(&mut tx, route, HOST, 0, protected.generation, 3);
    assert_eq!(permit.protection, PermanentProtection::FailoverProtected);
    assert_eq!(permit.generation, protected.generation);
}

#[test]
fn service_scale_reserves_tenant_quota_and_checks_each_slot_against_node_capacity() {
    let (mut tx, operator, owner, project) = fixture_with_project();
    let mut node = fixture_node(&tx, HOST);
    node.cluster.roles.host.insert(HostRole::Container);
    node.cluster.tenancy = NodeTenancy::Dedicated {
        organisation_id: project.organisation_id,
    };
    node.cluster.budgets.permanent.cpu_millicores = 79;
    put_node(&mut tx, node);
    let scope = EphemeralScope::Project { project };
    let mut policy = EphemeralPolicy::default();
    policy.held.count = 2;
    tx.put(
        RecordKey::EphemeralPolicy(scope),
        Record::EphemeralPolicy(policy),
    )
    .unwrap();
    let service = spec(PermanentKind::Service, 20).with_replica_count(1);
    let object = object(project, PermanentKind::Service, 1_300);
    let created = resource_reply(run(
        &mut tx,
        command(
            owner,
            1,
            None,
            create(object, service, PermanentManager::Direct),
        ),
    ));
    let edit = |replicas| Mutation::EditPermanent {
        object,
        patch: serde_json::json!({"workload":{"config":{"replicas":replicas}}}),
        manager: PermanentManager::Direct,
    };
    let scaled = resource_reply(run(
        &mut tx,
        command(owner, 2, Some(created.version), edit(2)),
    ));
    assert_eq!(scaled.generation, created.generation);
    assert_eq!(permanent::usage(&tx, scope).unwrap().count, 2);
    assert_eq!(
        run(&mut tx, command(owner, 3, Some(scaled.version), edit(3))),
        Applied::Rejected(ErrorCode::PermanentQuota)
    );
    assert_eq!(permanent::usage(&tx, scope).unwrap().count, 2);

    let controller = Actor::Node(CONTROL);
    let assign = |replica, expected_revision| Mutation::AssignPermanent {
        object,
        replica,
        generation: scaled.generation,
        node: HOST,
        expected_revision,
    };
    let before = mutation::node_ledger(&tx, HOST.node_id).unwrap().revision;
    assert!(matches!(
        run(&mut tx, command(controller, 4, None, assign(0, before))),
        Applied::Resource(_)
    ));
    let filled = mutation::node_ledger(&tx, HOST.node_id).unwrap();
    assert_eq!(
        run(
            &mut tx,
            command(controller, 5, None, assign(1, filled.revision))
        ),
        Applied::Rejected(ErrorCode::InsufficientCpu)
    );
    assert_eq!(mutation::node_ledger(&tx, HOST.node_id).unwrap(), filled);

    let node = fixture_node(&tx, HOST);
    let budgets = NodeBudgets {
        permanent: Resources {
            cpu_millicores: 80,
            ..node.cluster.budgets.permanent
        },
        ..node.cluster.budgets
    };
    assert!(matches!(
        run(
            &mut tx,
            command(
                operator,
                6,
                Some(node.version),
                Mutation::ConfigureNode {
                    node: HOST,
                    name: None,
                    roles: None,
                    budgets: Some(budgets),
                    tenancy: None,
                }
            )
        ),
        Applied::Resource(_)
    ));
    let revision = mutation::node_ledger(&tx, HOST.node_id).unwrap().revision;
    assert!(matches!(
        run(&mut tx, command(controller, 7, None, assign(1, revision))),
        Applied::Resource(_)
    ));
    let version = permanent::row(&tx, object)
        .unwrap_or_else(|_| panic!("missing service"))
        .version;
    let shrinking = resource_reply(run(&mut tx, command(owner, 8, Some(version), edit(1))));
    assert_eq!(shrinking.spec.replica_count(), 1);
    assert_eq!(permanent::usage(&tx, scope).unwrap().count, 2);
    let finish = || Mutation::FinishServiceScaleDown { object, replica: 1 };
    assert_eq!(
        run(&mut tx, command(controller, 9, None, finish())),
        Applied::Rejected(ErrorCode::PermanentBusy)
    );
    let expected_revision = mutation::node_ledger(&tx, HOST.node_id).unwrap().revision;
    assert!(!matches!(
        run(
            &mut tx,
            command(
                controller,
                10,
                None,
                Mutation::Unassign {
                    node: HOST,
                    expected_revision,
                    workload_id: permanent_assignment(object, 1),
                }
            )
        ),
        Applied::Rejected(_)
    ));
    assert!(matches!(
        run(&mut tx, command(controller, 11, None, finish())),
        Applied::Recorded { .. }
    ));
    assert_eq!(permanent::usage(&tx, scope).unwrap().count, 1);
}

#[test]
fn writable_volume_prevents_service_create_and_scale_above_one_replica() {
    let (mut tx, _, owner, project) = fixture_with_project();
    let object = object(project, PermanentKind::Service, 1_301);
    let mut desired = spec(PermanentKind::Service, 20);
    let PermanentConfig::Service(service) = &mut desired.workload else {
        unreachable!()
    };
    service.containers[0]
        .volumes
        .push(VolumeRef { id: id(990) });
    let mutation = |spec| create(object, spec, PermanentManager::Direct);
    assert_eq!(
        run(&mut tx, command(owner, 1, None, mutation(desired.clone()))),
        Applied::Rejected(ErrorCode::VolumeWriterBusy)
    );
    let created = resource_reply(run(
        &mut tx,
        command(owner, 2, None, mutation(desired.with_replica_count(1))),
    ));
    let attempt = Mutation::EditPermanent {
        object,
        patch: serde_json::json!({"workload":{"config":{"replicas":2}}}),
        manager: PermanentManager::Direct,
    };
    assert_eq!(
        run(&mut tx, command(owner, 3, Some(created.version), attempt)),
        Applied::Rejected(ErrorCode::VolumeWriterBusy)
    );
    assert_eq!(
        permanent::row(&tx, object).unwrap_or_else(|_| panic!("missing service")),
        created
    );
}

#[test]
fn service_retirement_rejects_a_lower_ordinal_even_if_it_never_dispatched() {
    let (mut tx, _, owner, project) = fixture_with_project();
    let service = spec(PermanentKind::Service, 20).with_replica_count(3);
    let object = object(project, PermanentKind::Service, 1_302);
    let created = resource_reply(run(
        &mut tx,
        command(
            owner,
            1,
            None,
            create(object, service, PermanentManager::Direct),
        ),
    ));
    let down = Mutation::EditPermanent {
        object,
        patch: serde_json::json!({"workload":{"config":{"replicas":1}}}),
        manager: PermanentManager::Direct,
    };
    let pending = resource_reply(run(&mut tx, command(owner, 2, Some(created.version), down)));
    assert!(pending
        .conditions
        .contains(&PermanentConditionType::ScalingDown.condition()));
    let controller = Actor::Node(CONTROL);
    let finish = |replica| Mutation::FinishServiceScaleDown { object, replica };
    assert_eq!(
        run(&mut tx, command(controller, 3, None, finish(1))),
        Applied::Rejected(ErrorCode::PermanentBusy)
    );
    for (op, replica) in [(4, 2), (5, 1)] {
        assert!(matches!(
            run(&mut tx, command(controller, op, None, finish(replica))),
            Applied::Recorded { .. }
        ));
    }
    let last = stored(&tx, object);
    assert!(!last
        .conditions
        .iter()
        .any(|entry| entry.kind == PermanentConditionType::ScalingDown));
}

fn service_probe_fixture(check: Option<HealthCheck>) -> (MemoryTransaction, Actor, PermanentWork) {
    service_probe_fixture_with(check, true)
}

fn service_probe_fixture_with(
    check: Option<HealthCheck>,
    second_check: bool,
) -> (MemoryTransaction, Actor, PermanentWork) {
    let (mut tx, _, owner, project) = fixture_with_project();
    let mut node = fixture_node(&tx, HOST);
    node.cluster.roles.host.insert(HostRole::Container);
    node.cluster.tenancy = NodeTenancy::Dedicated {
        organisation_id: project.organisation_id,
    };
    put_node(&mut tx, node);
    let object = object(project, PermanentKind::Service, 1_303);
    let mut desired = spec(PermanentKind::Service, 15).with_replica_count(1);
    let PermanentConfig::Service(service) = &mut desired.workload else {
        unreachable!()
    };
    service.containers[0].ports = vec![
        ServicePort {
            name: "tls".into(),
            port: 8443,
        },
        ServicePort {
            name: "status".into(),
            port: 8080,
        },
    ];
    if let Some(mut other) = check.clone().filter(|_| second_check) {
        other.port = "metrics".into();
        service.containers[1].ports.push(ServicePort {
            name: other.port.clone(),
            port: 9090,
        });
        service.containers[1].health_check = Some(other);
    }
    service.containers[0].health_check = check;
    resource_reply(run(
        &mut tx,
        command(
            owner,
            1,
            None,
            create(object, desired, PermanentManager::Direct),
        ),
    ));
    let controller = Actor::Node(CONTROL);
    let revision = mutation::node_ledger(&tx, HOST.node_id).unwrap().revision;
    assert!(!matches!(
        run(
            &mut tx,
            command(
                controller,
                2,
                None,
                Mutation::AssignPermanent {
                    object,
                    replica: 0,
                    generation: 1,
                    node: HOST,
                    expected_revision: revision,
                }
            )
        ),
        Applied::Rejected(_)
    ));
    let Applied::PermanentPermit(permit) = run(
        &mut tx,
        command(
            controller,
            3,
            None,
            Mutation::PermitPermanentReport {
                object,
                replica: 0,
                generation: 1,
                node: HOST,
            },
        ),
    ) else {
        panic!("no service permit");
    };
    let work = PermanentWork {
        object,
        replica: 0,
        permit,
    };
    (tx, owner, work)
}

#[test]
fn service_endpoints_page_stable_ports_and_require_exact_project_authority() {
    let (mut tx, owner, work) = service_probe_fixture(None);
    let object = work.object;
    let project = object.collection.project().unwrap();
    let permit = work.permit;
    let controller = Actor::Node(CONTROL);
    let host = Actor::Node(HOST);
    let query = |object, consumer, after| QueryKind::ServiceEndpoints {
        object,
        consumer,
        after,
        limit: 1,
    };
    let View::ServiceEndpoints(before) =
        read_as(&tx, controller, query(object, None, None)).unwrap()
    else {
        panic!("no endpoint view");
    };
    assert!(before.items.is_empty());
    assert_eq!(
        read_as(&tx, host, query(object, None, None)),
        Err(ErrorCode::NotFound)
    );
    assert_eq!(
        read_as(&tx, owner, query(object, None, None)),
        Err(ErrorCode::Unauthenticated)
    );

    for (serial, update) in [
        (4, PermanentRunUpdate::Track { retiring: false }),
        (
            5,
            PermanentRunUpdate::MarkDispatched {
                operation_id: id(1_001),
                unstarted: true,
            },
        ),
        (
            6,
            PermanentRunUpdate::Observe(PermanentObservation {
                sequence: 1,
                exits: 0,
                restarts: 0,
                state: PermanentObservationState::Running { ready: true },
                uncertain_if_live: false,
            }),
        ),
    ] {
        let result = run(
            &mut tx,
            command(
                host,
                serial,
                None,
                Mutation::UpdatePermanentRun { work, update },
            ),
        );
        assert!(!matches!(result, Applied::Rejected(_)), "{result:?}");
    }

    let View::ServiceEndpoints(first) =
        read_as(&tx, host, query(object, Some(work), None)).unwrap()
    else {
        panic!("no first page");
    };
    let View::ServiceEndpoints(second) =
        read_as(&tx, host, query(object, Some(work), first.next_after)).unwrap()
    else {
        panic!("no second page");
    };
    assert_eq!(
        (first.revision, first.clock),
        (second.revision, second.clock)
    );
    assert!(first.revision > before.revision);
    assert_eq!(first.items[0].port, 8080);
    assert_eq!(second.items[0].port, 8443);
    for endpoint in first.items.iter().chain(&second.items) {
        assert_eq!(endpoint.execution, work);
        assert_eq!(endpoint.assignment_id, permanent_assignment(object, 0));
        assert_eq!(endpoint.service_name, format!("svc-{}", object.id));
        assert_eq!(endpoint.replica_name, format!("svc-{}-0", object.id));
    }
    assert!(second.next_after.is_none());
    // A host reads its own rows in one request: a full page from the start
    // of its replica holds them all, and a cursor at the previous replica's
    // highest possible port skips every row of that replica.
    let own = |after| QueryKind::ServiceEndpoints {
        object,
        consumer: Some(work),
        after,
        limit: 64,
    };
    let View::ServiceEndpoints(all) = read_as(&tx, host, own(None)).unwrap() else {
        panic!("no endpoint view");
    };
    assert_eq!(all.items, [first.items[0].clone(), second.items[0].clone()]);
    assert!(all.next_after.is_none());
    let after_replica = Some(ServiceEndpointCursor {
        replica: 0,
        port: u16::MAX,
    });
    let View::ServiceEndpoints(past) = read_as(&tx, host, own(after_replica)).unwrap() else {
        panic!("no endpoint view");
    };
    assert!(past.items.is_empty() && past.next_after.is_none());

    let unknown = PermanentWork {
        permit: ReportPermit {
            id: permit.id + 1,
            ..permit
        },
        ..work
    };
    assert_eq!(
        read_as(&tx, host, query(object, Some(unknown), None)),
        Err(ErrorCode::NotFound)
    );
    let foreign = Object {
        collection: Collection::Permanent {
            project: ProjectScope {
                project_id: id(777),
                ..project
            },
            resource_kind: PermanentKind::Service,
        },
        ..object
    };
    assert_eq!(
        read_as(&tx, host, query(foreign, Some(work), None)),
        Err(ErrorCode::NotFound)
    );
    assert_eq!(
        run(
            &mut tx,
            command(
                controller,
                7,
                None,
                Mutation::FencePermanentExecution {
                    object,
                    replica: 0,
                    permit_id: permit.id,
                }
            )
        ),
        Applied::Empty
    );
    let View::ServiceEndpoints(fenced) =
        read_as(&tx, controller, query(object, None, None)).unwrap()
    else {
        panic!("no endpoint view after fence");
    };
    assert!(fenced.items.is_empty());
    assert!(fenced.revision > first.revision);
    assert_eq!(
        read_as(&tx, host, query(object, Some(work), None)),
        Err(ErrorCode::NotFound)
    );
}

#[test]
fn service_probe_pacing_survives_frozen_clock_and_exhausted_receipts() {
    let (mut tx, _, work) = service_probe_fixture(Some(HealthCheck {
        port: "status".into(),
        interval_seconds: 10,
        timeout_seconds: 2,
        success_threshold: 1,
        failure_threshold: 1,
    }));
    let host = Actor::Node(HOST);
    let lifecycle = |sequence, ready| Mutation::UpdatePermanentRun {
        work,
        update: PermanentRunUpdate::Observe(PermanentObservation {
            sequence,
            exits: 0,
            restarts: 0,
            uncertain_if_live: false,
            state: PermanentObservationState::Running { ready },
        }),
    };
    for (serial, mutation) in [
        (
            4,
            Mutation::UpdatePermanentRun {
                work,
                update: PermanentRunUpdate::Track { retiring: false },
            },
        ),
        (
            5,
            Mutation::UpdatePermanentRun {
                work,
                update: PermanentRunUpdate::MarkDispatched {
                    operation_id: id(1_001),
                    unstarted: true,
                },
            },
        ),
        (6, lifecycle(1, true)),
    ] {
        let result = run(&mut tx, command(host, serial, None, mutation));
        assert!(!matches!(result, Applied::Rejected(_)), "{result:?}");
    }
    let budget = ReceiptBudget::Observation(HOST);
    let now = maintenance::clock(&tx).unwrap().at;
    fill_budget(&mut tx, budget, now);
    let probe = |container, sequence, passed| Mutation::ReportServiceProbe {
        work,
        report: ServiceProbeReport {
            version: 1,
            container,
            sequence,
            passed,
        },
    };
    let attempt = |tx: &mut MemoryTransaction, serial, mutation, with_receipt: bool| {
        let mut prepared = command(host, serial, None, mutation);
        if !with_receipt {
            prepared.operation = None;
        }
        let Outcome::V1(applied) = apply(tx, Command::V2(prepared)).unwrap();
        applied
    };
    assert_eq!(
        attempt(&mut tx, 7, probe(0, 1, true), true),
        Applied::Rejected(ErrorCode::ReceiptQuotaExceeded)
    );
    assert_eq!(
        attempt(&mut tx, 8, probe(0, 1, true), false),
        Applied::Empty
    );
    assert!(matches!(
        attempt(&mut tx, 9, probe(1, 1, true), false),
        Applied::Resource(_)
    ));
    for sequence in 2..18 {
        assert_eq!(
            attempt(&mut tx, sequence + 10, probe(0, sequence, true), false),
            Applied::Rejected(ErrorCode::PermanentReportStale)
        );
    }
    for (sequence, ready) in [(2, false), (3, true)] {
        assert!(!matches!(
            attempt(&mut tx, sequence + 40, lifecycle(sequence, ready), false),
            Applied::Rejected(_)
        ));
    }
    assert_eq!(
        attempt(&mut tx, 50, probe(0, 18, true), false),
        Applied::Rejected(ErrorCode::PermanentReportStale)
    );
    maintenance::advance(&mut tx, AT + 7).unwrap();
    assert_eq!(
        attempt(&mut tx, 51, probe(0, 1, true), false),
        Applied::Rejected(ErrorCode::PermanentReportStale)
    );
    assert_eq!(
        attempt(&mut tx, 52, probe(0, 18, true), false),
        Applied::Empty
    );
    assert!(matches!(
        attempt(&mut tx, 53, probe(1, 2, true), false),
        Applied::Resource(_)
    ));
}

#[test]
fn service_without_probes_requires_a_fresh_running_sample_before_ready() {
    let (mut tx, _, work) = service_probe_fixture(None);
    let host = Actor::Node(HOST);
    let ready = |sequence| Mutation::ReportPermanent {
        object: work.object,
        report: ReplicaReport {
            permit_id: work.permit.id,
            replica: work.replica,
            generation: work.generation(),
            sequence,
            exits: 0,
            restarts: 0,
            state: ReplicaState::Ready,
            stop_evidence: None,
        },
    };
    assert_eq!(
        run(&mut tx, command(host, 4, None, ready(1))),
        Applied::Rejected(ErrorCode::PermanentReportStale)
    );
    for (serial, update) in [
        (5, PermanentRunUpdate::Track { retiring: false }),
        (
            6,
            PermanentRunUpdate::MarkDispatched {
                operation_id: id(1_001),
                unstarted: true,
            },
        ),
        (
            7,
            PermanentRunUpdate::Observe(PermanentObservation {
                sequence: 1,
                exits: 0,
                restarts: 0,
                uncertain_if_live: false,
                state: PermanentObservationState::Running { ready: true },
            }),
        ),
    ] {
        assert!(!matches!(
            run(
                &mut tx,
                command(
                    host,
                    serial,
                    None,
                    Mutation::UpdatePermanentRun { work, update }
                )
            ),
            Applied::Rejected(_)
        ));
    }
    assert!(matches!(
        run(&mut tx, command(host, 8, None, ready(2))),
        Applied::Resource(_)
    ));
    let deadline = issuer_deadline(7, SERVICE_OBSERVATION_STALE_SECONDS).unwrap();
    assert!(!matches!(
        run(&mut tx, command(host, deadline - 1, None, ready(3))),
        Applied::Rejected(_)
    ));
    assert_eq!(
        run(&mut tx, command(host, deadline, None, ready(4))),
        Applied::Rejected(ErrorCode::PermanentReportStale)
    );
}

fn observed_service(check: Option<HealthCheck>) -> (MemoryTransaction, Actor, PermanentWork) {
    observed_service_with(check, true)
}

fn observed_service_with(
    check: Option<HealthCheck>,
    second_check: bool,
) -> (MemoryTransaction, Actor, PermanentWork) {
    let (mut tx, owner, work) = service_probe_fixture_with(check, second_check);
    for (serial, update) in [
        (4, PermanentRunUpdate::Track { retiring: false }),
        (
            5,
            PermanentRunUpdate::MarkDispatched {
                operation_id: id(1_001),
                unstarted: true,
            },
        ),
        (6, running_observation(1, true)),
    ] {
        assert!(!matches!(
            run(
                &mut tx,
                command(
                    Actor::Node(HOST),
                    serial,
                    None,
                    Mutation::UpdatePermanentRun { work, update }
                )
            ),
            Applied::Rejected(_)
        ));
    }
    (tx, owner, work)
}

fn running_observation(sequence: Version, ready: bool) -> PermanentRunUpdate {
    PermanentRunUpdate::Observe(PermanentObservation {
        sequence,
        exits: 0,
        restarts: 0,
        uncertain_if_live: false,
        state: PermanentObservationState::Running { ready },
    })
}

fn unmetered_report(mutation: Mutation) -> Command {
    let mut prepared = command(Actor::Node(HOST), 99, None, mutation);
    prepared.operation = None;
    Command::V2(prepared)
}

fn report_without_receipt(tx: &mut MemoryTransaction, mutation: Mutation) -> Applied {
    let Outcome::V1(applied) = apply(tx, unmetered_report(mutation)).unwrap();
    applied
}

fn service_endpoint_page(tx: &MemoryTransaction, object: Object) -> ServiceEndpointPage {
    let View::ServiceEndpoints(page) = read_as(
        tx,
        Actor::Node(CONTROL),
        QueryKind::ServiceEndpoints {
            object,
            consumer: None,
            after: None,
            limit: 1,
        },
    )
    .unwrap() else {
        panic!("no endpoint view")
    };
    page
}

#[test]
fn service_heartbeat_extends_expiry_without_changing_edit_version() {
    let (mut tx, owner, work) = observed_service(None);
    let version = permanent::row(&tx, work.object)
        .unwrap_or_else(|_| panic!("missing service"))
        .version;
    let before = service_endpoint_page(&tx, work.object);
    assert_eq!(before.items[0].valid_until, before.clock + 25);
    maintenance::advance(&mut tx, before.clock + 1).unwrap();
    let pinned = service_endpoint_page(&tx, work.object);
    report_without_receipt(
        &mut tx,
        Mutation::UpdatePermanentRun {
            work,
            update: running_observation(2, true),
        },
    );
    let refreshed = service_endpoint_page(&tx, work.object);
    assert_eq!(refreshed.clock, pinned.clock);
    assert_eq!(refreshed.revision, pinned.revision);
    assert_eq!(
        refreshed.items[0].valid_until,
        pinned.items[0].valid_until + 1
    );
    resource_reply(run(
        &mut tx,
        command(
            owner,
            8,
            Some(version),
            Mutation::EditPermanent {
                object: work.object,
                patch: serde_json::json!({"name":"renamed"}),
                manager: PermanentManager::Direct,
            },
        ),
    ));
}

#[test]
fn service_freshness_keeps_the_issuer_margin_and_expires_at_the_boundary() {
    let (mut tx, _, work) = observed_service(Some(HealthCheck {
        port: "status".into(),
        interval_seconds: 1,
        timeout_seconds: 1,
        success_threshold: 2,
        failure_threshold: 1,
    }));
    let at = maintenance::clock(&tx).unwrap().at;
    let probe = |tx: &mut MemoryTransaction, sequence| {
        for container in 0..2 {
            let result = report_without_receipt(
                tx,
                Mutation::ReportServiceProbe {
                    work,
                    report: ServiceProbeReport {
                        version: 1,
                        container,
                        sequence,
                        passed: true,
                    },
                },
            );
            assert!(!matches!(result, Applied::Rejected(_)), "{result:?}");
        }
    };
    probe(&mut tx, 1);
    assert!(service_endpoint_page(&tx, work.object).items.is_empty());
    let mut at_boundary = tx.clone();

    // A probe shares the 15-second minimum lifetime and ten-second margin.
    maintenance::advance(&mut tx, at + 24).unwrap();
    probe(&mut tx, 2);
    let page = service_endpoint_page(&tx, work.object);
    assert_eq!(page.items.len(), 1);
    // The fresh probe also refreshes the running observation.
    assert_eq!(page.items[0].valid_until, at + 49);
    maintenance::advance(&mut tx, at + 48).unwrap();
    assert_eq!(service_endpoint_page(&tx, work.object).items.len(), 1);
    maintenance::advance(&mut tx, at + 49).unwrap();
    assert!(service_endpoint_page(&tx, work.object).items.is_empty());

    // Exactly at the probe deadline, the old success cannot count toward
    // the two successes required for readiness.
    maintenance::advance(&mut at_boundary, at + 20).unwrap();
    report_without_receipt(
        &mut at_boundary,
        Mutation::UpdatePermanentRun {
            work,
            update: running_observation(2, true),
        },
    );
    maintenance::advance(&mut at_boundary, at + 25).unwrap();
    probe(&mut at_boundary, 2);
    assert!(service_endpoint_page(&at_boundary, work.object)
        .items
        .is_empty());
    maintenance::advance(&mut at_boundary, at + 26).unwrap();
    probe(&mut at_boundary, 3);
    assert_eq!(
        service_endpoint_page(&at_boundary, work.object).items.len(),
        1
    );
}

#[test]
fn frozen_clock_repeated_run_observations_do_not_write_state() {
    let (mut tx, _, work) = observed_service(None);
    let budget = ReceiptBudget::Observation(HOST);
    let now = maintenance::clock(&tx).unwrap().at;
    fill_budget(&mut tx, budget, now);
    // Check the full 60,000-receipt fixture once. Each duplicate must
    // leave it untouched, so trap writes instead of rescanning every row.
    assert_invariants(&tx, &"full observation budget");
    let mut read_only = Counted {
        rows: &tx,
        object_rows: Cell::new(0),
        change_rows: Cell::new(0),
    };
    for sequence in 2..=2_001 {
        let report = unmetered_report(Mutation::UpdatePermanentRun {
            work,
            update: running_observation(sequence, true),
        });
        assert_eq!(
            super::super::apply(&mut read_only, report).unwrap(),
            Outcome::V1(Applied::Empty)
        );
    }
    assert!(matches!(
        report_without_receipt(
            &mut tx,
            Mutation::UpdatePermanentRun {
                work,
                update: running_observation(2_002, false),
            }
        ),
        Applied::Resource(_)
    ));
    assert!(service_endpoint_page(&tx, work.object).items.is_empty());
}

#[test]
fn frozen_clock_probe_failures_can_withdraw_but_cannot_flap() {
    let (mut tx, _, work) = observed_service(Some(HealthCheck {
        port: "status".into(),
        interval_seconds: 10,
        timeout_seconds: 2,
        success_threshold: 1,
        failure_threshold: 2,
    }));
    let probe = |container, sequence, passed| Mutation::ReportServiceProbe {
        work,
        report: ServiceProbeReport {
            version: 1,
            container,
            sequence,
            passed,
        },
    };
    report_without_receipt(&mut tx, probe(0, 1, true));
    report_without_receipt(&mut tx, probe(1, 1, true));
    let before = service_endpoint_page(&tx, work.object);
    assert_eq!(before.items.len(), 1);
    assert_eq!(
        report_without_receipt(&mut tx, probe(0, 2, false)),
        Applied::Empty
    );
    let pending = service_endpoint_page(&tx, work.object);
    assert_eq!(pending, before);
    assert!(matches!(
        report_without_receipt(&mut tx, probe(0, 3, false)),
        Applied::Resource(_)
    ));
    let withdrawn = service_endpoint_page(&tx, work.object);
    assert_eq!(withdrawn.clock, before.clock);
    assert!(withdrawn.revision > before.revision && withdrawn.items.is_empty());
    let before_repeats = tx.clone();
    for (sequence, passed) in [(4, false), (5, true), (6, false)] {
        assert_eq!(
            report_without_receipt(&mut tx, probe(0, sequence, passed)),
            Applied::Rejected(ErrorCode::PermanentReportStale)
        );
    }
    assert!(tx == before_repeats);
}

fn service_health_records(tx: &MemoryTransaction) -> usize {
    tx.rows()
        .keys()
        .filter(|key| matches!(key, RecordKey::ServiceHealth(_)))
        .count()
}

fn delete_service(tx: &mut MemoryTransaction, owner: Actor, object: Object, seq: u64) -> Applied {
    let version = stored(tx, object).version;
    resource_reply(run(
        tx,
        command(
            owner,
            seq,
            Some(version),
            Mutation::DeletePermanent { object },
        ),
    ));
    run(
        tx,
        command(
            Actor::Node(CONTROL),
            seq + 1,
            None,
            Mutation::ConfirmPermanentRemoval { object },
        ),
    )
}

fn remove_host(tx: &mut MemoryTransaction, seq: u64, force: bool) {
    let version = fixture_node(tx, HOST).version;
    assert_eq!(
        run(
            tx,
            command(
                fixture().1,
                seq,
                Some(version),
                Mutation::RemoveNode { node: HOST, force }
            ),
        ),
        Applied::Empty
    );
}

fn fence_and_unassign(tx: &mut MemoryTransaction, work: PermanentWork, seq: u64) {
    assert_eq!(
        run(
            tx,
            command(
                Actor::Node(CONTROL),
                seq,
                None,
                Mutation::FencePermanentExecution {
                    object: work.object,
                    replica: 0,
                    permit_id: work.permit.id,
                },
            ),
        ),
        Applied::Empty
    );
    let expected_revision = mutation::node_ledger(tx, HOST.node_id).unwrap().revision;
    let unassigned = run(
        tx,
        command(
            Actor::Node(CONTROL),
            seq + 1,
            None,
            Mutation::Unassign {
                node: HOST,
                expected_revision,
                workload_id: permanent_assignment(work.object, 0),
            },
        ),
    );
    assert!(
        !matches!(unassigned, Applied::Rejected(_)),
        "{unassigned:?}"
    );
}

/// A deleted service whose fenced execution still owes engine cleanup on
/// HOST: a cleanup run that keeps the execution's health record.
fn service_cleanup_run() -> (MemoryTransaction, PermanentWork) {
    let (mut tx, owner, work) = observed_service(None);
    fence_and_unassign(&mut tx, work, 10);
    assert_eq!(
        delete_service(&mut tx, owner, work.object, 12),
        Applied::Empty
    );
    assert!(matches!(
        read_as(
            &tx,
            Actor::Node(HOST),
            QueryKind::PermanentCleanupRun { work }
        ),
        Ok(View::PermanentCleanupRun { .. })
    ));
    assert_eq!(service_health_records(&tx), 1);
    (tx, work)
}

#[test]
fn node_reenrolment_and_removal_drop_service_health_records() {
    // Force removal keeps the tracked run, which still owes its resource stop
    // proof. Once the node is gone the run is obsolete, and pruning it drops
    // the run's health record.
    let (mut tx, owner, work) = observed_service(None);
    assert_eq!(service_health_records(&tx), 1);
    remove_host(&mut tx, 9, true);
    assert_eq!(service_health_records(&tx), 1);
    // The fence is the removal's stop proof for the slot.
    fence_and_unassign(&mut tx, work, 10);
    assert_eq!(
        delete_service(&mut tx, owner, work.object, 11),
        Applied::Empty
    );
    assert_run_pruned(&tx, work);
    assert_eq!(service_health_records(&tx), 0);

    // Removing the node drops its cleanup runs and their health records.
    let (mut tx, work) = service_cleanup_run();
    remove_host(&mut tx, 20, false);
    assert_run_pruned(&tx, work);
    assert_eq!(service_health_records(&tx), 0);

    // So does re-enrolment, for a removal recorded before removal pruned
    // the cleanup index.
    let (mut tx, work) = service_cleanup_run();
    let mut node = fixture_node(&tx, HOST);
    node.cluster.state = NodeState::Removed;
    put_node(&mut tx, node);
    let actor = token(&mut tx, 40, JoinTokenState::Available, 1000);
    let claimed = run(
        &mut tx,
        command(actor, 21, None, join_claim(HOST.node_id, "new-host-key")),
    );
    assert!(
        matches!(&claimed, Applied::Resource(Resource::Node(node))
            if node.cluster.incarnation == HOST.incarnation + 1),
        "{claimed:?}"
    );
    assert_run_pruned(&tx, work);
    assert_eq!(service_health_records(&tx), 0);
}

#[test]
fn cleanup_run_samples_are_paced_by_the_committed_clock() {
    let (mut tx, work) = service_cleanup_run();
    let cleanup = |tx: &MemoryTransaction| {
        let Ok(View::PermanentCleanupRun { run, revision, .. }) = read_as(
            tx,
            Actor::Node(HOST),
            QueryKind::PermanentCleanupRun { work },
        ) else {
            panic!("missing cleanup run")
        };
        (run, revision)
    };
    let stopped = |sequence| {
        PermanentRunUpdate::Observe(PermanentObservation {
            sequence,
            exits: 0,
            restarts: 0,
            uncertain_if_live: false,
            state: PermanentObservationState::Stopped,
        })
    };
    let observe = |tx: &mut MemoryTransaction, seq, sequence| {
        let (_, revision) = cleanup(tx);
        run(
            tx,
            command(
                Actor::Node(HOST),
                seq,
                Some(revision),
                Mutation::UpdatePermanentRun {
                    work,
                    update: stopped(sequence),
                },
            ),
        )
    };
    let (before, _) = cleanup(&tx);
    let sequence = before.sample.map_or(0, |sample| sample.sequence);
    assert!(matches!(
        observe(&mut tx, 30, sequence + 1),
        Applied::PermanentReceipt { .. }
    ));
    let (accepted, revision) = cleanup(&tx);
    // A repeated sample in the same committed second writes nothing.
    // Earlier command times leave the committed clock where it is.
    assert_eq!(observe(&mut tx, 29, sequence + 2), Applied::Empty);
    assert_eq!(cleanup(&tx), (accepted, revision));
    let now = maintenance::clock(&tx).unwrap().at;
    maintenance::advance(&mut tx, now + 1).unwrap();
    assert!(matches!(
        observe(&mut tx, 28, sequence + 3),
        Applied::PermanentReceipt { .. }
    ));
    assert_eq!(
        cleanup(&tx).0.sample.map(|sample| sample.sequence),
        Some(sequence + 3)
    );
}

/// One host report channel for one execution, as the executor drives it:
/// a report every `cadence` seconds carries an unacknowledged probe result
/// still inside its report window (interval plus timeout), from the checked
/// container with the most unreported results, otherwise a running sample.
/// Each container probes every interval and holds an unreported result for
/// at most one interval.
struct ReportChannel {
    checked: usize,
    interval: u16,
    timeout: u16,
    cadence: std::ops::RangeInclusive<u64>,
}

/// Drive real control with `channel` for six minutes of committed time and
/// read the endpoint page every second. Returns the last report time.
fn drive_report_channel(seed: u64, channel: &ReportChannel) -> (MemoryTransaction, u64, Object) {
    eprintln!(
        "report channel seed {seed} checked {} interval {} timeout {} cadence {:?}",
        channel.checked, channel.interval, channel.timeout, channel.cadence
    );
    let (mut tx, _, work) = observed_service_with(
        Some(HealthCheck {
            port: "status".into(),
            interval_seconds: channel.interval,
            timeout_seconds: channel.timeout,
            success_threshold: 2,
            failure_threshold: 2,
        }),
        channel.checked == 2,
    );
    let mut rng = Rng(seed);
    let interval = u64::from(channel.interval);
    let window = interval + u64::from(channel.timeout);
    let (low, high) = (*channel.cadence.start(), *channel.cadence.end());
    let start = maintenance::clock(&tx).unwrap().at + 1;
    let mut samples = [(0, 0); 2];
    let mut acknowledged = [0; 2];
    let mut next_probe = [start + rng.next(interval), start + rng.next(interval)];
    let mut running = 1;
    let mut next_report = start + rng.next(high);
    let mut last_report = start;
    let mut ready_at = None;
    let mut least = u64::MAX;
    for now in start..start + 360 {
        maintenance::advance(&mut tx, now).unwrap();
        for container in 0..channel.checked {
            let (sequence, at) = samples[container];
            let held = sequence > acknowledged[container] && now - at <= interval;
            if now >= next_probe[container] && !held {
                samples[container] = (sequence + 1, now);
                next_probe[container] = now + interval;
            }
        }
        if now >= next_report {
            let pending = (0..channel.checked)
                .filter(|&container| {
                    let (sequence, at) = samples[container];
                    sequence > acknowledged[container] && now - at <= window
                })
                .max_by_key(|&container| {
                    let (sequence, at) = samples[container];
                    (sequence - acknowledged[container], std::cmp::Reverse(at))
                });
            let mutation = if let Some(container) = pending {
                acknowledged[container] = samples[container].0;
                Mutation::ReportServiceProbe {
                    work,
                    report: ServiceProbeReport {
                        version: 1,
                        container: container as u16,
                        sequence: samples[container].0,
                        passed: true,
                    },
                }
            } else {
                running += 1;
                Mutation::UpdatePermanentRun {
                    work,
                    update: running_observation(running, true),
                }
            };
            let applied = report_without_receipt(&mut tx, mutation);
            assert!(
                !matches!(applied, Applied::Rejected(_)),
                "seed {seed} at {now}: {applied:?}"
            );
            last_report = now;
            next_report = now + low + rng.next(high - low + 1);
        }
        let page = service_endpoint_page(&tx, work.object);
        match (page.items.first(), ready_at) {
            (Some(_), None) => ready_at = Some(now),
            (None, None) => assert!(now < start + 60, "seed {seed}: never ready"),
            (None, Some(since)) => {
                panic!("seed {seed}: replica ready since {since} withdrawn at {now}")
            }
            // A host reads at least once a second and serves until the read
            // plus `valid_until - clock - margin`. One more second is slack.
            (Some(item), Some(_)) => {
                least = least.min(item.valid_until - page.clock);
                assert!(
                    item.valid_until - page.clock >= SERVICE_ENDPOINT_CONSUMER_MARGIN_SECONDS + 2,
                    "seed {seed} at {now}: {} seconds left",
                    item.valid_until - page.clock
                )
            }
        }
    }
    eprintln!(
        "least host window {} s",
        least - SERVICE_ENDPOINT_CONSUMER_MARGIN_SECONDS
    );
    (tx, last_report, work.object)
}

#[test]
fn a_healthy_replica_stays_resolvable_at_every_host_report_cadence() {
    // A cadence of up to seven seconds covers a host with eight running
    // executions; a quiet host reports about every three seconds. Checked
    // containers share their execution's channel, so two of them each get
    // a result through at most every other report.
    for (index, channel) in [
        ReportChannel {
            checked: 1,
            interval: 5,
            timeout: 3,
            cadence: 2..=7,
        },
        ReportChannel {
            checked: 1,
            interval: 1,
            timeout: 1,
            cadence: 2..=7,
        },
        ReportChannel {
            checked: 1,
            interval: 30,
            timeout: 5,
            cadence: 2..=7,
        },
        ReportChannel {
            checked: 2,
            interval: 5,
            timeout: 3,
            cadence: 2..=5,
        },
        ReportChannel {
            checked: 2,
            interval: 1,
            timeout: 1,
            cadence: 2..=5,
        },
    ]
    .iter()
    .enumerate()
    {
        for seed in 0..8 {
            let seed = seed + 1_000 * index as u64;
            let (mut tx, last, object) = drive_report_channel(seed, channel);
            // Silence: the host window closes within the running lifetime
            // plus issuer margin less the consumer margin, and control
            // withdraws the row by time no later than the issuer deadline.
            let host_bound =
                last + SERVICE_OBSERVATION_STALE_SECONDS + 2 * u64::from(CLOCK_TICK_CAP)
                    - SERVICE_ENDPOINT_CONSUMER_MARGIN_SECONDS;
            for now in last + 1..last + 60 {
                maintenance::advance(&mut tx, now).unwrap();
                let page = service_endpoint_page(&tx, object);
                let open = page.items.first().is_some_and(|item| {
                    item.valid_until - page.clock > SERVICE_ENDPOINT_CONSUMER_MARGIN_SECONDS
                });
                assert!(
                    !open || now < host_bound,
                    "seed {seed}: host window open at {now}, last report {last}"
                );
                if now >= last + SERVICE_OBSERVATION_STALE_SECONDS + 2 * u64::from(CLOCK_TICK_CAP) {
                    assert!(page.items.is_empty(), "seed {seed}: row kept at {now}");
                }
            }
        }
    }
}

#[path = "remote_service_tests.rs"]
mod remote_service_tests;
