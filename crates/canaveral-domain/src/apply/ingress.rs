use super::*;
use std::net::{IpAddr, SocketAddr};

mod budget;
mod projection;
pub(super) use budget::cleanup as cleanup_budget;
pub use budget::IngressBudget;

pub(super) fn route_project(route: Object) -> Decision<ProjectScope> {
    match route.collection {
        Collection::Permanent {
            project,
            resource_kind: PermanentKind::Route,
        } => Ok(project),
        _ => Err(ErrorCode::InvalidRequest.into()),
    }
}

fn member_project(member: Object) -> Decision<ProjectScope> {
    match member.collection {
        Collection::ProjectMembers { project } => Ok(project),
        _ => Err(ErrorCode::InvalidRequest.into()),
    }
}

pub(super) fn route_access(route: Object, endpoint: HttpRoute) -> Decision<mutation::Access> {
    let project = route_project(route)?;
    Ok(mutation::Access {
        action: endpoint.action(),
        target: Target::Project(project),
        method: Some(endpoint.method),
        path: endpoint.path(&[project.organisation_id, project.project_id, route.id]),
    })
}

pub(super) fn member_access(member: Object) -> Decision<mutation::Access> {
    let project = member_project(member)?;
    Ok(mutation::Access {
        action: SET_INGRESS_PERMISSION.action(),
        target: Target::Object(member),
        method: Some(SET_INGRESS_PERMISSION.method),
        path: SET_INGRESS_PERMISSION.path(&[
            project.organisation_id,
            project.project_id,
            member.id,
        ]),
    })
}

pub(super) fn check_publish(
    reader: &impl Reader,
    identity: Identity,
    route: Object,
    withdrawing: bool,
) -> Decision<()> {
    let project = route_project(route)?;
    check(
        reader,
        identity,
        Action::PublishIngress,
        Target::Project(project),
    )?;
    let Identity::Person { account, .. } = identity else {
        return Err(ErrorCode::Forbidden.into());
    };
    let Some(Resource::OrganisationMember(member)) = grant(
        reader,
        RecordKey::OrganisationGrant(project.organisation_id, account),
    )?
    else {
        return Err(ErrorCode::NotFound.into());
    };
    let Some(Record::Grant(object)) = reader.get(&RecordKey::ProjectGrant(project, member.id))?
    else {
        return Err(ErrorCode::NotFound.into());
    };
    let Some(Resource::ProjectMember(member)) = object_resource(reader, object)? else {
        return Err(ErrorCode::NotFound.into());
    };
    if (withdrawing && member.role == ProjectRole::Owner) || permission(reader, object)? {
        Ok(())
    } else {
        Err(ErrorCode::Forbidden.into())
    }
}

pub(super) fn guard(reader: &impl Reader, identity: Identity, mutation: &Mutation) -> Decision<()> {
    match *mutation {
        Mutation::PublishIngress { route, .. } => check_publish(reader, identity, route, false)?,
        Mutation::WithdrawIngress { route } => check_publish(reader, identity, route, true)?,
        Mutation::ConfirmIngressWithdrawal {
            node,
            identity_revision,
            ..
        } => match identity {
            Identity::Node(actor) if actor == node => {
                let current = mutation::current_node(reader, actor)?;
                if identity_revision != Some(current.cluster.identity.revision) {
                    return Err(ErrorCode::IngressClaimStale.into());
                }
            }
            Identity::Internal if identity_revision.is_none() => {}
            _ => return Err(ErrorCode::Forbidden.into()),
        },
        _ => {}
    }
    Ok(())
}

pub(super) fn require_unclaimed(reader: &impl Reader, route: Object) -> Decision<()> {
    if claim(reader, route)?.is_some() || hostname::holds_route(reader, route)? {
        return Err(ErrorCode::IngressWithdrawalPending.into());
    }
    Ok(())
}

pub(in crate::apply) fn limits(reader: &impl Reader) -> StorageResult<IngressLimits> {
    match reader.get(&RecordKey::IngressLimits)? {
        Some(Record::IngressLimits(value)) => Ok(value),
        None => Ok(IngressLimits::default()),
        _ => Err(StoreError::Corrupt),
    }
}

pub(super) fn addresses(reader: &impl Reader, node: NodeActor) -> StorageResult<Vec<IpAddr>> {
    match reader.get(&RecordKey::IngressAddresses(node))? {
        Some(Record::IngressAddresses(value)) => Ok(value),
        None => Ok(Vec::new()),
        _ => Err(StoreError::Corrupt),
    }
}

fn delegation(reader: &impl Reader, project: ProjectScope) -> StorageResult<Vec<IngressPortRange>> {
    match reader.get(&RecordKey::IngressDelegation(project))? {
        Some(Record::IngressDelegation(value)) => Ok(value),
        None => Ok(Vec::new()),
        _ => Err(StoreError::Corrupt),
    }
}

fn delegated(reader: &impl Reader, project: ProjectScope, port: u16) -> StorageResult<bool> {
    Ok(delegation(reader, project)?
        .iter()
        .any(|range| (range.first..=range.last).contains(&port)))
}

