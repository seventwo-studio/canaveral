use super::*;
use std::cmp::Reverse;
use std::collections::BTreeMap;

const PAGE: usize = 512;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct Queue {
    pub(super) sequence: u64,
    pub(super) waiting: u64,
    pub(super) floor: u64,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct Service {
    work: u64,
    turns: u64,
    floor: u64,
}

pub(super) fn queue(reader: &impl Reader) -> StorageResult<Queue> {
    match reader.get(&RecordKey::EphemeralQueue)? {
        None => Ok(Queue::default()),
        Some(Record::EphemeralQueue(value)) => Ok(value),
        _ => Err(StoreError::Corrupt),
    }
}

fn service(reader: &impl Reader, scope: EphemeralScope) -> StorageResult<Option<Service>> {
    match reader.get(&RecordKey::EphemeralService(scope))? {
        None => Ok(None),
        Some(Record::EphemeralService(value)) => Ok(Some(value)),
        _ => Err(StoreError::Corrupt),
    }
}

fn policy(reader: &impl Reader, scope: EphemeralScope) -> StorageResult<EphemeralPolicy> {
    match reader.get(&RecordKey::EphemeralPolicy(scope))? {
        None => Ok(EphemeralPolicy::default()),
        Some(Record::EphemeralPolicy(value)) => Ok(value),
        _ => Err(StoreError::Corrupt),
    }
}

pub(super) fn usage(reader: &impl Reader, scope: EphemeralScope) -> StorageResult<EphemeralUsage> {
    usage_row(reader.get(&RecordKey::EphemeralUsage(scope))?)
}

fn usage_row(record: Option<Record>) -> StorageResult<EphemeralUsage> {
    match record {
        None => Ok(EphemeralUsage::default()),
        Some(Record::EphemeralUsage(value)) => Ok(value),
        _ => Err(StoreError::Corrupt),
    }
}

fn request_object(project: ProjectScope, request_id: Uuid) -> Object {
    obj(Collection::Ephemeral { project }, request_id)
}

fn waiting_key(sequence: u64) -> RecordKey {
    RecordKey::Subject(Subject::Object(obj(
        Collection::EphemeralWaiting,
        Uuid::from_u128(sequence.into()),
    )))
}

fn request(
    reader: &impl Reader,
    project: ProjectScope,
    request_id: Uuid,
) -> Decision<EphemeralRequest> {
    match required(reader, request_object(project, request_id))? {
        Resource::Ephemeral(value) => Ok(*value),
        _ => Err(StoreError::Corrupt.into()),
    }
}

fn put_request(plan: &mut Plan, request: EphemeralRequest) -> Decision<()> {
    let mut request = request;
    request.version = request.version.checked_add(1).ok_or(StoreError::Corrupt)?;
    let subject = Subject::Object(request_object(request.project, request.id));
    let resource = Resource::Ephemeral(Box::new(request));
    plan.outcome = Applied::Resource(resource.clone());
    if let Resource::Ephemeral(value) = &resource {
        if value.state == EphemeralState::Waiting {
            plan.put(
                waiting_key(value.sequence),
                Record::Resource(resource.clone()),
            );
        }
    }
    plan.upsert(subject, resource);
    Ok(())
}

pub(super) fn target(scope: EphemeralScope) -> Target {
    match scope {
        EphemeralScope::Organisation { organisation_id } => Target::Organisation(organisation_id),
        EphemeralScope::Project { project } => Target::Project(project),
    }
}

pub(super) fn read_policy(
    reader: &impl Reader,
    identity: Identity,
    scope: EphemeralScope,
) -> Decision<View> {
    let route = match scope {
        EphemeralScope::Organisation { .. } => GET_ORG_EPHEMERAL_POLICY,
        EphemeralScope::Project { .. } => GET_PROJECT_EPHEMERAL_POLICY,
    };
    check(reader, identity, route.action(), target(scope))?;
    existing_scope(reader, scope)?;
    Ok(View::EphemeralPolicy(policy(reader, scope)?))
}

fn existing_scope(reader: &impl Reader, scope: EphemeralScope) -> Decision<()> {
    match scope {
        EphemeralScope::Organisation { organisation_id } => {
            required(reader, obj(Collection::Organisations, organisation_id))?;
        }
        EphemeralScope::Project { project } => {
            required(reader, project_object(project))?;
        }
    }
    Ok(())
}

pub(super) fn internal_command(mutation: &Mutation) -> bool {
    matches!(
        mutation,
        Mutation::AdmitEphemeral { .. }
            | Mutation::ReadyEphemeral { .. }
            | Mutation::ExpireEphemeral { .. }
            | Mutation::NoticeEphemeralPreemption { .. }
            | Mutation::FinishEphemeralPreemption { .. }
            | Mutation::DestroyEphemeral { .. }
    )
}

pub(super) fn guard(reader: &impl Reader, identity: Identity, mutation: &Mutation) -> Decision<()> {
    match *mutation {
        Mutation::ReadyEphemeral {
            project,
            request_id,
            lease_id,
        }
        | Mutation::DestroyEphemeral {
            project,
            request_id,
            lease_id,
        } => {
            let Identity::Node(actor) = identity else {
                return Err(ErrorCode::Unauthenticated.into());
            };
            let node = mutation::current_node(reader, actor)?;
            if node.cluster.state != NodeState::Active {
                return Err(ErrorCode::Forbidden.into());
            }
            if !request(reader, project, request_id)?
                .lease
                .is_some_and(|lease| lease.node == actor && lease.id == lease_id)
            {
                return Err(ErrorCode::NotFound.into());
            }
            Ok(())
        }
        _ if internal_command(mutation) => scheduler_control(reader, identity),
        _ => Ok(()),
    }
}

type Nodes = Vec<(Node, CapacityLedger)>;

fn objects(
    reader: &impl Reader,
    collection: Collection,
    mut visit: impl FnMut(Object, Record) -> Decision<bool>,
) -> Decision<bool> {
    let mut after = None;
    loop {
        let rows = reader.objects(collection, after, PAGE)?;
        let done = rows.len() < PAGE;
        for (object, row) in rows {
            after = Some(object.id);
            if visit(object, row)? {
                return Ok(true);
            }
        }
        if done {
            return Ok(false);
        }
    }
}

fn nodes(reader: &impl Reader) -> Decision<Nodes> {
    let mut result = Vec::new();
    objects(reader, Collection::Nodes, |object, row| {
        if let Record::Resource(Resource::Node(node)) = row {
            result.push((node, mutation::node_ledger(reader, object.id)?));
        }
        Ok(false)
    })?;
    Ok(result)
}

fn placements(nodes: &Nodes) -> Vec<PlacementNode<'_>> {
    nodes
        .iter()
        .map(|(node, ledger)| PlacementNode { node, ledger })
        .collect()
}

