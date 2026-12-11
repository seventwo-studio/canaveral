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
        let before_charge = before.map_or_else(EphemeralCapacity::default, PermanentSpec::charge);
        let after_charge = after.map_or_else(EphemeralCapacity::default, PermanentSpec::charge);
        let new = combine(
            EphemeralCapacity {
                count: used
                    .count
                    .checked_sub(before_charge.count)
                    .ok_or(StoreError::Corrupt)?,
                resources: used
                    .resources
                    .subtract(before_charge.resources)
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
            let max_size = before
                .filter(|old| old.replica_count() >= after.replica_count())
                .map_or(limits.max_size, |old| {
                    limits.max_size.component_max(old.replica_resources())
                });
            if !combine(new, held).fits(ceiling)
                || after.replica_resources().shortage(max_size).is_some()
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
            && report.permit_id == permit.id
            && report.state == ReplicaState::Stopped
    }) {
        return Ok(true);
    }
    Ok(
        execution_revision(reader, RecordKey::PermanentFence(permit.node))? >= permit.id
            || reader
                .get(&RecordKey::PermanentExecutionFence(permit.id))?
                .is_some(),
    )
}

fn execution_revision(reader: &impl Reader, key: RecordKey) -> StorageResult<Version> {
    match reader.get(&key)? {
        None => Ok(0),
        Some(Record::ExecutionRevision(revision)) => Ok(revision),
        _ => Err(StoreError::Corrupt),
    }
}

/// A committed fencing hold records positive evidence for permits issued
/// to this incarnation up to this point. Later resets cannot erase it.
pub(super) fn fence(plan: &mut Plan, reader: &impl Reader, node: NodeActor) -> StorageResult<()> {
    let through = execution_revision(reader, RecordKey::PermanentPermitSequence)?;
    plan.put(
        RecordKey::PermanentFence(node),
        Record::ExecutionRevision(through),
    );
    Ok(())
}