fn permission(reader: &impl Reader, member: Object) -> StorageResult<bool> {
    match reader.get(&RecordKey::IngressPermission(member))? {
        Some(Record::IngressPermission) => Ok(true),
        None => Ok(false),
        _ => Err(StoreError::Corrupt),
    }
}

fn claim(reader: &impl Reader, route: Object) -> StorageResult<Option<IngressClaim>> {
    match reader.get(&RecordKey::IngressClaim(route))? {
        Some(Record::IngressClaim(value)) => Ok(Some(*value)),
        None => Ok(None),
        _ => Err(StoreError::Corrupt),
    }
}

pub(super) fn routes(
    reader: &impl Reader,
    key: &RecordKey,
    limit: u16,
) -> StorageResult<Vec<Object>> {
    match reader.get(key)? {
        Some(Record::IngressRoutes(value)) if value.len() <= usize::from(limit) => Ok(value),
        None => Ok(Vec::new()),
        _ => Err(StoreError::Corrupt),
    }
}

fn write_routes(plan: &mut Plan, key: RecordKey, routes: Vec<Object>) {
    if routes.is_empty() {
        plan.put(key, Record::Pruned);
    } else {
        plan.put(key, Record::IngressRoutes(routes));
    }
}

pub(super) fn get_node(reader: &impl Reader, node_id: Uuid) -> Decision<Node> {
    let Resource::Node(node) = required(reader, obj(Collection::Nodes, node_id))? else {
        return Err(StoreError::Corrupt.into());
    };
    Ok(node)
}

pub(super) fn actor(node: &Node) -> NodeActor {
    NodeActor {
        node_id: node.id,
        incarnation: node.cluster.incarnation,
    }
}

pub(super) fn live_host(node: &Node) -> bool {
    node.inventory.platform == HostPlatform::Linux
        && node.cluster.state == NodeState::Active
        && node.cluster.roles.host.contains(&HostRole::Ingress)
        && !node.cluster.placement.fenced
        && !node.cluster.placement.draining
}

pub(super) fn eligible(node: &Node, project: ProjectScope) -> bool {
    live_host(node)
        && node
            .cluster
            .tenancy
            .permits(Some(project.organisation_id), WorkloadKind::General)
}

pub(super) fn may_activate_slice(
    reader: &impl Reader,
    host: &Node,
    project: ProjectScope,
    generation: Version,
) -> StorageResult<bool> {
    if !eligible(host, project) {
        return Ok(false);
    }
    let node = actor(host);
    let clock = maintenance::clock(reader)?.at;
    let fence = projection::revision(reader, &RecordKey::IngressFence(node))?;
    let allowed = addresses(reader, node)?;
    for route in routes(
        reader,
        &RecordKey::IngressNode(node),
        MAX_INGRESS_LISTENERS_PER_NODE,
    )? {
        let Some(claim) = claim(reader, route)? else {
            return Err(StoreError::Corrupt);
        };
        if route.collection.project() == Some(project)
            && claim.generation > fence
            && claim.withdrawal_reason.is_none()
            && delegated(reader, project, claim.port)?
            && claim.attachments.iter().any(|attachment| {
                attachment.node == node
                    && !attachment.withdrawn
                    && attachment.slice_generation == generation
                    && attachment
                        .addresses
                        .iter()
                        .all(|address| allowed.contains(address))
                    && attachment
                        .grant_deadline
                        .is_some_and(|deadline| clock < deadline)
            })
        {
            return Ok(true);
        }
    }
    Ok(false)
}

pub(super) fn validate_address(reader: &impl Reader, address: IpAddr) -> Decision<()> {
    if address.is_unspecified() {
        return Err(ErrorCode::IngressWildcardAddress.into());
    }
    if address.is_loopback() {
        return Err(ErrorCode::IngressLoopbackAddress.into());
    }
    if !valid_mesh_endpoint(SocketAddr::new(address, 1)) {
        return Err(ErrorCode::IngressAddressDenied.into());
    }
    match address {
        IpAddr::V4(address) if project_network::ingress_address_conflicts(address) => {
            return Err(ErrorCode::IngressProjectAddress.into());
        }
        IpAddr::V6(address) => {
            let Some(Resource::Installation(installation)) =
                resource(reader, Subject::Installation)?
            else {
                return Err(StoreError::Corrupt.into());
            };
            let prefix = Fingerprint::of(installation.id.as_bytes());
            let bytes = address.octets();
            if bytes[0] == 0xfd && bytes[1..6] == prefix.bytes()[..5] {
                return Err(ErrorCode::IngressMeshAddress.into());
            }
        }
        _ => {}
    }
    Ok(())
}