fn ever_fits(reader: &impl Reader, spec: &PlacementRequest) -> Decision<bool> {
    objects(reader, Collection::Nodes, |_, row| {
        let Record::Resource(Resource::Node(mut node)) = row else {
            return Ok(false);
        };
        if node.cluster.state == NodeState::Removed {
            return Ok(false);
        }
        node.cluster.state = NodeState::Active;
        node.cluster.placement = PlacementHold::default();
        Ok(matches!(
            place(PlacementSnapshot {
                request: spec,
                assignment_reserved: false,
                nodes: &[PlacementNode {
                    node: &node,
                    ledger: &CapacityLedger::default()
                }]
            }),
            PlacementDecision::Place { .. }
        ))
    })
}

struct ScopeState {
    policy: EphemeralPolicy,
    usage: EphemeralUsage,
    service: Service,
}

fn load_scope(
    reader: &impl Reader,
    scope: EphemeralScope,
    floor: u64,
) -> StorageResult<ScopeState> {
    let usage = usage(reader, scope)?;
    let mut service = service(reader, scope)?.unwrap_or_default();
    if usage.waiting.count == 0 {
        service.work = service.work.max(floor);
    }
    Ok(ScopeState {
        policy: policy(reader, scope)?,
        usage,
        service,
    })
}

