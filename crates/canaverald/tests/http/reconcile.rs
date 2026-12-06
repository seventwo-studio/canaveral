use super::*;
use canaverald::{
    reconcile::{ExecutionPath, ReconcileError, ReconcileStep, Reconciler},
    workload_host::{
        DriverFault, DriverObservation, DriverOperation, DriverState, DriverStep, Execution,
        OperationStatus, WorkloadDriver,
    },
};

#[derive(Clone, Copy, serde::Deserialize, serde::Serialize)]
enum Fault {
    LostReply,
    RefuseBeforeEffect,
    Indeterminate,
}

#[derive(serde::Deserialize, serde::Serialize)]
struct Engine {
    state: DriverState,
    exits: u32,
    restarts: u32,
    calls: Vec<DriverOperation>,
    observations: Vec<Option<DriverOperation>>,
    fault: Option<(DriverStep, Fault)>,
    unknown: Option<DriverOperation>,
}

impl Default for Engine {
    fn default() -> Self {
        Self {
            state: DriverState::Absent,
            exits: 0,
            restarts: 0,
            calls: Vec::new(),
            observations: Vec::new(),
            fault: None,
            unknown: None,
        }
    }
}

#[derive(Clone, Default)]
struct Fake(Arc<Mutex<std::collections::BTreeMap<Version, Engine>>>);

impl Fake {
    fn change(&self, execution: Execution, action: impl FnOnce(&mut Engine)) {
        action(
            self.0
                .lock()
                .unwrap()
                .entry(execution.permit.id)
                .or_default(),
        );
    }

    fn perform(&self, operation: DriverOperation) -> Result<(), DriverFault> {
        let mut result = Ok(());
        self.change(operation.execution, |engine| {
            assert!(
                !engine.calls.contains(&operation),
                "duplicated engine effect"
            );
            let fault = engine.fault.filter(|(step, _)| *step == operation.step);
            if fault.is_some() {
                engine.fault = None;
                result = Err(DriverFault);
            }
            match fault {
                Some((_, Fault::RefuseBeforeEffect)) => return,
                Some((_, Fault::Indeterminate)) => {
                    engine.unknown = Some(operation);
                    return;
                }
                _ => {}
            }
            engine.calls.push(operation);
            engine.state = match operation.step {
                DriverStep::Create => {
                    assert_eq!(engine.state, DriverState::Absent);
                    DriverState::Stopped
                }
                DriverStep::Start => {
                    assert!(matches!(
                        engine.state,
                        DriverState::Stopped | DriverState::Exited { .. }
                    ));
                    if engine.exits != 0 {
                        engine.restarts += 1;
                    }
                    DriverState::Running { ready: true }
                }
                DriverStep::Stop => {
                    assert!(matches!(
                        engine.state,
                        DriverState::Running { .. } | DriverState::Exited { .. }
                    ));
                    DriverState::Stopped
                }
                DriverStep::Destroy => {
                    assert!(matches!(
                        engine.state,
                        DriverState::Stopped | DriverState::Exited { .. }
                    ));
                    DriverState::Absent
                }
            };
        });
        result
    }
}

impl WorkloadDriver for Fake {
    async fn observe(
        &mut self,
        execution: Execution,
        pending: Option<DriverOperation>,
    ) -> Result<DriverObservation, DriverFault> {
        let mut result = None;
        self.change(execution, |engine| {
            engine.observations.push(pending);
            let resolution = if pending.is_some() && pending == engine.unknown {
                OperationStatus::Indeterminate
            } else if pending.is_some_and(|operation| engine.calls.contains(&operation)) {
                OperationStatus::Applied
            } else {
                OperationStatus::NotApplied
            };
            result = Some(DriverObservation {
                state: engine.state.clone(),
                pending: resolution,
                exits: engine.exits,
                restarts: engine.restarts,
            });
        });
        Ok(result.unwrap())
    }

    async fn create(
        &mut self,
        operation: DriverOperation,
        _: &PermanentSpec,
    ) -> Result<(), DriverFault> {
        self.perform(operation)
    }

    async fn start(&mut self, operation: DriverOperation) -> Result<(), DriverFault> {
        self.perform(operation)
    }

    async fn stop(&mut self, operation: DriverOperation) -> Result<(), DriverFault> {
        self.perform(operation)
    }

    async fn destroy(&mut self, operation: DriverOperation) -> Result<(), DriverFault> {
        self.perform(operation)
    }
}

async fn commit(
    store: &impl Store,
    actor: Actor,
    mutation: Mutation,
    if_match: Option<Version>,
) -> Applied {
    let Outcome::V1(outcome) = store
        .propose(Command::V2(CommandV2 {
            actor,
            at: time(),
            if_match,
            operation: Some(Operation {
                id: Uuid::new_v4(),
                fingerprint: Fingerprint::of(b"reconcile fixture"),
            }),
            mutation,
        }))
        .await
        .unwrap();
    assert!(!matches!(outcome, Applied::Rejected(_)), "{outcome:?}");
    outcome
}

