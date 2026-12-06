use super::*;

const PROJECT: ProjectScope = ProjectScope {
    organisation_id: Uuid::from_u128(10_001),
    project_id: Uuid::from_u128(10_002),
};
const CONTROL_ACTOR: Actor = Actor::Node(CONTROL);
const HOST_ACTOR: Actor = Actor::Node(HOST);

fn cpu(n: u64) -> Resources {
    amounts([n, 0, 0, 0])
}

fn spec(cpu_count: u64) -> EphemeralSpec {
    EphemeralSpec {
        kind: EphemeralKind::LinuxSandbox,
        image: "fixture:1".into(),
        image_source: ImageSource::Installation,
        architecture: "aarch64".into(),
        workload_kind: WorkloadKind::General,
        resources: cpu(cpu_count),
        duration_seconds: 100,
        access: BTreeSet::new(),
        priority: 1,
        preemptible: false,
        queue_deadline: 500,
    }
}

fn world() -> (MemoryTransaction, Actor, Actor, Uuid) {
    let (mut tx, operator) = fixture();
    for actor in [CONTROL, SECOND] {
        let mut node = fixture_node(&tx, actor);
        node.cluster.roles.host.clear();
        put_node(&mut tx, node);
    }
    let mut node = fixture_node(&tx, HOST);
    node.cluster.budgets = NodeBudgets {
        permanent: cpu(200),
        ephemeral: cpu(1_000),
        headroom: cpu(100),
        failover_reserve: Some(cpu(150)),
    };
    put_node(&mut tx, node);
    let (owner, account) = put_person(&mut tx, 20, false);
    put_tenant(
        &mut tx,
        PROJECT,
        &[(account, OrganisationRole::Owner, ProjectRole::Owner)],
    );
    (tx, operator, owner, account)
}

fn send(
    tx: &mut MemoryTransaction,
    actor: Actor,
    op: u64,
    at: Timestamp,
    mutation: Mutation,
) -> Applied {
    let mut command = command(actor, op, None, mutation);
    command.at = at;
    command.operation.as_mut().unwrap().fingerprint =
        Fingerprint::of(&serde_json::to_vec(&command.mutation).unwrap());
    let result = run(tx, command.clone());
    assert_eq!(run(tx, command), result, "receipt {op}");
    result
}

fn state(result: Applied, expected: EphemeralState) -> EphemeralRequest {
    let Applied::Resource(Resource::Ephemeral(value)) = result else {
        panic!("{result:?}");
    };
    assert_eq!(value.state, expected);
    *value
}

fn choose(tx: &impl Reader, at: Timestamp) -> Option<EphemeralAdmission> {
    let Ok(View::EphemeralAdmission(next)) = read_view(
        tx,
        Query {
            actor: CONTROL_ACTOR,
            at,
            kind: QueryKind::PlanEphemeralAdmission,
        },
    )
    .unwrap()
    .map(|view| view.value) else {
        panic!("expected admission query")
    };
    next
}

fn submit(project: ProjectScope, request_id: Uuid, spec: EphemeralSpec) -> Mutation {
    Mutation::SubmitEphemeral {
        project,
        request_id,
        spec,
    }
}

fn read_ephemeral(
    tx: &impl Reader,
    actor: Actor,
    project: ProjectScope,
    request_id: Uuid,
) -> Result<View, ErrorCode> {
    read_as(
        tx,
        actor,
        QueryKind::Get(Subject::Object(obj(
            Collection::Ephemeral { project },
            request_id,
        ))),
    )
}