pub(super) fn read(
    reader: &impl Reader,
    identity: Identity,
    query: IngressQuery,
) -> Decision<View> {
    match query {
        IngressQuery::Limits => {
            check(
                reader,
                identity,
                Action::ConfigureIngress,
                Target::Installation,
            )?;
            Ok(View::IngressLimits(limits(reader)?))
        }
        IngressQuery::Addresses { node_id } => {
            check(
                reader,
                identity,
                Action::ConfigureIngress,
                Target::Installation,
            )?;
            Ok(View::IngressAddresses(addresses(
                reader,
                actor(&get_node(reader, node_id)?),
            )?))
        }
        IngressQuery::Delegation { project } => {
            check(
                reader,
                identity,
                Action::ConfigureIngress,
                Target::Installation,
            )?;
            required(reader, project_object(project))?;
            Ok(View::IngressDelegation(delegation(reader, project)?))
        }
        IngressQuery::Permission { member } => {
            member_project(member)?;
            check(
                reader,
                identity,
                Action::ManageProjectMembers,
                Target::Object(member),
            )?;
            required(reader, member)?;
            Ok(View::IngressPermission(permission(reader, member)?))
        }
        IngressQuery::Publication { route } => {
            route_project(route)?;
            check(
                reader,
                identity,
                Action::ReadPermanent,
                Target::Object(route),
            )?;
            Ok(View::IngressStatus(status(
                reader,
                route,
                &permanent::row(reader, route)?,
                None,
            )?))
        }
    }
}

pub(super) fn backend_exists(
    reader: &impl Reader,
    project: ProjectScope,
    backend: &RouteBackend,
) -> StorageResult<bool> {
    let RouteBackend::Service { service_id, port } = backend else {
        return Ok(false);
    };
    let object = obj(
        Collection::Permanent {
            project,
            resource_kind: PermanentKind::Service,
        },
        *service_id,
    );
    let Some(Resource::Permanent(service)) = object_resource(reader, object)? else {
        return Ok(false);
    };
    let PermanentConfig::Service(spec) = service.spec.workload else {
        return Err(StoreError::Corrupt);
    };
    Ok(service.state == PermanentState::Desired
        && spec
            .containers
            .iter()
            .flat_map(|container| &container.ports)
            .any(|declared| declared.name == *port))
}

fn status(
    reader: &impl Reader,
    route: Object,
    value: &PermanentResource,
    budget_transition: Option<bool>,
) -> Decision<IngressStatus> {
    let PermanentConfig::Route(spec) = &value.spec.workload else {
        return Err(StoreError::Corrupt.into());
    };
    let Some(claim) = claim(reader, route)? else {
        return Ok(IngressStatus {
            route_id: route.id,
            port: match spec.listener {
                RouteListener::Tcp { port } => Some(port),
                RouteListener::Https { .. } => None,
            },
            claim_generation: None,
            state: IngressState::Inert,
            reason: IngressReason::PublicationRequired,
        });
    };
    let reason = if let Some(reason) = claim.withdrawal_reason {
        reason
    } else if !delegated(reader, value.project, claim.port)? {
        IngressReason::DelegationRevoked
    } else {
        let mut available = false;
        let mut allowed = false;
        let mut withdrawn = false;
        for binding in &claim.attachments {
            if binding.withdrawn || binding.withdrawal_requested {
                withdrawn = true;
                continue;
            }
            let Some(Resource::Node(node)) =
                object_resource(reader, obj(Collection::Nodes, binding.node.node_id))?
            else {
                continue;
            };
            if actor(&node) == binding.node && eligible(&node, value.project) {
                available = true;
                let allow = addresses(reader, binding.node)?;
                allowed |= binding.addresses.iter().all(|ip| allow.contains(ip));
            }
        }
        if !available && withdrawn {
            IngressReason::NodeBindingWithdrawn
        } else if !available {
            IngressReason::NodeUnavailable
        } else if !allowed {
            IngressReason::BindAddressRevoked
        } else if !backend_exists(reader, value.project, &spec.backend)? {
            IngressReason::BackendUnresolved
        } else {
            if let Some(observed) = projection::observed_reason(reader, &claim)? {
                observed
            } else if match budget_transition {
                Some(pending) => pending,
                None => budget::transitioning(reader, value.project)?,
            } {
                IngressReason::ConnectionSharePending
            } else {
                IngressReason::ListenerPending
            }
        }
    };
    Ok(status_with(&claim, reason))
}

fn status_with(claim: &IngressClaim, reason: IngressReason) -> IngressStatus {
    IngressStatus {
        route_id: claim.route.id,
        port: Some(claim.port),
        claim_generation: Some(claim.generation),
        state: if claim.withdrawal_reason.is_some() {
            IngressState::Withdrawing
        } else if matches!(
            reason,
            IngressReason::Serving
                | IngressReason::NodeConnectionLimitExhausted
                | IngressReason::ProjectConnectionShareExhausted
        ) {
            IngressState::Serving
        } else {
            IngressState::Pending
        },
        reason,
    }
}

pub(super) fn sequence(reader: &impl Reader) -> StorageResult<Version> {
    match reader.get(&RecordKey::IngressSequence)? {
        Some(Record::ExecutionRevision(value)) => Ok(value),
        None => Ok(0),
        _ => Err(StoreError::Corrupt),
    }
}

fn save_claim(plan: &mut Plan, claim: IngressClaim) {
    plan.put(
        RecordKey::IngressClaim(claim.route),
        Record::IngressClaim(Box::new(claim)),
    );
}