async fn seed_local(
    store: &impl Store,
    installation_id: Uuid,
    node_id: Uuid,
    vm: bool,
    cpu: u64,
) -> (NodeActor, Actor, Object) {
    let setup = credential(CredentialKind::Setup);
    let account_id = verifier(CredentialKind::Setup, &setup).setup_account_id();
    let Applied::Resource(Resource::Node(local)) = commit(
        store,
        Actor::Internal,
        Mutation::Initialise {
            installation_id,
            node_id,
            installation_name: "Canaveral".into(),
            node_name: "fixture".into(),
            inventory: NodeInventory {
                platform: HostPlatform::Linux,
                architecture: "aarch64".into(),
                logical_cpus: 2,
                memory_bytes: 4096,
                disk: None,
                os_name: None,
                os_version: None,
                health: None,
                gpu_memory_bytes: None,
                virtualisation: None,
                reported_at: time(),
            },
            operator_setup: grant(1, &setup, time() + 1800),
        },
        None,
    )
    .await
    else {
        panic!("no local node");
    };
    let node = NodeActor {
        node_id,
        incarnation: local.cluster.incarnation,
    };
    static HASH: OnceLock<PasswordHash> = OnceLock::new();
    commit(
        store,
        Actor::Setup(verifier(CredentialKind::Setup, &setup)),
        Mutation::RedeemSetup {
            account_id,
            display_name: "fixture".into(),
            password: HASH
                .get_or_init(|| PasswordHash::prepare(PASSWORD).unwrap())
                .clone(),
        },
        None,
    )
    .await;
    let token = credential(CredentialKind::Session);
    let verifier = verifier(CredentialKind::Session, &token);
    let owner = Actor::Session(verifier);
    commit(
        store,
        Actor::Internal,
        Mutation::SignIn {
            account_id,
            checked_version: 1,
            session_id: id(2),
            verifier,
            expires_at: time() + 1800,
        },
        None,
    )
    .await;
    let project = ProjectScope {
        organisation_id: id(3),
        project_id: id(4),
    };
    commit(
        store,
        owner,
        Mutation::CreateOrganisation {
            organisation_id: project.organisation_id,
            name: "fixture".into(),
            first_owner_id: id(5),
            setup: None,
        },
        None,
    )
    .await;
    commit(
        store,
        owner,
        Mutation::CreateProject {
            project,
            name: "fixture".into(),
            first_owner_id: id(6),
        },
        None,
    )
    .await;
    commit(
        store,
        owner,
        Mutation::ConfigureNode {
            node,
            name: None,
            roles: Some(NodeRoles {
                control: true,
                host: if vm {
                    [HostRole::Vm, HostRole::Container].into()
                } else {
                    Default::default()
                },
            }),
            tenancy: Some(NodeTenancy::Dedicated {
                organisation_id: project.organisation_id,
            }),
            budgets: Some(NodeBudgets {
                permanent: Resources {
                    cpu_millicores: cpu,
                    ..Resources::default()
                },
                ..Default::default()
            }),
        },
        Some(local.version),
    )
    .await;
    let object = Object {
        id: id(4000),
        collection: Collection::Permanent {
            project,
            resource_kind: PermanentKind::Vm,
        },
    };
    (node, owner, object)
}

struct ReconcileFixture {
    store: MemoryStore,
    owner: Actor,
    node: NodeActor,
    object: Object,
    directory: tempfile::TempDir,
    fake: Fake,
}

impl ReconcileFixture {
    async fn build(vm: bool, cpu: u64) -> Self {
        let store = MemoryStore::default();
        let (node, owner, object) = seed_local(&store, id(100), id(101), vm, cpu).await;
        Self {
            store,
            owner,
            node,
            object,
            directory: tempfile::tempdir().unwrap(),
            fake: Fake::default(),
        }
    }

    fn reconciler(&self) -> Reconciler<Fake> {
        Reconciler::new(
            self.node,
            self.directory.path().join("journal"),
            self.fake.clone(),
        )
    }

    async fn create(&self, spec: PermanentSpec) {
        proposal(
            &self.store,
            self.owner,
            Mutation::CreatePermanent {
                object: self.object,
                spec: Box::new(spec),
                manager: PermanentManager::Direct,
            },
            None,
            time(),
        )
        .await;
    }

    async fn read(&self, kind: QueryKind) -> Result<View, ErrorCode> {
        self.store
            .read(Query {
                actor: Actor::Node(self.node),
                at: 0,
                kind,
            })
            .await
            .unwrap()
            .map(|view| view.value)
    }

    async fn view(&self) -> Option<PermanentExecution> {
        match self
            .read(QueryKind::PermanentExecution {
                object: self.object,
                replica: 0,
            })
            .await
        {
            Ok(View::PermanentExecution(view)) => Some(*view),
            Err(ErrorCode::NotFound) => None,
            _ => panic!("execution view missing"),
        }
    }

    async fn grant(&self, controller: &mut Reconciler<Fake>) -> Execution {
        for _ in 0..15 {
            if let Some(permit) = self.view().await.unwrap().permit {
                return Execution {
                    object: self.object,
                    replica: 0,
                    permit,
                };
            }
            let step = controller.step(&self.store).await.unwrap();
            assert!(
                !matches!(step, ReconcileStep::PlacementBlocked(_)),
                "{step:?}"
            );
        }
        panic!("no grant");
    }

    async fn passes(&self, controller: &mut Reconciler<Fake>, count: usize) {
        for _ in 0..count {
            controller.step(&self.store).await.unwrap();
        }
    }

    async fn delete(&self) {
        proposal(
            &self.store,
            self.owner,
            Mutation::DeletePermanent {
                object: self.object,
            },
            Some(self.view().await.unwrap().resource.version),
            time(),
        )
        .await;
    }
}

