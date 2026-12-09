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
        Applied::EphemeralPolicyChanged {
            waiting: 0,
            held: 0
        }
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
                workload_id: id(900),
                expected_revision: mutation::node_ledger(&tx, HOST.node_id).unwrap().revision,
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
        let victim = if failover { 3 } else { 1 };
        let victim_lease = id(10 + victim);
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
            Applied::EphemeralNotices(vec![EphemeralNotice {
                project: PROJECT,
                request_id: id(victim),
                lease_id: victim_lease,
                node: HOST,
                deadline: 31
            }])
        );
        assert_eq!(
            send(
                &mut tx,
                CONTROL_ACTOR,
                22,
                17,
                Mutation::NoticeEphemeralPreemption { trigger }
            ),
            Applied::EphemeralNotices(vec![])
        );
        if failover {
            let mut cancelled = tx.clone();
            assert!(matches!(
                send(
                    &mut cancelled,
                    CONTROL_ACTOR,
                    29,
                    17,
                    Mutation::CancelEphemeralPreemption {
                        node: HOST,
                        workload_id: id(900)
                    }
                ),
                Applied::Empty
            ));
            assert!(
                matches!(read_ephemeral(&cancelled, owner, PROJECT, id(victim)),
                Ok(View::Resource(Resource::Ephemeral(value))) if value.state == EphemeralState::Admitted)
            );
        }
        for (i, expected) in [
            (victim, EphemeralState::PreemptionNotice),
            (2, EphemeralState::Admitted),
            (4 - victim, EphemeralState::Admitted),
        ] {
            assert!(
                matches!(read_ephemeral(&tx, owner, PROJECT, id(i)), Ok(View::Resource(Resource::Ephemeral(value))) if value.state == expected)
            );
        }
        let finish = Mutation::FinishEphemeralPreemption {
            project: PROJECT,
            request_id: id(victim),
            lease_id: victim_lease,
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
                    request_id: id(victim),
                    lease_id: victim_lease,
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
        for i in [2, 4 - victim] {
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
    for (i, &scope) in projects.iter().enumerate() {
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
    for scope in [large, small] {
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
    let mut random = [0; 8];
    getrandom::fill(&mut random).unwrap();
    let fresh = u64::from_le_bytes(random);
    for seed in (1..=12).chain([fresh]) {
        eprintln!("ephemeral command sequence seed {seed}");
        if std::panic::catch_unwind(|| run_generated(seed, 180)).is_err() {
            // Search for the first failing prefix of this deterministic sequence.
            let (mut lo, mut hi) = (0, 180);
            while lo < hi {
                let mid = u64::midpoint(lo, hi);
                if std::panic::catch_unwind(|| run_generated(seed, mid)).is_err() {
                    hi = mid;
                } else {
                    lo = mid + 1;
                }
            }
            panic!("generated scenario seed {seed}, smallest failing prefix {lo}");
        }
    }
}

fn run_generated(seed: u64, turns: u64) {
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
    let mut capacity = host.cluster.budgets.ephemeral.cpu_millicores;
    put_node(&mut tx, host);
    let mut second = fixture_node(&tx, SECOND);
    second.cluster.roles.host.insert(HostRole::Vm);
    second.cluster.budgets.ephemeral = cpu(550 + rng.next(451));
    capacity += second.cluster.budgets.ephemeral.cpu_millicores;
    put_node(&mut tx, second);
    for scope in projects.iter().copied() {
        let [org, child] = EphemeralScope::for_project(scope);
        let narrowed = limits[&child].narrowed(&limits[&org]);
        limits.insert(child, narrowed);
    }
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
            Applied::EphemeralPolicyChanged {
                waiting: 0,
                held: 0
            }
        );
    }
    let mut seen: Vec<(ProjectScope, Uuid)> = Vec::new();
    for turn in 0..turns {
        let at = 10 + turn;
        let op = 100 + turn;
        let scope = projects[rng.next(projects.len() as u64) as usize];
        let request_id = id(u128::from(op));
        let previous = limits
            .keys()
            .map(|&scope| (scope, ephemeral::usage(&tx, scope).unwrap()))
            .collect::<BTreeMap<_, _>>();
        let (actor, mutation) = match rng.next(18) {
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
                let target = [HOST, SECOND][rng.next(2) as usize];
                let ledger = mutation::node_ledger(&tx, target.node_id).unwrap();
                (
                    CONTROL_ACTOR,
                    Mutation::SetPlacementHold {
                        node: target,
                        expected_revision: ledger.revision,
                        hold: PlacementHold {
                            fenced: !fixture_node(&tx, target).cluster.placement.fenced,
                            draining: false,
                        },
                    },
                )
            }
            17 => {
                let target = [HOST, SECOND][rng.next(2) as usize];
                (
                    CONTROL_ACTOR,
                    Mutation::NoticeEphemeralPreemption {
                        trigger: EphemeralPreemption::Failover {
                            node: target,
                            workload_id: request_id,
                            expected_revision: mutation::node_ledger(&tx, target.node_id)
                                .unwrap()
                                .revision,
                            request: PlacementRequest {
                                failover: true,
                                resources: cpu(250),
                                ..placement_request()
                            },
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
                let host = value
                    .lease
                    .map_or(HOST_ACTOR, |lease| Actor::Node(lease.node));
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
                        host,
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
                    13 => (
                        host,
                        Mutation::ReadyEphemeral {
                            project,
                            request_id,
                            lease_id,
                        },
                    ),
                    14 => (
                        host,
                        Mutation::FailEphemeral {
                            project,
                            request_id,
                            lease_id,
                        },
                    ),
                    15 => (
                        CONTROL_ACTOR,
                        Mutation::FinishEphemeralPreemption {
                            project,
                            request_id,
                            lease_id,
                        },
                    ),
                    16 => {
                        let scope = EphemeralScope::Project { project };
                        let mut policy = limits[&scope].clone();
                        policy.max_size = cpu(300 + rng.next(201));
                        policy.waiting.resources = cpu(100
                            + rng.next(
                                policy
                                    .waiting
                                    .resources
                                    .cpu_millicores
                                    .saturating_sub(99)
                                    .max(1),
                            ));
                        policy.held.resources = cpu(100
                            + rng.next(
                                policy
                                    .held
                                    .resources
                                    .cpu_millicores
                                    .saturating_sub(99)
                                    .max(1),
                            ));
                        (owner, Mutation::SetEphemeralPolicy { scope, policy })
                    }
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
                    usage.waiting.resources.cpu_millicores += value.spec.resources.cpu_millicores;
                }
                if let Some(lease) = value.lease {
                    if value.state != EphemeralState::Destroyed {
                        usage.held.count += 1;
                        usage.held.resources.cpu_millicores += value.spec.resources.cpu_millicores;
                        held.insert(lease.id, value.spec.resources);
                        assert_eq!(
                            tx.get(&RecordKey::AssignmentNode(lease.id)).unwrap(),
                            Some(Record::AssignmentNode(lease.node.node_id))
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
        for &scope in limits.keys() {
            let policy = ephemeral::policy(&tx, scope)
                .map_err(projection_failure)
                .unwrap();
            let actual = ephemeral::usage(&tx, scope).unwrap();
            assert_eq!(
                actual,
                observed.remove(&scope).unwrap_or_default(),
                "seed {seed}, turn {turn}"
            );
            for (now, before, limit) in [
                (actual.held, previous[&scope].held, policy.held),
                (actual.waiting, previous[&scope].waiting, policy.waiting),
            ] {
                assert!(
                    now.count <= limit.count.max(before.count),
                    "seed {seed}, turn {turn}"
                );
                assert!(
                    now.resources.cpu_millicores
                        <= limit
                            .resources
                            .cpu_millicores
                            .max(before.resources.cpu_millicores),
                    "seed {seed}, turn {turn}"
                );
            }
        }
        for node in [HOST, SECOND] {
            let ledger = mutation::node_ledger(&tx, node.node_id).unwrap();
            for (id, reservation) in ledger.reservations {
                assert_eq!(
                    held.remove(&id),
                    Some(reservation.resources),
                    "seed {seed}, turn {turn}"
                );
            }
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

    // Seed the indexes and counters directly to exclude submission receipts
    // and measure only planning, admission and capacity return.
    let (mut tx, _, _, _) = world();
    let size = 100_000u64;
    tx.put(
        RecordKey::EphemeralQueue,
        Record::EphemeralQueue(ephemeral::Queue {
            sequence: size,
            waiting: size,
            ..Default::default()
        }),
    )
    .unwrap();
    for index in 0..1_000u64 {
        let project = project(u128::from(index / 10 + 1), u128::from(index + 10_000));
        put_tenant(&mut tx, project, &[]);
        for (scope, count) in EphemeralScope::for_project(project)
            .into_iter()
            .zip([1_000, 100])
        {
            if count == 1_000 && index % 10 != 0 {
                continue;
            }
            let service = ephemeral::Service {
                active: Some(index),
                ..Default::default()
            };
            tx.put(
                ephemeral::rank_key(scope, service).unwrap(),
                Record::EphemeralRank(scope),
            )
            .unwrap();
            tx.put(
                RecordKey::EphemeralService(scope),
                Record::EphemeralService(service),
            )
            .unwrap();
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
        let scope = project(child / 10 + 1, child + 10_000);
        let request_id = id(u128::from(index) + 1);
        let resource = Resource::Ephemeral(Box::new(EphemeralRequest {
            project: scope,
            id: request_id,
            spec: spec(100),
            created_at: 10,
            sequence: index,
            submitted_turn: 0,
            version: 1,
            state: EphemeralState::Waiting,
            refusal: None,
            lease: None,
        }));
        put_resource(
            &mut tx,
            Subject::Object(obj(Collection::Ephemeral { project: scope }, request_id)),
            resource.clone(),
        );
        tx.put(
            ephemeral::priority_key(scope, 1, index),
            Record::Resource(resource.clone()),
        )
        .unwrap();
        let Resource::Ephemeral(value) = resource else {
            unreachable!()
        };
        seed_fit_index(&mut tx, &value);
    }
    let started = std::time::Instant::now();
    assert_eq!(admit_and_confirm_failure(&mut tx, 1).request_id, id(1));
    let single = started.elapsed();
    let drain = std::time::Instant::now();
    for turn in 1..=10_000 {
        admit_and_confirm_failure(&mut tx, 1 + turn * 2);
    }
    let elapsed = drain.elapsed();
    eprintln!("100,000 waiting across 1,000 projects: {single:?} single, {elapsed:?} for 10,000");
    assert!(single < std::time::Duration::from_millis(100), "{single:?}");
    assert!(elapsed < std::time::Duration::from_secs(30), "{elapsed:?}");
}

fn admit_and_confirm_failure(tx: &mut MemoryTransaction, operation: u64) -> EphemeralAdmission {
    let expected = choose(tx, 20).unwrap();
    let lease_id = id(u128::from(operation) + 1_000_000);
    state(
        send(
            tx,
            CONTROL_ACTOR,
            operation,
            20,
            Mutation::AdmitEphemeral { expected, lease_id },
        ),
        EphemeralState::Admitted,
    );
    state(
        send(
            tx,
            Actor::Node(expected.node),
            operation + 1,
            21,
            Mutation::FailEphemeral {
                project: expected.project,
                request_id: expected.request_id,
                lease_id,
            },
        ),
        EphemeralState::Destroyed,
    );
    expected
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
                Applied::EphemeralPolicyChanged {
                    waiting: 0,
                    held: 0
                }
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

fn tick(tx: &mut MemoryTransaction, expected_at: Timestamp, elapsed_seconds: u8, stamp: Timestamp) {
    let update = Command::V2(CommandV2 {
        actor: Actor::Internal,
        at: stamp,
        operation: None,
        if_match: None,
        mutation: Mutation::AdvanceClock {
            expected_at,
            elapsed_seconds,
        },
    });
    let outcome = apply(tx, update.clone()).unwrap();
    assert_eq!(outcome, Applied::Empty.into());
    assert_eq!(apply(tx, update).unwrap(), outcome);
    assert_eq!(
        maintenance::clock(tx).unwrap().at,
        expected_at + u64::from(elapsed_seconds)
    );
}

#[test]
fn ephemeral_clock_ignores_actor_and_leader_wall_skew() {
    let (mut tx, _, owner, _) = world();
    state(
        send(&mut tx, owner, 1, 10, submit(PROJECT, id(17), spec(100))),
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
                lease_id: id(18),
            },
        ),
        EphemeralState::Admitted,
    );
    let mut ready = command(
        HOST_ACTOR,
        40,
        None,
        Mutation::ReadyEphemeral {
            project: PROJECT,
            request_id: id(17),
            lease_id: id(18),
        },
    );
    ready.at = 1_000_000;
    let Outcome::V1(outcome) = apply(&mut tx, Command::V2(ready)).unwrap();
    assert_eq!(
        state(outcome, EphemeralState::Ready)
            .lease
            .unwrap()
            .deadline,
        110
    );
    let forged = command(
        HOST_ACTOR,
        41,
        None,
        Mutation::AdvanceClock {
            expected_at: 10,
            elapsed_seconds: 5,
        },
    );
    assert_eq!(
        apply(&mut tx, Command::V2(forged)).unwrap(),
        Applied::Rejected(ErrorCode::Forbidden).into()
    );
    let jump = command(
        Actor::Internal,
        42,
        None,
        Mutation::AdvanceClock {
            expected_at: 10,
            elapsed_seconds: 6,
        },
    );
    assert_eq!(
        apply(&mut tx, Command::V2(jump)).unwrap(),
        Applied::Rejected(ErrorCode::InvalidRequest).into()
    );
    assert_eq!(maintenance::clock(&tx).unwrap().at, 10);
    for step in 0..20 {
        // The second voter replaces the first and its wall clock is behind.
        tick(
            &mut tx,
            10 + step * 5,
            5,
            if step < 3 { 1_000_000 } else { 1 },
        );
        if step == 18 {
            let mut premature = command(
                CONTROL_ACTOR,
                43,
                None,
                Mutation::ExpireEphemeral {
                    project: PROJECT,
                    request_id: id(17),
                },
            );
            premature.at = 1_000_000;
            assert_eq!(
                apply(&mut tx, Command::V2(premature)).unwrap(),
                Applied::Rejected(ErrorCode::EphemeralTransition).into()
            );
        }
    }
    assert!(matches!(
        read_ephemeral(&tx, owner, PROJECT, id(17)),
        Ok(View::Resource(Resource::Ephemeral(_)))
    ));
    state(
        send(
            &mut tx,
            CONTROL_ACTOR,
            44,
            110,
            Mutation::ExpireEphemeral {
                project: PROJECT,
                request_id: id(17),
            },
        ),
        EphemeralState::Expired,
    );
}

#[test]
fn ephemeral_preemption_is_scoped_minimal_and_cancellable() {
    let (mut tx, _, owner, account) = world();
    let foreign = project(100, 1);
    put_tenant(
        &mut tx,
        foreign,
        &[(account, OrganisationRole::Owner, ProjectRole::Owner)],
    );
    for (n, size) in [(1, 200), (2, 200), (3, 600)] {
        let value = EphemeralSpec {
            priority: n as u8,
            preemptible: true,
            ..spec(size)
        };
        state(
            send(
                &mut tx,
                owner,
                n,
                10,
                submit(PROJECT, id(u128::from(n)), value),
            ),
            EphemeralState::Waiting,
        );
        let expected = choose(&tx, 10).unwrap();
        state(
            send(
                &mut tx,
                CONTROL_ACTOR,
                10 + n,
                10,
                Mutation::AdmitEphemeral {
                    expected,
                    lease_id: id(100 + u128::from(n)),
                },
            ),
            EphemeralState::Admitted,
        );
    }
    let urgent = EphemeralSpec {
        priority: 7,
        ..spec(400)
    };
    for (n, scope, expected) in [
        (50, foreign, vec![]),
        (
            60,
            PROJECT,
            vec![EphemeralNotice {
                project: PROJECT,
                request_id: id(3),
                lease_id: id(103),
                node: HOST,
                deadline: 25,
            }],
        ),
    ] {
        let request_id = id(u128::from(n));
        state(
            send(
                &mut tx,
                owner,
                n,
                10,
                submit(scope, request_id, urgent.clone()),
            ),
            EphemeralState::Waiting,
        );
        assert_eq!(
            send(
                &mut tx,
                CONTROL_ACTOR,
                n + 1,
                10,
                Mutation::NoticeEphemeralPreemption {
                    trigger: EphemeralPreemption::HigherPriority {
                        project: scope,
                        request_id
                    },
                }
            ),
            Applied::EphemeralNotices(expected)
        );
    }
    assert!(
        !ephemeral::placement_allowed(&tx, HOST.node_id, 10, id(99), &placement_request()).unwrap()
    );
    state(
        send(
            &mut tx,
            owner,
            62,
            11,
            Mutation::CancelEphemeral {
                project: PROJECT,
                request_id: id(60),
            },
        ),
        EphemeralState::Cancelled,
    );
    assert!(
        ephemeral::placement_allowed(&tx, HOST.node_id, 11, id(99), &placement_request()).unwrap()
    );
    assert!(matches!(read_ephemeral(&tx, owner, PROJECT, id(3)),
        Ok(View::Resource(Resource::Ephemeral(value))) if value.state == EphemeralState::Admitted));
}

#[test]
fn ephemeral_ceiling_stranded_wait_and_host_failure() {
    let (mut tx, operator, owner, _) = world();
    let policy = EphemeralPolicy {
        held: EphemeralCapacity {
            resources: cpu(60),
            ..EphemeralPolicy::default().held
        },
        ..EphemeralPolicy::default()
    };
    state(
        send(&mut tx, owner, 1, 10, submit(PROJECT, id(1), spec(100))),
        EphemeralState::Waiting,
    );
    let ceiling = Mutation::SetEphemeralCeiling {
        organisation_id: PROJECT.organisation_id,
        policy,
    };
    assert!(matches!(
        send(&mut tx, owner, 2, 10, ceiling.clone()),
        Applied::Rejected(ErrorCode::Forbidden | ErrorCode::NotFound)
    ));
    assert_eq!(
        send(&mut tx, operator, 3, 10, ceiling),
        Applied::EphemeralPolicyChanged {
            waiting: 0,
            held: 0
        }
    );
    assert_eq!(
        send(
            &mut tx,
            owner,
            4,
            10,
            Mutation::SetEphemeralPolicy {
                scope: EphemeralScope::Organisation {
                    organisation_id: PROJECT.organisation_id
                },
                policy: EphemeralPolicy::default(),
            }
        ),
        Applied::Rejected(ErrorCode::EphemeralPolicyDenied)
    );
    tick(&mut tx, 10, 1, 1_000_000);
    assert!(matches!(read_ephemeral(&tx, owner, PROJECT, id(1)),
        Ok(View::Resource(Resource::Ephemeral(value))) if value.state == EphemeralState::Refused && value.refusal == Some(ErrorCode::EphemeralPolicyDenied)));
    state(
        send(&mut tx, owner, 5, 11, submit(PROJECT, id(2), spec(50))),
        EphemeralState::Waiting,
    );
    let expected = choose(&tx, 11).unwrap();
    state(
        send(
            &mut tx,
            CONTROL_ACTOR,
            6,
            11,
            Mutation::AdmitEphemeral {
                expected,
                lease_id: id(3),
            },
        ),
        EphemeralState::Admitted,
    );
    let crashed = state(
        send(
            &mut tx,
            HOST_ACTOR,
            7,
            11,
            Mutation::FailEphemeral {
                project: PROJECT,
                request_id: id(2),
                lease_id: id(3),
            },
        ),
        EphemeralState::Destroyed,
    );
    assert_eq!(
        crashed.lease.unwrap().ended_as,
        Some(EphemeralState::Failed)
    );
    assert!(mutation::node_ledger(&tx, HOST.node_id)
        .unwrap()
        .reservations
        .is_empty());
}

#[test]
fn ephemeral_parked_scope_cannot_bank_service_credit() {
    for separate_organisations in [false, true] {
        let (mut tx, _, owner, account) = world();
        let other = if separate_organisations {
            project(200, 1)
        } else {
            ProjectScope {
                project_id: id(90),
                ..PROJECT
            }
        };
        put_tenant(
            &mut tx,
            other,
            &[(account, OrganisationRole::Owner, ProjectRole::Owner)],
        );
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
                    lease_id: id(80),
                },
            ),
            EphemeralState::Admitted,
        );
        for n in 0..44 {
            state(
                send(
                    &mut tx,
                    owner,
                    10 + n,
                    10,
                    submit(PROJECT, id(1000 + u128::from(n)), spec(100)),
                ),
                EphemeralState::Waiting,
            );
            state(
                send(
                    &mut tx,
                    owner,
                    60 + n,
                    10,
                    submit(other, id(2000 + u128::from(n)), spec(50)),
                ),
                EphemeralState::Waiting,
            );
        }
        for n in 0..40 {
            assert_eq!(admit_and_clear(&mut tx, owner, 110 + n * 3).project, other);
        }
        state(
            send(
                &mut tx,
                HOST_ACTOR,
                240,
                22,
                Mutation::FailEphemeral {
                    project: PROJECT,
                    request_id: id(1),
                    lease_id: id(80),
                },
            ),
            EphemeralState::Destroyed,
        );
        let first = choose(&tx, 22).unwrap();
        assert_eq!(first.project, PROJECT);
        for n in 0..3 {
            if admit_and_clear(&mut tx, owner, 241 + n * 3).project == other {
                break;
            }
            assert!(
                n < 2,
                "previously blocked scope banked a third consecutive admission"
            );
        }
    }
}

#[test]
fn ephemeral_terminal_history_has_a_count_and_time_limit() {
    let (mut tx, _, owner, _) = world();
    // Use the fixture insert path for outcomes to exercise the exact retention
    // function without artificially exhausting this account's receipt quota.
    for sequence in 0..1_025 {
        let object = obj(
            Collection::Ephemeral { project: PROJECT },
            id(u128::from(sequence) + 1),
        );
        let subject = Subject::Object(object);
        let resource = Resource::Ephemeral(Box::new(EphemeralRequest {
            id: object.id,
            project: PROJECT,
            spec: spec(2000),
            created_at: 10,
            sequence,
            submitted_turn: 0,
            version: 1,
            state: EphemeralState::Refused,
            refusal: Some(ErrorCode::EphemeralUnsatisfiable),
            lease: None,
        }));
        put_resource(&mut tx, subject, resource.clone());
        ephemeral::record_terminal(&mut tx, subject, &Change::Upsert { resource }, 10).unwrap();
    }
    assert_eq!(
        read_ephemeral(&tx, owner, PROJECT, id(1)),
        Err(ErrorCode::NotFound)
    );
    assert!(read_ephemeral(&tx, owner, PROJECT, id(1025)).is_ok());
    ephemeral::maintain(&mut tx, 86_410).unwrap();
    assert_eq!(
        read_ephemeral(&tx, owner, PROJECT, id(2)),
        Err(ErrorCode::NotFound)
    );
    assert!(read_ephemeral(&tx, owner, PROJECT, id(1025)).is_ok());
}

#[test]
fn ephemeral_equal_charge_bounds_hold_for_generated_arrivals() {
    let mut random = [0; 8];
    getrandom::fill(&mut random).unwrap();
    let fresh = std::env::var("CANAVERAL_EPHEMERAL_FAIRNESS_SEED").map_or_else(
        |_| u64::from_ne_bytes(random).max(1),
        |value| {
            value
                .parse::<u64>()
                .expect("fairness seed is a nonzero u64")
                .max(1)
        },
    );
    for (seed, max_cpu) in (201..=208)
        .map(|seed| (seed, 100u64))
        .chain([(fresh, 1000)])
    {
        eprintln!("ephemeral round bounds seed {seed}");
        let mut rng = Rng(seed);
        let (mut tx, _, owner, account) = world();
        let org_count = 2 + rng.next(4);
        let project_count = 1 + rng.next(4);
        let mut jobs = Vec::new();
        let mut remaining = BTreeMap::new();
        for org in 0..org_count {
            for child in 0..project_count {
                let scope = project(u128::from(100 + org), u128::from(child + 1));
                put_tenant(
                    &mut tx,
                    scope,
                    &[(account, OrganisationRole::Owner, ProjectRole::Owner)],
                );
                remaining.insert(scope, 6);
                for _ in 0..6 {
                    let cpu = if max_cpu == 100 {
                        1 + rng.next(100)
                    } else {
                        101 + rng.next(900)
                    };
                    jobs.push((scope, cpu, rng.next(8) as u8));
                }
            }
        }
        for last in (1..jobs.len()).rev() {
            jobs.swap(last, rng.next((last + 1) as u64) as usize);
        }
        for (index, (scope, size, priority)) in jobs.into_iter().enumerate() {
            let seq = index as u64 + 1;
            state(
                send(
                    &mut tx,
                    owner,
                    seq,
                    10,
                    submit(
                        scope,
                        id(seq.into()),
                        EphemeralSpec {
                            priority,
                            ..spec(size)
                        },
                    ),
                ),
                EphemeralState::Waiting,
            );
        }
        let mut org_last = BTreeMap::new();
        let mut project_last = BTreeMap::new();
        let mut org_work = BTreeMap::<_, u64>::new();
        let mut project_work = BTreeMap::<_, u64>::new();
        for turn in 1..=4 * org_count * project_count {
            let next = admit_and_confirm_failure(&mut tx, 201 + turn * 2);
            let View::Resource(Resource::Ephemeral(value)) =
                read_ephemeral(&tx, owner, next.project, next.request_id).unwrap()
            else {
                unreachable!()
            };
            let scope = next.project;
            let charge = value.spec.resources.cpu_millicores.div_ceil(100);
            *org_work.entry(scope.organisation_id).or_default() += charge;
            *project_work.entry(scope).or_default() += charge;
            if max_cpu > 100 {
                let unserved = remaining.get_mut(&scope).unwrap();
                *unserved -= 1;
                // Scopes leave the comparison when they run out of work.
                let cap = max_cpu.div_ceil(100);
                let mut org_bounds = (u64::MAX, 0);
                for org in 100..100 + org_count {
                    let mut work = (1..=project_count)
                        .map(|child| project(u128::from(org), u128::from(child)))
                        .filter(|child| remaining[child] > 0)
                        .map(|child| project_work.get(&child).copied().unwrap_or_default());
                    let Some(first) = work.next() else { continue };
                    let (min, max) = work.fold((first, first), |(min, max), value| {
                        (min.min(value), max.max(value))
                    });
                    assert!(max - min <= cap, "seed {seed}, turn {turn}");
                    let work = org_work
                        .get(&id(u128::from(org)))
                        .copied()
                        .unwrap_or_default();
                    org_bounds = (org_bounds.0.min(work), org_bounds.1.max(work));
                }
                assert!(
                    org_bounds.1.saturating_sub(org_bounds.0) <= cap,
                    "seed {seed}, turn {turn}"
                );
                continue;
            }
            let old_org = org_last
                .insert(scope.organisation_id, turn)
                .unwrap_or_default();
            let old_project = project_last.insert(scope, turn).unwrap_or_default();
            assert!(turn - old_org <= org_count);
            assert!(turn - old_project <= org_count * project_count);
        }
        if max_cpu == 100 {
            assert_eq!(org_last.len() as u64, org_count);
            assert_eq!(project_last.len() as u64, org_count * project_count);
        }
    }
}

#[test]
fn ephemeral_refusal_limit_resets_by_logical_minute() {
    let (mut tx, _, owner, _) = world();
    for index in 1..=128 {
        state(
            send(
                &mut tx,
                owner,
                index,
                10,
                submit(PROJECT, id(index.into()), spec(2000)),
            ),
            EphemeralState::Refused,
        );
    }
    assert_eq!(
        send(
            &mut tx,
            owner,
            129,
            10,
            submit(PROJECT, id(129), spec(2000))
        ),
        Applied::Rejected(ErrorCode::RateLimited)
    );
    assert_eq!(
        read_ephemeral(&tx, owner, PROJECT, id(129)),
        Err(ErrorCode::NotFound)
    );
    state(
        send(
            &mut tx,
            owner,
            129,
            60,
            submit(PROJECT, id(129), spec(2000)),
        ),
        EphemeralState::Refused,
    );
}

#[test]
fn ephemeral_policy_reduction_drains_existing_usage() {
    for ceiling in [true, false] {
        let (mut tx, operator, owner, _) = world();
        state(
            send(&mut tx, owner, 1, 10, submit(PROJECT, id(1), spec(100))),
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
                    lease_id: id(90),
                },
            ),
            EphemeralState::Admitted,
        );
        state(
            send(&mut tx, owner, 3, 10, submit(PROJECT, id(2), spec(100))),
            EphemeralState::Waiting,
        );

        let [org, child] = EphemeralScope::for_project(PROJECT);
        let mut policy = EphemeralPolicy::default();
        policy.waiting.resources = cpu(50);
        policy.held.resources = cpu(50);
        let (actor, reduction) = if ceiling {
            (
                operator,
                Mutation::SetEphemeralCeiling {
                    organisation_id: PROJECT.organisation_id,
                    policy,
                },
            )
        } else {
            (owner, Mutation::SetEphemeralPolicy { scope: org, policy })
        };
        assert_eq!(
            send(&mut tx, actor, 4, 10, reduction),
            Applied::EphemeralPolicyChanged {
                waiting: 1,
                held: 1
            }
        );
        assert!(choose(&tx, 10).is_none());
        let before = [org, child].map(|scope| ephemeral::usage(&tx, scope).unwrap());
        assert_eq!(
            state(
                send(&mut tx, owner, 5, 10, submit(PROJECT, id(3), spec(20))),
                EphemeralState::Refused
            )
            .refusal,
            Some(ErrorCode::EphemeralQuota)
        );
        assert_eq!(
            send(
                &mut tx,
                owner,
                6,
                10,
                Mutation::RenewEphemeral {
                    project: PROJECT,
                    request_id: id(1),
                    deadline: 150,
                },
            ),
            Applied::Rejected(ErrorCode::EphemeralPolicyDenied)
        );
        assert_eq!(
            [org, child].map(|scope| ephemeral::usage(&tx, scope).unwrap()),
            before
        );
        tick(&mut tx, 10, 1, 10);
        assert!(matches!(
            read_ephemeral(&tx, owner, PROJECT, id(2)),
            Ok(View::Resource(Resource::Ephemeral(value)))
                if value.state == EphemeralState::Refused
                    && value.refusal == Some(ErrorCode::EphemeralPolicyDenied)
        ));
        assert!(matches!(
            read_ephemeral(&tx, owner, PROJECT, id(1)),
            Ok(View::Resource(Resource::Ephemeral(value)))
                if value.state == EphemeralState::Admitted && value.lease.unwrap().deadline == 110
        ));
        for scope in [org, child] {
            let usage = ephemeral::usage(&tx, scope).unwrap();
            assert_eq!(usage.waiting.count, 0);
            assert_eq!(usage.held.count, 1);
        }
    }
}

struct AdmissionReads<'a> {
    inner: &'a MemoryTransaction,
    requests: std::cell::Cell<usize>,
    shapes: std::cell::Cell<usize>,
}

impl Reader for AdmissionReads<'_> {
    fn get(&self, key: &RecordKey) -> StorageResult<Option<Record>> {
        self.inner.get(key)
    }

    fn objects(
        &self,
        collection: Collection,
        after: Option<Uuid>,
        limit: usize,
    ) -> StorageResult<Vec<(Object, Record)>> {
        let rows = self.inner.objects(collection, after, limit)?;
        let counter = match collection {
            Collection::EphemeralShapes { .. } => &self.shapes,
            Collection::EphemeralShapeQueue { .. } | Collection::EphemeralPriority { .. } => {
                &self.requests
            }
            _ => return Ok(rows),
        };
        counter.set(counter.get() + rows.len());
        Ok(rows)
    }

    fn change_bounds(&self) -> StorageResult<(Cursor, Cursor)> {
        self.inner.change_bounds()
    }

    fn change_rows(&self, after: Cursor, limit: usize) -> StorageResult<Vec<ChangeRecord>> {
        self.inner.change_rows(after, limit)
    }
}

fn seed_fit_index(tx: &mut MemoryTransaction, value: &EphemeralRequest) {
    let mut plan = Plan::new(Applied::Empty);
    ephemeral::index_shape(&mut plan, tx, value, true)
        .map_err(projection_failure)
        .unwrap();
    for (key, row) in plan.writes {
        tx.put(key, row).unwrap();
    }
}

#[test]
fn clock_backfills_pre_index_waiting_rows_without_changing_admission() {
    let (mut tx, _, owner, _) = world();
    let waiting = state(
        send(&mut tx, owner, 1, 10, submit(PROJECT, id(1), spec(950))),
        EphemeralState::Waiting,
    );
    let indexed = choose(&tx, 10);
    let mut plan = Plan::new(Applied::Empty);
    ephemeral::index_shape(&mut plan, &tx, &waiting, false)
        .map_err(projection_failure)
        .unwrap();
    for (key, row) in plan.writes {
        tx.put(key, row).unwrap();
    }
    let count = RecordKey::EphemeralShapeCount(PROJECT);
    assert_eq!(tx.get(&count).unwrap(), None);
    assert_eq!(choose(&tx, 10), indexed);
    tick(&mut tx, 10, 1, 9_000);
    assert_eq!(
        tx.get(&count).unwrap(),
        Some(Record::EphemeralShapeCount(1))
    );
    assert_eq!(choose(&tx, 11), indexed);
}

#[test]
fn ephemeral_admission_skips_whole_nonfitting_shapes() {
    for waiting in [1_000u32, 10_000, 100_000] {
        let (mut tx, _, owner, account) = world();
        let other = project(99, 1);
        let running = project(100, 1);
        for scope in [other, running] {
            put_tenant(
                &mut tx,
                scope,
                &[(account, OrganisationRole::Owner, ProjectRole::Owner)],
            );
        }
        state(
            send(&mut tx, owner, 1, 10, submit(running, id(1), spec(950))),
            EphemeralState::Waiting,
        );
        let expected = choose(&tx, 10).unwrap();
        send(
            &mut tx,
            CONTROL_ACTOR,
            2,
            10,
            Mutation::AdmitEphemeral {
                expected,
                lease_id: id(100),
            },
        );
        let mut parked = state(
            send(&mut tx, owner, 3, 10, submit(PROJECT, id(2), spec(950))),
            EphemeralState::Waiting,
        );
        state(
            send(&mut tx, owner, 4, 10, submit(other, id(3), spec(50))),
            EphemeralState::Waiting,
        );
        for sequence in 3..=u64::from(waiting) + 1 {
            parked.sequence = sequence;
            parked.id = id(u128::from(sequence) + 100);
            seed_fit_index(&mut tx, &parked);
            tx.put(
                ephemeral::priority_key(PROJECT, 1, sequence),
                Record::Resource(Resource::Ephemeral(Box::new(parked.clone()))),
            )
            .unwrap();
        }
        let mut queue = ephemeral::queue(&tx).unwrap();
        queue.waiting = u64::from(waiting) + 1;
        queue.sequence = u64::from(waiting) + 2;
        tx.put(RecordKey::EphemeralQueue, Record::EphemeralQueue(queue))
            .unwrap();
        for scope in EphemeralScope::for_project(PROJECT) {
            let mut usage = ephemeral::usage(&tx, scope).unwrap();
            usage.waiting.count = waiting;
            usage.waiting.resources = cpu(u64::from(waiting) * 950);
            tx.put(
                RecordKey::EphemeralUsage(scope),
                Record::EphemeralUsage(usage),
            )
            .unwrap();
        }
        let reader = AdmissionReads {
            inner: &tx,
            requests: std::cell::Cell::new(0),
            shapes: std::cell::Cell::new(0),
        };
        let start = std::time::Instant::now();
        let next = choose(&reader, 10).unwrap();
        let planning = start.elapsed();
        assert_eq!(next.project, other);
        assert_eq!(reader.shapes.get(), 2);
        assert_eq!(reader.requests.get(), 1);
        let start = std::time::Instant::now();
        let applied = send(
            &mut tx,
            CONTROL_ACTOR,
            5,
            10,
            Mutation::AdmitEphemeral {
                expected: next,
                lease_id: id(101),
            },
        );
        let applying = start.elapsed();
        state(applied, EphemeralState::Admitted);
        eprintln!("{waiting} blocked: {planning:?} plan, {applying:?} apply with replay");
    }
}

#[test]
fn lease_verifier_requires_live_parents_node_and_notice() {
    let (mut tx, _, owner, _) = world();
    let scope = LeaseScope {
        project: PROJECT,
        request_id: id(601),
        lease_id: id(701),
    };
    let verifier = verifier(60);
    for actor in [CONTROL, HOST] {
        let mut node = fixture_node(&tx, actor);
        node.cluster.identity.enrolment_public_key = Some("fixture".into());
        put_node(&mut tx, node);
    }
    let proof = |scope, node, verifier| QueryKind::BulkLease {
        control: CONTROL,
        target: LeaseTarget { scope, node },
        verifier,
    };
    let bulk = |tx: &MemoryTransaction, kind| read_as(tx, Actor::Internal, kind);
    let public = |tx: &MemoryTransaction, scope, verifier| {
        read_as(
            tx,
            Actor::Internal,
            QueryKind::LeaseTarget { scope, verifier },
        )
    };
    let refused = |tx: &MemoryTransaction, scope, node, verifier, reason| {
        assert_eq!(
            bulk(tx, proof(scope, node, verifier)),
            Ok(View::BulkLease(Err(reason)))
        );
    };
    send(
        &mut tx,
        owner,
        1,
        10,
        submit(
            PROJECT,
            scope.request_id,
            EphemeralSpec {
                preemptible: true,
                ..spec(950)
            },
        ),
    );
    let expected = choose(&tx, 10).unwrap();
    send(
        &mut tx,
        CONTROL_ACTOR,
        2,
        10,
        Mutation::AdmitEphemeral {
            expected,
            lease_id: scope.lease_id,
        },
    );
    send(
        &mut tx,
        HOST_ACTOR,
        3,
        10,
        Mutation::ReadyEphemeral {
            project: PROJECT,
            request_id: scope.request_id,
            lease_id: scope.lease_id,
        },
    );
    let issue = command(
        owner,
        4,
        None,
        Mutation::IssueLeaseKey {
            scope,
            previous: None,
            verifier,
        },
    );
    assert_eq!(run(&mut tx, issue.clone()), Applied::Empty);
    let mut conflicting = issue;
    conflicting.operation.as_mut().unwrap().fingerprint = Fingerprint::of(b"different intent");
    assert_eq!(
        run(&mut tx, conflicting),
        Applied::Rejected(ErrorCode::OperationConflict)
    );
    use BulkLeaseRefusal::*;
    let good_proof = proof(scope, HOST, verifier);
    assert_eq!(bulk(&tx, good_proof.clone()), Ok(View::BulkLease(Ok(110))));
    assert_eq!(read_as(&tx, owner, good_proof), Err(ErrorCode::NotFound));
    let other_tenant = LeaseScope {
        project: ProjectScope {
            organisation_id: id(603),
            ..scope.project
        },
        ..scope
    };
    let other_execution = LeaseScope {
        lease_id: id(704),
        ..scope
    };
    for (wrong, reason) in [
        (other_tenant, WrongTenant),
        (other_execution, WrongExecution),
    ] {
        refused(&tx, wrong, HOST, verifier, reason);
        assert_eq!(public(&tx, wrong, verifier), Err(ErrorCode::NotFound));
    }
    let wrong_verifier = super::verifier(61);
    refused(&tx, scope, HOST, wrong_verifier, Revoked);
    assert_eq!(public(&tx, scope, wrong_verifier), Err(ErrorCode::NotFound));
    let mut revoked = tx.clone();
    let mut control = fixture_node(&revoked, CONTROL);
    control.cluster.roles.control = false;
    put_node(&mut revoked, control);
    refused(&revoked, scope, HOST, verifier, ControlAuthorityRevoked);
    let mut fenced_control = tx.clone();
    let mut control = fixture_node(&fenced_control, CONTROL);
    control.cluster.placement.fenced = true;
    put_node(&mut fenced_control, control);
    refused(
        &fenced_control,
        scope,
        HOST,
        verifier,
        ControlAuthorityRevoked,
    );

    refused(&tx, scope, CONTROL, verifier, WrongExecution);
    refused(
        &tx,
        scope,
        NodeActor {
            incarnation: HOST.incarnation + 1,
            ..HOST
        },
        verifier,
        StaleIncarnation,
    );

    let key = RecordKey::Subject(Subject::Object(obj(
        Collection::Ephemeral {
            project: scope.project,
        },
        scope.request_id,
    )));
    let Some(Record::Resource(Resource::Ephemeral(request))) = tx.get(&key).unwrap() else {
        panic!("expected request fixture");
    };
    let lease = request.lease.unwrap();
    for (state, lease, reason) in [
        (
            EphemeralState::Ready,
            EphemeralLease {
                fenced: true,
                ..lease
            },
            Fenced,
        ),
        (
            EphemeralState::Ready,
            EphemeralLease {
                ended_as: Some(EphemeralState::Released),
                ..lease
            },
            Revoked,
        ),
        (EphemeralState::Released, lease, Revoked),
        (EphemeralState::Admitted, lease, TargetUnavailable),
    ] {
        let mut copy = tx.clone();
        let mut request = request.clone();
        request.state = state;
        request.lease = Some(lease);
        copy.put(key.clone(), Record::Resource(Resource::Ephemeral(request)))
            .unwrap();
        refused(&copy, scope, HOST, verifier, reason);
    }
    let project = project_object(PROJECT);
    let delete = |seq, tx: &MemoryTransaction| {
        command(
            owner,
            seq,
            Some(required(tx, project).ok().unwrap().version()),
            Mutation::Delete { object: project },
        )
    };
    let blocked = delete(90, &tx);
    // Evaluate the parent check without advancing beyond this live lease.
    let blocked = CommandV2 { at: 10, ..blocked };
    assert_eq!(
        run(&mut tx, blocked),
        Applied::Rejected(ErrorCode::ParentNotEmpty)
    );
    let read = |tx: &MemoryTransaction| {
        read_as(
            tx,
            Actor::Internal,
            QueryKind::LeaseTarget { scope, verifier },
        )
    };
    assert_eq!(
        read(&tx),
        Ok(View::LeaseTarget(LeaseTarget { scope, node: HOST }))
    );
    for changed in [0, 1, 2] {
        let mut copy = tx.clone();
        let mut node = fixture_node(&copy, HOST);
        match changed {
            0 => node.cluster.placement.fenced = true,
            1 => node.cluster.state = NodeState::Removed,
            _ => node.cluster.incarnation += 1,
        }
        put_node(&mut copy, node);
        assert_eq!(read(&copy), Err(ErrorCode::NotFound), "node case {changed}");
        let reason = [Fenced, Revoked, StaleIncarnation][changed];
        refused(&copy, scope, HOST, verifier, reason);
    }
    for deleted in [
        obj(Collection::Organisations, PROJECT.organisation_id),
        project_object(PROJECT),
    ] {
        let mut copy = tx.clone();
        copy.put(
            RecordKey::Subject(Subject::Object(deleted)),
            Record::Tombstone,
        )
        .unwrap();
        assert_eq!(read(&copy), Err(ErrorCode::NotFound), "parent cascade");
    }
    let mut disabled = tx.clone();
    let mut org = organisation(&disabled, PROJECT.organisation_id)
        .unwrap()
        .unwrap();
    org.state = OrganisationState::Disabled;
    disabled
        .put(
            RecordKey::Subject(Subject::Object(obj(Collection::Organisations, org.id))),
            Record::Resource(Resource::Organisation(org)),
        )
        .unwrap();
    assert_eq!(read(&disabled), Err(ErrorCode::NotFound));

    let waiting = id(602);
    send(
        &mut tx,
        owner,
        5,
        11,
        submit(
            PROJECT,
            waiting,
            EphemeralSpec {
                priority: 7,
                ..spec(100)
            },
        ),
    );
    let Applied::EphemeralNotices(notices) = send(
        &mut tx,
        CONTROL_ACTOR,
        6,
        12,
        Mutation::NoticeEphemeralPreemption {
            trigger: EphemeralPreemption::HigherPriority {
                project: PROJECT,
                request_id: waiting,
            },
        },
    ) else {
        panic!("no notice")
    };
    let deadline = notices[0].deadline;
    assert_eq!(
        bulk(&tx, proof(scope, HOST, verifier)),
        Ok(View::BulkLease(Ok(deadline)))
    );
    advance_fixture_clock(&mut tx, deadline).unwrap();
    refused(&tx, scope, HOST, verifier, Expired);
    assert_eq!(
        read(&tx),
        Err(ErrorCode::NotFound),
        "notice elapsed without a finish"
    );
    send(
        &mut tx,
        owner,
        7,
        deadline,
        Mutation::CancelEphemeral {
            project: PROJECT,
            request_id: waiting,
        },
    );
    assert_eq!(
        read(&tx),
        Err(ErrorCode::NotFound),
        "withdrawal must not resurrect access"
    );
    assert!(
        matches!(read_ephemeral(&tx, owner, PROJECT, scope.request_id),
        Ok(View::Resource(Resource::Ephemeral(request))) if request.state == EphemeralState::Preempted)
    );
    send(
        &mut tx,
        HOST_ACTOR,
        8,
        deadline,
        Mutation::DestroyEphemeral {
            project: PROJECT,
            request_id: scope.request_id,
            lease_id: scope.lease_id,
        },
    );
    let delete = delete(91, &tx);
    assert_eq!(run(&mut tx, delete), Applied::Empty);
    assert!(object_resource(&tx, project).unwrap().is_none());
    assert_eq!(read(&tx), Err(ErrorCode::NotFound));
}

#[test]
fn lease_claim_ordering_and_stale_preconditions() {
    for retry_first in [false, true] {
        let (mut tx, _, owner, _) = world();
        let scope = LeaseScope {
            project: PROJECT,
            request_id: id(602),
            lease_id: id(702),
        };
        send(
            &mut tx,
            owner,
            1,
            10,
            submit(PROJECT, scope.request_id, spec(950)),
        );
        let expected = choose(&tx, 10).unwrap();
        send(
            &mut tx,
            CONTROL_ACTOR,
            2,
            10,
            Mutation::AdmitEphemeral {
                expected,
                lease_id: scope.lease_id,
            },
        );
        send(
            &mut tx,
            HOST_ACTOR,
            3,
            10,
            Mutation::ReadyEphemeral {
                project: scope.project,
                request_id: scope.request_id,
                lease_id: scope.lease_id,
            },
        );
        let claim = |previous, verifier| {
            command(
                owner,
                4,
                None,
                Mutation::IssueLeaseKey {
                    scope,
                    previous,
                    verifier,
                },
            )
        };
        let observed = |tx: &MemoryTransaction| {
            read_as(tx, owner, QueryKind::LeaseKeyPrevious { scope }).unwrap()
        };
        let check_key = |tx: &MemoryTransaction, verifier| {
            read_as(
                tx,
                Actor::Internal,
                QueryKind::LeaseTarget { scope, verifier },
            )
        };
        assert_eq!(observed(&tx), View::LeaseKeyPrevious(None));
        assert_eq!(
            read_as(&tx, Actor::Internal, QueryKind::LeaseKeyPrevious { scope }),
            Err(ErrorCode::NotFound),
        );

        let original = verifier(60);
        let retry = verifier(61);
        let raced = Applied::Rejected(ErrorCode::LeaseKeyClaimRaced);
        // A stale precondition before issuance must leave the ID available.
        assert_eq!(
            run(
                &mut tx,
                claim(Some(Fingerprint::of(original.as_bytes())), original)
            ),
            raced,
        );
        assert_eq!(observed(&tx), View::LeaseKeyPrevious(None));

        let (winner, stale) = if retry_first {
            (retry, original)
        } else {
            (original, retry)
        };
        assert_eq!(run(&mut tx, claim(None, winner)), Applied::Empty);
        let current = Fingerprint::of(winner.as_bytes());
        assert_eq!(run(&mut tx, claim(None, stale)), raced);
        assert_eq!(observed(&tx), View::LeaseKeyPrevious(Some(current)));
        assert_eq!(
            check_key(&tx, winner),
            Ok(View::LeaseTarget(LeaseTarget { scope, node: HOST }))
        );
        assert_eq!(check_key(&tx, stale), Err(ErrorCode::NotFound));

        assert_eq!(
            run(&mut tx, claim(Some(current), stale)),
            Applied::Rejected(ErrorCode::LeaseKeyAlreadyIssued),
        );
        assert_eq!(observed(&tx), View::LeaseKeyPrevious(Some(current)));
        assert_eq!(
            check_key(&tx, winner),
            Ok(View::LeaseTarget(LeaseTarget { scope, node: HOST }))
        );
        assert_eq!(check_key(&tx, stale), Err(ErrorCode::NotFound));
    }
}
