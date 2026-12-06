use super::*;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Health {
    observed_at: Timestamp,
    probes: [Probe; MAX_SERVICE_CONTAINERS],
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
struct Probe {
    sequence: Version,
    at: Timestamp,
    passes: u8,
    failures: u8,
    ready: bool,
}

fn health(reader: &impl Reader, permit: ReportPermit) -> StorageResult<Health> {
    match reader.get(&RecordKey::ServiceHealth(permit.id))? {
        None => Ok(Health::default()),
        Some(Record::ServiceHealth(health)) => Ok(*health),
        _ => Err(StoreError::Corrupt),
    }
}

fn save(plan: &mut Plan, permit: ReportPermit, health: Health) {
    plan.put(
        RecordKey::ServiceHealth(permit.id),
        Record::ServiceHealth(Box::new(health)),
    );
}

fn probe_lifetime(check: &HealthCheck) -> Timestamp {
    3 * Timestamp::from(check.interval_seconds) + Timestamp::from(check.timeout_seconds)
}

fn ready(service: &ServiceSpec, health: &Health, now: Timestamp) -> bool {
    now.saturating_sub(health.observed_at) < SERVICE_OBSERVATION_STALE_SECONDS
        && service
            .containers
            .iter()
            .zip(&health.probes)
            .all(|(container, probe)| {
                container.health_check.as_ref().is_none_or(|check| {
                    probe.ready && now.saturating_sub(probe.at) < probe_lifetime(check)
                })
            })
}

pub(super) fn running(run: &PermanentRun) -> bool {
    run.first_dispatch.is_some()
        && !run.retiring
        && run.hold.is_none()
        && run.sample.is_some_and(|sample| {
            sample.state == (PermanentObservationState::Running { ready: true })
        })
}

pub(super) fn require_ready(
    reader: &impl Reader,
    object: Object,
    value: &PermanentResource,
    permit: ReportPermit,
) -> Decision<()> {
    let PermanentConfig::Service(service) = &value.spec.workload else {
        return Ok(());
    };
    if service
        .containers
        .iter()
        .any(|container| container.health_check.is_some())
        && (!runs(reader, object)?.get(&permit.id).is_some_and(running)
            || !ready(
                service,
                &health(reader, permit)?,
                maintenance::clock(reader)?.at,
            ))
    {
        return Err(ErrorCode::PermanentReportStale.into());
    }
    Ok(())
}

pub(super) fn observe(
    plan: &mut Plan,
    reader: &impl Reader,
    value: &PermanentResource,
    work: PermanentWork,
    sample: PermanentObservation,
) -> StorageResult<bool> {
    let PermanentConfig::Service(service) = &value.spec.workload else {
        return Ok(matches!(
            sample.state,
            PermanentObservationState::Running { ready: true }
        ));
    };
    let now = maintenance::clock(reader)?.at;
    let mut state = health(reader, work.permit)?;
    let running = sample.state == (PermanentObservationState::Running { ready: true });
    if running {
        if now.saturating_sub(state.observed_at) >= SERVICE_OBSERVATION_STALE_SECONDS {
            reset_probes(&mut state);
        }
        state.observed_at = now;
    } else {
        reset_probes(&mut state);
    }
    save(plan, work.permit, state);
    Ok(running && ready(service, &state, now))
}

fn reset_probes(state: &mut Health) {
    for probe in &mut state.probes {
        *probe = Probe {
            sequence: probe.sequence,
            ..Probe::default()
        };
    }
}

pub(super) fn needs_refresh(
    reader: &impl Reader,
    value: &PermanentResource,
    permit: Option<ReportPermit>,
    runs: &BTreeMap<Version, PermanentRun>,
) -> StorageResult<bool> {
    let (PermanentConfig::Service(service), Some(permit)) = (&value.spec.workload, permit) else {
        return Ok(false);
    };
    if !value
        .observed
        .iter()
        .any(|entry| entry.permit_id == permit.id && entry.state == ReplicaState::Ready)
    {
        return Ok(false);
    }
    Ok(!runs.get(&permit.id).is_some_and(running)
        || !ready(
            service,
            &health(reader, permit)?,
            maintenance::clock(reader)?.at,
        ))
}

pub(super) fn report(
    plan: &mut Plan,
    reader: &impl Reader,
    value: &mut PermanentResource,
    work: PermanentWork,
    report: ServiceProbeReport,
) -> Decision<()> {
    let PermanentConfig::Service(service) = &value.spec.workload else {
        return Err(ErrorCode::InvalidRequest.into());
    };
    let index = usize::from(report.container);
    let check = service
        .containers
        .get(index)
        .and_then(|container| container.health_check.as_ref())
        .ok_or(ErrorCode::InvalidRequest)?;
    if report.version != 1 || !(1..=MAX_API_INTEGER).contains(&report.sequence) {
        return Err(ErrorCode::InvalidRequest.into());
    }
    let view = execution(
        reader,
        Identity::Node(work.node()),
        work.object,
        work.replica,
    )?;
    if view.permit != Some(work.permit)
        || !view.runnable
        || !view.runs.iter().any(|run| run.work == work && running(run))
    {
        return Err(ErrorCode::PermanentReportStale.into());
    }
    let now = maintenance::clock(reader)?.at;
    let mut state = health(reader, work.permit)?;
    if now.saturating_sub(state.observed_at) >= SERVICE_OBSERVATION_STALE_SECONDS {
        return Err(ErrorCode::PermanentReportStale.into());
    }
    let probe = &mut state.probes[index];
    if report.sequence <= probe.sequence {
        return Err(ErrorCode::PermanentReportStale.into());
    }
    if now.saturating_sub(probe.at) >= probe_lifetime(check) {
        *probe = Probe::default();
    }
    probe.sequence = report.sequence;
    probe.at = now;
    if report.passed {
        probe.passes = probe.passes.saturating_add(1).min(check.success_threshold);
        probe.failures = 0;
        probe.ready |= probe.passes >= check.success_threshold;
    } else {
        probe.passes = 0;
        probe.failures = probe
            .failures
            .saturating_add(1)
            .min(check.failure_threshold);
        probe.ready &= probe.failures < check.failure_threshold;
    }
    let ready = ready(service, &state, now);
    save(plan, work.permit, state);
    project_ready(plan, value, work, ready)
}

pub(super) fn refresh(
    plan: &mut Plan,
    reader: &impl Reader,
    value: &mut PermanentResource,
    work: PermanentWork,
) -> Decision<()> {
    let view = execution(
        reader,
        Identity::Node(work.node()),
        work.object,
        work.replica,
    )?;
    if view.permit != Some(work.permit) {
        return Err(ErrorCode::PermanentReportStale.into());
    }
    if view.refresh_service_readiness {
        project_ready(plan, value, work, false)?;
    }
    Ok(())
}

fn project_ready(
    plan: &mut Plan,
    value: &mut PermanentResource,
    work: PermanentWork,
    ready: bool,
) -> Decision<()> {
    let state = if ready {
        ReplicaState::Ready
    } else {
        ReplicaState::NotReady
    };
    let Some(report) = value.observed.iter_mut().find(|report| {
        report.permit_id == work.permit.id
            && matches!(report.state, ReplicaState::Ready | ReplicaState::NotReady)
    }) else {
        return Ok(());
    };
    if report.state != state {
        report.state = state;
        report.sequence = report
            .sequence
            .checked_add(1)
            .filter(|sequence| *sequence <= MAX_API_INTEGER)
            .ok_or(StoreError::Corrupt)?;
        publish(plan, work.object, value.clone())?;
    }
    Ok(())
}

pub(in crate::apply) fn endpoints(
    reader: &impl Reader,
    identity: Identity,
    object: Object,
    consumer: Option<PermanentWork>,
    after: Option<ServiceEndpointCursor>,
    limit: u16,
) -> Decision<View> {
    let Collection::Permanent {
        resource_kind: PermanentKind::Service,
        project,
    } = object.collection
    else {
        return Err(ErrorCode::NotFound.into());
    };
    let limit = page_size(limit)?;
    let Identity::Node(actor) = identity else {
        return Err(ErrorCode::Unauthenticated.into());
    };
    let node = mutation::current_node(reader, actor)?;
    if node.cluster.state != NodeState::Active {
        return Err(ErrorCode::Forbidden.into());
    }
    if !node.cluster.roles.control {
        let work = consumer
            .filter(|work| {
                work.node() == actor && work.object.collection.project() == Some(project)
            })
            .ok_or(ErrorCode::NotFound)?;
        let view = execution(reader, identity, work.object, work.replica)?;
        if view.permit != Some(work.permit) || !view.runnable {
            return Err(ErrorCode::NotFound.into());
        }
    }
    let value = row(reader, object)?;
    let PermanentConfig::Service(service) = &value.spec.workload else {
        return Err(StoreError::Corrupt.into());
    };
    let now = maintenance::clock(reader)?.at;
    let mut ports: Vec<_> = service
        .containers
        .iter()
        .flat_map(|container| &container.ports)
        .collect();
    ports.sort_by_key(|port| port.port);
    let mut items = Vec::new();
    let mut next_after = None;
    let mut more = false;
    'replicas: for replica in 0..service.replicas {
        let Some(permit) = report_permit(reader, object, replica)? else {
            continue;
        };
        // A stale incarnation is ineligible, even if its final probe is still fresh.
        match mutation::current_node(reader, permit.node) {
            Ok(_) => {}
            Err(Failure::Rejected(_)) => continue,
            Err(error) => return Err(error),
        }
        let view = execution(reader, Identity::Node(permit.node), object, replica)?;
        let work = PermanentWork {
            object,
            replica,
            permit,
        };
        if !view.runnable
            || view.volumes.access != VolumeAccess::Ready
            || !view.runs.iter().any(|run| run.work == work && running(run))
            || !ready(service, &health(reader, permit)?, now)
            || !value
                .observed
                .iter()
                .any(|report| report.permit_id == permit.id && report.state == ReplicaState::Ready)
        {
            continue;
        }
        for port in &ports {
            let cursor = ServiceEndpointCursor {
                replica,
                port: port.port,
            };
            if Some(cursor) <= after {
                continue;
            }
            if items.len() == limit {
                more = true;
                break 'replicas;
            }
            next_after = Some(cursor);
            items.push(ServiceEndpoint {
                service_id: value.id,
                service_name: format!("svc-{}", value.id),
                replica_name: format!("svc-{}-{replica}", value.id),
                port_name: port.name.clone(),
                port: port.port,
                assignment_id: permanent_assignment(object, replica),
                execution: work,
            });
        }
    }
    Ok(View::ServiceEndpoints(ServiceEndpointPage {
        revision: reader.change_bounds()?.1,
        clock: now,
        next_after: if more { next_after } else { None },
        items,
    }))
}
