use super::*;

struct Volumes {
    tx: MemoryTransaction,
    operator: Actor,
    owner: Actor,
    project: ProjectScope,
    sequence: u64,
}

impl Volumes {
    fn new() -> Self {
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
        for actor in [HOST, SECOND] {
            let mut node = fixture_node(&tx, actor);
            node.inventory = inventory([4, 1_000_000, ORGANISATION_VOLUME_BYTES, 1700], AT);
            node.cluster
                .roles
                .host
                .extend([HostRole::Container, HostRole::Volume]);
            node.cluster.roles.control = true;
            node.cluster.tenancy = NodeTenancy::Dedicated {
                organisation_id: project.organisation_id,
            };
            node.cluster.budgets.volume_bytes = MAX_VOLUME_BYTES;
            put_node(&mut tx, node);
        }
        Self {
            tx,
            operator,
            owner,
            project,
            sequence: 10_000,
        }
    }

    fn send(&mut self, actor: Actor, version: Option<Version>, mutation: Mutation) -> Applied {
        self.sequence += 1;
        run(
            &mut self.tx,
            command(actor, self.sequence, version, mutation),
        )
    }

    fn create(&mut self, id: u128, size_bytes: u64) -> (Object, Applied) {
        let object = volume_object(self.project, super::id(id));
        let result = self.send(
            self.owner,
            None,
            Mutation::CreateVolume {
                object,
                spec: VolumeSpec {
                    size_bytes,
                    placement: VolumePlacement::Scheduled,
                },
            },
        );
        (object, result)
    }

    fn allocate(&mut self, object: Object, copy_id: Uuid, node: NodeActor) -> Applied {
        let revision = self.ledger(node).revision;
        let version = self.volume(object).version;
        self.send(
            Actor::Node(CONTROL),
            Some(version),
            Mutation::AllocateVolume {
                object,
                copy_id,
                node,
                expected_ledger: revision,
            },
        )
    }

    fn begin(&mut self, object: Object, operation: VolumeOperation) -> Applied {
        let copy = self.copy(object);
        let generation = self.volume(object).generation;
        self.send(
            Actor::Node(copy.node),
            None,
            Mutation::BeginVolumeOperation {
                object,
                copy_id: copy.id,
                generation,
                epoch: copy.epoch,
                operation,
            },
        )
    }

    fn report(&self, object: Object, event: VolumeEvent) -> VolumeReport {
        let copy = self.copy(object);
        let dispatch = copy.dispatch.unwrap();
        VolumeReport {
            operation_id: dispatch.operation_id,
            copy_id: copy.id,
            generation: dispatch.generation,
            epoch: dispatch.epoch,
            consumer: dispatch.consumer,
            sequence: copy.observed_sequence + 1,
            event,
        }
    }

    fn complete(&mut self, object: Object, event: VolumeEvent) -> Applied {
        let copy = self.copy(object);
        let report = self.report(object, event);
        self.send(
            Actor::Node(copy.node),
            None,
            Mutation::ReportVolume { object, report },
        )
    }

    fn volume(&self, object: Object) -> Volume {
        let View::Resource(Resource::Volume(value)) = read_as(
            &self.tx,
            self.owner,
            QueryKind::Get(Subject::Object(object)),
        )
        .unwrap() else {
            panic!("no volume")
        };
        *value
    }

    fn ledger(&self, actor: NodeActor) -> CapacityLedger {
        mutation::node_ledger(&self.tx, actor.node_id).unwrap()
    }

    fn copy(&self, object: Object) -> VolumeCopy {
        let View::VolumeCopy {
            copy: Some(copy), ..
        } = read_as(
            &self.tx,
            Actor::Node(CONTROL),
            QueryKind::VolumeCopy { object },
        )
        .unwrap()
        else {
            panic!("no copy")
        };
        *copy
    }

    fn workload(&mut self, volume: Object, replicas: u16) -> Object {
        let object = obj(
            Collection::Permanent {
                project: self.project,
                resource_kind: PermanentKind::Service,
            },
            id(u128::from(self.sequence)),
        );
        let spec = serde_json::from_value(serde_json::json!({
            "schemaVersion": 1, "name": "with-data",
            "workload": { "kind": "service", "config": {
                "replicas": replicas, "architecture": "aarch64",
                "containers": [{
                    "name":"main","image":{"id":id(50)},"ports":[],"healthCheck":null,
                    "resources":{"cpuMillicores":10,"memoryBytes":0,"diskBytes":4096,"gpuMemoryBytes":0},
                    "restartPolicy":"always","volumes":[{"id":volume.id}],"secrets":[]
                }]
            }}
        })).unwrap();
        assert!(matches!(
            self.send(
                self.owner,
                None,
                Mutation::CreatePermanent {
                    object,
                    spec,
                    manager: PermanentManager::Direct,
                }
            ),
            Applied::Resource(_)
        ));
        object
    }

    fn grant(&mut self, object: Object, replica: u16) -> PermanentWork {
        let expected_revision = self.ledger(HOST).revision;
        let assigned = self.send(
            Actor::Node(HOST),
            None,
            Mutation::AssignPermanent {
                object,
                replica,
                generation: 1,
                node: HOST,
                expected_revision,
            },
        );
        assert!(matches!(assigned, Applied::Resource(_)), "{assigned:?}");
        let Applied::PermanentPermit(permit) = self.send(
            Actor::Node(HOST),
            None,
            Mutation::PermitPermanentReport {
                object,
                replica,
                generation: 1,
                node: HOST,
            },
        ) else {
            panic!("permit refused");
        };
        PermanentWork {
            object,
            replica,
            permit,
        }
    }
}

