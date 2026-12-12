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
    Timeout,
    Indeterminate,
}

#[derive(serde::Deserialize, serde::Serialize)]
struct Engine {
    state: DriverState,
    work: Option<Execution>,
    sequence: Version,
    delayed_sequence: Option<Version>,
    exits: u32,
    restarts: u32,
    calls: Vec<DriverOperation>,
    observations: Vec<Option<DriverOperation>>,
    probe_reports: Vec<ServiceProbeReport>,
    fault: Option<(DriverStep, Fault)>,
    unknown: Option<DriverOperation>,
    observe_failures: u8,
    observe_timeouts: u8,
    sealed: BTreeSet<Uuid>,
    refused_sealed: Vec<Uuid>,
    wrong_observation: Option<Execution>,
}

impl Default for Engine {
    fn default() -> Self {
        Self {
            // Explicit registration proves that the new execution owns no objects.
            state: DriverState::Absent,
            work: None,
            sequence: 0,
            delayed_sequence: None,
            exits: 0,
            restarts: 0,
            calls: Vec::new(),
            observations: Vec::new(),
            probe_reports: Vec::new(),
            fault: None,
            unknown: None,
            observe_failures: 0,
            observe_timeouts: 0,
            sealed: BTreeSet::new(),
            refused_sealed: Vec::new(),
            wrong_observation: None,
        }
    }
}

#[derive(Clone, Default)]
struct Fake(Arc<Mutex<std::collections::BTreeMap<Version, Engine>>>);

impl Fake {
    fn change(&self, execution: Execution, action: impl FnOnce(&mut Engine)) {
        let mut engines = self.0.lock().unwrap();
        let engine = engines
            .entry(execution.permit.id)
            .or_insert_with(|| Engine {
                work: Some(execution),
                ..Engine::default()
            });
        assert_eq!(engine.work, Some(execution));
        action(engine);
    }