fn load_scopes(
    reader: &impl Reader,
    project: ProjectScope,
    queue: Queue,
) -> StorageResult<[ScopeState; 2]> {
    let [org, project] = EphemeralScope::for_project(project);
    let organisation = load_scope(reader, org, queue.floor)?;
    let project = load_scope(reader, project, organisation.service.floor)?;
    Ok([organisation, project])
}

fn held_fits(state: &ScopeState, spec: &EphemeralSpec) -> bool {
    state.policy.permits(spec) && state.usage.held.add(spec.resources).fits(state.policy.held)
}

fn effective_priority(project_turn: u64, submitted: u64, priority: u8) -> u64 {
    (u64::from(priority) + project_turn.saturating_sub(submitted) / 8).min(7)
}

fn charge(amount: Resources) -> u64 {
    amount.cpu_millicores.div_ceil(100)
        + amount.memory_bytes.div_ceil(64 << 20)
        + amount.disk_bytes.div_ceil(1 << 30)
        + amount.gpu_memory_bytes.div_ceil(64 << 20)
}

pub(super) fn choose(reader: &impl Reader, at: Timestamp) -> Decision<Option<EphemeralAdmission>> {
    let queue = queue(reader)?;
    if queue.waiting == 0 {
        return Ok(None);
    }
    let nodes = nodes(reader)?;
    let placements = placements(&nodes);
    if placements.is_empty() {
        return Ok(None);
    }
    let mut scopes = BTreeMap::<EphemeralScope, ScopeState>::new();
    let mut active = BTreeMap::new();
    let mut eligible = Vec::new();
    objects(reader, Collection::EphemeralWaiting, |_, row| {
        let Record::Resource(Resource::Ephemeral(value)) = row else {
            return Err(StoreError::Corrupt.into());
        };
        if at >= value.spec.queue_deadline {
            return Ok(false);
        }
        let project = value.project;
        let org_id = project.organisation_id;
        let enabled = match active.entry(org_id) {
            std::collections::btree_map::Entry::Occupied(entry) => *entry.get(),
            std::collections::btree_map::Entry::Vacant(entry) => *entry.insert(
                organisation(reader, org_id)?
                    .is_some_and(|org| org.state == OrganisationState::Active),
            ),
        };
        if !enabled {
            return Ok(false);
        }
        let [org_key, project_key] = EphemeralScope::for_project(project);
        if let std::collections::btree_map::Entry::Vacant(entry) = scopes.entry(org_key) {
            entry.insert(load_scope(reader, org_key, queue.floor)?);
        }
        let org = &scopes[&org_key];
        if !held_fits(org, &value.spec) {
            return Ok(false);
        }
        let org_service = org.service;
        if let std::collections::btree_map::Entry::Vacant(entry) = scopes.entry(project_key) {
            entry.insert(load_scope(reader, project_key, org_service.floor)?);
        }
        let child = &scopes[&project_key];
        if held_fits(child, &value.spec) {
            let order = (
                org_service.work,
                org_service.turns,
                org_id,
                child.service.work,
                child.service.turns,
                project.project_id,
                Reverse(effective_priority(
                    child.service.turns,
                    value.submitted_turn,
                    value.spec.priority,
                )),
                value.sequence,
            );
            eligible.push((order, value));
        }
        Ok(false)
    })?;
    eligible.sort_unstable_by_key(|(order, _)| *order);
    // Compare each distinct placement shape at most once against this snapshot.
    let mut decisions = BTreeMap::new();
    for (_, value) in eligible {
        let placement = value.spec.placement(value.project);
        let key = serde_json::to_vec(&placement).map_err(|_| StoreError::Corrupt)?;
        let decision = decisions.entry(key).or_insert_with(|| {
            place(PlacementSnapshot {
                request: &placement,
                nodes: &placements,
                assignment_reserved: false,
            })
        });
        if let PlacementDecision::Place {
            node,
            expected_revision,
            ..
        } = *decision
        {
            return Ok(Some(EphemeralAdmission {
                project: value.project,
                request_id: value.id,
                node,
                expected_revision,
            }));
        }
    }
    Ok(None)
}