#[test]
fn volume_plans_reserve_against_revisions_and_keep_fenced_copy_bytes() {
    let mut f = Volumes::new();
    let (volume, created) = f.create(300, MAX_VOLUME_BYTES);
    assert!(matches!(created, Applied::Resource(_)));
    let View::VolumeAllocation(Some(plan)) = read_as(
        &f.tx,
        Actor::Node(CONTROL),
        QueryKind::PlanVolume { object: volume },
    )
    .unwrap() else {
        panic!("no plan")
    };
    assert_eq!(plan.node, HOST);
    assert!(matches!(
        f.allocate(volume, id(400), HOST),
        Applied::Resource(_)
    ));
    let losing_ledger = f.ledger(SECOND);
    assert_eq!(
        f.send(
            Actor::Node(CONTROL),
            Some(plan.volume_version),
            Mutation::AllocateVolume {
                object: volume,
                copy_id: id(401),
                node: SECOND,
                expected_ledger: losing_ledger.revision,
            }
        ),
        Applied::PermanentVersionConflict { version: 2 }
    );
    assert_eq!(f.ledger(SECOND), losing_ledger);

    let (extra, _) = f.create(301, 4096);
    let at_limit = f.ledger(HOST);
    assert_eq!(
        f.allocate(extra, id(401), HOST),
        Applied::Rejected(ErrorCode::VolumeContribution)
    );
    assert_eq!(f.ledger(HOST), at_limit);
    assert!(matches!(
        f.allocate(extra, id(401), SECOND),
        Applied::Resource(_)
    ));
    f.begin(volume, VolumeOperation::Provision);
    assert!(matches!(
        f.complete(
            volume,
            VolumeEvent::Provisioned {
                size_bytes: MAX_VOLUME_BYTES
            }
        ),
        Applied::Resource(_)
    ));

    let workload = f.workload(volume, 1);
    // Fixture compute disk is explicitly budgeted alongside copy occupancy.
    let mut host = fixture_node(&f.tx, HOST);
    host.cluster.budgets.permanent.disk_bytes = 4096;
    put_node(&mut f.tx, host);
    f.grant(workload, 0);
    let expected_revision = f.ledger(HOST).revision;
    assert!(matches!(
        f.send(
            Actor::Node(CONTROL),
            None,
            Mutation::SetPlacementHold {
                node: HOST,
                expected_revision,
                hold: PlacementHold {
                    fenced: true,
                    draining: true
                },
            }
        ),
        Applied::Resource(_)
    ));
    let retained = f.ledger(HOST);
    let mut host = fixture_node(&f.tx, HOST);
    host.cluster.roles.host.remove(&HostRole::Volume);
    assert_eq!(
        f.send(
            f.operator,
            Some(host.version),
            Mutation::ConfigureNode {
                node: HOST,
                name: None,
                roles: Some(host.cluster.roles),
                budgets: None,
                tenancy: None,
            }
        ),
        Applied::Rejected(ErrorCode::RoleHasReservations)
    );
    assert_eq!(
        f.send(
            f.operator,
            Some(host.version),
            Mutation::RemoveNode {
                node: HOST,
                force: false
            }
        ),
        Applied::Rejected(ErrorCode::NodeHasReservations)
    );
    assert!(retained.reservations.is_empty());
    assert_eq!(
        retained.volume_copies.get(&id(400)),
        Some(&MAX_VOLUME_BYTES)
    );
}

#[test]
fn volume_logical_quota_is_exact_and_delete_retains_tombstone() {
    let mut f = Volumes::new();
    for index in 0..4 {
        let (_, outcome) = f.create(300 + index, MAX_VOLUME_BYTES);
        assert!(matches!(outcome, Applied::Resource(_)));
    }
    assert_eq!(
        f.create(304, 4096).1,
        Applied::Rejected(ErrorCode::VolumeQuota)
    );
    let first = volume_object(f.project, id(300));
    assert_eq!(
        f.send(f.owner, Some(1), Mutation::DeleteVolume { object: first }),
        Applied::Empty
    );
    assert_eq!(
        f.create(300, 4096).1,
        Applied::Rejected(ErrorCode::AlreadyExists)
    );
    assert!(matches!(f.create(304, 4096).1, Applied::Resource(_)));
    let organisation = EphemeralScope::Organisation {
        organisation_id: f.project.organisation_id,
    };
    f.tx.put(
        RecordKey::VolumeUsage(organisation),
        Record::VolumeBytes(ORGANISATION_VOLUME_BYTES - 4096),
    )
    .unwrap();
    assert!(matches!(f.create(305, 4096).1, Applied::Resource(_)));
    assert_eq!(
        f.create(306, 4096).1,
        Applied::Rejected(ErrorCode::VolumeQuota)
    );
}

#[test]
fn volume_attachment_requires_exact_committed_dispatch_and_detach_proof() {
    let mut f = Volumes::new();
    let (volume, _) = f.create(300, 4096);
    assert!(matches!(
        f.allocate(volume, id(400), HOST),
        Applied::Resource(_)
    ));
    let Applied::VolumeDispatch(provision) = f.begin(volume, VolumeOperation::Provision) else {
        panic!("no provision dispatch");
    };
    assert_eq!(
        f.begin(volume, VolumeOperation::Provision),
        Applied::VolumeDispatch(provision)
    );
    assert!(matches!(
        f.complete(volume, VolumeEvent::Provisioned { size_bytes: 4096 }),
        Applied::Resource(_)
    ));

    let mut host = fixture_node(&f.tx, HOST);
    host.cluster.budgets.permanent.disk_bytes = 8192;
    put_node(&mut f.tx, host);
    let object = f.workload(volume, 1);
    let second_object = f.workload(volume, 1);
    let first = f.grant(object, 0);
    let second = f.grant(second_object, 0);
    let mut host = fixture_node(&f.tx, HOST);
    host.cluster.roles.control = false;
    put_node(&mut f.tx, host);
    f.begin(volume, VolumeOperation::Observe);
    assert_eq!(
        f.send(
            Actor::Node(HOST),
            None,
            Mutation::GrantVolumeAttachments { work: first }
        ),
        Applied::Rejected(ErrorCode::VolumeWriterBusy)
    );
    f.complete(
        volume,
        VolumeEvent::Observed {
            state: VolumeEngineState::Ready,
            size_bytes: Some(4096),
        },
    );
    assert!(matches!(
        f.send(
            Actor::Node(HOST),
            None,
            Mutation::UpdatePermanentRun {
                work: first,
                update: PermanentRunUpdate::Track { retiring: false }
            }
        ),
        Applied::Resource(_) | Applied::Empty
    ));
    let mark = Mutation::UpdatePermanentRun {
        work: first,
        update: PermanentRunUpdate::MarkDispatched {
            operation_id: id(553),
            unstarted: false,
        },
    };
    assert_eq!(
        f.send(Actor::Node(HOST), None, mark.clone()),
        Applied::Rejected(ErrorCode::PermanentReportStale)
    );
    assert_eq!(
        f.send(
            Actor::Node(HOST),
            None,
            Mutation::GrantVolumeAttachments { work: first }
        ),
        Applied::Empty
    );
    assert_eq!(f.copy(volume).attachment.unwrap().first_dispatch, None);
    assert_eq!(
        f.send(
            Actor::Node(HOST),
            None,
            Mutation::GrantVolumeAttachments { work: second }
        ),
        Applied::Rejected(ErrorCode::VolumeWriterBusy)
    );

    let Applied::VolumeDispatch(attach) = f.begin(
        volume,
        VolumeOperation::Attach {
            exposure: VolumeExposure::Descriptor,
        },
    ) else {
        panic!("no attach dispatch");
    };
    assert_eq!(
        f.copy(volume).attachment.unwrap().first_dispatch,
        Some(attach.operation_id)
    );
    assert_eq!(
        f.begin(
            volume,
            VolumeOperation::Attach {
                exposure: VolumeExposure::Descriptor
            }
        ),
        Applied::VolumeDispatch(attach)
    );
    let report = f.report(volume, VolumeEvent::Attached);
    for actor in [
        Actor::Internal,
        Actor::Node(SECOND),
        Actor::Node(NodeActor {
            incarnation: 2,
            ..HOST
        }),
    ] {
        assert_eq!(
            f.send(
                actor,
                None,
                Mutation::ReportVolume {
                    object: volume,
                    report
                }
            ),
            Applied::Rejected(ErrorCode::VolumeReportAuthority)
        );
    }
    for stale in [
        VolumeReport {
            epoch: report.epoch - 1,
            ..report
        },
        VolumeReport {
            generation: report.generation + 1,
            ..report
        },
        VolumeReport {
            copy_id: id(404),
            ..report
        },
        VolumeReport {
            consumer: Some(second),
            ..report
        },
        VolumeReport {
            operation_id: report.operation_id + 1,
            ..report
        },
    ] {
        assert_eq!(
            f.send(
                Actor::Node(HOST),
                None,
                Mutation::ReportVolume {
                    object: volume,
                    report: stale
                }
            ),
            Applied::Rejected(ErrorCode::VolumeReportStale)
        );
    }
    assert!(matches!(
        f.complete(volume, VolumeEvent::Attached),
        Applied::Resource(_)
    ));
    assert_eq!(
        f.begin(volume, VolumeOperation::ResolveDetach { proof_id: id(500) }),
        Applied::Rejected(ErrorCode::VolumeNotReady)
    );
    assert!(matches!(
        f.send(
            Actor::Node(HOST),
            None,
            Mutation::ReportPermanent {
                object,
                report: ReplicaReport {
                    permit_id: first.permit.id,
                    replica: 0,
                    generation: 1,
                    sequence: 1,
                    exits: 0,
                    restarts: 0,
                    state: ReplicaState::Stopped,
                    stop_evidence: Some(StopEvidence::AbsenceConfirmed)
                },
            }
        ),
        Applied::Resource(_)
    ));
    let workload_id = permanent_assignment(object, 0);
    f.tx.put(
        RecordKey::AssignmentRevision(workload_id),
        Record::ExecutionRevision(first.permit.reservation_revision.unwrap() + 1),
    )
    .unwrap();
    assert_eq!(
        f.send(
            Actor::Node(CONTROL),
            None,
            Mutation::PermitPermanentReport {
                object,
                replica: 0,
                generation: first.generation(),
                node: HOST,
            }
        ),
        Applied::Rejected(ErrorCode::VolumeWriterBusy)
    );
    f.begin(volume, VolumeOperation::Detach);
    f.complete(volume, VolumeEvent::DetachUnknown);
    assert_eq!(
        f.send(
            Actor::Node(HOST),
            None,
            Mutation::GrantVolumeAttachments { work: second }
        ),
        Applied::Rejected(ErrorCode::VolumeDetachHeld)
    );
    let copy = f.copy(volume);
    assert_eq!(
        f.send(
            f.operator,
            None,
            Mutation::ClearVolumeHold {
                object: volume,
                copy_id: copy.id,
                epoch: copy.epoch
            }
        ),
        Applied::Empty
    );
    let audit_key = RecordKey::VolumeRecoveryAudit {
        actor: id(101),
        operation_id: id(u128::from(f.sequence)),
        object: volume,
        action: VolumeRecoveryAction::ClearHold,
        at: AT + f.sequence,
    };
    assert!(matches!(
        f.tx.get(&audit_key).unwrap(),
        Some(Record::VolumeRecoveryAudit(audit))
            if audit.copy_id == copy.id && audit.epoch == copy.epoch && audit.node == HOST
                && audit.action == VolumeRecoveryAction::ClearHold
    ));
    assert_eq!(
        f.send(
            Actor::Node(HOST),
            None,
            Mutation::GrantVolumeAttachments { work: second }
        ),
        Applied::Rejected(ErrorCode::VolumeWriterBusy)
    );
    f.begin(volume, VolumeOperation::ResolveDetach { proof_id: id(500) });
    assert_eq!(
        f.complete(
            volume,
            VolumeEvent::Detached {
                proof_id: Some(id(501))
            }
        ),
        Applied::Rejected(ErrorCode::VolumeReportStale)
    );
    assert!(matches!(
        f.complete(
            volume,
            VolumeEvent::Detached {
                proof_id: Some(id(500))
            }
        ),
        Applied::Resource(_)
    ));
    assert_eq!(
        f.send(
            Actor::Node(HOST),
            None,
            Mutation::GrantVolumeAttachments { work: second }
        ),
        Applied::Empty
    );
    assert!(f.copy(volume).epoch > attach.epoch);
    let version = f.volume(volume).version;
    assert_eq!(
        f.send(
            f.owner,
            Some(version),
            Mutation::DeleteVolume { object: volume }
        ),
        Applied::Rejected(ErrorCode::VolumeReferenced)
    );
}

