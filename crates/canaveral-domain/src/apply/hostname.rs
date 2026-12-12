use super::*;
use std::net::IpAddr;

pub(super) mod challenge;
pub(super) mod http;
pub(super) mod https;
mod keys;
mod order;

const ORDER_WINDOW: u64 = 86_400;
const WEB_PORTS: [u16; 2] = [80, 443];

fn count(reader: &impl Reader, key: &RecordKey) -> StorageResult<u64> {
    match reader.get(key)? {
        None => Ok(0),
        Some(Record::ExecutionRevision(value)) => Ok(value),
        _ => Err(StoreError::Corrupt),
    }
}

fn adjust_count(
    plan: &mut Plan,
    reader: &impl Reader,
    key: RecordKey,
    adding: bool,
) -> StorageResult<()> {
    let n = match plan.get(reader, &key)? {
        None => 0,
        Some(Record::ExecutionRevision(value)) => value,
        _ => return Err(StoreError::Corrupt),
    };
    let next = if adding {
        n.checked_add(1)
    } else {
        n.checked_sub(1)
    }
    .ok_or(StoreError::Corrupt)?;
    plan.put(
        key,
        if next == 0 {
            Record::Pruned
        } else {
            Record::ExecutionRevision(next)
        },
    );
    Ok(())
}

pub(super) fn shared_port(reader: &impl Reader, port: u16) -> StorageResult<bool> {
    Ok(WEB_PORTS.contains(&port) && count(reader, &RecordKey::SharedWebPort(port))? != 0)
}

fn reservation(
    reader: &impl Reader,
    node_id: Uuid,
) -> StorageResult<Option<(NodeActor, SharedWebListeners)>> {
    match reader.get(&RecordKey::SharedWebListeners(node_id))? {
        None => Ok(None),
        Some(Record::SharedWebListeners(node, listeners)) if node.node_id == node_id => {
            Ok(Some((node, listeners)))
        }
        _ => Err(StoreError::Corrupt),
    }
}

pub(super) fn listener_count(reader: &impl Reader, node: NodeActor) -> StorageResult<usize> {
    Ok(reservation(reader, node.node_id)?
        .filter(|(actor, _)| *actor == node)
        .map_or(0, |(_, listeners)| {
            listeners.addresses.len() * listeners.ports.len()
        }))
}

pub(super) fn has_node_grants(reader: &impl Reader, node: NodeActor) -> StorageResult<bool> {
    Ok(count(reader, &RecordKey::NodeHostnames(node))? != 0)
}

pub(super) fn guard_addresses(
    reader: &impl Reader,
    node: NodeActor,
    allowed: &[IpAddr],
) -> Decision<()> {
    if reservation(reader, node.node_id)?.is_some_and(|(actor, listeners)| {
        actor == node
            && listeners
                .addresses
                .iter()
                .any(|addr| !allowed.contains(addr))
    }) {
        return Err(ErrorCode::SharedWebListenerInUse.into());
    }
    Ok(())
}

pub(super) fn project_count(reader: &impl Reader, project: ProjectScope) -> StorageResult<usize> {
    Ok(project_routes(reader, project)?.len())
}

fn project_routes(reader: &impl Reader, project: ProjectScope) -> StorageResult<Vec<Object>> {
    ingress::routes(
        reader,
        &RecordKey::ProjectHostnames(project),
        MAX_INGRESS_ROUTES_PER_PROJECT,
    )
}

fn claim(reader: &impl Reader, route: Object) -> StorageResult<Option<HostnameClaim>> {
    match reader.get(&RecordKey::HostnameClaim(route))? {
        None => Ok(None),
        Some(Record::HostnameClaim(claim)) if claim.route == route => Ok(Some(*claim)),
        _ => Err(StoreError::Corrupt),
    }
}

pub(super) fn holds_route(reader: &impl Reader, route: Object) -> StorageResult<bool> {
    Ok(claim(reader, route)?.is_some_and(|claim| claim.state != HostnameState::Released))
}

fn owner(reader: &impl Reader, name: &str) -> StorageResult<Option<Object>> {
    match reader.get(&RecordKey::HostnameOwner(name.to_owned()))? {
        None => Ok(None),
        Some(Record::PermanentObject(route)) => Ok(Some(route)),
        _ => Err(StoreError::Corrupt),
    }
}

fn limits(reader: &impl Reader) -> StorageResult<HostnameLimits> {
    match reader.get(&RecordKey::HostnameLimits)? {
        None => Ok(HostnameLimits::default()),
        Some(Record::HostnameLimits(limits)) => Ok(limits),
        _ => Err(StoreError::Corrupt),
    }
}

fn status(reader: &impl Reader, claim: &HostnameClaim) -> Decision<Box<HostnameStatus>> {
    let Some(Resource::Installation(installation)) = resource(reader, Subject::Installation)?
    else {
        return Err(StoreError::Corrupt.into());
    };
    let clock = maintenance::clock(reader)?.at;
    Ok(Box::new(HostnameStatus {
        route_id: claim.route.id,
        hostname: claim.hostname.clone(),
        generation: claim.generation,
        state: claim.state,
        verification: claim.verification,
        txt_name: format!("{HOSTNAME_PROOF_PREFIX}{}", claim.hostname),
        txt_value: hostname_proof_token(
            installation.id,
            ingress::route_project(claim.route)?,
            &claim.hostname,
            claim.generation,
        ),
        nodes: claim
            .nodes
            .iter()
            .map(|binding| binding.node.node_id)
            .collect(),
        certificate: order::status(reader, claim, clock)?,
        ready_nodes: claim
            .nodes
            .iter()
            .filter(|binding| {
                binding.ready
                    && !binding.withdrawn
                    && binding
                        .grant_deadline
                        .is_some_and(|deadline| clock < deadline)
            })
            .map(|binding| binding.node.node_id)
            .collect(),
    }))
}

