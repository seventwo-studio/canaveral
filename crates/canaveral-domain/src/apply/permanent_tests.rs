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
            volumes: vec![VolumeRef { id: id(991) }],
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
        assert!(created
            .conditions
            .contains(&PermanentCondition::ReferenceUnresolved));
        assert_eq!(created.spec, spec);
        assert_eq!(
            read_resource(&tx, operator, object),
            Err(ErrorCode::NotFound)
        );
        let edit = |spec: PermanentSpec, manager| Mutation::EditPermanent {
            object,
            spec: Box::new(spec),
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
            Applied::Rejected(ErrorCode::VersionConflict)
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
            .contains(&PermanentCondition::ManagementDrift));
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
            Applied::Empty
        );
        let report = ReplicaReport {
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
            .contains(&PermanentCondition::ReadinessPending));
        let report = ReplicaReport {
            sequence: 2,
            ..report
        };
        let ready = command(Actor::Node(HOST), 16, None, mutation(report.clone()));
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
        assert!(unhealthy.conditions.contains(&PermanentCondition::NotReady));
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
            .contains(&PermanentCondition::DeletionPending));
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
        let stopped = resource_reply(run(
            &mut tx,
            command(
                Actor::Node(HOST),
                19,
                None,
                mutation(ReplicaReport {
                    sequence: 1,
                    generation: desired.generation,
                    state: ReplicaState::Stopped,
                    stop_evidence: Some(StopEvidence::AbsenceConfirmed),
                    ..report
                }),
            ),
        ));
        assert!(stopped.version > deleting.version);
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
    for seed in [107, 108, 109, 110] {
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
                        (
                            owner,
                            Some(before.version),
                            Mutation::EditPermanent {
                                object,
                                spec: Box::new(spec),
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
                    .map(|value| value.spec.charge().count)
                    .sum::<u32>();
                assert_eq!(permanent::usage(&tx, scope).unwrap().count, expected);
                assert!(expected <= 8);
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

#[test]
fn permanent_project_list_and_watch_are_bounded_at_scale() {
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
fn generated_host_report_sequences_reject_stale_versions_without_changes() {
    for seed in [481, 482, 483] {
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
            Applied::Empty
        );
        let mut last_sequence = 0;
        for index in 3..35 {
            let sequence = 1 + rng.next(32);
            let generation = 1 + rng.next(2);
            let report = ReplicaReport {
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