fn ensure_unbound(
    plan: &mut Plan,
    reader: &impl Reader,
    object: Object,
    value: &PermanentResource,
    first: u16,
) -> Decision<()> {
    for replica in first..value.spec.replica_count() {
        if !confirmed(reader, object, value, replica)? {
            return Err(ErrorCode::PermanentBusy.into());
        }
        if let Some(permit) = report_permit(reader, object, replica)? {
            plan.put(
                RecordKey::PermanentExecutionFence(permit.id),
                Record::Pruned,
            );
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

fn reservation_for_permit(
    reader: &impl Reader,
    object: Object,
    value: &PermanentResource,
    replica: u16,
    node: &Node,
) -> Decision<Option<Version>> {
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
        let revision = execution_revision(reader, RecordKey::AssignmentRevision(id))?;
        if revision == 0 {
            return Err(ErrorCode::PermanentReportAuthority.into());
        }
        return Ok(Some(revision));
    } else if !node.cluster.roles.host.contains(&HostRole::Ingress)
        || !node
            .cluster
            .tenancy
            .permits(Some(value.project.organisation_id), WorkloadKind::General)
    {
        return Err(ErrorCode::PermanentReportAuthority.into());
    }
    Ok(None)
}

fn conditions(value: &PermanentResource) -> Vec<PermanentCondition> {
    use PermanentConditionType::*;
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
        .into_iter()
        .map(PermanentConditionType::condition)
        .collect()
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

/// Binds an `Assign` to the permanent slot it names, at commit. A slot
/// identity is reserved only through its named slot, and only while the
/// resource is desired, at the named generation, with the slot inside the
/// replica count and the spec-derived fields matching placement on `node`
/// now. Failover and exclusions are evaluated by the scheduler. Deletion,
/// removal, an edit and a tenancy change all invalidate a
/// placement computed before them.
pub(super) fn bind_slot(
    reader: &impl Reader,
    node: &Node,
    workload_id: Uuid,
    request: &PlacementRequest,
    slot: Option<&PermanentSlot>,
) -> Decision<()> {
    let Some(slot) = slot else {
        if crate::permanent::is_permanent_slot(workload_id) {
            return Err(ErrorCode::InvalidRequest.into());
        }
        return Ok(());
    };
    if !matches!(slot.object.collection, Collection::Permanent { .. })
        || workload_id != permanent_assignment(slot.object, slot.replica)
    {
        return Err(ErrorCode::InvalidRequest.into());
    }
    let value = match reader.get(&RecordKey::Subject(Subject::Object(slot.object)))? {
        Some(Record::Resource(Resource::Permanent(value))) => *value,
        None | Some(Record::Tombstone) => {
            return Err(ErrorCode::PermanentPlacementStale.into());
        }
        Some(_) => return Err(StoreError::Corrupt.into()),
    };
    let expected = value.spec.placement_for(value.project, node);
    if value.state != PermanentState::Desired
        || value.generation != slot.generation
        || slot.replica >= value.spec.replica_count()
        || !expected.is_some_and(|expected| {
            expected.architecture == request.architecture
                && expected.role == request.role
                && expected.bucket == request.bucket
                && expected.resources == request.resources
                && expected.organisation_id == request.organisation_id
                && expected.workload_kind == request.workload_kind
                && expected.preemptible == request.preemptible
                && expected.required_node == request.required_node
        })
    {
        return Err(ErrorCode::PermanentPlacementStale.into());
    }
    Ok(())
}

pub(super) fn guard(reader: &impl Reader, identity: Identity, mutation: &Mutation) -> Decision<()> {
    use Mutation::*;
    match mutation {
        PermitPermanentReport { .. }
        | FencePermanentExecution { .. }
        | ConfirmPermanentRemoval { .. } => scheduler_control(reader, identity),
        ReportPermanent { .. } => {
            let Identity::Node(actor) = identity else {
                return Err(ErrorCode::PermanentReportAuthority.into());
            };
            mutation::current_node(reader, actor)
                .map(|_| ())
                .map_err(|error| match error {
                    Failure::Rejected(_) => Failure::Rejected(ErrorCode::PermanentReportAuthority),
                    other => other,
                })
        }
        _ => Ok(()),
    }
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
        | FencePermanentExecution { object, .. }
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
                conditions: Vec::new(),
            },
        )?;
        redact_write(&mut plan, identity);
        return Ok(plan);
    }
    // A different host must get the same refusal for a missing object.
    let report_authority = match (&command.mutation, identity) {
        (ReportPermanent { report, .. }, Identity::Node(actor)) => {
            if report.state != ReplicaState::Stopped {
                active_host(reader, actor)?;
            }
            let Some(permit) = report_permit(reader, object, report.replica)? else {
                return Err(ErrorCode::PermanentReportAuthority.into());
            };
            if permit.node != actor || permit.id != report.permit_id {
                return Err(ErrorCode::PermanentReportAuthority.into());
            }
            Some((actor, permit))
        }
        _ => None,
    };
    let mut value = row(reader, object)?;
    if matches!(
        command.mutation,
        EditPermanent { .. } | DeletePermanent { .. } | ManagePermanent { .. }
    ) {
        let expected = command.if_match.ok_or(ErrorCode::PreconditionRequired)?;
        if expected != value.version {
            return Ok(Plan::new(Applied::PermanentVersionConflict {
                version: value.version,
            }));
        }
    }
    match &command.mutation {
        EditPermanent { patch, manager, .. } => {
            if !patch.is_object() {
                return Err(ErrorCode::InvalidRequest.into());
            }
            let mut merged = serde_json::to_value(&value.spec).map_err(|_| StoreError::Corrupt)?;
            merge_patch(&mut merged, patch);
            let spec = PermanentSpec::decode_write(merged)?;
            validate_spec(kind, &spec, *manager)?;
            if value.state == PermanentState::Deleting {
                return Err(ErrorCode::PermanentBusy.into());
            }
            if value.drift.is_some_and(|drifter| *manager != drifter) {
                return Err(ErrorCode::PermanentManagementConflict.into());
            }
            if value.spec != spec {
                let first = if value.spec.placement_shape() == spec.placement_shape() {
                    spec.replica_count()
                } else {
                    0
                };
                ensure_unbound(&mut plan, reader, object, &value, first)?;
                value
                    .observed
                    .retain(|report| report.replica < spec.replica_count());
                update_quota(&mut plan, reader, project, Some(&value.spec), Some(&spec))?;
                value.spec = spec;
                value.generation = value.generation.checked_add(1).ok_or(StoreError::Corrupt)?;
                if *manager != value.managed_by {
                    value.drift = Some(*manager);
                }
            }
        }
        DeletePermanent { .. } => {
            if value.managed_by != PermanentManager::Direct || value.drift.is_some() {
                return Err(ErrorCode::PermanentManagementConflict.into());
            }
            value.state = PermanentState::Deleting;
        }
        ManagePermanent { manager, .. } => {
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
            if value.state != PermanentState::Desired
                || *generation != value.generation
                || *replica >= value.spec.replica_count()
            {
                return Err(ErrorCode::PermanentReportStale.into());
            }
            let host = active_host(reader, *node)?;
            let reservation_revision =
                reservation_for_permit(reader, object, &value, *replica, &host)?;
            if let Some(previous) = report_permit(reader, object, *replica)? {
                if !confirmed_stop(reader, object, &value, *replica)? {
                    return Err(ErrorCode::PermanentBusy.into());
                }
                plan.put(
                    RecordKey::PermanentExecutionFence(previous.id),
                    Record::Pruned,
                );
            }
            let id = execution_revision(reader, RecordKey::PermanentPermitSequence)?
                .checked_add(1)
                .filter(|id| *id <= MAX_API_INTEGER)
                .ok_or(StoreError::Corrupt)?;
            let permit = ReportPermit {
                id,
                node: *node,
                generation: *generation,
                reservation_revision,
            };
            plan.put(
                RecordKey::PermanentPermitSequence,
                Record::ExecutionRevision(id),
            );
            plan.put(
                RecordKey::PermanentPermit(object, *replica),
                Record::PermanentPermit(permit),
            );
            let before = value.observed.len();
            value.observed.retain(|report| report.replica != *replica);
            if before != value.observed.len() {
                publish(&mut plan, object, value)?;
            }
            plan.outcome = Applied::PermanentPermit(permit);
            return Ok(plan);
        }
        ReportPermanent { report, .. } => {
            let (actor, permit) = report_authority.ok_or(StoreError::Corrupt)?;
            let stopped = report.state == ReplicaState::Stopped;
            if report.generation != permit.generation
                || report.replica >= value.spec.replica_count()
                || !(1..=MAX_API_INTEGER).contains(&report.sequence)
                || (!stopped
                    && (value.state == PermanentState::Deleting
                        || report.generation != value.generation))
            {
                return Err(ErrorCode::PermanentReportStale.into());
            }
            if !stopped
                && (execution_revision(reader, RecordKey::PermanentFence(actor))? >= permit.id
                    || reader
                        .get(&RecordKey::PermanentExecutionFence(permit.id))?
                        .is_some())
            {
                return Err(ErrorCode::PermanentReportAuthority.into());
            }
            if stopped != report.stop_evidence.is_some() || report.restarts > report.exits {
                return Err(ErrorCode::InvalidRequest.into());
            }
            if let Some(revision) = permit.reservation_revision.filter(|_| !stopped) {
                let id = permanent_assignment(object, report.replica);
                if execution_revision(reader, RecordKey::AssignmentRevision(id))? != revision
                    || reader.get(&RecordKey::AssignmentNode(id))?
                        != Some(Record::AssignmentNode(actor.node_id))
                {
                    return Err(ErrorCode::PermanentReportAuthority.into());
                }
            }
            match value
                .observed
                .binary_search_by_key(&report.replica, |item| item.replica)
            {
                Ok(index) => {
                    let before = &value.observed[index];
                    if stopped
                        && before.permit_id == report.permit_id
                        && before.state == ReplicaState::Stopped
                    {
                        // The stop is already recorded for this permit: a
                        // redundant terminal report changes nothing.
                        return Ok(Plan::new(Applied::Resource(Resource::Permanent(Box::new(
                            value,
                        )))));
                    }
                    if before.permit_id == report.permit_id
                        && (report.sequence <= before.sequence
                            || report.exits < before.exits
                            || report.restarts < before.restarts
                            || (before.state == ReplicaState::Stopped && !stopped))
                    {
                        return Err(ErrorCode::PermanentReportStale.into());
                    }
                    value.observed[index] = report.clone();
                }
                Err(index) => value.observed.insert(index, report.clone()),
            }
        }
        FencePermanentExecution {
            replica, permit_id, ..
        } => {
            let permit = report_permit(reader, object, *replica)?
                .ok_or(ErrorCode::PermanentReportAuthority)?;
            if permit.id != *permit_id {
                return Err(ErrorCode::PermanentReportAuthority.into());
            }
            if execution_revision(reader, RecordKey::PermanentFence(permit.node))? >= permit.id
                || reader
                    .get(&RecordKey::PermanentExecutionFence(permit.id))?
                    .is_some()
            {
                // Already fenced: the fact is recorded, nothing to write.
                return Ok(plan);
            }
            plan.put(
                RecordKey::PermanentExecutionFence(permit.id),
                Record::ExecutionRevision(permit.id),
            );
            return Ok(plan);
        }
        ConfirmPermanentRemoval { .. } => {
            if value.state != PermanentState::Deleting {
                return Err(ErrorCode::PermanentBusy.into());
            }
            ensure_unbound(&mut plan, reader, object, &value, 0)?;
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
    redact_write(&mut plan, identity);
    Ok(plan)
}

fn redact_write(plan: &mut Plan, identity: Identity) {
    if let (Identity::Key { read: false, .. }, Applied::Resource(resource)) =
        (identity, &plan.outcome)
    {
        plan.outcome = Applied::PermanentReceipt {
            version: resource.version(),
        };
    }
}

fn merge_patch(value: &mut serde_json::Value, patch: &serde_json::Value) {
    let Some(fields) = patch.as_object() else {
        *value = patch.clone();
        return;
    };
    if !value.is_object() {
        *value = serde_json::json!({});
    }
    let target = value.as_object_mut().expect("merge target object");
    for (name, value) in fields {
        if value.is_null() {
            target.remove(name);
        } else {
            merge_patch(target.entry(name).or_insert(serde_json::Value::Null), value);
        }
    }
}

/// Checks the permanent state against its invariants: the live-list copy and
/// the quota totals agree with the resources, permits, observations and
/// execution fences name live slots and issued permit IDs, retired slots hold
/// no assignment, every assignment carries the ledger revision it was placed
/// at, and no shared node holds a direct reservation (A4). Domain tests,
/// and the in-memory store in test and fixture builds, run it after every
/// applied command, with the ephemeral check.
#[cfg(any(test, feature = "testing"))]
pub(super) fn check_invariants(tx: &crate::store::MemoryTransaction) -> Result<(), String> {
    use crate::MAX_SERVICE_REPLICAS;
    use std::collections::BTreeMap;
    let fail = |what: String| Err::<(), String>(what);
    let rows = tx.rows();
    let sequence = match rows.get(&RecordKey::PermanentPermitSequence) {
        None => 0,
        Some(Record::ExecutionRevision(id)) => *id,
        Some(row) => return fail(format!("permit sequence holds {row:?}")),
    };
    let mut resources = BTreeMap::new();
    let mut tombstones = Vec::new();
    let mut live = BTreeMap::new();
    let mut usages = BTreeMap::new();
    let mut permits = BTreeMap::new();
    let mut fences = Vec::new();
    let mut assignments = BTreeMap::new();
    let mut revisions = BTreeMap::new();
    for (key, row) in rows {
        match (key, row) {
            (RecordKey::Subject(Subject::Object(object)), row) => match object.collection {
                Collection::Permanent { .. } => match row {
                    Record::Resource(Resource::Permanent(value)) => {
                        resources.insert(*object, (**value).clone());
                    }
                    Record::Tombstone => tombstones.push(*object),
                    other => return fail(format!("permanent {object:?} holds {other:?}")),
                },
                Collection::PermanentLive {
                    project,
                    resource_kind,
                } => {
                    let Record::Resource(Resource::Permanent(value)) = row else {
                        return fail(format!("live row {object:?} holds {row:?}"));
                    };
                    let canonical = obj(
                        Collection::Permanent {
                            project,
                            resource_kind,
                        },
                        object.id,
                    );
                    live.insert(canonical, (**value).clone());
                }
                _ => {}
            },
            (RecordKey::PermanentUsage(scope), Record::PermanentUsage(value)) => {
                usages.insert(*scope, *value);
            }
            (RecordKey::PermanentPermit(object, replica), Record::PermanentPermit(permit)) => {
                permits.insert((*object, *replica), *permit);
            }
            (RecordKey::PermanentExecutionFence(id), Record::ExecutionRevision(through)) => {
                fences.push((*id, *through));
            }
            (RecordKey::PermanentFence(node), Record::ExecutionRevision(through)) => {
                if *through > sequence {
                    return fail(format!("fence of {node:?} at {through} passes {sequence}"));
                }
            }
            (RecordKey::AssignmentNode(workload), Record::AssignmentNode(node)) => {
                assignments.insert(*workload, *node);
            }
            (RecordKey::AssignmentRevision(workload), Record::ExecutionRevision(revision)) => {
                revisions.insert(*workload, *revision);
            }
            (
                RecordKey::PermanentUsage(_)
                | RecordKey::PermanentPermit(..)
                | RecordKey::PermanentExecutionFence(_)
                | RecordKey::PermanentFence(_)
                | RecordKey::AssignmentRevision(_),
                row,
            ) => return fail(format!("{key:?} holds {row:?}")),
            _ => {}
        }
    }
    if live != resources {
        return fail("the live list differs from the permanent resources".into());
    }
    let mut expected = BTreeMap::new();
    for value in resources.values() {
        for scope in EphemeralScope::for_project(value.project) {
            let total = expected
                .entry(scope)
                .or_insert_with(EphemeralCapacity::default);
            *total = combine(*total, value.spec.charge());
        }
    }
    expected.retain(|_, total: &mut EphemeralCapacity| total.count != 0);
    if usages != expected {
        return fail(format!(
            "permanent usage {usages:?} differs from intent {expected:?}"
        ));
    }
    for (object, value) in &resources {
        let count = value.spec.replica_count();
        if value.generation == 0 || value.generation > MAX_API_INTEGER {
            return fail(format!("{object:?} has generation {}", value.generation));
        }
        if value
            .observed
            .windows(2)
            .any(|pair| pair[0].replica >= pair[1].replica)
        {
            return fail(format!("{object:?} observations are not ordered by slot"));
        }
        for report in &value.observed {
            if report.replica >= count
                || report.permit_id == 0
                || report.permit_id > sequence
                || report.generation > value.generation
            {
                return fail(format!("{object:?} keeps an impossible report {report:?}"));
            }
            if permits
                .get(&(*object, report.replica))
                .is_some_and(|permit| permit.id != report.permit_id)
            {
                return fail(format!(
                    "{object:?} report {report:?} names a replaced permit"
                ));
            }
        }
        for replica in (count..=MAX_SERVICE_REPLICAS).filter(|_| !assignments.is_empty()) {
            if assignments.contains_key(&permanent_assignment(*object, replica)) {
                return fail(format!(
                    "{object:?} retired slot {replica} is still assigned"
                ));
            }
        }
    }
    for object in &tombstones {
        for replica in (0..=MAX_SERVICE_REPLICAS).filter(|_| !assignments.is_empty()) {
            if assignments.contains_key(&permanent_assignment(*object, replica)) {
                return fail(format!(
                    "removed {object:?} slot {replica} is still assigned"
                ));
            }
        }
    }
    let mut ids = BTreeSet::new();
    for ((object, replica), permit) in &permits {
        let Some(value) = resources.get(object) else {
            return fail(format!("permit for missing {object:?}"));
        };
        if *replica >= value.spec.replica_count()
            || permit.id == 0
            || permit.id > sequence
            || permit.generation > value.generation
            || !ids.insert(permit.id)
        {
            return fail(format!("{object:?} slot {replica} holds {permit:?}"));
        }
    }
    for (id, through) in fences {
        if id != through || !ids.contains(&id) {
            return fail(format!("execution fence {id} names no current permit"));
        }
    }
    let assigned: BTreeSet<_> = assignments.keys().copied().collect();
    let revised: BTreeSet<_> = revisions.keys().copied().collect();
    if assigned != revised {
        return fail("assignment index and assignment revisions differ".into());
    }
    for (workload, node) in &assignments {
        let ledger = match rows.get(&RecordKey::CapacityLedger(*node)) {
            Some(Record::CapacityLedger(ledger)) => ledger,
            other => return fail(format!("assignment {workload} names a node with {other:?}")),
        };
        if !ledger.reservations.contains_key(workload) || revisions[workload] > ledger.revision {
            return fail(format!(
                "assignment {workload} at {} is not reserved on {node}",
                revisions[workload]
            ));
        }
    }
    for (key, row) in rows {
        let (
            RecordKey::Subject(Subject::Object(Object {
                collection: Collection::Nodes,
                id,
            })),
            Record::Resource(Resource::Node(node)),
        ) = (key, row)
        else {
            continue;
        };
        if node.cluster.tenancy != NodeTenancy::Shared {
            continue;
        }
        if let Some(Record::CapacityLedger(ledger)) = rows.get(&RecordKey::CapacityLedger(*id)) {
            if let Some(workload) = ledger
                .reservations
                .values()
                .find(|request| crate::scheduler::runs_direct(request.role, request.workload_kind))
            {
                return fail(format!(
                    "shared node {id} holds direct reservation {}",
                    workload.workload_id
                ));
            }
        }
    }
    Ok(())
}