    fn perform(&self, operation: DriverOperation) -> Result<(), DriverFault> {
        let mut engines = self.0.lock().unwrap();
        let entry = engines.entry(operation.execution.permit.id);
        let engine = match entry {
            std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::btree_map::Entry::Vacant(entry)
                if operation.step == DriverStep::Create =>
            {
                entry.insert(Engine {
                    work: Some(operation.execution),
                    ..Engine::default()
                })
            }
            _ => return Err(DriverFault),
        };
        if engine.work != Some(operation.execution) {
            return Err(DriverFault);
        }
        if engine.sealed.contains(&operation.id) {
            engine.refused_sealed.push(operation.id);
            return Err(DriverFault);
        }
        if operation.step == DriverStep::Create && engine.calls.contains(&operation) {
            return Ok(());
        }
        assert!(
            !engine.calls.contains(&operation),
            "duplicated engine effect"
        );
        let fault = engine.fault.filter(|(step, _)| *step == operation.step);
        if fault.is_some() {
            engine.fault = None;
        }
        match fault {
            Some((_, Fault::RefuseBeforeEffect)) => return Err(DriverFault),
            Some((_, Fault::Indeterminate | Fault::Timeout)) => {
                engine.unknown = Some(operation);
                return Err(DriverFault);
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
        if fault.is_some() {
            Err(DriverFault)
        } else {
            Ok(())
        }
    }

    fn seal(&self, operation: DriverOperation) -> Result<(), DriverFault> {
        if operation.step != DriverStep::Create {
            return Err(DriverFault);
        }
        let mut engines = self.0.lock().unwrap();
        let engine = engines
            .entry(operation.execution.permit.id)
            .or_insert_with(|| Engine {
                work: Some(operation.execution),
                ..Engine::default()
            });
        if engine.work != Some(operation.execution)
            || engine.state != DriverState::Absent
            || engine.unknown.is_some()
            || engine.calls.contains(&operation)
        {
            return Err(DriverFault);
        }
        engine.sealed.insert(operation.id);
        Ok(())
    }

    async fn operation(&self, operation: DriverOperation) -> Result<(), DriverFault> {
        let timeout = self
            .0
            .lock()
            .unwrap()
            .get(&operation.execution.permit.id)
            .is_some_and(|engine| {
                engine.fault.is_some_and(|(step, fault)| {
                    step == operation.step && matches!(fault, Fault::Timeout)
                })
            });
        let result = self.perform(operation);
        if timeout {
            std::future::pending().await
        } else {
            result
        }
    }
}

impl WorkloadDriver for Fake {
    async fn probe_service(
        &mut self,
        work: Execution,
        _: &ServiceSpec,
    ) -> Result<Vec<ServiceProbeReport>, DriverFault> {
        let mut reports = Vec::new();
        self.change(work, |engine| {
            reports = std::mem::take(&mut engine.probe_reports)
        });
        Ok(reports)
    }

    async fn observe(
        &mut self,
        execution: Execution,
        pending: Option<DriverOperation>,
    ) -> Result<DriverObservation, DriverFault> {
        let mut result = None;
        let mut timeout = false;
        {
            let mut engines = self.0.lock().unwrap();
            let Some(engine) = engines
                .get_mut(&execution.permit.id)
                .filter(|engine| engine.work == Some(execution))
            else {
                return Ok(DriverObservation {
                    execution,
                    state: DriverState::Unknown,
                    sequence: 0,
                    pending: OperationStatus::Indeterminate,
                    exits: 0,
                    restarts: 0,
                });
            };
            let mut sample = || {
                engine.observations.push(pending);
                if engine.observe_timeouts > 0 {
                    engine.observe_timeouts -= 1;
                    timeout = true;
                    return;
                }
                if engine.observe_failures > 0 {
                    engine.observe_failures -= 1;
                    return;
                }
                let resolution = if pending.is_some()
                    && (pending == engine.unknown || engine.state == DriverState::Unknown)
                {
                    OperationStatus::Indeterminate
                } else if pending.is_some_and(|operation| engine.calls.contains(&operation)) {
                    OperationStatus::Applied
                } else {
                    if let Some(operation) = pending {
                        engine.sealed.insert(operation.id);
                    }
                    OperationStatus::NotApplied
                };
                engine.sequence += 1;
                result = Some(DriverObservation {
                    sequence: engine.delayed_sequence.take().unwrap_or(engine.sequence),
                    execution: engine.wrong_observation.unwrap_or(execution),
                    state: engine.state.clone(),
                    pending: resolution,
                    exits: engine.exits,
                    restarts: engine.restarts,
                });
            };
            sample();
        }
        if timeout {
            std::future::pending().await
        } else {
            result.ok_or(DriverFault)
        }
    }

    async fn create(
        &mut self,
        operation: DriverOperation,
        _: &PermanentSpec,
    ) -> Result<(), DriverFault> {
        self.operation(operation).await
    }

    async fn seal_create(&mut self, operation: DriverOperation) -> Result<(), DriverFault> {
        self.seal(operation)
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
        let actor = if matches!(kind, QueryKind::Clock) {
            Actor::Internal
        } else {
            Actor::Node(self.node)
        };
        self.store
            .read(Query { actor, at: 0, kind })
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
                let work = Execution {
                    object: self.object,
                    replica: 0,
                    permit,
                };
                return work;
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
    for step in [
        DriverStep::Create,
        DriverStep::Start,
        DriverStep::Stop,
        DriverStep::Destroy,
    ] {
        let f = ReconcileFixture::build(true, 100).await;
        f.create(permanent_spec(PermanentKind::Vm)).await;
        let mut controller = f.reconciler();
        let grant = f.grant(&mut controller).await;
        if matches!(step, DriverStep::Stop | DriverStep::Destroy) {
            f.passes(&mut controller, 12).await;
            f.delete().await;
        }
        f.fake.change(grant, |engine| {
            engine.fault = Some((step, Fault::Indeterminate))
        });
        f.passes(&mut controller, 10).await;
        let pending = controller.hold(&f.store, grant).await.unwrap().unwrap();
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
        assert_eq!(
            restarted.hold(&f.store, grant).await.unwrap(),
            Some(pending)
        );
        f.fake.change(grant, |engine| engine.unknown = None);
        assert!(restarted.clear_hold(&f.store, pending).await.unwrap());
        f.passes(&mut restarted, 16).await;
        if matches!(step, DriverStep::Create | DriverStep::Start) {
            assert_eq!(
                f.view().await.unwrap().resource.observed[0].state,
                ReplicaState::Ready
            );
        } else {
            assert!(f.view().await.is_none());
        }
        f.fake.change(grant, |engine| {
            assert!(!engine.calls.contains(&pending));
            assert!(engine.calls.iter().any(|op| op.step == pending.step));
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
            assert!(engine.refused_sealed.is_empty());
            assert!(
                engine
                    .calls
                    .iter()
                    .filter(|op| op.step == DriverStep::Start)
                    .count()
                    <= 1
            );
            if let Some(start) = engine.calls.iter().find(|op| op.step == DriverStep::Start) {
                assert!(engine
                    .observations
                    .iter()
                    .flatten()
                    .any(|op| op.step == DriverStep::Start && op.id != start.id));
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
        f.passes(&mut controller, 28).await;
        f.fake
            .change(grant, |engine| assert_eq!(engine.restarts, 0));
        assert_eq!(
            f.view().await.unwrap().resource.observed[0].state,
            if restarts {
                ReplicaState::Stopped
            } else {
                ReplicaState::NotReady
            }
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
        f.passes(&mut f.reconciler(), 28).await;
        let after = f.view().await.unwrap();
        assert_eq!(after.permit != Some(grant.permit), restarts);
        f.fake.change(grant, |engine| {
            assert!(engine.calls.iter().all(|op| op.restart_container.is_none()));
            assert_eq!(engine.state == DriverState::Absent, restarts);
        });
    }
}

struct ProcessDriver {
    file: PathBuf,
    checkpoint: String,
}

type ProcessEngines = std::collections::BTreeMap<Version, Engine>;

fn change_process_engine(
    file: &std::path::Path,
    permit: Version,
    change: impl FnOnce(&mut Engine),
) {
    use std::io::Write;
    let mut engines: ProcessEngines =
        serde_json::from_slice(&std::fs::read(file).unwrap()).unwrap();
    change(engines.entry(permit).or_default());
    let mut temporary = tempfile::NamedTempFile::new_in(file.parent().unwrap()).unwrap();
    temporary
        .write_all(&serde_json::to_vec(&engines).unwrap())
        .unwrap();
    temporary.as_file().sync_all().unwrap();
    temporary.persist(file).unwrap();
    std::fs::File::open(file.parent().unwrap())
        .unwrap()
        .sync_all()
        .unwrap();
}

impl ProcessDriver {
    fn load(&self, execution: Execution) -> Fake {
        let engine = match std::fs::read(&self.file) {
            Ok(bytes) => serde_json::from_slice::<ProcessEngines>(&bytes)
                .unwrap()
                .remove(&execution.permit.id),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => panic!("read engine fixture: {error}"),
        };
        Fake(Arc::new(Mutex::new(
            engine
                .into_iter()
                .map(|engine| (execution.permit.id, engine))
                .collect(),
        )))
    }

    fn persist(&self, execution: Execution, fake: &Fake) {
        if let Some(engine) = fake.0.lock().unwrap().remove(&execution.permit.id) {
            change_process_engine(&self.file, execution.permit.id, |target| *target = engine);
        }
    }

    async fn operation(&self, operation: DriverOperation) -> Result<(), DriverFault> {
        if self.checkpoint == format!("before_{:?}", operation.step) {
            if operation.step == DriverStep::Create {
                // The engine received and refused this exact invocation.
                // Persist that fact before parking at the crash boundary.
                let fake = self.load(operation.execution);
                fake.change(operation.execution, |engine| {
                    engine.sealed.insert(operation.id);
                });
                self.persist(operation.execution, &fake);
            }
            child_checkpoint().await;
        }
        let fake = self.load(operation.execution);
        let result = fake.perform(operation);
        self.persist(operation.execution, &fake);
        if self.checkpoint == format!("after_{:?}", operation.step) {
            child_checkpoint().await;
        }
        result
    }
}

impl WorkloadDriver for ProcessDriver {
    async fn seal_create(&mut self, operation: DriverOperation) -> Result<(), DriverFault> {
        let fake = self.load(operation.execution);
        let result = fake.seal(operation);
        self.persist(operation.execution, &fake);
        result
    }

    async fn observe(
        &mut self,
        execution: Execution,
        pending: Option<DriverOperation>,
    ) -> Result<DriverObservation, DriverFault> {
        if self.checkpoint == "dispatch_marked_after_error" {
            self.checkpoint.clear();
            return Err(DriverFault);
        }
        let mut fake = self.load(execution);
        let result = fake.observe(execution, pending).await;
        if self.file.exists() {
            self.persist(execution, &fake);
        }
        result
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
    inspect_replica(store, node, object, 0).await
}

async fn inspect_replica(
    store: &impl Store,
    node: NodeActor,
    object: Object,
    replica: u16,
) -> Result<Box<PermanentExecution>, ErrorCode> {
    let view = store
        .read(Query {
            actor: Actor::Node(node),
            at: 0,
            kind: QueryKind::PermanentExecution { object, replica },
        })
        .await
        .unwrap()?
        .value;
    let View::PermanentExecution(view) = view else {
        panic!("wrong execution response");
    };
    Ok(view)
}

struct ChildStore<'a> {
    store: &'a canaveral_store::SqliteStore,
    checkpoint: &'a str,
}

impl Store for ChildStore<'_> {
    async fn propose(&self, command: Command) -> StorageResult<Outcome> {
        let Command::V2(ref body) = command;
        if matches!(
            (self.checkpoint, &body.mutation),
            (
                "hold_saved",
                Mutation::UpdatePermanentRun {
                    update: PermanentRunUpdate::Hold(_)
                        | PermanentRunUpdate::Observe(PermanentObservation {
                            state: PermanentObservationState::Indeterminate { .. },
                            ..
                        }),
                    ..
                }
            )
        ) {
            child_checkpoint().await;
        }
        let dispatch_marked = matches!(
            body.mutation,
            Mutation::UpdatePermanentRun {
                update: PermanentRunUpdate::MarkDispatched {
                    unstarted: true,
                    ..
                },
                ..
            }
        );
        if self.checkpoint == "dispatch_journalled" && dispatch_marked {
            child_checkpoint().await;
        }
        let hold_committed = matches!(
            body.mutation,
            Mutation::UpdatePermanentRun {
                update: PermanentRunUpdate::Observe(PermanentObservation {
                    state: PermanentObservationState::Indeterminate { .. },
                    ..
                }),
                ..
            }
        );
        let observed_exit = matches!(
            body.mutation,
            Mutation::UpdatePermanentRun {
                update: PermanentRunUpdate::Observe(PermanentObservation {
                    state: PermanentObservationState::Exited { .. },
                    ..
                }),
                ..
            }
        );
        let service_commit = matches!(
            (self.checkpoint, &body.mutation),
            (
                "service_tail_assigned",
                Mutation::AssignPermanent { replica: 2, .. }
            ) | (
                "service_tail_permitted",
                Mutation::PermitPermanentReport { replica: 2, .. }
            ) | (
                "service_tail_marked",
                Mutation::UpdatePermanentRun {
                    work: PermanentWork { replica: 2, .. },
                    update: PermanentRunUpdate::MarkDispatched {
                        unstarted: true,
                        ..
                    },
                }
            ) | (
                "service_tail_finalized",
                Mutation::FinishServiceScaleDown { replica: 2, .. }
            ) | (
                "service_scale_finalized",
                Mutation::FinishServiceScaleDown { replica: 1, .. }
            )
        );
        let result = self.store.propose(command).await?;
        if service_commit && !matches!(result, Outcome::V1(Applied::Rejected(_))) {
            child_checkpoint().await;
        }
        if (matches!(
            self.checkpoint,
            "dispatch_marked" | "dispatch_marked_after_error"
        ) && dispatch_marked
            || self.checkpoint == "hold_committed" && hold_committed)
            && !matches!(result, Outcome::V1(Applied::Rejected(_)))
        {
            child_checkpoint().await;
        }
        if self.checkpoint == "exit_timestamp"
            && observed_exit
            && matches!(result, Outcome::V1(Applied::Resource(_)))
        {
            child_checkpoint().await;
        }
        if self.checkpoint == "restart_stop_committed"
            && matches!(&result, Outcome::V1(Applied::Resource(Resource::Permanent(value)))
                if value.observed.iter().any(|report| report.state == ReplicaState::Stopped))
        {
            child_checkpoint().await;
        }
        Ok(result)
    }

    async fn read(&self, query: Query) -> ReadResult<Versioned<View>> {
        self.store.read(query).await
    }

    async fn changes(&self, scope: Scope, cursor: Cursor) -> ReadResult<Batch> {
        self.store.changes(scope, cursor).await
    }
}

#[tokio::test]
async fn reconcile_process_child() {
    let Some(directory) = std::env::var_os(CHILD_DIRECTORY).map(PathBuf::from) else {
        return;
    };
    let checkpoint = std::env::var(CHILD_CHECKPOINT).unwrap();
    let service = checkpoint.starts_with("service_");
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
            resource_kind: if service {
                PermanentKind::Service
            } else {
                PermanentKind::Vm
            },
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
    let injected = ChildStore {
        store: &store,
        checkpoint: &checkpoint,
    };
    for _ in 0..128 {
        let view = inspect_execution(&store, node, object).await;
        if checkpoint == "operator_cleared" {
            let view = view.as_ref().unwrap();
            let work = view.runs[0].work;
            let pending = reconciler
                .hold(&store, work)
                .await
                .unwrap()
                .expect("committed pending hold");
            assert!(reconciler.clear_hold(&store, pending).await.unwrap());
            let view = inspect_execution(&store, node, object).await.unwrap();
            assert_eq!(view.runs[0].resolution, Some(PermanentResolution::Operator));
            assert!(view.runs[0].hold.is_none());
            child_checkpoint().await;
        }
        let reached = match (checkpoint.as_str(), &view) {
            ("service_initial_ready", Ok(view)) => view
                .resource
                .observed
                .iter()
                .any(|report| report.replica == 0 && report.state == ReplicaState::Ready),
            ("service_all_ready", Ok(view)) => {
                view.resource
                    .observed
                    .iter()
                    .filter(|report| report.state == ReplicaState::Ready)
                    .count()
                    == 3
            }
            ("service_tail_held", Ok(view)) => view
                .runs
                .iter()
                .any(|run| run.work.replica == 2 && run.retiring && run.hold.is_some()),
            ("service_tail_stopped", Ok(view)) => view
                .resource
                .observed
                .iter()
                .any(|report| report.replica == 2 && report.state == ReplicaState::Stopped),
            ("service_tail_unassigned", Ok(view)) if view.retiring_replica == Some(2) => {
                let tail = inspect_replica(&store, node, object, 2).await.unwrap();
                tail.permit.is_some() && tail.reservation.is_none()
            }
            ("desired", Ok(view)) => view.reservation.is_none(),
            ("assign", Ok(view)) => view.reservation.is_some(),
            ("permit", Ok(view)) => view.permit.is_some(),
            ("ready", Ok(view)) => view
                .resource
                .observed
                .iter()
                .any(|report| report.state == ReplicaState::Ready),
            ("held", Ok(view)) => view
                .resource
                .conditions
                .iter()
                .any(|condition| condition.reason == PermanentHold::Start.reason()),
            ("restart_ready", Ok(view)) => view
                .resource
                .observed
                .iter()
                .any(|report| report.state == ReplicaState::Ready && report.restarts == 1),
            ("generation_ready", Ok(view)) => view
                .resource
                .observed
                .iter()
                .any(|report| report.state == ReplicaState::Ready && report.generation == 2),
            ("unassigned_for_generation", Ok(view)) => {
                view.resource.generation == 2 && view.reservation.is_none()
            }
            ("stopped", Ok(view)) => view
                .resource
                .observed
                .iter()
                .any(|report| report.state == ReplicaState::Stopped),
            ("unassigned", Ok(view)) => {
                view.resource.state == PermanentState::Deleting && view.reservation.is_none()
            }
            ("restart_cleanup_complete", Ok(view)) => {
                view.runs.is_empty()
                    && view.restart_blocked
                    && view.reservation.is_some()
                    && view
                        .resource
                        .observed
                        .iter()
                        .any(|report| report.state == ReplicaState::Stopped)
            }
            ("restart_unassigned", Ok(view)) => view.restart_blocked && view.reservation.is_none(),
            ("restart_assigned", Ok(view)) => {
                !view.restart_blocked
                    && view.reservation.is_some()
                    && view.permit.is_some_and(|permit| permit.id == 1)
            }
            ("replacement_permit", Ok(view)) => view.permit.is_some_and(|permit| permit.id == 2),
            ("replacement_ready", Ok(view)) => view
                .resource
                .observed
                .iter()
                .any(|report| report.state == ReplicaState::Ready && report.permit_id == 2),
            ("removed", Err(ErrorCode::NotFound)) => true,
            _ => false,
        };
        if reached {
            child_checkpoint().await;
        }
        reconciler.step(&injected).await.unwrap();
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
        loop {
            let line = output
                .next_line()
                .await
                .unwrap()
                .unwrap_or_else(|| panic!("child exited before {at}"));
            if line.contains("reconcile-checkpoint") {
                break;
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("child did not reach {at} within 30 seconds"));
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
    std::fs::write(
        root.join("engine.json"),
        serde_json::to_vec(&ProcessEngines::default()).unwrap(),
    )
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
    ] {
        kill_at(root, at).await;
    }

    let engine_file = root.join("engine.json");
    change_process_engine(&engine_file, 1, |engine| {
        engine.fault = Some((DriverStep::Start, Fault::Indeterminate))
    });
    kill_at(root, "hold_saved").await;
    kill_at(root, "hold_committed").await;
    kill_at(root, "operator_cleared").await;
    change_process_engine(&engine_file, 1, |engine| engine.unknown = None);
    kill_at(root, "after_Start").await;
    kill_at(root, "ready").await;

    change_process_engine(&engine_file, 1, |engine| {
        engine.state = DriverState::Exited {
            container: None,
            failed: true,
        };
        engine.exits = 1;
    });
    kill_at(root, "exit_timestamp").await;
    let store = canaveral_store::SqliteStore::open(root.join("store.db"), durable_identity())
        .await
        .unwrap();
    let View::Clock(at) = store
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
    testing::tick_to(&store, at + 2).await;
    store.shutdown().await.unwrap();
    for at in ["before_Start", "after_Start", "restart_ready"] {
        kill_at(root, at).await;
    }

    let store = canaveral_store::SqliteStore::open(root.join("store.db"), durable_identity())
        .await
        .unwrap();
    let ready = inspect_execution(&store, node, object).await.unwrap();
    commit(
        &store,
        owner,
        Mutation::EditPermanent {
            object,
            patch: json!({"name":"next"}),
            manager: PermanentManager::Direct,
        },
        Some(ready.resource.version),
    )
    .await;
    store.shutdown().await.unwrap();
    kill_at(root, "unassigned_for_generation").await;
    kill_at(root, "generation_ready").await;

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
        if at == "stopped" {
            assert_eq!(std::fs::read_dir(root.join("journal")).unwrap().count(), 0);
        }
    }
    let engines: ProcessEngines =
        serde_json::from_slice(&std::fs::read(&engine_file).unwrap()).unwrap();
    let old = &engines[&1];
    assert_eq!(old.state, DriverState::Absent);
    assert_eq!(
        old.calls
            .iter()
            .filter(|op| op.step == DriverStep::Start)
            .count(),
        2
    );
    assert_eq!(old.restarts, 1);
    let engine = &engines[&ready.permit.unwrap().id];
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
    let mut f = ReconcileFixture::build(true, 400).await;
    f.object.collection = Collection::Permanent {
        project: f.object.collection.project().unwrap(),
        resource_kind: PermanentKind::Service,
    };
    let mut ceiling = EphemeralPolicy::default();
    ceiling.held.count = 4;
    commit(
        &f.store,
        f.owner,
        Mutation::SetEphemeralCeiling {
            organisation_id: f.object.collection.project().unwrap().organisation_id,
            policy: ceiling,
        },
        None,
    )
    .await;
    let mut spec = permanent_spec(PermanentKind::Service);
    let PermanentConfig::Service(service) = &mut spec.workload else {
        unreachable!()
    };
    service.containers[0].restart_policy = RestartPolicy::Always;
    f.create(spec).await;
    let replacement = || Mutation::CreatePermanent {
        object: Object {
            id: id(4011),
            ..f.object
        },
        spec: Box::new(permanent_spec(PermanentKind::Service)),
        manager: PermanentManager::Direct,
    };
    let first = f.grant(&mut f.reconciler()).await;
    f.passes(&mut f.reconciler(), 12).await;
    let edit = |replicas| Mutation::EditPermanent {
        object: f.object,
        patch: json!({"workload":{"config":{"replicas":replicas}}}),
        manager: PermanentManager::Direct,
    };
    commit(
        &f.store,
        f.owner,
        edit(4),
        Some(f.view().await.unwrap().resource.version),
    )
    .await;
    f.passes(&mut f.reconciler(), 72).await;
    let scaled = f.view().await.unwrap();
    assert_eq!(scaled.permit, Some(first.permit));
    assert_eq!(scaled.resource.generation, first.generation());
    assert_eq!(scaled.resource.observed.len(), 4);
    let highest = scaled
        .runs
        .iter()
        .find(|run| run.work.replica == 3)
        .unwrap()
        .work;
    let lower: Vec<_> = scaled
        .runs
        .iter()
        .filter(|run| (1..3).contains(&run.work.replica))
        .map(|run| run.work)
        .collect();
    assert_eq!(lower.len(), 2);
    f.fake
        .change(highest, |engine| engine.state = DriverState::Indeterminate);
    commit(&f.store, f.owner, edit(1), Some(scaled.resource.version)).await;

    f.passes(&mut f.reconciler(), 96).await;
    let held = f.view().await.unwrap();
    assert_eq!(held.retiring_replica, Some(3));
    assert_eq!(held.permit, Some(first.permit));
    assert_eq!(held.resource.observed[0].state, ReplicaState::Ready);
    for work in lower {
        f.fake.change(work, |engine| {
            assert_eq!(engine.state, DriverState::Absent);
            assert_eq!(
                engine.calls.iter().map(|op| op.step).collect::<Vec<_>>(),
                [
                    DriverStep::Create,
                    DriverStep::Start,
                    DriverStep::Stop,
                    DriverStep::Destroy
                ]
            );
        });
        assert_eq!(
            f.read(QueryKind::AssignmentNode {
                workload_id: permanent_assignment(f.object, work.replica)
            })
            .await,
            Ok(View::AssignmentNode(None))
        );
    }
    assert_eq!(
        attempt(&f.store, f.owner, edit(3), Some(held.resource.version)).await,
        Applied::Rejected(ErrorCode::PermanentBusy)
    );

    assert_eq!(
        attempt(&f.store, f.owner, replacement(), None).await,
        Applied::Rejected(ErrorCode::PermanentQuota)
    );

    // The highest ordinal remains held while the retained slot restarts.
    let View::Clock(at) = f.read(QueryKind::Clock).await.unwrap() else {
        panic!("no clock");
    };
    f.fake.change(first, |engine| {
        engine.exits = 1;
        engine.state = DriverState::Exited {
            container: Some("web".into()),
            failed: true,
        };
    });
    let mut reconciler = f.reconciler();
    f.passes(&mut reconciler, 60).await;
    testing::tick_to(&f.store, at + 2).await;
    f.passes(&mut reconciler, 60).await;
    let restarted = f.view().await.unwrap();
    let new = restarted
        .permit
        .expect("retained slot must restart during held retirement");
    assert_ne!(new, first.permit);
    assert_eq!(new.reservation_revision, first.permit.reservation_revision);
    assert_eq!(restarted.retiring_replica, Some(3));
    assert_eq!(restarted.resource.observed[0].state, ReplicaState::Ready);

    f.fake.change(highest, |engine| {
        engine.state = DriverState::Running { ready: true }
    });
    f.passes(&mut f.reconciler(), 64).await;
    let settled = f.view().await.unwrap();
    assert!(settled.retiring_replica.is_none());
    commit(&f.store, f.owner, replacement(), None).await;
    assert_eq!(settled.permit, Some(new));
    assert_eq!(settled.resource.observed.len(), 1);
    f.fake
        .change(first, |engine| assert_eq!(engine.calls.len(), 4));
    for replica in [1, 2, 3] {
        assert_eq!(
            f.read(QueryKind::AssignmentNode {
                workload_id: permanent_assignment(f.object, replica)
            })
            .await,
            Ok(View::AssignmentNode(None))
        );
    }
}

#[tokio::test]
async fn workload_server_refuses_a_store_without_clock_authority() {
    let fixture = Fixture::build().await;
    let store = observed(&fixture, false, false);
    assert!(!store.ephemeral_clock_available().await.unwrap());
    let f = ReconcileFixture::build(true, 100).await;
    let listener = BoundListener::bind(ListenConfig {
        bind: ([127, 0, 0, 1], 0).into(),
        ..Default::default()
    })
    .await
    .unwrap();
    let result =
        canaverald::serve_with_workloads(listener, store, async {}, None, f.reconciler()).await;
    assert_eq!(
        result.unwrap_err().to_string(),
        ErrorCode::ServiceClockUnavailable.code()
    );
    assert!(f.fake.0.lock().unwrap().is_empty());
}

#[tokio::test(start_paused = true)]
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
    holds.drain(true).await.unwrap();
    let View::Resource(Resource::Node(host)) = store
        .read(Query {
            actor: Actor::Internal,
            at: 0,
            kind: QueryKind::LocalNode {
                node_id: node.node_id,
            },
        })
        .await
        .unwrap()
        .unwrap()
        .value
    else {
        panic!("no node");
    };
    assert!(host.cluster.placement.draining);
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

#[tokio::test]
async fn stopped_permit_cannot_dispatch_after_drain_is_cleared() {
    let f = ReconcileFixture::build(true, 100).await;
    f.create(permanent_spec(PermanentKind::Vm)).await;
    let mut controller = f.reconciler();
    let grant = f.grant(&mut controller).await;
    f.passes(&mut controller, 10).await;
    controller.set_draining(&f.store, true).await.unwrap();
    for _ in 0..16 {
        if f.view()
            .await
            .unwrap()
            .resource
            .observed
            .iter()
            .any(|r| r.state == ReplicaState::Stopped)
        {
            break;
        }
        controller.step(&f.store).await.unwrap();
    }
    assert!(f
        .view()
        .await
        .unwrap()
        .resource
        .observed
        .iter()
        .any(|r| r.state == ReplicaState::Stopped));
    assert_eq!(
        f.read(QueryKind::AssignmentNode {
            workload_id: permanent_assignment(f.object, 0)
        })
        .await,
        Ok(View::AssignmentNode(Some(f.node)))
    );
    controller.set_draining(&f.store, false).await.unwrap();
    assert!(matches!(
        controller
            .dispatch(&f.store, grant, ExecutionPath::Local)
            .await,
        Err(ReconcileError::Rejected(ErrorCode::PermanentReportStale))
    ));
}

#[tokio::test]
async fn clearing_drain_mid_teardown_cannot_reuse_completed_start() {
    let f = ReconcileFixture::build(true, 100).await;
    f.create(permanent_spec(PermanentKind::Vm)).await;
    let mut controller = f.reconciler();
    let grant = f.grant(&mut controller).await;
    f.passes(&mut controller, 10).await;
    controller.set_draining(&f.store, true).await.unwrap();
    for _ in 0..16 {
        let mut stopped = false;
        f.fake.change(grant, |engine| {
            stopped = engine
                .calls
                .last()
                .is_some_and(|op| op.step == DriverStep::Stop)
        });
        if stopped {
            break;
        }
        controller.step(&f.store).await.unwrap();
    }
    f.fake.change(grant, |engine| {
        assert_eq!(engine.state, DriverState::Stopped)
    });
    controller.set_draining(&f.store, false).await.unwrap();
    f.passes(&mut controller, 24).await;
    f.fake.change(grant, |engine| {
        assert_eq!(
            engine.calls.iter().map(|op| op.step).collect::<Vec<_>>(),
            [
                DriverStep::Create,
                DriverStep::Start,
                DriverStep::Stop,
                DriverStep::Destroy
            ]
        );
        assert_eq!(
            engine
                .calls
                .iter()
                .map(|op| op.id)
                .collect::<BTreeSet<_>>()
                .len(),
            engine.calls.len()
        );
    });
    let new = f.view().await.unwrap().permit.unwrap();
    assert_ne!(new.id, grant.permit.id);
    assert_eq!(
        f.view().await.unwrap().resource.observed[0].state,
        ReplicaState::Ready
    );
}

async fn ledger_revision(f: &ReconcileFixture) -> Version {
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
    ledger.revision
}

#[tokio::test]
async fn superseded_permit_remains_in_cleanup_scan() {
    let f = ReconcileFixture::build(true, 100).await;
    f.create(permanent_spec(PermanentKind::Vm)).await;
    let mut controller = f.reconciler();
    let older = f.grant(&mut controller).await;
    f.passes(&mut controller, 10).await;
    f.fake
        .change(older, |engine| engine.state = DriverState::Stopped);
    let observed = f.view().await.unwrap().resource.observed[0].clone();
    let actor = Actor::Node(f.node);
    commit(
        &f.store,
        actor,
        Mutation::ReportPermanent {
            object: f.object,
            report: ReplicaReport {
                sequence: observed.sequence + 1,
                state: ReplicaState::Stopped,
                stop_evidence: Some(StopEvidence::ExitConfirmed),
                ..observed
            },
        },
        None,
    )
    .await;
    commit(
        &f.store,
        actor,
        Mutation::Unassign {
            node: f.node,
            expected_revision: ledger_revision(&f).await,
            workload_id: permanent_assignment(f.object, 0),
        },
        None,
    )
    .await;
    commit(
        &f.store,
        actor,
        Mutation::AssignPermanent {
            object: f.object,
            replica: 0,
            generation: older.generation(),
            node: f.node,
            expected_revision: ledger_revision(&f).await,
        },
        None,
    )
    .await;
    commit(
        &f.store,
        actor,
        Mutation::PermitPermanentReport {
            object: f.object,
            replica: 0,
            generation: older.generation(),
            node: f.node,
        },
        None,
    )
    .await;
    let view = f.view().await.unwrap();
    assert!(!view.runnable);
    assert!(view.runs.iter().any(|run| run.work == older));
    f.passes(&mut f.reconciler(), 32).await;
    f.fake.change(older, |engine| {
        assert_eq!(engine.state, DriverState::Absent);
        assert!(engine.calls.iter().any(|op| op.step == DriverStep::Destroy));
    });
}

#[tokio::test]
async fn fenced_run_is_destroyed_after_resource_removal() {
    let f = ReconcileFixture::build(true, 100).await;
    f.create(permanent_spec(PermanentKind::Vm)).await;
    let mut controller = f.reconciler();
    let work = f.grant(&mut controller).await;
    f.passes(&mut controller, 10).await;
    f.fake.change(work, |engine| {
        assert_eq!(engine.state, DriverState::Running { ready: true });
    });

    let actor = Actor::Node(f.node);
    commit(
        &f.store,
        actor,
        Mutation::FencePermanentExecution {
            object: f.object,
            replica: 0,
            permit_id: work.permit.id,
        },
        None,
    )
    .await;
    f.delete().await;
    commit(
        &f.store,
        actor,
        Mutation::Unassign {
            node: f.node,
            expected_revision: ledger_revision(&f).await,
            workload_id: permanent_assignment(f.object, 0),
        },
        None,
    )
    .await;
    commit(
        &f.store,
        actor,
        Mutation::ConfirmPermanentRemoval { object: f.object },
        None,
    )
    .await;
    assert!(f.view().await.is_none());
    let scan = QueryKind::PermanentRunScan { after: None };
    assert!(matches!(
        f.read(scan.clone()).await.unwrap(),
        View::PermanentRunScan { work: Some(found), .. } if found == work
    ));

    f.passes(&mut f.reconciler(), 16).await;
    f.fake.change(work, |engine| {
        assert_eq!(engine.state, DriverState::Absent);
        assert_eq!(
            engine.calls.iter().map(|op| op.step).collect::<Vec<_>>(),
            [
                DriverStep::Create,
                DriverStep::Start,
                DriverStep::Stop,
                DriverStep::Destroy,
            ]
        );
    });
    assert!(matches!(
        f.read(scan).await.unwrap(),
        View::PermanentRunScan { work: None, .. }
    ));
}

#[tokio::test]
async fn fenced_run_hold_can_be_cleared_after_replacement() {
    let f = ReconcileFixture::build(true, 100).await;
    f.create(permanent_spec(PermanentKind::Vm)).await;
    let mut controller = f.reconciler();
    let old = f.grant(&mut controller).await;
    f.passes(&mut controller, 10).await;
    let actor = Actor::Node(f.node);
    for mutation in [
        Mutation::UpdatePermanentRun {
            work: old,
            update: PermanentRunUpdate::Hold(PermanentHold::Observe),
        },
        Mutation::FencePermanentExecution {
            object: f.object,
            replica: 0,
            permit_id: old.permit.id,
        },
        Mutation::Unassign {
            node: f.node,
            expected_revision: ledger_revision(&f).await,
            workload_id: permanent_assignment(f.object, 0),
        },
    ] {
        commit(&f.store, actor, mutation, None).await;
    }
    commit(
        &f.store,
        actor,
        Mutation::AssignPermanent {
            object: f.object,
            replica: 0,
            generation: old.generation(),
            node: f.node,
            expected_revision: ledger_revision(&f).await,
        },
        None,
    )
    .await;
    commit(
        &f.store,
        actor,
        Mutation::PermitPermanentReport {
            object: f.object,
            replica: 0,
            generation: old.generation(),
            node: f.node,
        },
        None,
    )
    .await;

    let view = f.view().await.unwrap();
    let replacement = view.permit.unwrap();
    assert_ne!(replacement, old.permit);
    assert!(view.runnable);
    assert!(view.runs.is_empty());
    let cleanup = QueryKind::PermanentCleanupRun { work: old };
    assert!(matches!(
        f.read(cleanup.clone()).await.unwrap(),
        View::PermanentCleanupRun { run, .. } if run.hold == Some(PermanentHold::Observe)
    ));
    controller = f.reconciler();
    assert!(controller.clear_observation(&f.store, old).await.unwrap());
    assert!(matches!(
        f.read(cleanup.clone()).await.unwrap(),
        View::PermanentCleanupRun { run, .. }
            if run.hold.is_none() && run.resolution == Some(PermanentResolution::Operator)
    ));

    f.passes(&mut controller, 24).await;
    f.fake.change(old, |engine| {
        assert_eq!(engine.state, DriverState::Absent);
        assert!(engine.calls.iter().any(|op| op.step == DriverStep::Destroy));
    });
    assert_eq!(f.read(cleanup).await.unwrap_err(), ErrorCode::NotFound);
    let view = f.view().await.unwrap();
    assert_eq!(view.permit, Some(replacement));
    assert_eq!(view.resource.observed[0].state, ReplicaState::Ready);
}

#[tokio::test]
async fn transient_observation_failure_recovers_without_operator() {
    let f = ReconcileFixture::build(true, 100).await;
    f.create(permanent_spec(PermanentKind::Vm)).await;
    let mut controller = f.reconciler();
    let grant = f.grant(&mut controller).await;
    f.fake.change(grant, |engine| {
        engine.fault = Some((DriverStep::Start, Fault::LostReply))
    });
    for _ in 0..12 {
        let mut started = false;
        f.fake.change(grant, |engine| {
            started = engine.state == DriverState::Running { ready: true }
        });
        if started {
            break;
        }
        controller.step(&f.store).await.unwrap();
    }
    f.fake.change(grant, |engine| {
        assert_eq!(engine.state, DriverState::Running { ready: true });
        engine.observe_failures = 1;
    });
    f.passes(&mut controller, 16).await;
    assert_eq!(controller.hold(&f.store, grant).await.unwrap(), None);
    assert_eq!(
        f.view().await.unwrap().resource.observed[0].state,
        ReplicaState::Ready
    );
}

#[tokio::test]
async fn committed_protection_is_refused_before_any_host_call() {
    let f = ReconcileFixture::build(true, 100).await;
    f.create(permanent_spec(PermanentKind::Vm)).await;
    let actor = Actor::Node(f.node);
    let set = |protection| Mutation::SetPermanentProtection {
        object: f.object,
        protection,
    };
    commit(
        &f.store,
        actor,
        set(PermanentProtection::FailoverProtected),
        None,
    )
    .await;
    let mut controller = f.reconciler();
    assert!(matches!(
        controller.step(&f.store).await,
        Err(ReconcileError::ProtectionUnavailable)
    ));
    assert!(f.fake.0.lock().unwrap().is_empty());
    assert_eq!(
        f.view().await.unwrap().protection,
        PermanentProtection::FailoverProtected
    );
    assert_eq!(
        f.read(QueryKind::AssignmentNode {
            workload_id: permanent_assignment(f.object, 0)
        })
        .await,
        Ok(View::AssignmentNode(None))
    );
    commit(&f.store, actor, set(PermanentProtection::Local), None).await;
    let grant = f.grant(&mut controller).await;
    commit(
        &f.store,
        actor,
        set(PermanentProtection::FailoverProtected),
        None,
    )
    .await;
    assert!(!f.view().await.unwrap().runnable);
    assert!(matches!(
        controller
            .dispatch(&f.store, grant, ExecutionPath::Local)
            .await,
        Err(ReconcileError::ProtectionUnavailable)
    ));
    for _ in 0..24 {
        let _ = controller.step(&f.store).await;
    }
    f.fake
        .change(grant, |engine| assert!(engine.calls.is_empty()));
    assert_eq!(
        f.read(QueryKind::AssignmentNode {
            workload_id: permanent_assignment(f.object, 0)
        })
        .await,
        Ok(View::AssignmentNode(None))
    );
}

#[tokio::test(start_paused = true)]
async fn timeouts_indeterminate_and_forgotten_execution_never_prove_stop() {
    let f = ReconcileFixture::build(true, 100).await;
    f.create(permanent_spec(PermanentKind::Vm)).await;
    let mut controller = f.reconciler().with_driver_timeout(Duration::from_secs(2));
    let grant = f.grant(&mut controller).await;
    f.passes(&mut controller, 16).await;
    f.delete().await;
    let retains_assignment = || async {
        let view = f.view().await.unwrap();
        assert_eq!(view.resource.state, PermanentState::Deleting);
        assert!(view
            .resource
            .observed
            .iter()
            .all(|report| report.state != ReplicaState::Stopped));
        assert_eq!(
            f.read(QueryKind::AssignmentNode {
                workload_id: permanent_assignment(f.object, 0)
            })
            .await,
            Ok(View::AssignmentNode(Some(f.node)))
        );
    };
    f.fake.change(grant, |engine| engine.observe_failures = 8);
    f.passes(&mut controller, 16).await;
    retains_assignment().await;
    f.fake.change(grant, |engine| {
        engine.observe_failures = 0;
        engine.observe_timeouts = 8;
    });
    let started = tokio::time::Instant::now();
    f.passes(&mut controller, 24).await;
    assert!(started.elapsed() >= Duration::from_secs(2));
    retains_assignment().await;
    for state in [DriverState::Unknown, DriverState::Indeterminate] {
        f.fake.change(grant, |engine| {
            engine.observe_timeouts = 0;
            engine.state = state;
        });
        f.passes(&mut controller, 24).await;
        retains_assignment().await;
        assert!(f
            .view()
            .await
            .unwrap()
            .resource
            .conditions
            .iter()
            .any(|condition| condition.reason == PermanentHold::Observe.reason()));
        f.fake
            .change(grant, |engine| assert_eq!(engine.calls.len(), 2));
    }
    f.fake.change(grant, |engine| {
        engine.state = DriverState::Running { ready: false };
        engine.fault = Some((DriverStep::Stop, Fault::Timeout));
    });
    let started = tokio::time::Instant::now();
    f.passes(&mut controller, 24).await;
    assert!(started.elapsed() >= Duration::from_secs(2));
    retains_assignment().await;
    assert!(f
        .view()
        .await
        .unwrap()
        .resource
        .conditions
        .iter()
        .any(|condition| condition.reason == PermanentHold::Stop.reason()));
    let observations = {
        let engine = f.fake.0.lock().unwrap();
        engine[&grant.permit.id].observations.len()
    };
    f.passes(&mut controller, 24).await;
    f.fake.change(grant, |engine| {
        assert!(engine.observations.len() > observations);
        assert_eq!(engine.calls.len(), 2);
        engine.unknown = None;
    });
    f.passes(&mut controller, 32).await;
    assert!(f.view().await.is_none());
}

#[tokio::test]
async fn absent_after_exit_does_not_create_again_and_backoff_caps_at_64_seconds() {
    let f = ReconcileFixture::build(true, 100).await;
    f.create(permanent_spec(PermanentKind::Vm)).await;
    let mut controller = f.reconciler();
    let grant = f.grant(&mut controller).await;
    f.passes(&mut controller, 16).await;
    f.fake.change(grant, |engine| {
        engine.state = DriverState::Absent;
        engine.exits = 10;
    });
    f.passes(&mut controller, 16).await;
    f.fake.change(grant, |engine| {
        assert_eq!(engine.calls.len(), 2);
        engine.state = DriverState::Exited {
            container: None,
            failed: true,
        };
    });
    assert_eq!(
        f.view().await.unwrap().resource.observed[0].state,
        ReplicaState::Uncertain
    );
    f.passes(&mut controller, 12).await;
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
        panic!("clock missing");
    };
    testing::tick_to(&f.store, at + 63).await;
    f.passes(&mut controller, 12).await;
    f.fake
        .change(grant, |engine| assert_eq!(engine.restarts, 0));
    testing::tick_to(&f.store, at + 64).await;
    f.passes(&mut controller, 12).await;
    f.fake
        .change(grant, |engine| assert_eq!(engine.restarts, 1));
}

#[tokio::test]
async fn role_loss_requires_draining_a_live_replica_and_retires_its_permit() {
    let f = ReconcileFixture::build(true, 100).await;
    f.create(permanent_spec(PermanentKind::Vm)).await;
    let mut controller = f.reconciler();
    let grant = f.grant(&mut controller).await;
    f.passes(&mut controller, 16).await;
    let rev = || async {
        let View::Resource(Resource::Node(host)) = f
            .store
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
            panic!("node missing");
        };
        host.version
    };
    let lose_role = || Mutation::ConfigureNode {
        node: f.node,
        name: None,
        roles: Some(NodeRoles {
            control: true,
            host: Default::default(),
        }),
        budgets: None,
        tenancy: None,
    };
    assert_eq!(
        attempt(&f.store, f.owner, lose_role(), Some(rev().await)).await,
        Applied::Rejected(ErrorCode::RoleHasReservations)
    );
    controller.set_draining(&f.store, true).await.unwrap();
    f.passes(&mut controller, 32).await;
    f.fake.change(grant, |engine| {
        assert_eq!(engine.state, DriverState::Absent)
    });
    commit(&f.store, f.owner, lose_role(), Some(rev().await)).await;
    controller.set_draining(&f.store, false).await.unwrap();
    assert!(matches!(
        controller
            .dispatch(&f.store, grant, ExecutionPath::Local)
            .await,
        Err(ReconcileError::Rejected(ErrorCode::PermanentReportStale))
    ));
    let mut blocked = false;
    for _ in 0..8 {
        blocked |= controller.step(&f.store).await.unwrap()
            == ReconcileStep::PlacementBlocked(ErrorCode::NoRole);
    }
    assert!(blocked);
}

#[tokio::test(start_paused = true)]
async fn rejected_engine_counters_are_operator_readable() {
    let f = ReconcileFixture::build(true, 100).await;
    f.create(permanent_spec(PermanentKind::Vm)).await;
    let mut controller = f.reconciler();
    let work = f.grant(&mut controller).await;
    f.passes(&mut controller, 16).await;
    // The counters change without a lifecycle transition.
    let View::Clock(at) = f.read(QueryKind::Clock).await.unwrap() else {
        panic!("no clock");
    };
    testing::tick_to(&f.store, at + 1).await;
    f.fake.change(work, |engine| engine.exits = 1);
    f.passes(&mut controller, 12).await;
    assert_eq!(f.view().await.unwrap().resource.observed[0].exits, 1);
    f.fake.change(work, |engine| engine.exits = 0);
    let signal = canaverald::ChangeSignal::default();
    let operator = controller.holds();
    let check = async {
        for _ in 0..8 {
            if let Some(issue) = operator.issue().await.unwrap() {
                assert_eq!(issue.object, Some(f.object));
                assert_eq!(issue.code, Some(ErrorCode::PermanentReportStale));
                return;
            }
            tokio::time::advance(Duration::from_secs(1)).await;
        }
        panic!("report rejection never surfaced");
    };
    tokio::select! {
        () = check => {},
        () = controller.run(&f.store, &signal) => panic!("reconciler exited"),
    }
}

const WIDE_REPLICAS: u16 = 2_144;

struct WideStore {
    template: PermanentExecution,
    engine: Arc<WideEngine>,
}

#[derive(Default)]
struct WideEngine {
    observed: std::sync::atomic::AtomicUsize,
    at_restart: std::sync::atomic::AtomicUsize,
    exit_accepted: std::sync::atomic::AtomicBool,
    restarted: tokio::sync::Notify,
}

impl Store for WideStore {
    async fn propose(&self, command: Command) -> StorageResult<Outcome> {
        let Command::V2(command) = command;
        let Mutation::UpdatePermanentRun {
            update: PermanentRunUpdate::Observe(sample),
            ..
        } = command.mutation
        else {
            panic!("unexpected wide-scan command");
        };
        if matches!(sample.state, PermanentObservationState::Exited { .. }) {
            self.engine
                .exit_accepted
                .store(true, std::sync::atomic::Ordering::Relaxed);
        }
        Ok(Applied::Empty.into())
    }

    async fn read(&self, query: Query) -> ReadResult<Versioned<View>> {
        use std::sync::atomic::Ordering;
        let view = match query.kind {
            QueryKind::PermanentReconcile { after, .. } => {
                let position = after.map_or(1, |id| id.as_u128() + 1);
                let items = (position <= u128::from(WIDE_REPLICAS)).then_some(Object {
                    collection: self.template.reservation.unwrap().object.collection,
                    id: id(position),
                });
                View::PermanentReconcile {
                    items: items
                        .into_iter()
                        .map(|object| PermanentReconcileItem {
                            object,
                            replicas: self.template.resource.spec.replica_count(),
                            retiring: None,
                        })
                        .collect(),
                    next_after: items.map(|object| object.id),
                }
            }
            QueryKind::PermanentRunScan { .. } => View::PermanentRunScan {
                work: None,
                next_after: None,
            },
            QueryKind::AssignmentNode { .. } => {
                View::AssignmentNode(Some(self.template.reservation.unwrap().node))
            }
            QueryKind::PermanentExecution { object, replica } => {
                let mut view = self.template.clone();
                view.resource.id = object.id;
                let permit = ReportPermit {
                    id: object.id.as_u128() as u64,
                    ..view.permit.unwrap()
                };
                view.resource.observed[0].permit_id = permit.id;
                view.permit = Some(permit);
                view.reservation.as_mut().unwrap().object = object;
                view.runs = vec![PermanentRun {
                    work: Execution {
                        object,
                        replica,
                        permit,
                    },
                    retiring: false,
                    first_dispatch: Some(id(123)),
                    hold: None,
                    resolution: None,
                    sample: None,
                    exit: (permit.id == u64::from(WIDE_REPLICAS)
                        && self.engine.exit_accepted.load(Ordering::Relaxed))
                    .then_some(PermanentExit {
                        count: 1,
                        observed_at: 100,
                        restart: true,
                    }),
                }];
                View::PermanentExecution(Box::new(view))
            }
            QueryKind::Clock => View::Clock(102),
            _ => panic!("unexpected scan query"),
        };
        Ok(Ok(Versioned {
            cursor: Cursor(0),
            value: view,
        }))
    }

    async fn changes(&self, _: Scope, _: Cursor) -> ReadResult<Batch> {
        panic!("scan used watch transport")
    }
}

struct WideDriver(Arc<WideEngine>);

impl WorkloadDriver for WideDriver {
    async fn seal_create(&mut self, _: DriverOperation) -> Result<(), DriverFault> {
        panic!("scan unexpectedly sealed create")
    }

    async fn observe(
        &mut self,
        work: Execution,
        _: Option<DriverOperation>,
    ) -> Result<DriverObservation, DriverFault> {
        use std::sync::atomic::Ordering;
        let sequence = self.0.observed.fetch_add(1, Ordering::Relaxed) as u64 + 1;
        let last = work.permit.id == u64::from(WIDE_REPLICAS);
        Ok(DriverObservation {
            execution: work,
            sequence,
            state: if last {
                DriverState::Exited {
                    container: None,
                    failed: true,
                }
            } else {
                DriverState::Running { ready: true }
            },
            pending: OperationStatus::Applied,
            exits: u32::from(last),
            restarts: 0,
        })
    }

    async fn create(&mut self, _: DriverOperation, _: &PermanentSpec) -> Result<(), DriverFault> {
        panic!("scan unexpectedly created workload")
    }
    async fn start(&mut self, operation: DriverOperation) -> Result<(), DriverFault> {
        use std::sync::atomic::Ordering;
        assert_eq!(operation.execution.permit.id, u64::from(WIDE_REPLICAS));
        let _ = self.0.at_restart.compare_exchange(
            0,
            self.0.observed.load(Ordering::Relaxed),
            Ordering::Relaxed,
            Ordering::Relaxed,
        );
        self.0.restarted.notify_one();
        Ok(())
    }
    async fn stop(&mut self, _: DriverOperation) -> Result<(), DriverFault> {
        panic!("scan unexpectedly stopped workload")
    }
    async fn destroy(&mut self, _: DriverOperation) -> Result<(), DriverFault> {
        panic!("scan unexpectedly destroyed workload")
    }
}

#[tokio::test(start_paused = true)]
async fn healthy_replicas_do_not_delay_a_full_reconcile_scan() {
    use std::sync::atomic::Ordering;
    let f = ReconcileFixture::build(true, 100).await;
    f.create(permanent_spec(PermanentKind::Vm)).await;
    let mut existing = f.reconciler();
    f.grant(&mut existing).await;
    f.passes(&mut existing, 16).await;
    let engine = Arc::new(WideEngine::default());
    let signal = canaverald::ChangeSignal::default();
    let store = WideStore {
        template: f.view().await.unwrap(),
        engine: engine.clone(),
    };
    let mut controller = Reconciler::new(
        f.node,
        f.directory.path().join("wide"),
        WideDriver(engine.clone()),
    );
    let start = tokio::time::Instant::now();
    tokio::select! {
        () = controller.run(&store, &signal) => panic!("runner exited"),
        () = async {
            tokio::time::timeout(Duration::from_secs(3), engine.restarted.notified()).await.unwrap();
        } => {}
    }
    assert!(start.elapsed() < Duration::from_secs(3));
    let observed = engine.at_restart.load(Ordering::Relaxed);
    assert!(
        (usize::from(WIDE_REPLICAS)..=usize::from(WIDE_REPLICAS) * 2).contains(&observed),
        "{observed}"
    );
}

struct AuditedDriver {
    fake: Fake,
    store: Arc<MemoryStore>,
}

impl AuditedDriver {
    async fn assert_authority(&self, operation: DriverOperation) {
        let work = operation.execution;
        let view = inspect_execution(&*self.store, work.node(), work.object)
            .await
            .unwrap();
        if matches!(operation.step, DriverStep::Create | DriverStep::Start) {
            assert!(view.runnable);
            assert_eq!(view.permit, Some(work.permit));
            assert_eq!(view.reservation_revision, work.permit.reservation_revision);
        } else {
            assert!(view.runs.iter().any(|run| run.work == work && run.retiring));
        }
    }
}

impl WorkloadDriver for AuditedDriver {
    async fn seal_create(&mut self, operation: DriverOperation) -> Result<(), DriverFault> {
        self.fake.seal_create(operation).await
    }

    async fn observe(
        &mut self,
        work: Execution,
        pending: Option<DriverOperation>,
    ) -> Result<DriverObservation, DriverFault> {
        self.fake.observe(work, pending).await
    }
    async fn create(
        &mut self,
        operation: DriverOperation,
        spec: &PermanentSpec,
    ) -> Result<(), DriverFault> {
        self.assert_authority(operation).await;
        self.fake.create(operation, spec).await
    }
    async fn start(&mut self, operation: DriverOperation) -> Result<(), DriverFault> {
        self.assert_authority(operation).await;
        self.fake.start(operation).await
    }
    async fn stop(&mut self, operation: DriverOperation) -> Result<(), DriverFault> {
        self.assert_authority(operation).await;
        self.fake.stop(operation).await
    }
    async fn destroy(&mut self, operation: DriverOperation) -> Result<(), DriverFault> {
        self.assert_authority(operation).await;
        self.fake.destroy(operation).await
    }
}

#[tokio::test]
async fn seeded_workloads_check_every_effect_and_quota_against_an_independent_oracle() {
    let store = Arc::new(MemoryStore::default());
    let (node, owner, object) = seed_local(&*store, id(100), id(101), true, 300).await;
    let directory = tempfile::tempdir().unwrap();
    let fake = Fake::default();
    let mut ceiling = EphemeralPolicy::default();
    ceiling.held.count = 3;
    commit(
        &*store,
        owner,
        Mutation::SetEphemeralCeiling {
            organisation_id: id(3),
            policy: ceiling,
        },
        None,
    )
    .await;
    let objects = [
        object,
        Object {
            id: id(4010),
            ..object
        },
        Object {
            id: id(4020),
            ..object
        },
    ];
    let create = |object| Mutation::CreatePermanent {
        object,
        spec: Box::new(permanent_spec(PermanentKind::Vm)),
        manager: PermanentManager::Direct,
    };
    for object in objects {
        commit(&*store, owner, create(object), None).await;
    }
    let fresh = || {
        Reconciler::new(
            node,
            directory.path().join("journal"),
            AuditedDriver {
                fake: fake.clone(),
                store: store.clone(),
            },
        )
    };
    let mut controller = fresh();
    let mut rng: u64 = std::env::var("CANAVERAL_TEST_SEED")
        .ok()
        .map_or(47, |value| value.parse().unwrap());
    eprintln!("multi-workload seed {rng}");
    let demand = objects.map(|object| permanent_assignment(object, 0));
    let mut deleting = BTreeSet::new();
    let mut scripted = BTreeSet::new();
    let mut quota_probed = false;
    for turn in 0..180 {
        rng = rng.wrapping_mul(6364136223846793005).wrapping_add(1);
        // Keep enough uninterrupted turns for all cursors to cycle.
        if rng >> 62 == 1 {
            controller = fresh();
        }
        for object in objects {
            let Ok(view) = inspect_execution(&*store, node, object).await else {
                continue;
            };
            if let Some(permit) = view.permit {
                if scripted.insert(permit.id) {
                    fake.change(
                        Execution {
                            object,
                            replica: 0,
                            permit,
                        },
                        |engine| {
                            engine.fault = Some((DriverStep::Start, Fault::LostReply));
                        },
                    );
                }
            }
        }
        let count_before_delete = objects
            .iter()
            .filter(|object| !deleting.contains(*object))
            .count();
        if turn >= 70 && count_before_delete > 0 && (turn % 7 == 0) {
            let object = objects
                .into_iter()
                .filter(|object| !deleting.contains(object))
                .nth((rng % count_before_delete as u64) as usize)
                .unwrap();
            let version = inspect_execution(&*store, node, object)
                .await
                .unwrap()
                .resource
                .version;
            commit(
                &*store,
                owner,
                Mutation::DeletePermanent { object },
                Some(version),
            )
            .await;
            deleting.insert(object);
            if !quota_probed {
                let other = Object {
                    id: id(4030),
                    ..object
                };
                assert_eq!(
                    attempt(&*store, owner, create(other), None).await,
                    Applied::Rejected(ErrorCode::PermanentQuota)
                );
                quota_probed = true;
            }
        }
        controller.step(&*store).await.unwrap();
        let View::CapacityLedger(ledger) = store
            .read(Query {
                actor: Actor::Internal,
                at: 0,
                kind: QueryKind::CapacityLedger { node },
            })
            .await
            .unwrap()
            .unwrap()
            .value
        else {
            panic!("no ledger");
        };
        assert!(ledger.reservations.keys().all(|id| demand.contains(id)));
        assert_eq!(
            ledger
                .reservations
                .values()
                .map(|row| row.resources.cpu_millicores)
                .sum::<u64>(),
            100 * ledger.reservations.len() as u64
        );
        for engine in fake.0.lock().unwrap().values() {
            assert!(
                engine
                    .calls
                    .iter()
                    .filter(|op| op.step == DriverStep::Start)
                    .count()
                    <= 1
            );
            if matches!(engine.state, DriverState::Running { .. }) {
                let work = engine.calls.last().unwrap().execution;
                assert!(ledger
                    .reservations
                    .contains_key(&permanent_assignment(work.object, work.replica)));
            }
        }
    }
    assert!(quota_probed);
    for object in objects {
        assert_eq!(
            inspect_execution(&*store, node, object).await,
            Err(ErrorCode::NotFound)
        );
        let replacement = Object {
            id: id(object.id.as_u128() + 100),
            ..object
        };
        commit(&*store, owner, create(replacement), None).await;
    }
    for id in demand {
        let view = store
            .read(Query {
                actor: Actor::Node(node),
                at: 0,
                kind: QueryKind::AssignmentNode { workload_id: id },
            })
            .await
            .unwrap()
            .unwrap()
            .value;
        assert_eq!(view, View::AssignmentNode(None));
    }
}

#[tokio::test]
async fn automatic_hold_resolution_requires_a_definite_replica_state() {
    for final_state in [
        DriverState::Running { ready: false },
        DriverState::Stopped,
        DriverState::Absent,
    ] {
        let f = ReconcileFixture::build(true, 100).await;
        f.create(permanent_spec(PermanentKind::Vm)).await;
        let mut controller = f.reconciler();
        let grant = f.grant(&mut controller).await;
        f.passes(&mut controller, 16).await;
        f.delete().await;
        f.fake
            .change(grant, |engine| engine.state = DriverState::Indeterminate);
        f.passes(&mut controller, 12).await;
        let holds = || async {
            f.view()
                .await
                .unwrap()
                .resource
                .conditions
                .iter()
                .any(|condition| condition.reason == PermanentHold::Observe.reason())
        };
        assert!(holds().await);
        f.fake.change(grant, |engine| {
            engine.state = DriverState::Exited {
                container: Some("partial".into()),
                failed: true,
            }
        });
        f.passes(&mut controller, 16).await;
        assert!(holds().await);
        f.fake.change(grant, |engine| {
            assert_eq!(engine.calls.len(), 2);
            engine.state = final_state;
        });
        f.passes(&mut controller, 32).await;
        assert!(f.view().await.is_none());
    }
}

#[tokio::test]
async fn clearing_drain_before_first_observation_never_reopens_a_permit() {
    let f = ReconcileFixture::build(true, 100).await;
    f.create(permanent_spec(PermanentKind::Vm)).await;
    let mut controller = f.reconciler();
    let grant = f.grant(&mut controller).await;
    controller.set_draining(&f.store, true).await.unwrap();
    controller.set_draining(&f.store, false).await.unwrap();
    assert!(!f.view().await.unwrap().runnable);
    assert!(matches!(
        controller
            .dispatch(&f.store, grant, ExecutionPath::Local)
            .await,
        Err(ReconcileError::Rejected(ErrorCode::PermanentReportStale))
    ));
    assert!(f
        .fake
        .0
        .lock()
        .unwrap()
        .values()
        .all(|engine| engine.calls.is_empty() && engine.observations.is_empty()));
}

#[tokio::test]
async fn stale_observation_and_exit_proof_cannot_discharge_owned_cleanup() {
    let f = ReconcileFixture::build(true, 100).await;
    f.create(permanent_spec(PermanentKind::Vm)).await;
    let mut controller = f.reconciler();
    let grant = f.grant(&mut controller).await;
    f.passes(&mut controller, 16).await;
    f.delete().await;
    f.fake.change(grant, |engine| {
        engine.state = DriverState::Absent;
        engine.wrong_observation = Some(Execution {
            permit: ReportPermit {
                generation: grant.generation() + 1,
                ..grant.permit
            },
            ..grant
        });
    });
    f.passes(&mut controller, 16).await;
    let old = f.view().await.unwrap().resource.observed[0].clone();
    assert_ne!(old.state, ReplicaState::Stopped);
    assert_eq!(
        f.read(QueryKind::AssignmentNode {
            workload_id: permanent_assignment(f.object, 0)
        })
        .await,
        Ok(View::AssignmentNode(Some(f.node)))
    );
    f.fake.change(grant, |engine| {
        engine.state = DriverState::Stopped;
        engine.wrong_observation = None;
    });
    commit(
        &f.store,
        Actor::Node(f.node),
        Mutation::ReportPermanent {
            object: f.object,
            report: ReplicaReport {
                sequence: old.sequence + 1,
                state: ReplicaState::Stopped,
                stop_evidence: Some(StopEvidence::ExitConfirmed),
                ..old
            },
        },
        None,
    )
    .await;
    f.passes(&mut controller, 32).await;
    assert!(f.view().await.is_none());
    f.fake.change(grant, |engine| {
        assert!(engine.calls.iter().any(|op| op.step == DriverStep::Destroy));
        assert_eq!(engine.state, DriverState::Absent);
    });
}

#[tokio::test]
async fn rejected_absence_cannot_clear_a_retiring_hold() {
    let f = ReconcileFixture::build(true, 100).await;
    f.create(permanent_spec(PermanentKind::Vm)).await;
    let mut controller = f.reconciler();
    let grant = f.grant(&mut controller).await;
    f.passes(&mut controller, 16).await;
    // The counters change without a lifecycle transition.
    let View::Clock(at) = f.read(QueryKind::Clock).await.unwrap() else {
        panic!("no clock");
    };
    testing::tick_to(&f.store, at + 1).await;
    f.fake.change(grant, |engine| engine.exits = 1);
    f.passes(&mut controller, 12).await;
    assert_eq!(f.view().await.unwrap().resource.observed[0].exits, 1);
    f.delete().await;
    f.fake
        .change(grant, |engine| engine.state = DriverState::Indeterminate);
    f.passes(&mut controller, 16).await;
    f.fake.change(grant, |engine| {
        engine.state = DriverState::Absent;
        engine.exits = 0;
    });
    let mut rejected = false;
    for _ in 0..24 {
        match controller.step(&f.store).await {
            Err(ReconcileError::Rejected(ErrorCode::PermanentReportStale)) => rejected = true,
            other => {
                other.unwrap();
            }
        }
    }
    assert!(rejected);
    let view = f.view().await.unwrap();
    assert_eq!(view.runs[0].hold, Some(PermanentHold::Observe));
    assert_ne!(view.resource.observed[0].state, ReplicaState::Stopped);
}

#[tokio::test]
async fn confirmed_exit_then_absence_restarts_with_a_new_permit() {
    let f = ReconcileFixture::build(true, 100).await;
    f.create(permanent_spec(PermanentKind::Vm)).await;
    let mut controller = f.reconciler();
    let grant = f.grant(&mut controller).await;
    f.passes(&mut controller, 16).await;
    f.fake.change(grant, |engine| {
        engine.exits = 1;
        engine.state = DriverState::Exited {
            container: None,
            failed: true,
        };
    });
    f.passes(&mut controller, 8).await;
    f.fake
        .change(grant, |engine| engine.state = DriverState::Unknown);
    f.passes(&mut f.reconciler(), 12).await;
    let unknown = f.view().await.unwrap();
    assert_eq!(unknown.runs[0].hold, Some(PermanentHold::Observe));
    assert!(unknown.reservation.is_some());
    assert_eq!(unknown.permit, Some(grant.permit));
    f.fake
        .change(grant, |engine| engine.state = DriverState::Absent);
    f.passes(&mut controller, 20).await;
    assert_eq!(
        f.read(QueryKind::AssignmentNode {
            workload_id: permanent_assignment(f.object, 0)
        })
        .await,
        Ok(View::AssignmentNode(None))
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
    f.passes(&mut f.reconciler(), 28).await;
    let running = f.view().await.unwrap();
    let replacement = Execution {
        permit: running.permit.unwrap(),
        ..grant
    };
    assert_ne!(replacement.permit, grant.permit);
    assert_eq!(running.resource.observed[0].state, ReplicaState::Ready);

    f.fake.change(replacement, |engine| {
        engine.exits = 1;
        engine.state = DriverState::Exited {
            container: None,
            failed: true,
        };
    });
    f.passes(&mut controller, 8).await;
    let exit = f.view().await.unwrap().runs[0].exit.unwrap();
    f.fake
        .change(replacement, |engine| engine.state = DriverState::Absent);
    f.passes(&mut controller, 20).await;
    testing::tick_to(&f.store, exit.observed_at + 3).await;
    f.passes(&mut f.reconciler(), 12).await;
    let blocked = f.view().await.unwrap();
    assert!(blocked.restart_blocked);
    assert_eq!(blocked.permit, Some(replacement.permit));
    assert!(blocked.reservation.is_none());
    testing::tick_to(&f.store, exit.observed_at + 4).await;
    f.passes(&mut f.reconciler(), 28).await;
    let restarted = f.view().await.unwrap();
    assert_ne!(restarted.permit.unwrap(), replacement.permit);
    assert_eq!(restarted.resource.observed[0].state, ReplicaState::Ready);
}

#[tokio::test]
async fn driver_fixtures_refuse_unseen_permits_and_sealed_ids() {
    let f = ReconcileFixture::build(true, 100).await;
    f.create(permanent_spec(PermanentKind::Vm)).await;
    let old = f.grant(&mut f.reconciler()).await;
    let unseen = Execution {
        permit: ReportPermit {
            id: old.permit.id + 1,
            ..old.permit
        },
        ..old
    };
    let path = f.directory.path().join("engine.json");
    std::fs::write(
        &path,
        serde_json::to_vec(&ProcessEngines::from([(
            old.permit.id,
            Engine {
                work: Some(old),
                ..Engine::default()
            },
        )]))
        .unwrap(),
    )
    .unwrap();
    let operation = DriverOperation {
        execution: old,
        step: DriverStep::Create,
        id: id(5000),
        restart_container: None,
    };
    let spec = permanent_spec(PermanentKind::Vm);
    let mut fake = f.fake.clone();
    fake.change(old, |_| {});
    let mut process = ProcessDriver {
        file: path,
        checkpoint: String::new(),
    };
    let mut failures = Vec::new();
    if fake.observe(unseen, None).await.unwrap().state != DriverState::Unknown {
        failures.push("memory missing permit");
    }
    if process.observe(unseen, None).await.unwrap().state != DriverState::Unknown {
        failures.push("process missing permit");
    }
    assert_eq!(
        fake.observe(old, Some(operation)).await.unwrap().pending,
        OperationStatus::NotApplied
    );
    assert_eq!(
        process.observe(old, Some(operation)).await.unwrap().pending,
        OperationStatus::NotApplied
    );
    if fake.create(operation, &spec).await.is_ok() {
        failures.push("memory accepted sealed ID");
    }
    if process.create(operation, &spec).await.is_ok() {
        failures.push("process accepted sealed ID");
    }
    assert!(failures.is_empty(), "{failures:?}");
    let fresh = DriverOperation {
        execution: unseen,
        id: id(5001),
        ..operation
    };
    fake.create(fresh, &spec).await.unwrap();
    fake.create(fresh, &spec).await.unwrap();
    fake.change(unseen, |engine| assert_eq!(engine.calls, [fresh]));
    process.create(fresh, &spec).await.unwrap();
    let mut restarted = ProcessDriver {
        file: process.file,
        checkpoint: String::new(),
    };
    restarted.create(fresh, &spec).await.unwrap();
    let engines: ProcessEngines =
        serde_json::from_slice(&std::fs::read(restarted.file).unwrap()).unwrap();
    assert_eq!(engines[&unseen.permit.id].calls, [fresh]);
}

struct ReplicaScan {
    template: PermanentExecution,
    count: u16,
    all_error: std::sync::atomic::AtomicBool,
    report_progress: std::sync::atomic::AtomicBool,
    read_attempts: std::sync::atomic::AtomicUsize,
    first_pass_reads: std::sync::atomic::AtomicUsize,
    page_reads: std::sync::atomic::AtomicUsize,
    accepted: Mutex<BTreeSet<(Uuid, u16)>>,
    last_slot: Mutex<Option<(Uuid, u16)>>,
    next_after_probe: Mutex<Option<Option<(Uuid, u16)>>>,
}

impl Store for ReplicaScan {
    async fn propose(&self, command: Command) -> StorageResult<Outcome> {
        let Command::V2(command) = command;
        let Mutation::UpdatePermanentRun {
            work,
            update: PermanentRunUpdate::Observe(_),
        } = command.mutation
        else {
            panic!("unexpected command in scan");
        };
        if work.object.id == id(1) && work.replica == 0 {
            Ok(Applied::Rejected(ErrorCode::PermanentReportStale).into())
        } else {
            self.accepted
                .lock()
                .unwrap()
                .insert((work.object.id, work.replica));
            if self
                .report_progress
                .load(std::sync::atomic::Ordering::Relaxed)
            {
                Ok(Applied::Resource(Resource::Permanent(Box::new(
                    self.template.resource.clone(),
                )))
                .into())
            } else {
                Ok(Applied::Empty.into())
            }
        }
    }

    async fn read(&self, query: Query) -> ReadResult<Versioned<View>> {
        use std::sync::atomic::Ordering;
        let view = match query.kind {
            QueryKind::PermanentReconcile { after, .. } => {
                self.page_reads.fetch_add(1, Ordering::Relaxed);
                let position = after.map_or(1, |id| id.as_u128() + 1);
                let items = (position <= u128::from(self.count)).then_some(Object {
                    collection: self.template.reservation.unwrap().object.collection,
                    id: id(position),
                });
                if items.is_none() {
                    let attempts = self.read_attempts.load(Ordering::Relaxed);
                    let _ = self.first_pass_reads.compare_exchange(
                        0,
                        attempts,
                        Ordering::Relaxed,
                        Ordering::Relaxed,
                    );
                }
                View::PermanentReconcile {
                    items: items
                        .into_iter()
                        .map(|object| PermanentReconcileItem {
                            object,
                            replicas: 2,
                            retiring: None,
                        })
                        .collect(),
                    next_after: items.map(|object| object.id),
                }
            }
            QueryKind::PermanentRunScan { .. } => View::PermanentRunScan {
                work: None,
                next_after: None,
            },
            QueryKind::AssignmentNode { .. } => {
                View::AssignmentNode(Some(self.template.reservation.unwrap().node))
            }
            QueryKind::PermanentExecution { object, replica } => {
                self.read_attempts.fetch_add(1, Ordering::Relaxed);
                let slot = (object.id, replica);
                *self.last_slot.lock().unwrap() = Some(slot);
                let mut probe = self.next_after_probe.lock().unwrap();
                if *probe == Some(None) {
                    *probe = Some(Some(slot));
                }
                drop(probe);
                if self.all_error.load(Ordering::Relaxed) {
                    return Ok(Err(ErrorCode::PermanentReportStale));
                }
                let mut view = self.template.clone();
                view.resource.id = object.id;
                view.resource.observed.clear();
                let permit = ReportPermit {
                    id: (object.id.as_u128() as u64) * 2 + u64::from(replica),
                    ..view.permit.unwrap()
                };
                view.permit = Some(permit);
                view.reservation.as_mut().unwrap().object = object;
                view.reservation.as_mut().unwrap().replica = replica;
                view.runs = vec![PermanentRun {
                    work: Execution {
                        object,
                        replica,
                        permit,
                    },
                    retiring: false,
                    first_dispatch: Some(id(123)),
                    hold: None,
                    resolution: None,
                    exit: None,
                    sample: None,
                }];
                View::PermanentExecution(Box::new(view))
            }
            _ => panic!("unexpected scan query"),
        };
        Ok(Ok(Versioned {
            cursor: Cursor(0),
            value: view,
        }))
    }

    async fn changes(&self, _: Scope, _: Cursor) -> ReadResult<Batch> {
        panic!("scan used watch transport")
    }
}

#[tokio::test(start_paused = true)]
async fn bad_replica_does_not_hide_healthy_siblings() {
    let f = ReconcileFixture::build(true, 200).await;
    f.create(permanent_spec(PermanentKind::Vm)).await;
    f.grant(&mut f.reconciler()).await;
    let mut template = f.view().await.unwrap();
    let mut service = permanent_spec(PermanentKind::Service);
    let PermanentConfig::Service(spec) = &mut service.workload else {
        unreachable!()
    };
    spec.replicas = 2;
    template.resource.spec = service;
    let scan = ReplicaScan {
        template,
        count: 3,
        all_error: false.into(),
        report_progress: false.into(),
        read_attempts: 0.into(),
        first_pass_reads: 0.into(),
        page_reads: 0.into(),
        accepted: Default::default(),
        last_slot: Default::default(),
        next_after_probe: Default::default(),
    };
    let mut controller = Reconciler::new(
        f.node,
        f.directory.path().join("scan"),
        WideDriver(Arc::new(WideEngine::default())),
    );
    let signal = canaverald::ChangeSignal::default();
    let check = async {
        for _ in 0..10 {
            tokio::time::sleep(Duration::from_secs(1)).await;
            if scan.accepted.lock().unwrap().len() == 5 {
                return;
            }
        }
        panic!("healthy slots skipped: {:?}", scan.accepted.lock().unwrap());
    };
    tokio::select! {
        () = check => {},
        () = controller.run(&scan, &signal) => panic!("runner exited"),
    }
}

#[tokio::test]
async fn committed_stop_without_drain_refuses_dispatch() {
    let f = ReconcileFixture::build(true, 100).await;
    f.create(permanent_spec(PermanentKind::Vm)).await;
    let mut controller = f.reconciler();
    let work = f.grant(&mut controller).await;
    assert!(f.view().await.unwrap().runnable);
    commit(
        &f.store,
        Actor::Node(f.node),
        Mutation::ReportPermanent {
            object: f.object,
            report: ReplicaReport {
                permit_id: work.permit.id,
                generation: work.generation(),
                replica: work.replica,
                sequence: 1,
                exits: 0,
                restarts: 0,
                state: ReplicaState::Stopped,
                stop_evidence: Some(StopEvidence::AbsenceConfirmed),
            },
        },
        None,
    )
    .await;
    let view = f.view().await.unwrap();
    assert!(view.runs.is_empty());
    assert_eq!(view.permit, Some(work.permit));
    assert!(matches!(
        controller
            .dispatch(&f.store, work, ExecutionPath::Local)
            .await,
        Err(ReconcileError::Rejected(ErrorCode::PermanentReportStale))
    ));
    f.fake
        .change(work, |engine| assert!(engine.observations.is_empty()));
}

#[tokio::test]
async fn delayed_same_counter_sample_cannot_reverse_readiness() {
    let f = ReconcileFixture::build(true, 100).await;
    f.create(permanent_spec(PermanentKind::Vm)).await;
    let mut controller = f.reconciler();
    let work = f.grant(&mut controller).await;
    f.passes(&mut controller, 16).await;
    let before = f.view().await.unwrap();
    assert_eq!(before.resource.observed[0].state, ReplicaState::Ready);
    let sample = before.runs[0].sample.unwrap();
    for delayed in [sample.sequence - 1, sample.sequence] {
        f.fake.change(work, |engine| {
            engine.state = DriverState::Running { ready: false };
            engine.delayed_sequence = Some(delayed);
        });
        controller = f.reconciler();
        assert!(matches!(
            controller.step(&f.store).await,
            Err(ReconcileError::Rejected(ErrorCode::PermanentReportStale))
        ));
    }
    let after = f.view().await.unwrap();
    assert_eq!(after.resource.observed, before.resource.observed);
    assert_eq!(after.runs[0].sample, Some(sample));
    f.passes(&mut controller, 10).await;
    assert_eq!(
        f.view().await.unwrap().resource.observed[0].state,
        ReplicaState::NotReady
    );
    let last_definite = f.view().await.unwrap().runs[0].sample.unwrap().sequence;
    f.fake.change(work, |engine| {
        engine.state = DriverState::Indeterminate;
        // Leave a sequence between the last definite and the new ambiguous
        // sample, as an engine could have buffered that older reply.
        engine.sequence += 1;
    });
    f.reconciler().step(&f.store).await.unwrap();
    let held = f.view().await.unwrap().runs[0];
    assert_eq!(held.hold, Some(PermanentHold::Observe));
    f.fake.change(work, |engine| {
        engine.state = DriverState::Running { ready: true };
        engine.delayed_sequence = Some(last_definite + 1);
    });
    assert!(matches!(
        f.reconciler().step(&f.store).await,
        Err(ReconcileError::Rejected(ErrorCode::PermanentReportStale))
    ));
    assert_eq!(f.view().await.unwrap().runs[0], held);
}

#[tokio::test(start_paused = true)]
async fn all_error_scan_waits_for_ticks_and_recovers() {
    use std::sync::atomic::Ordering;
    let f = ReconcileFixture::build(true, 200).await;
    f.create(permanent_spec(PermanentKind::Vm)).await;
    f.grant(&mut f.reconciler()).await;
    let mut template = f.view().await.unwrap();
    let mut service = permanent_spec(PermanentKind::Service);
    let PermanentConfig::Service(spec) = &mut service.workload else {
        unreachable!()
    };
    spec.replicas = 2;
    template.resource.spec = service;
    let scan = ReplicaScan {
        template,
        count: 1_056,
        all_error: true.into(),
        report_progress: false.into(),
        read_attempts: 0.into(),
        first_pass_reads: 0.into(),
        page_reads: 0.into(),
        accepted: Default::default(),
        last_slot: Default::default(),
        next_after_probe: Default::default(),
    };
    let slots = usize::from(scan.count) * 2;
    let signal = canaverald::ChangeSignal::default();
    let mut controller = Reconciler::new(
        f.node,
        f.directory.path().join("all-error"),
        WideDriver(Arc::new(WideEngine::default())),
    );
    let issue = controller.holds();
    let check = async {
        for _ in 0..128 {
            tokio::task::yield_now().await;
        }
        assert_eq!(scan.first_pass_reads.load(Ordering::Relaxed), slots);
        assert_eq!(scan.read_attempts.load(Ordering::Relaxed), slots);
        assert!(scan.accepted.lock().unwrap().is_empty());
        let pages_per_pass = usize::from(scan.count) + 1;
        assert!(scan.page_reads.load(Ordering::Relaxed) <= pages_per_pass * 2);
        assert_eq!(
            issue.issue().await.unwrap().unwrap().code,
            Some(ErrorCode::PermanentReportStale)
        );
        // Servicing an operator request can wake one more pass. Let it
        // finish before advancing time so the next tick starts at the head.
        for _ in 0..128 {
            tokio::task::yield_now().await;
        }
        let pages_at_rest = scan.page_reads.load(Ordering::Relaxed);
        assert!(pages_at_rest <= pages_per_pass * 3);
        for _ in 0..128 {
            tokio::task::yield_now().await;
        }
        assert_eq!(
            scan.read_attempts.load(Ordering::Relaxed),
            slots,
            "re-read an execution without a tick"
        );
        assert_eq!(
            scan.page_reads.load(Ordering::Relaxed),
            pages_at_rest,
            "rescanned the index without a tick"
        );
        scan.all_error.store(false, Ordering::Relaxed);
        tokio::time::advance(Duration::from_secs(1)).await;
        for _ in 0..128 {
            tokio::task::yield_now().await;
        }
        assert_eq!(scan.accepted.lock().unwrap().len(), slots - 1);
        assert_eq!(scan.read_attempts.load(Ordering::Relaxed), slots * 2);

        // Continuous progress would run more passes without an explicit
        // wake budget. Leave the scan partway through a pass and resume.
        scan.report_progress.store(true, Ordering::Relaxed);
        signal.notify();
        for _ in 0..128 {
            tokio::task::yield_now().await;
        }
        let limit = canaverald::reconcile::MAX_RECONCILE_STEPS_PER_WAKE;
        let visits = scan.read_attempts.load(Ordering::Relaxed) - slots * 2;
        assert!(
            visits > slots && visits <= limit,
            "{visits} execution reads"
        );
        let (last, replica) = scan.last_slot.lock().unwrap().unwrap();
        assert_ne!((last, replica), (id(u128::from(scan.count)), 1));
        *scan.next_after_probe.lock().unwrap() = Some(None);
        tokio::time::advance(Duration::from_secs(1)).await;
        for _ in 0..128 {
            tokio::task::yield_now().await;
        }
        let next = if replica == 0 {
            (last, 1)
        } else {
            (id(last.as_u128() + 1), 0)
        };
        assert_eq!(*scan.next_after_probe.lock().unwrap(), Some(Some(next)));
    };
    tokio::select! {
        () = check => {},
        () = controller.run(&scan, &signal) => panic!("runner exited"),
    }
}

#[tokio::test]
async fn confirmed_service_absence_honours_the_exited_containers_policy() {
    for (policy, failed, restarts) in [
        (RestartPolicy::Always, false, true),
        (RestartPolicy::OnFailure, true, true),
        (RestartPolicy::OnFailure, false, false),
        (RestartPolicy::Never, true, false),
    ] {
        let mut f = ReconcileFixture::build(true, 200).await;
        let Collection::Permanent { project, .. } = f.object.collection else {
            unreachable!()
        };
        f.object.collection = Collection::Permanent {
            project,
            resource_kind: PermanentKind::Service,
        };
        let mut spec = permanent_spec(PermanentKind::Service);
        let PermanentConfig::Service(service) = &mut spec.workload else {
            unreachable!()
        };
        service.containers[0].restart_policy = policy;
        let name = service.containers[0].name.clone();
        f.create(spec).await;
        let mut controller = f.reconciler();
        let old = f.grant(&mut controller).await;
        f.passes(&mut controller, 16).await;
        f.fake
            .change(old, |engine| engine.state = DriverState::Indeterminate);
        f.passes(&mut controller, 8).await;
        assert_eq!(
            f.view().await.unwrap().runs[0].hold,
            Some(PermanentHold::Observe)
        );
        f.fake.change(old, |engine| {
            engine.state = DriverState::Exited {
                container: Some(name),
                failed,
            };
            engine.exits = 1;
        });
        controller = f.reconciler();
        f.passes(&mut controller, 8).await;
        let before = f.view().await.unwrap();
        assert_eq!(before.runs[0].hold, Some(PermanentHold::Observe));
        let exit = before.runs[0].exit.unwrap();
        f.fake
            .change(old, |engine| engine.state = DriverState::Absent);
        f.passes(&mut f.reconciler(), 24).await;
        let stopped = f.view().await.unwrap();
        assert_eq!(stopped.resource.observed[0].state, ReplicaState::Stopped);
        assert_eq!(stopped.reservation.is_some(), restarts);
        assert!(stopped.restart_blocked);
        assert_eq!(
            attempt(
                &f.store,
                Actor::Node(f.node),
                Mutation::PermitPermanentReport {
                    object: f.object,
                    replica: 0,
                    generation: old.generation(),
                    node: f.node,
                },
                None
            )
            .await,
            Applied::Rejected(ErrorCode::PermanentBusy)
        );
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
            panic!("no ledger")
        };
        assert_eq!(
            attempt(
                &f.store,
                Actor::Node(f.node),
                Mutation::AssignPermanent {
                    node: f.node,
                    expected_revision: ledger.revision,
                    object: f.object,
                    replica: 0,
                    generation: old.generation(),
                },
                None
            )
            .await,
            Applied::Rejected(ErrorCode::PermanentBusy)
        );
        testing::tick_to(&f.store, exit.observed_at + 1).await;
        f.passes(&mut f.reconciler(), 16).await;
        assert_eq!(f.view().await.unwrap().reservation.is_some(), restarts);
        testing::tick_to(&f.store, exit.observed_at + if restarts { 2 } else { 64 }).await;
        f.passes(&mut f.reconciler(), 24).await;
        let after = f.view().await.unwrap();
        if restarts {
            assert_ne!(
                after.permit,
                Some(old.permit),
                "{policy:?}, failed={failed}"
            );
            assert_eq!(after.resource.observed[0].state, ReplicaState::Ready);
        } else {
            assert_eq!(after.permit, Some(old.permit));
            assert!(after.reservation.is_none());
        }
        f.fake.change(old, |engine| {
            assert_eq!(
                engine
                    .calls
                    .iter()
                    .map(|call| call.step)
                    .collect::<Vec<_>>(),
                [DriverStep::Create, DriverStep::Start]
            );
        });
    }
}

#[tokio::test]
async fn absent_restart_survives_kills_before_and_after_each_effect() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let engine_file = root.join("engine.json");
    let store = canaveral_store::SqliteStore::create(root.join("store.db"), durable_identity())
        .await
        .unwrap();
    std::fs::write(&engine_file, b"{}").unwrap();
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
    kill_at(root, "ready").await;

    change_process_engine(&engine_file, 1, |engine| {
        engine.state = DriverState::Exited {
            container: None,
            failed: true,
        };
        engine.exits = 1;
    });
    kill_at(root, "exit_timestamp").await;
    change_process_engine(&engine_file, 1, |engine| engine.state = DriverState::Absent);
    for step in [
        "restart_stop_committed",
        "restart_cleanup_complete",
        "restart_unassigned",
    ] {
        kill_at(root, step).await;
    }
    let store = canaveral_store::SqliteStore::open(root.join("store.db"), durable_identity())
        .await
        .unwrap();
    let stopped = inspect_execution(&store, node, object).await.unwrap();
    assert!(stopped.restart_blocked);
    assert!(stopped.runs.is_empty());
    assert!(stopped.reservation.is_none());
    let View::Clock(at) = store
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
        panic!("no clock")
    };
    testing::tick_to(&store, at + 1).await;
    let blocked = inspect_execution(&store, node, object).await.unwrap();
    assert!(blocked.restart_blocked);
    testing::tick_to(&store, at + 2).await;
    store.shutdown().await.unwrap();

    for step in [
        "restart_assigned",
        "replacement_permit",
        "before_Create",
        "after_Create",
        "before_Start",
        "after_Start",
        "replacement_ready",
    ] {
        kill_at(root, step).await;
    }
    let engines: ProcessEngines =
        serde_json::from_slice(&std::fs::read(engine_file).unwrap()).unwrap();
    for permit in [1, 2] {
        assert_eq!(
            engines[&permit]
                .calls
                .iter()
                .map(|call| call.step)
                .collect::<Vec<_>>(),
            [DriverStep::Create, DriverStep::Start]
        );
    }
    assert_eq!(engines[&1].state, DriverState::Absent);
    assert_eq!(engines[&2].state, DriverState::Running { ready: true });
}

#[tokio::test]
async fn fresh_permit_can_create_without_an_engine_record() {
    let f = ReconcileFixture::build(true, 100).await;
    f.create(permanent_spec(PermanentKind::Vm)).await;
    let work = f.grant(&mut f.reconciler()).await;
    assert!(f.fake.0.lock().unwrap().is_empty());
    let mut controller = f.reconciler();
    for _ in 0..16 {
        controller.step(&f.store).await.unwrap();
    }
    let view = f.view().await.unwrap();
    assert_eq!(view.resource.observed[0].state, ReplicaState::Ready);
    f.fake
        .change(work, |engine| assert_eq!(engine.calls.len(), 2));
}

#[tokio::test(start_paused = true)]
async fn committed_observation_hold_can_be_cleared_without_local_flag() {
    let f = ReconcileFixture::build(true, 100).await;
    f.create(permanent_spec(PermanentKind::Vm)).await;
    let mut controller = f.reconciler();
    let work = f.grant(&mut controller).await;
    commit(
        &f.store,
        Actor::Node(f.node),
        Mutation::UpdatePermanentRun {
            work,
            update: PermanentRunUpdate::Track { retiring: false },
        },
        None,
    )
    .await;
    commit(
        &f.store,
        Actor::Node(f.node),
        Mutation::UpdatePermanentRun {
            work,
            update: PermanentRunUpdate::Observe(PermanentObservation {
                sequence: 1,
                exits: 0,
                restarts: 0,
                state: PermanentObservationState::Indeterminate {
                    reason: PermanentHold::Observe,
                },
                uncertain_if_live: false,
            }),
        },
        None,
    )
    .await;
    assert!(controller.clear_observation(&f.store, work).await.unwrap());
    assert_eq!(
        f.view().await.unwrap().runs[0].resolution,
        Some(PermanentResolution::Operator)
    );
}

#[tokio::test]
async fn kill_after_dispatch_marker_holds_the_original_create() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let store = canaveral_store::SqliteStore::create(root.join("store.db"), durable_identity())
        .await
        .unwrap();
    std::fs::write(root.join("engine.json"), b"{}").unwrap();
    let (_, owner, object) = seed_local(&store, id(100), id(101), true, 100).await;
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

    kill_at(root, "permit").await;
    kill_at(root, "dispatch_journalled").await;
    assert_eq!(std::fs::read(root.join("engine.json")).unwrap(), b"{}");

    // Reopening first commits the journalled operation, then dies before it
    // calls an engine that has never heard of this execution. A transient
    // observer failure before this commit carries no dispatch evidence.
    kill_at(root, "dispatch_marked_after_error").await;
    assert_eq!(std::fs::read(root.join("engine.json")).unwrap(), b"{}");
    let store = canaveral_store::SqliteStore::open(root.join("store.db"), durable_identity())
        .await
        .unwrap();
    let node = NodeActor {
        node_id: id(101),
        incarnation: 1,
    };
    let run = inspect_execution(&store, node, object).await.unwrap().runs[0];
    let create = DriverOperation {
        execution: run.work,
        step: DriverStep::Create,
        id: run.first_dispatch.unwrap(),
        restart_container: None,
    };
    commit(
        &store,
        Actor::Node(node),
        Mutation::UpdatePermanentRun {
            work: run.work,
            update: PermanentRunUpdate::Hold(PermanentHold::Create),
        },
        None,
    )
    .await;
    store.shutdown().await.unwrap();

    kill_at(root, "operator_cleared").await;
    kill_at(root, "ready").await;
    let driver = ProcessDriver {
        file: root.join("engine.json"),
        checkpoint: String::new(),
    };
    assert!(driver.operation(create).await.is_ok());
    let engines: ProcessEngines =
        serde_json::from_slice(&std::fs::read(driver.file).unwrap()).unwrap();
    assert_eq!(engines[&run.work.permit.id].calls[0], create);
    assert_eq!(engines[&run.work.permit.id].calls.len(), 2);
}

#[tokio::test]
async fn held_vm_exit_records_evidence_while_start_is_indeterminate() {
    let f = ReconcileFixture::build(true, 100).await;
    f.create(permanent_spec(PermanentKind::Vm)).await;
    let mut controller = f.reconciler();
    let work = f.grant(&mut controller).await;
    f.fake.change(work, |engine| {
        engine.fault = Some((DriverStep::Start, Fault::Indeterminate))
    });
    f.passes(&mut controller, 12).await;
    assert_eq!(
        f.view().await.unwrap().runs[0].hold,
        Some(PermanentHold::Start)
    );
    f.fake.change(work, |engine| {
        engine.state = DriverState::Exited {
            container: None,
            failed: true,
        };
        engine.exits = 1;
    });
    f.passes(&mut controller, 12).await;
    let exit = f.view().await.unwrap().runs[0];
    assert_eq!(exit.hold, Some(PermanentHold::Start));
    assert!(exit
        .exit
        .is_some_and(|exit| exit.count == 1 && exit.restart));

    f.fake
        .change(work, |engine| engine.state = DriverState::Absent);
    f.passes(&mut controller, 12).await;
    let absent = f.view().await.unwrap();
    assert_eq!(absent.runs[0].hold, Some(PermanentHold::Start));
    assert!(absent.reservation.is_some());
    f.fake.change(work, |engine| engine.unknown = None);
    f.passes(&mut controller, 24).await;
    let stopped = f.view().await.unwrap();
    assert!(stopped.restart_blocked);
    assert!(stopped.reservation.is_none());
}

#[tokio::test]
async fn retired_marked_create_is_sealed_without_calling_create() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let engine_file = root.join("engine.json");
    let store = canaveral_store::SqliteStore::create(root.join("store.db"), durable_identity())
        .await
        .unwrap();
    std::fs::write(&engine_file, b"{}").unwrap();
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