pub(super) fn read(
    reader: &impl Reader,
    identity: Identity,
    query: HostnameQuery,
) -> Decision<View> {
    match query {
        HostnameQuery::Limits => {
            check(
                reader,
                identity,
                Action::ConfigureIngress,
                Target::Installation,
            )?;
            Ok(View::HostnameLimits(limits(reader)?))
        }
        HostnameQuery::SharedListeners { node_id } => {
            check(
                reader,
                identity,
                Action::ConfigureIngress,
                Target::Installation,
            )?;
            ingress::get_node(reader, node_id)?;
            let listeners = reservation(reader, node_id)?.map_or(
                SharedWebListeners {
                    addresses: Vec::new(),
                    ports: Vec::new(),
                },
                |(_, listeners)| listeners,
            );
            Ok(View::SharedWebListeners(listeners))
        }
        HostnameQuery::Work { after } => {
            check(reader, identity, Action::Internal, Target::Public)?;
            order_work(reader, after)
        }
        HostnameQuery::AcmeAccount { environment } => {
            check(reader, identity, Action::Internal, Target::Public)?;
            Ok(View::HostnameAcmeAccount(
                keys::account(reader, environment)?.map(Box::new),
            ))
        }
        HostnameQuery::WrappingKey => {
            check(reader, identity, Action::Internal, Target::Public)?;
            Ok(View::HostnameWrappingKey(keys::wrapping_key(reader)?))
        }
        HostnameQuery::IngressCertificate {
            route,
            generation,
            identity_revision,
        } => keys::ingress_certificate(reader, identity, route, generation, identity_revision),
        HostnameQuery::Order { route } => {
            check(reader, identity, Action::Internal, Target::Public)?;
            ingress::route_project(route)?;
            let claim = claim(reader, route)?.ok_or(ErrorCode::NotFound)?;
            order::view(reader, claim)
        }
        HostnameQuery::Status { route } | HostnameQuery::Verification { route, .. } => {
            ingress::route_project(route)?;
            if matches!(query, HostnameQuery::Verification { .. }) {
                if !matches!(identity, Identity::Internal) {
                    ingress::check_publish(reader, identity, route, false)?;
                }
            } else {
                check(
                    reader,
                    identity,
                    Action::ReadPermanent,
                    Target::Object(route),
                )?;
            }
            if let (
                HostnameQuery::Verification {
                    operation_id: Some(operation_id),
                    ..
                },
                Identity::Person { account, .. },
            ) = (query, identity)
            {
                let access = ingress::route_access(route, VERIFY_HOSTNAME)?;
                let key = ReceiptKey {
                    principal: ReceiptPrincipal::Account(account),
                    method: VERIFY_HOSTNAME.method.to_owned(),
                    path: access.path,
                    operation_id,
                };
                if reader.get(&RecordKey::Receipt(key))?.is_some() {
                    return Ok(View::HostnameVerificationReplay);
                }
            }
            permanent::row(reader, route)?;
            let claim = claim(reader, route)?.ok_or(ErrorCode::NotFound)?;
            let status = status(reader, &claim)?;
            if matches!(query, HostnameQuery::Verification { .. }) {
                let observed_at = maintenance::clock(reader)?.at;
                Ok(View::HostnameChallenge {
                    status,
                    observed_at,
                    cooling_down: failed_proof_cooling_down(&claim, observed_at),
                    ownership_epoch: count(reader, &RecordKey::HostnameEpoch(claim.hostname))?,
                })
            } else {
                Ok(View::HostnameStatus(status))
            }
        }
    }
}

pub(super) fn guard(reader: &impl Reader, identity: Identity, mutation: &Mutation) -> Decision<()> {
    match *mutation {
        Mutation::ClaimHostname { route, .. } | Mutation::VerifyHostname { route, .. } => {
            ingress::check_publish(reader, identity, route, false)
        }
        Mutation::WithdrawHostname { route } => {
            ingress::check_publish(reader, identity, route, true)
        }
        Mutation::RefreshHostnameProof { .. }
        | Mutation::AuthorizeHostnameServing { .. }
        | Mutation::CheckHostnameWrappingKey { .. }
        | Mutation::UpdateHostnameAcmeAccount { .. }
        | Mutation::BeginHostnameOrder { .. }
        | Mutation::UpdateHostnameOrder { .. }
        | Mutation::FinishHostnameOrder { .. }
            if !matches!(identity, Identity::Internal) =>
        {
            Err(ErrorCode::Forbidden.into())
        }
        Mutation::ObserveHostnameNode {
            node,
            identity_revision,
            withdrawn,
            ..
        } => match identity {
            Identity::Internal if withdrawn && identity_revision.is_none() => Ok(()),
            Identity::Node(actor) if actor == node => {
                let current = mutation::current_node(reader, actor)?;
                if identity_revision != Some(current.cluster.identity.revision) {
                    return Err(ErrorCode::IngressClaimStale.into());
                }
                Ok(())
            }
            _ => Err(ErrorCode::Forbidden.into()),
        },
        _ => Ok(()),
    }
}

fn save(plan: &mut Plan, claim: HostnameClaim) {
    plan.put(
        RecordKey::HostnameClaim(claim.route),
        Record::HostnameClaim(Box::new(claim)),
    );
}

