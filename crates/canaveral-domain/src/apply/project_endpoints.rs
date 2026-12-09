use super::*;

pub(super) fn read(
    reader: &impl Reader,
    identity: Identity,
    consumer: PermanentWork,
) -> Decision<View> {
    let Identity::Node(actor) = identity else {
        return Err(ErrorCode::Unauthenticated.into());
    };
    // Binds a discovery read to its caller: control passes the authenticated
    // host, which reads only through one of its own executions.
    if actor != consumer.node() {
        return Err(ErrorCode::PermanentReportAuthority.into());
    }
    let Collection::Permanent {
        resource_kind: PermanentKind::Service,
        project,
    } = consumer.object.collection
    else {
        return Err(ErrorCode::NotFound.into());
    };
    if !remote_service::eligible(&mutation::current_node(reader, actor)?, project) {
        return Err(ErrorCode::NotFound.into());
    }
    let execution = permanent::execution(reader, identity, consumer.object, consumer.replica)?;
    if execution.permit != Some(consumer.permit) || !execution.runnable {
        return Err(ErrorCode::NotFound.into());
    }
    let network = committed_project_network(reader, project)?.ok_or(ErrorCode::NotFound)?;
    if network
        .address(
            actor,
            permanent_assignment(consumer.object, consumer.replica),
        )
        .is_none()
    {
        return Err(ErrorCode::NotFound.into());
    }
    let clock = maintenance::clock(reader)?.at;
    let mut endpoints = Vec::new();
    for (node, assignment) in network.assignments() {
        let Some(Record::PermanentReservation(held)) =
            reader.get(&RecordKey::PermanentReservation(assignment))?
        else {
            return Err(StoreError::Corrupt.into());
        };
        if held.node != node
            || held.object.collection != consumer.object.collection
            || permanent_assignment(held.object, held.replica) != assignment
        {
            return Err(StoreError::Corrupt.into());
        }
        let value = permanent::row(reader, held.object)?;
        let PermanentConfig::Service(service) = &value.spec.workload else {
            return Err(StoreError::Corrupt.into());
        };
        let Some((work, valid_until)) = permanent::service::ready_replica(
            reader,
            held.object,
            held.replica,
            &value,
            service,
            clock,
        )?
        else {
            continue;
        };
        if work.node() != node
            || work.generation() != held.generation
            || !remote_service::eligible(&mutation::current_node(reader, node)?, project)
        {
            continue;
        }
        let address = network
            .address(node, assignment)
            .ok_or(StoreError::Corrupt)?;
        endpoints.push(ProjectEndpoint {
            service_id: held.object.id,
            replica: held.replica,
            permit: work.permit.id,
            address,
            valid_until,
        });
    }
    endpoints.sort_unstable_by_key(|row| (row.service_id, row.replica));
    Ok(View::ProjectEndpoints(ProjectEndpointSnapshot {
        version: 1,
        project,
        revision: reader.change_bounds()?.1,
        clock,
        slices: network.slices().filter(|slice| !slice.empty).collect(),
        endpoints,
    }))
}