#[test]
fn volume_observations_retain_ownership_and_the_confirmed_detach_releases_it() {
    let mut f = Volumes::new();
    let (volume, _) = f.create(300, 4096);
    assert_eq!(
        f.volume(volume).conditions,
        [VolumeCondition::AllocationPending]
    );
    f.allocate(volume, id(400), HOST);
    assert_eq!(
        f.volume(volume).conditions,
        [VolumeCondition::ProvisionPending]
    );
    f.begin(volume, VolumeOperation::Observe);
    f.complete(
        volume,
        VolumeEvent::Observed {
            state: VolumeEngineState::Unowned,
            size_bytes: Some(4096),
        },
    );
    assert_eq!(f.volume(volume).conditions, [VolumeCondition::Unavailable]);
    assert_eq!(
        f.begin(volume, VolumeOperation::Provision),
        Applied::Rejected(ErrorCode::VolumeNotReady)
    );
    f.begin(volume, VolumeOperation::Observe);
    f.complete(
        volume,
        VolumeEvent::Observed {
            state: VolumeEngineState::Missing,
            size_bytes: None,
        },
    );
    f.begin(volume, VolumeOperation::Provision);
    f.complete(volume, VolumeEvent::Provisioned { size_bytes: 4096 });
    let mut host = fixture_node(&f.tx, HOST);
    host.cluster.budgets.permanent.disk_bytes = 4096;
    put_node(&mut f.tx, host);
    let object = f.workload(volume, 1);
    let work = f.grant(object, 0);
    assert_eq!(
        f.send(
            Actor::Node(HOST),
            None,
            Mutation::GrantVolumeAttachments { work }
        ),
        Applied::Empty
    );
    assert_eq!(
        f.volume(volume).conditions,
        [VolumeCondition::AttachmentPending]
    );
    f.begin(
        volume,
        VolumeOperation::Attach {
            exposure: VolumeExposure::Descriptor,
        },
    );
    f.complete(volume, VolumeEvent::Attached);
    f.begin(volume, VolumeOperation::Observe);
    f.complete(
        volume,
        VolumeEvent::Observed {
            state: VolumeEngineState::AttachedLive,
            size_bytes: Some(4096),
        },
    );
    assert!(f.volume(volume).conditions.is_empty());
    for state in [
        VolumeEngineState::AttachedUncertain,
        VolumeEngineState::Missing,
        VolumeEngineState::OwnershipMismatch,
        VolumeEngineState::Unowned,
        VolumeEngineState::Deleted,
        VolumeEngineState::Ready,
    ] {
        f.begin(volume, VolumeOperation::Observe);
        f.complete(
            volume,
            VolumeEvent::Observed {
                state,
                size_bytes: Some(4096),
            },
        );
        assert_eq!(
            f.volume(volume).conditions,
            [
                VolumeCondition::Unavailable,
                VolumeCondition::DetachUnconfirmed
            ]
        );
        assert_eq!(f.copy(volume).attachment.unwrap().work, work);
        assert_eq!(f.ledger(HOST).volume_copies.get(&id(400)), Some(&4096));
    }
    let copy = f.copy(volume);
    assert_eq!(
        f.send(
            f.operator,
            None,
            Mutation::ClearVolumeHold {
                object: volume,
                copy_id: copy.id,
                epoch: copy.epoch,
            }
        ),
        Applied::Empty
    );
    f.begin(volume, VolumeOperation::Observe);
    f.complete(
        volume,
        VolumeEvent::Observed {
            state: VolumeEngineState::AttachedLive,
            size_bytes: Some(4096),
        },
    );
    assert!(f.volume(volume).conditions.is_empty());
    assert_eq!(f.copy(volume).observed_bytes, Some(4096));
    assert!(matches!(
        f.send(
            Actor::Node(HOST),
            None,
            Mutation::ReportPermanent {
                object,
                report: ReplicaReport {
                    permit_id: work.permit.id,
                    replica: 0,
                    generation: work.permit.generation,
                    sequence: 1,
                    exits: 0,
                    restarts: 0,
                    state: ReplicaState::Stopped,
                    stop_evidence: Some(StopEvidence::AbsenceConfirmed),
                }
            }
        ),
        Applied::Resource(_)
    ));
    assert!(matches!(
        f.begin(volume, VolumeOperation::Detach),
        Applied::VolumeDispatch(_)
    ));
    assert!(matches!(
        f.complete(volume, VolumeEvent::Detached { proof_id: None }),
        Applied::Resource(_)
    ));

    assert!(f.copy(volume).attachment.is_none());
    assert!(!engine_floor(&f, HOST, volume).unwrap().attach_authorized);
    f.begin(volume, VolumeOperation::Observe);
    f.complete(
        volume,
        VolumeEvent::Observed {
            state: VolumeEngineState::AttachedLive,
            size_bytes: Some(4096),
        },
    );
    assert_eq!(f.volume(volume).conditions, [VolumeCondition::Unavailable]);
    f.begin(volume, VolumeOperation::Observe);
    f.complete(
        volume,
        VolumeEvent::Observed {
            state: VolumeEngineState::Ready,
            size_bytes: Some(4096),
        },
    );
    assert!(f.volume(volume).conditions.is_empty());
}

