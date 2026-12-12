use super::*;
use std::cmp::Reverse;
use std::collections::BTreeMap;

const PAGE: usize = 512;
const HOLD_SECONDS: u64 = 60;
const REFUSALS_PER_MINUTE: u16 = 128;

/// A preemption hold on one node. Its ID is the position of its deadline row,
/// unique for the life of the installation, so a later hold on the same node
/// or for the same trigger never shares it.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Hold {
    trigger: EphemeralPreemption,
    expires_at: Timestamp,
    deadline_key: Object,
    victims: Vec<Victim>,
}

impl Hold {
    pub(super) fn id(&self) -> Uuid {
        self.deadline_key.id
    }
}

/// A lease a hold put under notice. A client ID can name a later request once
/// the first is forgotten, so the victim also records the generation and the
/// lease that received the notice.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Victim {
    object: Object,
    generation: u64,
    lease_id: Uuid,
}

/// Every index that points at a hold (the deadline index and the trigger
/// index) stores this pair. [`resolve_hold`] is the only way a command follows
/// one (the sweep and the invariant check use [`resolve_stored_hold`]), so an
/// entry left over from an earlier hold never reaches a later one.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct HoldRef {
    node: Uuid,
    hold: Uuid,
}

impl HoldRef {
    fn of(node: Uuid, hold: &Hold) -> Self {
        Self {
            node,
            hold: hold.id(),
        }
    }
}

/// The hold row stored for a node, whether or not its expiry has passed.
/// Only the expiry sweep, victim selection (which must not overwrite a row
/// the sweep has yet to clear) and the invariant check read holds this way.
/// Every command that acts through a hold uses [`active_hold`] or
/// [`resolve_hold`].
fn stored_hold(reader: &impl Reader, node: Uuid) -> StorageResult<Option<Hold>> {
    match reader.get(&RecordKey::EphemeralHold(node))? {
        None => Ok(None),
        Some(Record::EphemeralHold(hold)) => Ok(Some(hold)),
        _ => Err(StoreError::Corrupt),
    }
}

/// The stored hold a reference names, expired or not. For the sweep and the
/// invariant check only.
fn resolve_stored_hold(reader: &impl Reader, reference: HoldRef) -> StorageResult<Option<Hold>> {
    Ok(stored_hold(reader, reference.node)?.filter(|hold| hold.id() == reference.hold))
}

/// The hold in force on a node at commit time `at`. A hold is gone once its
/// expiry is reached, even while the bounded sweep has yet to remove its row,
/// so no command can cancel it, finish one of its notices, consume it, be
/// excluded by it or recover it after that second.
fn active_hold(reader: &impl Reader, node: Uuid, at: Timestamp) -> StorageResult<Option<Hold>> {
    Ok(stored_hold(reader, node)?.filter(|hold| at < hold.expires_at))
}

/// The hold a reference names, if that hold is still the one recorded on its
/// node and still in force at commit time `at`.
fn resolve_hold(
    reader: &impl Reader,
    reference: HoldRef,
    at: Timestamp,
) -> StorageResult<Option<Hold>> {
    Ok(active_hold(reader, reference.node, at)?.filter(|hold| hold.id() == reference.hold))
}

/// Whether a hold was taken for this trigger. A priority trigger is its
/// project, request ID and generation. A failover trigger is its node actor
/// (node and incarnation), workload ID and whole placement shape, but not the
/// ledger revision: destroying a victim moves the revision, so a retry
/// necessarily carries a newer one than the hold recorded. The shape and
/// workload are compared in full, so a retry can never recover a hold taken
/// for another workload or another shape.
fn same_trigger(held: &EphemeralPreemption, trigger: &EphemeralPreemption) -> bool {
    match (held, trigger) {
        (
            EphemeralPreemption::Failover {
                node,
                workload_id,
                request,
                expected_revision: _,
            },
            EphemeralPreemption::Failover {
                node: retry_node,
                workload_id: retry_workload,
                request: retry_request,
                expected_revision: _,
            },
        ) => node == retry_node && workload_id == retry_workload && request == retry_request,
        (
            EphemeralPreemption::HigherPriority {
                project,
                request_id,
                generation,
            },
            EphemeralPreemption::HigherPriority {
                project: retry_project,
                request_id: retry_request,
                generation: retry_generation,
            },
        ) => {
            project == retry_project
                && request_id == retry_request
                && generation == retry_generation
        }
        _ => false,
    }
}

/// The victim's request while it is still under this hold's notice: the same
/// generation, the same lease, in notice from this hold. Anything else is a
/// later request, a lease that has moved on or a notice from a later hold,
/// and this hold must not touch it.
fn noticed(
    reader: &impl Reader,
    hold: Uuid,
    victim: &Victim,
) -> StorageResult<Option<EphemeralRequest>> {
    Ok(match object_resource(reader, victim.object)? {
        Some(Resource::Ephemeral(value))
            if value.generation == victim.generation
                && value.state == EphemeralState::PreemptionNotice
                && value.lease.is_some_and(|lease| {
                    lease.id == victim.lease_id && lease.notice_hold == Some(hold)
                }) =>
        {
            Some(*value)
        }
        _ => None,
    })
}

/// The notices a hold has issued that are still current.
fn current_notices(reader: &impl Reader, hold: &Hold) -> StorageResult<Vec<EphemeralNotice>> {
    let mut notices = Vec::new();
    for victim in &hold.victims {
        let Some(value) = noticed(reader, hold.id(), victim)? else {
            continue;
        };
        let lease = value.lease.ok_or(StoreError::Corrupt)?;
        notices.push(EphemeralNotice {
            project: value.project,
            request_id: value.id,
            generation: value.generation,
            lease_id: lease.id,
            node: lease.node,
            hold_id: hold.id(),
            deadline: lease.notice_deadline.ok_or(StoreError::Corrupt)?,
        });
    }
    Ok(notices)
}

fn grant(node: Uuid, hold: &Hold, notices: Vec<EphemeralNotice>) -> Applied {
    Applied::EphemeralHold(Some(EphemeralHoldGrant {
        node_id: node,
        hold_id: hold.id(),
        expires_at: hold.expires_at,
        notices,
    }))
}

fn withdraw_hold(plan: &mut Plan, reader: &impl Reader, node: Uuid, hold: Hold) -> Decision<()> {
    for victim in &hold.victims {
        let Some(mut value) = noticed(reader, hold.id(), victim)? else {
            continue;
        };
        let lease = value.lease.as_mut().ok_or(StoreError::Corrupt)?;
        value.state = lease.notice_from.take().ok_or(StoreError::Corrupt)?;
        lease.notice_deadline = None;
        lease.notice_hold = None;
        put_request(plan, value)?;
    }
    clear_hold(plan, reader, node, &hold)?;
    Ok(())
}

/// Removes a hold and the index entries that name it. The trigger index is
/// keyed by client ID and may already name a replacement hold for the same
/// request, which stays.
fn clear_hold(plan: &mut Plan, reader: &impl Reader, node: Uuid, hold: &Hold) -> StorageResult<()> {
    plan.put(
        RecordKey::Subject(Subject::Object(hold.deadline_key)),
        Record::Pruned,
    );
    plan.put(RecordKey::EphemeralHold(node), Record::Pruned);
    if let EphemeralPreemption::HigherPriority {
        project,
        request_id,
        ..
    } = hold.trigger
    {
        let key = RecordKey::EphemeralTrigger(request_object(project, request_id));
        if reader.get(&key)? == Some(Record::EphemeralHoldRef(HoldRef::of(node, hold))) {
            plan.put(key, Record::Pruned);
        }
    }
    Ok(())
}

pub(super) fn placement_allowed(
    reader: &impl Reader,
    node: Uuid,
    at: Timestamp,
    workload: Uuid,
    request: &PlacementRequest,
) -> StorageResult<bool> {
    Ok(active_hold(reader, node, at)?.is_none_or(|hold| {
        matches!(hold.trigger, EphemeralPreemption::Failover { workload_id, request: placement, .. } if workload_id == workload && placement == *request)
    }))
}

pub(super) fn assignment_hold(
    reader: &impl Reader,
    node: Uuid,
    at: Timestamp,
    command: &Mutation,
) -> Decision<Option<Hold>> {
    let Some(hold) = active_hold(reader, node, at)? else {
        return Ok(None);
    };
    let allowed = match (&hold.trigger, command) {
        (
            EphemeralPreemption::HigherPriority {
                project,
                request_id,
                generation,
            },
            Mutation::AdmitEphemeral { expected, .. },
        ) => {
            expected.project == *project
                && expected.request_id == *request_id
                && expected.generation == *generation
        }
        (
            EphemeralPreemption::Failover {
                workload_id,
                request,
                ..
            },
            Mutation::Assign {
                workload_id: assigned,
                request: shape,
                ..
            },
        ) => workload_id == assigned && request == shape,
        _ => false,
    };
    if allowed {
        Ok(Some(hold))
    } else {
        Err(ErrorCode::Unavailable.into())
    }
}