#[tokio::test]
async fn local_reconciliation_replays_and_cleans_up_with_a_restarted_controller() {
    let f = ReconcileFixture::build(true, 100).await;
    f.create(permanent_spec(PermanentKind::Vm)).await;
    let grant = f.grant(&mut f.reconciler()).await;
    f.fake.change(grant, |engine| {
        engine.fault = Some((DriverStep::Start, Fault::LostReply))
    });
    for _ in 0..16 {
        f.reconciler().step(&f.store).await.unwrap();
    }
    let ready = f.view().await.unwrap();
    assert_eq!(ready.resource.observed[0].state, ReplicaState::Ready);
    assert_eq!(ready.permit, Some(grant.permit));
    f.fake.change(grant, |engine| {
        engine.state = DriverState::Running { ready: false }
    });
    f.passes(&mut f.reconciler(), 4).await;
    assert_eq!(
        f.view().await.unwrap().resource.observed[0].state,
        ReplicaState::NotReady
    );
    f.fake
        .change(grant, |engine| assert_eq!(engine.calls.len(), 2));

    f.delete().await;
    for _ in 0..16 {
        f.reconciler().step(&f.store).await.unwrap();
    }
    assert!(f.view().await.is_none());
    assert_eq!(
        f.read(QueryKind::AssignmentNode {
            workload_id: permanent_assignment(f.object, 0)
        })
        .await,
        Ok(View::AssignmentNode(None))
    );
    f.fake.change(grant, |engine| {
        assert_eq!(
            engine
                .calls
                .iter()
                .map(|call| call.step)
                .collect::<Vec<_>>(),
            [
                DriverStep::Create,
                DriverStep::Start,
                DriverStep::Stop,
                DriverStep::Destroy
            ]
        );
        assert_eq!(engine.state, DriverState::Absent);
        assert!(engine
            .observations
            .iter()
            .any(|op| *op == Some(engine.calls[1])));
    });
}

#[tokio::test]
async fn local_reconciliation_holds_each_uncertain_effect_until_cleared() {
    for step in [DriverStep::Start, DriverStep::Stop, DriverStep::Destroy] {
        let f = ReconcileFixture::build(true, 100).await;
        f.create(permanent_spec(PermanentKind::Vm)).await;
        let mut controller = f.reconciler();
        let grant = f.grant(&mut controller).await;
        if step != DriverStep::Start {
            f.passes(&mut controller, 12).await;
            f.delete().await;
        }
        f.fake.change(grant, |engine| {
            engine.fault = Some((step, Fault::Indeterminate))
        });
        f.passes(&mut controller, 10).await;
        let pending = controller.hold(grant).unwrap().unwrap();
        assert_eq!(pending.step, step);
        assert!(f.view().await.is_some());
        assert_eq!(
            f.read(QueryKind::AssignmentNode {
                workload_id: permanent_assignment(f.object, 0)
            })
            .await,
            Ok(View::AssignmentNode(Some(f.node)))
        );
        let mut restarted = f.reconciler();
        assert_eq!(restarted.hold(grant).unwrap(), Some(pending));
        f.fake.change(grant, |engine| engine.unknown = None);
        assert!(restarted.clear_hold(pending).unwrap());
        f.passes(&mut restarted, 16).await;
        if step == DriverStep::Start {
            assert_eq!(
                f.view().await.unwrap().resource.observed[0].state,
                ReplicaState::Ready
            );
        } else {
            assert!(f.view().await.is_none());
        }
        f.fake.change(grant, |engine| {
            assert!(engine.calls.contains(&pending));
            assert!(
                engine
                    .observations
                    .iter()
                    .filter(|op| **op == Some(pending))
                    .count()
                    >= 2
            );
        });
    }
}

#[tokio::test]
async fn protected_and_superseded_grants_cannot_dispatch() {
    let f = ReconcileFixture::build(true, 100).await;
    f.create(permanent_spec(PermanentKind::Vm)).await;
    let mut controller = f.reconciler();
    let grant = f.grant(&mut controller).await;
    assert!(matches!(
        controller
            .dispatch(&f.store, grant, ExecutionPath::FailoverProtected)
            .await,
        Err(ReconcileError::ProtectionUnavailable)
    ));
    f.fake.change(grant, |engine| {
        assert!(engine.calls.is_empty() && engine.observations.is_empty())
    });
    let stale = Execution {
        permit: ReportPermit {
            id: grant.permit.id + 1,
            ..grant.permit
        },
        ..grant
    };
    assert!(matches!(
        controller
            .dispatch(&f.store, stale, ExecutionPath::Local)
            .await,
        Err(ReconcileError::Rejected(ErrorCode::PermanentReportStale))
    ));
    f.fake.change(stale, |engine| {
        assert!(engine.calls.is_empty() && engine.observations.is_empty())
    });
    let wrong_generation = Execution {
        permit: ReportPermit {
            generation: grant.permit.generation + 1,
            ..grant.permit
        },
        ..grant
    };
    assert!(matches!(
        controller
            .dispatch(&f.store, wrong_generation, ExecutionPath::Local)
            .await,
        Err(ReconcileError::Rejected(ErrorCode::PermanentReportStale))
    ));
}

#[tokio::test]
async fn local_placement_propagates_architecture_role_and_capacity_denials() {
    for (has_role, cpu, architecture, expected) in [
        (true, 100, "x86_64", ErrorCode::ArchitectureMismatch),
        (false, 0, "aarch64", ErrorCode::NoRole),
        (true, 1, "aarch64", ErrorCode::InsufficientCpu),
    ] {
        let f = ReconcileFixture::build(has_role, cpu).await;
        let mut spec = permanent_spec(PermanentKind::Vm);
        let PermanentConfig::Vm(vm) = &mut spec.workload else {
            unreachable!()
        };
        vm.architecture = architecture.into();
        f.create(spec).await;
        assert_eq!(
            f.reconciler().step(&f.store).await.unwrap(),
            ReconcileStep::PlacementBlocked(expected)
        );
        assert!(f.view().await.unwrap().permit.is_none());
    }
}

