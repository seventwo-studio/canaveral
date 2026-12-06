use super::*;
use std::collections::BTreeSet;

pub(super) fn usage(
    reader: &impl Reader,
    scope: EphemeralScope,
) -> StorageResult<EphemeralCapacity> {
    match reader.get(&RecordKey::PermanentUsage(scope))? {
        None => Ok(EphemeralCapacity::default()),
        Some(Record::PermanentUsage(value)) => Ok(value),
        _ => Err(StoreError::Corrupt),
    }
}

pub(super) fn total_held(
    reader: &impl Reader,
    scope: EphemeralScope,
    ephemeral: EphemeralCapacity,
) -> StorageResult<EphemeralCapacity> {
    Ok(combine(ephemeral, usage(reader, scope)?))
}

fn combine(left: EphemeralCapacity, right: EphemeralCapacity) -> EphemeralCapacity {
    EphemeralCapacity {
        count: left.count.saturating_add(right.count),
        resources: left.resources.add(right.resources),
    }
}

fn update_quota(
    plan: &mut Plan,
    reader: &impl Reader,
    project: ProjectScope,
    before: Option<&PermanentSpec>,
    after: Option<&PermanentSpec>,
) -> Decision<()> {
    for scope in EphemeralScope::for_project(project) {
        let used = usage(reader, scope)?;
        let before = before.map_or_else(EphemeralCapacity::default, PermanentSpec::charge);
        let after_charge = after.map_or_else(EphemeralCapacity::default, PermanentSpec::charge);
        let new = combine(
            EphemeralCapacity {
                count: used
                    .count
                    .checked_sub(before.count)
                    .ok_or(StoreError::Corrupt)?,
                resources: used
                    .resources
                    .subtract(before.resources)
                    .map_err(|_| StoreError::Corrupt)?,
            },
            after_charge,
        );
        if let Some(after) = after {
            let limits = ephemeral::policy(reader, scope)?;
            let held = ephemeral::usage(reader, scope)?.held;
            let previous = combine(used, held);
            let ceiling = EphemeralCapacity {
                count: limits.held.count.max(previous.count),
                resources: limits.held.resources.component_max(previous.resources),
            };
            if !combine(new, held).fits(ceiling)
                || after
                    .replica_resources()
                    .shortage(limits.max_size)
                    .is_some()
            {
                return Err(ErrorCode::PermanentQuota.into());
            }
        }
        plan.put(
            RecordKey::PermanentUsage(scope),
            if new.count == 0 {
                Record::Pruned
            } else {
                Record::PermanentUsage(new)
            },
        );
    }
    Ok(())
}

pub(super) fn path(
    object: Object,
    method: &'static str,
    action: Action,
) -> Decision<mutation::Access> {
    let Collection::Permanent {
        project,
        resource_kind: kind,
    } = object.collection
    else {
        return Err(ErrorCode::InvalidRequest.into());
    };
    let suffix = if action == Action::ManagePermanent {
        "/management"
    } else {
        ""
    };
    Ok(mutation::Access {
        action,
        target: if method == "PUT" && suffix.is_empty() {
            Target::Project(project)
        } else {
            Target::Object(object)
        },
        method: Some(method),
        path: format!(
            "/organisations/{}/projects/{}/{}/{}{}",
            project.organisation_id,
            project.project_id,
            kind.path(),
            object.id,
            suffix,
        ),
    })
}

pub(super) fn internal_path(object: Object, action: &str) -> Decision<mutation::Access> {
    let mut access = path(object, "INTERNAL", Action::Internal)?;
    access.path.push('/');
    access.path.push_str(action);
    Ok(access)
}

fn row(reader: &impl Reader, object: Object) -> Decision<PermanentResource> {
    match required(reader, object)? {
        Resource::Permanent(value) => Ok(*value),
        _ => Err(StoreError::Corrupt.into()),
    }
}

fn report_permit(
    reader: &impl Reader,
    object: Object,
    replica: u16,
) -> StorageResult<Option<ReportPermit>> {
    match reader.get(&RecordKey::PermanentPermit(object, replica))? {
        None => Ok(None),
        Some(Record::PermanentPermit(permit)) => Ok(Some(permit)),
        _ => Err(StoreError::Corrupt),
    }
}