pub(super) fn explain(
    reader: &impl Reader,
    identity: Identity,
    at: Timestamp,
    project: ProjectScope,
    id: Uuid,
) -> Decision<View> {
    check(
        reader,
        identity,
        Action::ReadEphemeral,
        Target::Object(request_object(project, id)),
    )?;
    let value = request(reader, project, id)?;
    let reason = if value.state != EphemeralState::Waiting || at >= value.spec.queue_deadline {
        Some(ErrorCode::EphemeralTransition)
    } else if load_scopes(reader, project, queue(reader)?)?
        .iter()
        .any(|scope| !held_fits(scope, &value.spec))
    {
        Some(ErrorCode::EphemeralQuota)
    } else {
        match place(PlacementSnapshot {
            request: &value.spec.placement(project),
            nodes: &placements(&nodes(reader)?),
            assignment_reserved: false,
        }) {
            PlacementDecision::Place { .. } => None,
            // A tenant may see current availability, without node identity,
            // another tenant's allocation, or a detailed resource oracle.
            PlacementDecision::Blocked { .. } => Some(ErrorCode::Unavailable),
        }
    };
    Ok(View::EphemeralPlacement(EphemeralPlacement {
        fits: reason.is_none(),
        reason,
    }))
}

fn remove_waiting(
    plan: &mut Plan,
    reader: &impl Reader,
    value: &EphemeralRequest,
    mut queue: Queue,
    admit: bool,
) -> Decision<()> {
    queue.waiting = queue.waiting.checked_sub(1).ok_or(StoreError::Corrupt)?;
    let scopes = load_scopes(reader, value.project, queue)?;
    let project_work = scopes[1].service.work;
    let keys = EphemeralScope::for_project(value.project);
    for (i, (scope, key)) in scopes.into_iter().zip(keys).enumerate() {
        let mut usage = scope.usage;
        usage.waiting = usage
            .waiting
            .remove(value.spec.resources)
            .ok_or(StoreError::Corrupt)?;
        if admit {
            usage.held = usage.held.add(value.spec.resources);
            let mut service = scope.service;
            if i == 0 {
                queue.floor = queue.floor.max(service.work);
                service.floor = service.floor.max(project_work);
            }
            service.work = service
                .work
                .checked_add(charge(value.spec.resources))
                .ok_or(StoreError::Corrupt)?;
            service.turns = service.turns.checked_add(1).ok_or(StoreError::Corrupt)?;
            plan.put(
                RecordKey::EphemeralService(key),
                Record::EphemeralService(service),
            );
        }
        plan.put(
            RecordKey::EphemeralUsage(key),
            Record::EphemeralUsage(usage),
        );
    }
    plan.put(RecordKey::EphemeralQueue, Record::EphemeralQueue(queue));
    plan.put(waiting_key(value.sequence), Record::Pruned);
    Ok(())
}