#[tokio::test]
async fn observe_before_retry_and_seeded_restarts_keep_effects_and_capacity_consistent() {
    let f = ReconcileFixture::build(true, 100).await;
    f.create(permanent_spec(PermanentKind::Vm)).await;
    let mut controller = f.reconciler();
    let grant = f.grant(&mut controller).await;
    f.fake.change(grant, |engine| {
        engine.fault = Some((DriverStep::Start, Fault::RefuseBeforeEffect))
    });
    let mut seed: u64 = std::env::var("CANAVERAL_TEST_SEED")
        .ok()
        .map_or(37, |seed| seed.parse().expect("u64 seed"));
    eprintln!("reconciliation seed {seed}");
    let delete_at = 20 + seed % 5;
    let mut starts = 0;
    for turn in 0..80 {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
        if seed >> 63 != 0 {
            controller = f.reconciler();
        }
        if turn == delete_at {
            f.delete().await;
        }
        if turn >= delete_at && seed % 4 == 1 {
            f.fake.change(grant, |engine| {
                let step = match engine.state {
                    DriverState::Running { .. } => DriverStep::Stop,
                    DriverState::Stopped => DriverStep::Destroy,
                    _ => return,
                };
                engine.fault = Some((step, Fault::LostReply));
            });
        }
        let prior = f.view().await;
        controller.step(&f.store).await.unwrap();
        f.fake.change(grant, |engine| {
            assert!(
                engine
                    .calls
                    .iter()
                    .filter(|op| op.step == DriverStep::Start)
                    .count()
                    <= 1
            );
            if let Some(start) = engine.calls.iter().find(|op| op.step == DriverStep::Start) {
                assert!(engine.observations.contains(&Some(*start)));
                if starts == 0 {
                    let prior = prior.as_ref().unwrap();
                    assert!(prior.runnable);
                    assert_eq!(prior.permit, Some(start.execution.permit));
                    starts += 1;
                }
            }
        });
        if turn < delete_at {
            assert_eq!(
                f.read(QueryKind::AssignmentNode {
                    workload_id: permanent_assignment(f.object, 0)
                })
                .await,
                Ok(View::AssignmentNode(Some(f.node)))
            );
        }
    }
    assert_eq!(starts, 1);
    assert!(f.view().await.is_none());
    assert_eq!(
        f.read(QueryKind::AssignmentNode {
            workload_id: permanent_assignment(f.object, 0)
        })
        .await,
        Ok(View::AssignmentNode(None))
    );
}

#[tokio::test]
async fn stale_assignment_cannot_reserve_and_live_assignment_cannot_release() {
    let f = ReconcileFixture::build(true, 100).await;
    f.create(permanent_spec(PermanentKind::Vm)).await;
    let store = &f.store;
    let command = |sequence, mutation| {
        Command::V2(CommandV2 {
            actor: Actor::Node(f.node),
            at: 0,
            if_match: None,
            operation: Some(Operation {
                id: id(4500),
                fingerprint: Fingerprint::of(&[sequence]),
            }),
            mutation,
        })
    };
    let mutation = Mutation::AssignPermanent {
        object: f.object,
        replica: 0,
        generation: 2,
        node: f.node,
        expected_revision: 1,
    };
    let stale = command(0, mutation.clone());
    assert_eq!(
        store.propose(stale.clone()).await.unwrap(),
        Applied::Rejected(ErrorCode::PermanentReportStale).into()
    );
    assert_eq!(
        store.propose(stale).await.unwrap(),
        Applied::Rejected(ErrorCode::PermanentReportStale).into()
    );
    assert_eq!(
        store.propose(command(1, mutation)).await.unwrap(),
        Applied::Rejected(ErrorCode::OperationConflict).into()
    );
    let mut controller = f.reconciler();
    let grant = f.grant(&mut controller).await;
    let View::CapacityLedger(ledger) = store
        .read(Query {
            actor: Actor::Internal,
            at: 0,
            kind: QueryKind::CapacityLedger { node: f.node },
        })
        .await
        .unwrap()
        .unwrap()
        .value
    else {
        panic!("no ledger");
    };
    let workload_id = permanent_assignment(f.object, 0);
    let release = Command::V2(CommandV2 {
        actor: Actor::Node(f.node),
        at: 0,
        if_match: None,
        operation: Some(Operation {
            id: id(4501),
            fingerprint: Fingerprint::of(b"release"),
        }),
        mutation: Mutation::Unassign {
            node: f.node,
            expected_revision: ledger.revision,
            workload_id,
        },
    });
    assert_eq!(
        store.propose(release).await.unwrap(),
        Applied::Rejected(ErrorCode::PermanentBusy).into()
    );

    controller.set_draining(store, true).await.unwrap();
    for _ in 0..15 {
        if let Ok(View::AssignmentNode(None)) =
            f.read(QueryKind::AssignmentNode { workload_id }).await
        {
            break;
        }
        controller.step(store).await.unwrap();
    }
    assert_eq!(
        f.read(QueryKind::AssignmentNode { workload_id }).await,
        Ok(View::AssignmentNode(None))
    );
    f.fake
        .change(grant, |engine| assert!(engine.calls.is_empty()));
    let View::Resource(Resource::Node(node)) = store
        .read(Query {
            actor: Actor::Internal,
            at: 0,
            kind: QueryKind::LocalNode {
                node_id: f.node.node_id,
            },
        })
        .await
        .unwrap()
        .unwrap()
        .value
    else {
        panic!("no node");
    };
    proposal(
        store,
        f.owner,
        Mutation::ConfigureNode {
            node: f.node,
            name: None,
            roles: Some(NodeRoles {
                control: true,
                host: Default::default(),
            }),
            budgets: None,
            tenancy: None,
        },
        Some(node.version),
        time(),
    )
    .await;
    controller.set_draining(store, false).await.unwrap();
    assert!(matches!(
        controller
            .dispatch(store, grant, ExecutionPath::Local)
            .await,
        Err(ReconcileError::Rejected(ErrorCode::PermanentReportStale))
    ));
}