pub(super) fn consume_hold(
    plan: &mut Plan,
    reader: &impl Reader,
    node: Uuid,
    hold: Hold,
) -> Decision<()> {
    let outcome = plan.outcome.clone();
    withdraw_hold(plan, reader, node, hold)?;
    plan.outcome = outcome;
    Ok(())
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct Queue {
    pub(super) sequence: u64,
    pub(super) waiting: u64,
    pub(super) floor: u64,
    pub(super) sweep_after: Option<Uuid>,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct Service {
    pub(super) active: Option<u64>,
    pub(super) work: u64,
    pub(super) turns: u64,
    pub(super) floor: u64,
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

pub(super) fn ceiling(reader: &impl Reader, organisation: Uuid) -> Decision<EphemeralPolicy> {
    required(reader, obj(Collection::Organisations, organisation))?;
    match reader.get(&RecordKey::EphemeralCeiling(organisation))? {
        None => Ok(EphemeralPolicy::default()),
        Some(Record::EphemeralPolicy(value)) => Ok(value),
        _ => Err(StoreError::Corrupt.into()),
    }
}

fn configured_policy(
    reader: &impl Reader,
    scope: EphemeralScope,
) -> StorageResult<EphemeralPolicy> {
    match reader.get(&RecordKey::EphemeralPolicy(scope))? {
        None => Ok(EphemeralPolicy::default()),
        Some(Record::EphemeralPolicy(value)) => Ok(value),
        _ => Err(StoreError::Corrupt),
    }
}

pub(super) fn usage(reader: &impl Reader, scope: EphemeralScope) -> StorageResult<EphemeralUsage> {
    usage_row(reader.get(&RecordKey::EphemeralUsage(scope))?)
}

pub(super) fn policy(reader: &impl Reader, scope: EphemeralScope) -> Decision<EphemeralPolicy> {
    let own = configured_policy(reader, scope)?;
    Ok(match scope {
        EphemeralScope::Organisation { organisation_id } => {
            own.narrowed(&ceiling(reader, organisation_id)?)
        }
        EphemeralScope::Project { project } => own.narrowed(&policy(
            reader,
            EphemeralScope::Organisation {
                organisation_id: project.organisation_id,
            },
        )?),
    })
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

pub(super) fn rank_key(scope: EphemeralScope, service: Service) -> Option<RecordKey> {
    let active = service.active?;
    let organisation_id = match scope {
        EphemeralScope::Organisation { .. } => None,
        EphemeralScope::Project { project } => Some(project.organisation_id),
    };
    Some(RecordKey::Subject(Subject::Object(obj(
        Collection::EphemeralRank { organisation_id },
        Uuid::from_u128((u128::from(service.work) << 64) | u128::from(active)),
    ))))
}

pub(super) fn priority_key(project: ProjectScope, priority: u8, sequence: u64) -> RecordKey {
    RecordKey::Subject(Subject::Object(obj(
        Collection::EphemeralPriority { project, priority },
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

/// The request in the named generation. Another generation under the same
/// client ID is a different request, which this command must leave alone.
fn live(
    reader: &impl Reader,
    project: ProjectScope,
    request_id: Uuid,
    generation: u64,
) -> Decision<EphemeralRequest> {
    let value = request(reader, project, request_id)?;
    if value.generation != generation {
        return Err(ErrorCode::EphemeralTransition.into());
    }
    Ok(value)
}

fn next_generation(plan: &mut Plan, reader: &impl Reader, project: ProjectScope) -> Decision<u64> {
    let key = RecordKey::EphemeralGeneration(project);
    let last = match reader.get(&key)? {
        None => 0,
        Some(Record::EphemeralGeneration(last)) => last,
        _ => return Err(StoreError::Corrupt.into()),
    };
    let next = last.checked_add(1).ok_or(StoreError::Corrupt)?;
    plan.put(key, Record::EphemeralGeneration(next));
    Ok(next)
}

fn put_request(plan: &mut Plan, request: EphemeralRequest) -> Decision<()> {
    let mut request = request;
    request.version = request.version.checked_add(1).ok_or(StoreError::Corrupt)?;
    let object = request_object(request.project, request.id);
    if request.state != EphemeralState::Waiting && !request.state.running() {
        lease_key::remove(plan, object);
    }
    let subject = Subject::Object(object);
    let resource = Resource::Ephemeral(Box::new(request));
    plan.outcome = Applied::Resource(resource.clone());
    if let Resource::Ephemeral(value) = &resource {
        if value.state == EphemeralState::Waiting {
            plan.put(
                waiting_key(value.sequence),
                Record::Resource(resource.clone()),
            );
            plan.put(
                priority_key(value.project, value.spec.priority, value.sequence),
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
            | Mutation::FailEphemeral { .. }
            | Mutation::ExpireEphemeral { .. }
            | Mutation::NoticeEphemeralPreemption { .. }
            | Mutation::CancelEphemeralPreemption { .. }
            | Mutation::FinishEphemeralPreemption { .. }
            | Mutation::DestroyEphemeral { .. }
    )
}

/// Checks who may send a lifecycle command, before its receipt is read.
/// Nothing here reads the request, so a retried command whose request has
/// since been forgotten still reaches its receipt.
pub(super) fn guard(reader: &impl Reader, identity: Identity, mutation: &Mutation) -> Decision<()> {
    match *mutation {
        Mutation::ReadyEphemeral { .. }
        | Mutation::DestroyEphemeral { .. }
        | Mutation::FailEphemeral { .. } => {
            let Identity::Node(actor) = identity else {
                return Err(ErrorCode::Unauthenticated.into());
            };
            let node = mutation::current_node(reader, actor)?;
            if node.cluster.state != NodeState::Active {
                return Err(ErrorCode::Forbidden.into());
            }
            Ok(())
        }
        _ if internal_command(mutation) => scheduler_control(reader, identity),
        _ => Ok(()),
    }
}

/// Runs after the receipt lookup and before the command is prepared: a host
/// acts only on the lease assigned to it, in the generation it names.
pub(super) fn bind(reader: &impl Reader, identity: Identity, mutation: &Mutation) -> Decision<()> {
    match *mutation {
        Mutation::ReadyEphemeral {
            project,
            request_id,
            generation,
            lease_id,
        }
        | Mutation::DestroyEphemeral {
            project,
            request_id,
            generation,
            lease_id,
        }
        | Mutation::FailEphemeral {
            project,
            request_id,
            generation,
            lease_id,
        } => {
            let Identity::Node(actor) = identity else {
                return Err(ErrorCode::Unauthenticated.into());
            };
            let value = request(reader, project, request_id)?;
            if value.generation != generation
                || !value
                    .lease
                    .is_some_and(|lease| lease.node == actor && lease.id == lease_id)
            {
                return Err(ErrorCode::NotFound.into());
            }
            Ok(())
        }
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
    held_total: EphemeralCapacity,
    service: Service,
}

fn load_scope(reader: &impl Reader, scope: EphemeralScope, floor: u64) -> Decision<ScopeState> {
    let usage = usage(reader, scope)?;
    let mut service = service(reader, scope)?.unwrap_or_default();
    service.work = service.work.max(floor);
    Ok(ScopeState {
        policy: policy(reader, scope)?,
        held_total: permanent::total_held(reader, scope, usage.held)?,
        usage,
        service,
    })
}

fn load_scopes(
    reader: &impl Reader,
    project: ProjectScope,
    queue: Queue,
) -> Decision<[ScopeState; 2]> {
    let [org, project] = EphemeralScope::for_project(project);
    let organisation = load_scope(reader, org, queue.floor)?;
    let project = load_scope(reader, project, organisation.service.floor)?;
    Ok([organisation, project])
}

fn exceeds_queue_limit(deadline: Timestamp, issued: Timestamp, policy: &EphemeralPolicy) -> bool {
    issuer_deadline(issued, policy.max_queue_seconds.into()).is_some_and(|upper| deadline > upper)
}

fn admission_fits(state: &ScopeState, value: &EphemeralRequest) -> bool {
    state.policy.permits(&value.spec)
        && !exceeds_queue_limit(value.spec.queue_deadline, value.created_at, &state.policy)
        && state.usage.waiting.fits(state.policy.waiting)
        && state
            .held_total
            .add(value.spec.resources)
            .fits(state.policy.held)
}

/// Turns wrap rather than saturate, so the age of a waiting request, the
/// number of its project's admissions since it was submitted, stays exact.
fn effective_priority(project_turn: u64, submitted: u64, priority: u8) -> u64 {
    (u64::from(priority) + project_turn.wrapping_sub(submitted) / 8).min(7)
}

fn charge(amount: Resources) -> u64 {
    amount.cpu_millicores.div_ceil(100)
        + amount.memory_bytes.div_ceil(64 << 20)
        + amount.disk_bytes.div_ceil(1 << 30)
        + amount.gpu_memory_bytes.div_ceil(64 << 20)
}

fn fit_key(value: &EphemeralRequest) -> StorageResult<RecordKey> {
    // All admission predicates other than queue expiry and aging are identical
    // within this group. Keep base priority so each group's FIFO can age.
    let spec = &value.spec;
    let project = value.project;
    let fit = serde_json::to_string(&(
        spec.placement(project),
        spec.priority,
        spec.duration_seconds,
        spec.image_source,
        &spec.access,
        spec.queue_deadline.saturating_sub(value.created_at),
    ))
    .map_err(|_| StoreError::Corrupt)?;
    Ok(RecordKey::EphemeralShapeId { project, fit })
}

fn shape_id(reader: &impl Reader, key: &RecordKey) -> StorageResult<Option<Uuid>> {
    match reader.get(key)? {
        None => Ok(None),
        Some(Record::EphemeralShapeId(id)) => Ok(Some(id)),
        _ => Err(StoreError::Corrupt),
    }
}

pub(super) fn shape_count(reader: &impl Reader, project: ProjectScope) -> StorageResult<u32> {
    match reader.get(&RecordKey::EphemeralShapeCount(project))? {
        None => Ok(0),
        Some(Record::EphemeralShapeCount(count)) => Ok(count),
        _ => Err(StoreError::Corrupt),
    }
}

fn shape_key(collection: Collection, id: Uuid) -> RecordKey {
    RecordKey::Subject(Subject::Object(obj(collection, id)))
}

pub(super) fn index_shape(
    plan: &mut Plan,
    reader: &impl Reader,
    value: &EphemeralRequest,
    insert: bool,
) -> Decision<()> {
    let project = value.project;
    let key = fit_key(value)?;
    let sequence = Uuid::from_u128(value.sequence.into());
    let shape = match shape_id(reader, &key)? {
        Some(id) => id,
        None if insert => {
            plan.put(key.clone(), Record::EphemeralShapeId(sequence));
            sequence
        }
        None => return Ok(()), // A waiting row without its fit-index entry.
    };
    let group = Collection::EphemeralShapeQueue { project, shape };
    let member = shape_key(group, sequence);
    let representative = shape_key(Collection::EphemeralShapes { project }, shape);
    let count = shape_count(reader, project)?;
    let next = if insert {
        let row = Record::Resource(Resource::Ephemeral(Box::new(value.clone())));
        plan.put(representative, row.clone());
        plan.put(member, row);
        count.checked_add(1).ok_or(StoreError::Corrupt)?
    } else {
        if reader.get(&member)?.is_none() {
            return Ok(()); // A waiting row without its fit-index entry.
        }
        plan.put(member, Record::Pruned);
        if reader.objects(group, None, 2)?.len() == 1 {
            plan.put(representative, Record::Pruned);
            plan.put(key, Record::Pruned);
        }
        count.checked_sub(1).ok_or(StoreError::Corrupt)?
    };
    plan.put(
        RecordKey::EphemeralShapeCount(project),
        if next == 0 {
            Record::Pruned
        } else {
            Record::EphemeralShapeCount(next)
        },
    );
    Ok(())
}

pub(super) fn choose(reader: &impl Reader, at: Timestamp) -> Decision<Option<EphemeralAdmission>> {
    let queue = queue(reader)?;
    if queue.waiting == 0 {
        return Ok(None);
    }
    let nodes = nodes(reader)?;
    let mut holds = BTreeMap::new();
    for (node, _) in &nodes {
        if let Some(hold) = active_hold(reader, node.id, at)? {
            holds.insert(node.id, hold.trigger);
        }
    }
    if nodes.is_empty() {
        return Ok(None);
    }
    let mut chosen = None;
    rank_rows(reader, None, |scope| {
        let EphemeralScope::Organisation { organisation_id } = scope else {
            return Err(StoreError::Corrupt.into());
        };
        if !organisation(reader, organisation_id)?
            .is_some_and(|org| org.state == OrganisationState::Active)
        {
            return Ok(false);
        }
        let org = load_scope(reader, scope, queue.floor)?;
        if !org.usage.waiting.fits(org.policy.waiting)
            || org.held_total.count >= org.policy.held.count
        {
            return Ok(false);
        }
        rank_rows(reader, Some(organisation_id), |scope| {
            let EphemeralScope::Project { project } = scope else {
                return Err(StoreError::Corrupt.into());
            };
            let child = load_scope(reader, scope, org.service.floor)?;
            if !child.usage.waiting.fits(child.policy.waiting)
                || child.held_total.count >= child.policy.held.count
            {
                return Ok(false);
            }
            if shape_count(reader, project)? == child.usage.waiting.count {
                chosen = fit_indexed_project(reader, at, project, &org, &child, &nodes, &holds)?;
                return Ok(chosen.is_some());
            }
            let mut heads = (0..=7)
                .map(|priority| priority_head(reader, project, priority, None))
                .collect::<StorageResult<Vec<_>>>()?;
            while let Some((priority, value)) = heads
                .iter()
                .enumerate()
                .filter_map(|(i, value)| value.as_ref().map(|value| (i, value)))
                .min_by_key(|(_, value)| {
                    (
                        Reverse(effective_priority(
                            child.service.turns,
                            value.submitted_turn,
                            value.spec.priority,
                        )),
                        value.sequence,
                    )
                })
            {
                if at < value.spec.queue_deadline
                    && admission_fits(&org, value)
                    && admission_fits(&child, value)
                {
                    let reserved = holds
                        .iter()
                        .find_map(|(&node, trigger)| triggered_by(trigger, value).then_some(node));
                    let placements = nodes
                        .iter()
                        .filter(|(node, _)| {
                            reserved.map_or_else(
                                || !holds.contains_key(&node.id),
                                |held| node.id == held,
                            )
                        })
                        .map(|(node, ledger)| PlacementNode { node, ledger })
                        .collect::<Vec<_>>();
                    if let PlacementDecision::Place {
                        node,
                        expected_revision,
                        ..
                    } = place(PlacementSnapshot {
                        request: &value.spec.placement(project),
                        nodes: &placements,
                        assignment_reserved: false,
                    }) {
                        chosen = Some(EphemeralAdmission {
                            project,
                            request_id: value.id,
                            generation: value.generation,
                            node,
                            expected_revision,
                        });
                        return Ok(true);
                    }
                }
                heads[priority] = priority_head(
                    reader,
                    project,
                    priority as u8,
                    Some(Uuid::from_u128(value.sequence.into())),
                )?;
            }
            Ok(false)
        })
    })?;
    Ok(chosen)
}

fn fit_indexed_project(
    reader: &impl Reader,
    at: Timestamp,
    project: ProjectScope,
    org: &ScopeState,
    child: &ScopeState,
    nodes: &Nodes,
    holds: &BTreeMap<Uuid, EphemeralPreemption>,
) -> Decision<Option<EphemeralAdmission>> {
    let generic = nodes
        .iter()
        .filter(|(node, _)| !holds.contains_key(&node.id))
        .map(|(node, ledger)| PlacementNode { node, ledger })
        .collect::<Vec<_>>();
    let mut best = None;
    let order = |value: &EphemeralRequest| {
        (
            Reverse(effective_priority(
                child.service.turns,
                value.submitted_turn,
                value.spec.priority,
            )),
            value.sequence,
        )
    };
    let placement =
        |value: &EphemeralRequest, hosts: &[PlacementNode<'_>]| match place(PlacementSnapshot {
            request: &value.spec.placement(project),
            nodes: hosts,
            assignment_reserved: false,
        }) {
            PlacementDecision::Place {
                node,
                expected_revision,
                ..
            } => Some(EphemeralAdmission {
                project,
                request_id: value.id,
                generation: value.generation,
                node,
                expected_revision,
            }),
            _ => None,
        };
    let reserved =
        |value: &EphemeralRequest| holds.values().any(|trigger| triggered_by(trigger, value));
    for (node_id, trigger) in holds {
        if let EphemeralPreemption::HigherPriority {
            project: scope,
            request_id,
            ..
        } = trigger
        {
            if *scope != project {
                continue;
            }
            let value = request(reader, project, *request_id)?;
            if !triggered_by(trigger, &value)
                || value.state != EphemeralState::Waiting
                || at >= value.spec.queue_deadline
                || !admission_fits(org, &value)
                || !admission_fits(child, &value)
            {
                continue;
            }
            if let Some((node, ledger)) = nodes.iter().find(|(node, _)| node.id == *node_id) {
                if let Some(candidate) = placement(&value, &[PlacementNode { node, ledger }]) {
                    let rank = order(&value);
                    if best.as_ref().is_none_or(|(current, _)| rank < *current) {
                        best = Some((rank, candidate));
                    }
                }
            }
        }
    }
    objects(
        reader,
        Collection::EphemeralShapes { project },
        |shape, row| {
            let Record::Resource(Resource::Ephemeral(value)) = row else {
                return Err(StoreError::Corrupt.into());
            };
            if !admission_fits(org, &value) || !admission_fits(child, &value) {
                return Ok(false);
            }
            let Some(mut candidate) = placement(&value, &generic) else {
                return Ok(false);
            };
            let group = Collection::EphemeralShapeQueue {
                project,
                shape: shape.id,
            };
            let mut after = None;
            while let Some((head, row)) = reader.objects(group, after, 1)?.pop() {
                let Record::Resource(Resource::Ephemeral(value)) = row else {
                    return Err(StoreError::Corrupt.into());
                };
                if at >= value.spec.queue_deadline || reserved(&value) {
                    after = Some(head.id);
                    continue;
                }
                let rank = order(&value);
                if best.as_ref().is_none_or(|(current, _)| rank < *current) {
                    candidate.request_id = value.id;
                    candidate.generation = value.generation;
                    best = Some((rank, candidate));
                }
                break;
            }
            Ok(false)
        },
    )?;
    Ok(best.map(|(_, candidate)| candidate))
}

/// Whether a hold was taken for this request, in this generation.
fn triggered_by(trigger: &EphemeralPreemption, value: &EphemeralRequest) -> bool {
    matches!(trigger, EphemeralPreemption::HigherPriority { project, request_id, generation }
        if *project == value.project && *request_id == value.id && *generation == value.generation)
}

fn rank_rows(
    reader: &impl Reader,
    organisation_id: Option<Uuid>,
    mut visit: impl FnMut(EphemeralScope) -> Decision<bool>,
) -> Decision<bool> {
    const RANK_PAGE: usize = 8;
    let mut after = None;
    loop {
        let rows = reader.objects(
            Collection::EphemeralRank { organisation_id },
            after,
            RANK_PAGE,
        )?;
        let done = rows.len() < RANK_PAGE;
        for (object, row) in rows {
            let Record::EphemeralRank(scope) = row else {
                return Err(StoreError::Corrupt.into());
            };
            if visit(scope)? {
                return Ok(true);
            }
            after = Some(object.id);
        }
        if done {
            return Ok(false);
        }
    }
}

fn priority_head(
    reader: &impl Reader,
    project: ProjectScope,
    priority: u8,
    after: Option<Uuid>,
) -> StorageResult<Option<Box<EphemeralRequest>>> {
    match reader
        .objects(
            Collection::EphemeralPriority { project, priority },
            after,
            1,
        )?
        .pop()
    {
        Some((_, Record::Resource(Resource::Ephemeral(value)))) => Ok(Some(value)),
        Some(_) => Err(StoreError::Corrupt),
        None => Ok(None),
    }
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
        .any(|scope| !admission_fits(scope, &value))
    {
        Some(ErrorCode::EphemeralQuota)
    } else {
        let mut available = Vec::new();
        for (node, ledger) in nodes(reader)? {
            let allowed = active_hold(reader, node.id, at)?
                .is_none_or(|hold| triggered_by(&hold.trigger, &value));
            if allowed {
                available.push((node, ledger));
            }
        }
        match place(PlacementSnapshot {
            request: &value.spec.placement(project),
            nodes: &placements(&available),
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
    // An admitted scope that keeps waiting work moves behind every peer with
    // the same work. Work saturates, so once peers saturate this rotation is
    // what keeps them taking turns; before that it only orders exact ties.
    let rotation = queue.sequence;
    if admit {
        queue.sequence = queue.sequence.checked_add(1).ok_or(StoreError::Corrupt)?;
    }
    let keys = EphemeralScope::for_project(value.project);
    for (i, (scope, key)) in scopes.into_iter().zip(keys).enumerate() {
        let mut usage = scope.usage;
        usage.waiting = usage
            .waiting
            .remove(value.spec.resources)
            .ok_or(StoreError::Corrupt)?;
        let mut service = scope.service;
        if let Some(key) = self::service(reader, key)?.and_then(|previous| rank_key(key, previous))
        {
            plan.put(key, Record::Pruned);
        }
        if admit {
            usage.held = usage.held.add(value.spec.resources);
            if i == 0 {
                queue.floor = queue.floor.max(service.work);
                service.floor = service.floor.max(project_work);
            }
            service.work = service.work.saturating_add(charge(value.spec.resources));
            service.turns = service.turns.wrapping_add(1);
        }
        if usage.waiting.count == 0 {
            service.active = None;
        } else if admit {
            service.active = Some(rotation);
        }
        if let Some(rank) = rank_key(key, service) {
            plan.put(rank, Record::EphemeralRank(key));
        }
        plan.put(
            RecordKey::EphemeralService(key),
            Record::EphemeralService(service),
        );
        plan.put(
            RecordKey::EphemeralUsage(key),
            Record::EphemeralUsage(usage),
        );
    }
    plan.put(RecordKey::EphemeralQueue, Record::EphemeralQueue(queue));
    index_shape(plan, reader, value, false)?;
    plan.put(waiting_key(value.sequence), Record::Pruned);
    plan.put(
        priority_key(value.project, value.spec.priority, value.sequence),
        Record::Pruned,
    );
    Ok(())
}

/// Held quota returned by one command. Each scope's usage row is read once
/// and written once by [`Self::write`], however many leases the command ends,
/// so fencing a node is linear in its leases: a command that ends L leases
/// across S scopes reads and writes S usage rows, not 2L.
#[derive(Default)]
pub(super) struct HeldReturn(BTreeMap<EphemeralScope, EphemeralUsage>);

impl HeldReturn {
    fn free(
        &mut self,
        plan: &mut Plan,
        reader: &impl Reader,
        value: &EphemeralRequest,
        lease_id: Uuid,
    ) -> Decision<()> {
        for scope in EphemeralScope::for_project(value.project) {
            let current = match self.0.entry(scope) {
                std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
                std::collections::btree_map::Entry::Vacant(entry) => {
                    entry.insert(usage(reader, scope)?)
                }
            };
            current.held = current
                .held
                .remove(value.spec.resources)
                .ok_or(StoreError::Corrupt)?;
        }
        plan.put(RecordKey::EphemeralAssignment(lease_id), Record::Pruned);
        Ok(())
    }

    pub(super) fn write(self, plan: &mut Plan) {
        for (scope, usage) in self.0 {
            plan.put(
                RecordKey::EphemeralUsage(scope),
                Record::EphemeralUsage(usage),
            );
        }
    }
}

/// The live request that holds `lease_id`. The assignment index names the
/// request by client ID, so the request found there must still carry this
/// lease: a later generation under the same ID never answers for it. The
/// entry is removed when the lease's capacity returns, so a mismatch is
/// corruption.
fn assigned(reader: &impl Reader, lease_id: Uuid) -> Decision<Option<EphemeralRequest>> {
    let object = match reader.get(&RecordKey::EphemeralAssignment(lease_id))? {
        None => return Ok(None),
        Some(Record::EphemeralObject(object)) => object,
        _ => return Err(StoreError::Corrupt.into()),
    };
    match object_resource(reader, object)? {
        Some(Resource::Ephemeral(value))
            if value.state != EphemeralState::Destroyed
                && value.lease.is_some_and(|lease| lease.id == lease_id) =>
        {
            Ok(Some(*value))
        }
        _ => Err(StoreError::Corrupt.into()),
    }
}

pub(super) fn fence_lease(
    plan: &mut Plan,
    returned: &mut HeldReturn,
    reader: &impl Reader,
    workload_id: Uuid,
    node: NodeActor,
) -> Decision<()> {
    let Some(mut value) = assigned(reader, workload_id)? else {
        return Ok(());
    };
    let lease = value.lease.as_mut().ok_or(StoreError::Corrupt)?;
    if lease.node != node {
        return Err(StoreError::Corrupt.into());
    }
    lease.fenced = true;
    lease.ended_as = Some(lease.ended_as.unwrap_or(EphemeralState::Expired));
    value.state = EphemeralState::Destroyed;
    returned.free(plan, reader, &value, workload_id)?;
    let outcome = plan.outcome.clone();
    put_request(plan, value)?;
    plan.outcome = outcome;
    Ok(())
}

fn policy_impact(
    reader: &impl Reader,
    scope: EphemeralScope,
    policy: &EphemeralPolicy,
) -> StorageResult<Applied> {
    let current = usage(reader, scope)?;
    let held = permanent::total_held(reader, scope, current.held)?;
    Ok(Applied::EphemeralPolicyChanged {
        waiting: if current.waiting.fits(policy.waiting) {
            0
        } else {
            current.waiting.count
        },
        held: if held.fits(policy.held) {
            0
        } else {
            held.count
        },
    })
}

pub(super) fn relative_queue_deadline(
    reader: &impl Reader,
    project: ProjectScope,
    request_id: Uuid,
    at: Timestamp,
    seconds: Option<u32>,
) -> Decision<Timestamp> {
    let existing = match object_resource(reader, request_object(project, request_id))? {
        Some(Resource::Ephemeral(value)) => Some(value),
        _ => None,
    };
    let anchor = existing.as_ref().map_or(at, |value| value.created_at);
    let duration = match (seconds, existing) {
        (Some(seconds), _) => u64::from(seconds),
        (None, Some(value)) => return Ok(value.spec.queue_deadline),
        (None, None) => self::policy(reader, EphemeralScope::Project { project })?
            .max_queue_seconds
            .into(),
    };
    if duration == 0 {
        return Err(ErrorCode::InvalidRequest.into());
    }
    Ok(issuer_deadline(anchor, duration).ok_or(ErrorCode::InvalidRequest)?)
}

pub(super) fn prepare(
    reader: &impl Reader,
    identity: Identity,
    command: &CommandV2,
) -> Decision<Plan> {
    let at = command.at;
    let mut plan = Plan::new(Applied::Empty);
    match &command.mutation {
        Mutation::SetEphemeralCeiling {
            organisation_id,
            policy,
        } => {
            ceiling(reader, *organisation_id)?;
            if !policy.valid() {
                return Err(ErrorCode::InvalidRequest.into());
            }
            let scope = EphemeralScope::Organisation {
                organisation_id: *organisation_id,
            };
            plan.outcome = policy_impact(reader, scope, policy)?;
            plan.put(
                RecordKey::EphemeralCeiling(*organisation_id),
                Record::EphemeralPolicy(policy.clone()),
            );
        }
        Mutation::SetEphemeralPolicy {
            scope,
            policy: replacement,
        } => {
            let policy = replacement;
            existing_scope(reader, *scope)?;
            if !policy.valid() {
                return Err(ErrorCode::InvalidRequest.into());
            }
            let parent = match *scope {
                EphemeralScope::Organisation { organisation_id } => {
                    ceiling(reader, organisation_id)?
                }
                EphemeralScope::Project { project } => self::policy(
                    reader,
                    EphemeralScope::Organisation {
                        organisation_id: project.organisation_id,
                    },
                )?,
            };
            if policy.narrowed(&parent) != *policy {
                return Err(ErrorCode::EphemeralPolicyDenied.into());
            }
            plan.outcome = policy_impact(reader, *scope, policy)?;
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
            let refusal = if scopes.iter().any(|scope| {
                !scope.policy.permits(spec)
                    || exceeds_queue_limit(spec.queue_deadline, at, &scope.policy)
            }) {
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
                charge_refusal(&mut plan, reader, *project, at)?;
                EphemeralState::Refused
            } else if at >= spec.queue_deadline {
                EphemeralState::DeadlinePassed
            } else {
                EphemeralState::Waiting
            };
            let value = EphemeralRequest {
                project: *project,
                id: *request_id,
                generation: next_generation(&mut plan, reader, *project)?,
                spec: spec.clone(),
                created_at: at,
                version: 0,
                state,
                refusal,
                lease: None,
                sequence: queue.sequence,
                submitted_turn: scopes[1].service.turns,
            };
            queue.sequence = queue.sequence.checked_add(1).ok_or(StoreError::Corrupt)?;
            if state == EphemeralState::Waiting {
                lease_key::register(&mut plan, object, identity, value.generation);
                index_shape(&mut plan, reader, &value, true)?;
                queue.waiting = queue.waiting.checked_add(1).ok_or(StoreError::Corrupt)?;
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
                        let mut service = scope.service;
                        service.active = Some(value.sequence);
                        if let Some(rank) = rank_key(key, service) {
                            plan.put(rank, Record::EphemeralRank(key));
                        }
                        plan.put(
                            RecordKey::EphemeralService(key),
                            Record::EphemeralService(service),
                        );
                    }
                }
            }
            plan.put(RecordKey::EphemeralQueue, Record::EphemeralQueue(queue));
            put_request(&mut plan, value)?;
        }
        Mutation::AdmitEphemeral { expected, lease_id } => {
            if choose(reader, at)? != Some(*expected) {
                return Err(ErrorCode::EphemeralAdmissionChanged.into());
            }
            let mut value = live(
                reader,
                expected.project,
                expected.request_id,
                expected.generation,
            )?;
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
                deadline: issuer_deadline(at, value.spec.duration_seconds.into())
                    .ok_or(ErrorCode::InvalidRequest)?,
                max_deadline: issuer_deadline(at, max_lifetime.into())
                    .ok_or(ErrorCode::InvalidRequest)?,
                notice_deadline: None,
                notice_from: None,
                notice_hold: None,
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
            generation,
        }
        | Mutation::ExpireEphemeral {
            project,
            request_id,
            generation,
        } => {
            let mut value = live(reader, *project, *request_id, *generation)?;
            let cancel = matches!(command.mutation, Mutation::CancelEphemeral { .. });
            let lapsed = at >= value.spec.queue_deadline;
            if value.state == EphemeralState::Waiting && (cancel || lapsed) {
                remove_waiting(&mut plan, reader, &value, queue(reader)?, false)?;
                withdraw_request_hold(&mut plan, reader, &value, at)?;
                // The deadline wins: a cancellation applied at or after the
                // queue deadline records the deadline, as the sweep would.
                value.state = if lapsed {
                    EphemeralState::DeadlinePassed
                } else {
                    EphemeralState::Cancelled
                };
            } else if !cancel && value.state.running() && lease_lapsed(&value, at)? {
                end(&mut value, EphemeralState::Expired)?;
            } else {
                return Err(ErrorCode::EphemeralTransition.into());
            }
            put_request(&mut plan, value)?;
        }
        Mutation::ReadyEphemeral {
            project,
            request_id,
            generation,
            ..
        } => {
            let mut value = live(reader, *project, *request_id, *generation)?;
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
            generation,
            deadline,
        } => {
            let mut value = live(reader, *project, *request_id, *generation)?;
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
            let scopes = load_scopes(reader, *project, queue(reader)?)?;
            if scopes.iter().any(|scope| {
                !scope.held_total.fits(scope.policy.held) || !scope.policy.permits(&value.spec)
            }) {
                return Err(ErrorCode::EphemeralPolicyDenied.into());
            }
            let max_lifetime = scopes
                .into_iter()
                .map(|scope| scope.policy.max_lifetime_seconds)
                .min()
                .expect("two scopes");
            if *deadline
                > lease.max_deadline.min(
                    issuer_deadline(lease.admitted_at, max_lifetime.into())
                        .unwrap_or(Timestamp::MAX),
                )
            {
                return Err(ErrorCode::EphemeralPolicyDenied.into());
            }
            lease.deadline = *deadline;
            put_request(&mut plan, value)?;
        }
        Mutation::ReleaseEphemeral {
            project,
            request_id,
            generation,
        } => {
            let mut value = live(reader, *project, *request_id, *generation)?;
            if !value.state.running() {
                return Err(ErrorCode::EphemeralTransition.into());
            }
            let ended = ending(&value, at, EphemeralState::Released)?;
            end(&mut value, ended)?;
            put_request(&mut plan, value)?;
        }
        Mutation::CancelEphemeralPreemption {
            node,
            workload_id,
            hold_id,
        } => {
            mutation::current_node(reader, *node)?;
            let reference = HoldRef {
                node: node.node_id,
                hold: *hold_id,
            };
            // A hold that has gone, whether withdrawn, consumed, swept or
            // past its expiry awaiting the sweep, leaves nothing to cancel;
            // the sweep restores an expired hold's notices. A later hold on
            // the node, even for the same workload, has another ID and is
            // left alone.
            if let Some(hold) = resolve_hold(reader, reference, at)? {
                if !matches!(hold.trigger, EphemeralPreemption::Failover { workload_id: pending, .. } if pending == *workload_id)
                {
                    return Err(ErrorCode::NotFound.into());
                }
                withdraw_hold(&mut plan, reader, node.node_id, hold)?;
            }
            plan.outcome = Applied::Empty;
        }
        Mutation::FinishEphemeralPreemption {
            project,
            request_id,
            generation,
            lease_id,
            hold_id,
        } => {
            let mut value = live(reader, *project, *request_id, *generation)?;
            // The notice must be the one this hold issued: a lease that was
            // restored and noticed again by a later hold keeps its ID and
            // generation, so only the hold ID tells the notices apart.
            let Some(lease) = value.lease.filter(|lease| {
                value.state == EphemeralState::PreemptionNotice
                    && lease.id == *lease_id
                    && lease.notice_hold == Some(*hold_id)
                    && lease.notice_deadline.is_some_and(|deadline| at >= deadline)
            }) else {
                return Err(ErrorCode::EphemeralTransition.into());
            };
            // The hold must still be in force. Once its expiry passes, the
            // sweep restores the notice even if it has not reached the hold
            // yet, so a delayed finish must not end the lease first.
            let reference = HoldRef {
                node: lease.node.node_id,
                hold: *hold_id,
            };
            if resolve_hold(reader, reference, at)?.is_none() {
                return Err(ErrorCode::EphemeralTransition.into());
            }
            let ended = ending(&value, at, EphemeralState::Preempted)?;
            end(&mut value, ended)?;
            put_request(&mut plan, value)?;
        }
        Mutation::DestroyEphemeral {
            project,
            request_id,
            generation,
            lease_id,
        }
        | Mutation::FailEphemeral {
            project,
            request_id,
            generation,
            lease_id,
        } => {
            let mut value = live(reader, *project, *request_id, *generation)?;
            if matches!(command.mutation, Mutation::FailEphemeral { .. }) && value.state.running() {
                let ended = ending(&value, at, EphemeralState::Failed)?;
                end(&mut value, ended)?;
            } else if !matches!(
                value.state,
                EphemeralState::Released | EphemeralState::Expired | EphemeralState::Preempted
            ) {
                return Err(ErrorCode::EphemeralTransition.into());
            }
            let lease = value.lease.ok_or(StoreError::Corrupt)?;
            plan = mutation::ephemeral_unassign(reader, lease.node, *lease_id, at)?;
            let mut returned = HeldReturn::default();
            returned.free(&mut plan, reader, &value, *lease_id)?;
            returned.write(&mut plan);
            value.state = EphemeralState::Destroyed;
            put_request(&mut plan, value)?;
        }
        Mutation::NoticeEphemeralPreemption { trigger } => {
            let (node, selected) = match victims(reader, at, trigger)? {
                Selection::None => return Ok(Plan::new(Applied::EphemeralHold(None))),
                // A retry under a new operation ID finds the hold the first
                // attempt took and returns it, so control learns its ID.
                Selection::Held(node, hold) => {
                    let notices = current_notices(reader, &hold)?;
                    return Ok(Plan::new(grant(node, &hold, notices)));
                }
                Selection::Take(node, selected) => (node, selected),
            };
            let mut leases = Vec::new();
            let taken = {
                let mut expires_at =
                    issuer_deadline(at, HOLD_SECONDS).ok_or(ErrorCode::InvalidRequest)?;
                if let EphemeralPreemption::HigherPriority {
                    project,
                    request_id,
                    generation,
                } = trigger
                {
                    expires_at = expires_at.min(
                        live(reader, *project, *request_id, *generation)?
                            .spec
                            .queue_deadline,
                    );
                }
                let mut queue = queue(reader)?;
                let position = (u128::from(expires_at) << 64) | u128::from(queue.sequence);
                queue.sequence = queue.sequence.checked_add(1).ok_or(StoreError::Corrupt)?;
                plan.put(RecordKey::EphemeralQueue, Record::EphemeralQueue(queue));
                let hold = Hold {
                    trigger: trigger.clone(),
                    expires_at,
                    deadline_key: obj(Collection::EphemeralHoldDeadline, Uuid::from_u128(position)),
                    victims: selected
                        .iter()
                        .map(|value| {
                            Ok(Victim {
                                object: request_object(value.project, value.id),
                                generation: value.generation,
                                lease_id: value.lease.ok_or(StoreError::Corrupt)?.id,
                            })
                        })
                        .collect::<StorageResult<_>>()?,
                };
                let reference = Record::EphemeralHoldRef(HoldRef::of(node, &hold));
                // An expired hold for the same trigger can still be recorded
                // on another node, awaiting the sweep. The trigger index now
                // names this hold, and clearing the old one leaves it alone.
                if let EphemeralPreemption::HigherPriority {
                    project,
                    request_id,
                    ..
                } = trigger
                {
                    plan.put(
                        RecordKey::EphemeralTrigger(request_object(*project, *request_id)),
                        reference.clone(),
                    );
                }
                plan.put(
                    RecordKey::Subject(Subject::Object(hold.deadline_key)),
                    reference,
                );
                plan.put(
                    RecordKey::EphemeralHold(node),
                    Record::EphemeralHold(hold.clone()),
                );
                hold
            };
            for mut value in selected {
                let lease = value.lease.as_mut().ok_or(StoreError::Corrupt)?;
                lease.notice_from = Some(value.state);
                value.state = EphemeralState::PreemptionNotice;
                let deadline = issuer_deadline(at, PREEMPTION_NOTICE_SECONDS)
                    .unwrap_or(Timestamp::MAX)
                    .min(lease.deadline);
                lease.notice_deadline = Some(deadline);
                lease.notice_hold = Some(taken.id());
                leases.push(EphemeralNotice {
                    project: value.project,
                    request_id: value.id,
                    generation: value.generation,
                    lease_id: lease.id,
                    node: lease.node,
                    hold_id: taken.id(),
                    deadline,
                });
                put_request(&mut plan, value)?;
            }
            plan.outcome = grant(node, &taken, leases);
        }
        _ => return Err(StoreError::Corrupt.into()),
    }
    Ok(plan)
}

fn charge_refusal(
    plan: &mut Plan,
    reader: &impl Reader,
    project: ProjectScope,
    at: Timestamp,
) -> Decision<()> {
    let key = RecordKey::EphemeralRefusals(project);
    let minute = at / 60;
    let count = match reader.get(&key)? {
        None => 0,
        Some(Record::EphemeralRefusals {
            minute: previous,
            count,
        }) if previous == minute => count,
        Some(Record::EphemeralRefusals { .. }) => 0,
        _ => return Err(StoreError::Corrupt.into()),
    };
    if count >= REFUSALS_PER_MINUTE {
        return Err(ErrorCode::RateLimited.into());
    }
    plan.put(
        key,
        Record::EphemeralRefusals {
            minute,
            count: count + 1,
        },
    );
    Ok(())
}

/// Whether the lease deadline has passed at `at`, the committed clock at
/// apply. Every deadline is inclusive: at the deadline itself it has passed.
fn lease_lapsed(value: &EphemeralRequest, at: Timestamp) -> Decision<bool> {
    Ok(at >= value.lease.ok_or(StoreError::Corrupt)?.deadline)
}

/// The one rule for a running lease that ends at its deadline boundary: the
/// deadline wins. Release, preemption and a host's failure report applied at
/// or after the lease deadline record `expired`, as expiry itself would, so
/// the terminal reason does not depend on which command commits first.
fn ending(
    value: &EphemeralRequest,
    at: Timestamp,
    requested: EphemeralState,
) -> Decision<EphemeralState> {
    Ok(if lease_lapsed(value, at)? {
        EphemeralState::Expired
    } else {
        requested
    })
}

fn end(value: &mut EphemeralRequest, state: EphemeralState) -> Decision<()> {
    value.lease.as_mut().ok_or(StoreError::Corrupt)?.ended_as = Some(state);
    value.state = state;
    Ok(())
}

fn permits_priority_preemption(priority: Option<(Uuid, u8)>, victim: &EphemeralRequest) -> bool {
    priority.is_none_or(|(organisation, base)| {
        victim.project.organisation_id == organisation && victim.spec.priority < base
    })
}

/// What a preemption command finds for its trigger.
enum Selection {
    /// The trigger fits without a hold, or no node can be freed for it.
    None,
    /// The trigger already holds this node.
    Held(Uuid, Box<Hold>),
    /// Hold this node and notify these leases.
    Take(Uuid, Vec<EphemeralRequest>),
}

fn victims(
    reader: &impl Reader,
    at: Timestamp,
    trigger: &EphemeralPreemption,
) -> Decision<Selection> {
    let (placement, priority, target) = match trigger {
        EphemeralPreemption::HigherPriority {
            project,
            request_id,
            generation,
        } => {
            let value = live(reader, *project, *request_id, *generation)?;
            if value.state != EphemeralState::Waiting
                || at >= value.spec.queue_deadline
                || !organisation(reader, project.organisation_id)?
                    .is_some_and(|org| org.state == OrganisationState::Active)
                || load_scopes(reader, *project, queue(reader)?)?
                    .iter()
                    .any(|scope| !admission_fits(scope, &value))
            {
                return Err(ErrorCode::EphemeralTransition.into());
            }
            (
                value.spec.placement(*project),
                Some((project.organisation_id, value.spec.priority)),
                None,
            )
        }
        EphemeralPreemption::Failover {
            node,
            request,
            workload_id,
            expected_revision,
        } => {
            mutation::current_node(reader, *node)?;
            if reader
                .get(&RecordKey::AssignmentNode(*workload_id))?
                .is_some()
            {
                return Err(ErrorCode::AssignmentAlreadyReserved.into());
            }
            request.validate()?;
            if !request.failover || request.bucket != Bucket::Permanent {
                return Err(ErrorCode::InvalidRequest.into());
            }
            // Recover the hold this trigger already took before checking the
            // revision a new hold needs. Destroying one of its victims moves
            // the revision, and a caller that lost the first response must
            // still learn the hold ID it needs to withdraw it.
            if let Some(hold) = active_hold(reader, node.node_id, at)?
                .filter(|hold| same_trigger(&hold.trigger, trigger))
            {
                return Ok(Selection::Held(node.node_id, Box::new(hold)));
            }
            mutation::expect_version(
                mutation::node_ledger(reader, node.node_id)?.revision,
                Some(*expected_revision),
            )?;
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
    // Nodes without a hold in force, and whether a new hold may be written
    // there. A hold past its expiry no longer reserves its node, so the
    // trigger may fit there without a hold, but its row stays until the
    // sweep restores its notices, so no new hold may overwrite it.
    let mut available = Vec::new();
    for (node, ledger) in nodes(reader)? {
        let holdable = match stored_hold(reader, node.id)? {
            None => true,
            Some(hold) if at < hold.expires_at => {
                if same_trigger(&hold.trigger, trigger) {
                    return Ok(Selection::Held(node.id, Box::new(hold)));
                }
                continue;
            }
            Some(_) => false,
        };
        available.push((node, ledger, holdable));
    }
    let nodes = available;
    if nodes
        .iter()
        .filter(|(node, _, _)| target.is_none_or(|id| id == node.id))
        .any(|(node, ledger, _)| fits(node, ledger))
    {
        return Ok(Selection::None);
    }
    let mut best: Option<(Uuid, Vec<EphemeralRequest>)> = None;
    let mut trials = 0;
    for (node, mut ledger, _) in nodes
        .into_iter()
        .filter(|(node, _, holdable)| *holdable && target.is_none_or(|id| id == node.id))
    {
        let mut candidates = Vec::new();
        let assignments = ledger.reservations.keys().copied().collect::<Vec<_>>();
        for id in assignments {
            let Some(value) = assigned(reader, id)? else {
                continue;
            };
            let lease = value.lease.ok_or(StoreError::Corrupt)?;
            if lease.deadline <= at
                || matches!(
                    value.state,
                    EphemeralState::PreemptionNotice
                        | EphemeralState::Preempted
                        | EphemeralState::Released
                        | EphemeralState::Expired
                )
            {
                ledger.reservations.remove(&id);
            } else if value.state.running()
                && lease.deadline > at
                && value.spec.preemptible
                && permits_priority_preemption(priority, &value)
            {
                candidates.push((value.spec.priority, id, value));
            }
        }
        if fits(&node, &ledger) {
            return Ok(Selection::Take(node.id, Vec::new()));
        }
        // Placement is monotone as reservations are removed. Check whether
        // any subset can fit before enumerating subsets of this node.
        let mut empty = ledger.clone();
        for (_, id, _) in &candidates {
            empty.reservations.remove(id);
        }
        if !fits(&node, &empty) {
            continue;
        }
        let max_count = best
            .as_ref()
            .map_or(candidates.len(), |(_, set)| set.len().min(candidates.len()));
        for count in 1..=max_count {
            let mut indices = (0..count).collect::<Vec<_>>();
            let mut found = false;
            loop {
                trials += 1;
                // Exact subset selection is combinatorial. Refuse the whole
                // command if we cannot establish the minimum within budget.
                if trials > 16_384 {
                    return Err(ErrorCode::Unavailable.into());
                }
                let mut trial = ledger.clone();
                for &index in &indices {
                    trial.reservations.remove(&candidates[index].1);
                }
                if fits(&node, &trial) {
                    let mut set = indices
                        .iter()
                        .map(|&index| candidates[index].2.clone())
                        .collect::<Vec<_>>();
                    set.sort_unstable_by_key(|value| {
                        (
                            value.spec.priority,
                            value.lease.expect("candidate lease").id,
                        )
                    });
                    if best.as_ref().is_none_or(|(old_node, old)| {
                        victim_rank(node.id, &set) < victim_rank(*old_node, old)
                    }) {
                        best = Some((node.id, set));
                    }
                    found = true;
                }
                let Some(i) = (0..count)
                    .rev()
                    .find(|&i| indices[i] < candidates.len() - count + i)
                else {
                    break;
                };
                indices[i] += 1;
                for j in i + 1..count {
                    indices[j] = indices[j - 1] + 1;
                }
            }
            if found {
                break;
            }
        }
    }
    Ok(best.map_or(Selection::None, |(node, set)| Selection::Take(node, set)))
}

type VictimRank = (usize, [u64; 4], Vec<(u8, Uuid)>, Uuid);

fn victim_rank(node: Uuid, set: &[EphemeralRequest]) -> VictimRank {
    let resources = set.iter().fold(Resources::default(), |total, value| {
        total.add(value.spec.resources)
    });
    (
        set.len(),
        [
            resources.cpu_millicores,
            resources.memory_bytes,
            resources.disk_bytes,
            resources.gpu_memory_bytes,
        ],
        set.iter()
            .map(|value| {
                (
                    value.spec.priority,
                    value.lease.expect("candidate lease").id,
                )
            })
            .collect(),
        node,
    )
}

const HISTORY_COUNT: usize = 1_024;
const HISTORY_SECONDS: u64 = 86_400;
const SWEEP_BATCH: usize = 32;

fn history(
    tx: &impl Reader,
    project: ProjectScope,
) -> StorageResult<std::collections::VecDeque<(Uuid, Object)>> {
    match tx.get(&RecordKey::EphemeralHistory(project))? {
        None => Ok(Default::default()),
        Some(Record::EphemeralHistory(history)) => Ok(history),
        _ => Err(StoreError::Corrupt),
    }
}

fn terminal_key(position: Uuid) -> RecordKey {
    RecordKey::Subject(Subject::Object(obj(
        Collection::EphemeralTerminal,
        position,
    )))
}

/// The sequence a history position records. Sequences are never reused, so
/// it names one generation of a request.
fn position_sequence(position: Uuid) -> u64 {
    position.as_u128() as u64
}

/// Forgets the terminal request a history entry names. The entry names the
/// request by client ID, so the record is removed only while it is still the
/// generation the entry recorded.
fn forget(tx: &mut impl Transaction, position: Uuid, object: Object) -> StorageResult<()> {
    if matches!(object_resource(tx, object)?,
        Some(Resource::Ephemeral(value)) if value.sequence == position_sequence(position))
    {
        tx.put(RecordKey::Subject(Subject::Object(object)), Record::Pruned)?;
    }
    tx.put(terminal_key(position), Record::Pruned)
}

pub(super) fn record_terminal(
    tx: &mut impl Transaction,
    subject: Subject,
    change: &Change,
    at: Timestamp,
) -> StorageResult<()> {
    let (
        Subject::Object(object),
        Change::Upsert {
            resource: Resource::Ephemeral(value),
        },
    ) = (subject, change)
    else {
        return Ok(());
    };
    if !matches!(
        value.state,
        EphemeralState::Refused
            | EphemeralState::Cancelled
            | EphemeralState::DeadlinePassed
            | EphemeralState::Destroyed
    ) {
        return Ok(());
    }
    // Use the same UUID as the ordered index. Its string encoding survives
    // snapshot decoding through Serde's internally tagged row envelope.
    let position = Uuid::from_u128((u128::from(at) << 64) | u128::from(value.sequence));
    let mut history = history(tx, value.project)?;
    let index = history.partition_point(|(old, _)| *old < position);
    history.insert(index, (position, object));
    if history.len() > HISTORY_COUNT {
        let (old, object) = history.pop_front().ok_or(StoreError::Corrupt)?;
        forget(tx, old, object)?;
    }
    if !history.iter().any(|(entry, _)| *entry == position) {
        return Ok(());
    }
    tx.put(
        RecordKey::EphemeralHistory(value.project),
        Record::EphemeralHistory(history),
    )?;
    tx.put(terminal_key(position), Record::EphemeralObject(object))
}

pub(super) fn maintain(tx: &mut impl Transaction, at: Timestamp) -> StorageResult<()> {
    for (entry, row) in tx.objects(Collection::EphemeralHoldDeadline, None, SWEEP_BATCH)? {
        if at < (entry.id.as_u128() >> 64) as u64 {
            break;
        }
        let Record::EphemeralHoldRef(reference) = row else {
            return Err(StoreError::Corrupt);
        };
        // The deadline row and its hold are written and cleared together.
        let Some(hold) =
            resolve_stored_hold(tx, reference)?.filter(|hold| hold.deadline_key == entry)
        else {
            return Err(StoreError::Corrupt);
        };
        let mut plan = Plan::new(Applied::Empty);
        withdraw_hold(&mut plan, tx, reference.node, hold).map_err(projection_failure)?;
        commit_maintenance(tx, plan, at)?;
    }
    for (entry, row) in tx.objects(Collection::EphemeralTerminal, None, SWEEP_BATCH)? {
        let position = entry.id;
        if issuer_deadline((position.as_u128() >> 64) as u64, HISTORY_SECONDS)
            .is_none_or(|deadline| at < deadline)
        {
            break;
        }
        let Record::EphemeralObject(object) = row else {
            return Err(StoreError::Corrupt);
        };
        let Collection::Ephemeral { project } = object.collection else {
            return Err(StoreError::Corrupt);
        };
        let mut history = history(tx, project)?;
        if history.pop_front() != Some((position, object)) {
            return Err(StoreError::Corrupt);
        }
        forget(tx, position, object)?;
        let key = RecordKey::EphemeralHistory(project);
        tx.put(
            key,
            if history.is_empty() {
                Record::Pruned
            } else {
                Record::EphemeralHistory(history)
            },
        )?;
    }

    let mut state = queue(tx)?;
    if state.waiting == 0 {
        return Ok(());
    }
    let batch = tx.objects(Collection::EphemeralWaiting, state.sweep_after, SWEEP_BATCH)?;
    let mut after = None;
    for (object, row) in batch {
        after = Some(object.id);
        let Record::Resource(Resource::Ephemeral(row)) = row else {
            return Err(StoreError::Corrupt);
        };
        // The sweep acts on the stored request, and only while it is the
        // waiting generation this row was written for.
        let mut value = match object_resource(tx, request_object(row.project, row.id))? {
            Some(Resource::Ephemeral(value))
                if value.generation == row.generation
                    && value.sequence == row.sequence
                    && value.state == EphemeralState::Waiting =>
            {
                value
            }
            _ => return Err(StoreError::Corrupt),
        };
        let declined = if at >= value.spec.queue_deadline {
            Some((EphemeralState::DeadlinePassed, None))
        } else {
            let scopes = load_scopes(tx, value.project, state).map_err(projection_failure)?;
            if scopes.iter().any(|scope| {
                !scope.usage.waiting.fits(scope.policy.waiting)
                    || !scope.policy.permits(&value.spec)
                    || exceeds_queue_limit(
                        value.spec.queue_deadline,
                        value.created_at,
                        &scope.policy,
                    )
                    || !EphemeralCapacity::default()
                        .add(value.spec.resources)
                        .fits(scope.policy.held)
            }) {
                Some((
                    EphemeralState::Refused,
                    Some(ErrorCode::EphemeralPolicyDenied),
                ))
            } else if !ever_fits(tx, &value.spec.placement(value.project))
                .map_err(projection_failure)?
            {
                Some((
                    EphemeralState::Refused,
                    Some(ErrorCode::EphemeralUnsatisfiable),
                ))
            } else {
                None
            }
        };
        if let Some((new_state, refusal)) = declined {
            let mut plan = Plan::new(Applied::Empty);
            remove_waiting(&mut plan, tx, &value, queue(tx)?, false).map_err(projection_failure)?;
            withdraw_request_hold(&mut plan, tx, &value, at).map_err(projection_failure)?;
            value.state = new_state;
            value.refusal = refusal;
            put_request(&mut plan, *value).map_err(projection_failure)?;
            commit_maintenance(tx, plan, at)?;
        } else {
            // Backfill waiting rows from before the fit index existed, using
            // the same bounded sweep and primary FIFO order as expiry.
            let indexed = if let Some(shape) = shape_id(tx, &fit_key(&value)?)? {
                let group = Collection::EphemeralShapeQueue {
                    project: value.project,
                    shape,
                };
                tx.get(&shape_key(group, Uuid::from_u128(value.sequence.into())))?
                    .is_some()
            } else {
                false
            };
            if !indexed {
                let mut plan = Plan::new(Applied::Empty);
                index_shape(&mut plan, tx, &value, true).map_err(projection_failure)?;
                commit_maintenance(tx, plan, at)?;
            }
        }
    }
    state = queue(tx)?;
    state.sweep_after = after;
    tx.put(RecordKey::EphemeralQueue, Record::EphemeralQueue(state))
}

fn withdraw_request_hold(
    plan: &mut Plan,
    reader: &impl Reader,
    value: &EphemeralRequest,
    at: Timestamp,
) -> Decision<()> {
    let key = RecordKey::EphemeralTrigger(request_object(value.project, value.id));
    let reference = match reader.get(&key)? {
        None => return Ok(()),
        Some(Record::EphemeralHoldRef(reference)) => reference,
        _ => return Err(StoreError::Corrupt.into()),
    };
    match resolve_hold(reader, reference, at)? {
        // Clearing the hold also removes this index entry.
        Some(hold) if triggered_by(&hold.trigger, value) => {
            withdraw_hold(plan, reader, reference.node, hold)
        }
        // The entry names a hold that has gone, one past its expiry that the
        // sweep will clear and whose notices it will restore, or one an
        // earlier generation took. It must not act on this request; drop the
        // entry alone.
        _ => {
            plan.put(key, Record::Pruned);
            Ok(())
        }
    }
}

fn commit_maintenance(tx: &mut impl Transaction, plan: Plan, at: Timestamp) -> StorageResult<()> {
    for (key, value) in plan.writes {
        tx.put(key, value)?;
    }
    for (subject, change) in plan.events {
        record_terminal(tx, subject, &change, at)?;
        tx.append_change(subject, change)?;
    }
    Ok(())
}

pub(super) fn drop_project(
    plan: &mut Plan,
    reader: &impl Reader,
    project: ProjectScope,
) -> StorageResult<()> {
    for (position, object) in history(reader, project)? {
        // As in `forget`, the entry names the request by client ID, so it
        // removes the record only while it is the generation the entry
        // recorded.
        if matches!(object_resource(reader, object)?,
            Some(Resource::Ephemeral(value)) if value.sequence == position_sequence(position))
        {
            plan.put(RecordKey::Subject(Subject::Object(object)), Record::Pruned);
        }
        plan.put(terminal_key(position), Record::Pruned);
    }
    let scope = EphemeralScope::Project { project };
    for key in [
        RecordKey::EphemeralHistory(project),
        RecordKey::EphemeralRefusals(project),
        RecordKey::EphemeralUsage(scope),
        RecordKey::EphemeralPolicy(scope),
        RecordKey::EphemeralService(scope),
    ] {
        plan.put(key, Record::Pruned);
    }
    Ok(())
}

/// Checks every index and back-reference in the ephemeral state against the
/// records it names, in both directions. Domain tests, and the in-memory
/// store in test and fixture builds, run it after every applied command and
/// fixture clock step. Each reference
/// that names a request, hold or lease by an identifier that can be reused
/// must resolve to the same generation, lease or hold it was written for.
#[cfg(any(test, feature = "testing"))]
pub(super) fn check_invariants(tx: &crate::store::MemoryTransaction) -> Result<(), String> {
    use std::collections::BTreeSet;
    let fail = |what: String| Err::<(), String>(what);
    let at = maintenance::clock(tx).map_err(|e| format!("{e:?}"))?.at;
    lease_key::check_invariants(tx)?;
    let get = |key: &RecordKey| tx.get(key).map_err(|e| format!("{e:?}"));
    let stored = |object: Object| -> Result<Option<EphemeralRequest>, String> {
        match object_resource(tx, object).map_err(|e| format!("{e:?}"))? {
            Some(Resource::Ephemeral(value)) => Ok(Some(*value)),
            Some(other) => Err(format!("{object:?} holds {other:?}")),
            None => Ok(None),
        }
    };
    let mut requests = Vec::new();
    let mut holds = Vec::new();
    let mut triggers = Vec::new();
    let mut deadlines = Vec::new();
    let mut assignments = Vec::new();
    let mut waiting_rows = BTreeSet::new();
    let mut members = Vec::new();
    let mut histories = Vec::new();
    let mut terminals = Vec::new();
    let mut priorities = Vec::new();
    let mut ranks = Vec::new();
    let mut usages = BTreeMap::new();
    for (key, row) in tx.rows() {
        match (key, row) {
            (RecordKey::Subject(Subject::Object(object)), row) => match object.collection {
                Collection::Ephemeral { .. } => {
                    if let Record::Resource(Resource::Ephemeral(value)) = row {
                        requests.push((*object, (**value).clone()));
                    }
                }
                Collection::EphemeralHoldDeadline => deadlines.push((*object, row.clone())),
                Collection::EphemeralWaiting => {
                    let Record::Resource(Resource::Ephemeral(copy)) = row else {
                        return fail(format!("waiting row {object:?} holds {row:?}"));
                    };
                    let current = stored(request_object(copy.project, copy.id))?;
                    if current.as_ref() != Some(&**copy)
                        || copy.sequence != object.id.as_u128() as u64
                    {
                        return fail(format!("waiting row {object:?} is not its request"));
                    }
                    let priority = priority_key(copy.project, copy.spec.priority, copy.sequence);
                    if get(&priority)? != Some(row.clone()) {
                        return fail(format!(
                            "waiting row {object:?} has no matching priority row"
                        ));
                    }
                    waiting_rows.insert(copy.sequence);
                }
                Collection::EphemeralShapeQueue { .. } => members.push((*object, row.clone())),
                Collection::EphemeralTerminal => terminals.push((*object, row.clone())),
                Collection::EphemeralPriority { .. } => priorities.push((*object, row.clone())),
                Collection::EphemeralRank { .. } => ranks.push((key.clone(), *object, row.clone())),
                _ => {}
            },
            (RecordKey::EphemeralHold(node), Record::EphemeralHold(hold)) => {
                holds.push((*node, hold.clone()));
            }
            (RecordKey::EphemeralHold(_), row) => return fail(format!("hold row {row:?}")),
            (RecordKey::EphemeralTrigger(object), row) => triggers.push((*object, row.clone())),
            (RecordKey::EphemeralAssignment(lease_id), row) => {
                assignments.push((*lease_id, row.clone()));
            }
            (RecordKey::EphemeralHistory(project), Record::EphemeralHistory(entries)) => {
                histories.push((*project, entries.clone()));
            }
            (RecordKey::EphemeralUsage(scope), Record::EphemeralUsage(usage)) => {
                usages.insert(*scope, u64::from(usage.waiting.count));
            }
            _ => {}
        }
    }

    // Holds and the two indexes that name them.
    let mut noticed_by = BTreeMap::<(Object, u64, Uuid, Uuid), usize>::new();
    for (node, hold) in &holds {
        let reference = Record::EphemeralHoldRef(HoldRef::of(*node, hold));
        if hold.deadline_key.collection != Collection::EphemeralHoldDeadline
            || get(&RecordKey::Subject(Subject::Object(hold.deadline_key)))? != Some(reference)
            || (hold.id().as_u128() >> 64) as u64 != hold.expires_at
        {
            return fail(format!("hold on {node} has no matching deadline row"));
        }
        let mut seen = BTreeSet::new();
        for victim in &hold.victims {
            if !seen.insert(victim.object) {
                return fail(format!("hold on {node} names {:?} twice", victim.object));
            }
            if noticed(tx, hold.id(), victim)
                .map_err(|e| format!("{e:?}"))?
                .is_some()
            {
                *noticed_by
                    .entry((victim.object, victim.generation, victim.lease_id, hold.id()))
                    .or_default() += 1;
            }
            // Only withdrawing the hold returns a victim to work, and that
            // removes the hold in the same command.
            if stored(victim.object)?.is_some_and(|value| {
                value.generation == victim.generation
                    && value.lease.is_some_and(|lease| lease.id == victim.lease_id)
                    && matches!(
                        value.state,
                        EphemeralState::Admitted | EphemeralState::Ready
                    )
            }) {
                return fail(format!(
                    "hold on {node} still names restored {:?}",
                    victim.object
                ));
            }
        }
        if let EphemeralPreemption::HigherPriority {
            project,
            request_id,
            generation,
        } = hold.trigger
        {
            // A hold still in force reserves its node for one waiting
            // generation, and the trigger index names it.
            if at < hold.expires_at {
                let object = request_object(project, request_id);
                if !stored(object)?.is_some_and(|value| {
                    value.generation == generation && value.state == EphemeralState::Waiting
                }) {
                    return fail(format!("live hold on {node} outlived its waiting trigger"));
                }
                if get(&RecordKey::EphemeralTrigger(object))?
                    != Some(Record::EphemeralHoldRef(HoldRef::of(*node, hold)))
                {
                    return fail(format!(
                        "live hold on {node} is missing from the trigger index"
                    ));
                }
            }
        }
    }
    for (row, record) in &deadlines {
        let Record::EphemeralHoldRef(reference) = record else {
            return fail(format!("deadline row {row:?} holds {record:?}"));
        };
        let hold = resolve_stored_hold(tx, *reference).map_err(|e| format!("{e:?}"))?;
        if reference.hold != row.id || hold.is_none() {
            return fail(format!("deadline row {row:?} names no recorded hold"));
        }
    }
    for (object, record) in &triggers {
        let Record::EphemeralHoldRef(reference) = record else {
            return fail(format!("trigger row {object:?} holds {record:?}"));
        };
        let hold = resolve_stored_hold(tx, *reference).map_err(|e| format!("{e:?}"))?;
        if !hold.is_some_and(|hold| {
            matches!(hold.trigger,
            EphemeralPreemption::HigherPriority { project, request_id, .. }
                if request_object(project, request_id) == *object)
        }) {
            return fail(format!("trigger row {object:?} names another or no hold"));
        }
    }

    // Requests against the notice, assignment and waiting indexes.
    let mut waiting = 0;
    let mut waiting_in = BTreeMap::<EphemeralScope, u64>::new();
    for (object, value) in &requests {
        let lease = value.lease;
        if value.state == EphemeralState::PreemptionNotice {
            let lease = lease.ok_or("notice without a lease")?;
            // The notice names the hold that issued it, that hold is the one
            // recorded on the lease's node, and it lists this lease.
            let Some(hold) = lease.notice_hold else {
                return fail(format!("{object:?} is under notice from no hold"));
            };
            let reference = HoldRef {
                node: lease.node.node_id,
                hold,
            };
            if resolve_stored_hold(tx, reference)
                .map_err(|e| format!("{e:?}"))?
                .is_none()
                || noticed_by.get(&(*object, value.generation, lease.id, hold)) != Some(&1)
                || lease.notice_from.is_none()
                || lease.notice_deadline.is_none()
            {
                return fail(format!(
                    "{object:?} is under notice without exactly one current hold"
                ));
            }
        }
        if matches!(
            value.state,
            EphemeralState::Admitted | EphemeralState::Ready
        ) && lease.is_some_and(|lease| {
            lease.notice_hold.is_some()
                || lease.notice_deadline.is_some()
                || lease.notice_from.is_some()
        }) {
            return fail(format!("{object:?} is running with a leftover notice"));
        }
        if let Some(lease) = lease.filter(|_| value.state != EphemeralState::Destroyed) {
            if get(&RecordKey::EphemeralAssignment(lease.id))?
                != Some(Record::EphemeralObject(*object))
            {
                return fail(format!(
                    "{object:?} holds lease {} without its index",
                    lease.id
                ));
            }
        }
        if value.state == EphemeralState::Waiting {
            waiting += 1;
            for scope in EphemeralScope::for_project(value.project) {
                *waiting_in.entry(scope).or_default() += 1;
            }
            if !waiting_rows.contains(&value.sequence) {
                return fail(format!("{object:?} waits without its waiting row"));
            }
        }
    }
    if waiting != waiting_rows.len()
        || queue(tx).map_err(|e| format!("{e:?}"))?.waiting != waiting as u64
    {
        return fail(format!(
            "{waiting} waiting requests, {} rows",
            waiting_rows.len()
        ));
    }
    for (lease_id, record) in &assignments {
        let Record::EphemeralObject(object) = record else {
            return fail(format!("assignment {lease_id} holds {record:?}"));
        };
        if !stored(*object)?.is_some_and(|value| {
            value.state != EphemeralState::Destroyed
                && value.lease.is_some_and(|lease| lease.id == *lease_id)
        }) {
            return fail(format!("assignment {lease_id} names another lease"));
        }
    }
    for (row, record) in &members {
        let Record::Resource(Resource::Ephemeral(copy)) = record else {
            return fail(format!("fit member {row:?} holds {record:?}"));
        };
        if !stored(request_object(copy.project, copy.id))?.is_some_and(|value| {
            value.generation == copy.generation
                && value.sequence == copy.sequence
                && value.state == EphemeralState::Waiting
        }) {
            return fail(format!("fit member {row:?} is not a waiting request"));
        }
    }
    // Each priority row is the copy of a live waiting request, in the
    // generation and sequence it was written for, filed under its own
    // project and priority. With the waiting-row check above this makes the
    // two indexes the same set.
    for (row, record) in &priorities {
        let Collection::EphemeralPriority { project, priority } = row.collection else {
            return fail(format!("priority row {row:?} in another collection"));
        };
        let Record::Resource(Resource::Ephemeral(copy)) = record else {
            return fail(format!("priority row {row:?} holds {record:?}"));
        };
        if copy.project != project
            || copy.spec.priority != priority
            || copy.sequence != row.id.as_u128() as u64
            || !waiting_rows.contains(&copy.sequence)
            || stored(request_object(copy.project, copy.id))?.as_ref() != Some(&**copy)
            || copy.state != EphemeralState::Waiting
        {
            return fail(format!(
                "priority row {row:?} is not a live waiting request"
            ));
        }
    }
    if priorities.len() != waiting_rows.len() {
        return fail(format!(
            "{} priority rows, {} waiting rows",
            priorities.len(),
            waiting_rows.len()
        ));
    }
    // A scope is ranked exactly while it has waiting requests, under the key
    // its service record gives, and its waiting usage counts those requests.
    let mut ranked = BTreeSet::new();
    for (key, row, record) in &ranks {
        let Record::EphemeralRank(scope) = record else {
            return fail(format!("rank row {row:?} holds {record:?}"));
        };
        let service = service(tx, *scope).map_err(|e| format!("{e:?}"))?;
        if service
            .and_then(|service| rank_key(*scope, service))
            .as_ref()
            != Some(key)
            || waiting_in.get(scope).copied().unwrap_or(0) == 0
            || !ranked.insert(*scope)
        {
            return fail(format!("rank row {row:?} names {scope:?} out of turn"));
        }
    }
    for (scope, count) in &waiting_in {
        if !ranked.contains(scope) || usages.get(scope) != Some(count) {
            return fail(format!(
                "{scope:?} has {count} waiting requests without its rank or usage"
            ));
        }
    }
    for (scope, count) in &usages {
        if *count != waiting_in.get(scope).copied().unwrap_or(0) {
            return fail(format!(
                "{scope:?} charges {count} waiting requests that do not wait"
            ));
        }
    }

    // Terminal history and its ordered index.
    let mut recorded = BTreeSet::new();
    for (project, entries) in &histories {
        for (position, object) in entries {
            if object.collection != (Collection::Ephemeral { project: *project })
                || get(&terminal_key(*position))? != Some(Record::EphemeralObject(*object))
                || !stored(*object)?
                    .is_some_and(|value| value.sequence == position_sequence(*position))
            {
                return fail(format!(
                    "history entry {position} does not name its request"
                ));
            }
            recorded.insert(*position);
        }
    }
    for (row, _) in &terminals {
        if !recorded.contains(&row.id) {
            return fail(format!("terminal row {row:?} is missing from its history"));
        }
    }
    Ok(())
}
