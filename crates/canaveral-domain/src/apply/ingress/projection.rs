use super::*;

pub(super) fn issue(
    reader: &impl Reader,
    identity: Identity,
    node: NodeActor,
    identity_revision: Version,
    observations: &[IngressObservation],
    challenge_ack: Option<Version>,
) -> Decision<Plan> {
    if !matches!(identity, Identity::Node(caller) if caller == node) {
        return Err(ErrorCode::Unauthenticated.into());
    }
    if observations.len() > MAX_INGRESS_OBSERVATIONS {
        return Err(ErrorCode::InvalidRequest.into());
    }
    let host = mutation::current_node(reader, node)?;
    if host.cluster.identity.revision != identity_revision {
        return Err(ErrorCode::IngressNodeUnavailable.into());
    }
    let limits = limits(reader)?;
    let allowed = addresses(reader, node)?;
    let clock = maintenance::clock(reader)?.at;
    let grant_deadline =
        issuer_deadline(clock, INGRESS_GRANT_SECONDS).ok_or(StoreError::Corrupt)?;
    let fence = revision(reader, &RecordKey::IngressFence(node))?;
    let key = RecordKey::IngressProjectionRevision(node);
    let revision = revision(reader, &key)?
        .checked_add(1)
        .ok_or(StoreError::Corrupt)?;
    let mut plan = Plan::new(Applied::Empty);
    if live_host(&host) {
        plan.put(
            RecordKey::IngressPlatform(node),
            Record::ExecutionRevision(clock.saturating_add(5)),
        );
    }
    report_observations(&mut plan, reader, node, clock, observations)?;
    let mut publications = Vec::new();
    let mut preparations = Vec::new();
    let mut candidates = Vec::new();
    let mut withdrawals = Vec::new();
    for route in routes(
        reader,
        &RecordKey::IngressNode(node),
        MAX_INGRESS_LISTENERS_PER_NODE,
    )? {
        let project = route_project(route)?;
        let mut claim = claim(reader, route)?.ok_or(StoreError::Corrupt)?;
        let attachment = claim
            .attachments
            .iter_mut()
            .find(|candidate| candidate.node == node && !candidate.withdrawn)
            .ok_or(StoreError::Corrupt)?;
        if claim.withdrawal_reason.is_some()
            || claim.generation <= fence
            || attachment.withdrawal_requested
        {
            withdrawals.push(IngressRetirement {
                route,
                generation: claim.generation,
            });
            continue;
        }
        if !eligible(&host, project) {
            attachment.withdrawal_requested = true;
            withdrawals.push(IngressRetirement {
                route,
                generation: claim.generation,
            });
            save_claim(&mut plan, claim);
            plan.put(RecordKey::IngressObservation(route, node), Record::Pruned);
            continue;
        }
        if !organisation(reader, project.organisation_id)?
            .is_some_and(|org| org.state == OrganisationState::Active)
            || !delegated(reader, project, claim.port)?
            || !attachment.addresses.iter().all(|ip| allowed.contains(ip))
        {
            continue;
        }
        let value = permanent::row(reader, route)?;
        let PermanentConfig::Route(spec) = value.spec.workload else {
            return Err(StoreError::Corrupt.into());
        };
        if value.generation != claim.route_generation
            || value.state != PermanentState::Desired
            || spec.audience != RouteAudience::Public
            || spec.listener != (RouteListener::Tcp { port: claim.port })
        {
            continue;
        }
        let Some(network) = committed_project_network(reader, project)? else {
            continue;
        };
        let Some(slice) = network
            .slices()
            .find(|slice| slice.node == node && slice.generation == attachment.slice_generation)
        else {
            continue;
        };
        if network.address(node, attachment.assignment_id) != Some(attachment.address) {
            continue;
        }
        if !slice.routed {
            preparations.push(IngressPreparation {
                listener: IngressRetirement {
                    route,
                    generation: claim.generation,
                },
                assignment_id: attachment.assignment_id,
                source: attachment.address,
                source_slice_generation: attachment.slice_generation,
            });
            if attachment
                .grant_deadline
                .is_none_or(|old| old < grant_deadline)
            {
                attachment.grant_deadline = Some(grant_deadline);
                save_claim(&mut plan, claim);
            }
            continue;
        }
        let backends = backends(reader, project, &spec.backend, &network, clock)?;
        let key = RecordKey::IngressObservation(route, node);
        if backends.is_empty() {
            plan.put(
                key,
                Record::IngressObservation {
                    observation: IngressObservation {
                        listener: IngressRetirement {
                            route,
                            generation: claim.generation,
                        },
                        state: IngressRuntimeState::NoReadyReplica,
                    },
                    until: clock.saturating_add(3),
                },
            );
        } else if matches!(reader.get(&key)?, Some(Record::IngressObservation { observation, .. })
            if observation.state == IngressRuntimeState::NoReadyReplica)
            && !plan.writes.iter().any(|(written, _)| *written == key)
        {
            plan.put(key, Record::Pruned);
        }
        let publication = IngressPublication {
            route,
            generation: claim.generation,
            port: claim.port,
            addresses: attachment.addresses.clone(),
            assignment_id: attachment.assignment_id,
            source: attachment.address,
            source_slice_generation: attachment.slice_generation,
            project_connections: 0,
            backends,
        };
        candidates.push((project, claim, publication));
    }
    candidates.sort_unstable_by_key(|(_, claim, _)| claim.generation);
    let mut listeners_remaining = usize::from(limits.node_listeners);
    candidates.retain(|(_, _, publication)| {
        if publication.addresses.len() > listeners_remaining {
            return false;
        }
        listeners_remaining -= publication.addresses.len();
        true
    });
    let shares = budget::shares(
        reader,
        node,
        candidates.iter().map(|(project, _, _)| *project),
        limits.project_connections,
        clock,
        grant_deadline,
        &mut plan,
    )?;
    for (project, mut claim, mut publication) in candidates {
        let Some(&share) = shares.get(&project) else {
            continue;
        };
        publication.project_connections = share;
        let attachment = claim
            .attachments
            .iter_mut()
            .find(|row| row.node == node && !row.withdrawn)
            .ok_or(StoreError::Corrupt)?;
        publications.push(publication);
        if attachment
            .grant_deadline
            .is_none_or(|old_deadline| old_deadline < grant_deadline)
        {
            attachment.grant_deadline = Some(grant_deadline);
            save_claim(&mut plan, claim);
        }
    }
    publications.sort_unstable_by_key(|publication| publication.route);
    withdrawals.sort_unstable_by_key(|retirement| retirement.route);
    let hostname_challenges = hostname::challenge::project(
        reader,
        &mut plan,
        &host,
        clock,
        grant_deadline,
        revision,
        challenge_ack,
    )?;
    plan.put(key, Record::ExecutionRevision(revision));
    plan.outcome = Applied::IngressProjection(Box::new(IngressProjection {
        version: INGRESS_PROJECTION_VERSION,
        node,
        revision,
        clock,
        grant_deadline,
        limits,
        publications,
        preparations,
        withdrawals,
        hostname_challenges,
    }));
    Ok(plan)
}