fn set_listeners(
    reader: &impl Reader,
    node_id: Uuid,
    listeners: &SharedWebListeners,
) -> Decision<Plan> {
    let host = ingress::get_node(reader, node_id)?;
    let node = ingress::actor(&host);
    let mut listeners = listeners.clone();
    if listeners.addresses.len() > MAX_INGRESS_BINDS
        || listeners.ports.len() > WEB_PORTS.len()
        || listeners.addresses.is_empty() != listeners.ports.is_empty()
        || listeners.ports.iter().any(|port| !WEB_PORTS.contains(port))
    {
        return Err(ErrorCode::HostnameInvalid.into());
    }
    listeners.addresses.sort_unstable();
    listeners.ports.sort_unstable();
    if listeners.addresses.windows(2).any(|p| p[0] == p[1])
        || listeners.ports.windows(2).any(|p| p[0] == p[1])
    {
        return Err(ErrorCode::HostnameInvalid.into());
    }
    let old = reservation(reader, node_id)?;
    let mut plan = Plan::new(Applied::Empty);
    if let Some((actor, old)) = &old {
        if *actor == node && *old == listeners {
            return Ok(plan);
        }
        if has_node_grants(reader, *actor)? {
            return Err(ErrorCode::SharedWebListenerInUse.into());
        }
    }
    if !listeners.ports.is_empty() {
        if !ingress::live_host(&host) {
            return Err(ErrorCode::IngressNodeUnavailable.into());
        }
        let allowed = ingress::addresses(reader, node)?;
        for &address in &listeners.addresses {
            ingress::validate_address(reader, address)?;
            if !allowed.contains(&address) {
                return Err(ErrorCode::IngressAddressDenied.into());
            }
        }
        let count = ingress::tcp_listener_count(reader, node)?;
        if count + listeners.addresses.len() * listeners.ports.len()
            > usize::from(ingress::limits(reader)?.node_listeners)
        {
            return Err(ErrorCode::IngressListenerLimit.into());
        }
    }
    for port in WEB_PORTS {
        let had = old
            .as_ref()
            .is_some_and(|(_, listeners)| listeners.ports.contains(&port));
        let enabled = listeners.ports.contains(&port);
        if enabled && reader.get(&RecordKey::IngressPort(port))?.is_some() {
            return Err(ErrorCode::IngressPortTaken.into());
        }
        if had != enabled {
            adjust_count(&mut plan, reader, RecordKey::SharedWebPort(port), enabled)?;
        }
    }
    plan.put(
        RecordKey::SharedWebListeners(node_id),
        if listeners.ports.is_empty() {
            Record::Pruned
        } else {
            Record::SharedWebListeners(node, listeners)
        },
    );
    Ok(plan)
}

fn require_shared_ports(reader: &impl Reader, node: NodeActor, ports: &[u16]) -> Decision<()> {
    if reservation(reader, node.node_id)?.is_some_and(|(actor, listeners)| {
        actor == node && ports.iter().all(|port| listeners.ports.contains(port))
    }) {
        Ok(())
    } else {
        Err(ErrorCode::SharedWebListenerRequired.into())
    }
}

fn create(
    reader: &impl Reader,
    route: Object,
    route_generation: Version,
    nodes: &[Uuid],
) -> Decision<Plan> {
    let project = ingress::route_project(route)?;
    let row = permanent::row(reader, route)?;
    if row.generation != route_generation {
        return Err(ErrorCode::IngressClaimStale.into());
    }
    let PermanentConfig::Route(spec) = row.spec.workload else {
        return Err(ErrorCode::HostnameInvalid.into());
    };
    let RouteListener::Https { hostname } = spec.listener else {
        return Err(ErrorCode::HostnameInvalid.into());
    };
    let hostname = canonical_hostname(&hostname)?;
    if row.state != PermanentState::Desired
        || spec.audience != RouteAudience::Public
        || !ingress::backend_exists(reader, project, &spec.backend)?
        || nodes.is_empty()
        || nodes.len() > MAX_INGRESS_NODES_PER_ROUTE
    {
        return Err(ErrorCode::HostnameInvalid.into());
    }
    if holds_route(reader, route)? {
        return Err(ErrorCode::HostnameAlreadyClaimed.into());
    }
    if owner(reader, &hostname)?.is_some() {
        return Err(ErrorCode::HostnameUnavailable.into());
    }
    let mut routes = project_routes(reader, project)?;
    for &other in &routes {
        if claim(reader, other)?.ok_or(StoreError::Corrupt)?.hostname == hostname {
            return Err(ErrorCode::HostnameAlreadyClaimed.into());
        }
    }
    if routes.len() >= usize::from(limits(reader)?.project_hostnames) {
        return Err(ErrorCode::HostnameLimit.into());
    }
    let tcp = ingress::routes(
        reader,
        &RecordKey::IngressProject(project),
        MAX_INGRESS_ROUTES_PER_PROJECT,
    )?;
    if routes.len() + tcp.len() >= usize::from(ingress::limits(reader)?.project_routes) {
        return Err(ErrorCode::IngressRouteLimit.into());
    }
    let mut selected = nodes.to_vec();
    selected.sort_unstable();
    if selected.windows(2).any(|p| p[0] == p[1]) {
        return Err(ErrorCode::HostnameInvalid.into());
    }
    let mut plan = Plan::new(Applied::Empty);
    let mut bindings = Vec::new();
    for node_id in selected {
        let Some(Resource::Node(host)) = object_resource(reader, obj(Collection::Nodes, node_id))?
        else {
            return Err(ErrorCode::IngressNodeUnavailable.into());
        };
        let node = ingress::actor(&host);
        if !ingress::eligible(&host, project) {
            return Err(ErrorCode::IngressNodeUnavailable.into());
        }
        require_shared_ports(reader, node, &[443])?;
        bindings.push(HostnameNode {
            node,
            ready: false,
            withdrawn: false,
            grant_deadline: None,
        });
    }
    let generation = ingress::sequence(reader)?
        .checked_add(1)
        .filter(|generation| *generation <= MAX_API_INTEGER)
        .ok_or(StoreError::Corrupt)?;
    let claim = HostnameClaim {
        route,
        route_generation,
        hostname,
        generation,
        nodes: bindings,
        state: HostnameState::Pending,
        verification: None,
        proof_revision: 0,
        ordered_proof_revision: 0,
        last_failed_proof_at: None,
        order_attempt: None,
    };
    plan.outcome = Applied::HostnameStatus(status(reader, &claim)?);
    plan.put(
        RecordKey::IngressSequence,
        Record::ExecutionRevision(generation),
    );
    routes.push(route);
    plan.put(
        RecordKey::ProjectHostnames(project),
        Record::IngressRoutes(routes),
    );
    save(&mut plan, claim);
    Ok(plan)
}