fn free_held(
    plan: &mut Plan,
    reader: &impl Reader,
    value: &EphemeralRequest,
    lease_id: Uuid,
) -> Decision<()> {
    for scope in EphemeralScope::for_project(value.project) {
        let key = RecordKey::EphemeralUsage(scope);
        let pending = plan
            .writes
            .iter()
            .rev()
            .find(|(pending, _)| *pending == key)
            .map(|(_, row)| row.clone());
        let mut current = usage_row(match pending {
            Some(row) => Some(row),
            None => reader.get(&key)?,
        })?;
        current.held = current
            .held
            .remove(value.spec.resources)
            .ok_or(StoreError::Corrupt)?;
        plan.put(key, Record::EphemeralUsage(current));
    }
    plan.put(RecordKey::EphemeralAssignment(lease_id), Record::Pruned);
    Ok(())
}

pub(super) fn fence_lease(
    plan: &mut Plan,
    reader: &impl Reader,
    workload_id: Uuid,
    node: NodeActor,
) -> Decision<()> {
    let object = match reader.get(&RecordKey::EphemeralAssignment(workload_id))? {
        None => return Ok(()),
        Some(Record::EphemeralObject(object)) => object,
        _ => return Err(StoreError::Corrupt.into()),
    };
    let Resource::Ephemeral(mut value) = required(reader, object)? else {
        return Err(StoreError::Corrupt.into());
    };
    let lease = value.lease.as_mut().ok_or(StoreError::Corrupt)?;
    if lease.node != node || lease.id != workload_id {
        return Err(StoreError::Corrupt.into());
    }
    lease.fenced = true;
    lease.ended_as = Some(lease.ended_as.unwrap_or(EphemeralState::Expired));
    value.state = EphemeralState::Destroyed;
    free_held(plan, reader, &value, workload_id)?;
    let outcome = plan.outcome.clone();
    put_request(plan, *value)?;
    plan.outcome = outcome;
    Ok(())
}