fn attachment_error(reason: PlacementBlockReason) -> ErrorCode {
    match reason {
        PlacementBlockReason::HostProjectNetworkLimit => ErrorCode::HostProjectNetworkLimit,
        PlacementBlockReason::ProjectHostAddressesExhausted => {
            ErrorCode::ProjectHostAddressesExhausted
        }
        PlacementBlockReason::ProjectHostSlicesExhausted => ErrorCode::ProjectHostSlicesExhausted,
        PlacementBlockReason::ProjectNetworkPoolExhausted => ErrorCode::ProjectNetworkPoolExhausted,
        PlacementBlockReason::ProjectNetworkCleanupPending => {
            ErrorCode::ProjectNetworkCleanupPending
        }
        _ => ErrorCode::IngressAttachmentUnavailable,
    }
}

pub(super) fn tcp_listener_count(reader: &impl Reader, node: NodeActor) -> StorageResult<usize> {
    let mut listeners = 0;
    for route in routes(
        reader,
        &RecordKey::IngressNode(node),
        MAX_INGRESS_LISTENERS_PER_NODE,
    )? {
        let publication = claim(reader, route)?.ok_or(StoreError::Corrupt)?;
        let attachment = publication
            .attachments
            .iter()
            .find(|attachment| attachment.node == node && !attachment.withdrawn)
            .ok_or(StoreError::Corrupt)?;
        listeners += attachment.addresses.len();
    }
    Ok(listeners)
}

fn publish(
    reader: &impl Reader,
    route: Object,
    binds: &[IngressBind],
    expected_generation: Version,
) -> Decision<Plan> {
    let project = route_project(route)?;
    let mut binds = binds.to_vec();
    binds.sort_unstable_by_key(|bind| bind.node_id);
    let value = permanent::row(reader, route)?;
    if value.generation != expected_generation {
        return Err(ErrorCode::IngressClaimStale.into());
    }
    let PermanentConfig::Route(spec) = value.spec.workload else {
        return Err(StoreError::Corrupt.into());
    };
    let RouteListener::Tcp { port } = spec.listener else {
        return Err(ErrorCode::IngressInvalid.into());
    };
    if value.state != PermanentState::Desired
        || spec.audience != RouteAudience::Public
        || !backend_exists(reader, project, &spec.backend)?
        || binds.is_empty()
        || binds.len() > MAX_INGRESS_NODES_PER_ROUTE
        || !binds
            .windows(2)
            .all(|pair| pair[0].node_id < pair[1].node_id)
    {
        return Err(ErrorCode::IngressInvalid.into());
    }
    if let Some(claim) = claim(reader, route)? {
        return Err(if claim.withdrawal_reason.is_some() {
            ErrorCode::IngressWithdrawalPending
        } else {
            ErrorCode::IngressAlreadyPublished
        }
        .into());
    }
    if !delegated(reader, project, port)? {
        return Err(ErrorCode::IngressPortNotDelegated.into());
    }
    if reader.get(&RecordKey::IngressPort(port))?.is_some() || hostname::shared_port(reader, port)?
    {
        return Err(ErrorCode::IngressPortTaken.into());
    }
    let limits = limits(reader)?;
    let project_key = RecordKey::IngressProject(project);
    let mut project_routes = routes(reader, &project_key, MAX_INGRESS_ROUTES_PER_PROJECT)?;
    if project_routes.len() + hostname::project_count(reader, project)?
        >= usize::from(limits.project_routes)
    {
        return Err(ErrorCode::IngressRouteLimit.into());
    }
    let generation = sequence(reader)?
        .checked_add(1)
        .filter(|value| *value <= MAX_API_INTEGER)
        .ok_or(StoreError::Corrupt)?;
    let mut plan = Plan::new(Applied::Empty);
    let clock = maintenance::clock(reader)?.at;
    let mut attachments = Vec::new();
    for mut bind in binds {
        bind.addresses.sort_unstable();
        let Some(Resource::Node(node)) =
            object_resource(reader, obj(Collection::Nodes, bind.node_id))?
        else {
            return Err(ErrorCode::IngressNodeUnavailable.into());
        };
        let node_actor = actor(&node);
        if !eligible(&node, project) {
            return Err(ErrorCode::IngressNodeUnavailable.into());
        }
        if bind.addresses.is_empty()
            || bind.addresses.len() > MAX_INGRESS_BINDS
            || !bind.addresses.windows(2).all(|pair| pair[0] < pair[1])
        {
            return Err(ErrorCode::IngressInvalid.into());
        }
        let allow = addresses(reader, node_actor)?;
        for &address in &bind.addresses {
            validate_address(reader, address)?;
            if !allow.contains(&address) {
                return Err(ErrorCode::IngressAddressDenied.into());
            }
        }
        if !matches!(reader.get(&RecordKey::IngressPlatform(node_actor))?,
            Some(Record::ExecutionRevision(until)) if clock < until
        ) {
            return Err(ErrorCode::IngressPlatformUnavailable.into());
        }
        let key = RecordKey::IngressNode(node_actor);
        let mut current = routes(reader, &key, MAX_INGRESS_LISTENERS_PER_NODE)?;
        let listeners =
            hostname::listener_count(reader, node_actor)? + tcp_listener_count(reader, node_actor)?;
        if listeners + bind.addresses.len() > usize::from(limits.node_listeners) {
            return Err(ErrorCode::IngressListenerLimit.into());
        }
        let identity =
            serde_json::to_vec(&("ingress-attachment-v1", route, generation, node_actor))
                .expect("attachment identity");
        let assignment_id = Uuid::from_bytes(
            Fingerprint::of(&identity).bytes()[..16]
                .try_into()
                .expect("fixed length"),
        );
        let (address, slice_generation) = project_network::reserve_with_error(
            &mut plan,
            reader,
            project,
            node_actor,
            assignment_id,
            attachment_error,
        )?;
        attachments.push(IngressAttachment {
            node: node_actor,
            addresses: bind.addresses.clone(),
            assignment_id,
            address,
            slice_generation,
            grant_deadline: None,
            withdrawal_requested: false,
            withdrawn: false,
        });
        current.push(route);
        write_routes(&mut plan, key, current);
    }
    let claim = IngressClaim {
        route,
        route_generation: expected_generation,
        generation,
        port,
        withdrawal_reason: None,
        attachments,
    };
    plan.outcome = Applied::IngressStatus(status_with(&claim, IngressReason::ListenerPending));
    plan.put(
        RecordKey::IngressSequence,
        Record::ExecutionRevision(generation),
    );
    plan.put(RecordKey::IngressPort(port), Record::PermanentObject(route));
    project_routes.push(route);
    write_routes(&mut plan, project_key, project_routes);
    save_claim(&mut plan, claim);
    Ok(plan)
}