fn failed_proof_cooling_down(claim: &HostnameClaim, at: Timestamp) -> bool {
    claim
        .last_failed_proof_at
        .is_some_and(|previous| at.saturating_sub(previous) < HOSTNAME_FAILED_PROOF_INTERVAL)
}

fn verify(
    reader: &impl Reader,
    at: Timestamp,
    expected: Option<Version>,
    claim: &mut HostnameClaim,
    verification: Option<HostnameVerification>,
    ownership_epoch: Version,
    plan: &mut Plan,
) -> Decision<()> {
    mutation::expect_version(claim.generation, expected)?;
    let mut proof = verification.ok_or(ErrorCode::HostnameProofStale)?;
    let verifier = mutation::current_node(reader, proof.verifier).map_err(|error| match error {
        Failure::Rejected(_) => ErrorCode::HostnameProofStale.into(),
        other => other,
    })?;
    if !verifier.cluster.roles.control
        || proof.generation != claim.generation
        || ownership_epoch != count(reader, &RecordKey::HostnameEpoch(claim.hostname.clone()))?
        || verifier.cluster.state != NodeState::Active
        || proof.observed_at > at
        || at - proof.observed_at > HOSTNAME_PROOF_MAX_AGE
        || claim
            .verification
            .is_some_and(|past| past.observed_at > proof.observed_at)
        || proof.result == HostnameProofResult::HostnameUnavailable
        || matches!(
            claim.state,
            HostnameState::Withdrawing | HostnameState::Released
        )
    {
        return Err(ErrorCode::HostnameProofStale.into());
    }
    if proof.result == HostnameProofResult::Matched && claim.state == HostnameState::Pending {
        if owner(reader, &claim.hostname)?.is_some() {
            proof.result = HostnameProofResult::HostnameUnavailable;
        } else {
            plan.put(
                RecordKey::HostnameOwner(claim.hostname.clone()),
                Record::PermanentObject(claim.route),
            );
            claim.state = HostnameState::Verified;
            for binding in &claim.nodes {
                http::index(reader, plan, binding.node, claim.route, true)?;
            }
        }
    }
    if proof.result != HostnameProofResult::Matched {
        if failed_proof_cooling_down(claim, at) {
            return Err(ErrorCode::HostnameVerificationLimited.into());
        }
        claim.last_failed_proof_at = Some(at);
    }
    claim.proof_revision = claim
        .proof_revision
        .checked_add(1)
        .ok_or(StoreError::Corrupt)?;
    claim.verification = Some(proof);
    plan.outcome = Applied::HostnameStatus(status(reader, claim)?);
    Ok(())
}

fn fresh(claim: &HostnameClaim, at: Timestamp) -> Decision<()> {
    if matches!(claim.state, HostnameState::Verified | HostnameState::Active)
        && claim.verification.is_some_and(|proof| {
            proof.result == HostnameProofResult::Matched
                && proof.observed_at <= at
                && at - proof.observed_at <= HOSTNAME_PROOF_MAX_AGE
        })
    {
        Ok(())
    } else {
        Err(ErrorCode::HostnameProofStale.into())
    }
}

fn order_times(
    reader: &impl Reader,
    scope: Option<ProjectScope>,
    now: Timestamp,
) -> Decision<Vec<Timestamp>> {
    match reader.get(&RecordKey::HostnameOrders(scope))? {
        None => Ok(Vec::new()),
        Some(Record::HostnameOrderTimes(mut times))
            if times.len() <= usize::from(MAX_HOSTNAME_ORDERS_PER_DAY) =>
        {
            times.retain(|at| now.saturating_sub(*at) < ORDER_WINDOW);
            Ok(times)
        }
        _ => Err(StoreError::Corrupt.into()),
    }
}

fn require_order_nodes(
    reader: &impl Reader,
    claim: &HostnameClaim,
    project: ProjectScope,
) -> Decision<()> {
    for binding in &claim.nodes {
        let host = mutation::current_node(reader, binding.node)?;
        if binding.withdrawn
            || !ingress::eligible(&host, project)
            || count(reader, &RecordKey::IngressFence(binding.node))? >= claim.generation
        {
            return Err(ErrorCode::IngressNodeUnavailable.into());
        }
        require_shared_ports(reader, binding.node, &WEB_PORTS)?;
    }
    Ok(())
}