    kill_at(root, "dispatch_marked").await;
    let store = canaveral_store::SqliteStore::open(root.join("store.db"), durable_identity())
        .await
        .unwrap();
    let view = inspect_execution(&store, node, object).await.unwrap();
    let run = view.runs[0];
    commit(
        &store,
        owner,
        Mutation::DeletePermanent { object },
        Some(view.resource.version),
    )
    .await;
    store.shutdown().await.unwrap();

    kill_at(root, "removed").await;
    let engine: ProcessEngines =
        serde_json::from_slice(&std::fs::read(&engine_file).unwrap()).unwrap();
    assert!(engine[&run.work.permit.id].calls.is_empty());
    let operation = DriverOperation {
        execution: run.work,
        id: run.first_dispatch.unwrap(),
        step: DriverStep::Create,
        restart_container: None,
    };
    let driver = ProcessDriver {
        file: engine_file,
        checkpoint: String::new(),
    };
    assert!(
        driver.operation(operation).await.is_err(),
        "late create revived a retired permit"
    );
}

#[tokio::test]
async fn absence_without_exit_evidence_names_the_hold_and_allows_deletion() {
    let mut f = ReconcileFixture::build(true, 200).await;
    let project = f.object.collection.project().unwrap();
    f.object.collection = Collection::Permanent {
        project,
        resource_kind: PermanentKind::Service,
    };
    let mut spec = permanent_spec(PermanentKind::Service);
    let PermanentConfig::Service(service) = &mut spec.workload else {
        unreachable!()
    };
    service.containers[0].restart_policy = RestartPolicy::OnFailure;
    f.create(spec).await;
    let mut controller = f.reconciler();
    let work = f.grant(&mut controller).await;
    f.passes(&mut controller, 16).await;
    f.fake.change(work, |engine| {
        engine.state = DriverState::Absent;
        engine.exits = 1;
    });
    let mut controller = f.reconciler();
    f.passes(&mut controller, 24).await;
    let view = f.view().await.unwrap();
    assert!(view.runs[0].exit.is_none());
    assert!(view.reservation.is_some());
    let condition = view
        .resource
        .conditions
        .iter()
        .find(|condition| condition.reason == "exit_evidence_missing")
        .unwrap();
    assert_eq!(condition.choices, ["observe_again", "delete_workload"]);
    f.fake
        .change(work, |engine| assert_eq!(engine.calls.len(), 2));

    f.delete().await;
    f.passes(&mut controller, 24).await;
    assert!(matches!(
        inspect_execution(&f.store, f.node, f.object).await,
        Err(ErrorCode::NotFound)
    ));
    f.fake
        .change(work, |engine| assert_eq!(engine.calls.len(), 2));
}