fn confirm(
    reader: &impl Reader,
    identity: Identity,
    route: Object,
    node: NodeActor,
    generation: Version,
    at: Timestamp,
) -> Decision<Plan> {
    let project = route_project(route)?;
    let Some(mut claim) = claim(reader, route)? else {
        return hostname::confirm(reader, identity, route, node, generation);
    };
    if claim.generation != generation {
        return Err(ErrorCode::IngressClaimStale.into());
    }
    let attachment = claim
        .attachments
        .iter_mut()
        .find(|attachment| attachment.node == node)
        .ok_or(ErrorCode::IngressClaimStale)?;
    let fenced = matches!(reader.get(&RecordKey::IngressFence(node))?,
        Some(Record::ExecutionRevision(through)) if through >= generation);
    if matches!(identity, Identity::Internal) {
        let now = maintenance::clock(reader)?.at;
        if !fenced
            || attachment
                .grant_deadline
                .is_some_and(|deadline| now < deadline)
        {
            return Err(ErrorCode::IngressWithdrawalPending.into());
        }
    } else if claim.withdrawal_reason.is_none()
        && !attachment.withdrawal_requested
        && !matches!(reader.get(&RecordKey::IngressFence(node))?, Some(Record::ExecutionRevision(through)) if through >= generation)
    {
        return Err(ErrorCode::IngressWithdrawalPending.into());
    }
    if attachment.withdrawn {
        return Ok(Plan::new(Applied::Empty));
    }
    let mut plan = if fenced {
        let mut plan = Plan::new(Applied::Empty);
        project_network::release_fenced_ingress(&mut plan, reader, project, attachment)?;
        plan
    } else if matches!(identity, Identity::Node(_)) {
        let host = mutation::current_node(reader, node)?;
        let mut ledger = mutation::node_ledger(reader, node.node_id)?;
        ledger.revision = ledger.revision.checked_add(1).ok_or(StoreError::Corrupt)?;
        let revision = ledger.revision;
        let mut plan = mutation::write_ledger(host, ledger, at)?;
        project_network::retire_ingress_attachment(
            &mut plan, reader, project, attachment, revision,
        )?;
        plan
    } else {
        Plan::new(Applied::Empty)
    };
    plan.outcome = Applied::Empty;
    attachment.withdrawn = true;
    plan.put(RecordKey::IngressObservation(route, node), Record::Pruned);
    let key = RecordKey::IngressNode(node);
    let mut current = routes(reader, &key, MAX_INGRESS_LISTENERS_PER_NODE)?;
    current.retain(|candidate| *candidate != route);
    write_routes(&mut plan, key, current);
    if claim
        .attachments
        .iter()
        .all(|attachment| attachment.withdrawn)
    {
        plan.put(RecordKey::IngressClaim(route), Record::Pruned);
        plan.put(RecordKey::IngressPort(claim.port), Record::Pruned);
        let key = RecordKey::IngressProject(project);
        let mut current = routes(reader, &key, MAX_INGRESS_ROUTES_PER_PROJECT)?;
        current.retain(|candidate| *candidate != route);
        write_routes(&mut plan, key, current);
    } else {
        save_claim(&mut plan, claim);
    }
    Ok(plan)
}

pub(super) fn claimed_assignments(
    reader: &impl Reader,
    node: NodeActor,
) -> StorageResult<std::collections::BTreeSet<Uuid>> {
    let mut assignments = std::collections::BTreeSet::new();
    for route in routes(
        reader,
        &RecordKey::IngressNode(node),
        MAX_INGRESS_LISTENERS_PER_NODE,
    )? {
        let claim = claim(reader, route)?.ok_or(StoreError::Corrupt)?;
        assignments.extend(
            claim
                .attachments
                .iter()
                .filter(|attachment| attachment.node == node && !attachment.withdrawn)
                .map(|attachment| attachment.assignment_id),
        );
    }
    Ok(assignments)
}