fn begin_order(
    reader: &impl Reader,
    claim: &mut HostnameClaim,
    at: Timestamp,
    id: Uuid,
    plan: &mut Plan,
) -> Decision<()> {
    if id.is_nil() {
        return Err(ErrorCode::InvalidRequest.into());
    }
    if claim.order_attempt.is_some() {
        return Err(ErrorCode::HostnameOrderPending.into());
    }
    fresh(claim, at)?;
    order::require_due(reader, claim, at, id)?;
    if claim.ordered_proof_revision >= claim.proof_revision {
        return Err(ErrorCode::HostnameProofStale.into());
    }
    let limits = limits(reader)?;
    let project = ingress::route_project(claim.route)?;
    require_order_nodes(reader, claim, project)?;
    for (scope, limit, error) in [
        (
            Some(project),
            limits.project_orders_per_day,
            ErrorCode::HostnameProjectOrderLimit,
        ),
        (
            None,
            limits.installation_orders_per_day,
            ErrorCode::HostnameInstallationOrderLimit,
        ),
    ] {
        let mut times = order_times(reader, scope, at)?;
        if times.len() >= usize::from(limit) {
            return Err(error.into());
        }
        times.push(at);
        plan.put(
            RecordKey::HostnameOrders(scope),
            Record::HostnameOrderTimes(times),
        );
    }
    order::start(plan, claim, at, id);
    claim.order_attempt = Some(id);
    claim.ordered_proof_revision = claim.proof_revision;
    Ok(())
}

fn maybe_release(reader: &impl Reader, claim: &mut HostnameClaim, plan: &mut Plan) -> Decision<()> {
    if claim.state != HostnameState::Withdrawing
        || claim.order_attempt.is_some()
        || claim.nodes.iter().any(|node| !node.withdrawn)
    {
        return Ok(());
    }
    if owner(reader, &claim.hostname)? == Some(claim.route) {
        plan.put(
            RecordKey::HostnameOwner(claim.hostname.clone()),
            Record::Pruned,
        );
        plan.put(
            RecordKey::HostnameEpoch(claim.hostname.clone()),
            Record::ExecutionRevision(claim.generation),
        );
    }
    let project = ingress::route_project(claim.route)?;
    let mut routes = project_routes(reader, project)?;
    routes.retain(|other| *other != claim.route);
    plan.put(
        RecordKey::ProjectHostnames(project),
        if routes.is_empty() {
            Record::Pruned
        } else {
            Record::IngressRoutes(routes)
        },
    );
    order::retire(plan, claim);
    claim.state = HostnameState::Released;
    Ok(())
}

fn retire_node(reader: &impl Reader, binding: &mut HostnameNode, plan: &mut Plan) -> Decision<()> {
    if !binding.withdrawn {
        binding.ready = false;
        binding.withdrawn = true;
        if binding.grant_deadline.is_some() {
            adjust_count(plan, reader, RecordKey::NodeHostnames(binding.node), false)?;
        }
    }
    Ok(())
}

fn authorize_serving(
    reader: &impl Reader,
    claim: &mut HostnameClaim,
    node: NodeActor,
    deadline: Timestamp,
    plan: &mut Plan,
) -> Decision<()> {
    if !matches!(claim.state, HostnameState::Verified | HostnameState::Active) {
        return Err(ErrorCode::HostnameProofStale.into());
    }
    let now = maintenance::clock(reader)?.at;
    let host = mutation::current_node(reader, node)?;
    if !ingress::eligible(&host, ingress::route_project(claim.route)?)
        || count(reader, &RecordKey::IngressFence(node))? >= claim.generation
        || deadline <= now
        || deadline - now > INGRESS_GRANT_SECONDS
    {
        return Err(ErrorCode::IngressNodeUnavailable.into());
    }
    require_shared_ports(reader, node, &[443])?;
    extend_serving(reader, claim, node, now, deadline, plan)
}

fn extend_serving(
    reader: &impl Reader,
    claim: &mut HostnameClaim,
    node: NodeActor,
    now: Timestamp,
    deadline: Timestamp,
    plan: &mut Plan,
) -> Decision<()> {
    let binding = claim
        .nodes
        .iter_mut()
        .find(|binding| binding.node == node && !binding.withdrawn)
        .ok_or(ErrorCode::IngressClaimStale)?;
    if binding.grant_deadline.is_none() {
        adjust_count(plan, reader, RecordKey::NodeHostnames(node), true)?;
    }
    if binding
        .grant_deadline
        .is_none_or(|old_deadline| old_deadline <= now)
    {
        binding.ready = false;
        claim.state = HostnameState::Verified;
    }
    binding.grant_deadline = Some(binding.grant_deadline.unwrap_or_default().max(deadline));
    Ok(())
}

fn observe(
    reader: &impl Reader,
    identity: Identity,
    claim: &mut HostnameClaim,
    node: NodeActor,
    withdrawn: bool,
    plan: &mut Plan,
) -> Decision<()> {
    let binding = claim
        .nodes
        .iter_mut()
        .find(|binding| binding.node == node)
        .ok_or(ErrorCode::IngressClaimStale)?;
    let now = maintenance::clock(reader)?.at;
    if withdrawn {
        if binding.withdrawn {
            return Ok(());
        }
        if claim.state != HostnameState::Withdrawing
            || (matches!(identity, Identity::Internal)
                && (count(reader, &RecordKey::IngressFence(node))? < claim.generation
                    || binding
                        .grant_deadline
                        .is_some_and(|deadline| now < deadline)))
        {
            return Err(ErrorCode::IngressWithdrawalPending.into());
        }
        retire_node(reader, binding, plan)?;
    } else {
        if !matches!(claim.state, HostnameState::Verified | HostnameState::Active)
            || binding.withdrawn
            || binding
                .grant_deadline
                .is_none_or(|deadline| now >= deadline)
            || count(reader, &RecordKey::IngressFence(node))? >= claim.generation
        {
            return Err(ErrorCode::IngressClaimStale.into());
        }
        binding.ready = true;
        if claim.nodes.iter().all(|binding| {
            binding.ready
                && binding
                    .grant_deadline
                    .is_some_and(|deadline| now < deadline)
        }) {
            claim.state = HostnameState::Active;
        }
    }
    Ok(())
}