#[test]
fn ephemeral_lifecycle_quota_policy_and_deduplication() {
    let (mut tx, _, owner, _) = world();
    let request_id = id(601);
    let lease_id = id(701);
    let submit_first = submit(PROJECT, request_id, spec(300));
    state(
        send(&mut tx, owner, 1, 10, submit_first.clone()),
        EphemeralState::Waiting,
    );
    state(
        send(&mut tx, owner, 2, 11, submit_first),
        EphemeralState::Waiting,
    );
    assert_eq!(
        send(
            &mut tx,
            owner,
            3,
            11,
            submit(PROJECT, request_id, spec(301))
        ),
        Applied::Rejected(ErrorCode::EphemeralIntentConflict)
    );
    let expected = choose(&tx, 12).unwrap();
    let stale = EphemeralAdmission {
        expected_revision: expected.expected_revision + 1,
        ..expected
    };
    assert_eq!(
        send(
            &mut tx,
            CONTROL_ACTOR,
            4,
            12,
            Mutation::AdmitEphemeral {
                expected: stale,
                lease_id
            }
        ),
        Applied::Rejected(ErrorCode::EphemeralAdmissionChanged)
    );
    let admitted = state(
        send(
            &mut tx,
            CONTROL_ACTOR,
            5,
            12,
            Mutation::AdmitEphemeral { expected, lease_id },
        ),
        EphemeralState::Admitted,
    );
    assert_eq!(admitted.lease.unwrap().deadline, 112);
    let ready = Mutation::ReadyEphemeral {
        project: PROJECT,
        request_id,
        lease_id,
    };
    assert_eq!(
        send(&mut tx, Actor::Node(SECOND), 6, 14, ready.clone()),
        Applied::Rejected(ErrorCode::NotFound)
    );
    state(
        send(&mut tx, HOST_ACTOR, 7, 14, ready),
        EphemeralState::Ready,
    );
    let expiry = Mutation::ExpireEphemeral {
        project: PROJECT,
        request_id,
    };
    assert_eq!(
        send(&mut tx, CONTROL_ACTOR, 8, 15, expiry.clone()),
        Applied::Rejected(ErrorCode::EphemeralTransition)
    );
    let renew = |deadline| Mutation::RenewEphemeral {
        project: PROJECT,
        request_id,
        deadline,
    };
    assert_eq!(
        send(&mut tx, owner, 9, 15, renew(112)),
        Applied::Rejected(ErrorCode::EphemeralTransition)
    );
    assert_eq!(
        send(&mut tx, owner, 10, 15, renew(90_000)),
        Applied::Rejected(ErrorCode::EphemeralPolicyDenied)
    );
    assert_eq!(
        state(
            send(&mut tx, owner, 11, 16, renew(120)),
            EphemeralState::Ready
        )
        .lease
        .unwrap()
        .deadline,
        120
    );
    assert_eq!(
        send(&mut tx, CONTROL_ACTOR, 12, 112, expiry.clone()),
        Applied::Rejected(ErrorCode::EphemeralTransition)
    );
    state(
        send(&mut tx, CONTROL_ACTOR, 13, 120, expiry),
        EphemeralState::Expired,
    );
    assert_eq!(
        send(&mut tx, owner, 14, 110, renew(130)),
        Applied::Rejected(ErrorCode::EphemeralTransition)
    );
    let destroy = Mutation::DestroyEphemeral {
        project: PROJECT,
        request_id,
        lease_id,
    };
    assert_eq!(
        mutation::node_ledger(&tx, HOST.node_id)
            .unwrap()
            .reservations
            .len(),
        1
    );
    state(
        send(&mut tx, HOST_ACTOR, 15, 121, destroy.clone()),
        EphemeralState::Destroyed,
    );
    assert_eq!(
        send(&mut tx, HOST_ACTOR, 16, 122, destroy),
        Applied::Rejected(ErrorCode::EphemeralTransition)
    );
    assert!(mutation::node_ledger(&tx, HOST.node_id)
        .unwrap()
        .reservations
        .is_empty());
    assert_eq!(
        ephemeral::usage(&tx, EphemeralScope::Project { project: PROJECT }).unwrap(),
        EphemeralUsage::default()
    );

    state(
        send(&mut tx, owner, 21, 130, submit(PROJECT, id(602), spec(10))),
        EphemeralState::Waiting,
    );
    state(
        send(
            &mut tx,
            owner,
            22,
            130,
            Mutation::CancelEphemeral {
                project: PROJECT,
                request_id: id(602),
            },
        ),
        EphemeralState::Cancelled,
    );
    let short = EphemeralSpec {
        queue_deadline: 150,
        ..spec(10)
    };
    state(
        send(&mut tx, owner, 23, 130, submit(PROJECT, id(603), short)),
        EphemeralState::Waiting,
    );
    state(
        send(
            &mut tx,
            CONTROL_ACTOR,
            24,
            150,
            Mutation::ExpireEphemeral {
                project: PROJECT,
                request_id: id(603),
            },
        ),
        EphemeralState::DeadlinePassed,
    );
    let value = state(
        send(
            &mut tx,
            owner,
            25,
            150,
            submit(PROJECT, id(604), spec(1_001)),
        ),
        EphemeralState::Refused,
    );
    assert_eq!(value.refusal, Some(ErrorCode::EphemeralUnsatisfiable));
    let scoped = EphemeralScope::Organisation {
        organisation_id: PROJECT.organisation_id,
    };
    let restricted = EphemeralPolicy {
        waiting: EphemeralCapacity {
            count: 0,
            resources: cpu(10),
        },
        image_sources: [ImageSource::Installation].into_iter().collect(),
        ..EphemeralPolicy::default()
    };
    assert_eq!(
        send(
            &mut tx,
            owner,
            26,
            150,
            Mutation::SetEphemeralPolicy {
                scope: scoped,
                policy: restricted
            }
        ),
        Applied::Empty
    );
    assert_eq!(
        state(
            send(&mut tx, owner, 27, 150, submit(PROJECT, id(605), spec(10))),
            EphemeralState::Refused
        )
        .refusal,
        Some(ErrorCode::EphemeralQuota)
    );
    let registry = EphemeralSpec {
        image_source: ImageSource::Registry,
        ..spec(10)
    };
    assert_eq!(
        state(
            send(&mut tx, owner, 28, 150, submit(PROJECT, id(606), registry)),
            EphemeralState::Refused
        )
        .refusal,
        Some(ErrorCode::EphemeralPolicyDenied)
    );
}