pub(super) fn fence(plan: &mut Plan, reader: &impl Reader, node: NodeActor) -> StorageResult<()> {
    let current = routes(
        reader,
        &RecordKey::IngressNode(node),
        MAX_INGRESS_LISTENERS_PER_NODE,
    )?;
    if current.is_empty() && !hostname::has_node_grants(reader, node)? {
        return Ok(());
    }
    let through = sequence(reader)?;
    if reader.get(&RecordKey::IngressFence(node))? == Some(Record::ExecutionRevision(through)) {
        return Ok(());
    }
    plan.put(
        RecordKey::IngressFence(node),
        Record::ExecutionRevision(through),
    );
    let mut queue = fence_queue(reader)?;
    for route in current {
        let claim = claim(reader, route)?.ok_or(StoreError::Corrupt)?;
        let attachment = claim
            .attachments
            .iter()
            .find(|attachment| attachment.node == node && !attachment.withdrawn)
            .ok_or(StoreError::Corrupt)?;
        plan.put(
            RecordKey::IngressFenceEntry(queue.tail),
            Record::IngressFenceEntry {
                listener: IngressRetirement {
                    route,
                    generation: claim.generation,
                },
                node,
                deadline: attachment.grant_deadline.unwrap_or_default(),
            },
        );
        queue.tail = queue.tail.checked_add(1).ok_or(StoreError::Corrupt)?;
    }
    plan.put(RecordKey::IngressFenceQueue, Record::Maintenance(queue));
    Ok(())
}

fn fence_queue(reader: &impl Reader) -> StorageResult<Maintenance> {
    match reader.get(&RecordKey::IngressFenceQueue)? {
        None => Ok(Maintenance::default()),
        Some(Record::Maintenance(queue)) if queue.head <= queue.tail => Ok(queue),
        _ => Err(StoreError::Corrupt),
    }
}

/// A committed clock tick releases a bounded batch of fenced claims. An
/// unexpired head can delay later entries by at most one grant horizon.
pub(super) fn maintain(tx: &mut impl Transaction, at: Timestamp) -> StorageResult<()> {
    let mut queue = fence_queue(tx)?;
    let before = queue.head;
    for _ in 0..maintenance::PRUNE_LIMIT {
        if queue.head == queue.tail {
            break;
        }
        let key = RecordKey::IngressFenceEntry(queue.head);
        let Some(Record::IngressFenceEntry {
            listener,
            node,
            deadline,
        }) = tx.get(&key)?
        else {
            return Err(StoreError::Corrupt);
        };
        if deadline > at {
            break;
        }
        match confirm(
            tx,
            Identity::Internal,
            listener.route,
            node,
            listener.generation,
            at,
        ) {
            Ok(plan) => {
                for (key, value) in plan.writes {
                    tx.put(key, value)?;
                }
            }
            Err(Failure::Rejected(ErrorCode::IngressClaimStale)) => {}
            Err(Failure::Store(error)) => return Err(error),
            Err(Failure::Rejected(_)) => {
                // Surface the skipped entry to the clock driver without advancing
                // this claim's authority or failing later maintenance entries.
                tx.put(
                    RecordKey::IngressFenceMaintenanceIssue,
                    Record::ExecutionRevision(queue.head + 1),
                )?;
            }
        }
        tx.put(key, Record::Pruned)?;
        queue.head += 1;
    }
    if before != queue.head {
        tx.put(RecordKey::IngressFenceQueue, Record::Maintenance(queue))?;
    }
    Ok(())
}