pub(super) fn prepare(
    reader: &impl Reader,
    identity: Identity,
    command: &CommandV2,
) -> Decision<Plan> {
    let at = command.at;
    let mut plan = Plan::new(Applied::Empty);
    match &command.mutation {
        Mutation::SetEphemeralPolicy { scope, policy } => {
            existing_scope(reader, *scope)?;
            if !policy.valid() {
                return Err(ErrorCode::InvalidRequest.into());
            }
            let usage = usage(reader, *scope)?;
            if !usage.waiting.fits(policy.waiting) || !usage.held.fits(policy.held) {
                return Err(ErrorCode::EphemeralQuota.into());
            }
            plan.put(
                RecordKey::EphemeralPolicy(*scope),
                Record::EphemeralPolicy(policy.clone()),
            );
        }
        Mutation::SubmitEphemeral {
            project,
            request_id,
            spec,
        } => {
            existing_scope(reader, EphemeralScope::Project { project: *project })?;
            let object = request_object(*project, *request_id);
            if let Some(Resource::Ephemeral(value)) = object_resource(reader, object)? {
                if value.spec != *spec {
                    return Err(ErrorCode::EphemeralIntentConflict.into());
                }
                return Ok(Plan::new(Applied::Resource(Resource::Ephemeral(value))));
            }
            spec.validate(*project)?;
            let mut queue = queue(reader)?;
            let scopes = load_scopes(reader, *project, queue)?;
            let refusal = if scopes.iter().any(|scope| !scope.policy.permits(spec)) {
                Some(ErrorCode::EphemeralPolicyDenied)
            } else if scopes.iter().any(|scope| {
                !scope
                    .usage
                    .waiting
                    .add(spec.resources)
                    .fits(scope.policy.waiting)
                    || !EphemeralCapacity::default()
                        .add(spec.resources)
                        .fits(scope.policy.held)
            }) {
                Some(ErrorCode::EphemeralQuota)
            } else if at < spec.queue_deadline && !ever_fits(reader, &spec.placement(*project))? {
                Some(ErrorCode::EphemeralUnsatisfiable)
            } else {
                None
            };
            let state = if refusal.is_some() {
                EphemeralState::Refused
            } else if at >= spec.queue_deadline {
                EphemeralState::DeadlinePassed
            } else {
                EphemeralState::Waiting
            };
            let value = EphemeralRequest {
                project: *project,
                id: *request_id,
                spec: spec.clone(),
                created_at: at,
                version: 0,
                state,
                refusal,
                lease: None,
                sequence: queue.sequence,
                submitted_turn: scopes[1].service.turns,
            };
            if state == EphemeralState::Waiting {
                queue.sequence = queue.sequence.checked_add(1).ok_or(StoreError::Corrupt)?;
                queue.waiting = queue.waiting.checked_add(1).ok_or(StoreError::Corrupt)?;
                plan.put(RecordKey::EphemeralQueue, Record::EphemeralQueue(queue));
                for (key, scope) in EphemeralScope::for_project(*project)
                    .into_iter()
                    .zip(scopes)
                {
                    let mut usage = scope.usage;
                    usage.waiting = usage.waiting.add(spec.resources);
                    plan.put(
                        RecordKey::EphemeralUsage(key),
                        Record::EphemeralUsage(usage),
                    );
                    if usage.waiting.count == 1 {
                        plan.put(
                            RecordKey::EphemeralService(key),
                            Record::EphemeralService(scope.service),
                        );
                    }
                }
            }
            put_request(&mut plan, value)?;
        }
        Mutation::AdmitEphemeral { expected, lease_id } => {
            if choose(reader, at)? != Some(*expected) {
                return Err(ErrorCode::EphemeralAdmissionChanged.into());
            }
            let mut value = request(reader, expected.project, expected.request_id)?;
            let queue = queue(reader)?;
            let max_lifetime = load_scopes(reader, expected.project, queue)?
                .into_iter()
                .map(|scope| scope.policy.max_lifetime_seconds)
                .min()
                .expect("two scopes");
            let lease = EphemeralLease {
                id: *lease_id,
                node: expected.node,
                admitted_at: at,
                deadline: at
                    .checked_add(value.spec.duration_seconds.into())
                    .ok_or(ErrorCode::InvalidRequest)?,
                max_deadline: at
                    .checked_add(max_lifetime.into())
                    .ok_or(ErrorCode::InvalidRequest)?,
                notice_deadline: None,
                ended_as: None,
                fenced: false,
            };
            plan = mutation::ephemeral_assign(
                reader,
                identity,
                command,
                expected,
                *lease_id,
                value.spec.placement(value.project),
            )?;
            remove_waiting(&mut plan, reader, &value, queue, true)?;
            value.state = EphemeralState::Admitted;
            value.lease = Some(lease);
            plan.put(
                RecordKey::EphemeralAssignment(*lease_id),
                Record::EphemeralObject(request_object(value.project, value.id)),
            );
            put_request(&mut plan, value)?;
        }
        Mutation::CancelEphemeral {
            project,
            request_id,
        }
        | Mutation::ExpireEphemeral {
            project,
            request_id,
        } => {
            let mut value = request(reader, *project, *request_id)?;
            let cancel = matches!(command.mutation, Mutation::CancelEphemeral { .. });
            if value.state == EphemeralState::Waiting && (cancel || at >= value.spec.queue_deadline)
            {
                remove_waiting(&mut plan, reader, &value, queue(reader)?, false)?;
                value.state = if cancel {
                    EphemeralState::Cancelled
                } else {
                    EphemeralState::DeadlinePassed
                };
            } else if !cancel
                && value.state.running()
                && value.lease.is_some_and(|lease| at >= lease.deadline)
            {
                end(&mut value, EphemeralState::Expired)?;
            } else {
                return Err(ErrorCode::EphemeralTransition.into());
            }
            put_request(&mut plan, value)?;
        }
        Mutation::ReadyEphemeral {
            project,
            request_id,
            ..
        } => {
            let mut value = request(reader, *project, *request_id)?;
            if value.state != EphemeralState::Admitted
                || value.lease.is_none_or(|lease| at >= lease.deadline)
            {
                return Err(ErrorCode::EphemeralTransition.into());
            }
            value.state = EphemeralState::Ready;
            put_request(&mut plan, value)?;
        }
        Mutation::RenewEphemeral {
            project,
            request_id,
            deadline,
        } => {
            let mut value = request(reader, *project, *request_id)?;
            if !matches!(
                value.state,
                EphemeralState::Admitted | EphemeralState::Ready
            ) {
                return Err(ErrorCode::EphemeralTransition.into());
            }
            let lease = value.lease.as_mut().ok_or(StoreError::Corrupt)?;
            if at >= lease.deadline || *deadline <= lease.deadline {
                return Err(ErrorCode::EphemeralTransition.into());
            }
            let max_lifetime = load_scopes(reader, *project, queue(reader)?)?
                .into_iter()
                .map(|scope| scope.policy.max_lifetime_seconds)
                .min()
                .expect("two scopes");
            if *deadline
                > lease
                    .max_deadline
                    .min(lease.admitted_at.saturating_add(max_lifetime.into()))
            {
                return Err(ErrorCode::EphemeralPolicyDenied.into());
            }
            lease.deadline = *deadline;
            put_request(&mut plan, value)?;
        }
        Mutation::ReleaseEphemeral {
            project,
            request_id,
        } => {
            let mut value = request(reader, *project, *request_id)?;
            if !value.state.running() {
                return Err(ErrorCode::EphemeralTransition.into());
            }
            end(&mut value, EphemeralState::Released)?;
            put_request(&mut plan, value)?;
        }
        Mutation::FinishEphemeralPreemption {
            project,
            request_id,
            lease_id,
        } => {
            let mut value = request(reader, *project, *request_id)?;
            if value.state != EphemeralState::PreemptionNotice
                || value.lease.is_none_or(|lease| {
                    lease.id != *lease_id
                        || lease.notice_deadline.is_none_or(|deadline| at < deadline)
                })
            {
                return Err(ErrorCode::EphemeralTransition.into());
            }
            end(&mut value, EphemeralState::Preempted)?;
            put_request(&mut plan, value)?;
        }
        Mutation::DestroyEphemeral {
            project,
            request_id,
            lease_id,
        } => {
            let mut value = request(reader, *project, *request_id)?;
            if !matches!(
                value.state,
                EphemeralState::Released | EphemeralState::Expired | EphemeralState::Preempted
            ) {
                return Err(ErrorCode::EphemeralTransition.into());
            }
            let lease = value.lease.ok_or(StoreError::Corrupt)?;
            plan = mutation::ephemeral_unassign(reader, lease.node, *lease_id, at)?;
            free_held(&mut plan, reader, &value, *lease_id)?;
            value.state = EphemeralState::Destroyed;
            put_request(&mut plan, value)?;
        }
        Mutation::NoticeEphemeralPreemption { trigger } => {
            for mut value in victims(reader, at, trigger)? {
                value.state = EphemeralState::PreemptionNotice;
                let lease = value.lease.as_mut().ok_or(StoreError::Corrupt)?;
                lease.notice_deadline = Some(
                    at.saturating_add(PREEMPTION_NOTICE_SECONDS)
                        .min(lease.deadline),
                );
                put_request(&mut plan, value)?;
            }
            plan.outcome = Applied::Empty;
        }
        _ => return Err(StoreError::Corrupt.into()),
    }
    Ok(plan)
}