#[tokio::test]
async fn observed_container_exit_applies_restart_policy_and_backoff() {
    for (policy, failed, restarts) in [
        (RestartPolicy::Never, true, false),
        (RestartPolicy::OnFailure, false, false),
        (RestartPolicy::OnFailure, true, true),
        (RestartPolicy::Always, false, true),
    ] {
        let mut f = ReconcileFixture::build(true, 100).await;
        f.object.collection = Collection::Permanent {
            project: ProjectScope {
                organisation_id: id(3),
                project_id: id(4),
            },
            resource_kind: PermanentKind::Service,
        };
        let mut spec = permanent_spec(PermanentKind::Service);
        let PermanentConfig::Service(service) = &mut spec.workload else {
            unreachable!()
        };
        service.containers[0].restart_policy = policy;
        f.create(spec).await;
        let mut controller = f.reconciler();
        let grant = f.grant(&mut controller).await;
        f.passes(&mut controller, 12).await;
        f.fake.change(grant, |engine| {
            assert_eq!(engine.state, DriverState::Running { ready: true });
            engine.exits = 1;
            engine.state = DriverState::Exited {
                container: Some("web".into()),
                failed,
            };
        });
        f.passes(&mut controller, 8).await;
        f.fake
            .change(grant, |engine| assert_eq!(engine.restarts, 0));
        assert_eq!(
            f.view().await.unwrap().resource.observed[0].state,
            ReplicaState::NotReady
        );
        let View::Clock(at) = f
            .store
            .read(Query {
                actor: Actor::Internal,
                at: 0,
                kind: QueryKind::Clock,
            })
            .await
            .unwrap()
            .unwrap()
            .value
        else {
            panic!("no clock");
        };
        testing::tick_to(&f.store, at + 2).await;
        f.passes(&mut f.reconciler(), 10).await;
        f.fake.change(grant, |engine| {
            assert_eq!(engine.restarts, u32::from(restarts));
            let components = engine
                .calls
                .iter()
                .filter_map(|op| op.restart_container)
                .collect::<Vec<_>>();
            assert_eq!(components, if restarts { vec![0] } else { vec![] });
        });
    }
}

struct ProcessDriver {
    file: PathBuf,
    checkpoint: String,
}

impl ProcessDriver {
    fn load(&self, execution: Execution) -> Fake {
        let engine = match std::fs::read(&self.file) {
            Ok(bytes) => serde_json::from_slice(&bytes).unwrap(),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Engine::default(),
            Err(error) => panic!("read engine fixture: {error}"),
        };
        let fake = Fake::default();
        fake.change(execution, |saved| *saved = engine);
        fake
    }

    async fn operation(&self, operation: DriverOperation) -> Result<(), DriverFault> {
        if self.checkpoint == format!("before_{:?}", operation.step) {
            child_checkpoint().await;
        }
        let fake = self.load(operation.execution);
        let result = fake.perform(operation);
        fake.change(operation.execution, |engine| {
            use std::io::Write;
            let mut temporary =
                tempfile::NamedTempFile::new_in(self.file.parent().unwrap()).unwrap();
            temporary
                .write_all(&serde_json::to_vec(engine).unwrap())
                .unwrap();
            temporary.as_file().sync_all().unwrap();
            temporary.persist(&self.file).unwrap();
            std::fs::File::open(self.file.parent().unwrap())
                .unwrap()
                .sync_all()
                .unwrap();
        });
        if self.checkpoint == format!("after_{:?}", operation.step) {
            child_checkpoint().await;
        }
        result
    }
}

impl WorkloadDriver for ProcessDriver {
    async fn observe(
        &mut self,
        execution: Execution,
        pending: Option<DriverOperation>,
    ) -> Result<DriverObservation, DriverFault> {
        self.load(execution).observe(execution, pending).await
    }

    async fn create(
        &mut self,
        operation: DriverOperation,
        _: &PermanentSpec,
    ) -> Result<(), DriverFault> {
        self.operation(operation).await
    }

    async fn start(&mut self, operation: DriverOperation) -> Result<(), DriverFault> {
        self.operation(operation).await
    }

    async fn stop(&mut self, operation: DriverOperation) -> Result<(), DriverFault> {
        self.operation(operation).await
    }

    async fn destroy(&mut self, operation: DriverOperation) -> Result<(), DriverFault> {
        self.operation(operation).await
    }
}

const CHILD_DIRECTORY: &str = "CANAVERAL_RECONCILE_TEST_CHILD";
const CHILD_CHECKPOINT: &str = "CANAVERAL_RECONCILE_TEST_CHECKPOINT";

async fn child_checkpoint() -> ! {
    use std::io::Write;
    println!("reconcile-checkpoint");
    std::io::stdout().flush().unwrap();
    std::future::pending().await
}

fn durable_identity() -> canaveral_store::OpenOptions {
    canaveral_store::OpenOptions {
        installation_id: Some(id(100)),
        node_id: Some(id(101)),
    }
}

async fn inspect_execution(
    store: &impl Store,
    node: NodeActor,
    object: Object,
) -> Result<Box<PermanentExecution>, ErrorCode> {
    let view = store
        .read(Query {
            actor: Actor::Node(node),
            at: 0,
            kind: QueryKind::PermanentExecution { object, replica: 0 },
        })
        .await
        .unwrap()?
        .value;
    let View::PermanentExecution(view) = view else {
        panic!("wrong execution response");
    };
    Ok(view)
}

