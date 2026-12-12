use super::*;

pub(super) fn index(
    reader: &impl Reader,
    plan: &mut Plan,
    claim: &HostnameClaim,
    add: bool,
) -> Decision<()> {
    for binding in &claim.nodes {
        let key = RecordKey::NodeHostnameChallenges(binding.node);
        let mut routes = ingress::routes(reader, &key, MAX_HOSTNAME_ORDERS_PER_DAY)?;
        if add {
            if routes.len() == usize::from(MAX_HOSTNAME_ORDERS_PER_DAY) {
                return Err(ErrorCode::HostnameInstallationOrderLimit.into());
            }
            routes.push(claim.route);
        } else {
            routes.retain(|route| *route != claim.route);
        }
        plan.put(
            key,
            if routes.is_empty() {
                Record::Pruned
            } else {
                Record::IngressRoutes(routes)
            },
        );
    }
    Ok(())
}

pub(super) fn addresses(
    reader: &impl Reader,
    claim: &HostnameClaim,
    host: &Node,
) -> Decision<Option<Vec<IpAddr>>> {
    addresses_for(reader, claim, host, &WEB_PORTS)
}

pub(super) fn addresses_for(
    reader: &impl Reader,
    claim: &HostnameClaim,
    host: &Node,
    ports: &[u16],
) -> Decision<Option<Vec<IpAddr>>> {
    let actor = ingress::actor(host);
    let project = ingress::route_project(claim.route)?;
    if !matches!(claim.state, HostnameState::Verified | HostnameState::Active)
        || !claim
            .nodes
            .iter()
            .any(|binding| binding.node == actor && !binding.withdrawn)
        || !ingress::eligible(host, project)
        || count(reader, &RecordKey::IngressFence(actor))? >= claim.generation
        || owner(reader, &claim.hostname)? != Some(claim.route)
        || !organisation(reader, project.organisation_id)?
            .is_some_and(|org| org.state == OrganisationState::Active)
    {
        return Ok(None);
    }
    let Some((reserved, listeners)) = reservation(reader, actor.node_id)? else {
        return Ok(None);
    };
    let allowed = ingress::addresses(reader, actor)?;
    Ok((reserved == actor
        && ports.iter().all(|port| listeners.ports.contains(port))
        && !listeners.addresses.is_empty()
        && listeners
            .addresses
            .iter()
            .all(|address| allowed.contains(address)))
    .then_some(listeners.addresses))
}

pub(super) fn acknowledged(
    reader: &impl Reader,
    claim: &HostnameClaim,
    challenge: &HostnameOrderChallenge,
    at: Timestamp,
) -> Decision<bool> {
    for binding in &claim.nodes {
        let Some(Resource::Node(host)) =
            object_resource(reader, obj(Collection::Nodes, binding.node.node_id))?
        else {
            return Ok(false);
        };
        if ingress::actor(&host) != binding.node
            || addresses(reader, claim, &host)?.is_none()
            || !challenge.grants.iter().any(|grant| {
                grant.node == binding.node
                    && grant.identity_revision == host.cluster.identity.revision
                    && at < grant.acknowledged_until
            })
        {
            return Ok(false);
        }
    }
    Ok(!claim.nodes.is_empty())
}

pub(in crate::apply) fn project(
    reader: &impl Reader,
    plan: &mut Plan,
    host: &Node,
    clock: Timestamp,
    grant_deadline: Timestamp,
    revision: Version,
    acknowledgement: Option<Version>,
) -> Decision<Vec<HostnameChallengeGrant>> {
    let node = ingress::actor(host);
    let identity_revision = host.cluster.identity.revision;
    let mut projected = Vec::new();
    if !ingress::live_host(host) {
        return Ok(projected);
    }
    for route in ingress::routes(
        reader,
        &RecordKey::NodeHostnameChallenges(node),
        MAX_HOSTNAME_ORDERS_PER_DAY,
    )? {
        let mut claim = claim(reader, route)?.ok_or(StoreError::Corrupt)?;
        let Some(addresses) = addresses(reader, &claim, host)? else {
            continue;
        };
        let mut order = order::order(reader, &claim)?.ok_or(StoreError::Corrupt)?;
        if claim.order_attempt != Some(order.attempt_id)
            || !matches!(
                order.state,
                HostnameOrderState::ChallengePublished | HostnameOrderState::ChallengeAnswered
            )
        {
            return Err(StoreError::Corrupt.into());
        }
        if order.state == HostnameOrderState::ChallengePublished
            && order::challenge_expired(&order, clock)
        {
            continue;
        }
        let challenge = order.challenge.as_mut().ok_or(StoreError::Corrupt)?;
        let previous = challenge.grants.iter().position(|grant| grant.node == node);
        let acknowledged_until = previous
            .map(|index| &challenge.grants[index])
            .filter(|grant| grant.identity_revision == identity_revision)
            .map_or(0, |grant| {
                if acknowledgement == Some(grant.projection) && clock < grant.offered_until {
                    grant.offered_until
                } else {
                    grant.acknowledged_until
                }
            });
        let receipt = HostnameChallengeReceipt {
            node,
            identity_revision,
            projection: revision,
            offered_until: clock.saturating_add(HOSTNAME_CHALLENGE_FRESH_SECONDS),
            acknowledged_until,
        };
        match previous {
            Some(index) => challenge.grants[index] = receipt,
            None => challenge.grants.push(receipt),
        }
        projected.push(HostnameChallengeGrant {
            listener: IngressRetirement {
                route,
                generation: claim.generation,
            },
            attempt_id: order.attempt_id,
            hostname: claim.hostname.clone(),
            addresses,
            response: challenge.response.clone(),
        });
        let binding = claim
            .nodes
            .iter_mut()
            .find(|binding| binding.node == node)
            .ok_or(StoreError::Corrupt)?;
        if binding.grant_deadline.is_none() {
            adjust_count(plan, reader, RecordKey::NodeHostnames(node), true)?;
        }
        binding.grant_deadline = Some(
            binding
                .grant_deadline
                .unwrap_or_default()
                .max(grant_deadline),
        );
        order::save(plan, &claim, order);
        save(plan, claim);
    }
    Ok(projected)
}