fn end(value: &mut EphemeralRequest, state: EphemeralState) -> Decision<()> {
    value.lease.as_mut().ok_or(StoreError::Corrupt)?.ended_as = Some(state);
    value.state = state;
    Ok(())
}

fn victims(
    reader: &impl Reader,
    at: Timestamp,
    trigger: &EphemeralPreemption,
) -> Decision<Vec<EphemeralRequest>> {
    let (placement, priority, target) = match trigger {
        EphemeralPreemption::HigherPriority {
            project,
            request_id,
        } => {
            let value = request(reader, *project, *request_id)?;
            if value.state != EphemeralState::Waiting
                || at >= value.spec.queue_deadline
                || !organisation(reader, project.organisation_id)?
                    .is_some_and(|org| org.state == OrganisationState::Active)
                || load_scopes(reader, *project, queue(reader)?)?
                    .iter()
                    .any(|scope| !held_fits(scope, &value.spec))
            {
                return Err(ErrorCode::EphemeralTransition.into());
            }
            (
                value.spec.placement(*project),
                Some(value.spec.priority),
                None,
            )
        }
        EphemeralPreemption::Failover { node, request } => {
            mutation::current_node(reader, *node)?;
            request.validate()?;
            if !request.failover || request.bucket != Bucket::Permanent {
                return Err(ErrorCode::InvalidRequest.into());
            }
            (request.clone(), None, Some(node.node_id))
        }
    };
    let fits = |node: &Node, ledger: &CapacityLedger| {
        matches!(
            place(PlacementSnapshot {
                request: &placement,
                nodes: &[PlacementNode { node, ledger }],
                assignment_reserved: false
            }),
            PlacementDecision::Place { .. }
        )
    };
    let nodes = nodes(reader)?;
    if nodes
        .iter()
        .filter(|(node, _)| target.is_none_or(|id| id == node.id))
        .any(|(node, ledger)| fits(node, ledger))
    {
        return Ok(Vec::new());
    }
    let mut best: Option<(Uuid, Vec<EphemeralRequest>)> = None;
    for (node, mut ledger) in nodes
        .into_iter()
        .filter(|(node, _)| target.is_none_or(|id| id == node.id))
    {
        let mut candidates = Vec::new();
        let assignments = ledger.reservations.keys().copied().collect::<Vec<_>>();
        for id in assignments {
            let Some(Record::EphemeralObject(object)) =
                reader.get(&RecordKey::EphemeralAssignment(id))?
            else {
                continue;
            };
            let Resource::Ephemeral(value) = required(reader, object)? else {
                return Err(StoreError::Corrupt.into());
            };
            let lease = value.lease.ok_or(StoreError::Corrupt)?;
            if matches!(
                value.state,
                EphemeralState::PreemptionNotice
                    | EphemeralState::Preempted
                    | EphemeralState::Released
                    | EphemeralState::Expired
            ) {
                ledger.reservations.remove(&id);
            } else if value.state.running()
                && lease.deadline > at
                && value.spec.preemptible
                && priority.is_none_or(|limit| limit > value.spec.priority)
            {
                candidates.push((value.spec.priority, id, *value));
            }
        }
        if fits(&node, &ledger) {
            return Ok(Vec::new());
        }
        candidates.sort_unstable_by_key(|(priority, id, _)| (*priority, *id));
        let mut selected = Vec::new();
        for (_, id, value) in candidates {
            let entry = ledger.reservations.remove(&id).ok_or(StoreError::Corrupt)?;
            selected.push((id, entry, value));
            if fits(&node, &ledger) {
                break;
            }
        }
        if !fits(&node, &ledger) {
            continue;
        }
        // Remove redundant victims. Fit is monotone as reservations are removed.
        for index in (0..selected.len()).rev() {
            let (id, reservation, _) = &selected[index];
            ledger.reservations.insert(*id, reservation.clone());
            if fits(&node, &ledger) {
                selected.remove(index);
            } else {
                ledger.reservations.remove(id);
            }
        }
        let selected = selected
            .into_iter()
            .map(|(_, _, value)| value)
            .collect::<Vec<_>>();
        if best
            .as_ref()
            .is_none_or(|(id, values)| (selected.len(), node.id) < (values.len(), *id))
        {
            best = Some((node.id, selected));
        }
    }
    Ok(best.map(|(_, values)| values).unwrap_or_default())
}