#[tokio::test]
async fn reconcile_process_child() {
    let Some(directory) = std::env::var_os(CHILD_DIRECTORY).map(PathBuf::from) else {
        return;
    };
    let checkpoint = std::env::var(CHILD_CHECKPOINT).unwrap();
    let node = NodeActor {
        node_id: id(101),
        incarnation: 1,
    };
    let object = Object {
        collection: Collection::Permanent {
            project: ProjectScope {
                organisation_id: id(3),
                project_id: id(4),
            },
            resource_kind: PermanentKind::Vm,
        },
        id: id(4000),
    };
    let store = canaveral_store::SqliteStore::open(directory.join("store.db"), durable_identity())
        .await
        .unwrap();
    let driver = ProcessDriver {
        file: directory.join("engine.json"),
        checkpoint: checkpoint.clone(),
    };
    let mut reconciler = Reconciler::new(node, directory.join("journal"), driver);
    for _ in 0..30 {
        let view = inspect_execution(&store, node, object).await;
        let reached = match (checkpoint.as_str(), &view) {
            ("desired", Ok(view)) => view.reservation.is_none(),
            ("assign", Ok(view)) => view.reservation.is_some(),
            ("permit", Ok(view)) => view.permit.is_some(),
            ("ready", Ok(view)) => view
                .resource
                .observed
                .iter()
                .any(|report| report.state == ReplicaState::Ready),
            ("stopped", Ok(view)) => view
                .resource
                .observed
                .iter()
                .any(|report| report.state == ReplicaState::Stopped),
            ("unassigned", Ok(view)) => {
                view.resource.state == PermanentState::Deleting && view.reservation.is_none()
            }
            ("removed", Err(ErrorCode::NotFound)) => true,
            _ => false,
        };
        if reached {
            child_checkpoint().await;
        }
        reconciler.step(&store).await.unwrap();
    }
    panic!("failed to reach {checkpoint}");
}

async fn kill_at(directory: &std::path::Path, at: &str) {
    use tokio::io::AsyncBufReadExt;
    let mut child = tokio::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "reconcile_cases::reconcile_process_child",
            "--nocapture",
        ])
        .env(CHILD_DIRECTORY, directory)
        .env(CHILD_CHECKPOINT, at)
        .stdout(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut output = tokio::io::BufReader::new(child.stdout.take().unwrap()).lines();
    tokio::time::timeout(Duration::from_secs(30), async {
        while let Some(line) = output.next_line().await.unwrap() {
            if line.contains("reconcile-checkpoint") {
                return;
            }
        }
        panic!("child exited before {at}");
    })
    .await
    .expect("child checkpoint timed out");
    child.kill().await.unwrap();
    assert!(!child.wait().await.unwrap().success());
}

#[tokio::test]
async fn durable_reconciliation_survives_sigkill_across_commit_dispatch_and_report() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let store = canaveral_store::SqliteStore::create(root.join("store.db"), durable_identity())
        .await
        .unwrap();
    let (node, owner, object) = seed_local(&store, id(100), id(101), true, 100).await;
    commit(
        &store,
        owner,
        Mutation::CreatePermanent {
            object,
            spec: Box::new(permanent_spec(PermanentKind::Vm)),
            manager: PermanentManager::Direct,
        },
        None,
    )
    .await;
    store.shutdown().await.unwrap();
    for at in [
        "desired",
        "assign",
        "permit",
        "before_Create",
        "after_Create",
        "before_Start",
        "after_Start",
        "ready",
    ] {
        kill_at(root, at).await;
    }

    let store = canaveral_store::SqliteStore::open(root.join("store.db"), durable_identity())
        .await
        .unwrap();
    let ready = inspect_execution(&store, node, object).await.unwrap();
    assert_eq!(ready.resource.observed[0].state, ReplicaState::Ready);
    commit(
        &store,
        owner,
        Mutation::DeletePermanent { object },
        Some(ready.resource.version),
    )
    .await;
    store.shutdown().await.unwrap();

    for at in [
        "before_Stop",
        "after_Stop",
        "before_Destroy",
        "after_Destroy",
        "stopped",
        "unassigned",
        "removed",
    ] {
        kill_at(root, at).await;
    }
    let engine: Engine =
        serde_json::from_slice(&std::fs::read(root.join("engine.json")).unwrap()).unwrap();
    assert_eq!(engine.state, DriverState::Absent);
    assert_eq!(
        engine
            .calls
            .iter()
            .map(|call| call.step)
            .collect::<Vec<_>>(),
        [
            DriverStep::Create,
            DriverStep::Start,
            DriverStep::Stop,
            DriverStep::Destroy
        ]
    );
    assert!(engine
        .calls
        .iter()
        .all(|call| call.execution.permit == ready.permit.unwrap()));
    let store = canaveral_store::SqliteStore::open(root.join("store.db"), durable_identity())
        .await
        .unwrap();
    assert_eq!(
        inspect_execution(&store, node, object).await,
        Err(ErrorCode::NotFound)
    );
    let View::AssignmentNode(assignment) = store
        .read(Query {
            actor: Actor::Node(node),
            at: 0,
            kind: QueryKind::AssignmentNode {
                workload_id: permanent_assignment(object, 0),
            },
        })
        .await
        .unwrap()
        .unwrap()
        .value
    else {
        panic!("no assignment query");
    };
    assert_eq!(assignment, None);
    store.shutdown().await.unwrap();
}