#[test]
fn ephemeral_preemption_and_fencing_are_atomic() {
    for failover in [false, true] {
        let (mut tx, _, owner, _) = world();
        for (i, cpu_count, preemptible) in [(1, 300, true), (2, 400, false), (3, 200, true)] {
            let at = 10 + i;
            let value = EphemeralSpec {
                preemptible,
                priority: i as u8,
                ..spec(cpu_count)
            };
            state(
                send(
                    &mut tx,
                    owner,
                    i,
                    at,
                    submit(PROJECT, id(u128::from(i)), value),
                ),
                EphemeralState::Waiting,
            );
            let expected = choose(&tx, at).unwrap();
            let lease_id = id(10 + u128::from(i));
            state(
                send(
                    &mut tx,
                    CONTROL_ACTOR,
                    i + 10,
                    at,
                    Mutation::AdmitEphemeral { expected, lease_id },
                ),
                EphemeralState::Admitted,
            );
        }
        let trigger = if failover {
            EphemeralPreemption::Failover {
                node: HOST,
                request: PlacementRequest {
                    failover: true,
                    resources: cpu(350),
                    ..placement_request()
                },
            }
        } else {
            let high = EphemeralSpec {
                priority: 7,
                ..spec(350)
            };
            state(
                send(&mut tx, owner, 20, 15, submit(PROJECT, id(4), high)),
                EphemeralState::Waiting,
            );
            EphemeralPreemption::HigherPriority {
                project: PROJECT,
                request_id: id(4),
            }
        };
        assert_eq!(
            send(
                &mut tx,
                CONTROL_ACTOR,
                21,
                16,
                Mutation::NoticeEphemeralPreemption {
                    trigger: trigger.clone()
                }
            ),
            Applied::Empty
        );
        assert_eq!(
            send(
                &mut tx,
                CONTROL_ACTOR,
                22,
                17,
                Mutation::NoticeEphemeralPreemption { trigger }
            ),
            Applied::Empty
        );
        for (i, expected) in [
            (1, EphemeralState::PreemptionNotice),
            (2, EphemeralState::Admitted),
            (3, EphemeralState::Admitted),
        ] {
            assert!(
                matches!(read_ephemeral(&tx, owner, PROJECT, id(i)), Ok(View::Resource(Resource::Ephemeral(value))) if value.state == expected)
            );
        }
        let finish = Mutation::FinishEphemeralPreemption {
            project: PROJECT,
            request_id: id(1),
            lease_id: id(11),
        };
        assert_eq!(
            send(&mut tx, CONTROL_ACTOR, 23, 30, finish.clone()),
            Applied::Rejected(ErrorCode::EphemeralTransition)
        );
        state(
            send(&mut tx, CONTROL_ACTOR, 24, 31, finish),
            EphemeralState::Preempted,
        );
        assert_eq!(
            mutation::node_ledger(&tx, HOST.node_id)
                .unwrap()
                .reservations
                .len(),
            3
        );
        state(
            send(
                &mut tx,
                HOST_ACTOR,
                25,
                32,
                Mutation::DestroyEphemeral {
                    project: PROJECT,
                    request_id: id(1),
                    lease_id: id(11),
                },
            ),
            EphemeralState::Destroyed,
        );
        state(
            send(
                &mut tx,
                owner,
                26,
                32,
                Mutation::ReleaseEphemeral {
                    project: PROJECT,
                    request_id: id(2),
                },
            ),
            EphemeralState::Released,
        );
        let ledger = mutation::node_ledger(&tx, HOST.node_id).unwrap();
        assert_eq!(ledger.reservations.len(), 2);
        assert!(matches!(
            send(
                &mut tx,
                CONTROL_ACTOR,
                27,
                33,
                Mutation::SetPlacementHold {
                    node: HOST,
                    expected_revision: ledger.revision,
                    hold: PlacementHold {
                        fenced: true,
                        draining: false
                    }
                }
            ),
            Applied::Resource(Resource::Node(_))
        ));
        for i in [2, 3] {
            assert!(matches!(read_ephemeral(&tx, owner, PROJECT, id(i)),
                Ok(View::Resource(Resource::Ephemeral(value))) if value.state == EphemeralState::Destroyed && value.lease.unwrap().fenced));
            assert_eq!(
                tx.get(&RecordKey::AssignmentNode(id(10 + i))).unwrap(),
                None
            );
        }
        assert_eq!(
            ephemeral::usage(&tx, EphemeralScope::Project { project: PROJECT })
                .unwrap()
                .held
                .count,
            0
        );
        assert_eq!(
            send(
                &mut tx,
                HOST_ACTOR,
                28,
                34,
                Mutation::DestroyEphemeral {
                    project: PROJECT,
                    request_id: id(2),
                    lease_id: id(12)
                }
            ),
            Applied::Rejected(ErrorCode::EphemeralTransition)
        );
    }
}