pub(super) fn prepare(
    reader: &impl Reader,
    identity: Identity,
    command: &CommandV2,
) -> Decision<Plan> {
    let mut plan = Plan::new(Applied::Empty);
    match &command.mutation {
        Mutation::IssueIngressProjection {
            node,
            identity_revision,
            observations,
            challenge_ack,
        } => {
            return projection::issue(
                reader,
                identity,
                *node,
                *identity_revision,
                observations,
                *challenge_ack,
            );
        }
        Mutation::SetIngressLimits { limits } => {
            if limits.node_refreshes_per_five_seconds < MIN_INGRESS_REFRESHES_PER_FIVE_SECONDS {
                return Err(ErrorCode::IngressRefreshRateTooLow.into());
            }
            if !(1..=MAX_INGRESS_ROUTES_PER_PROJECT).contains(&limits.project_routes)
                || !(1..=MAX_INGRESS_LISTENERS_PER_NODE).contains(&limits.node_listeners)
                || limits.project_connections == 0
                || limits.node_connections == 0
                || limits.node_refreshes_per_five_seconds > 512
                || !(1..=MAX_INGRESS_IDLE_SECONDS).contains(&limits.connection_idle_seconds)
            {
                return Err(ErrorCode::IngressInvalid.into());
            }
            plan.put(RecordKey::IngressLimits, Record::IngressLimits(*limits));
        }
        Mutation::SetIngressAddresses { node_id, addresses } => {
            let node = get_node(reader, *node_id)?;
            if addresses.len() > MAX_INGRESS_BINDS {
                return Err(ErrorCode::IngressInvalid.into());
            }
            for &address in addresses {
                validate_address(reader, address)?;
            }
            let mut addresses = addresses.clone();
            addresses.sort_unstable();
            addresses.dedup();
            let node = actor(&node);
            hostname::guard_addresses(reader, node, &addresses)?;
            let key = RecordKey::IngressNode(node);
            for route in routes(reader, &key, MAX_INGRESS_LISTENERS_PER_NODE)? {
                let mut claim = claim(reader, route)?.ok_or(StoreError::Corrupt)?;
                let attachment = claim
                    .attachments
                    .iter()
                    .find(|attachment| attachment.node == node && !attachment.withdrawn)
                    .ok_or(StoreError::Corrupt)?;
                if claim.withdrawal_reason.is_none()
                    && !attachment
                        .addresses
                        .iter()
                        .all(|address| addresses.contains(address))
                {
                    claim.withdrawal_reason = Some(IngressReason::BindAddressRevoked);
                    save_claim(&mut plan, claim);
                }
            }
            plan.put(
                RecordKey::IngressAddresses(node),
                Record::IngressAddresses(addresses),
            );
        }
        Mutation::SetIngressDelegation { project, ranges } => {
            required(reader, project_object(*project))?;
            if ranges.len() > MAX_INGRESS_PORT_RANGES
                || ranges
                    .iter()
                    .any(|range| range.first == 0 || range.first > range.last)
            {
                return Err(ErrorCode::IngressInvalid.into());
            }
            let mut ranges = ranges.clone();
            ranges.sort_unstable();
            ranges.dedup();
            let key = RecordKey::IngressProject(*project);
            for route in routes(reader, &key, MAX_INGRESS_ROUTES_PER_PROJECT)? {
                let mut claim = claim(reader, route)?.ok_or(StoreError::Corrupt)?;
                if claim.withdrawal_reason.is_none()
                    && !ranges
                        .iter()
                        .any(|range| (range.first..=range.last).contains(&claim.port))
                {
                    claim.withdrawal_reason = Some(IngressReason::DelegationRevoked);
                    save_claim(&mut plan, claim);
                }
            }
            plan.put(
                RecordKey::IngressDelegation(*project),
                Record::IngressDelegation(ranges),
            );
        }
        Mutation::SetIngressPermission { member, allowed } => {
            let Resource::ProjectMember(value) = required(reader, *member)? else {
                return Err(StoreError::Corrupt.into());
            };
            if *allowed && value.role == ProjectRole::Viewer {
                return Err(ErrorCode::IngressInvalid.into());
            }
            plan.put(
                RecordKey::IngressPermission(*member),
                if *allowed {
                    Record::IngressPermission
                } else {
                    Record::Pruned
                },
            );
        }
        Mutation::PublishIngress {
            route,
            binds,
            route_generation,
        } => {
            return publish(reader, *route, binds, *route_generation);
        }
        Mutation::WithdrawIngress { route } => {
            let mut claim = claim(reader, *route)?.ok_or(ErrorCode::NotFound)?;
            mutation::expect_version(claim.generation, command.if_match)?;
            claim
                .withdrawal_reason
                .get_or_insert(IngressReason::WithdrawalPending);
            save_claim(&mut plan, claim);
        }
        Mutation::ConfirmIngressWithdrawal {
            route,
            node,
            generation,
            ..
        } => {
            return confirm(reader, identity, *route, *node, *generation, command.at);
        }
        _ => return Err(StoreError::Corrupt.into()),
    }
    Ok(plan)
}