async fn attempt(
    store: &impl Store,
    owner: Actor,
    mutation: Mutation,
    if_match: Option<Version>,
) -> Applied {
    let Outcome::V1(outcome) = store
        .propose(Command::V2(CommandV2 {
            actor: owner,
            at: time(),
            if_match,
            mutation,
            operation: Some(Operation {
                id: Uuid::new_v4(),
                fingerprint: Fingerprint::of(b"test proposal"),
            }),
        }))
        .await
        .unwrap();
    outcome
}

#[tokio::test]
async fn reconciled_workload_occupies_capacity_and_quota_until_cleanup() {
    let f = ReconcileFixture::build(true, 100).await;
    f.create(permanent_spec(PermanentKind::Vm)).await;
    let mut controller = f.reconciler();
    f.grant(&mut controller).await;
    f.passes(&mut controller, 8).await;
    let other = Object {
        id: id(4010),
        ..f.object
    };
    let create = || Mutation::CreatePermanent {
        object: other,
        spec: Box::new(permanent_spec(PermanentKind::Vm)),
        manager: PermanentManager::Direct,
    };
    commit(&f.store, f.owner, create(), None).await;
    let mut full = false;
    for _ in 0..10 {
        full |= controller.step(&f.store).await.unwrap()
            == ReconcileStep::PlacementBlocked(ErrorCode::InsufficientCpu);
    }
    assert!(full);
    assert!(inspect_execution(&f.store, f.node, other)
        .await
        .unwrap()
        .permit
        .is_none());
    commit(
        &f.store,
        f.owner,
        Mutation::DeletePermanent { object: other },
        Some(1),
    )
    .await;
    // A one-unit tenant ceiling counts desired and deleting intent until
    // confirmation, even when the second workload has no node reservation.
    f.passes(&mut controller, 10).await;
    let mut policy = EphemeralPolicy::default();
    policy.held.count = 1;
    commit(
        &f.store,
        f.owner,
        Mutation::SetEphemeralCeiling {
            organisation_id: id(3),
            policy,
        },
        None,
    )
    .await;
    f.delete().await;
    let replacement = || Mutation::CreatePermanent {
        object: Object {
            id: id(4011),
            ..f.object
        },
        spec: Box::new(permanent_spec(PermanentKind::Vm)),
        manager: PermanentManager::Direct,
    };
    assert_eq!(
        attempt(&f.store, f.owner, replacement(), None).await,
        Applied::Rejected(ErrorCode::PermanentQuota)
    );
    f.passes(&mut controller, 16).await;
    assert!(f.view().await.is_none());
    assert!(matches!(
        attempt(&f.store, f.owner, replacement(), None).await,
        Applied::Resource(_)
    ));
}

#[tokio::test]
async fn scale_keeps_slot_identity_and_retires_old_generations() {
    let mut f = ReconcileFixture::build(true, 200).await;
    f.object.collection = Collection::Permanent {
        project: ProjectScope {
            organisation_id: id(3),
            project_id: id(4),
        },
        resource_kind: PermanentKind::Service,
    };
    f.create(permanent_spec(PermanentKind::Service)).await;
    let mut controller = f.reconciler();
    let first = f.grant(&mut controller).await;
    f.passes(&mut controller, 8).await;
    let edit = |replicas| Mutation::EditPermanent {
        object: f.object,
        patch: json!({"workload":{"config":{"replicas":replicas}}}),
        manager: PermanentManager::Direct,
    };
    commit(
        &f.store,
        f.owner,
        edit(2),
        Some(f.view().await.unwrap().resource.version),
    )
    .await;
    f.passes(&mut controller, 40).await;
    let current = f.view().await.unwrap();
    assert_eq!(current.resource.generation, 2);
    assert_ne!(current.permit, Some(first.permit));
    assert_eq!(current.resource.observed.len(), 2);
    assert!(matches!(
        controller
            .dispatch(&f.store, first, ExecutionPath::Local)
            .await,
        Err(ReconcileError::Rejected(ErrorCode::PermanentReportStale))
    ));
    let stale = attempt(
        &f.store,
        Actor::Node(f.node),
        Mutation::ReportPermanent {
            object: f.object,
            report: ReplicaReport {
                permit_id: first.permit.id,
                replica: 0,
                generation: first.generation(),
                sequence: 10,
                exits: 0,
                restarts: 0,
                state: ReplicaState::Ready,
                stop_evidence: None,
            },
        },
        None,
    )
    .await;
    assert_eq!(
        stale,
        Applied::Rejected(ErrorCode::PermanentReportAuthority)
    );
    assert_eq!(
        attempt(&f.store, f.owner, edit(1), Some(current.resource.version)).await,
        Applied::Rejected(ErrorCode::PermanentBusy)
    );

    // The existing scale-down contract requires release of retired slots.
    // Drain both on this one-node fixture, then apply the reduction.
    controller.set_draining(&f.store, true).await.unwrap();
    for _ in 0..30 {
        if controller.step(&f.store).await.unwrap()
            == ReconcileStep::PlacementBlocked(ErrorCode::NodeDraining)
        {
            break;
        }
    }
    let current = f.view().await.unwrap();
    commit(&f.store, f.owner, edit(1), Some(current.resource.version)).await;
    controller.set_draining(&f.store, false).await.unwrap();
    f.passes(&mut controller, 20).await;
    assert_eq!(f.view().await.unwrap().resource.observed.len(), 1);
    assert_eq!(
        f.read(QueryKind::AssignmentNode {
            workload_id: permanent_assignment(f.object, 1)
        })
        .await,
        Ok(View::AssignmentNode(None))
    );
}