#[test]
fn volume_parent_and_references_are_project_scoped() {
    let mut f = Volumes::new();
    let (own, _) = f.create(300, 4096);
    let parent = project_object(f.project);
    assert_eq!(
        f.send(f.owner, Some(1), Mutation::Delete { object: parent }),
        Applied::Rejected(ErrorCode::ParentNotEmpty)
    );
    assert_eq!(
        f.send(f.owner, Some(1), Mutation::DeleteVolume { object: own }),
        Applied::Empty
    );
    assert_eq!(
        f.send(f.owner, Some(1), Mutation::Delete { object: parent }),
        Applied::Empty
    );

    let mut f = Volumes::new();
    let missing = volume_object(f.project, id(301));
    let workload = f.workload(missing, 1);
    let requirements = |f: &Volumes| {
        let View::PermanentExecution(view) = read_as(
            &f.tx,
            Actor::Node(HOST),
            QueryKind::PermanentExecution {
                object: workload,
                replica: 0,
            },
        )
        .unwrap() else {
            panic!("no workload execution view")
        };
        view.volumes
    };
    let expected = requirements(&f);
    assert_eq!(
        expected.access,
        VolumeAccess::Blocked(ErrorCode::VolumeNotReady)
    );
    let foreign = ProjectScope {
        organisation_id: id(132),
        project_id: id(133),
    };
    let (foreign_owner, account) = put_person(&mut f.tx, 21, false);
    put_tenant(
        &mut f.tx,
        foreign,
        &[(account, OrganisationRole::Owner, ProjectRole::Owner)],
    );
    let mut node = fixture_node(&f.tx, SECOND);
    node.cluster.tenancy = NodeTenancy::Dedicated {
        organisation_id: foreign.organisation_id,
    };
    put_node(&mut f.tx, node);
    let object = volume_object(foreign, missing.id);
    assert!(matches!(
        f.send(
            foreign_owner,
            None,
            Mutation::CreateVolume {
                object,
                spec: VolumeSpec {
                    size_bytes: 4096,
                    placement: VolumePlacement::Scheduled
                },
            }
        ),
        Applied::Resource(_)
    ));
    assert!(matches!(
        f.send(
            Actor::Node(CONTROL),
            Some(1),
            Mutation::AllocateVolume {
                object,
                copy_id: id(450),
                node: SECOND,
                expected_ledger: 1,
            }
        ),
        Applied::Resource(_)
    ));
    let Applied::VolumeDispatch(provision) = f.send(
        Actor::Node(SECOND),
        None,
        Mutation::BeginVolumeOperation {
            object,
            copy_id: id(450),
            generation: 1,
            epoch: 1,
            operation: VolumeOperation::Provision,
        },
    ) else {
        panic!("no provision dispatch")
    };
    assert!(matches!(
        f.send(
            Actor::Node(SECOND),
            None,
            Mutation::ReportVolume {
                object,
                report: VolumeReport {
                    operation_id: provision.operation_id,
                    copy_id: id(450),
                    generation: 1,
                    epoch: 1,
                    consumer: None,
                    sequence: 1,
                    event: VolumeEvent::Provisioned { size_bytes: 4096 },
                },
            }
        ),
        Applied::Resource(_)
    ));
    assert_eq!(requirements(&f), expected);
}

fn engine_floor(f: &Volumes, actor: NodeActor, object: Object) -> Option<VolumeEngineFloor> {
    let View::VolumeEngineFloor(floor) = read_as(
        &f.tx,
        Actor::Node(actor),
        QueryKind::VolumeEngineFloor {
            volume_id: volume_engine_id(object),
        },
    )
    .unwrap() else {
        panic!("no floor response")
    };
    floor
}