pub(super) fn revision(reader: &impl Reader, key: &RecordKey) -> StorageResult<Version> {
    match reader.get(key)? {
        Some(Record::ExecutionRevision(value)) => Ok(value),
        None => Ok(0),
        _ => Err(StoreError::Corrupt),
    }
}

fn backends(
    reader: &impl Reader,
    project: ProjectScope,
    backend: &RouteBackend,
    network: &ProjectNetwork,
    clock: Timestamp,
) -> Decision<Vec<IngressBackend>> {
    let RouteBackend::Service { service_id, port } = backend else {
        return Ok(Vec::new());
    };
    let object = obj(
        Collection::Permanent {
            project,
            resource_kind: PermanentKind::Service,
        },
        *service_id,
    );
    let Some(Resource::Permanent(value)) = object_resource(reader, object)? else {
        return Ok(Vec::new());
    };
    let PermanentConfig::Service(service) = &value.spec.workload else {
        return Err(StoreError::Corrupt.into());
    };
    if value.state != PermanentState::Desired {
        return Ok(Vec::new());
    }
    let Some(port) = service
        .containers
        .iter()
        .flat_map(|container| &container.ports)
        .find(|declared| &declared.name == port)
        .map(|declared| declared.port)
    else {
        return Ok(Vec::new());
    };
    let mut backends = Vec::new();
    for replica in 0..service.replicas {
        let Some((work, valid_until)) =
            permanent::service::ready_replica(reader, object, replica, &value, service, clock)?
        else {
            continue;
        };
        let node = work.node();
        let assignment = permanent_assignment(object, replica);
        let Some(address) = network.address(node, assignment) else {
            continue;
        };
        let Some(slice) = network
            .slices()
            .find(|slice| slice.node == node && slice.routed)
        else {
            continue;
        };
        if !remote_service::eligible(&mutation::current_node(reader, node)?, project) {
            continue;
        }
        backends.push(IngressBackend {
            permit: work.permit.id,
            node,
            slice_generation: slice.generation,
            slice_base: slice.base,
            address,
            port,
            valid_until,
        });
    }
    Ok(backends)
}

