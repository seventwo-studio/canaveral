use super::*;

fn current_certificate(
    reader: &impl Reader,
    claim: &HostnameClaim,
    clock: Timestamp,
) -> StorageResult<Option<HostnameCertificate>> {
    Ok(order::certificate(reader, claim)?.filter(|certificate| {
        certificate.lifetime.not_before <= clock && clock < certificate.lifetime.expires_at
    }))
}

pub(in crate::apply) fn participants(
    reader: &impl Reader,
    project: ProjectScope,
    clock: Timestamp,
) -> Decision<Vec<NodeActor>> {
    let mut nodes = Vec::new();
    for route in project_routes(reader, project)? {
        let claim = claim(reader, route)?.ok_or(StoreError::Corrupt)?;
        if !matches!(claim.state, HostnameState::Verified | HostnameState::Active)
            || current_certificate(reader, &claim, clock)?.is_none()
        {
            continue;
        }
        for binding in &claim.nodes {
            if binding.withdrawn {
                continue;
            }
            if let Some(Resource::Node(host)) =
                object_resource(reader, obj(Collection::Nodes, binding.node.node_id))?
            {
                if ingress::actor(&host) == binding.node
                    && challenge::addresses_for(reader, &claim, &host, &[443])?.is_some()
                {
                    nodes.push(binding.node);
                }
            }
        }
    }
    Ok(nodes)
}

pub(in crate::apply) fn project(
    reader: &impl Reader,
    plan: &mut Plan,
    host: &Node,
    clock: Timestamp,
) -> Decision<Vec<(ProjectScope, HostnameHttpsGrant)>> {
    let node = ingress::actor(host);
    let mut grants = Vec::new();
    if !reservation(reader, node.node_id)?
        .is_some_and(|(actor, listeners)| actor == node && listeners.ports.contains(&443))
    {
        return Ok(grants);
    }
    let hostname_connections = limits(reader)?.hostname_connections_per_node;
    for route in http::routes(reader, plan, node)? {
        let Some(Record::HostnameClaim(claim)) =
            plan.get(reader, &RecordKey::HostnameClaim(route))?
        else {
            return Err(StoreError::Corrupt.into());
        };
        let Some(addresses) = challenge::addresses_for(reader, &claim, host, &[443])? else {
            continue;
        };
        let Some(certificate) = current_certificate(reader, &claim, clock)? else {
            continue;
        };
        grants.push((
            ingress::route_project(route)?,
            HostnameHttpsGrant {
                listener: IngressRetirement {
                    route,
                    generation: claim.generation,
                },
                hostname: claim.hostname.clone(),
                addresses,
                certificate,
                hostname_connections,
                project_connections: 0,
            },
        ));
    }
    Ok(grants)
}

pub(in crate::apply) fn authorize(
    reader: &impl Reader,
    plan: &mut Plan,
    route: Object,
    node: NodeActor,
    clock: Timestamp,
    grant_deadline: Timestamp,
) -> Decision<()> {
    let Some(Record::HostnameClaim(mut claim)) =
        plan.get(reader, &RecordKey::HostnameClaim(route))?
    else {
        return Err(StoreError::Corrupt.into());
    };
    extend_serving(reader, &mut claim, node, clock, grant_deadline, plan)?;
    save(plan, *claim);
    Ok(())
}