struct FailedScanPage<'a> {
    inner: &'a MemoryStore,
    failures: std::sync::atomic::AtomicUsize,
    keys: std::sync::atomic::AtomicUsize,
}

impl Store for FailedScanPage<'_> {
    async fn propose(&self, command: Command) -> StorageResult<Outcome> {
        self.inner.propose(command).await
    }

    async fn read(&self, query: Query) -> ReadResult<Versioned<View>> {
        use std::sync::atomic::Ordering::Relaxed;
        if matches!(
            query.kind,
            QueryKind::PermanentReconcile { after: None, .. }
        ) {
            self.failures.fetch_add(1, Relaxed);
            return Err(StoreError::Corrupt);
        }
        if matches!(
            query.kind,
            QueryKind::PermanentScanAfter {
                after: None,
                runs: false
            }
        ) {
            self.keys.fetch_add(1, Relaxed);
        }
        self.inner.read(query).await
    }

    async fn changes(&self, scope: Scope, cursor: Cursor) -> ReadResult<Batch> {
        self.inner.changes(scope, cursor).await
    }
}

#[tokio::test(start_paused = true)]
async fn bad_scan_page_backs_off_and_later_intent_still_runs() {
    use std::sync::atomic::Ordering::Relaxed;
    let mut f = ReconcileFixture::build(true, 100).await;
    let mut objects = [
        f.object,
        Object {
            id: id(4010),
            ..f.object
        },
    ];
    objects.sort_by_key(|object| permanent_assignment(*object, 0));
    for object in objects {
        f.object = object;
        f.create(permanent_spec(PermanentKind::Vm)).await;
    }
    let store = FailedScanPage {
        inner: &f.store,
        failures: 0.into(),
        keys: 0.into(),
    };
    let mut controller = f.reconciler();
    for _ in 0..24 {
        controller.step(&store).await.unwrap();
    }
    assert_eq!(store.failures.load(Relaxed), 1);
    assert_eq!(store.keys.load(Relaxed), 1);
    assert_eq!(
        f.view().await.unwrap().resource.observed[0].state,
        ReplicaState::Ready
    );
    let unread = inspect_execution(&f.store, f.node, objects[0])
        .await
        .unwrap();
    assert!(unread.permit.is_none());

    tokio::time::advance(Duration::from_secs(1)).await;
    for _ in 0..8 {
        controller.step(&store).await.unwrap();
    }
    assert_eq!(store.failures.load(Relaxed), 2);
    assert_eq!(store.keys.load(Relaxed), 2);
}