fn project(org: u128, child: u128) -> ProjectScope {
    ProjectScope {
        organisation_id: id(org),
        project_id: id(child),
    }
}

fn admit_and_clear(tx: &mut MemoryTransaction, owner: Actor, op: u64) -> EphemeralAdmission {
    let expected = choose(tx, 20).unwrap();
    let EphemeralAdmission {
        project,
        request_id,
        ..
    } = expected;
    let lease_id = id(u128::from(op) + 10_000);
    state(
        send(
            tx,
            CONTROL_ACTOR,
            op,
            20,
            Mutation::AdmitEphemeral { expected, lease_id },
        ),
        EphemeralState::Admitted,
    );
    state(
        send(
            tx,
            owner,
            op + 1,
            21,
            Mutation::ReleaseEphemeral {
                project,
                request_id,
            },
        ),
        EphemeralState::Released,
    );
    state(
        send(
            tx,
            HOST_ACTOR,
            op + 2,
            22,
            Mutation::DestroyEphemeral {
                project,
                request_id,
                lease_id,
            },
        ),
        EphemeralState::Destroyed,
    );
    expected
}

#[test]
fn ephemeral_fairness_bounds_and_priority_age() {
    // One organisation shards its backlog into four projects. It still gets
    // one of every two equal-cost turns. Each of its projects gets one of eight.
    let (mut tx, _, owner, account) = world();
    let projects = [
        project(100, 1),
        project(100, 2),
        project(100, 3),
        project(100, 4),
        project(200, 1),
    ];
    for (i, &scope) in projects.iter().enumerate().rev() {
        put_tenant(
            &mut tx,
            scope,
            &[(account, OrganisationRole::Owner, ProjectRole::Owner)],
        );
        for job in 0..16 {
            let number = i as u64 * 16 + job + 1;
            state(
                send(
                    &mut tx,
                    owner,
                    number,
                    10,
                    submit(scope, id(number.into()), spec(100)),
                ),
                EphemeralState::Waiting,
            );
        }
    }
    let schedule = (0..32)
        .map(|turn| admit_and_clear(&mut tx, owner, 100 + turn * 3).project)
        .collect::<Vec<_>>();
    for block in schedule.as_chunks::<8>().0 {
        assert_eq!(
            *block,
            [
                projects[0],
                projects[4],
                projects[1],
                projects[4],
                projects[2],
                projects[4],
                projects[3],
                projects[4],
            ]
        );
    }

    // One 400m allocation and four 100m allocations accrue the same work.
    let (mut tx, _, owner, account) = world();
    let large = project(100, 1);
    let small = project(200, 1);
    for scope in [small, large] {
        put_tenant(
            &mut tx,
            scope,
            &[(account, OrganisationRole::Owner, ProjectRole::Owner)],
        );
        for job in 0..8 {
            let number = if scope == large { job } else { job + 8 };
            state(
                send(
                    &mut tx,
                    owner,
                    number + 1,
                    10,
                    submit(
                        scope,
                        id(u128::from(number + 1)),
                        spec(if scope == large { 400 } else { 100 }),
                    ),
                ),
                EphemeralState::Waiting,
            );
        }
    }
    let schedule = (0..6)
        .map(|turn| admit_and_clear(&mut tx, owner, 100 + turn * 3).project)
        .collect::<Vec<_>>();
    assert_eq!(schedule, [large, small, small, small, small, large]);

    let (mut tx, _, owner, _) = world();
    state(
        send(
            &mut tx,
            owner,
            1,
            10,
            submit(
                PROJECT,
                id(1),
                EphemeralSpec {
                    priority: 0,
                    ..spec(100)
                },
            ),
        ),
        EphemeralState::Waiting,
    );
    for job in 2..=58 {
        state(
            send(
                &mut tx,
                owner,
                job,
                10,
                submit(
                    PROJECT,
                    id(job.into()),
                    EphemeralSpec {
                        priority: 7,
                        ..spec(100)
                    },
                ),
            ),
            EphemeralState::Waiting,
        );
    }
    for turn in 0..56 {
        assert_ne!(
            admit_and_clear(&mut tx, owner, 100 + 3 * turn).request_id,
            id(1)
        );
    }
    assert_eq!(admit_and_clear(&mut tx, owner, 300).request_id, id(1));
}

