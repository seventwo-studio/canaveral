use super::*;

// Keep an empty row once initialized so a node scans older claims only once.
pub(super) fn index(
    reader: &impl Reader,
    plan: &mut Plan,
    node: NodeActor,
    route: Object,
    add: bool,
) -> StorageResult<()> {
    let key = RecordKey::NodeHostnameRoutes(node);
    match plan.get(reader, &key)? {
        None => Ok(()),
        Some(Record::IngressRoutes(mut routes)) => {
            match (routes.binary_search(&route), add) {
                (Err(index), true) => routes.insert(index, route),
                (Ok(index), false) => {
                    routes.remove(index);
                }
                _ => return Ok(()),
            }
            plan.put(key, Record::IngressRoutes(routes));
            Ok(())
        }
        _ => Err(StoreError::Corrupt),
    }
}

pub(super) fn routes(
    reader: &impl Reader,
    plan: &mut Plan,
    node: NodeActor,
) -> StorageResult<Vec<Object>> {
    let key = RecordKey::NodeHostnameRoutes(node);
    match plan.get(reader, &key)? {
        Some(Record::IngressRoutes(routes)) => Ok(routes),
        None => {
            // Part B already indexed verified claims for order reconciliation.
            let mut routes = Vec::new();
            let mut after = None;
            loop {
                let page = reader.objects(Collection::HostnameReconcile, after, 32)?;
                for (_, row) in &page {
                    let Record::PermanentObject(route) = row else {
                        return Err(StoreError::Corrupt);
                    };
                    let claim = claim(reader, *route)?.ok_or(StoreError::Corrupt)?;
                    if claim
                        .nodes
                        .iter()
                        .any(|binding| binding.node == node && !binding.withdrawn)
                    {
                        routes.push(*route);
                    }
                }
                if page.len() < 32 {
                    break;
                }
                after = page.last().map(|(entry, _)| entry.id);
            }
            routes.sort_unstable();
            plan.put(key, Record::IngressRoutes(routes.clone()));
            Ok(routes)
        }
        _ => Err(StoreError::Corrupt),
    }
}

pub(in crate::apply) fn project(
    reader: &impl Reader,
    plan: &mut Plan,
    host: &Node,
    clock: Timestamp,
    grant_deadline: Timestamp,
    withdrawals: &mut Vec<IngressRetirement>,
) -> Decision<Vec<HostnameHttpGrant>> {
    let node = ingress::actor(host);
    let mut grants = Vec::new();
    if !has_node_grants(reader, node)?
        && !reservation(reader, node.node_id)?
            .is_some_and(|(actor, listeners)| actor == node && listeners.ports.contains(&80))
    {
        return Ok(grants);
    }
    for route in routes(reader, plan, node)? {
        // Challenge projection can already have extended this claim's grant.
        let Some(Record::HostnameClaim(mut claim)) =
            plan.get(reader, &RecordKey::HostnameClaim(route))?
        else {
            return Err(StoreError::Corrupt.into());
        };
        let listener = IngressRetirement {
            route,
            generation: claim.generation,
        };
        if claim.state == HostnameState::Withdrawing {
            if withdrawals.len() < usize::from(MAX_INGRESS_LISTENERS_PER_NODE)
                && claim.nodes.iter().any(|binding| {
                    binding.node == node && !binding.withdrawn && binding.grant_deadline.is_some()
                })
            {
                withdrawals.push(listener);
            }
            continue;
        }
        let Some(addresses) = challenge::addresses_for(reader, &claim, host, &[80])? else {
            continue;
        };
        extend_serving(reader, &mut claim, node, clock, grant_deadline, plan)?;
        grants.push(HostnameHttpGrant {
            listener,
            hostname: claim.hostname.clone(),
            addresses,
        });
        save(plan, *claim);
    }
    Ok(grants)
}