fn confirmed(
    reader: &impl Reader,
    object: Object,
    value: &PermanentResource,
    replica: u16,
) -> Decision<bool> {
    if reader
        .get(&RecordKey::AssignmentNode(permanent_assignment(
            object, replica,
        )))?
        .is_some()
    {
        return Ok(false);
    }
    confirmed_stop(reader, object, value, replica)
}

fn confirmed_stop(
    reader: &impl Reader,
    object: Object,
    value: &PermanentResource,
    replica: u16,
) -> Decision<bool> {
    let Some(permit) = report_permit(reader, object, replica)? else {
        return Ok(true);
    };
    if value.observed.iter().any(|report| {
        report.replica == replica
            && report.generation == permit.generation
            && report.state == ReplicaState::Stopped
    }) {
        return Ok(true);
    }
    match object_resource(reader, obj(Collection::Nodes, permit.node.node_id))? {
        Some(Resource::Node(node)) => Ok(node.cluster.placement.fenced
            || node.cluster.state == NodeState::Removed
            || node.cluster.incarnation > permit.node.incarnation),
        _ => Ok(false),
    }
}

fn ensure_unbound(
    plan: &mut Plan,
    reader: &impl Reader,
    object: Object,
    value: &PermanentResource,
) -> Decision<()> {
    for replica in 0..value.spec.replica_count() {
        if !confirmed(reader, object, value, replica)? {
            return Err(ErrorCode::PermanentBusy.into());
        }
        plan.put(RecordKey::PermanentPermit(object, replica), Record::Pruned);
    }
    Ok(())
}

fn validate_spec(
    kind: PermanentKind,
    spec: &PermanentSpec,
    manager: PermanentManager,
) -> Decision<()> {
    if kind != spec.kind() || !manager.enabled() {
        return Err(ErrorCode::InvalidRequest.into());
    }
    Ok(spec.validate()?)
}

fn active_host(reader: &impl Reader, actor: NodeActor) -> Decision<Node> {
    let node = mutation::current_node(reader, actor).map_err(|err| match err {
        Failure::Rejected(_) => Failure::Rejected(ErrorCode::PermanentReportAuthority),
        other => other,
    })?;
    if node.cluster.state != NodeState::Active || node.cluster.placement.fenced {
        return Err(ErrorCode::PermanentReportAuthority.into());
    }
    Ok(node)
}

fn check_reservation(
    reader: &impl Reader,
    object: Object,
    value: &PermanentResource,
    replica: u16,
    node: &Node,
) -> Decision<()> {
    if let Some(request) = value.spec.placement_for(value.project, node) {
        let id = permanent_assignment(object, replica);
        if !matches!(reader.get(&RecordKey::AssignmentNode(id))?, Some(Record::AssignmentNode(owner)) if owner == node.id)
        {
            return Err(ErrorCode::PermanentReportAuthority.into());
        }
        let ledger = mutation::node_ledger(reader, node.id)?;
        if !ledger.reservations.get(&id).is_some_and(|reservation| {
            reservation.bucket == Bucket::Permanent
                && reservation.organisation_id == request.organisation_id
                && reservation.role == request.role
                && reservation.architecture == request.architecture
                && reservation.workload_kind == request.workload_kind
                && reservation.resources == request.resources
        }) {
            return Err(ErrorCode::PermanentReportAuthority.into());
        }
    } else if !node.cluster.roles.host.contains(&HostRole::Ingress)
        || !node
            .cluster
            .tenancy
            .permits(Some(value.project.organisation_id), WorkloadKind::General)
    {
        return Err(ErrorCode::PermanentReportAuthority.into());
    }
    Ok(())
}

fn conditions(value: &PermanentResource) -> BTreeSet<PermanentCondition> {
    use PermanentCondition::*;
    let mut result = BTreeSet::from([ReferenceUnresolved]);
    if matches!(value.spec.workload, PermanentConfig::Route(_)) {
        result.insert(PublicationPending);
    }
    if value.state == PermanentState::Deleting {
        result.insert(DeletionPending);
    }
    if value.drift.is_some() {
        result.insert(ManagementDrift);
    }
    let current = value
        .observed
        .iter()
        .filter(|report| report.generation == value.generation);
    if current.clone().count() < usize::from(value.spec.replica_count()) {
        result.insert(ReadinessPending);
    }
    for report in &value.observed {
        match report.state {
            ReplicaState::Uncertain => {
                result.insert(HostUncertain);
            }
            ReplicaState::NotReady | ReplicaState::Stopped
                if report.generation == value.generation =>
            {
                result.insert(NotReady);
            }
            ReplicaState::Starting if report.generation == value.generation => {
                result.insert(ReadinessPending);
            }
            _ => {}
        }
    }
    result
}