#[tokio::test]
async fn volume_first_create_waits_for_the_whole_replica_attachment() {
    let mut f = ReconcileFixture::build(true, 200).await;
    let project = f.object.collection.project().unwrap();
    f.object.collection = Collection::Permanent {
        project,
        resource_kind: PermanentKind::Service,
    };
    let volume = volume_object(project, id(7000));
    let second = volume_object(project, id(7002));
    let mut spec = permanent_spec(PermanentKind::Service);
    let PermanentConfig::Service(service) = &mut spec.workload else {
        unreachable!()
    };
    let mut worker = service.containers[0].clone();
    worker.name = "worker".to_owned();
    worker.ports.clear();
    worker.volumes.push(VolumeRef { id: second.id });
    service.containers[0]
        .volumes
        .push(VolumeRef { id: volume.id });
    service.containers.push(worker);
    f.create(spec).await;
    let mut controller = f.reconciler();
    f.passes(&mut controller, 12).await;
    assert!(f.fake.0.lock().unwrap().is_empty());
    assert!(f
        .view()
        .await
        .unwrap()
        .resource
        .conditions
        .iter()
        .any(|condition| condition.kind == PermanentConditionType::VolumeNotReady));

    let View::Resource(Resource::Node(host)) = f
        .store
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
        panic!("missing local node")
    };
    let actor = Actor::Node(f.node);
    commit(
        &f.store,
        actor,
        Mutation::ReportInventory {
            node_id: f.node.node_id,
            incarnation: f.node.incarnation,
            inventory: NodeInventory {
                reported_at: host.inventory.reported_at + 1,
                disk: Some(DiskInventory {
                    total_bytes: 8192,
                    available_bytes: 8192,
                }),
                ..host.inventory
            },
        },
        None,
    )
    .await;
    let View::Resource(Resource::Node(host)) = f
        .store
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
        panic!("missing local node")
    };
    let mut roles = host.cluster.roles.clone();
    roles.host.insert(HostRole::Volume);
    commit(
        &f.store,
        f.owner,
        Mutation::ConfigureNode {
            node: f.node,
            name: None,
            roles: Some(roles),
            tenancy: None,
            budgets: Some(NodeBudgets {
                volume_bytes: 8192,
                ..host.cluster.budgets
            }),
        },
        Some(host.version),
    )
    .await;
    let copies = [(volume, id(7001)), (second, id(7003))];
    for (volume, copy_id) in copies {
        commit(
            &f.store,
            f.owner,
            Mutation::CreateVolume {
                object: volume,
                spec: VolumeSpec {
                    size_bytes: 4096,
                    placement: VolumePlacement::Scheduled,
                },
            },
            None,
        )
        .await;
        let View::VolumeAllocation(Some(plan)) = f
            .read(QueryKind::PlanVolume { object: volume })
            .await
            .unwrap()
        else {
            panic!("no storage placement")
        };
        commit(
            &f.store,
            actor,
            Mutation::AllocateVolume {
                object: volume,
                copy_id,
                node: plan.node,
                expected_ledger: plan.ledger_revision,
            },
            Some(plan.volume_version),
        )
        .await;
    }
    f.passes(&mut controller, 12).await;
    assert!(f.fake.0.lock().unwrap().is_empty());
    let store = &f.store;
    let engine = |volume, copy_id, operation, epoch| async move {
        let result = attempt(
            store,
            actor,
            Mutation::BeginVolumeOperation {
                object: volume,
                copy_id,
                generation: 1,
                epoch,
                operation,
            },
            None,
        )
        .await;
        let Applied::VolumeDispatch(dispatch) = result else {
            panic!("{result:?}")
        };
        dispatch
    };
    let finish = |volume, copy_id, dispatch: VolumeDispatch, sequence, event| async move {
        commit(
            store,
            actor,
            Mutation::ReportVolume {
                object: volume,
                report: VolumeReport {
                    operation_id: dispatch.operation_id,
                    copy_id,
                    generation: dispatch.generation,
                    epoch: dispatch.epoch,
                    sequence,
                    consumer: dispatch.consumer,
                    event,
                },
            },
            None,
        )
        .await;
    };
    for (volume, copy_id) in copies {
        let provision = engine(volume, copy_id, VolumeOperation::Provision, 1).await;
        finish(
            volume,
            copy_id,
            provision,
            1,
            VolumeEvent::Provisioned { size_bytes: 4096 },
        )
        .await;
    }
    f.passes(&mut controller, 24).await;
    for (volume, copy_id) in copies {
        assert!(f
            .fake
            .0
            .lock()
            .unwrap()
            .values()
            .all(|entry| entry.calls.is_empty()));
        let Ok(View::VolumeCopy {
            copy: Some(copy), ..
        }) = f.read(QueryKind::VolumeCopy { object: volume }).await
        else {
            panic!("missing copy")
        };
        assert_eq!(copy.attachment.unwrap().first_dispatch, None);
        assert!(f
            .view()
            .await
            .unwrap()
            .runs
            .iter()
            .all(|run| run.first_dispatch.is_none()));
        let attach = engine(
            volume,
            copy_id,
            VolumeOperation::Attach {
                exposure: VolumeExposure::Descriptor,
            },
            copy.epoch,
        )
        .await;
        finish(volume, copy_id, attach, 2, VolumeEvent::Attached).await;
        f.passes(&mut controller, 24).await;
    }
    f.passes(&mut controller, 24).await;
    let view = f.view().await.unwrap();
    assert_eq!(view.resource.observed[0].state, ReplicaState::Ready);
    assert!(view.runs[0].first_dispatch.is_some());

    let query = QueryKind::ServiceEndpoints {
        object: f.object,
        consumer: None,
        after: None,
        limit: 1,
    };
    let Ok(View::ServiceEndpoints(before)) = f.read(query.clone()).await else {
        panic!("no endpoint view");
    };
    assert_eq!(before.items.len(), 1);
    let Ok(View::VolumeCopy {
        copy: Some(copy), ..
    }) = f.read(QueryKind::VolumeCopy { object: volume }).await
    else {
        panic!("missing copy");
    };
    let observe = engine(volume, copy.id, VolumeOperation::Observe, copy.epoch).await;
    finish(
        volume,
        copy.id,
        observe,
        3,
        VolumeEvent::Observed {
            state: VolumeEngineState::AttachedUncertain,
            size_bytes: Some(4096),
        },
    )
    .await;
    let blocked = f.view().await.unwrap();
    assert!(blocked.runnable);
    assert_ne!(blocked.volumes.access, VolumeAccess::Ready);
    assert_eq!(blocked.runs, view.runs);
    assert_eq!(blocked.resource.observed, view.resource.observed);
    let Ok(View::ServiceEndpoints(after)) = f.read(query).await else {
        panic!("no endpoint view");
    };
    assert!(after.items.is_empty());
    assert_eq!(after.clock, before.clock);
    assert_ne!(after.revision, before.revision);
}