#[test]
fn path_attachment_replay_and_detach_use_the_exact_committed_identity() {
    let mut f = Volumes::new();
    let (volume, _) = f.create(300, 4096);
    f.allocate(volume, id(400), HOST);
    f.begin(volume, VolumeOperation::Provision);
    assert!(matches!(
        f.complete(volume, VolumeEvent::Provisioned { size_bytes: 4096 }),
        Applied::Resource(_)
    ));
    let mut host = fixture_node(&f.tx, HOST);
    host.cluster.budgets.permanent.disk_bytes = 4096;
    put_node(&mut f.tx, host);
    let workload = f.workload(volume, 1);
    let work = f.grant(workload, 0);
    assert_eq!(
        f.send(
            Actor::Node(HOST),
            None,
            Mutation::GrantVolumeAttachments { work }
        ),
        Applied::Empty
    );

    let path = VolumeOperation::Attach {
        exposure: VolumeExposure::Path,
    };
    let copy = f.copy(volume);
    let replay = command(
        Actor::Node(HOST),
        f.sequence + 1,
        None,
        Mutation::BeginVolumeOperation {
            object: volume,
            copy_id: copy.id,
            generation: f.volume(volume).generation,
            epoch: copy.epoch,
            operation: path,
        },
    );
    let Applied::VolumeDispatch(marked) = f.begin(volume, path) else {
        panic!("no attach")
    };
    assert_eq!(f.begin(volume, path), Applied::VolumeDispatch(marked));
    assert_eq!(
        f.copy(volume).attachment.unwrap().exposure,
        Some(VolumeExposure::Path)
    );
    assert_eq!(
        f.begin(
            volume,
            VolumeOperation::Attach {
                exposure: VolumeExposure::Descriptor
            }
        ),
        Applied::Rejected(ErrorCode::VolumeNotReady)
    );
    assert!(matches!(
        f.complete(volume, VolumeEvent::Attached),
        Applied::Resource(_)
    ));
    assert_eq!(
        f.begin(volume, VolumeOperation::Detach),
        Applied::Rejected(ErrorCode::VolumeNotReady)
    );
    let copy = f.copy(volume);
    let proof = volume_detach_proof_id(volume, &copy).unwrap();

    assert!(matches!(
        f.send(
            Actor::Node(HOST),
            None,
            Mutation::ReportPermanent {
                object: workload,
                report: ReplicaReport {
                    permit_id: work.permit.id,
                    replica: 0,
                    generation: work.permit.generation,
                    sequence: 1,
                    exits: 0,
                    restarts: 0,
                    state: ReplicaState::Stopped,
                    stop_evidence: Some(StopEvidence::AbsenceConfirmed),
                }
            }
        ),
        Applied::Resource(_)
    ));
    let Applied::VolumeDispatch(detach) = f.begin(volume, VolumeOperation::Detach) else {
        panic!("no detach")
    };
    assert_eq!(detach.proof_id, Some(proof));
    assert_eq!(detach.consumer, Some(work));
    let other_execution = VolumeAttachment {
        work: PermanentWork {
            permit: ReportPermit {
                id: work.permit.id + 1,
                ..work.permit
            },
            ..work
        },
        ..copy.attachment.unwrap()
    };
    for wrong_proof in [
        None,
        volume_detach_proof_id(
            volume,
            &VolumeCopy {
                id: id(401),
                ..copy
            },
        ),
        volume_detach_proof_id(
            volume,
            &VolumeCopy {
                engine_generation: copy.engine_generation + 1,
                ..copy
            },
        ),
        volume_detach_proof_id(
            volume,
            &VolumeCopy {
                epoch: copy.epoch + 1,
                ..copy
            },
        ),
        volume_detach_proof_id(
            volume,
            &VolumeCopy {
                attachment: Some(other_execution),
                ..copy
            },
        ),
    ] {
        assert_eq!(
            f.complete(
                volume,
                VolumeEvent::Detached {
                    proof_id: wrong_proof
                }
            ),
            Applied::Rejected(ErrorCode::VolumeReportStale)
        );
        assert!(f.copy(volume).attachment.is_some());
    }
    assert!(matches!(
        f.complete(
            volume,
            VolumeEvent::Detached {
                proof_id: Some(proof)
            }
        ),
        Applied::Resource(_)
    ));
    assert!(f.copy(volume).attachment.is_none());
    assert_eq!(run(&mut f.tx, replay), Applied::VolumeDispatch(marked));
    let detached_floor = engine_floor(&f, HOST, volume).unwrap();
    assert_eq!(detached_floor.epoch, marked.epoch);
    assert!(!detached_floor.attach_authorized);
}

#[test]
fn engine_floors_are_scoped_paginated_and_keep_deleted_ids() {
    let mut f = Volumes::new();
    let (volume, _) = f.create(300, 4096);
    let (retired, _) = f.create(301, 4096);
    let (remote, _) = f.create(302, 4096);
    assert!(matches!(
        f.allocate(volume, id(400), HOST),
        Applied::Resource(_)
    ));
    assert!(matches!(
        f.allocate(retired, id(401), HOST),
        Applied::Resource(_)
    ));
    assert!(matches!(
        f.allocate(remote, id(402), SECOND),
        Applied::Resource(_)
    ));
    assert!(engine_floor(&f, HOST, remote).is_none());
    assert!(engine_floor(&f, SECOND, volume).is_none());
    assert_eq!(
        read_as(
            &f.tx,
            Actor::Node(NodeActor {
                incarnation: HOST.incarnation + 1,
                ..HOST
            }),
            QueryKind::VolumeEngineFloors {
                after: None,
                limit: 1
            }
        ),
        Err(ErrorCode::VolumeReportAuthority)
    );

    let page = |f: &Volumes, after| {
        let View::VolumeEngineFloors(page) = read_as(
            &f.tx,
            Actor::Node(HOST),
            QueryKind::VolumeEngineFloors { after, limit: 1 },
        )
        .unwrap() else {
            panic!("no floors")
        };
        page
    };
    let first = page(&f, None);
    let second = page(&f, first.next_after);
    assert_eq!(first.revision, second.revision);
    assert!(second.next_after.is_none());
    assert!(first.items[0].volume_id < second.items[0].volume_id);
    assert_eq!(
        [first.items[0].volume_id, second.items[0].volume_id]
            .into_iter()
            .collect::<BTreeSet<_>>(),
        [volume_engine_id(volume), volume_engine_id(retired)]
            .into_iter()
            .collect()
    );
    let same_public_id = volume_object(
        ProjectScope {
            project_id: id(999),
            ..f.project
        },
        volume.id,
    );
    assert_ne!(volume_engine_id(same_public_id), volume_engine_id(volume));

    let allocated = engine_floor(&f, HOST, volume).unwrap();
    assert!(allocated.answered_epoch.is_none());
    f.begin(volume, VolumeOperation::Provision);
    f.complete(volume, VolumeEvent::Provisioned { size_bytes: 4096 });
    assert!(matches!(
        f.send(
            f.owner,
            Some(f.volume(volume).version),
            Mutation::GrowVolume {
                object: volume,
                size_bytes: 8192
            }
        ),
        Applied::Resource(_)
    ));
    assert_eq!(f.volume(volume).generation, 2);
    let old = engine_floor(&f, HOST, volume).unwrap();
    assert_eq!(
        old,
        VolumeEngineFloor {
            answered_epoch: Some(1),
            ..allocated
        }
    );
    let started_revision = page(&f, None).revision;
    f.begin(volume, VolumeOperation::Grow);
    f.complete(volume, VolumeEvent::Grown { size_bytes: 8192 });
    let mut host = fixture_node(&f.tx, HOST);
    host.cluster.budgets.permanent.disk_bytes = 4096;
    put_node(&mut f.tx, host);
    let workload = f.workload(volume, 1);
    let work = f.grant(workload, 0);
    assert_eq!(
        f.send(
            Actor::Node(HOST),
            None,
            Mutation::GrantVolumeAttachments { work }
        ),
        Applied::Empty
    );
    assert_eq!(
        engine_floor(&f, HOST, volume),
        Some(VolumeEngineFloor {
            epoch: old.epoch + 1,
            attach_authorized: true,
            ..old
        })
    );
    assert_eq!(page(&f, None).revision, started_revision + 1);

    assert_eq!(
        f.send(
            f.owner,
            Some(f.volume(retired).version),
            Mutation::DeleteVolume { object: retired }
        ),
        Applied::Empty
    );
    assert!(engine_floor(&f, HOST, retired).unwrap().deleted);
    assert_eq!(page(&f, None).revision, started_revision + 2);
}