#[test]
fn ephemeral_generated_commands_track_quota_and_capacity() {
    for seed in 1..=12 {
        eprintln!("ephemeral command sequence seed {seed}");
        let (mut tx, _, owner, account) = world();
        let mut rng = Rng(seed);
        let mut projects = Vec::new();
        let mut limits = BTreeMap::new();
        for org in 0..2 + rng.next(2) {
            for child in 0..1 + rng.next(3) {
                let scope = project(u128::from(100 + org), u128::from(child + 1));
                put_tenant(
                    &mut tx,
                    scope,
                    &[(account, OrganisationRole::Owner, ProjectRole::Owner)],
                );
                projects.push(scope);
                for key in EphemeralScope::for_project(scope) {
                    limits.entry(key).or_insert_with(|| EphemeralPolicy {
                        held: EphemeralCapacity {
                            count: 1 + rng.next(4) as u32,
                            resources: cpu(400 + rng.next(601)),
                        },
                        waiting: EphemeralCapacity {
                            count: 1 + rng.next(4) as u32,
                            resources: cpu(400 + rng.next(601)),
                        },
                        max_lifetime_seconds: 18,
                        ..EphemeralPolicy::default()
                    });
                }
            }
        }
        let mut host = fixture_node(&tx, HOST);
        host.cluster.budgets.ephemeral = cpu(550 + rng.next(451));
        let capacity = host.cluster.budgets.ephemeral.cpu_millicores;
        put_node(&mut tx, host);
        for (index, (&scope, policy)) in limits.iter().enumerate() {
            assert_eq!(
                send(
                    &mut tx,
                    owner,
                    index as u64 + 1,
                    10,
                    Mutation::SetEphemeralPolicy {
                        scope,
                        policy: policy.clone()
                    }
                ),
                Applied::Empty
            );
        }
        let mut seen: Vec<(ProjectScope, Uuid)> = Vec::new();
        for turn in 0..180 {
            let at = 10 + turn;
            let op = 100 + turn;
            let scope = projects[rng.next(projects.len() as u64) as usize];
            let request_id = id(u128::from(op));
            let (actor, mutation) = match rng.next(13) {
                0..=4 => {
                    seen.push((scope, request_id));
                    (
                        owner,
                        submit(
                            scope,
                            request_id,
                            EphemeralSpec {
                                duration_seconds: 4 + rng.next(9) as u32,
                                priority: rng.next(8) as u8,
                                preemptible: rng.next(2) == 1,
                                queue_deadline: at + 3 + rng.next(25),
                                ..spec(100 + rng.next(601))
                            },
                        ),
                    )
                }
                5 => {
                    let Some(expected) = choose(&tx, at) else {
                        continue;
                    };
                    (
                        CONTROL_ACTOR,
                        Mutation::AdmitEphemeral {
                            expected,
                            lease_id: request_id,
                        },
                    )
                }
                6 => {
                    let ledger = mutation::node_ledger(&tx, HOST.node_id).unwrap();
                    (
                        CONTROL_ACTOR,
                        Mutation::SetPlacementHold {
                            node: HOST,
                            expected_revision: ledger.revision,
                            hold: PlacementHold {
                                fenced: !fixture_node(&tx, HOST).cluster.placement.fenced,
                                draining: false,
                            },
                        },
                    )
                }
                choice => {
                    if seen.is_empty() {
                        continue;
                    }
                    let (project, request_id) = seen[rng.next(seen.len() as u64) as usize];
                    let View::Resource(Resource::Ephemeral(value)) =
                        read_ephemeral(&tx, owner, project, request_id).unwrap()
                    else {
                        unreachable!()
                    };
                    let lease_id = value.lease.map(|lease| lease.id).unwrap_or_default();
                    match choice {
                        7 => (
                            owner,
                            Mutation::CancelEphemeral {
                                project,
                                request_id,
                            },
                        ),
                        8 => (
                            owner,
                            Mutation::ReleaseEphemeral {
                                project,
                                request_id,
                            },
                        ),
                        9 => (
                            CONTROL_ACTOR,
                            Mutation::ExpireEphemeral {
                                project,
                                request_id,
                            },
                        ),
                        10 => (
                            HOST_ACTOR,
                            Mutation::DestroyEphemeral {
                                project,
                                request_id,
                                lease_id,
                            },
                        ),
                        11 => (
                            owner,
                            Mutation::RenewEphemeral {
                                project,
                                request_id,
                                deadline: at + rng.next(20),
                            },
                        ),
                        _ => (
                            CONTROL_ACTOR,
                            Mutation::NoticeEphemeralPreemption {
                                trigger: EphemeralPreemption::HigherPriority {
                                    project,
                                    request_id,
                                },
                            },
                        ),
                    }
                }
            };
            let result = send(&mut tx, actor, op, at, mutation);
            if let Applied::Resource(Resource::Ephemeral(value)) = result {
                if let Some(lease) = value.lease {
                    assert!(lease.deadline <= lease.max_deadline);
                    assert!(lease.deadline <= lease.admitted_at + 18);
                    if value.state == EphemeralState::PreemptionNotice {
                        assert!(value.spec.preemptible);
                        assert!(lease.notice_deadline.unwrap() <= lease.deadline);
                    }
                }
            }
            let mut observed = BTreeMap::<_, EphemeralUsage>::new();
            let mut held = BTreeMap::new();
            for &(project, request_id) in &seen {
                let View::Resource(Resource::Ephemeral(value)) =
                    read_ephemeral(&tx, owner, project, request_id).unwrap()
                else {
                    unreachable!()
                };
                for key in EphemeralScope::for_project(project) {
                    let usage = observed.entry(key).or_default();
                    if value.state == EphemeralState::Waiting {
                        usage.waiting.count += 1;
                        usage.waiting.resources.cpu_millicores +=
                            value.spec.resources.cpu_millicores;
                    }
                    if let Some(lease) = value.lease {
                        if value.state != EphemeralState::Destroyed {
                            usage.held.count += 1;
                            usage.held.resources.cpu_millicores +=
                                value.spec.resources.cpu_millicores;
                            held.insert(lease.id, value.spec.resources);
                            assert_eq!(
                                tx.get(&RecordKey::AssignmentNode(lease.id)).unwrap(),
                                Some(Record::AssignmentNode(HOST.node_id))
                            );
                        } else {
                            assert_eq!(tx.get(&RecordKey::AssignmentNode(lease.id)).unwrap(), None);
                            assert_eq!(
                                tx.get(&RecordKey::EphemeralAssignment(lease.id)).unwrap(),
                                None
                            );
                        }
                    }
                }
            }
            for (&scope, policy) in &limits {
                let actual = ephemeral::usage(&tx, scope).unwrap();
                assert_eq!(
                    actual,
                    observed.remove(&scope).unwrap_or_default(),
                    "seed {seed}, turn {turn}"
                );
                assert!(actual.held.fits(policy.held));
                assert!(actual.waiting.fits(policy.waiting));
            }
            let ledger = mutation::node_ledger(&tx, HOST.node_id).unwrap();
            assert_eq!(
                ledger.reservations.len(),
                held.len(),
                "seed {seed}, turn {turn}"
            );
            for (id, reservation) in ledger.reservations {
                assert_eq!(held.remove(&id), Some(reservation.resources));
            }
            assert!(held.is_empty());
            assert!(
                limits
                    .keys()
                    .filter(|key| matches!(key, EphemeralScope::Organisation { .. }))
                    .map(|&key| ephemeral::usage(&tx, key)
                        .unwrap()
                        .held
                        .resources
                        .cpu_millicores)
                    .sum::<u64>()
                    <= capacity
            );
        }
    }
}