#[tokio::test]
async fn service_probes_withdraw_endpoints_without_lifecycle_effects() {
    let mut f = ReconcileFixture::build(true, 100).await;
    f.object.collection = Collection::Permanent {
        project: f.object.collection.project().unwrap(),
        resource_kind: PermanentKind::Service,
    };
    let mut spec = permanent_spec(PermanentKind::Service);
    let PermanentConfig::Service(service) = &mut spec.workload else {
        unreachable!()
    };
    service.containers[0].health_check = Some(HealthCheck {
        port: "http".into(),
        interval_seconds: 10,
        timeout_seconds: 2,
        success_threshold: 2,
        failure_threshold: 2,
    });
    f.create(spec).await;
    let mut controller = f.reconciler();
    let work = f.grant(&mut controller).await;
    f.passes(&mut controller, 16).await;
    let sample = &f.view().await.unwrap().resource.observed[0];
    assert_eq!(
        attempt(
            &f.store,
            Actor::Node(f.node),
            Mutation::ReportPermanent {
                object: work.object,
                report: ReplicaReport {
                    state: ReplicaState::Ready,
                    sequence: sample.sequence + 1,
                    ..sample.clone()
                },
            },
            None
        )
        .await,
        Applied::Rejected(ErrorCode::PermanentReportStale)
    );
    let query = QueryKind::ServiceEndpoints {
        object: f.object,
        consumer: None,
        after: None,
        limit: 1,
    };
    let report = |sequence, passed| ServiceProbeReport {
        version: 1,
        container: 0,
        sequence,
        passed,
    };
    let View::Clock(start) = f.read(QueryKind::Clock).await.unwrap() else {
        panic!("no clock");
    };
    for (sequence, passed, expected) in [
        (1, true, false),
        (2, true, true),
        (3, false, true),
        (4, true, true),
        (5, false, true),
        (6, false, false),
        (7, true, false),
        (8, true, true),
    ] {
        testing::tick_to(&f.store, start + sequence).await;
        f.fake.change(work, |engine| {
            engine.probe_reports.push(report(sequence, passed))
        });
        f.passes(&mut controller, 8).await;
        let View::ServiceEndpoints(page) = f.read(query.clone()).await.unwrap() else {
            panic!("no endpoint view")
        };
        assert_eq!(!page.items.is_empty(), expected, "probe {sequence}");
        assert_eq!(
            f.view().await.unwrap().resource.observed[0].state == ReplicaState::Ready,
            expected
        );
        if expected {
            assert_eq!(page.items[0].execution, work);
            assert_eq!(
                page.items[0].assignment_id,
                permanent_assignment(f.object, 0)
            );
            assert_eq!(page.items[0].port_name, "http");
        }
    }
    assert_eq!(
        attempt(
            &f.store,
            Actor::Node(f.node),
            Mutation::ReportServiceProbe {
                work,
                report: report(7, false)
            },
            None
        )
        .await,
        Applied::Rejected(ErrorCode::PermanentReportStale)
    );
    let View::Clock(at) = f.read(QueryKind::Clock).await.unwrap() else {
        panic!("no clock")
    };
    f.fake
        .change(work, |engine| engine.probe_reports.push(report(8, false)));
    for elapsed in [10, 20, 31, 41] {
        testing::tick_to(&f.store, at + elapsed).await;
        f.passes(&mut controller, 12).await;
        let View::ServiceEndpoints(page) = f.read(query.clone()).await.unwrap() else {
            panic!("no endpoint view")
        };
        assert_eq!(
            page.items.len(),
            1,
            "probe should stay current at {elapsed} s"
        );
        assert_eq!(page.items[0].valid_until, (at + elapsed + 25).min(at + 42));
    }
    testing::tick_to(&f.store, at + 42).await;
    let View::ServiceEndpoints(page) = f.read(query.clone()).await.unwrap() else {
        panic!("no endpoint view")
    };
    assert!(page.items.is_empty());
    assert_eq!(
        f.view().await.unwrap().resource.observed[0].state,
        ReplicaState::Ready
    );
    f.passes(&mut controller, 12).await;
    assert_eq!(
        f.view().await.unwrap().resource.observed[0].state,
        ReplicaState::NotReady
    );
    for (sequence, elapsed) in [(9, 42), (10, 43)] {
        testing::tick_to(&f.store, at + elapsed).await;
        f.fake.change(work, |engine| {
            engine.probe_reports.push(report(sequence, true))
        });
        f.passes(&mut controller, 12).await;
        assert_eq!(
            f.view().await.unwrap().resource.observed[0].state,
            if sequence == 9 {
                ReplicaState::NotReady
            } else {
                ReplicaState::Ready
            },
            "consecutive passes must start over after probe expiry"
        );
    }

    testing::tick_to(&f.store, at + 43 + SERVICE_OBSERVATION_STALE_SECONDS + 10).await;
    let View::ServiceEndpoints(page) = f.read(query.clone()).await.unwrap() else {
        panic!("no endpoint view")
    };
    assert!(page.items.is_empty());
    assert_eq!(
        attempt(
            &f.store,
            Actor::Node(f.node),
            Mutation::ReportServiceProbe {
                work,
                report: report(11, true)
            },
            None
        )
        .await,
        Applied::Rejected(ErrorCode::PermanentReportStale)
    );

    // A resumed lifecycle heartbeat does not revive expired readiness.
    f.passes(&mut controller, 12).await;
    assert_eq!(
        f.view().await.unwrap().resource.observed[0].state,
        ReplicaState::NotReady
    );
    f.fake.change(work, |engine| {
        assert_eq!(
            engine
                .calls
                .iter()
                .map(|call| call.step)
                .collect::<Vec<_>>(),
            [DriverStep::Create, DriverStep::Start]
        );
    });
    assert_eq!(f.view().await.unwrap().permit, Some(work.permit));
    assert!(f.view().await.unwrap().reservation.is_some());

    // Feed the old execution a new probe after retiring it. Its sequence
    // remains fresh, but its authority does not.
    controller.set_draining(&f.store, true).await.unwrap();
    let View::ServiceEndpoints(page) = f.read(query.clone()).await.unwrap() else {
        panic!("no endpoint view")
    };
    assert!(page.items.is_empty());
    f.passes(&mut controller, 28).await;
    controller.set_draining(&f.store, false).await.unwrap();
    f.passes(&mut controller, 28).await;
    let replacement = f.view().await.unwrap().permit.expect("replacement permit");
    assert_ne!(replacement, work.permit);
    assert_eq!(
        attempt(
            &f.store,
            Actor::Node(f.node),
            Mutation::ReportServiceProbe {
                work,
                report: report(12, true)
            },
            None
        )
        .await,
        Applied::Rejected(ErrorCode::PermanentReportStale)
    );
}