#[test]
fn final_engine_refusals_end_dispatch_without_releasing_ownership() {
    let mut f = Volumes::new();
    let (volume, _) = f.create(300, 4096);
    let copy_id = id(400);
    f.allocate(volume, copy_id, HOST);
    let Applied::VolumeDispatch(provision) = f.begin(volume, VolumeOperation::Provision) else {
        panic!("no provision dispatch");
    };
    assert_eq!(provision.size_bytes, Some(4096));
    let refused = |reason| VolumeEvent::Refused { reason };
    assert_eq!(
        f.send(
            f.owner,
            Some(f.volume(volume).version),
            Mutation::GrowVolume {
                object: volume,
                size_bytes: 8192,
            }
        ),
        Applied::Rejected(ErrorCode::VolumeWriterBusy)
    );
    let late = f.report(volume, VolumeEvent::Provisioned { size_bytes: 4096 });
    f.complete(volume, refused(VolumeRefusal::Missing));
    assert!(f
        .volume(volume)
        .conditions
        .contains(&VolumeCondition::EngineRefused));
    assert!(f.copy(volume).dispatch.is_none());
    assert_eq!(f.ledger(HOST).volume_copies.get(&copy_id), Some(&4096));
    let Applied::VolumeDispatch(retry) = f.begin(volume, VolumeOperation::Provision) else {
        panic!("no retry after definite absence");
    };
    assert_ne!(retry.operation_id, provision.operation_id);
    f.complete(volume, refused(VolumeRefusal::Rejected));
    f.begin(volume, VolumeOperation::Observe);
    f.complete(
        volume,
        VolumeEvent::Observed {
            state: VolumeEngineState::Missing,
            size_bytes: None,
        },
    );
    let Applied::VolumeDispatch(after_observation) = f.begin(volume, VolumeOperation::Provision)
    else {
        panic!("no retry after the engine observed definite absence");
    };
    assert_ne!(after_observation.operation_id, retry.operation_id);
    assert_eq!(
        f.send(
            Actor::Node(HOST),
            None,
            Mutation::ReportVolume {
                object: volume,
                report: late
            }
        ),
        Applied::Rejected(ErrorCode::VolumeReportStale)
    );
    f.complete(volume, VolumeEvent::Provisioned { size_bytes: 4096 });
    assert!(matches!(
        f.send(
            f.owner,
            Some(f.volume(volume).version),
            Mutation::GrowVolume {
                object: volume,
                size_bytes: 8192,
            }
        ),
        Applied::Resource(_)
    ));
    let Applied::VolumeDispatch(grow) = f.begin(volume, VolumeOperation::Grow) else {
        panic!("no grow dispatch");
    };
    assert_eq!(grow.size_bytes, Some(8192));
    f.complete(volume, refused(VolumeRefusal::Rejected));
    assert!(f.copy(volume).dispatch.is_none());
    assert_eq!(f.ledger(HOST).volume_copies.get(&copy_id), Some(&8192));
    f.begin(volume, VolumeOperation::Grow);
    f.complete(volume, VolumeEvent::Grown { size_bytes: 8192 });
    assert!(f.volume(volume).conditions.is_empty());

    assert!(matches!(
        f.send(
            f.owner,
            Some(f.volume(volume).version),
            Mutation::DeleteVolume { object: volume }
        ),
        Applied::Resource(_)
    ));
    for reason in [VolumeRefusal::Unowned, VolumeRefusal::OwnershipMismatch] {
        assert!(matches!(
            f.begin(volume, VolumeOperation::Delete),
            Applied::VolumeDispatch(_)
        ));
        f.complete(volume, refused(reason));
        assert!(f.copy(volume).dispatch.is_none());
        assert!(f.copy(volume).ownership_uncertain);
        assert!(f
            .volume(volume)
            .conditions
            .contains(&VolumeCondition::EngineRefused));
        assert_eq!(f.ledger(HOST).volume_copies.get(&copy_id), Some(&8192));
    }
    assert!(matches!(
        f.begin(volume, VolumeOperation::Delete),
        Applied::VolumeDispatch(_)
    ));
    assert_eq!(f.complete(volume, VolumeEvent::Deleted), Applied::Empty);
    assert!(!f.ledger(HOST).volume_copies.contains_key(&copy_id));
    assert!(engine_floor(&f, HOST, volume).unwrap().deleted);
}

#[test]
fn final_attachment_refusals_require_proof_before_releasing_the_writer() {
    let mut f = Volumes::new();
    let (volume, _) = f.create(300, 4096);
    f.allocate(volume, id(400), HOST);
    f.begin(volume, VolumeOperation::Provision);
    f.complete(volume, VolumeEvent::Provisioned { size_bytes: 4096 });
    let mut host = fixture_node(&f.tx, HOST);
    host.cluster.budgets.permanent.disk_bytes = 8192;
    put_node(&mut f.tx, host);
    let workload = f.workload(volume, 1);
    let other = f.workload(volume, 1);
    let work = f.grant(workload, 0);
    let replacement = f.grant(other, 0);
    let grant = |work| Mutation::GrantVolumeAttachments { work };
    assert_eq!(f.send(Actor::Node(HOST), None, grant(work)), Applied::Empty);
    f.begin(
        volume,
        VolumeOperation::Attach {
            exposure: VolumeExposure::Path,
        },
    );
    let refusal = VolumeEvent::Refused {
        reason: VolumeRefusal::OwnershipMismatch,
    };
    assert!(matches!(f.complete(volume, refusal), Applied::Resource(_)));
    assert!(f.copy(volume).dispatch.is_none());
    assert_eq!(f.copy(volume).attachment.unwrap().work, work);
    assert!(!engine_floor(&f, HOST, volume).unwrap().attach_authorized);
    assert_eq!(
        f.send(Actor::Node(HOST), None, grant(replacement)),
        Applied::Rejected(ErrorCode::VolumeDetachHeld)
    );
    assert_eq!(
        f.begin(volume, VolumeOperation::Detach),
        Applied::Rejected(ErrorCode::VolumeNotReady)
    );

    assert!(matches!(
        f.send(
            Actor::Node(HOST),
            None,
            Mutation::ReportPermanent {
                object: workload,
                report: ReplicaReport {
                    permit_id: work.permit.id,
                    replica: work.replica,
                    generation: work.generation(),
                    sequence: 1,
                    exits: 0,
                    restarts: 0,
                    state: ReplicaState::Stopped,
                    stop_evidence: Some(StopEvidence::AbsenceConfirmed),
                },
            }
        ),
        Applied::Resource(_)
    ));
    assert!(matches!(
        f.begin(volume, VolumeOperation::Detach),
        Applied::VolumeDispatch(_)
    ));
    f.complete(volume, refusal);
    assert!(f.copy(volume).dispatch.is_none());
    assert_eq!(f.copy(volume).attachment.unwrap().work, work);
    let Applied::VolumeDispatch(detach) = f.begin(volume, VolumeOperation::Detach) else {
        panic!("no detach retry");
    };
    assert!(detach.proof_id.is_some());
    assert!(matches!(
        f.complete(
            volume,
            VolumeEvent::Detached {
                proof_id: detach.proof_id
            }
        ),
        Applied::Resource(_)
    ));
    assert!(f.copy(volume).attachment.is_none());
    assert_eq!(f.ledger(HOST).volume_copies.get(&id(400)), Some(&4096));
}