pub(super) fn project_status(
    reader: &impl Reader,
    object: Object,
    value: &mut PermanentResource,
) -> Decision<()> {
    match value.spec.kind() {
        PermanentKind::Route => {
            let publication = status(reader, object, value, None)?;
            if publication.state != IngressState::Inert {
                value.ingress_routes.push(publication);
            }
        }
        PermanentKind::Service => {
            let key = RecordKey::IngressProject(value.project);
            let pending = budget::transitioning(reader, value.project)?;
            for route in routes(reader, &key, MAX_INGRESS_ROUTES_PER_PROJECT)? {
                let route_value = permanent::row(reader, route)?;
                if matches!(&route_value.spec.workload,
                    PermanentConfig::Route(RouteSpec { backend: RouteBackend::Service { service_id, .. }, .. })
                    if *service_id == object.id)
                {
                    value
                        .ingress_routes
                        .push(status(reader, route, &route_value, Some(pending))?);
                }
            }
            value.ingress_routes.sort_by_key(|route| route.route_id);
        }
        PermanentKind::Vm => {}
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::MemoryTransaction;

    #[test]
    fn fence_requires_the_exact_claim_and_its_grant_deadline() {
        let project = ProjectScope {
            organisation_id: Uuid::from_u128(1),
            project_id: Uuid::from_u128(2),
        };
        let route = obj(
            Collection::Permanent {
                project,
                resource_kind: PermanentKind::Route,
            },
            Uuid::from_u128(3),
        );
        let node = NodeActor {
            node_id: Uuid::from_u128(4),
            incarnation: 2,
        };
        let clock = 50;
        let mut tx = MemoryTransaction::default();
        tx.put(
            RecordKey::Maintenance,
            Record::Maintenance(Maintenance {
                at: clock,
                ..Default::default()
            }),
        )
        .unwrap();
        let claim = IngressClaim {
            route,
            route_generation: 1,
            generation: 7,
            port: 9000,
            withdrawal_reason: None,
            attachments: vec![IngressAttachment {
                node,
                addresses: vec!["192.0.2.1".parse().unwrap()],
                assignment_id: Uuid::from_u128(5),
                address: "10.128.0.2".parse().unwrap(),
                slice_generation: 1,
                grant_deadline: Some(clock + 10),
                withdrawal_requested: false,
                withdrawn: false,
            }],
        };
        tx.put(
            RecordKey::IngressClaim(route),
            Record::IngressClaim(Box::new(claim)),
        )
        .unwrap();
        tx.put(
            RecordKey::IngressNode(node),
            Record::IngressRoutes(vec![route]),
        )
        .unwrap();
        tx.put(
            RecordKey::IngressProject(project),
            Record::IngressRoutes(vec![route]),
        )
        .unwrap();
        tx.put(RecordKey::IngressPort(9000), Record::PermanentObject(route))
            .unwrap();
        tx.put(RecordKey::IngressFence(node), Record::ExecutionRevision(6))
            .unwrap();
        let matches_withdrawal_hold = |result| {
            matches!(
                result,
                Err(Failure::Rejected(ErrorCode::IngressWithdrawalPending))
            )
        };
        assert!(matches_withdrawal_hold(confirm(
            &tx,
            Identity::Internal,
            route,
            node,
            7,
            clock + 10
        )));
        let listener = IngressRetirement {
            route,
            generation: 7,
        };
        tx.put(
            RecordKey::IngressFenceEntry(0),
            Record::IngressFenceEntry {
                listener,
                node,
                deadline: clock,
            },
        )
        .unwrap();
        tx.put(
            RecordKey::IngressFenceQueue,
            Record::Maintenance(Maintenance {
                head: 0,
                tail: 1,
                ..Default::default()
            }),
        )
        .unwrap();
        maintain(&mut tx, clock).unwrap();
        assert_eq!(fence_queue(&tx).unwrap().head, 1);
        assert!(super::claim(&tx, route).unwrap().is_some());
        assert_eq!(
            tx.get(&RecordKey::IngressFenceMaintenanceIssue).unwrap(),
            Some(Record::ExecutionRevision(1)),
        );
        tx.put(RecordKey::IngressFence(node), Record::ExecutionRevision(7))
            .unwrap();
        assert!(matches_withdrawal_hold(confirm(
            &tx,
            Identity::Internal,
            route,
            node,
            7,
            clock + 10
        )));
        let mut at = maintenance::clock(&tx).unwrap();
        at.at = clock + 10;
        tx.put(RecordKey::Maintenance, Record::Maintenance(at))
            .unwrap();
        assert!(matches!(
            confirm(
                &tx,
                Identity::Internal,
                route,
                NodeActor {
                    incarnation: 1,
                    ..node
                },
                7,
                clock + 10
            ),
            Err(Failure::Rejected(ErrorCode::IngressClaimStale))
        ));
        let plan = confirm(&tx, Identity::Internal, route, node, 7, clock + 10)
            .unwrap_or_else(|_| panic!("fenced claim should now be releasable"));
        assert!(plan
            .writes
            .contains(&(RecordKey::IngressPort(9000), Record::Pruned)));
    }

    #[test]
    fn ingress_allocations_for_multiple_hosts_compose_in_one_transaction() {
        let project = ProjectScope {
            organisation_id: Uuid::from_u128(1),
            project_id: Uuid::from_u128(2),
        };
        let mut tx = MemoryTransaction::default();
        let mut plan = Plan::new(Applied::Empty);
        let mut allocations = Vec::new();
        for index in 1..=2 {
            let node = NodeActor {
                node_id: Uuid::from_u128(index),
                incarnation: 1,
            };
            let assignment = Uuid::from_u128(100 + index);
            let (address, generation) =
                project_network::reserve(&mut plan, &tx, project, node, assignment)
                    .unwrap_or_else(|_| panic!("fixture address reservation"));
            allocations.push((node, assignment, address, generation));
        }
        for (key, value) in plan.writes {
            tx.put(key, value).unwrap();
        }
        let network = committed_project_network(&tx, project).unwrap().unwrap();
        assert_eq!(network.slices().count(), 2);
        for (node, assignment, address, generation) in &allocations {
            assert_eq!(network.address(*node, *assignment), Some(*address));
            let slice = network.slices().find(|slice| slice.node == *node).unwrap();
            assert_eq!(slice.generation, *generation);
            assert!(!slice.routed);
        }
        assert_ne!(allocations[0].2, allocations[1].2);
        assert_ne!(allocations[0].3, allocations[1].3);
    }
}