#[tokio::test]
async fn resumed_service_evidence_advances_endpoint_revision_at_the_same_clock() {
    assert_resumed_service_evidence_advances_revision(false).await;
    assert_resumed_service_evidence_advances_revision(true).await;
}

async fn assert_resumed_service_evidence_advances_revision(with_probe: bool) {
    let mut f = ReconcileFixture::build(true, 100).await;
    f.object.collection = Collection::Permanent {
        project: f.object.collection.project().unwrap(),
        resource_kind: PermanentKind::Service,
    };
    let mut spec = permanent_spec(PermanentKind::Service);
    let PermanentConfig::Service(service) = &mut spec.workload else {
        unreachable!();
    };
    service.containers[0].health_check = with_probe.then(|| HealthCheck {
        port: "http".into(),
        interval_seconds: 1,
        timeout_seconds: 1,
        success_threshold: 1,
        failure_threshold: 1,
    });
    f.create(spec).await;
    f.passes(&mut f.reconciler(), 16).await;
    let run = f.view().await.unwrap().runs[0];
    let last = run.sample.unwrap();
    let probe = |sequence| Mutation::ReportServiceProbe {
        work: run.work,
        report: ServiceProbeReport {
            version: 1,
            container: 0,
            sequence,
            passed: true,
        },
    };
    let observe = |sequence| Mutation::UpdatePermanentRun {
        work: run.work,
        update: PermanentRunUpdate::Observe(PermanentObservation { sequence, ..last }),
    };
    let query = QueryKind::ServiceEndpoints {
        object: f.object,
        consumer: None,
        after: None,
        limit: 1,
    };
    let mut last_sequence = last.sequence;
    let mut evidence_at = None;
    if with_probe {
        // A probe result refreshes the running observation and both share a
        // lifetime, so the probe can lapse first only when a later running
        // sample keeps the observation current.
        commit(&f.store, Actor::Node(f.node), probe(1), None).await;
        let View::ServiceEndpoints(probed) = f.read(query.clone()).await.unwrap() else {
            panic!("no endpoint view");
        };
        testing::tick_to(&f.store, probed.clock + 5).await;
        last_sequence += 1;
        commit(&f.store, Actor::Node(f.node), observe(last_sequence), None).await;
        evidence_at = Some(probed.clock);
    }
    let View::ServiceEndpoints(ready) = f.read(query.clone()).await.unwrap() else {
        panic!("no endpoint view");
    };
    assert_eq!(ready.items.len(), 1);
    assert_eq!(
        ready.items[0].valid_until,
        evidence_at.unwrap_or(ready.clock) + SERVICE_OBSERVATION_STALE_SECONDS + 10
    );
    testing::tick_to(&f.store, ready.items[0].valid_until).await;
    let View::ServiceEndpoints(expired) = f.read(query.clone()).await.unwrap() else {
        panic!("no endpoint view");
    };
    assert!(expired.items.is_empty());
    assert_eq!(
        f.view().await.unwrap().resource.observed[0].state,
        ReplicaState::Ready
    );
    let resume = if with_probe {
        probe(2)
    } else {
        observe(last_sequence + 1)
    };
    commit(&f.store, Actor::Node(f.node), resume, None).await;
    let View::ServiceEndpoints(resumed) = f.read(query).await.unwrap() else {
        panic!("no endpoint view");
    };
    assert_eq!(resumed.items.len(), 1);
    assert_eq!(resumed.clock, expired.clock);
    assert!(
        resumed.revision > expired.revision,
        "with probe: {with_probe}"
    );
    assert_eq!(resumed.items[0].valid_until, resumed.clock + 25);
}