#[test]
fn removed_copies_hold_their_bytes_until_audited_discard() {
    let mut f = Volumes::new();
    let (volume, _) = f.create(300, 4096);
    let copy_id = id(400);
    f.allocate(volume, copy_id, HOST);
    f.begin(volume, VolumeOperation::Provision);
    let late = f.report(volume, VolumeEvent::Provisioned { size_bytes: 4096 });
    let workload_id = id(401);
    let revision = f.ledger(HOST).revision;
    assert!(matches!(
        f.send(
            Actor::Node(CONTROL),
            None,
            Mutation::Assign {
                node: HOST,
                expected_revision: revision,
                workload_id,
                request: PlacementRequest {
                    architecture: "aarch64".into(),
                    role: HostRole::Vm,
                    bucket: Bucket::Permanent,
                    resources: Resources {
                        cpu_millicores: 1,
                        ..Resources::default()
                    },
                    organisation_id: Some(f.project.organisation_id),
                    workload_kind: WorkloadKind::General,
                    preemptible: false,
                    failover: false,
                    required_node: Some(HOST.node_id),
                    excluded_nodes: Default::default(),
                },
            }
        ),
        Applied::Resource(Resource::Node(_))
    ));
    let position = LeasePosition {
        term: 1,
        index: 51,
        leader: CONTROL.node_id,
    };
    let execution = ProtectedExecution {
        installation_id: id(90),
        workload_id,
        node: HOST,
        generation: 1,
        execution_generation: id(402),
        epoch: LEASE_EPOCH,
        boot_origin: id(403),
        supervisor_origin: 1,
    };
    let admission = LeaseAdmission {
        binding: crate::LeaseBinding::Vm,
        execution,
        permit_id: 4,
        admission: position,
        required_revocation: position.index,
        roster: position,
        voter_keys_digest: [7; 32],
    };
    assert_eq!(
        f.send(
            Actor::Internal,
            None,
            Mutation::AdmitProtectedExecution { admission }
        ),
        Applied::Empty
    );
    let renewal = LeaseRenewal {
        execution,
        challenge: 11,
        sent_nanos: 19,
        roster: position,
        voter_keys_digest: admission.voter_keys_digest,
        duration_nanos: LEASE_DURATION_NS,
        term_floor: position.term,
        permit_id: admission.permit_id,
        admission: position,
        required_revocation: admission.required_revocation,
    };
    assert_eq!(crate::check_lease_renewal(&f.tx, &renewal).unwrap(), Ok(()));
    let host = fixture_node(&f.tx, HOST);
    assert_eq!(
        f.send(
            f.operator,
            Some(host.version),
            Mutation::RemoveNode {
                node: HOST,
                force: false
            }
        ),
        Applied::Rejected(ErrorCode::NodeHasReservations)
    );
    assert_eq!(
        f.send(
            f.operator,
            Some(host.version),
            Mutation::RemoveNode {
                node: HOST,
                force: true
            }
        ),
        Applied::Empty
    );
    assert!(f.ledger(HOST).reservations.contains_key(&workload_id));
    assert_eq!(
        crate::check_lease_renewal(&f.tx, &renewal).unwrap(),
        Err(crate::LeaseRefusal::NotAdmitted)
    );
    assert!(f.copy(volume).stale);
    assert!(f
        .volume(volume)
        .conditions
        .contains(&VolumeCondition::StaleCopy));
    assert_eq!(f.ledger(HOST).volume_copies.get(&copy_id), Some(&4096));
    let next = NodeActor {
        incarnation: HOST.incarnation + 1,
        ..HOST
    };
    assert_eq!(
        f.send(
            Actor::Node(next),
            None,
            Mutation::ReportVolume {
                object: volume,
                report: late
            }
        ),
        Applied::Rejected(ErrorCode::VolumeReportAuthority)
    );

    let token = verifier(95);
    assert!(matches!(
        f.send(
            f.operator,
            None,
            Mutation::CreateJoinToken {
                id: id(550),
                verifier: token,
                ttl_seconds: None,
                name: None,
                roles: None,
            }
        ),
        Applied::Resource(_)
    ));
    let enrol = Mutation::EnrolNode {
        node_id: HOST.node_id,
        previous_incarnation: Some(HOST.incarnation),
        name: "Returning host".into(),
        inventory: host.inventory,
        mesh_public_key: "replacement-key".into(),
        enrolment_public_key: None,
        endpoints: vec![],
    };
    assert_eq!(
        f.send(Actor::Join(token), None, enrol.clone()),
        Applied::Rejected(ErrorCode::NodeHasReservations)
    );
    assert_eq!(
        f.send(
            f.owner,
            Some(f.volume(volume).version),
            Mutation::GrowVolume {
                object: volume,
                size_bytes: 8192
            }
        ),
        Applied::Rejected(ErrorCode::VolumeNotReady)
    );
    assert!(matches!(
        f.send(
            f.owner,
            Some(f.volume(volume).version),
            Mutation::DeleteVolume { object: volume }
        ),
        Applied::Resource(_)
    ));
    assert!(f
        .volume(volume)
        .conditions
        .contains(&VolumeCondition::StaleCopy));

    let discard = |epoch| Mutation::DiscardVolumeCopy {
        object: volume,
        copy_id,
        epoch,
    };
    assert!(matches!(
        f.send(f.owner, None, discard(1)),
        Applied::Rejected(ErrorCode::NotFound | ErrorCode::Forbidden)
    ));
    assert_eq!(
        f.send(f.operator, None, discard(2)),
        Applied::Rejected(ErrorCode::VolumeReportStale)
    );
    assert_eq!(f.send(f.operator, None, discard(1)), Applied::Empty);
    let audit_key = RecordKey::VolumeRecoveryAudit {
        actor: id(101),
        operation_id: id(u128::from(f.sequence)),
        object: volume,
        action: VolumeRecoveryAction::Discard,
        at: AT + f.sequence,
    };
    assert!(
        matches!(f.tx.get(&audit_key).unwrap(), Some(Record::VolumeRecoveryAudit(audit)) if audit.copy_id == copy_id && audit.action == VolumeRecoveryAction::Discard)
    );
    assert!(!f.ledger(HOST).volume_copies.contains_key(&copy_id));
    assert_eq!(
        f.tx.get(&RecordKey::VolumeCopyIdentity(copy_id)).unwrap(),
        Some(Record::Tombstone)
    );
    assert_eq!(
        f.send(Actor::Join(token), None, enrol.clone()),
        Applied::Rejected(ErrorCode::NodeHasReservations)
    );
    let revision = f.ledger(HOST).revision;
    assert!(matches!(
        f.send(
            Actor::Node(CONTROL),
            None,
            Mutation::Unassign {
                node: HOST,
                expected_revision: revision,
                workload_id,
            }
        ),
        Applied::Resource(Resource::Node(_))
    ));
    assert!(
        matches!(f.send(Actor::Join(token), None, enrol), Applied::Resource(Resource::Node(ref new)) if new.cluster.incarnation == next.incarnation)
    );
    assert_eq!(
        crate::check_lease_renewal(&f.tx, &renewal).unwrap(),
        Err(crate::LeaseRefusal::NotAdmitted)
    );
    assert_eq!(
        f.send(
            f.owner,
            Some(f.volume(volume).version),
            Mutation::DeleteVolume { object: volume }
        ),
        Applied::Empty
    );
    assert_eq!(
        f.send(
            f.owner,
            Some(1),
            Mutation::Delete {
                object: project_object(f.project)
            }
        ),
        Applied::Empty
    );
}

