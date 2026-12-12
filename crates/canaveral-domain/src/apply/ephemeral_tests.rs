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

/// Fills the node: only a preemptible environment may occupy the failover reserve.
fn blocker() -> EphemeralSpec {
    EphemeralSpec {
        preemptible: true,
        ..spec(950)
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
        volume_bytes: 0,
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

/// In a test command, stands for the generation the named request has when
/// the command is sent. Generations start at 1, so no request has this one.
const LIVE: u64 = 0;

fn generation_of(tx: &impl Reader, project: ProjectScope, request_id: Uuid) -> Option<u64> {
    match tx
        .get(&RecordKey::Subject(Subject::Object(obj(
            Collection::Ephemeral { project },
            request_id,
        ))))
        .unwrap()
    {
        Some(Record::Resource(Resource::Ephemeral(value))) => Some(value.generation),
        _ => None,
    }
}

/// In a test command, stands for the hold that is current when the command
/// is sent: the notice's hold for a finish, the node's hold for a cancel.
const LIVE_HOLD: Uuid = Uuid::nil();

fn recorded_hold_id(tx: &impl Reader, node: Uuid) -> Option<Uuid> {
    match tx.get(&RecordKey::EphemeralHold(node)).unwrap() {
        Some(Record::EphemeralHold(hold)) => Some(hold.id()),
        _ => None,
    }
}

/// The notices a preemption command returned. Each must name the hold the
/// command returned, and comes back with that ID replaced by [`LIVE_HOLD`]
/// so a test can compare it.
fn notices(outcome: Applied) -> Vec<EphemeralNotice> {
    match outcome {
        Applied::EphemeralHold(None) => Vec::new(),
        Applied::EphemeralHold(Some(grant)) => grant
            .notices
            .into_iter()
            .map(|mut notice| {
                assert_eq!(notice.hold_id, grant.hold_id);
                assert_eq!(notice.node.node_id, grant.node_id);
                notice.hold_id = LIVE_HOLD;
                notice
            })
            .collect(),
        other => panic!("preemption refused: {other:?}"),
    }
}

/// The hold a preemption command took or found.
fn grant(outcome: Applied) -> EphemeralHoldGrant {
    match outcome {
        Applied::EphemeralHold(Some(grant)) => grant,
        other => panic!("no hold: {other:?}"),
    }
}

fn bind_live(tx: &impl Reader, mutation: &mut Mutation) {
    match mutation {
        Mutation::CancelEphemeralPreemption { node, hold_id, .. } if *hold_id == LIVE_HOLD => {
            *hold_id = recorded_hold_id(tx, node.node_id).unwrap_or(LIVE_HOLD);
        }
        Mutation::FinishEphemeralPreemption {
            project,
            request_id,
            hold_id,
            ..
        } if *hold_id == LIVE_HOLD => {
            let key = RecordKey::Subject(Subject::Object(obj(
                Collection::Ephemeral { project: *project },
                *request_id,
            )));
            *hold_id = match tx.get(&key).unwrap() {
                Some(Record::Resource(Resource::Ephemeral(value))) => {
                    value.lease.and_then(|lease| lease.notice_hold)
                }
                _ => None,
            }
            .unwrap_or(LIVE_HOLD);
        }
        _ => {}
    }
    let (project, request_id, generation) = match mutation {
        Mutation::CancelEphemeral {
            project,
            request_id,
            generation,
        }
        | Mutation::ReleaseEphemeral {
            project,
            request_id,
            generation,
        }
        | Mutation::ExpireEphemeral {
            project,
            request_id,
            generation,
        }
        | Mutation::RenewEphemeral {
            project,
            request_id,
            generation,
            ..
        }
        | Mutation::ReadyEphemeral {
            project,
            request_id,
            generation,
            ..
        }
        | Mutation::FinishEphemeralPreemption {
            project,
            request_id,
            generation,
            ..
        }
        | Mutation::FailEphemeral {
            project,
            request_id,
            generation,
            ..
        }
        | Mutation::DestroyEphemeral {
            project,
            request_id,
            generation,
            ..
        }
        | Mutation::NoticeEphemeralPreemption {
            trigger:
                EphemeralPreemption::HigherPriority {
                    project,
                    request_id,
                    generation,
                },
        }
        | Mutation::IssueLeaseKey {
            scope:
                LeaseScope {
                    project,
                    request_id,
                    ..
                },
            generation,
            ..
        } => (*project, *request_id, generation),
        _ => return,
    };
    if *generation == LIVE {
        *generation = generation_of(tx, project, request_id).unwrap_or(LIVE);
    }
}

fn send(
    tx: &mut MemoryTransaction,
    actor: Actor,
    op: u64,
    at: Timestamp,
    mutation: Mutation,
) -> Applied {
    let mut bound = mutation.clone();
    bind_live(tx, &mut bound);
    let result = send_raw(tx, actor, op, at, mutation);
    expand(tx, &bound, result)
}

/// Sends a command twice and returns its reply as applied.
fn send_raw(
    tx: &mut MemoryTransaction,
    actor: Actor,
    op: u64,
    at: Timestamp,
    mut mutation: Mutation,
) -> Applied {
    bind_live(tx, &mut mutation);
    let mut command = command(actor, op, None, mutation);
    command.at = at;
    command.operation.as_mut().unwrap().fingerprint =
        Fingerprint::of(&serde_json::to_vec(&command.mutation).unwrap());
    let result = run(tx, command.clone());
    assert_eq!(run(tx, command), result, "receipt {op}");
    result
}

/// A destroy or failure replies with a fixed-size outcome. Expand it to the
/// stored request, at exactly the recorded version, so a test can read the
/// state it produced.
fn expand(tx: &MemoryTransaction, mutation: &Mutation, result: Applied) -> Applied {
    match (mutation, &result) {
        (
            Mutation::DestroyEphemeral {
                project,
                request_id,
                ..
            }
            | Mutation::FailEphemeral {
                project,
                request_id,
                ..
            },
            Applied::Recorded { version },
        ) => {
            let Ok(Resource::Ephemeral(value)) = required(
                tx,
                obj(Collection::Ephemeral { project: *project }, *request_id),
            ) else {
                panic!("destroyed request {request_id} is not readable");
            };
            assert_eq!(value.version, *version, "recorded version");
            Applied::Resource(Resource::Ephemeral(value))
        }
        _ => result,
    }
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
    let lease = admitted.lease.unwrap();
    assert_eq!(lease.deadline, 122);
    assert_eq!(lease.max_deadline, 86_422);
    let ready = Mutation::ReadyEphemeral {
        project: PROJECT,
        request_id,
        generation: LIVE,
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
        generation: LIVE,
    };
    assert_eq!(
        send(&mut tx, CONTROL_ACTOR, 8, 15, expiry.clone()),
        Applied::Rejected(ErrorCode::EphemeralTransition)
    );
    let renew = |deadline| Mutation::RenewEphemeral {
        project: PROJECT,
        request_id,
        generation: LIVE,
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
            send(&mut tx, owner, 11, 16, renew(130)),
            EphemeralState::Ready
        )
        .lease
        .unwrap()
        .deadline,
        130
    );
    assert_eq!(
        send(&mut tx, CONTROL_ACTOR, 12, 129, expiry.clone()),
        Applied::Rejected(ErrorCode::EphemeralTransition)
    );
    state(
        send(&mut tx, CONTROL_ACTOR, 13, 130, expiry),
        EphemeralState::Expired,
    );
    assert_eq!(
        send(&mut tx, owner, 14, 110, renew(130)),
        Applied::Rejected(ErrorCode::EphemeralTransition)
    );
    let destroy = Mutation::DestroyEphemeral {
        project: PROJECT,
        request_id,
        generation: LIVE,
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
        send(&mut tx, HOST_ACTOR, 15, 131, destroy.clone()),
        EphemeralState::Destroyed,
    );
    assert_eq!(
        send(&mut tx, HOST_ACTOR, 16, 132, destroy),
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
                generation: LIVE,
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
                generation: LIVE,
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
                generation: LIVE,
            }
        };
        let victim = if failover { 3 } else { 1 };
        let victim_lease = id(10 + victim);
        let taken = send(
            &mut tx,
            CONTROL_ACTOR,
            21,
            16,
            Mutation::NoticeEphemeralPreemption {
                trigger: trigger.clone(),
            },
        );
        assert_eq!(
            notices(taken.clone()),
            vec![EphemeralNotice {
                project: PROJECT,
                request_id: id(victim),
                generation: generation_of(&tx, PROJECT, id(victim)).unwrap(),
                lease_id: victim_lease,
                node: HOST,
                hold_id: LIVE_HOLD,
                deadline: 41
            }]
        );
        // A retry under a new operation ID finds the same hold and notices
        // and takes nothing more.
        let before = tx.domain_rows();
        assert_eq!(
            send(
                &mut tx,
                CONTROL_ACTOR,
                22,
                17,
                Mutation::NoticeEphemeralPreemption { trigger }
            ),
            taken
        );
        assert!(tx.domain_rows() == before);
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
                        workload_id: id(900),
                        hold_id: LIVE_HOLD,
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
            generation: LIVE,
            lease_id: victim_lease,
            hold_id: LIVE_HOLD,
        };
        assert_eq!(
            send(&mut tx, CONTROL_ACTOR, 23, 40, finish.clone()),
            Applied::Rejected(ErrorCode::EphemeralTransition)
        );
        state(
            send(&mut tx, CONTROL_ACTOR, 24, 41, finish),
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
                    generation: LIVE,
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
                    generation: LIVE,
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
            Applied::Recorded { .. }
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
                    generation: LIVE,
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
                generation: LIVE,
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
                generation: LIVE,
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
                            generation: LIVE,
                        },
                    ),
                    8 => (
                        owner,
                        Mutation::ReleaseEphemeral {
                            project,
                            request_id,
                            generation: LIVE,
                        },
                    ),
                    9 => (
                        CONTROL_ACTOR,
                        Mutation::ExpireEphemeral {
                            project,
                            request_id,
                            generation: LIVE,
                        },
                    ),
                    10 => (
                        host,
                        Mutation::DestroyEphemeral {
                            project,
                            request_id,
                            generation: LIVE,
                            lease_id,
                        },
                    ),
                    11 => (
                        owner,
                        Mutation::RenewEphemeral {
                            project,
                            request_id,
                            generation: LIVE,
                            deadline: at + rng.next(20),
                        },
                    ),
                    13 => (
                        host,
                        Mutation::ReadyEphemeral {
                            project,
                            request_id,
                            generation: LIVE,
                            lease_id,
                        },
                    ),
                    14 => (
                        host,
                        Mutation::FailEphemeral {
                            project,
                            request_id,
                            generation: LIVE,
                            lease_id,
                        },
                    ),
                    15 => (
                        CONTROL_ACTOR,
                        Mutation::FinishEphemeralPreemption {
                            project,
                            request_id,
                            generation: LIVE,
                            lease_id,
                            hold_id: LIVE_HOLD,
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
                                generation: LIVE,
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
                assert!(lease.deadline <= lease.admitted_at + 28);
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
        send(&mut tx, owner, 1, 10, submit(PROJECT, id(1), blocker())),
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
    // and measure only planning, admission and capacity return. The first
    // run repeats one shape in every project; the second gives each of a
    // project's 100 requests its own fit group (25 sizes by 4 priorities),
    // so each admission checks up to 100 groups in the project it serves.
    for distinct in [false, true] {
        measure_admission_at_scale(distinct);
    }
}

fn measure_admission_at_scale(distinct: bool) {
    skip_ephemeral_invariants();
    let (mut tx, _, _, _) = world();
    let size = 100_000u64;
    // Request `index` belongs to project `index % 1,000`, as its `k`th.
    let shape = |index: u64| {
        let k = index / 1_000;
        if distinct {
            (100 + k % 25, (k / 25) as u8)
        } else {
            (100, 1)
        }
    };
    tx.put(
        RecordKey::EphemeralQueue,
        Record::EphemeralQueue(ephemeral::Queue {
            sequence: size,
            waiting: size,
            ..Default::default()
        }),
    )
    .unwrap();
    let mut totals = BTreeMap::<EphemeralScope, EphemeralCapacity>::new();
    for index in 0..size {
        let child = u128::from(index % 1000);
        let scope = project(child / 10 + 1, child + 10_000);
        for level in EphemeralScope::for_project(scope) {
            let total = totals.entry(level).or_default();
            *total = total.add(cpu(shape(index).0));
        }
    }
    for index in 0..1_000u64 {
        let project = project(u128::from(index / 10 + 1), u128::from(index + 10_000));
        put_tenant(&mut tx, project, &[]);
        for scope in EphemeralScope::for_project(project) {
            if matches!(scope, EphemeralScope::Organisation { .. }) && index % 10 != 0 {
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
                    waiting: totals[&scope],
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
        let (size, priority) = shape(index);
        let resource = Resource::Ephemeral(Box::new(EphemeralRequest {
            project: scope,
            id: request_id,
            spec: EphemeralSpec {
                priority,
                ..spec(size)
            },
            created_at: 10,
            generation: index / 1_000 + 1,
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
            ephemeral::priority_key(scope, priority, index),
            Record::Resource(resource.clone()),
        )
        .unwrap();
        let Resource::Ephemeral(value) = resource else {
            unreachable!()
        };
        seed_fit_index(&mut tx, &value);
    }
    if distinct {
        assert_eq!(
            ephemeral::shape_count(&tx, project(1, 10_000)).unwrap(),
            100
        );
    }
    let started = std::time::Instant::now();
    let first = admit_and_confirm_failure(&mut tx, 1);
    let single = started.elapsed();
    // The first project in rank order serves its oldest request of the
    // highest priority.
    assert_eq!(first.project, project(1, 10_000));
    assert_eq!(
        first.request_id,
        id(if distinct { 75 * 1_000 + 1 } else { 1 })
    );
    // Distinct shapes make each admission walk up to 100 fit groups, so that
    // run drains half as many under the same bound.
    let turns = if distinct { 5_000 } else { 10_000 };
    let drain = std::time::Instant::now();
    for turn in 1..=turns {
        admit_and_confirm_failure(&mut tx, 1 + turn * 2);
    }
    let elapsed = drain.elapsed();
    let shapes = if distinct { "distinct" } else { "repeated" };
    eprintln!(
        "100,000 waiting across 1,000 projects, {shapes} shapes: {single:?} single, {elapsed:?} for {turns}"
    );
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
                generation: LIVE,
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
fn queue_deadline_covers_two_pre_issuance_ticks() {
    let (mut tx, _, owner, _) = world();
    let issue = |request_id, seconds| Mutation::RelativeTime {
        seconds,
        mutation: Box::new(submit(PROJECT, request_id, spec(100))),
    };
    let requested = id(27);
    let defaulted = id(28);
    let deadline = |value| {
        let Applied::Timed {
            outcome,
            expires_at,
        } = value
        else {
            panic!("missing queue lifetime");
        };
        assert_eq!(
            state(*outcome, EphemeralState::Waiting).spec.queue_deadline,
            expires_at
        );
        expires_at
    };
    assert_eq!(
        deadline(send(&mut tx, owner, 1, 10, issue(requested, Some(3)))),
        23
    );
    assert_eq!(
        deadline(send(&mut tx, owner, 2, 10, issue(defaulted, None))),
        86_420
    );
    assert_eq!(
        deadline(send(&mut tx, owner, 3, 10, issue(defaulted, None))),
        86_420
    );

    // Charge both out-of-date intervals before counting physical time.
    tick(&mut tx, 10, 5, 1);
    tick(&mut tx, 15, 5, 1);
    tick(&mut tx, 20, 2, 1);
    let view = || read_ephemeral(&tx, owner, PROJECT, requested);
    assert!(
        matches!(view(), Ok(View::Resource(Resource::Ephemeral(value))) if value.state == EphemeralState::Waiting)
    );
    tick(&mut tx, 22, 1, 1);
    assert_eq!(choose(&tx, 23).unwrap().request_id, defaulted);
    // Finish the bounded sweep at the same still-committed time.
    ephemeral::maintain(&mut tx, 23).unwrap();

    assert!(
        matches!(read_ephemeral(&tx, owner, PROJECT, requested), Ok(View::Resource(Resource::Ephemeral(value))) if value.state == EphemeralState::DeadlinePassed)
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
            generation: generation_of(&tx, PROJECT, id(17)).unwrap(),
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
        120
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
    // The first two ticks charge intervals accrued before issuance.
    // Another 99 seconds must still leave the lease live.
    for step in 0..21 {
        tick(
            &mut tx,
            10 + step * 5,
            5,
            if step < 3 { 1_000_000 } else { 1 },
        );
    }
    tick(&mut tx, 115, 4, 1);
    let mut premature = command(
        CONTROL_ACTOR,
        43,
        None,
        Mutation::ExpireEphemeral {
            project: PROJECT,
            request_id: id(17),
            generation: generation_of(&tx, PROJECT, id(17)).unwrap(),
        },
    );
    premature.at = 1_000_000;
    assert_eq!(
        apply(&mut tx, Command::V2(premature)).unwrap(),
        Applied::Rejected(ErrorCode::EphemeralTransition).into()
    );
    tick(&mut tx, 119, 1, 1);
    state(
        send(
            &mut tx,
            CONTROL_ACTOR,
            44,
            120,
            Mutation::ExpireEphemeral {
                project: PROJECT,
                request_id: id(17),
                generation: LIVE,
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
                generation: generation_of(&tx, PROJECT, id(3)).unwrap(),
                lease_id: id(103),
                node: HOST,
                hold_id: LIVE_HOLD,
                deadline: 35,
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
            notices(send(
                &mut tx,
                CONTROL_ACTOR,
                n + 1,
                10,
                Mutation::NoticeEphemeralPreemption {
                    trigger: EphemeralPreemption::HigherPriority {
                        project: scope,
                        request_id,
                        generation: LIVE,
                    },
                }
            )),
            expected
        );
    }
    assert!(
        !ephemeral::placement_allowed(&tx, HOST.node_id, 10, id(99), &placement_request()).unwrap()
    );
    let mut overdue = tx.clone();
    ephemeral::maintain(&mut overdue, 79).unwrap();
    assert!(!ephemeral::placement_allowed(
        &overdue,
        HOST.node_id,
        79,
        id(99),
        &placement_request()
    )
    .unwrap());
    ephemeral::maintain(&mut overdue, 80).unwrap();
    assert!(
        ephemeral::placement_allowed(&overdue, HOST.node_id, 80, id(99), &placement_request())
            .unwrap()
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
                generation: LIVE,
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
                generation: LIVE,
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
            send(&mut tx, owner, 1, 10, submit(PROJECT, id(1), blocker())),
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
                    generation: LIVE,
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
            generation: sequence + 1,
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
    ephemeral::maintain(&mut tx, 86_419).unwrap();
    assert!(read_ephemeral(&tx, owner, PROJECT, id(2)).is_ok());
    ephemeral::maintain(&mut tx, 86_420).unwrap();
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
    for (seed, max_cpu) in (201..=208).map(|seed| (seed, 100u64)).chain([(fresh, 850)]) {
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
                        // Non-preemptible work stays within the ephemeral budget minus
                        // the failover reserve (1,000 - 150 millicores).
                        101 + rng.next(max_cpu - 100)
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
                    generation: LIVE,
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
                if value.state == EphemeralState::Admitted && value.lease.unwrap().deadline == 120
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
        send(&mut tx, owner, 1, 10, submit(PROJECT, id(1), blocker())),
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
            send(&mut tx, owner, 1, 10, submit(running, id(1), blocker())),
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
            send(&mut tx, owner, 3, 10, submit(PROJECT, id(2), blocker())),
            EphemeralState::Waiting,
        );
        state(
            send(&mut tx, owner, 4, 10, submit(other, id(3), spec(50))),
            EphemeralState::Waiting,
        );
        // The parked rows below are seeded without their waiting rows.
        skip_ephemeral_invariants();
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

/// A lifecycle command as it was first applied, with its recorded outcome.
struct Step {
    actor: Actor,
    op: u64,
    mutation: Mutation,
    outcome: Applied,
}

fn record_step(
    tx: &mut MemoryTransaction,
    steps: &mut Vec<Step>,
    actor: Actor,
    op: u64,
    at: Timestamp,
    mut mutation: Mutation,
) -> Applied {
    bind_live(tx, &mut mutation);
    let outcome = send_raw(tx, actor, op, at, mutation.clone());
    assert!(
        !matches!(outcome, Applied::Rejected(_)),
        "{op}: {outcome:?}"
    );
    steps.push(Step {
        actor,
        op,
        mutation: mutation.clone(),
        outcome: outcome.clone(),
    });
    expand(tx, &mutation, outcome)
}

/// The same command aimed at another request, in the given generation.
fn retarget(mutation: &Mutation, target: Uuid, target_generation: u64) -> Mutation {
    let mut mutation = mutation.clone();
    match &mut mutation {
        Mutation::CancelEphemeral {
            request_id,
            generation,
            ..
        }
        | Mutation::ReleaseEphemeral {
            request_id,
            generation,
            ..
        }
        | Mutation::ExpireEphemeral {
            request_id,
            generation,
            ..
        }
        | Mutation::RenewEphemeral {
            request_id,
            generation,
            ..
        }
        | Mutation::ReadyEphemeral {
            request_id,
            generation,
            ..
        }
        | Mutation::FinishEphemeralPreemption {
            request_id,
            generation,
            ..
        }
        | Mutation::FailEphemeral {
            request_id,
            generation,
            ..
        }
        | Mutation::DestroyEphemeral {
            request_id,
            generation,
            ..
        }
        | Mutation::NoticeEphemeralPreemption {
            trigger:
                EphemeralPreemption::HigherPriority {
                    request_id,
                    generation,
                    ..
                },
        } => {
            *request_id = target;
            *generation = target_generation;
        }
        Mutation::AdmitEphemeral { expected, .. } => {
            expected.request_id = target;
            expected.generation = target_generation;
        }
        other => panic!("not a lifecycle command: {other:?}"),
    }
    mutation
}

/// Forget every terminal record the project holds by filling its history
/// with 1,024 newer terminal records, as count-based retention would.
fn evict_history(tx: &mut MemoryTransaction, project: ProjectScope, at: Timestamp) {
    for n in 0..1_024u64 {
        let object = obj(
            Collection::Ephemeral { project },
            id(9_000_000 + u128::from(n)),
        );
        let subject = Subject::Object(object);
        let resource = Resource::Ephemeral(Box::new(EphemeralRequest {
            id: object.id,
            generation: 1_000_000 + n,
            project,
            spec: spec(2000),
            created_at: at,
            sequence: (1 << 40) + n,
            submitted_turn: 0,
            version: 1,
            state: EphemeralState::Refused,
            refusal: Some(ErrorCode::EphemeralUnsatisfiable),
            lease: None,
        }));
        put_resource(tx, subject, resource.clone());
        ephemeral::record_terminal(tx, subject, &Change::Upsert { resource }, at).unwrap();
    }
}

/// Applies a command under a fresh operation ID and asserts it changed no
/// domain state: it was refused, or it was a recorded no-op.
fn assert_inert(tx: &mut MemoryTransaction, step: &Step, op: u64, at: Timestamp, why: &str) {
    let before = tx.domain_rows();
    let outcome = send_raw(tx, step.actor, op, at, step.mutation.clone());
    assert!(
        matches!(outcome, Applied::Rejected(_) | Applied::EphemeralHold(_)),
        "{why}: step {} applied again as {outcome:?}",
        step.op
    );
    assert!(
        tx.domain_rows() == before,
        "{why}: step {} changed state",
        step.op
    );
}

fn assert_replays(tx: &mut MemoryTransaction, step: &Step, at: Timestamp, why: &str) {
    let before = tx.domain_rows();
    assert_eq!(
        send_raw(tx, step.actor, step.op, at, step.mutation.clone()),
        step.outcome,
        "{why}: step {} did not replay its receipt",
        step.op
    );
    assert!(
        tx.domain_rows() == before,
        "{why}: replay of step {} changed state",
        step.op
    );
}

#[test]
fn ephemeral_lifecycle_commands_bind_one_generation_and_replay_after_eviction() {
    let (mut tx, _, owner, _) = world();
    let mut steps = Vec::new();
    let mut leases = BTreeMap::new();
    let admit = |tx: &mut MemoryTransaction,
                 steps: &mut Vec<Step>,
                 leases: &mut BTreeMap<Uuid, Uuid>,
                 op: u64,
                 at: Timestamp| {
        let expected = choose(tx, at).unwrap();
        let lease_id = id(8_000 + u128::from(op));
        leases.insert(expected.request_id, lease_id);
        state(
            record_step(
                tx,
                steps,
                CONTROL_ACTOR,
                op,
                at,
                Mutation::AdmitEphemeral { expected, lease_id },
            ),
            EphemeralState::Admitted,
        );
        (expected.request_id, lease_id)
    };
    let lease_command =
        |kind: fn(ProjectScope, Uuid, u64, Uuid) -> Mutation, request_id: Uuid, lease_id: Uuid| {
            kind(PROJECT, request_id, LIVE, lease_id)
        };
    let ready = |project, request_id, generation, lease_id| Mutation::ReadyEphemeral {
        project,
        request_id,
        generation,
        lease_id,
    };
    let destroy = |project, request_id, generation, lease_id| Mutation::DestroyEphemeral {
        project,
        request_id,
        generation,
        lease_id,
    };
    let fail = |project, request_id, generation, lease_id| Mutation::FailEphemeral {
        project,
        request_id,
        generation,
        lease_id,
    };
    let finish = |project, request_id, generation, lease_id| Mutation::FinishEphemeralPreemption {
        project,
        request_id,
        generation,
        lease_id,
        hold_id: LIVE_HOLD,
    };

    // Release: admit, ready, renew, release, destroy.
    let released = id(7_001);
    send(&mut tx, owner, 1, 10, submit(PROJECT, released, spec(100)));
    let (_, lease) = admit(&mut tx, &mut steps, &mut leases, 2, 10);
    record_step(
        &mut tx,
        &mut steps,
        HOST_ACTOR,
        3,
        11,
        lease_command(ready, released, lease),
    );
    record_step(
        &mut tx,
        &mut steps,
        owner,
        4,
        12,
        Mutation::RenewEphemeral {
            project: PROJECT,
            request_id: released,
            generation: LIVE,
            deadline: 150,
        },
    );
    record_step(
        &mut tx,
        &mut steps,
        owner,
        5,
        13,
        Mutation::ReleaseEphemeral {
            project: PROJECT,
            request_id: released,
            generation: LIVE,
        },
    );
    record_step(
        &mut tx,
        &mut steps,
        HOST_ACTOR,
        6,
        14,
        lease_command(destroy, released, lease),
    );

    // Expiry at the lease deadline, then destruction.
    let expired = id(7_002);
    send(&mut tx, owner, 10, 20, submit(PROJECT, expired, spec(100)));
    let (_, lease) = admit(&mut tx, &mut steps, &mut leases, 11, 20);
    record_step(
        &mut tx,
        &mut steps,
        CONTROL_ACTOR,
        12,
        130,
        Mutation::ExpireEphemeral {
            project: PROJECT,
            request_id: expired,
            generation: LIVE,
        },
    );
    record_step(
        &mut tx,
        &mut steps,
        HOST_ACTOR,
        13,
        131,
        lease_command(destroy, expired, lease),
    );

    // A host reports a failed environment that is already gone.
    let failed = id(7_003);
    send(&mut tx, owner, 20, 140, submit(PROJECT, failed, spec(100)));
    let (_, lease) = admit(&mut tx, &mut steps, &mut leases, 21, 140);
    record_step(
        &mut tx,
        &mut steps,
        HOST_ACTOR,
        22,
        141,
        lease_command(fail, failed, lease),
    );

    // Preemption by a higher-priority request, which is then cancelled.
    let victim = id(7_004);
    let trigger = id(7_005);
    send(&mut tx, owner, 30, 150, submit(PROJECT, victim, blocker()));
    let (_, lease) = admit(&mut tx, &mut steps, &mut leases, 31, 150);
    send(
        &mut tx,
        owner,
        32,
        151,
        submit(
            PROJECT,
            trigger,
            EphemeralSpec {
                priority: 7,
                ..spec(400)
            },
        ),
    );
    record_step(
        &mut tx,
        &mut steps,
        CONTROL_ACTOR,
        33,
        152,
        Mutation::NoticeEphemeralPreemption {
            trigger: EphemeralPreemption::HigherPriority {
                project: PROJECT,
                request_id: trigger,
                generation: LIVE,
            },
        },
    );
    record_step(
        &mut tx,
        &mut steps,
        CONTROL_ACTOR,
        34,
        177,
        lease_command(finish, victim, lease),
    );
    record_step(
        &mut tx,
        &mut steps,
        HOST_ACTOR,
        35,
        178,
        lease_command(destroy, victim, lease),
    );
    record_step(
        &mut tx,
        &mut steps,
        owner,
        36,
        179,
        Mutation::CancelEphemeral {
            project: PROJECT,
            request_id: trigger,
            generation: LIVE,
        },
    );

    // A waiting request reaches its queue deadline.
    let lapsed = id(7_006);
    send(
        &mut tx,
        owner,
        40,
        180,
        submit(
            PROJECT,
            lapsed,
            EphemeralSpec {
                queue_deadline: 185,
                ..spec(100)
            },
        ),
    );
    record_step(
        &mut tx,
        &mut steps,
        CONTROL_ACTOR,
        41,
        185,
        Mutation::ExpireEphemeral {
            project: PROJECT,
            request_id: lapsed,
            generation: LIVE,
        },
    );
    // A refused request is terminal from the start.
    let refused = id(7_007);
    state(
        send(
            &mut tx,
            owner,
            42,
            186,
            submit(PROJECT, refused, spec(2000)),
        ),
        EphemeralState::Refused,
    );
    let kinds = steps
        .iter()
        .map(|step| std::mem::discriminant(&step.mutation))
        .collect::<std::collections::HashSet<_>>();
    // Cancel, admit, ready, renew, release, expire, notice, finish, fail
    // and destroy: every lifecycle command.
    assert_eq!(kinds.len(), 10);

    // Applied twice: a replay returns the receipt, a new operation is inert.
    let mut op = 1_000;
    for step in &steps {
        assert_replays(&mut tx, step, 190, "twice");
        op += 1;
        assert_inert(&mut tx, step, op, 190, "twice");
    }
    // Applied after each terminal state: destroyed (after release, expiry,
    // failure and preemption), cancelled, deadline passed and refused.
    for (target, terminal) in [
        (released, EphemeralState::Destroyed),
        (expired, EphemeralState::Destroyed),
        (failed, EphemeralState::Destroyed),
        (victim, EphemeralState::Destroyed),
        (trigger, EphemeralState::Cancelled),
        (lapsed, EphemeralState::DeadlinePassed),
        (refused, EphemeralState::Refused),
    ] {
        let View::Resource(Resource::Ephemeral(value)) =
            read_ephemeral(&tx, owner, PROJECT, target).unwrap()
        else {
            unreachable!()
        };
        assert_eq!(value.state, terminal);
        for step in &steps {
            let aimed = Step {
                actor: step.actor,
                op: step.op,
                mutation: retarget(&step.mutation, target, value.generation),
                outcome: step.outcome.clone(),
            };
            op += 1;
            assert_inert(&mut tx, &aimed, op, 191, "terminal");
        }
    }

    // After eviction a replay still returns its receipt, and a new
    // operation finds nothing to act on.
    evict_history(&mut tx, PROJECT, 192);
    for target in [released, expired, failed, victim, trigger, lapsed, refused] {
        assert_eq!(
            read_ephemeral(&tx, owner, PROJECT, target),
            Err(ErrorCode::NotFound)
        );
    }
    for step in &steps {
        assert_replays(&mut tx, step, 193, "evicted");
        op += 1;
        assert_inert(&mut tx, step, op, 193, "evicted");
    }

    // Successors reuse every client ID. Control even reuses the earlier
    // lease IDs, so only the generation tells the two requests apart.
    for (n, target) in [released, expired, failed, victim, trigger, lapsed]
        .into_iter()
        .enumerate()
    {
        op += 1;
        let successor = state(
            send(&mut tx, owner, op, 194, submit(PROJECT, target, spec(100))),
            EphemeralState::Waiting,
        );
        assert!(successor.generation > 7, "{n}: {}", successor.generation);
    }
    for n in 0..6 {
        let expected = choose(&tx, 194).unwrap();
        op += 1;
        let lease_id = leases
            .get(&expected.request_id)
            .copied()
            .unwrap_or(id(8_900 + n));
        state(
            send(
                &mut tx,
                CONTROL_ACTOR,
                op,
                194,
                Mutation::AdmitEphemeral { expected, lease_id },
            ),
            EphemeralState::Admitted,
        );
    }
    for step in &steps {
        assert_replays(&mut tx, step, 195, "successor");
        op += 1;
        assert_inert(&mut tx, step, op, 195, "successor");
    }
    for target in [released, expired, failed, victim, trigger, lapsed] {
        let View::Resource(Resource::Ephemeral(value)) =
            read_ephemeral(&tx, owner, PROJECT, target).unwrap()
        else {
            unreachable!()
        };
        assert_eq!(value.state, EphemeralState::Admitted);
    }
}

fn admit_one(tx: &mut MemoryTransaction, op: u64, at: Timestamp) -> (EphemeralAdmission, Uuid) {
    let expected = choose(tx, at).unwrap();
    let lease_id = id(6_000_000 + u128::from(op));
    state(
        send(
            tx,
            CONTROL_ACTOR,
            op,
            at,
            Mutation::AdmitEphemeral { expected, lease_id },
        ),
        EphemeralState::Admitted,
    );
    (expected, lease_id)
}

#[test]
fn ephemeral_deadlines_win_at_the_boundary_in_either_commit_order() {
    // Queue deadline 50: cancellation before it cancels, at it records the
    // deadline, and control expiry is refused until the deadline.
    let (mut tx, _, owner, _) = world();
    let queued = |deadline| EphemeralSpec {
        queue_deadline: deadline,
        ..spec(100)
    };
    send(&mut tx, owner, 1, 10, submit(PROJECT, id(1), queued(50)));
    send(&mut tx, owner, 2, 10, submit(PROJECT, id(2), queued(50)));
    let cancel = |request_id| Mutation::CancelEphemeral {
        project: PROJECT,
        request_id,
        generation: LIVE,
    };
    let expire = |request_id| Mutation::ExpireEphemeral {
        project: PROJECT,
        request_id,
        generation: LIVE,
    };
    state(
        send(&mut tx, owner, 3, 49, cancel(id(1))),
        EphemeralState::Cancelled,
    );
    assert_eq!(
        send(&mut tx, CONTROL_ACTOR, 4, 49, expire(id(2))),
        Applied::Rejected(ErrorCode::EphemeralTransition)
    );
    // At the deadline both commands record the deadline, whichever commits
    // first, and the other is refused.
    for (first, second) in [(true, false), (false, true)] {
        let (mut tx, _, owner, _) = world();
        send(&mut tx, owner, 1, 10, submit(PROJECT, id(1), queued(50)));
        let by = |cancelling: bool| {
            if cancelling {
                (owner, cancel(id(1)))
            } else {
                (CONTROL_ACTOR, expire(id(1)))
            }
        };
        let (actor, mutation) = by(first);
        state(
            send(&mut tx, actor, 2, 50, mutation),
            EphemeralState::DeadlinePassed,
        );
        let (actor, mutation) = by(second);
        assert_eq!(
            send(&mut tx, actor, 3, 50, mutation),
            Applied::Rejected(ErrorCode::EphemeralTransition)
        );
    }

    // Lease deadline 120 (admitted at 10 for 100 seconds plus the issuer margin): a release before
    // it releases; release, host failure, expiry and preemption at it all
    // record expiry, whichever commits first.
    let release = |request_id| Mutation::ReleaseEphemeral {
        project: PROJECT,
        request_id,
        generation: LIVE,
    };
    let fail = |request_id, lease_id| Mutation::FailEphemeral {
        project: PROJECT,
        request_id,
        generation: LIVE,
        lease_id,
    };
    {
        let (mut tx, _, owner, _) = world();
        send(&mut tx, owner, 1, 10, submit(PROJECT, id(1), spec(100)));
        send(&mut tx, owner, 2, 10, submit(PROJECT, id(2), spec(100)));
        admit_one(&mut tx, 3, 10);
        let (_, lease) = admit_one(&mut tx, 4, 10);
        let released = state(
            send(&mut tx, owner, 5, 119, release(id(1))),
            EphemeralState::Released,
        );
        assert_eq!(
            released.lease.unwrap().ended_as,
            Some(EphemeralState::Released)
        );
        let failed = state(
            send(&mut tx, HOST_ACTOR, 6, 119, fail(id(2), lease)),
            EphemeralState::Destroyed,
        );
        assert_eq!(failed.lease.unwrap().ended_as, Some(EphemeralState::Failed));
    }
    for order in 0..3 {
        let (mut tx, _, owner, _) = world();
        send(&mut tx, owner, 1, 10, submit(PROJECT, id(1), spec(100)));
        let (_, lease) = admit_one(&mut tx, 2, 10);
        let commands = [
            (owner, release(id(1))),
            (CONTROL_ACTOR, expire(id(1))),
            (HOST_ACTOR, fail(id(1), lease)),
        ];
        let (actor, mutation) = commands[order].clone();
        let Applied::Resource(Resource::Ephemeral(ended)) = send(&mut tx, actor, 3, 120, mutation)
        else {
            panic!("order {order} did not end the lease")
        };
        assert_eq!(
            ended.lease.unwrap().ended_as,
            Some(EphemeralState::Expired),
            "order {order}"
        );
        for (n, (actor, mutation)) in commands.into_iter().enumerate() {
            if n == order || (order != 2 && n == 2) {
                // A host may still confirm destruction of an ended lease.
                continue;
            }
            assert!(
                matches!(
                    send(&mut tx, actor, 10 + n as u64, 120, mutation),
                    Applied::Rejected(ErrorCode::EphemeralTransition)
                ),
                "order {order}, command {n}"
            );
        }
    }

    // A notice that ends at the lease deadline: completing it at the
    // deadline records expiry, and completing an earlier notice preempts.
    for (duration, ended_as) in [
        (110, EphemeralState::Preempted),
        (20, EphemeralState::Expired),
    ] {
        let (mut tx, _, owner, _) = world();
        let victim = EphemeralSpec {
            duration_seconds: duration,
            ..blocker()
        };
        send(&mut tx, owner, 1, 10, submit(PROJECT, id(1), victim));
        let (_, lease) = admit_one(&mut tx, 2, 10);
        let urgent = EphemeralSpec {
            priority: 7,
            ..spec(400)
        };
        send(&mut tx, owner, 3, 15, submit(PROJECT, id(2), urgent));
        let issued = notices(send(
            &mut tx,
            CONTROL_ACTOR,
            4,
            15,
            Mutation::NoticeEphemeralPreemption {
                trigger: EphemeralPreemption::HigherPriority {
                    project: PROJECT,
                    request_id: id(2),
                    generation: LIVE,
                },
            },
        ));
        let deadline = issued[0].deadline;
        assert_eq!(deadline, 40.min(20 + u64::from(duration)));
        let finished = state(
            send(
                &mut tx,
                CONTROL_ACTOR,
                5,
                deadline,
                Mutation::FinishEphemeralPreemption {
                    project: PROJECT,
                    request_id: id(1),
                    generation: LIVE,
                    lease_id: lease,
                    hold_id: LIVE_HOLD,
                },
            ),
            ended_as,
        );
        assert_eq!(finished.lease.unwrap().ended_as, Some(ended_as));
    }
}

#[test]
fn ephemeral_fairness_holds_after_service_counters_saturate() {
    let (mut tx, _, owner, account) = world();
    let first = project(300, 1);
    let second = project(301, 1);
    for scope in [first, second] {
        put_tenant(
            &mut tx,
            scope,
            &[(account, OrganisationRole::Owner, ProjectRole::Owner)],
        );
        // Both levels have already done as much work as the counter holds,
        // and the project's turn counter is about to wrap.
        for (level, turns) in EphemeralScope::for_project(scope)
            .into_iter()
            .zip([0, u64::MAX - 3])
        {
            tx.put(
                RecordKey::EphemeralService(level),
                Record::EphemeralService(ephemeral::Service {
                    active: None,
                    work: u64::MAX,
                    turns,
                    floor: u64::MAX,
                }),
            )
            .unwrap();
        }
    }
    // The first organisation activates first, so a fixed activation order
    // would hand it every tie. Each project keeps a steady backlog.
    let mut op = 1;
    let mut submit_to = |tx: &mut MemoryTransaction, scope, priority, n: &mut u128| {
        *n += 1;
        op += 1;
        state(
            send(
                tx,
                owner,
                op,
                20,
                submit(
                    scope,
                    id(*n),
                    EphemeralSpec {
                        priority,
                        ..spec(10)
                    },
                ),
            ),
            EphemeralState::Waiting,
        );
        id(*n)
    };
    let mut n = 10_000;
    let old = submit_to(&mut tx, first, 0, &mut n);
    for _ in 0..3 {
        submit_to(&mut tx, first, 1, &mut n);
        submit_to(&mut tx, second, 1, &mut n);
    }
    let mut served = Vec::new();
    let mut aged = None;
    for turn in 0..20u64 {
        let next = admit_and_confirm_failure(&mut tx, 5_000 + turn * 2);
        served.push(next.project);
        if next.request_id == old {
            aged = Some(served.iter().filter(|scope| **scope == first).count());
        }
        // Keep both backlogs: each admission is replaced by a newer
        // priority-1 request in the same project.
        submit_to(&mut tx, next.project, 1, &mut n);
    }
    // Peers at saturated work alternate: neither is served twice in a row.
    for pair in served.windows(2) {
        assert_ne!(pair[0], pair[1], "{served:?}");
    }
    // The priority-0 request ages across the turn counter's wrap and is
    // admitted once it reaches priority 1 and is the oldest there: after
    // at most eight of its project's admissions, plus the three older
    // priority-1 requests queued ahead of it.
    let aged = aged.expect("aged request was never admitted");
    assert!(aged <= 8 + 1, "admitted at project turn {aged}");
}

#[test]
fn ephemeral_fencing_writes_each_scope_once() {
    let (mut tx, _, owner, account) = world();
    let scopes = [
        project(400, 1),
        project(400, 2),
        project(401, 1),
        project(401, 2),
        project(402, 1),
        project(402, 2),
    ];
    let mut op = 0;
    for scope in scopes {
        put_tenant(
            &mut tx,
            scope,
            &[(account, OrganisationRole::Owner, ProjectRole::Owner)],
        );
        for _ in 0..4 {
            op += 1;
            send(
                &mut tx,
                owner,
                op,
                10,
                submit(scope, id(op.into()), spec(10)),
            );
        }
    }
    for _ in 0..scopes.len() * 4 {
        op += 1;
        admit_one(&mut tx, op, 10);
    }
    let ledger = mutation::node_ledger(&tx, HOST.node_id).unwrap();
    assert_eq!(ledger.reservations.len(), 24);
    let fence = command(
        CONTROL_ACTOR,
        900,
        None,
        Mutation::SetPlacementHold {
            node: HOST,
            expected_revision: ledger.revision,
            hold: PlacementHold {
                fenced: true,
                draining: false,
            },
        },
    );
    let identity = identify(&tx, fence.actor, fence.at).unwrap();
    let Ok(plan) = prepare(&tx, identity, &fence) else {
        panic!("fencing was refused")
    };
    // 24 leases in six projects of three organisations: nine usage rows,
    // each written once, where a per-lease update would write 48.
    let usage_writes = plan
        .writes
        .iter()
        .filter(|(key, _)| matches!(key, RecordKey::EphemeralUsage(_)))
        .count();
    assert_eq!(usage_writes, 9);
    assert!(matches!(run(&mut tx, fence), Applied::Recorded { .. }));
    for scope in scopes.into_iter().flat_map(EphemeralScope::for_project) {
        assert_eq!(
            ephemeral::usage(&tx, scope).unwrap(),
            EphemeralUsage::default()
        );
    }
}

#[test]
fn ephemeral_admission_treats_the_reservation_limit_as_no_room() {
    let (mut tx, _, owner, _) = world();
    // HOST, the lowest node ID, holds the full ordinary limit.
    slot_host(&mut tx, limit_budgets(8, 100));
    fill_ledger(&mut tx, MAX_NODE_RESERVATIONS);
    let mut second = fixture_node(&tx, SECOND);
    second.cluster.roles.host = BTreeSet::from([HostRole::Vm]);
    second.cluster.budgets = NodeBudgets {
        ephemeral: cpu(300),
        ..NodeBudgets::default()
    };
    put_node(&mut tx, second.clone());
    send(&mut tx, owner, 1, 10, submit(PROJECT, id(1), spec(100)));
    // Admission skips the full node and places on the next one.
    let (admitted, _) = admit_one(&mut tx, 2, 10);
    assert_eq!(admitted.node, SECOND);

    // With no other node, the request keeps waiting, survives the sweep
    // and is admitted once a slot frees up.
    second.cluster.roles.host.clear();
    put_node(&mut tx, second);
    state(
        send(&mut tx, owner, 3, 10, submit(PROJECT, id(2), spec(100))),
        EphemeralState::Waiting,
    );
    assert_eq!(choose(&tx, 10), None);
    let at = maintenance::clock(&tx).unwrap().at;
    ephemeral::maintain(&mut tx, at + 1).unwrap();
    let View::Resource(Resource::Ephemeral(waiting)) =
        read_ephemeral(&tx, owner, PROJECT, id(2)).unwrap()
    else {
        unreachable!()
    };
    assert_eq!(waiting.state, EphemeralState::Waiting);
    let revision = mutation::node_ledger(&tx, HOST.node_id).unwrap().revision;
    assert_eq!(
        run(
            &mut tx,
            command(
                CONTROL_ACTOR,
                4,
                None,
                Mutation::Unassign {
                    node: HOST,
                    expected_revision: revision,
                    workload_id: id(1),
                },
            ),
        ),
        Applied::Recorded {
            version: fixture_node(&tx, HOST).version
        }
    );
    let (admitted, _) = admit_one(&mut tx, 5, 20);
    assert_eq!((admitted.request_id, admitted.node), (id(2), HOST));
}

/// Ticks the clock to `target`, sweeping at every step as the driver does.
fn tick_until(tx: &mut MemoryTransaction, target: Timestamp) {
    loop {
        let now = maintenance::clock(tx).unwrap().at;
        if now >= target {
            return;
        }
        tick(tx, now, (target - now).min(5) as u8, now);
    }
}

/// Adds SECOND as a host with the same budgets as HOST.
fn second_host(tx: &mut MemoryTransaction) {
    let host = fixture_node(tx, HOST);
    let mut second = fixture_node(tx, SECOND);
    second.cluster.roles.host = host.cluster.roles.host.clone();
    second.cluster.budgets = host.cluster.budgets;
    put_node(tx, second);
}

fn admit_live(
    tx: &mut MemoryTransaction,
    op: u64,
    at: Timestamp,
    lease_id: Uuid,
) -> EphemeralAdmission {
    let expected = choose(tx, at).unwrap();
    state(
        send(
            tx,
            CONTROL_ACTOR,
            op,
            at,
            Mutation::AdmitEphemeral { expected, lease_id },
        ),
        EphemeralState::Admitted,
    );
    expected
}

fn request_state(tx: &impl Reader, project: ProjectScope, request_id: Uuid) -> EphemeralRequest {
    let Some(Record::Resource(Resource::Ephemeral(value))) = tx
        .get(&RecordKey::Subject(Subject::Object(obj(
            Collection::Ephemeral { project },
            request_id,
        ))))
        .unwrap()
    else {
        panic!("missing request {request_id}");
    };
    *value
}

/// A hold names each victim by generation and lease. Once a victim is
/// destroyed, forgotten and submitted again under the same ID, withdrawing
/// the old hold must leave the new generation's notice from another hold.
#[test]
fn ephemeral_withdrawn_hold_leaves_a_successor_notice() {
    let (mut tx, _, owner, _) = world();
    second_host(&mut tx);
    let victim = id(1);
    state(
        send(&mut tx, owner, 1, 10, submit(PROJECT, victim, blocker())),
        EphemeralState::Waiting,
    );
    let first = admit_live(&mut tx, 2, 10, id(101));
    let (held, other) = if first.node == HOST {
        (HOST, SECOND)
    } else {
        (SECOND, HOST)
    };
    let failover = EphemeralPreemption::Failover {
        node: held,
        workload_id: id(900),
        expected_revision: mutation::node_ledger(&tx, held.node_id).unwrap().revision,
        request: PlacementRequest {
            failover: true,
            resources: cpu(350),
            ..placement_request()
        },
    };
    let issued = notices(send(
        &mut tx,
        CONTROL_ACTOR,
        3,
        10,
        Mutation::NoticeEphemeralPreemption { trigger: failover },
    ));
    assert_eq!(
        issued
            .iter()
            .map(|n| (n.request_id, n.generation))
            .collect::<Vec<_>>(),
        vec![(victim, 1)]
    );

    // The first generation ends and is forgotten while the hold stands.
    state(
        send(
            &mut tx,
            owner,
            4,
            11,
            Mutation::ReleaseEphemeral {
                project: PROJECT,
                request_id: victim,
                generation: LIVE,
            },
        ),
        EphemeralState::Released,
    );
    state(
        send(
            &mut tx,
            Actor::Node(held),
            5,
            11,
            Mutation::DestroyEphemeral {
                project: PROJECT,
                request_id: victim,
                generation: LIVE,
                lease_id: id(101),
            },
        ),
        EphemeralState::Destroyed,
    );
    evict_history(&mut tx, PROJECT, 11);
    assert_eq!(generation_of(&tx, PROJECT, victim), None);

    // The same client ID returns as a new generation on the other node and
    // receives a notice from a second hold there.
    state(
        send(&mut tx, owner, 6, 12, submit(PROJECT, victim, blocker())),
        EphemeralState::Waiting,
    );
    let successor = generation_of(&tx, PROJECT, victim).unwrap();
    assert!(successor > 1);
    assert_eq!(admit_live(&mut tx, 7, 12, id(102)).node, other);
    let urgent = id(2);
    state(
        send(
            &mut tx,
            owner,
            8,
            12,
            submit(
                PROJECT,
                urgent,
                EphemeralSpec {
                    priority: 7,
                    ..spec(400)
                },
            ),
        ),
        EphemeralState::Waiting,
    );
    let issued = notices(send(
        &mut tx,
        CONTROL_ACTOR,
        9,
        12,
        Mutation::NoticeEphemeralPreemption {
            trigger: EphemeralPreemption::HigherPriority {
                project: PROJECT,
                request_id: urgent,
                generation: LIVE,
            },
        },
    ));
    assert_eq!(
        issued
            .iter()
            .map(|n| (n.request_id, n.generation, n.lease_id, n.node))
            .collect::<Vec<_>>(),
        vec![(victim, successor, id(102), other)]
    );

    // Withdrawing the first hold must not touch the successor's notice.
    assert_eq!(
        send(
            &mut tx,
            CONTROL_ACTOR,
            10,
            12,
            Mutation::CancelEphemeralPreemption {
                node: held,
                workload_id: id(900),
                hold_id: LIVE_HOLD,
            },
        ),
        Applied::Empty
    );
    let value = request_state(&tx, PROJECT, victim);
    assert_eq!(value.generation, successor);
    assert_eq!(value.state, EphemeralState::PreemptionNotice);
    assert!(value.lease.unwrap().notice_deadline.is_some());
}

/// With 33 holds expiring together the sweep clears 32 in a tick and leaves
/// one recorded. Its trigger can take a replacement hold on another node
/// before the next tick. Sweeping the old hold must leave the replacement's
/// trigger index, so cancelling the request still withdraws its notices.
#[test]
fn ephemeral_expired_hold_sweep_keeps_a_replacement_index() {
    let (mut tx, _, owner, account) = world();
    let foreign = project(100, 1);
    put_tenant(
        &mut tx,
        foreign,
        &[(account, OrganisationRole::Owner, ProjectRole::Owner)],
    );
    let template = fixture_node(&tx, HOST);
    let mut hosts = vec![HOST];
    for n in 0..33u128 {
        let mut node = template.clone();
        node.id = id(5_000 + n);
        put_node(&mut tx, node);
        hosts.push(NodeActor {
            node_id: id(5_000 + n),
            incarnation: HOST.incarnation,
        });
    }
    // Each host runs one preemptible lease that fills it: 32 from another
    // organisation, then two that the urgent request below may preempt.
    let mut op = 0;
    let mut lease_nodes = BTreeMap::new();
    for n in 0..34u128 {
        op += 2;
        let scope = if n < 32 { foreign } else { PROJECT };
        state(
            send(
                &mut tx,
                owner,
                op,
                10,
                submit(scope, id(100 + n), blocker()),
            ),
            EphemeralState::Waiting,
        );
        let admitted = admit_live(&mut tx, op + 1, 10, id(200 + n));
        lease_nodes.insert(id(100 + n), admitted.node);
    }
    op += 1;
    let node_of = |request: u128| lease_nodes[&id(request)];
    // Thirty-two failover holds, one per foreign host, all expiring at 80.
    for n in 0..32u128 {
        op += 1;
        let node = node_of(100 + n);
        let expected_revision = mutation::node_ledger(&tx, node.node_id).unwrap().revision;
        let outcome = send(
            &mut tx,
            CONTROL_ACTOR,
            op,
            10,
            Mutation::NoticeEphemeralPreemption {
                trigger: EphemeralPreemption::Failover {
                    node,
                    workload_id: id(900 + n),
                    expected_revision,
                    request: PlacementRequest {
                        failover: true,
                        resources: cpu(350),
                        ..placement_request()
                    },
                },
            },
        );
        let issued = notices(outcome);
        assert_eq!(issued.len(), 1, "{node:?}");
    }
    // The thirty-third hold, last in the deadline order, is the urgent
    // request's own.
    let urgent = id(2);
    op += 1;
    state(
        send(
            &mut tx,
            owner,
            op,
            10,
            submit(
                PROJECT,
                urgent,
                EphemeralSpec {
                    priority: 7,
                    ..spec(400)
                },
            ),
        ),
        EphemeralState::Waiting,
    );
    let notice = |tx: &mut MemoryTransaction, op: u64, at: Timestamp| {
        let issued = notices(send(
            tx,
            CONTROL_ACTOR,
            op,
            at,
            Mutation::NoticeEphemeralPreemption {
                trigger: EphemeralPreemption::HigherPriority {
                    project: PROJECT,
                    request_id: urgent,
                    generation: LIVE,
                },
            },
        ));
        assert_eq!(issued.len(), 1);
        issued[0]
    };
    op += 1;
    let first = notice(&mut tx, op, 10);
    let holds = |tx: &MemoryTransaction| {
        hosts
            .iter()
            .filter(|node| {
                tx.get(&RecordKey::EphemeralHold(node.node_id))
                    .unwrap()
                    .is_some()
            })
            .count()
    };
    assert_eq!(holds(&tx), 33);

    // One tick at the shared expiry clears 32 holds and leaves the urgent
    // request's first hold recorded.
    tick_until(&mut tx, 79);
    assert_eq!(holds(&tx), 33);
    tick(&mut tx, 79, 1, 79);
    assert_eq!(holds(&tx), 1);
    assert!(tx
        .get(&RecordKey::EphemeralHold(first.node.node_id))
        .unwrap()
        .is_some());

    // Before the next tick the request takes a replacement hold on the
    // other host it may preempt.
    op += 1;
    let second = notice(&mut tx, op, 80);
    assert_ne!(second.node, first.node);
    assert_eq!(holds(&tx), 2);

    // A delayed finish for the first notice arrives now. Its notice deadline
    // has passed and the lease still names the first hold, but that hold
    // expired at 80 and only awaits the sweep, so the finish is refused.
    let first_hold = recorded_hold_id(&tx, first.node.node_id).unwrap();
    assert_eq!(
        request_state(&tx, PROJECT, first.request_id)
            .lease
            .unwrap()
            .notice_hold,
        Some(first_hold)
    );
    op += 1;
    let before = tx.domain_rows();
    assert_eq!(
        send(
            &mut tx,
            CONTROL_ACTOR,
            op,
            80,
            Mutation::FinishEphemeralPreemption {
                project: PROJECT,
                request_id: first.request_id,
                generation: first.generation,
                lease_id: first.lease_id,
                hold_id: first_hold,
            },
        ),
        Applied::Rejected(ErrorCode::EphemeralTransition)
    );
    assert!(
        tx.domain_rows() == before,
        "a finish ended a notice whose hold had expired"
    );

    // The next sweep clears the first hold and restores its victim.
    tick(&mut tx, 80, 1, 80);
    assert_eq!(holds(&tx), 1);
    assert_eq!(
        request_state(&tx, PROJECT, first.request_id).state,
        EphemeralState::Admitted
    );

    // Cancelling the request withdraws the replacement and its notice.
    op += 1;
    state(
        send(
            &mut tx,
            owner,
            op,
            81,
            Mutation::CancelEphemeral {
                project: PROJECT,
                request_id: urgent,
                generation: LIVE,
            },
        ),
        EphemeralState::Cancelled,
    );
    assert_eq!(holds(&tx), 0);
    assert_eq!(
        request_state(&tx, PROJECT, second.request_id).state,
        EphemeralState::Admitted
    );
}

/// Fills HOST with one preemptible lease, admitted at 10 with deadline 120.
fn filled_host(tx: &mut MemoryTransaction, owner: Actor) -> Uuid {
    state(
        send(tx, owner, 1, 10, submit(PROJECT, id(1), blocker())),
        EphemeralState::Waiting,
    );
    assert_eq!(admit_live(tx, 2, 10, id(101)).node, HOST);
    id(101)
}

/// A failover claim on HOST that needs the filled lease to go.
fn failover_on_host(tx: &impl Reader, workload: u128, cpu_count: u64) -> Mutation {
    Mutation::NoticeEphemeralPreemption {
        trigger: EphemeralPreemption::Failover {
            node: HOST,
            workload_id: id(workload),
            expected_revision: mutation::node_ledger(tx, HOST.node_id).unwrap().revision,
            request: PlacementRequest {
                failover: true,
                resources: cpu(cpu_count),
                ..placement_request()
            },
        },
    }
}

fn take_failover(
    tx: &mut MemoryTransaction,
    op: u64,
    at: Timestamp,
    workload: u128,
    cpu_count: u64,
) -> EphemeralHoldGrant {
    let mutation = failover_on_host(tx, workload, cpu_count);
    grant(send(tx, CONTROL_ACTOR, op, at, mutation))
}

fn now(tx: &MemoryTransaction) -> Timestamp {
    maintenance::clock(tx).unwrap().at
}

/// Finding 1. Control issues a cancellation for failover hold A that does
/// not commit. A expires and is swept, and control takes hold B on the same
/// node for the same workload, with another placement shape, and notifies
/// the lease again. The delayed cancellation names A, so it must leave B,
/// B's notice and B's reservation of the node in place.
#[test]
fn ephemeral_delayed_failover_cancel_leaves_a_replacement_hold() {
    let (mut tx, _, owner, _) = world();
    let lease = filled_host(&mut tx, owner);
    let first = take_failover(&mut tx, 3, 10, 900, 350);
    assert_eq!(first.notices.len(), 1);
    let delayed = Mutation::CancelEphemeralPreemption {
        node: HOST,
        workload_id: id(900),
        hold_id: first.hold_id,
    };

    // A expires and the sweep withdraws it: the lease resumes.
    tick_until(&mut tx, first.expires_at);
    assert_eq!(recorded_hold_id(&tx, HOST.node_id), None);
    assert_eq!(
        request_state(&tx, PROJECT, id(1)).state,
        EphemeralState::Admitted
    );

    // B: the same node and workload, another shape.
    let at = now(&tx);
    let second = take_failover(&mut tx, 4, at, 900, 300);
    assert_ne!(second.hold_id, first.hold_id);
    assert_eq!(
        second
            .notices
            .iter()
            .map(|notice| notice.lease_id)
            .collect::<Vec<_>>(),
        vec![lease]
    );

    // The delayed cancellation for A commits now and changes nothing.
    let before = tx.domain_rows();
    assert_eq!(send(&mut tx, CONTROL_ACTOR, 5, at, delayed), Applied::Empty);
    assert!(tx.domain_rows() == before, "a cancellation for A changed B");
    assert_eq!(recorded_hold_id(&tx, HOST.node_id), Some(second.hold_id));
    let value = request_state(&tx, PROJECT, id(1));
    assert_eq!(value.state, EphemeralState::PreemptionNotice);
    assert_eq!(value.lease.unwrap().notice_hold, Some(second.hold_id));
    assert!(
        !ephemeral::placement_allowed(&tx, HOST.node_id, at, id(99), &placement_request()).unwrap()
    );

    // B's own ID withdraws B.
    assert_eq!(
        send(
            &mut tx,
            CONTROL_ACTOR,
            6,
            at,
            Mutation::CancelEphemeralPreemption {
                node: HOST,
                workload_id: id(900),
                hold_id: second.hold_id,
            },
        ),
        Applied::Empty
    );
    assert_eq!(recorded_hold_id(&tx, HOST.node_id), None);
    assert_eq!(
        request_state(&tx, PROJECT, id(1)).state,
        EphemeralState::Admitted
    );
}

/// Finding 2. Hold A puts a lease under notice and control issues a finish
/// that does not commit. A is withdrawn and the lease resumes. Hold B
/// notifies the same lease, with the same generation and lease ID. When B's
/// notice deadline is reached, the delayed finish for A must not end the
/// lease under B's notice.
#[test]
fn ephemeral_delayed_finish_leaves_a_replacement_notice() {
    let (mut tx, _, owner, _) = world();
    let lease = filled_host(&mut tx, owner);
    let generation = generation_of(&tx, PROJECT, id(1)).unwrap();
    let first = take_failover(&mut tx, 3, 10, 900, 350);
    let finish = |hold_id| Mutation::FinishEphemeralPreemption {
        project: PROJECT,
        request_id: id(1),
        generation,
        lease_id: lease,
        hold_id,
    };
    let delayed = finish(first.hold_id);

    // A is withdrawn and the lease resumes.
    assert_eq!(
        send(
            &mut tx,
            CONTROL_ACTOR,
            4,
            11,
            Mutation::CancelEphemeralPreemption {
                node: HOST,
                workload_id: id(900),
                hold_id: first.hold_id,
            },
        ),
        Applied::Empty
    );
    assert_eq!(
        request_state(&tx, PROJECT, id(1)).state,
        EphemeralState::Admitted
    );

    // B notifies the same lease.
    tick_until(&mut tx, 12);
    let second = take_failover(&mut tx, 5, 12, 901, 350);
    assert_ne!(second.hold_id, first.hold_id);
    let notice = second.notices[0];
    assert_eq!(
        (notice.lease_id, notice.generation, notice.hold_id),
        (lease, generation, second.hold_id)
    );

    // At B's notice deadline the delayed finish for A arrives.
    tick_until(&mut tx, notice.deadline);
    let before = tx.domain_rows();
    assert_eq!(
        send(&mut tx, CONTROL_ACTOR, 6, notice.deadline, delayed),
        Applied::Rejected(ErrorCode::EphemeralTransition)
    );
    assert!(
        tx.domain_rows() == before,
        "a finish for A ended B's notice"
    );
    let value = request_state(&tx, PROJECT, id(1));
    assert_eq!(value.state, EphemeralState::PreemptionNotice);
    assert_eq!(value.lease.unwrap().notice_hold, Some(second.hold_id));

    // B's own finish ends the lease.
    state(
        send(
            &mut tx,
            CONTROL_ACTOR,
            7,
            notice.deadline,
            finish(second.hold_id),
        ),
        EphemeralState::Preempted,
    );
}

/// Every command that targets a hold or one of its notices names the hold
/// by ID. Naming a hold that has gone, or one never issued, changes nothing,
/// even while a later hold for the same workload notifies the same lease.
#[test]
fn ephemeral_stale_hold_ids_are_inert_on_every_hold_command() {
    let (mut tx, _, owner, _) = world();
    let lease = filled_host(&mut tx, owner);
    let generation = generation_of(&tx, PROJECT, id(1)).unwrap();
    let first = take_failover(&mut tx, 3, 10, 900, 350);
    send(
        &mut tx,
        CONTROL_ACTOR,
        4,
        10,
        Mutation::CancelEphemeralPreemption {
            node: HOST,
            workload_id: id(900),
            hold_id: first.hold_id,
        },
    );
    let second = take_failover(&mut tx, 5, 10, 900, 300);
    let deadline = second.notices[0].deadline;
    tick_until(&mut tx, deadline);

    // The hold-targeting commands, each aimed at a hold ID.
    let cancel = |hold_id| Mutation::CancelEphemeralPreemption {
        node: HOST,
        workload_id: id(900),
        hold_id,
    };
    let finish = |hold_id| Mutation::FinishEphemeralPreemption {
        project: PROJECT,
        request_id: id(1),
        generation,
        lease_id: lease,
        hold_id,
    };
    let commands: [(&dyn Fn(Uuid) -> Mutation, Applied); 2] = [
        (&cancel, Applied::Empty),
        (&finish, Applied::Rejected(ErrorCode::EphemeralTransition)),
    ];
    let mut op = 10;
    for (command, inert) in &commands {
        for stale in [first.hold_id, id(77_777)] {
            op += 1;
            let before = tx.domain_rows();
            assert_eq!(
                send(&mut tx, CONTROL_ACTOR, op, deadline, command(stale)),
                *inert,
                "{:?}",
                command(stale)
            );
            assert!(
                tx.domain_rows() == before,
                "{:?} changed state",
                command(stale)
            );
        }
    }
    assert_eq!(recorded_hold_id(&tx, HOST.node_id), Some(second.hold_id));

    // The current hold under another workload's name is not this hold.
    assert_eq!(
        send(
            &mut tx,
            CONTROL_ACTOR,
            20,
            deadline,
            Mutation::CancelEphemeralPreemption {
                node: HOST,
                workload_id: id(901),
                hold_id: second.hold_id,
            },
        ),
        Applied::Rejected(ErrorCode::NotFound)
    );
    // The current ID still acts.
    state(
        send(&mut tx, CONTROL_ACTOR, 21, deadline, finish(second.hold_id)),
        EphemeralState::Preempted,
    );
}

/// Fills HOST with a non-preemptible lease and two preemptible ones, so a
/// failover claim on HOST needs both preemptible leases to go. Returns the
/// two preemptible request IDs.
fn two_victims(tx: &mut MemoryTransaction, owner: Actor) -> [Uuid; 2] {
    let sizes = [
        (1, spec(800)),
        (
            2,
            EphemeralSpec {
                preemptible: true,
                ..spec(100)
            },
        ),
        (
            3,
            EphemeralSpec {
                preemptible: true,
                ..spec(100)
            },
        ),
    ];
    for (n, value) in sizes {
        state(
            send(tx, owner, n, 10, submit(PROJECT, id(n.into()), value)),
            EphemeralState::Waiting,
        );
        assert_eq!(
            admit_live(tx, 10 + n, 10, id(100 + u128::from(n))).node,
            HOST
        );
    }
    [id(2), id(3)]
}

fn ledger_revision(tx: &impl Reader) -> Version {
    mutation::node_ledger(tx, HOST.node_id).unwrap().revision
}

/// Moves the committed clock to `at` without running the ephemeral sweep,
/// as when the bounded sweep has yet to reach a hold whose expiry has passed.
fn skip_sweep_until(tx: &mut MemoryTransaction, at: Timestamp) {
    maintenance::advance(tx, at).unwrap();
}

/// Review finding: a failover hold takes two notices at ledger revision R and
/// control loses the response. One victim fails and is confirmed gone, which
/// moves the ledger to R + 1 while the hold and the other notice stay. A
/// retry of the same trigger, under a new operation ID and with either
/// revision, must return the hold so control learns the ID it needs to
/// withdraw it. A trigger for another workload or another shape must not.
#[test]
fn ephemeral_failover_retry_recovers_its_hold_after_a_victim_is_destroyed() {
    let (mut tx, _, owner, _) = world();
    let victims = two_victims(&mut tx, owner);
    let revision = ledger_revision(&tx);
    let trigger = failover_on_host(&tx, 900, 350);
    let first = grant(send(&mut tx, CONTROL_ACTOR, 20, 10, trigger.clone()));
    let mut noticed = first
        .notices
        .iter()
        .map(|notice| notice.request_id)
        .collect::<Vec<_>>();
    noticed.sort();
    assert_eq!(noticed, victims);

    // The response is lost. One victim fails and is confirmed gone.
    let (gone, kept) = (first.notices[0], first.notices[1]);
    state(
        send(
            &mut tx,
            HOST_ACTOR,
            21,
            12,
            Mutation::FailEphemeral {
                project: PROJECT,
                request_id: gone.request_id,
                generation: gone.generation,
                lease_id: gone.lease_id,
            },
        ),
        EphemeralState::Destroyed,
    );
    assert!(ledger_revision(&tx) > revision);
    assert_eq!(recorded_hold_id(&tx, HOST.node_id), Some(first.hold_id));
    assert_eq!(
        request_state(&tx, PROJECT, kept.request_id).state,
        EphemeralState::PreemptionNotice
    );

    // The identical trigger, under a new operation ID, recovers the hold and
    // the notice it still has outstanding, and takes nothing more.
    let before = tx.domain_rows();
    let recovered = grant(send(&mut tx, CONTROL_ACTOR, 22, 12, trigger.clone()));
    assert!(tx.domain_rows() == before, "a recovery changed state");
    assert_eq!(
        (recovered.node_id, recovered.hold_id, recovered.expires_at),
        (first.node_id, first.hold_id, first.expires_at)
    );
    assert_eq!(recovered.notices, vec![kept]);

    // So does the trigger with the refreshed revision.
    let refreshed = failover_on_host(&tx, 900, 350);
    assert_ne!(refreshed, trigger);
    assert_eq!(
        grant(send(&mut tx, CONTROL_ACTOR, 23, 12, refreshed)),
        recovered
    );

    // Another workload or another shape is not this trigger: it neither
    // recovers the hold nor takes another on the held node.
    for (op, other) in [
        (24, failover_on_host(&tx, 901, 350)),
        (25, failover_on_host(&tx, 900, 300)),
    ] {
        let before = tx.domain_rows();
        assert_eq!(
            send(&mut tx, CONTROL_ACTOR, op, 12, other),
            Applied::EphemeralHold(None)
        );
        assert!(tx.domain_rows() == before, "another trigger changed state");
    }

    // The recovered ID withdraws the hold and restores the remaining notice.
    assert_eq!(
        send(
            &mut tx,
            CONTROL_ACTOR,
            26,
            12,
            Mutation::CancelEphemeralPreemption {
                node: HOST,
                workload_id: id(900),
                hold_id: recovered.hold_id,
            },
        ),
        Applied::Empty
    );
    assert_eq!(recorded_hold_id(&tx, HOST.node_id), None);
    assert_eq!(
        request_state(&tx, PROJECT, kept.request_id).state,
        EphemeralState::Admitted
    );
}

/// The other way out of the same sequence: control never learns the hold ID.
/// The hold still expires at its own deadline, and the sweep restores the
/// notice it has outstanding and frees the node for a new hold.
#[test]
fn ephemeral_unnamed_failover_hold_expires_and_restores_its_notices() {
    let (mut tx, _, owner, _) = world();
    two_victims(&mut tx, owner);
    let first = take_failover(&mut tx, 20, 10, 900, 350);
    let (gone, kept) = (first.notices[0], first.notices[1]);
    state(
        send(
            &mut tx,
            HOST_ACTOR,
            21,
            12,
            Mutation::FailEphemeral {
                project: PROJECT,
                request_id: gone.request_id,
                generation: gone.generation,
                lease_id: gone.lease_id,
            },
        ),
        EphemeralState::Destroyed,
    );
    tick_until(&mut tx, first.expires_at - 1);
    assert_eq!(recorded_hold_id(&tx, HOST.node_id), Some(first.hold_id));
    assert_eq!(
        request_state(&tx, PROJECT, kept.request_id).state,
        EphemeralState::PreemptionNotice
    );
    tick_until(&mut tx, first.expires_at);
    assert_eq!(recorded_hold_id(&tx, HOST.node_id), None);
    assert_eq!(
        request_state(&tx, PROJECT, kept.request_id).state,
        EphemeralState::Admitted
    );
    let at = now(&tx);
    let second = take_failover(&mut tx, 22, at, 900, 350);
    assert_ne!(second.hold_id, first.hold_id);
}

/// A hold is gone at its expiry even while the bounded sweep has yet to
/// remove its row. No command acts through it from that second: cancel,
/// finish, recovery and placement filtering for a failover hold, and
/// cancellation of a waiting trigger for a priority hold. Admission and
/// assignment are covered by the next test. The sweep then restores the
/// hold's notices.
#[test]
fn ephemeral_expired_unswept_hold_is_gone_for_hold_commands() {
    let failover = || {
        let (mut tx, _, owner, _) = world();
        let lease = filled_host(&mut tx, owner);
        let hold = take_failover(&mut tx, 3, 10, 900, 350);
        skip_sweep_until(&mut tx, hold.expires_at);
        assert_eq!(recorded_hold_id(&tx, HOST.node_id), Some(hold.hold_id));
        (tx, lease, hold)
    };
    let swept_restores = |tx: &mut MemoryTransaction, at: Timestamp| {
        tick(tx, at, 1, at);
        assert_eq!(recorded_hold_id(tx, HOST.node_id), None);
        assert_eq!(
            request_state(tx, PROJECT, id(1)).state,
            EphemeralState::Admitted
        );
    };

    // Cancel, finish and recovery each leave the expired hold untouched.
    for case in ["cancel", "finish", "recover"] {
        let (mut tx, lease, hold) = failover();
        let at = hold.expires_at;
        let command = match case {
            "cancel" => Mutation::CancelEphemeralPreemption {
                node: HOST,
                workload_id: id(900),
                hold_id: hold.hold_id,
            },
            "finish" => Mutation::FinishEphemeralPreemption {
                project: PROJECT,
                request_id: id(1),
                generation: hold.notices[0].generation,
                lease_id: lease,
                hold_id: hold.hold_id,
            },
            _ => failover_on_host(&tx, 900, 350),
        };
        let inert = match case {
            "cancel" => Applied::Empty,
            "finish" => Applied::Rejected(ErrorCode::EphemeralTransition),
            _ => Applied::EphemeralHold(None),
        };
        let before = tx.domain_rows();
        assert_eq!(
            send(&mut tx, CONTROL_ACTOR, 4, at, command),
            inert,
            "{case}"
        );
        assert!(
            tx.domain_rows() == before,
            "{case} acted on an expired hold"
        );
        assert_eq!(
            request_state(&tx, PROJECT, id(1)).state,
            EphemeralState::PreemptionNotice
        );
        swept_restores(&mut tx, at);
        if case == "recover" {
            // Once swept, the trigger takes a new hold.
            let retry = take_failover(&mut tx, 5, at + 1, 900, 350);
            assert_ne!(retry.hold_id, hold.hold_id);
        }
    }

    // Placement filtering: the hold excludes other workloads until its
    // expiry and not from that second.
    let (tx, _, hold) = failover();
    let other = placement_request();
    assert!(
        !ephemeral::placement_allowed(&tx, HOST.node_id, hold.expires_at - 1, id(99), &other)
            .unwrap()
    );
    assert!(
        ephemeral::placement_allowed(&tx, HOST.node_id, hold.expires_at, id(99), &other).unwrap()
    );

    // Cancelling a waiting trigger at its hold's expiry ends the request and
    // leaves the hold to the sweep, which restores the notice.
    let (mut tx, _, owner, _) = world();
    filled_host(&mut tx, owner);
    let urgent = id(2);
    state(
        send(
            &mut tx,
            owner,
            3,
            10,
            submit(
                PROJECT,
                urgent,
                EphemeralSpec {
                    priority: 7,
                    ..spec(400)
                },
            ),
        ),
        EphemeralState::Waiting,
    );
    let hold = grant(send(
        &mut tx,
        CONTROL_ACTOR,
        4,
        10,
        Mutation::NoticeEphemeralPreemption {
            trigger: EphemeralPreemption::HigherPriority {
                project: PROJECT,
                request_id: urgent,
                generation: LIVE,
            },
        },
    ));
    let at = hold.expires_at;
    skip_sweep_until(&mut tx, at);
    state(
        send(
            &mut tx,
            owner,
            5,
            at,
            Mutation::CancelEphemeral {
                project: PROJECT,
                request_id: urgent,
                generation: LIVE,
            },
        ),
        EphemeralState::Cancelled,
    );
    assert_eq!(recorded_hold_id(&tx, HOST.node_id), Some(hold.hold_id));
    assert_eq!(
        request_state(&tx, PROJECT, id(1)).state,
        EphemeralState::PreemptionNotice
    );
    swept_restores(&mut tx, at);
}

/// Admission and assignment consume a hold only while it is in force. At
/// its expiry, with the row still unswept, each places without consuming
/// it, and the sweep then clears the row. One second earlier the hold is in
/// force: assignment consumes it, and it excludes another workload.
#[test]
fn ephemeral_expired_unswept_hold_is_not_consumed_by_placement() {
    // A hold whose victim has already finished and gone, so the node is
    // free again for the trigger.
    let freed = |trigger: Option<Uuid>| {
        let (mut tx, _, owner, _) = world();
        let lease = filled_host(&mut tx, owner);
        let hold = match trigger {
            Some(urgent) => {
                state(
                    send(
                        &mut tx,
                        owner,
                        3,
                        10,
                        submit(
                            PROJECT,
                            urgent,
                            EphemeralSpec {
                                priority: 7,
                                ..spec(400)
                            },
                        ),
                    ),
                    EphemeralState::Waiting,
                );
                grant(send(
                    &mut tx,
                    CONTROL_ACTOR,
                    4,
                    10,
                    Mutation::NoticeEphemeralPreemption {
                        trigger: EphemeralPreemption::HigherPriority {
                            project: PROJECT,
                            request_id: urgent,
                            generation: LIVE,
                        },
                    },
                ))
            }
            None => take_failover(&mut tx, 4, 10, 900, 350),
        };
        let deadline = hold.notices[0].deadline;
        let finish = Mutation::FinishEphemeralPreemption {
            project: PROJECT,
            request_id: id(1),
            generation: LIVE,
            lease_id: lease,
            hold_id: hold.hold_id,
        };
        state(
            send(&mut tx, CONTROL_ACTOR, 5, deadline, finish),
            EphemeralState::Preempted,
        );
        state(
            send(
                &mut tx,
                HOST_ACTOR,
                6,
                deadline,
                Mutation::DestroyEphemeral {
                    project: PROJECT,
                    request_id: id(1),
                    generation: LIVE,
                    lease_id: lease,
                },
            ),
            EphemeralState::Destroyed,
        );
        (tx, hold)
    };
    let assign = |tx: &MemoryTransaction, workload: u128| Mutation::Assign {
        node: HOST,
        expected_revision: ledger_revision(tx),
        workload_id: id(workload),
        request: PlacementRequest {
            failover: true,
            resources: cpu(350),
            ..placement_request()
        },
        slot: None,
    };
    let assigned = |result: Applied| assert!(!matches!(result, Applied::Rejected(_)), "{result:?}");

    // Failover assignment, in force: another workload is excluded and the
    // trigger consumes the hold.
    let (mut tx, hold) = freed(None);
    let at = hold.expires_at - 1;
    let other = assign(&tx, 99);
    assert_eq!(
        send(&mut tx, CONTROL_ACTOR, 7, at, other),
        Applied::Rejected(ErrorCode::Unavailable)
    );
    let own = assign(&tx, 900);
    assigned(send(&mut tx, CONTROL_ACTOR, 8, at, own));
    assert_eq!(recorded_hold_id(&tx, HOST.node_id), None);

    // At expiry, unswept: the trigger places without consuming the hold.
    let (mut tx, hold) = freed(None);
    let at = hold.expires_at;
    skip_sweep_until(&mut tx, at);
    let own = assign(&tx, 900);
    assigned(send(&mut tx, CONTROL_ACTOR, 7, at, own));
    assert_eq!(recorded_hold_id(&tx, HOST.node_id), Some(hold.hold_id));
    tick(&mut tx, at, 1, at);
    assert_eq!(recorded_hold_id(&tx, HOST.node_id), None);

    // At expiry, unswept: another workload is no longer excluded.
    let (mut tx, hold) = freed(None);
    let at = hold.expires_at;
    skip_sweep_until(&mut tx, at);
    let other = assign(&tx, 99);
    assigned(send(&mut tx, CONTROL_ACTOR, 7, at, other));
    assert_eq!(recorded_hold_id(&tx, HOST.node_id), Some(hold.hold_id));

    // Admission of the priority trigger at expiry, unswept: it is admitted
    // and the hold stays for the sweep, which clears it and its index.
    let urgent = id(2);
    let (mut tx, hold) = freed(Some(urgent));
    let at = hold.expires_at;
    skip_sweep_until(&mut tx, at);
    let admitted = admit_live(&mut tx, 7, at, id(102));
    assert_eq!((admitted.request_id, admitted.node), (urgent, HOST));
    assert_eq!(recorded_hold_id(&tx, HOST.node_id), Some(hold.hold_id));
    tick(&mut tx, at, 1, at);
    assert_eq!(recorded_hold_id(&tx, HOST.node_id), None);
    assert_eq!(
        tx.get(&RecordKey::EphemeralTrigger(obj(
            Collection::Ephemeral { project: PROJECT },
            urgent
        )))
        .unwrap(),
        None
    );
}

/// A history entry names its request by client ID. Deleting the project
/// removes a record only while it is the generation the entry recorded.
#[test]
fn ephemeral_drop_project_follows_history_by_sequence() {
    let (mut tx, _, _, _) = world();
    let request = |n: u128, sequence: u64| {
        let object = obj(Collection::Ephemeral { project: PROJECT }, id(n));
        let value = EphemeralRequest {
            id: object.id,
            generation: sequence + 1,
            project: PROJECT,
            spec: spec(100),
            created_at: 10,
            sequence,
            submitted_turn: 0,
            version: 1,
            state: EphemeralState::Refused,
            refusal: Some(ErrorCode::EphemeralQuota),
            lease: None,
        };
        (object, Resource::Ephemeral(Box::new(value)))
    };
    let position = |sequence: u64| Uuid::from_u128((10u128 << 64) | u128::from(sequence));
    let (own, own_value) = request(1, 3);
    let (other, other_value) = request(2, 7);
    put_resource(&mut tx, Subject::Object(own), own_value);
    put_resource(&mut tx, Subject::Object(other), other_value);
    // The second entry records sequence 4, but the record under that ID is
    // sequence 7.
    tx.put(
        RecordKey::EphemeralHistory(PROJECT),
        Record::EphemeralHistory([(position(3), own), (position(4), other)].into()),
    )
    .unwrap();
    let mut plan = Plan::new(Applied::Empty);
    ephemeral::drop_project(&mut plan, &tx, PROJECT).unwrap();
    let pruned = |object: Object| {
        plan.writes.iter().any(|(key, record)| {
            *key == RecordKey::Subject(Subject::Object(object)) && *record == Record::Pruned
        })
    };
    assert!(pruned(own));
    assert!(!pruned(other));
}

#[test]
fn lease_verifier_requires_live_parents_node_and_notice() {
    let (mut tx, _, owner, account) = world();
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
            generation: LIVE,
            lease_id: scope.lease_id,
        },
    );
    let issue = command(
        owner,
        4,
        None,
        Mutation::IssueLeaseKey {
            scope,
            generation: generation_of(&tx, PROJECT, scope.request_id).unwrap(),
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
    assert_eq!(bulk(&tx, good_proof.clone()), Ok(View::BulkLease(Ok(120))));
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
    let mut removed_owner = tx.clone();
    removed_owner
        .put(
            RecordKey::ProjectGrant(scope.project, account),
            Record::Pruned,
        )
        .unwrap();
    refused(&removed_owner, scope, HOST, verifier, Revoked);
    assert_eq!(
        public(&removed_owner, scope, verifier),
        Err(ErrorCode::NotFound)
    );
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
    // Both IDs and the verifier can still match a credential from a prior generation.
    let mut stale_credential = tx.clone();
    let mut newer_request = request.clone();
    newer_request.generation += 1;
    stale_credential
        .put(
            key.clone(),
            Record::Resource(Resource::Ephemeral(newer_request)),
        )
        .unwrap();
    refused(&stale_credential, scope, HOST, verifier, Revoked);
    assert_eq!(
        public(&stale_credential, scope, verifier),
        Err(ErrorCode::NotFound)
    );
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
    let notices = notices(send(
        &mut tx,
        CONTROL_ACTOR,
        6,
        12,
        Mutation::NoticeEphemeralPreemption {
            trigger: EphemeralPreemption::HigherPriority {
                project: PROJECT,
                request_id: waiting,
                generation: LIVE,
            },
        },
    ));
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
            generation: LIVE,
        },
    );
    // Withdrawing the hold restores a notice that was never finished, as the
    // queue does for every withdrawal, and the same key works again.
    assert!(
        matches!(read_ephemeral(&tx, owner, PROJECT, scope.request_id),
        Ok(View::Resource(Resource::Ephemeral(request))) if request.state == EphemeralState::Ready)
    );
    assert_eq!(
        read(&tx),
        Ok(View::LeaseTarget(LeaseTarget { scope, node: HOST })),
        "a restored lease keeps its key"
    );
    send(
        &mut tx,
        owner,
        8,
        deadline,
        Mutation::ReleaseEphemeral {
            project: PROJECT,
            request_id: scope.request_id,
            generation: LIVE,
        },
    );
    assert_eq!(read(&tx), Err(ErrorCode::NotFound), "release ends the key");
    send(
        &mut tx,
        HOST_ACTOR,
        9,
        deadline,
        Mutation::DestroyEphemeral {
            project: PROJECT,
            request_id: scope.request_id,
            generation: LIVE,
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
            submit(PROJECT, scope.request_id, spec(500)),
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
                generation: LIVE,
                lease_id: scope.lease_id,
            },
        );
        let generation = generation_of(&tx, PROJECT, scope.request_id).unwrap();
        let claim = |previous, verifier| {
            command(
                owner,
                4,
                None,
                Mutation::IssueLeaseKey {
                    scope,
                    generation,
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
        // A claim naming another generation of this request ID changes nothing.
        let mut other_generation = claim(None, original);
        other_generation.operation = Some(Operation {
            id: id(5),
            fingerprint: Fingerprint::of(b"another generation"),
        });
        if let Mutation::IssueLeaseKey { generation, .. } = &mut other_generation.mutation {
            *generation += 1;
        }
        assert_eq!(
            run(&mut tx, other_generation),
            Applied::Rejected(ErrorCode::EphemeralTransition),
        );
        assert_eq!(observed(&tx), View::LeaseKeyPrevious(None));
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

#[test]
fn capacity_returns_commit_whatever_every_node_budget_holds() {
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
        state(
            send(
                &mut tx,
                CONTROL_ACTOR,
                i + 10,
                at,
                Mutation::AdmitEphemeral {
                    expected,
                    lease_id: id(10 + u128::from(i)),
                },
            ),
            EphemeralState::Admitted,
        );
    }
    // A failover hold notices lease 3, and a plain reservation stands.
    let revision = mutation::node_ledger(&tx, HOST.node_id).unwrap().revision;
    assert!(matches!(
        send(
            &mut tx,
            CONTROL_ACTOR,
            20,
            16,
            Mutation::Assign {
                node: HOST,
                expected_revision: revision,
                workload_id: id(950),
                request: PlacementRequest {
                    resources: cpu(10),
                    ..placement_request()
                },
                slot: None,
            },
        ),
        Applied::Resource(Resource::Node(_))
    ));
    let trigger = EphemeralPreemption::Failover {
        node: HOST,
        workload_id: id(900),
        expected_revision: mutation::node_ledger(&tx, HOST.node_id).unwrap().revision,
        request: PlacementRequest {
            failover: true,
            resources: cpu(340),
            ..placement_request()
        },
    };
    assert_eq!(
        notices(send(
            &mut tx,
            CONTROL_ACTOR,
            21,
            16,
            Mutation::NoticeEphemeralPreemption {
                trigger: trigger.clone()
            },
        ))
        .len(),
        1
    );
    state(
        send(
            &mut tx,
            owner,
            22,
            17,
            Mutation::ReleaseEphemeral {
                project: PROJECT,
                request_id: id(1),
                generation: LIVE,
            },
        ),
        EphemeralState::Released,
    );
    // Saturate every metered budget of the host and of control, as heavy
    // permanent report and scheduling traffic on a dual-role node would.
    let budgets = [HOST, CONTROL].into_iter().flat_map(|node| {
        [
            ReceiptBudget::Ordinary(ReceiptPrincipal::Node(node)),
            ReceiptBudget::Scheduler(node),
            ReceiptBudget::Observation(node),
        ]
    });
    for budget in budgets.clone() {
        fill_budget(&mut tx, budget, 17);
    }
    // New scheduling work is refused ...
    assert_eq!(
        send(
            &mut tx,
            CONTROL_ACTOR,
            23,
            18,
            Mutation::NoticeEphemeralPreemption { trigger },
        ),
        Applied::Rejected(ErrorCode::ReceiptQuotaExceeded)
    );
    // ... but every command that only returns capacity commits: the host
    // destroys a released lease and fails a running one, and control
    // withdraws the hold and releases the plain reservation.
    state(
        send(
            &mut tx,
            HOST_ACTOR,
            24,
            18,
            Mutation::DestroyEphemeral {
                project: PROJECT,
                request_id: id(1),
                generation: LIVE,
                lease_id: id(11),
            },
        ),
        EphemeralState::Destroyed,
    );
    state(
        send(
            &mut tx,
            HOST_ACTOR,
            25,
            18,
            Mutation::FailEphemeral {
                project: PROJECT,
                request_id: id(2),
                generation: LIVE,
                lease_id: id(12),
            },
        ),
        EphemeralState::Destroyed,
    );
    assert_eq!(
        send(
            &mut tx,
            CONTROL_ACTOR,
            26,
            18,
            Mutation::CancelEphemeralPreemption {
                node: HOST,
                workload_id: id(900),
                hold_id: LIVE_HOLD,
            },
        ),
        Applied::Empty
    );
    assert_eq!(recorded_hold_id(&tx, HOST.node_id), None);
    let revision = mutation::node_ledger(&tx, HOST.node_id).unwrap().revision;
    assert!(matches!(
        send(
            &mut tx,
            CONTROL_ACTOR,
            27,
            18,
            Mutation::Unassign {
                node: HOST,
                expected_revision: revision,
                workload_id: id(950),
            },
        ),
        Applied::Recorded { .. }
    ));
    // Only lease 3 still holds capacity and quota.
    let ledger = mutation::node_ledger(&tx, HOST.node_id).unwrap();
    assert_eq!(
        ledger.reservations.keys().copied().collect::<Vec<_>>(),
        [id(13)]
    );
    assert_eq!(
        ephemeral::usage(&tx, EphemeralScope::Project { project: PROJECT })
            .unwrap()
            .held
            .resources,
        cpu(200)
    );
    // Cleanup spent nothing from the metered budgets.
    for budget in budgets {
        assert_eq!(
            maintenance::count(&tx, budget).unwrap(),
            u64::from(maintenance::quota(budget).unwrap())
        );
    }
}