fn report_observations(
    plan: &mut Plan,
    reader: &impl Reader,
    node: NodeActor,
    clock: Timestamp,
    observations: &[IngressObservation],
) -> Decision<()> {
    for &observation in observations {
        if observation.state == IngressRuntimeState::NoReadyReplica {
            return Err(ErrorCode::InvalidRequest.into());
        }
        let IngressRetirement { route, generation } = observation.listener;
        let Some(claim) = claim(reader, route)? else {
            continue;
        };
        if claim.generation != generation || claim.withdrawal_reason.is_some() {
            continue;
        }
        let Some(deadline) = claim
            .attachments
            .iter()
            .find(|row| row.node == node && !row.withdrawn)
            .and_then(|row| row.grant_deadline)
        else {
            continue;
        };
        let until = deadline.min(clock.saturating_add(3));
        if until > clock {
            plan.put(
                RecordKey::IngressObservation(route, node),
                Record::IngressObservation { observation, until },
            );
        }
    }
    Ok(())
}

pub(super) fn observed_reason(
    reader: &impl Reader,
    claim: &IngressClaim,
) -> Decision<Option<IngressReason>> {
    let now = maintenance::clock(reader)?.at;
    let mut available = false;
    let mut no_ready = false;
    for attachment in claim
        .attachments
        .iter()
        .filter(|row| !row.withdrawn && !row.withdrawal_requested)
    {
        if matches!(reader.get(&RecordKey::IngressFence(attachment.node))?,
            Some(Record::ExecutionRevision(through)) if through >= claim.generation)
        {
            continue;
        }
        let Some(Record::IngressObservation { observation, until }) =
            reader.get(&RecordKey::IngressObservation(claim.route, attachment.node))?
        else {
            continue;
        };
        if until <= now || observation.listener.generation != claim.generation {
            continue;
        }
        match observation.state {
            IngressRuntimeState::Listening => available = true,
            IngressRuntimeState::NoReadyReplica => no_ready = true,
            IngressRuntimeState::ListenerAddressInUse => {
                return Ok(Some(IngressReason::ListenerAddressInUse))
            }
            IngressRuntimeState::DescriptorLimitInsufficient => {
                return Ok(Some(IngressReason::DescriptorLimitInsufficient))
            }
            IngressRuntimeState::ProjectConnectionShareExhausted => {
                return Ok(Some(IngressReason::ProjectConnectionShareExhausted))
            }
            IngressRuntimeState::NodeConnectionLimitExhausted => {
                return Ok(Some(IngressReason::NodeConnectionLimitExhausted))
            }
        }
    }
    Ok(available
        .then_some(IngressReason::Serving)
        .or_else(|| no_ready.then_some(IngressReason::NoReadyReplica)))
}