fn publish(plan: &mut Plan, object: Object, mut value: PermanentResource) -> Decision<()> {
    value.version = value.version.checked_add(1).ok_or(StoreError::Corrupt)?;
    value.conditions = conditions(&value);
    let list_key = RecordKey::Subject(Subject::Object(obj(
        Collection::PermanentLive {
            project: value.project,
            resource_kind: value.spec.kind(),
        },
        value.id,
    )));
    let resource = Resource::Permanent(Box::new(value));
    plan.put(list_key, Record::Resource(resource.clone()));
    plan.upsert(Subject::Object(object), resource.clone());
    plan.outcome = Applied::Resource(resource);
    Ok(())
}

pub(super) fn prepare(
    reader: &impl Reader,
    identity: Identity,
    command: &CommandV2,
) -> Decision<Plan> {
    use Mutation::*;
    let object = match command.mutation {
        CreatePermanent { object, .. }
        | EditPermanent { object, .. }
        | DeletePermanent { object }
        | ManagePermanent { object, .. }
        | PermitPermanentReport { object, .. }
        | ReportPermanent { object, .. }
        | ConfirmPermanentRemoval { object } => object,
        _ => return Err(StoreError::Corrupt.into()),
    };
    let Collection::Permanent {
        project,
        resource_kind: kind,
    } = object.collection
    else {
        return Err(ErrorCode::InvalidRequest.into());
    };
    if matches!(
        command.mutation,
        CreatePermanent {
            manager: PermanentManager::Stack { .. },
            ..
        } | EditPermanent {
            manager: PermanentManager::Stack { .. },
            ..
        }
    ) {
        check(
            reader,
            identity,
            Action::ManagePermanent,
            Target::Project(project),
        )?;
    }
    let mut plan = Plan::new(Applied::Empty);
    if let CreatePermanent { spec, manager, .. } = &command.mutation {
        required(reader, project_object(project))?;
        validate_spec(kind, spec, *manager)?;
        if object.id.is_nil() {
            return Err(ErrorCode::InvalidRequest.into());
        }
        if reader
            .get(&RecordKey::Subject(Subject::Object(object)))?
            .is_some()
        {
            return Err(ErrorCode::AlreadyExists.into());
        }
        update_quota(&mut plan, reader, project, None, Some(spec))?;
        publish(
            &mut plan,
            object,
            PermanentResource {
                id: object.id,
                project,
                spec: *spec.clone(),
                version: 0,
                generation: 1,
                state: PermanentState::Desired,
                managed_by: *manager,
                drift: None,
                observed: Vec::new(),
                conditions: BTreeSet::new(),
            },
        )?;
        return Ok(plan);
    }
    let mut value = row(reader, object)?;
    match &command.mutation {
        EditPermanent { spec, manager, .. } => {
            mutation::expect_version(value.version, command.if_match)?;
            validate_spec(kind, spec, *manager)?;
            if value.state == PermanentState::Deleting {
                return Err(ErrorCode::PermanentBusy.into());
            }
            if value.drift.is_some() && *manager == value.managed_by {
                return Err(ErrorCode::PermanentManagementConflict.into());
            }
            if value.spec != **spec {
                if value.spec.charge() != spec.charge() {
                    ensure_unbound(&mut plan, reader, object, &value)?;
                }
                update_quota(&mut plan, reader, project, Some(&value.spec), Some(spec))?;
                value.spec = *spec.clone();
                value.generation = value.generation.checked_add(1).ok_or(StoreError::Corrupt)?;
                if *manager != value.managed_by {
                    value.drift = Some(*manager);
                }
            }
        }
        DeletePermanent { .. } => {
            mutation::expect_version(value.version, command.if_match)?;
            if value.managed_by != PermanentManager::Direct || value.drift.is_some() {
                return Err(ErrorCode::PermanentManagementConflict.into());
            }
            value.state = PermanentState::Deleting;
        }
        ManagePermanent { manager, .. } => {
            mutation::expect_version(value.version, command.if_match)?;
            if !manager.enabled() {
                return Err(ErrorCode::InvalidRequest.into());
            }
            if value.state != PermanentState::Desired {
                return Err(ErrorCode::PermanentBusy.into());
            }
            value.managed_by = *manager;
            value.drift = None;
        }
        PermitPermanentReport {
            replica,
            generation,
            node,
            ..
        } => {
            scheduler_control(reader, identity)?;
            if value.state != PermanentState::Desired
                || *generation != value.generation
                || *replica >= value.spec.replica_count()
            {
                return Err(ErrorCode::PermanentReportStale.into());
            }
            let host = active_host(reader, *node)?;
            check_reservation(reader, object, &value, *replica, &host)?;
            if let Some(previous) = report_permit(reader, object, *replica)? {
                if previous.node != *node && !confirmed_stop(reader, object, &value, *replica)? {
                    return Err(ErrorCode::PermanentBusy.into());
                }
            }
            plan.put(
                RecordKey::PermanentPermit(object, *replica),
                Record::PermanentPermit(ReportPermit {
                    node: *node,
                    generation: *generation,
                }),
            );
            return Ok(plan);
        }
        ReportPermanent { report, .. } => {
            let Identity::Node(actor) = identity else {
                return Err(ErrorCode::PermanentReportAuthority.into());
            };
            let host = active_host(reader, actor)?;
            let Some(permit) = report_permit(reader, object, report.replica)? else {
                return Err(ErrorCode::PermanentReportAuthority.into());
            };
            if permit.node != actor {
                return Err(ErrorCode::PermanentReportAuthority.into());
            }
            let stopped = report.state == ReplicaState::Stopped;
            // An older permit can report positive stop evidence for the
            // current generation while a delete or replacement is pending.
            if report.generation != value.generation
                || (!stopped && report.generation != permit.generation)
                || report.replica >= value.spec.replica_count()
                || report.sequence == 0
                || (!stopped && value.state == PermanentState::Deleting)
            {
                return Err(ErrorCode::PermanentReportStale.into());
            }
            if stopped != report.stop_evidence.is_some() || report.restarts > report.exits {
                return Err(ErrorCode::InvalidRequest.into());
            }
            if !stopped {
                check_reservation(reader, object, &value, report.replica, &host)?;
            } else if permit.generation != report.generation {
                plan.put(
                    RecordKey::PermanentPermit(object, report.replica),
                    Record::PermanentPermit(ReportPermit {
                        generation: report.generation,
                        ..permit
                    }),
                );
            }
            match value
                .observed
                .binary_search_by_key(&report.replica, |item| item.replica)
            {
                Ok(index) => {
                    let before = &value.observed[index];
                    if before.generation == report.generation
                        && (report.sequence <= before.sequence
                            || report.exits < before.exits
                            || report.restarts < before.restarts
                            || (before.state == ReplicaState::Stopped
                                && !stopped
                                && report.restarts == before.restarts))
                    {
                        return Err(ErrorCode::PermanentReportStale.into());
                    }
                    value.observed[index] = report.clone();
                }
                Err(index) => value.observed.insert(index, report.clone()),
            }
        }
        ConfirmPermanentRemoval { .. } => {
            scheduler_control(reader, identity)?;
            if value.state != PermanentState::Deleting {
                return Err(ErrorCode::PermanentBusy.into());
            }
            ensure_unbound(&mut plan, reader, object, &value)?;
            update_quota(&mut plan, reader, project, Some(&value.spec), None)?;
            plan.put(
                RecordKey::Subject(Subject::Object(obj(
                    Collection::PermanentLive {
                        project,
                        resource_kind: kind,
                    },
                    object.id,
                ))),
                Record::Pruned,
            );
            plan.delete(object, value.version)?;
            return Ok(plan);
        }
        _ => return Err(StoreError::Corrupt.into()),
    }
    publish(&mut plan, object, value)?;
    Ok(plan)
}