#[test]
fn ephemeral_admission_skips_blocked_head_and_scales() {
    let (mut tx, _, owner, _) = world();
    state(
        send(&mut tx, owner, 1, 10, submit(PROJECT, id(1), spec(950))),
        EphemeralState::Waiting,
    );
    let expected = choose(&tx, 10).unwrap();
    state(
        send(
            &mut tx,
            CONTROL_ACTOR,
            2,
            10,
            Mutation::AdmitEphemeral {
                expected,
                lease_id: id(401),
            },
        ),
        EphemeralState::Admitted,
    );
    state(
        send(
            &mut tx,
            owner,
            3,
            10,
            submit(
                PROJECT,
                id(2),
                EphemeralSpec {
                    priority: 7,
                    ..spec(100)
                },
            ),
        ),
        EphemeralState::Waiting,
    );
    state(
        send(&mut tx, owner, 4, 10, submit(PROJECT, id(3), spec(50))),
        EphemeralState::Waiting,
    );
    assert_eq!(choose(&tx, 10).unwrap().request_id, id(3));

    // Seed the waiting index directly to measure admission independently of
    // fixture construction and 100,000 submission receipts.
    let (mut tx, _, _, _) = world();
    let size = 100_000;
    tx.put(
        RecordKey::EphemeralQueue,
        Record::EphemeralQueue(ephemeral::Queue {
            sequence: size,
            waiting: size,
            floor: 0,
        }),
    )
    .unwrap();
    for index in 0..1_000 {
        let project = project(index / 10 + 1, index + 10_000);
        put_tenant(&mut tx, project, &[]);
        for (scope, count) in EphemeralScope::for_project(project)
            .into_iter()
            .zip([1_000, 100])
        {
            tx.put(
                RecordKey::EphemeralUsage(scope),
                Record::EphemeralUsage(EphemeralUsage {
                    waiting: EphemeralCapacity {
                        count,
                        resources: cpu(u64::from(count) * 100),
                    },
                    ..EphemeralUsage::default()
                }),
            )
            .unwrap();
        }
    }
    for index in (0..size).rev() {
        let child = u128::from(index % 1000);
        let request_id = id(u128::from(index) + 1);
        let value = EphemeralRequest {
            project: project(child / 10 + 1, child + 10_000),
            id: request_id,
            spec: spec(100),
            created_at: 10,
            sequence: index,
            submitted_turn: 0,
            version: 1,
            state: EphemeralState::Waiting,
            refusal: None,
            lease: None,
        };
        let resource = Resource::Ephemeral(Box::new(value));
        if index == 0 {
            put_resource(
                &mut tx,
                Subject::Object(obj(
                    Collection::Ephemeral {
                        project: project(1, 10_000),
                    },
                    request_id,
                )),
                resource.clone(),
            );
        }
        tx.put(
            RecordKey::Subject(Subject::Object(obj(
                Collection::EphemeralWaiting,
                id(index.into()),
            ))),
            Record::Resource(resource),
        )
        .unwrap();
    }
    let started = std::time::Instant::now();
    let expected = choose(&tx, 20).unwrap();
    assert_eq!(expected.request_id, id(1));
    let planned = started.elapsed();
    state(
        send(
            &mut tx,
            CONTROL_ACTOR,
            1,
            20,
            Mutation::AdmitEphemeral {
                expected,
                lease_id: id(1_000_000),
            },
        ),
        EphemeralState::Admitted,
    );
    let elapsed = started.elapsed();
    eprintln!(
        "100,000 waiting across 1,000 projects: plan {planned:?}, plan and commit {elapsed:?}"
    );
    assert!(
        elapsed < std::time::Duration::from_secs(8),
        "admission took {elapsed:?}"
    );
}