#[tokio::test]
async fn control_api_and_local_host_share_committed_notifications() {
    let f = ReconcileFixture::build(true, 100).await;
    f.create(permanent_spec(PermanentKind::Vm)).await;
    let mut controller = f.reconciler();
    let execution = f.grant(&mut controller).await;
    let holds = controller.holds();
    f.fake.change(execution, |engine| {
        engine.fault = Some((DriverStep::Start, Fault::Indeterminate));
    });
    let node = f.node;
    let object = f.object;
    let directory = f.directory;
    let store = Arc::new(f.store);
    let listener = BoundListener::bind(ListenConfig {
        bind: ([127, 0, 0, 1], 0).into(),
        ..Default::default()
    })
    .await
    .unwrap();
    let mut changes = listener.change_signal().subscribe();
    let (stop, wait) = oneshot::channel();
    let daemon = tokio::spawn(canaverald::serve_with_workloads(
        listener,
        store.clone(),
        async {
            let _ = wait.await;
        },
        None,
        controller,
    ));
    let held = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Some(held) = holds.read(execution).await.unwrap() {
                break held;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("local operator did not receive a hold");
    assert_eq!(held.step, DriverStep::Start);
    f.fake.change(execution, |engine| engine.unknown = None);
    assert!(holds.clear(held).await.unwrap());
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let view = inspect_execution(&*store, node, object).await.unwrap();
            if view
                .resource
                .observed
                .iter()
                .any(|report| report.state == ReplicaState::Ready)
            {
                break;
            }
            changes.changed().await.unwrap();
        }
    })
    .await
    .expect("local driver did not converge while the API was serving");
    stop.send(()).unwrap();
    daemon.await.unwrap().unwrap();
    drop(directory);
}

struct EditBeforeEffect<'a> {
    fixture: &'a ReconcileFixture,
    reads: std::sync::atomic::AtomicUsize,
}

impl Store for EditBeforeEffect<'_> {
    async fn propose(&self, command: Command) -> StorageResult<Outcome> {
        self.fixture.store.propose(command).await
    }

    async fn read(&self, query: Query) -> ReadResult<Versioned<View>> {
        use std::sync::atomic::Ordering;
        if matches!(query.kind, QueryKind::PermanentExecution { .. })
            && self.reads.fetch_add(1, Ordering::Relaxed) == 1
        {
            let resource = self.fixture.view().await.unwrap().resource;
            commit(
                &self.fixture.store,
                self.fixture.owner,
                Mutation::EditPermanent {
                    object: self.fixture.object,
                    patch: json!({"name":"retired"}),
                    manager: PermanentManager::Direct,
                },
                Some(resource.version),
            )
            .await;
        }
        self.fixture.store.read(query).await
    }

    async fn changes(&self, scope: Scope, cursor: Cursor) -> ReadResult<Batch> {
        self.fixture.store.changes(scope, cursor).await
    }
}

#[tokio::test]
async fn supersession_between_observation_and_effect_blocks_the_driver() {
    let f = ReconcileFixture::build(true, 100).await;
    f.create(permanent_spec(PermanentKind::Vm)).await;
    let mut controller = f.reconciler();
    let grant = f.grant(&mut controller).await;
    let store = EditBeforeEffect {
        fixture: &f,
        reads: 0.into(),
    };
    assert!(matches!(
        controller
            .dispatch(&store, grant, ExecutionPath::Local)
            .await,
        Err(ReconcileError::Rejected(ErrorCode::PermanentReportStale))
    ));
    f.fake
        .change(grant, |engine| assert!(engine.calls.is_empty()));
    assert_eq!(
        f.view().await.unwrap().resource.generation,
        grant.generation() + 1
    );
}

struct LostAssignmentReply<'a> {
    store: &'a MemoryStore,
    submitted: Mutex<Vec<Command>>,
}

impl Store for LostAssignmentReply<'_> {
    async fn propose(&self, command: Command) -> StorageResult<Outcome> {
        let Command::V2(ref bodies) = command;
        let lost = if matches!(bodies.mutation, Mutation::AssignPermanent { .. }) {
            let mut submitted = self.submitted.lock().unwrap();
            submitted.push(command.clone());
            submitted.len() == 1
        } else {
            false
        };
        let outcome = self.store.propose(command).await?;
        if lost {
            Err(StoreError::Unavailable)
        } else {
            Ok(outcome)
        }
    }

    async fn read(&self, query: Query) -> ReadResult<Versioned<View>> {
        self.store.read(query).await
    }

    async fn changes(&self, scope: Scope, cursor: Cursor) -> ReadResult<Batch> {
        self.store.changes(scope, cursor).await
    }
}

#[tokio::test]
async fn assignment_commit_with_lost_reply_is_replayed_with_original_operation() {
    let f = ReconcileFixture::build(true, 100).await;
    f.create(permanent_spec(PermanentKind::Vm)).await;
    let store = LostAssignmentReply {
        store: &f.store,
        submitted: Mutex::new(Vec::new()),
    };
    let mut controller = f.reconciler();
    assert_eq!(
        controller.step(&store).await.unwrap(),
        ReconcileStep::Progress
    );
    {
        let submitted = store.submitted.lock().unwrap();
        assert_eq!(submitted.len(), 2);
        assert_eq!(submitted[0], submitted[1]);
    }
    let View::CapacityLedger(ledger) = f
        .store
        .read(Query {
            actor: Actor::Internal,
            at: 0,
            kind: QueryKind::CapacityLedger { node: f.node },
        })
        .await
        .unwrap()
        .unwrap()
        .value
    else {
        panic!("no ledger");
    };
    assert_eq!(ledger.reservations.len(), 1);
}