#[tokio::test]
async fn service_endpoint_projection_never_publishes_an_ineligible_permit() {
    for seed in [0x827a_1992_u64, 0x7265_6164, 0x303f_b13e] {
        assert_service_endpoint_projection(seed).await;
    }
}

async fn assert_service_endpoint_projection(seed: u64) {
    eprintln!("service endpoint projection seed {seed:#x}");
    let mut rng = seed;
    let mut f = ReconcileFixture::build(true, 200).await;
    f.object.collection = Collection::Permanent {
        project: f.object.collection.project().unwrap(),
        resource_kind: PermanentKind::Service,
    };
    let mut spec = permanent_spec(PermanentKind::Service);
    let PermanentConfig::Service(service) = &mut spec.workload else {
        unreachable!()
    };
    service.replicas = 2;
    f.create(spec).await;
    let mut controller = f.reconciler();
    f.passes(&mut controller, 32).await;
    let original = f.view().await.unwrap();
    let mut runs = original.runs;
    runs.sort_by_key(|run| run.work.replica);
    let [first, second] = runs.try_into().expect("two running slots");
    let runs = [first, second];
    let mut sequences = runs.map(|run| run.sample.unwrap().sequence);
    let query = QueryKind::ServiceEndpoints {
        object: f.object,
        consumer: None,
        after: None,
        limit: 8,
    };
    let View::ServiceEndpoints(initial) = f.read(query.clone()).await.unwrap() else {
        panic!("no initial endpoint page")
    };
    assert_eq!(initial.items.len(), 2);

    // Oracle uses only the inputs we send and a literal 25-second deadline window (15 plus the issuer margin).
    // These services have no checks, so a ready sample starts the deadline
    // and a hold or unready sample removes it.
    let mut now = initial.clock;
    let mut deadlines = [Some(now + 25); 2];
    for step in 0..32 {
        rng = rng.wrapping_mul(6364136223846793005).wrapping_add(1);
        let slot = (rng >> 63) as usize;
        let work = runs[slot].work;
        let action = (rng >> 32) & 3;
        let update = match action {
            0 => {
                deadlines[slot] = None;
                Some(PermanentRunUpdate::Hold(PermanentHold::Observe))
            }
            1 => {
                now += 1 + ((rng >> 16) & 15);
                testing::tick_to(&f.store, now).await;
                None
            }
            2 | 3 => {
                let ready = action == 3;
                deadlines[slot] = ready.then_some(now + 25);
                sequences[slot] += 1;
                Some(PermanentRunUpdate::Observe(PermanentObservation {
                    sequence: sequences[slot],
                    state: PermanentObservationState::Running { ready },
                    ..runs[slot].sample.unwrap()
                }))
            }
            _ => unreachable!(),
        };
        if let Some(update) = update {
            commit(
                &f.store,
                Actor::Node(f.node),
                Mutation::UpdatePermanentRun { work, update },
                None,
            )
            .await;
        }
        let View::ServiceEndpoints(page) = f.read(query.clone()).await.unwrap() else {
            panic!("no endpoint view")
        };
        let expected: Vec<_> = runs
            .iter()
            .zip(deadlines)
            .filter_map(|(run, deadline)| {
                deadline
                    .filter(|deadline| *deadline > now)
                    .map(|deadline| (run.work, deadline))
            })
            .collect();
        let actual: Vec<_> = page
            .items
            .iter()
            .map(|row| (row.execution, row.valid_until))
            .collect();
        assert_eq!(page.clock, now);
        assert_eq!(actual, expected, "seed {seed:#x}, step {step}");
    }
    controller.set_draining(&f.store, true).await.unwrap();
    let View::ServiceEndpoints(page) = f.read(query).await.unwrap() else {
        panic!("no endpoint view")
    };
    assert!(page.items.is_empty());
}

#[tokio::test]
async fn service_scales_in_order_across_committed_process_crashes() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let database = root.join("store.db");
    let engine_file = root.join("engine.json");
    let store = canaveral_store::SqliteStore::create(&database, durable_identity())
        .await
        .unwrap();
    std::fs::write(&engine_file, b"{}").unwrap();
    let (node, owner, mut object) = seed_local(&store, id(100), id(101), true, 300).await;
    object.collection = Collection::Permanent {
        project: object.collection.project().unwrap(),
        resource_kind: PermanentKind::Service,
    };
    commit(
        &store,
        owner,
        Mutation::CreatePermanent {
            object,
            spec: Box::new(permanent_spec(PermanentKind::Service)),
            manager: PermanentManager::Direct,
        },
        None,
    )
    .await;
    store.shutdown().await.unwrap();

    kill_at(root, "service_initial_ready").await;
    let open = || canaveral_store::SqliteStore::open(&database, durable_identity());
    let store = open().await.unwrap();
    let initial = inspect_execution(&store, node, object).await.unwrap();
    let first = initial.permit.unwrap();
    let edit = |replicas| Mutation::EditPermanent {
        object,
        patch: json!({"workload":{"config":{"replicas":replicas}}}),
        manager: PermanentManager::Direct,
    };
    commit(&store, owner, edit(3), Some(initial.resource.version)).await;
    store.shutdown().await.unwrap();

    for point in [
        "service_tail_assigned",
        "service_tail_permitted",
        "service_tail_marked",
        "service_all_ready",
    ] {
        kill_at(root, point).await;
    }
    let store = open().await.unwrap();
    let active = inspect_execution(&store, node, object).await.unwrap();
    assert_eq!(active.permit, Some(first));
    assert_eq!(active.resource.generation, first.generation);
    let permit = |replica| {
        active
            .runs
            .iter()
            .find(|run| run.work.replica == replica)
            .unwrap()
            .work
            .permit
    };
    let middle = permit(1);
    let highest = permit(2);
    let first_dispatch = active
        .runs
        .iter()
        .find(|run| run.work.replica == 2)
        .unwrap()
        .first_dispatch
        .unwrap();
    change_process_engine(&engine_file, highest.id, |engine| {
        assert_eq!(
            engine.calls.iter().map(|op| op.step).collect::<Vec<_>>(),
            [DriverStep::Create, DriverStep::Start]
        );
        assert_eq!(engine.calls[0].id, first_dispatch);
        engine.state = DriverState::Indeterminate;
    });
    commit(&store, owner, edit(1), Some(active.resource.version)).await;
    store.shutdown().await.unwrap();
    kill_at(root, "service_tail_held").await;

    let store = open().await.unwrap();
    let held = inspect_execution(&store, node, object).await.unwrap();
    assert_eq!(held.retiring_replica, Some(2));
    assert_eq!(held.permit, Some(first));
    assert_eq!(held.resource.observed[0].state, ReplicaState::Ready);
    assert_eq!(
        attempt(&store, owner, edit(3), Some(held.resource.version)).await,
        Applied::Rejected(ErrorCode::PermanentBusy)
    );
    change_process_engine(&engine_file, middle.id, |engine| {
        assert_eq!(engine.calls.len(), 2)
    });
    change_process_engine(&engine_file, highest.id, |engine| {
        assert_eq!(engine.calls.len(), 2);
        engine.state = DriverState::Running { ready: true };
    });
    store.shutdown().await.unwrap();

    for point in [
        "service_tail_stopped",
        "service_tail_unassigned",
        "service_tail_finalized",
    ] {
        kill_at(root, point).await;
        let store = open().await.unwrap();
        let checkpoint = inspect_execution(&store, node, object).await.unwrap();
        let highest_remaining = if point == "service_tail_finalized" {
            1
        } else {
            2
        };
        assert_eq!(checkpoint.retiring_replica, Some(highest_remaining));
        store.shutdown().await.unwrap();
    }
    kill_at(root, "service_scale_finalized").await;

    let store = open().await.unwrap();
    let settled = inspect_execution(&store, node, object).await.unwrap();
    assert!(settled.retiring_replica.is_none());
    assert_eq!(settled.permit, Some(first));
    assert_eq!(settled.resource.observed.len(), 1);
    for replica in [1, 2] {
        let retired = inspect_replica(&store, node, object, replica)
            .await
            .unwrap();
        assert!(retired.reservation.is_none() && retired.permit.is_none());
    }
    change_process_engine(&engine_file, first.id, |engine| {
        assert_eq!(engine.calls.len(), 2)
    });
    for removed in [middle, highest] {
        change_process_engine(&engine_file, removed.id, |engine| {
            assert_eq!(
                engine.calls.iter().map(|op| op.step).collect::<Vec<_>>(),
                [
                    DriverStep::Create,
                    DriverStep::Start,
                    DriverStep::Stop,
                    DriverStep::Destroy
                ]
            );
        });
    }
    store.shutdown().await.unwrap();
}

#[tokio::test]
async fn service_restart_backoff_caps_across_new_permits_on_the_same_allocation() {
    let mut f = ReconcileFixture::build(true, 100).await;
    f.object.collection = Collection::Permanent {
        project: f.object.collection.project().unwrap(),
        resource_kind: PermanentKind::Service,
    };
    let mut spec = permanent_spec(PermanentKind::Service);
    let PermanentConfig::Service(service) = &mut spec.workload else {
        unreachable!()
    };
    service.containers[0].restart_policy = RestartPolicy::Always;
    f.create(spec).await;
    let mut reconciler = f.reconciler();
    f.grant(&mut reconciler).await;
    f.passes(&mut reconciler, 16).await;
    let initial = f.view().await.unwrap();
    let allocation = initial.reservation.unwrap();
    let revision = initial.reservation_revision;
    for delay in [2, 4, 8, 16, 32, 64, 64] {
        let permit = f.view().await.unwrap().permit.unwrap();
        let work = PermanentWork {
            object: f.object,
            replica: 0,
            permit,
        };
        let View::Clock(at) = f.read(QueryKind::Clock).await.unwrap() else {
            panic!("no logical clock")
        };
        f.fake.change(work, |engine| {
            assert_eq!(engine.state, DriverState::Running { ready: true });
            engine.exits = 1;
            engine.state = DriverState::Exited {
                container: Some("web".into()),
                failed: false,
            };
        });
        f.passes(&mut reconciler, 28).await;
        let stopped = f.view().await.unwrap();
        assert_eq!(stopped.resource.observed[0].state, ReplicaState::Stopped);
        assert!(stopped.restart_blocked && stopped.restart_reserved);
        assert_eq!(stopped.reservation, Some(allocation));
        testing::tick_to(&f.store, at + delay - 1).await;
        f.passes(&mut reconciler, 12).await;
        assert_eq!(f.view().await.unwrap().permit, Some(permit));
        testing::tick_to(&f.store, at + delay).await;
        f.passes(&mut reconciler, 28).await;
        let new = f.view().await.unwrap();
        assert_ne!(new.permit, Some(permit));
        assert_eq!(new.reservation_revision, revision);
        assert_eq!(new.reservation, Some(allocation));
        assert_eq!(new.resource.observed[0].state, ReplicaState::Ready);
        f.fake.change(work, |engine| {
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
                ],
            )
        });
    }
}
