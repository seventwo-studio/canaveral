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

/// Probe results travel on the same per-execution report channel as running
/// samples, so missing probe evidence cannot be detected faster than missing
/// running evidence. A shorter lifetime would only let a healthy replica
/// with a short interval lapse between reports. Failed probes still withdraw
/// readiness as soon as they reach the failure threshold.
fn probe_lifetime(check: &HealthCheck) -> Timestamp {
    (3 * Timestamp::from(check.interval_seconds) + Timestamp::from(check.timeout_seconds))
        .max(SERVICE_OBSERVATION_STALE_SECONDS)
}

fn observation_deadline(at: Timestamp) -> Option<Timestamp> {
    issuer_deadline(at, SERVICE_OBSERVATION_STALE_SECONDS)
}

fn probe_deadline(at: Timestamp, check: &HealthCheck) -> Option<Timestamp> {
    issuer_deadline(at, probe_lifetime(check))
}

fn valid_until(service: &ServiceSpec, health: &Health, now: Timestamp) -> Option<Timestamp> {
    let mut deadline = observation_deadline(health.observed_at)?;
    for (container, probe) in service.containers.iter().zip(&health.probes) {
        if let Some(check) = &container.health_check {
            if !probe.ready {
                return None;
            }
            deadline = deadline.min(probe_deadline(probe.at, check)?);
        }
    }
    (deadline > now).then_some(deadline)
}

fn ready(service: &ServiceSpec, health: &Health, now: Timestamp) -> bool {
    valid_until(service, health, now).is_some()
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
    if !runs(reader, object)?.get(&permit.id).is_some_and(running)
        || !ready(
            service,
            &health(reader, permit)?,
            maintenance::clock(reader)?.at,
        )
    {
        return Err(ErrorCode::PermanentReportStale.into());
    }
    Ok(())
}

pub(super) fn observe(
    plan: &mut Plan,
    reader: &impl Reader,
    value: Option<&PermanentResource>,
    work: PermanentWork,
    sample: PermanentObservation,
    repeated: bool,
) -> StorageResult<Option<(bool, bool)>> {
    let running = sample.state == (PermanentObservationState::Running { ready: true });
    let now = maintenance::clock(reader)?.at;
    // The per-permit health record also holds the committed time of the
    // latest accepted lifecycle sample, for VMs and cleanup runs too, so a
    // repeated sample is accepted at most once per committed second.
    let mut state = health(reader, work.permit)?;
    if repeated && state.observed_at == now {
        return Ok(None);
    }
    let Some(PermanentConfig::Service(service)) = value.map(|value| &value.spec.workload) else {
        state.observed_at = now;
        save(plan, work.permit, state);
        // A cleanup run outlives its resource and has no readiness to keep.
        return Ok(Some((running && value.is_some(), false)));
    };
    let before = ready(service, &state, now);
    if !running || observation_deadline(state.observed_at).is_none_or(|deadline| now >= deadline) {
        reset_probes(&mut state);
    }
    state.observed_at = now;
    save(plan, work.permit, state);
    let after = running && ready(service, &state, now);
    Ok(Some((after, running && before != after)))
}

fn reset_probes(state: &mut Health) {
    for probe in &mut state.probes {
        *probe = Probe {
            sequence: probe.sequence,
            at: probe.at,
            ..Probe::default()
        };
    }
}

pub(super) fn needs_refresh(
    reader: &impl Reader,
    value: &PermanentResource,
    permit: Option<ReportPermit>,
    runs: &[PermanentRun],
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
    Ok(!runs
        .iter()
        .find(|run| run.work.permit.id == permit.id)
        .is_some_and(running)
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
    if observation_deadline(state.observed_at).is_none_or(|deadline| now >= deadline) {
        return Err(ErrorCode::PermanentReportStale.into());
    }
    let before = ready(service, &state, now);
    let probe = &mut state.probes[index];
    // A ready probe can accumulate failures until it withdraws readiness.
    // Once unready, it cannot recover or spend more of this tick's budget.
    let withdrawal = !report.passed && probe.ready && probe.failures < check.failure_threshold;
    if report.sequence <= probe.sequence || (probe.sequence != 0 && probe.at >= now && !withdrawal)
    {
        return Err(ErrorCode::PermanentReportStale.into());
    }
    if probe_deadline(probe.at, check).is_none_or(|deadline| now >= deadline) {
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
    // A host sends a probe result in place of a running sample, only while
    // its running receipt for this exact execution is current. The result
    // therefore also refreshes the running observation. It cannot revive a
    // lapsed one: that was refused above and needs a running sample first.
    state.observed_at = now;
    let after = ready(service, &state, now);
    save(plan, work.permit, state);
    project_ready(plan, value, work, after, before != after)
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
        project_ready(plan, value, work, false, false)?;
    }
    Ok(())
}

fn project_ready(
    plan: &mut Plan,
    value: &mut PermanentResource,
    work: PermanentWork,
    ready: bool,
    endpoint_changed: bool,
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
    let status_changed = report.state != state;
    if status_changed {
        report.state = state;
        report.sequence = report
            .sequence
            .checked_add(1)
            .filter(|sequence| *sequence <= MAX_API_INTEGER)
            .ok_or(StoreError::Corrupt)?;
    }
    if status_changed || endpoint_changed {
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
    if !node.cluster.roles.control || consumer.is_some() {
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
        let Some((work, valid_until)) =
            ready_replica(reader, object, replica, &value, service, now)?
        else {
            continue;
        };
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
                valid_until,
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

pub(in crate::apply) fn ready_replica(
    reader: &impl Reader,
    object: Object,
    replica: u16,
    value: &PermanentResource,
    service: &ServiceSpec,
    now: Timestamp,
) -> Decision<Option<(PermanentWork, Timestamp)>> {
    if replica >= service.replicas {
        return Ok(None);
    }
    let Some(permit) = report_permit(reader, object, replica)? else {
        return Ok(None);
    };
    match mutation::current_node(reader, permit.node) {
        Ok(_) => {}
        Err(Failure::Rejected(_)) => return Ok(None),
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
        || !value
            .observed
            .iter()
            .any(|report| report.permit_id == permit.id && report.state == ReplicaState::Ready)
    {
        return Ok(None);
    }
    Ok(valid_until(service, &health(reader, permit)?, now).map(|until| (work, until)))
}