#[test]
fn ephemeral_quotas_enforce_each_dimension_independently() {
    for axis in 0..4 {
        let (mut tx, _, owner, _) = world();
        let mut host = fixture_node(&tx, HOST);
        host.cluster.budgets = NodeBudgets {
            ephemeral: amounts([1_000; 4]),
            ..NodeBudgets::default()
        };
        put_node(&mut tx, host);
        let mut size = [1; 4];
        size[axis] = 51;
        let size = amounts(size);
        for scope in EphemeralScope::for_project(PROJECT) {
            let policy = EphemeralPolicy {
                waiting: EphemeralCapacity {
                    count: 10,
                    resources: amounts([100; 4]),
                },
                held: EphemeralCapacity {
                    count: 10,
                    resources: amounts([100; 4]),
                },
                ..EphemeralPolicy::default()
            };
            assert_eq!(
                send(
                    &mut tx,
                    owner,
                    1 + u64::from(matches!(scope, EphemeralScope::Project { .. })),
                    10,
                    Mutation::SetEphemeralPolicy { scope, policy }
                ),
                Applied::Empty
            );
        }
        let spec = EphemeralSpec {
            resources: size,
            ..spec(1)
        };
        state(
            send(&mut tx, owner, 3, 10, submit(PROJECT, id(1), spec.clone())),
            EphemeralState::Waiting,
        );
        assert_eq!(
            state(
                send(&mut tx, owner, 4, 10, submit(PROJECT, id(2), spec.clone())),
                EphemeralState::Refused
            )
            .refusal,
            Some(ErrorCode::EphemeralQuota)
        );
        let expected = choose(&tx, 10).unwrap();
        state(
            send(
                &mut tx,
                CONTROL_ACTOR,
                5,
                10,
                Mutation::AdmitEphemeral {
                    expected,
                    lease_id: id(90),
                },
            ),
            EphemeralState::Admitted,
        );
        state(
            send(&mut tx, owner, 6, 10, submit(PROJECT, id(3), spec)),
            EphemeralState::Waiting,
        );
        assert!(choose(&tx, 10).is_none());
    }
}