#[test]
fn volume_reservations_enforce_copy_count_growth_and_compute_limits() {
    let mut f = Volumes::new();
    let mut ledger = f.ledger(HOST);
    for index in 0..1023 {
        ledger.volume_copies.insert(id(20_000 + index), 4096);
    }
    f.tx.put(
        RecordKey::CapacityLedger(HOST.node_id),
        Record::CapacityLedger(ledger),
    )
    .unwrap();
    let (last, _) = f.create(300, 4096);
    assert!(matches!(
        f.allocate(last, id(400), HOST),
        Applied::Resource(_)
    ));
    assert_eq!(f.ledger(HOST).volume_copies.len(), 1024);
    let (extra, _) = f.create(301, 4096);
    assert_eq!(
        f.allocate(extra, id(401), HOST),
        Applied::Rejected(ErrorCode::VolumeContribution)
    );

    let mut f = Volumes::new();
    let (volume, _) = f.create(300, 4096);
    let mut host = fixture_node(&f.tx, HOST);
    host.cluster.budgets.volume_bytes = 4096;
    host.cluster.budgets.permanent.disk_bytes = 4096;
    put_node(&mut f.tx, host.clone());
    f.allocate(volume, id(400), HOST);
    let growth = || Mutation::GrowVolume {
        object: volume,
        size_bytes: 8192,
    };
    assert_eq!(
        f.send(f.owner, Some(f.volume(volume).version), growth()),
        Applied::Rejected(ErrorCode::VolumeContribution)
    );
    assert_eq!(f.ledger(HOST).volume_copies.get(&id(400)), Some(&4096));

    f.begin(volume, VolumeOperation::Provision);
    f.complete(volume, VolumeEvent::Provisioned { size_bytes: 4096 });
    let workload = f.workload(volume, 1);
    f.grant(workload, 0);
    let mut host = fixture_node(&f.tx, HOST);
    host.cluster.budgets.permanent.cpu_millicores = 0;
    host.cluster.budgets.volume_bytes = 8192;
    put_node(&mut f.tx, host);
    let (extra, _) = f.create(301, 4096);
    assert_eq!(
        f.allocate(extra, id(401), HOST),
        Applied::Rejected(ErrorCode::InsufficientCpu)
    );
    assert_eq!(
        f.send(f.owner, Some(f.volume(volume).version), growth()),
        Applied::Rejected(ErrorCode::BudgetCpuExceeded)
    );
}

#[test]
fn growing_a_volume_checks_project_quota_before_reserving() {
    let mut f = Volumes::new();
    for index in 0..3 {
        assert!(matches!(
            f.create(300 + index, MAX_VOLUME_BYTES).1,
            Applied::Resource(_)
        ));
    }
    assert!(matches!(
        f.create(303, MAX_VOLUME_BYTES - 4096).1,
        Applied::Resource(_)
    ));
    let (volume, _) = f.create(304, 4096);
    let grow = Mutation::GrowVolume {
        object: volume,
        size_bytes: 8192,
    };
    assert_eq!(
        f.send(f.owner, Some(1), grow.clone()),
        Applied::Rejected(ErrorCode::VolumeQuota)
    );
    assert_eq!(f.volume(volume).spec.size_bytes, 4096);
    assert_eq!(
        f.send(
            f.owner,
            Some(1),
            Mutation::DeleteVolume {
                object: volume_object(f.project, id(300))
            }
        ),
        Applied::Empty
    );
    assert!(matches!(
        f.send(f.owner, Some(1), grow),
        Applied::Resource(_)
    ));
}

#[test]
fn undelivered_attach_recovers_with_stop_and_owned_detached_evidence() {
    let mut f = Volumes::new();
    let (volume, _) = f.create(300, 4096);
    f.allocate(volume, id(400), HOST);
    f.begin(volume, VolumeOperation::Provision);
    let refused = VolumeEvent::Refused {
        reason: VolumeRefusal::NeverAttached,
    };
    assert_eq!(
        f.complete(volume, refused),
        Applied::Rejected(ErrorCode::VolumeReportStale)
    );
    f.complete(volume, VolumeEvent::Provisioned { size_bytes: 4096 });
    let mut host = fixture_node(&f.tx, HOST);
    host.cluster.budgets.permanent.disk_bytes = 4096;
    put_node(&mut f.tx, host);
    let workload = f.workload(volume, 1);
    let work = f.grant(workload, 0);
    assert_eq!(
        f.send(
            Actor::Node(HOST),
            None,
            Mutation::GrantVolumeAttachments { work }
        ),
        Applied::Empty
    );
    let ready = VolumeEvent::Observed {
        state: VolumeEngineState::Ready,
        size_bytes: Some(4096),
    };
    let Applied::VolumeDispatch(attach) = f.begin(
        volume,
        VolumeOperation::Attach {
            exposure: VolumeExposure::Path,
        },
    ) else {
        panic!("no attach dispatch");
    };
    assert!(matches!(f.complete(volume, refused), Applied::Resource(_)));
    assert!(f.copy(volume).attachment.unwrap().refused_without_holder);
    f.begin(volume, VolumeOperation::Observe);
    f.complete(volume, ready);
    assert_eq!(f.copy(volume).attachment.unwrap().work, work);

    assert!(matches!(
        f.send(
            Actor::Node(HOST),
            None,
            Mutation::ReportPermanent {
                object: workload,
                report: ReplicaReport {
                    permit_id: work.permit.id,
                    replica: work.replica,
                    generation: work.generation(),
                    sequence: 1,
                    exits: 0,
                    restarts: 0,
                    state: ReplicaState::Stopped,
                    stop_evidence: Some(StopEvidence::AbsenceConfirmed),
                },
            }
        ),
        Applied::Resource(_)
    ));
    f.begin(volume, VolumeOperation::Observe);
    f.complete(
        volume,
        VolumeEvent::Observed {
            state: VolumeEngineState::Missing,
            size_bytes: None,
        },
    );
    assert!(f.copy(volume).attachment.is_some());
    f.begin(volume, VolumeOperation::Observe);
    f.complete(volume, ready);
    assert!(f.copy(volume).attachment.is_none());
    assert!(f.volume(volume).conditions.is_empty());
    assert_eq!(f.ledger(HOST).volume_copies.get(&id(400)), Some(&4096));

    assert!(matches!(
        f.send(
            f.owner,
            Some(f.volume(volume).version),
            Mutation::GrowVolume {
                object: volume,
                size_bytes: 8192,
            }
        ),
        Applied::Resource(_)
    ));
    f.begin(volume, VolumeOperation::Grow);
    f.complete(volume, VolumeEvent::Grown { size_bytes: 8192 });
    let floor = engine_floor(&f, HOST, volume).unwrap();
    assert_eq!(floor.epoch, attach.epoch);
    assert_eq!(floor.answered_epoch, Some(1));
    assert!(!floor.attach_authorized);
}