pub(super) fn confirm(
    reader: &impl Reader,
    identity: Identity,
    route: Object,
    node: NodeActor,
    generation: Version,
) -> Decision<Plan> {
    let mut claim = claim(reader, route)?
        .filter(|claim| claim.generation == generation)
        .ok_or(ErrorCode::IngressClaimStale)?;
    let mut plan = Plan::new(Applied::Empty);
    observe(reader, identity, &mut claim, node, true, &mut plan)?;
    http::index(reader, &mut plan, node, route, false)?;
    maybe_release(reader, &mut claim, &mut plan)?;
    index_order_work(&mut plan, &claim);
    save(&mut plan, claim);
    Ok(plan)
}

pub(super) fn prepare(
    reader: &impl Reader,
    identity: Identity,
    command: &CommandV2,
) -> Decision<Plan> {
    let mut plan = Plan::new(Applied::Empty);
    let (route, generation) = match &command.mutation {
        Mutation::CheckHostnameWrappingKey { check } => {
            return keys::check_wrapping_key(reader, *check)
        }
        Mutation::UpdateHostnameAcmeAccount {
            environment,
            expected_revision,
            update,
        } => {
            return keys::update_account(reader, *environment, *expected_revision, update);
        }
        Mutation::SetHostnameLimits { limits } => {
            if !(1..=MAX_INGRESS_ROUTES_PER_PROJECT).contains(&limits.project_hostnames)
                || limits.hostname_connections_per_node == 0
                || !(1..=MAX_HOSTNAME_ORDERS_PER_DAY).contains(&limits.project_orders_per_day)
                || !(1..=MAX_HOSTNAME_ORDERS_PER_DAY).contains(&limits.installation_orders_per_day)
            {
                return Err(ErrorCode::HostnameInvalid.into());
            }
            let tcp_limits = ingress::limits(reader)?;
            if limits.hostname_connections_per_node
                > tcp_limits
                    .project_connections
                    .min(tcp_limits.node_connections)
            {
                return Err(ErrorCode::HostnameConnectionLimit.into());
            }
            plan.put(RecordKey::HostnameLimits, Record::HostnameLimits(*limits));
            return Ok(plan);
        }
        Mutation::SetSharedWebListeners { node_id, listeners } => {
            return set_listeners(reader, *node_id, listeners)
        }
        Mutation::ClaimHostname {
            route,
            route_generation,
            nodes,
        } => return create(reader, *route, *route_generation, nodes),
        Mutation::VerifyHostname { route, .. }
        | Mutation::WithdrawHostname { route }
        | Mutation::RefreshHostnameProof { route, .. } => (*route, None),
        Mutation::AuthorizeHostnameServing {
            route, generation, ..
        }
        | Mutation::ObserveHostnameNode {
            route, generation, ..
        }
        | Mutation::BeginHostnameOrder {
            route, generation, ..
        }
        | Mutation::UpdateHostnameOrder {
            route, generation, ..
        }
        | Mutation::FinishHostnameOrder {
            route, generation, ..
        } => (*route, Some(*generation)),
        _ => return Err(StoreError::Corrupt.into()),
    };
    ingress::route_project(route)?;
    let mut claim = claim(reader, route)?.ok_or(ErrorCode::NotFound)?;
    if generation.is_some_and(|generation| generation != claim.generation) {
        return Err(ErrorCode::IngressClaimStale.into());
    }
    match command.mutation {
        Mutation::VerifyHostname {
            verification,
            ownership_epoch,
            ..
        } => verify(
            reader,
            command.at,
            command.if_match,
            &mut claim,
            verification,
            ownership_epoch,
            &mut plan,
        )?,
        Mutation::RefreshHostnameProof {
            verification,
            ownership_epoch,
            ..
        } => {
            if !matches!(claim.state, HostnameState::Verified | HostnameState::Active) {
                return Err(ErrorCode::HostnameProofStale.into());
            }
            verify(
                reader,
                command.at,
                Some(verification.generation),
                &mut claim,
                Some(verification),
                ownership_epoch,
                &mut plan,
            )?;
        }
        Mutation::WithdrawHostname { .. } => {
            mutation::expect_version(claim.generation, command.if_match)?;
            if claim.state != HostnameState::Released {
                claim.state = HostnameState::Withdrawing;
                for binding in &mut claim.nodes {
                    if binding.grant_deadline.is_none() {
                        retire_node(reader, binding, &mut plan)?;
                        http::index(reader, &mut plan, binding.node, route, false)?;
                    }
                }
            }
        }
        Mutation::AuthorizeHostnameServing { node, deadline, .. } => {
            authorize_serving(reader, &mut claim, node, deadline, &mut plan)?
        }
        Mutation::ObserveHostnameNode {
            node, withdrawn, ..
        } => {
            observe(reader, identity, &mut claim, node, withdrawn, &mut plan)?;
            if withdrawn {
                http::index(reader, &mut plan, node, route, false)?;
            }
        }
        Mutation::BeginHostnameOrder { attempt_id, .. } => {
            begin_order(reader, &mut claim, command.at, attempt_id, &mut plan)?
        }
        Mutation::UpdateHostnameOrder {
            attempt_id,
            expected_revision,
            ref update,
            ..
        } => {
            order::update(
                reader,
                &mut plan,
                &mut claim,
                command.at,
                attempt_id,
                expected_revision,
                update,
            )?;
        }
        Mutation::FinishHostnameOrder { attempt_id, .. } => {
            order::cancel(reader, &mut plan, &mut claim, command.at, attempt_id)?;
        }
        _ => return Err(StoreError::Corrupt.into()),
    }
    maybe_release(reader, &mut claim, &mut plan)?;
    index_order_work(&mut plan, &claim);
    save(&mut plan, claim);
    Ok(plan)
}