#[test]
fn ephemeral_admission_is_deterministic_with_permuted_fixture_order() {
    fn schedule(reverse: bool) -> Vec<EphemeralAdmission> {
        let (mut tx, _, owner, account) = world();
        let scopes = [project(100, 1), project(200, 1), project(100, 2)];
        let mut order = [0, 1, 2];
        if reverse {
            order.reverse();
        }
        for i in order {
            put_tenant(
                &mut tx,
                scopes[i],
                &[(account, OrganisationRole::Owner, ProjectRole::Owner)],
            );
        }
        let mut reports = [SECOND, HOST];
        if reverse {
            reports.reverse();
        }
        for actor in reports {
            let mut node = fixture_node(&tx, actor);
            node.cluster.budgets = NodeBudgets {
                ephemeral: cpu(1_000),
                ..NodeBudgets::default()
            };
            node.cluster.roles.host.insert(HostRole::Vm);
            put_node(&mut tx, node);
        }
        for (i, scope) in scopes.into_iter().enumerate() {
            let sequence = i as u64 + 1;
            state(
                send(
                    &mut tx,
                    owner,
                    sequence,
                    10,
                    submit(scope, id(sequence.into()), spec(100)),
                ),
                EphemeralState::Waiting,
            );
        }
        (0..3)
            .map(|turn| admit_and_clear(&mut tx, owner, 10 + 3 * turn))
            .collect()
    }
    let forward = schedule(false);
    assert_eq!(forward, schedule(false));
    assert_eq!(forward, schedule(true));
}