fn index_order_work(plan: &mut Plan, claim: &HostnameClaim) {
    let wanted = matches!(claim.state, HostnameState::Verified | HostnameState::Active)
        || (claim.state == HostnameState::Withdrawing && claim.order_attempt.is_some());
    plan.put(
        RecordKey::Subject(Subject::Object(obj(
            Collection::HostnameReconcile,
            Uuid::from_u128(claim.generation.into()),
        ))),
        if wanted {
            Record::PermanentObject(claim.route)
        } else {
            Record::Pruned
        },
    );
}

fn order_work(reader: &impl Reader, after: Option<Uuid>) -> Decision<View> {
    const PAGE: usize = 32;
    let at = maintenance::clock(reader)?.at;
    let rows = reader.objects(Collection::HostnameReconcile, after, PAGE)?;
    let next_after = if rows.len() == PAGE {
        rows.last().map(|(entry, _)| entry.id)
    } else {
        None
    };
    let mut routes = Vec::new();
    for (_, row) in rows {
        let Record::PermanentObject(route) = row else {
            return Err(StoreError::Corrupt.into());
        };
        let claim = claim(reader, route)?.ok_or(StoreError::Corrupt)?;
        if let Some(active) = claim.order_attempt {
            let order = order::order(reader, &claim)?.ok_or(StoreError::Corrupt)?;
            if order.attempt_id == active
                && (claim.state == HostnameState::Withdrawing
                    || order.state != HostnameOrderState::Creating
                    || order.authority_order.is_some()
                    || (order::creation_retry_due(&order, at)
                        && !failed_proof_cooling_down(&claim, at)))
            {
                routes.push(route);
            }
            continue;
        }
        let project = ingress::route_project(route)?;
        let limits = limits(reader)?;
        if claim.verification.is_some_and(|proof| {
            proof.result != HostnameProofResult::Matched
                && at
                    < proof
                        .observed_at
                        .saturating_add(HOSTNAME_ORDER_RETRY_SECONDS)
        }) || !order::is_due(reader, &claim, at)?
            || order_times(reader, Some(project), at)?.len()
                >= usize::from(limits.project_orders_per_day)
            || order_times(reader, None, at)?.len()
                >= usize::from(limits.installation_orders_per_day)
        {
            continue;
        }
        match require_order_nodes(reader, &claim, project) {
            Ok(()) => routes.push(route),
            Err(Failure::Rejected(_)) => continue,
            Err(error) => return Err(error),
        }
    }
    Ok(View::HostnameOrderWork { routes, next_after })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::MemoryTransaction;

    #[test]
    fn hostname_fence_releases_only_the_exact_incarnation_after_its_deadline() {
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
        let at = 100;
        let generation = 7;
        let mut tx = MemoryTransaction::default();
        for (key, value) in [
            (
                RecordKey::HostnameClaim(route),
                Record::HostnameClaim(Box::new(HostnameClaim {
                    route,
                    route_generation: 1,
                    hostname: "app.example.com".into(),
                    generation,
                    nodes: vec![HostnameNode {
                        node,
                        ready: true,
                        withdrawn: false,
                        grant_deadline: Some(at),
                    }],
                    state: HostnameState::Withdrawing,
                    verification: None,
                    proof_revision: 0,
                    ordered_proof_revision: 0,
                    last_failed_proof_at: None,
                    order_attempt: None,
                })),
            ),
            (RecordKey::NodeHostnames(node), Record::ExecutionRevision(1)),
            (
                RecordKey::HostnameOwner("app.example.com".into()),
                Record::PermanentObject(route),
            ),
            (
                RecordKey::ProjectHostnames(project),
                Record::IngressRoutes(vec![route]),
            ),
            (
                RecordKey::IngressSequence,
                Record::ExecutionRevision(generation),
            ),
        ] {
            tx.put(key, value).unwrap();
        }
        let mut fence = Plan::new(Applied::Empty);
        ingress::fence(&mut fence, &tx, node).unwrap();
        for (key, value) in fence.writes {
            tx.put(key, value).unwrap();
        }
        tx.put(
            RecordKey::Maintenance,
            Record::Maintenance(Maintenance {
                at: at - 1,
                ..Default::default()
            }),
        )
        .unwrap();
        assert!(matches!(
            confirm(&tx, Identity::Internal, route, node, generation),
            Err(Failure::Rejected(ErrorCode::IngressWithdrawalPending))
        ));
        tx.put(
            RecordKey::Maintenance,
            Record::Maintenance(Maintenance {
                at,
                ..Default::default()
            }),
        )
        .unwrap();
        let other_incarnation = NodeActor {
            incarnation: 1,
            ..node
        };
        for (actor, generation) in [(other_incarnation, generation), (node, generation - 1)] {
            assert!(matches!(
                confirm(&tx, Identity::Internal, route, actor, generation),
                Err(Failure::Rejected(ErrorCode::IngressClaimStale))
            ));
        }
        let Ok(released) = confirm(&tx, Identity::Internal, route, node, generation) else {
            panic!("fenced claim should release at the committed deadline")
        };
        for (key, value) in released.writes {
            tx.put(key, value).unwrap();
        }
        assert_eq!(owner(&tx, "app.example.com").unwrap(), None);
        assert_eq!(
            count(&tx, &RecordKey::HostnameEpoch("app.example.com".into())).unwrap(),
            generation
        );
        assert_eq!(
            claim(&tx, route).unwrap().unwrap().state,
            HostnameState::Released
        );
    }

    #[test]
    fn hostname_becomes_active_after_every_selected_node_acknowledges() {
        let project = ProjectScope {
            organisation_id: Uuid::from_u128(1),
            project_id: Uuid::from_u128(2),
        };
        let node = |id| NodeActor {
            node_id: Uuid::from_u128(id),
            incarnation: 2,
        };
        let mut claim = HostnameClaim {
            route: obj(
                Collection::Permanent {
                    project,
                    resource_kind: PermanentKind::Route,
                },
                Uuid::from_u128(3),
            ),
            route_generation: 1,
            generation: 7,
            hostname: "app.example.com".into(),
            nodes: [node(4), node(5)]
                .into_iter()
                .map(|node| HostnameNode {
                    node,
                    ready: false,
                    withdrawn: false,
                    grant_deadline: Some(11),
                })
                .collect(),
            state: HostnameState::Verified,
            verification: None,
            proof_revision: 0,
            ordered_proof_revision: 0,
            last_failed_proof_at: None,
            order_attempt: None,
        };
        let mut tx = MemoryTransaction::default();
        tx.put(
            RecordKey::Maintenance,
            Record::Maintenance(Maintenance {
                at: 10,
                ..Default::default()
            }),
        )
        .unwrap();
        let mut plan = Plan::new(Applied::Empty);
        let first = node(4);
        assert!(observe(
            &tx,
            Identity::Node(first),
            &mut claim,
            first,
            false,
            &mut plan
        )
        .is_ok());
        assert_eq!(claim.state, HostnameState::Verified);
        let unknown = node(6);
        assert!(matches!(
            observe(
                &tx,
                Identity::Node(unknown),
                &mut claim,
                unknown,
                false,
                &mut plan
            ),
            Err(Failure::Rejected(ErrorCode::IngressClaimStale))
        ));
        let second = node(5);
        assert!(observe(
            &tx,
            Identity::Node(second),
            &mut claim,
            second,
            false,
            &mut plan
        )
        .is_ok());
        assert_eq!(claim.state, HostnameState::Active);
    }

    #[test]
    fn hostname_proof_requires_an_active_control_verifier() {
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
        let verifier = NodeActor {
            node_id: Uuid::from_u128(4),
            incarnation: 1,
        };
        let mut tx = MemoryTransaction::default();
        for (control, state) in [(false, NodeState::Active), (true, NodeState::Joining)] {
            let mut node = super::super::cluster_tests::node(verifier, control);
            node.cluster.state = state;
            tx.put(
                RecordKey::Subject(Subject::Object(obj(Collection::Nodes, node.id))),
                Record::Resource(Resource::Node(node)),
            )
            .unwrap();
            let mut claim = HostnameClaim {
                route,
                route_generation: 1,
                hostname: "app.example.com".into(),
                generation: 7,
                nodes: Vec::new(),
                state: HostnameState::Pending,
                verification: None,
                last_failed_proof_at: None,
                proof_revision: 0,
                ordered_proof_revision: 0,
                order_attempt: None,
            };
            let proof = HostnameVerification {
                generation: 7,
                observed_at: 10,
                verifier,
                result: HostnameProofResult::Matched,
            };
            assert!(matches!(
                verify(
                    &tx,
                    10,
                    Some(7),
                    &mut claim,
                    Some(proof),
                    0,
                    &mut Plan::new(Applied::Empty)
                ),
                Err(Failure::Rejected(ErrorCode::HostnameProofStale))
            ));
        }
    }

    #[test]
    fn pruning_a_release_preserves_a_newer_hostname_epoch() {
        let mut tx = MemoryTransaction::default();
        let name = "app.example.com";
        let key = RecordKey::HostnameEpoch(name.into());
        for (at, generation) in [(10, 7), (15, 8)] {
            tx.put(key.clone(), Record::ExecutionRevision(generation))
                .unwrap();
            maintenance::schedule(
                &mut tx,
                vec![PruneTarget::HostnameEpoch {
                    hostname: name.into(),
                    generation,
                }],
                at,
            )
            .unwrap();
        }
        maintenance::advance(&mut tx, 15 + HOSTNAME_PROOF_MAX_AGE).unwrap();
        assert_eq!(tx.get(&key).unwrap(), Some(Record::ExecutionRevision(8)));
        maintenance::advance(&mut tx, 16 + HOSTNAME_PROOF_MAX_AGE).unwrap();
        assert_eq!(tx.get(&key).unwrap(), None);
    }

    #[test]
    fn hostname_order_window_expires_at_exactly_one_day() {
        let mut tx = MemoryTransaction::default();
        tx.put(
            RecordKey::HostnameOrders(None),
            Record::HostnameOrderTimes(vec![1, 2, 3]),
        )
        .unwrap();
        let Ok(times) = order_times(&tx, None, ORDER_WINDOW + 2) else {
            panic!("expected persisted attempts");
        };
        assert_eq!(times, vec![3]);
    }
}
