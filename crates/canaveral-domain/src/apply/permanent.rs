use super::*;
use std::collections::{BTreeMap, BTreeSet};

pub(super) mod service;

const MAX_TRACKED_RUNS: usize = 64;

pub(super) fn usage(
    reader: &impl Reader,
    scope: EphemeralScope,
) -> StorageResult<EphemeralCapacity> {
    match reader.get(&RecordKey::PermanentUsage(scope))? {
        None => Ok(EphemeralCapacity::default()),
        Some(Record::PermanentUsage(value)) => Ok(value),
        _ => Err(StoreError::Corrupt),
    }
}

pub(super) fn total_held(
    reader: &impl Reader,
    scope: EphemeralScope,
    ephemeral: EphemeralCapacity,
) -> StorageResult<EphemeralCapacity> {
    Ok(combine(ephemeral, usage(reader, scope)?))
}

fn combine(left: EphemeralCapacity, right: EphemeralCapacity) -> EphemeralCapacity {
    EphemeralCapacity {
        count: left.count.saturating_add(right.count),
        resources: left.resources.add(right.resources),
    }
}

fn update_quota(
    plan: &mut Plan,
    reader: &impl Reader,
    project: ProjectScope,
    before: Option<&PermanentSpec>,
    after: Option<&PermanentSpec>,
) -> Decision<()> {
    for scope in EphemeralScope::for_project(project) {
        let used = usage(reader, scope)?;
        let before_charge = before.map_or_else(EphemeralCapacity::default, PermanentSpec::charge);
        let after_charge = after.map_or_else(EphemeralCapacity::default, PermanentSpec::charge);
        let new = combine(
            EphemeralCapacity {
                count: used
                    .count
                    .checked_sub(before_charge.count)
                    .ok_or(StoreError::Corrupt)?,
                resources: used
                    .resources
                    .subtract(before_charge.resources)
                    .map_err(|_| StoreError::Corrupt)?,
            },
            after_charge,
        );
        if let Some(after) = after {
            let limits = ephemeral::policy(reader, scope)?;
            let held = ephemeral::usage(reader, scope)?.held;
            let previous = combine(used, held);
            let ceiling = EphemeralCapacity {
                count: limits.held.count.max(previous.count),
                resources: limits.held.resources.component_max(previous.resources),
            };
            let max_size = before
                .filter(|old| old.replica_count() >= after.replica_count())
                .map_or(limits.max_size, |old| {
                    limits.max_size.component_max(old.replica_resources())
                });
            if !combine(new, held).fits(ceiling)
                || after.replica_resources().shortage(max_size).is_some()
            {
                return Err(ErrorCode::PermanentQuota.into());
            }
        }
        plan.put(
            RecordKey::PermanentUsage(scope),
            if new.count == 0 {
                Record::Pruned
            } else {
                Record::PermanentUsage(new)
            },
        );
    }
    Ok(())
}

pub(super) fn path(
    object: Object,
    method: &'static str,
    action: Action,
) -> Decision<mutation::Access> {
    let Collection::Permanent {
        project,
        resource_kind: kind,
    } = object.collection
    else {
        return Err(ErrorCode::InvalidRequest.into());
    };
    let suffix = if action == Action::ManagePermanent {
        "/management"
    } else {
        ""
    };
    Ok(mutation::Access {
        action,
        target: if method == "PUT" && suffix.is_empty() {
            Target::Project(project)
        } else {
            Target::Object(object)
        },
        method: Some(method),
        path: format!(
            "/organisations/{}/projects/{}/{}/{}{}",
            project.organisation_id,
            project.project_id,
            kind.path(),
            object.id,
            suffix,
        ),
    })
}

pub(super) fn internal_path(object: Object, action: &str) -> Decision<mutation::Access> {
    let mut access = path(object, "INTERNAL", Action::Internal)?;
    access.path.push('/');
    access.path.push_str(action);
    Ok(access)
}

pub(super) fn row(reader: &impl Reader, object: Object) -> Decision<PermanentResource> {
    match required(reader, object)? {
        Resource::Permanent(value) => Ok(*value),
        _ => Err(StoreError::Corrupt.into()),
    }
}

pub(super) fn report_permit(
    reader: &impl Reader,
    object: Object,
    replica: u16,
) -> StorageResult<Option<ReportPermit>> {
    match reader.get(&RecordKey::PermanentPermit(object, replica))? {
        None => Ok(None),
        Some(Record::PermanentPermit(permit)) => Ok(Some(permit)),
        _ => Err(StoreError::Corrupt),
    }
}

fn replica_span(
    reader: &impl Reader,
    object: Object,
    value: &PermanentResource,
) -> StorageResult<u16> {
    match reader.get(&RecordKey::ServiceReplicaSpan(object))? {
        None => Ok(value.spec.replica_count()),
        Some(Record::ServiceReplicaSpan(span))
            if span > value.spec.replica_count() && span <= MAX_SERVICE_REPLICAS =>
        {
            Ok(span)
        }
        _ => Err(StoreError::Corrupt),
    }
}

pub(super) fn retiring_replica(
    reader: &impl Reader,
    object: Object,
    value: &PermanentResource,
) -> StorageResult<Option<u16>> {
    let span = replica_span(reader, object, value)?;
    Ok((span > value.spec.replica_count()).then_some(span - 1))
}

fn confirmed(
    reader: &impl Reader,
    object: Object,
    value: &PermanentResource,
    replica: u16,
) -> Decision<bool> {
    if reader
        .get(&RecordKey::AssignmentNode(permanent_assignment(
            object, replica,
        )))?
        .is_some()
    {
        return Ok(false);
    }
    confirmed_stop(reader, object, value, replica)
}

fn confirmed_stop(
    reader: &impl Reader,
    object: Object,
    value: &PermanentResource,
    replica: u16,
) -> Decision<bool> {
    let Some(permit) = report_permit(reader, object, replica)? else {
        return Ok(true);
    };
    if value.observed.iter().any(|report| {
        report.replica == replica
            && report.permit_id == permit.id
            && report.state == ReplicaState::Stopped
    }) {
        return Ok(true);
    }
    Ok(
        execution_revision(reader, RecordKey::PermanentFence(permit.node))? >= permit.id
            || reader
                .get(&RecordKey::PermanentExecutionFence(permit.id))?
                .is_some(),
    )
}

pub(super) fn ensure_permanent_stopped(reader: &impl Reader, workload: Uuid) -> Decision<()> {
    if let Some(Record::PermanentReservation(reservation)) =
        reader.get(&RecordKey::PermanentReservation(workload))?
    {
        let resource = row(reader, reservation.object)?;
        if let Some(permit) = report_permit(reader, reservation.object, reservation.replica)? {
            storage::ensure_detached(reader, permit)?;
        }
        if !confirmed_stop(reader, reservation.object, &resource, reservation.replica)? {
            return Err(ErrorCode::PermanentBusy.into());
        }
    }
    Ok(())
}

fn execution_revision(reader: &impl Reader, key: RecordKey) -> StorageResult<Version> {
    match reader.get(&key)? {
        None => Ok(0),
        Some(Record::ExecutionRevision(revision)) => Ok(revision),
        _ => Err(StoreError::Corrupt),
    }
}

/// A committed fencing hold records positive evidence for permits issued
/// to this incarnation up to this point. Later resets cannot erase it.
pub(super) fn fence(plan: &mut Plan, reader: &impl Reader, node: NodeActor) -> StorageResult<()> {
    let through = execution_revision(reader, RecordKey::PermanentPermitSequence)?;
    plan.put(
        RecordKey::PermanentFence(node),
        Record::ExecutionRevision(through),
    );
    Ok(())
}

fn ensure_unbound(
    plan: &mut Plan,
    reader: &impl Reader,
    object: Object,
    value: &PermanentResource,
    first: u16,
) -> Decision<()> {
    for replica in first..value.spec.replica_count() {
        if !confirmed(reader, object, value, replica)? {
            return Err(ErrorCode::PermanentBusy.into());
        }
        if let Some(permit) = report_permit(reader, object, replica)? {
            plan.put(
                RecordKey::PermanentExecutionFence(permit.id),
                Record::Pruned,
            );
        }
        plan.put(RecordKey::PermanentPermit(object, replica), Record::Pruned);
        plan.put(RecordKey::RemoteProgress(object, replica), Record::Pruned);
        plan.put(RecordKey::PermanentRestart(object, replica), Record::Pruned);
        plan.put(
            RecordKey::ServiceRestartStreak(object, replica),
            Record::Pruned,
        );
    }
    Ok(())
}

fn validate_spec(
    kind: PermanentKind,
    spec: &PermanentSpec,
    manager: PermanentManager,
) -> Decision<()> {
    if kind != spec.kind() || !manager.enabled() {
        return Err(ErrorCode::InvalidRequest.into());
    }
    Ok(spec.validate()?)
}

fn active_host(reader: &impl Reader, actor: NodeActor) -> Decision<Node> {
    let node = mutation::current_node(reader, actor).map_err(|err| match err {
        Failure::Rejected(_) => Failure::Rejected(ErrorCode::PermanentReportAuthority),
        other => other,
    })?;
    if node.cluster.state != NodeState::Active || node.cluster.placement.fenced {
        return Err(ErrorCode::PermanentReportAuthority.into());
    }
    Ok(node)
}

fn reservation_for_permit(
    reader: &impl Reader,
    object: Object,
    value: &PermanentResource,
    replica: u16,
    node: &Node,
) -> Decision<Option<Version>> {
    if let Some(request) = value.spec.placement_for(value.project, node) {
        let id = permanent_assignment(object, replica);
        if matches!(reader.get(&RecordKey::PermanentReservation(id))?,
            Some(Record::PermanentReservation(reservation))
                if reservation.generation != value.generation || reservation.node.node_id != node.id
                    || reservation.node.incarnation != node.cluster.incarnation)
        {
            return Err(ErrorCode::PermanentReportAuthority.into());
        }
        if !matches!(reader.get(&RecordKey::AssignmentNode(id))?, Some(Record::AssignmentNode(owner)) if owner == node.id)
        {
            return Err(ErrorCode::PermanentReportAuthority.into());
        }
        let ledger = mutation::node_ledger(reader, node.id)?;
        if !ledger.reservations.get(&id).is_some_and(|reservation| {
            reservation.bucket == Bucket::Permanent
                && reservation.organisation_id == request.organisation_id
                && node
                    .cluster
                    .tenancy
                    .permits(reservation.organisation_id, reservation.workload_kind)
                && reservation.role == request.role
                && reservation.architecture == request.architecture
                && reservation.workload_kind == request.workload_kind
                && reservation.resources == request.resources
        }) {
            return Err(ErrorCode::PermanentReportAuthority.into());
        }
        let revision = execution_revision(reader, RecordKey::AssignmentRevision(id))?;
        if revision == 0 {
            return Err(ErrorCode::PermanentReportAuthority.into());
        }
        return Ok(Some(revision));
    } else if !node.cluster.roles.host.contains(&HostRole::Ingress)
        || !node
            .cluster
            .tenancy
            .permits(Some(value.project.organisation_id), WorkloadKind::General)
    {
        return Err(ErrorCode::PermanentReportAuthority.into());
    }
    Ok(None)
}

fn conditions(value: &PermanentResource) -> Vec<PermanentCondition> {
    use PermanentConditionType::*;
    let mut result = BTreeSet::new();
    if matches!(value.spec.workload, PermanentConfig::Route(_)) {
        result.insert(PublicationPending);
    }
    if value.state == PermanentState::Deleting {
        result.insert(DeletionPending);
    }
    if value.drift.is_some() {
        result.insert(ManagementDrift);
    }
    let current = value
        .observed
        .iter()
        .filter(|report| report.generation == value.generation);
    if current.clone().count() < usize::from(value.spec.replica_count()) {
        result.insert(ReadinessPending);
    }
    for report in &value.observed {
        match report.state {
            ReplicaState::Uncertain => {
                result.insert(HostUncertain);
            }
            ReplicaState::NotReady | ReplicaState::Stopped
                if report.generation == value.generation =>
            {
                result.insert(NotReady);
            }
            ReplicaState::Starting if report.generation == value.generation => {
                result.insert(ReadinessPending);
            }
            _ => {}
        }
    }
    result
        .into_iter()
        .map(PermanentConditionType::condition)
        .collect()
}

fn reconcile_key(object: Object) -> RecordKey {
    RecordKey::Subject(Subject::Object(obj(
        Collection::PermanentReconcile,
        permanent_assignment(object, 0),
    )))
}

pub(super) fn protection(
    reader: &impl Reader,
    object: Object,
) -> StorageResult<PermanentProtection> {
    match reader.get(&RecordKey::PermanentProtection(object))? {
        None => Ok(PermanentProtection::Local),
        Some(Record::PermanentProtection(value)) => Ok(value),
        _ => Err(StoreError::Corrupt),
    }
}

pub(super) fn drain(plan: &mut Plan, reader: &impl Reader, node: NodeActor) -> StorageResult<()> {
    let through = execution_revision(reader, RecordKey::PermanentPermitSequence)?;
    plan.put(
        RecordKey::PermanentDrain(node),
        Record::ExecutionRevision(through),
    );
    Ok(())
}

fn runs(reader: &impl Reader, object: Object) -> StorageResult<BTreeMap<Version, PermanentRun>> {
    match reader.get(&RecordKey::PermanentRuns(object))? {
        None => Ok(BTreeMap::new()),
        Some(Record::PermanentRuns(value)) => {
            let count = value.len();
            let runs: BTreeMap<_, _> = value
                .into_iter()
                .map(|run| (run.work.permit.id, run))
                .collect();
            if count > MAX_TRACKED_RUNS
                || runs.len() != count
                || runs.values().any(|run| run.work.object != object)
            {
                return Err(StoreError::Corrupt);
            }
            Ok(runs)
        }
        _ => Err(StoreError::Corrupt),
    }
}

pub(super) fn track_offer(
    plan: &mut Plan,
    reader: &impl Reader,
    work: PermanentWork,
) -> Decision<()> {
    let mut tracked = runs(reader, work.object)?;
    if tracked.len() >= MAX_TRACKED_RUNS
        || tracked.values().any(|run| run.work.replica == work.replica)
    {
        return Err(ErrorCode::PermanentBusy.into());
    }
    tracked.insert(
        work.permit.id,
        PermanentRun {
            work,
            retiring: false,
            first_dispatch: None,
            hold: None,
            resolution: None,
            sample: None,
            exit: None,
        },
    );
    plan.put(run_key(work), Record::PermanentWork(work));
    plan.put(
        RecordKey::PermanentRuns(work.object),
        Record::PermanentRuns(tracked.into_values().collect()),
    );
    Ok(())
}

pub(super) fn retire_refused_remote_run(
    plan: &mut Plan,
    reader: &impl Reader,
    value: &mut PermanentResource,
    work: PermanentWork,
) -> Decision<()> {
    let mut tracked = runs(reader, work.object)?;
    let run = tracked
        .get_mut(&work.permit.id)
        .filter(|run| {
            run.work == work
                && run.sample.is_none()
                && matches!(run.hold, None | Some(PermanentHold::Start))
        })
        .ok_or(ErrorCode::PermanentReportStale)?;
    run.retiring = true;
    run.hold = None;
    run.resolution = Some(PermanentResolution::Absent);
    let message = format!("Replica {}, permit {}", work.replica, work.permit.id);
    value.conditions.retain(|condition| {
        !PermanentHold::is_start_reason(&condition.reason)
            || condition.message.as_deref() != Some(message.as_str())
    });
    plan.put(
        RecordKey::PermanentRuns(work.object),
        Record::PermanentRuns(tracked.into_values().collect()),
    );
    Ok(())
}

pub(super) fn clean_retired_remote_run(
    plan: &mut Plan,
    reader: &impl Reader,
    mut value: PermanentResource,
    work: PermanentWork,
    receipt: Option<RemoteProgress>,
) -> Decision<()> {
    if let Some(RemoteProgress {
        sequence,
        result: RemoteResult::Exited { .. },
        ..
    }) = receipt
    {
        let run = runs(reader, work.object)?;
        if run
            .get(&work.permit.id)
            .is_some_and(|run| run.resolution != Some(PermanentResolution::Absent))
        {
            if retire_absent_remote_run(plan, reader, &mut value, work, sequence, true)? {
                publish(plan, work.object, value)?;
            }
            return Ok(());
        }
    }
    let change = if receipt.is_some() {
        RunChange::Update(PermanentRunUpdate::Cleaned)
    } else {
        RunChange::CleanUnstarted
    };
    change_run(plan, reader, &mut value, work, change)?;
    storage::ensure_detached(reader, work.permit)?;
    plan.put(
        RecordKey::PermanentPermit(work.object, work.replica),
        Record::Pruned,
    );
    publish(plan, work.object, value)
}

fn run_key(work: PermanentWork) -> RecordKey {
    RecordKey::Subject(Subject::Object(obj(
        Collection::PermanentRuns { node: work.node() },
        Uuid::from_u128(work.permit.id.into()),
    )))
}

fn validate_report(
    reader: &impl Reader,
    object: Object,
    value: &PermanentResource,
    actor: NodeActor,
    permit: ReportPermit,
    report: &ReplicaReport,
) -> Decision<()> {
    let stopped = report.state == ReplicaState::Stopped;
    if report.generation != permit.generation
        || report.replica >= replica_span(reader, object, value)?
        || (!stopped && report.replica >= value.spec.replica_count())
        || !(1..=MAX_API_INTEGER).contains(&report.sequence)
        || (!stopped
            && (value.state == PermanentState::Deleting || report.generation != value.generation))
    {
        return Err(ErrorCode::PermanentReportStale.into());
    }
    if !stopped {
        active_host(reader, actor)?;
    }
    if !stopped
        && (execution_revision(reader, RecordKey::PermanentFence(actor))? >= permit.id
            || execution_revision(reader, RecordKey::PermanentDrain(actor))? >= permit.id
            || runs(reader, object)?
                .get(&permit.id)
                .is_some_and(|run| run.retiring)
            || reader
                .get(&RecordKey::PermanentExecutionFence(permit.id))?
                .is_some())
    {
        return Err(ErrorCode::PermanentReportAuthority.into());
    }
    if stopped != report.stop_evidence.is_some() || report.restarts > report.exits {
        return Err(ErrorCode::InvalidRequest.into());
    }
    if let Some(revision) = permit.reservation_revision.filter(|_| !stopped) {
        let id = permanent_assignment(object, report.replica);
        if execution_revision(reader, RecordKey::AssignmentRevision(id))? != revision
            || reader.get(&RecordKey::AssignmentNode(id))?
                != Some(Record::AssignmentNode(actor.node_id))
        {
            return Err(ErrorCode::PermanentReportAuthority.into());
        }
    }
    if value.observed.iter().any(|before| {
        before.replica == report.replica
            && before.permit_id == report.permit_id
            && (report.sequence <= before.sequence
                || report.exits < before.exits
                || report.restarts < before.restarts
                || (before.state == ReplicaState::Stopped && !stopped))
    }) {
        return Err(ErrorCode::PermanentReportStale.into());
    }
    Ok(())
}

fn project_report(value: &mut PermanentResource, report: ReplicaReport) {
    match value
        .observed
        .binary_search_by_key(&report.replica, |item| item.replica)
    {
        Ok(index) => value.observed[index] = report,
        Err(index) => value.observed.insert(index, report),
    }
}

pub(super) fn restart_blocked(
    reader: &impl Reader,
    object: Object,
    replica: u16,
    generation: Version,
) -> StorageResult<bool> {
    match reader.get(&RecordKey::PermanentRestart(object, replica))? {
        None => Ok(false),
        Some(Record::PermanentRestart(restart)) => Ok(restart.generation == generation
            && match restart.retry_at {
                Some(at) => maintenance::clock(reader)?.at < at,
                None => true,
            }),
        _ => Err(StoreError::Corrupt),
    }
}

/// Whether the restart policy declined another execution of this slot at
/// this generation. Unlike a timed back-off, nothing at this generation
/// reuses the slot's reservation.
pub(super) fn restart_suppressed(
    reader: &impl Reader,
    object: Object,
    replica: u16,
    generation: Version,
) -> StorageResult<bool> {
    match reader.get(&RecordKey::PermanentRestart(object, replica))? {
        None => Ok(false),
        Some(Record::PermanentRestart(restart)) => {
            Ok(restart.generation == generation && restart.retry_at.is_none())
        }
        _ => Err(StoreError::Corrupt),
    }
}

fn restart_reserved(
    reader: &impl Reader,
    object: Object,
    replica: u16,
    value: &PermanentResource,
) -> StorageResult<bool> {
    Ok(value.spec.kind() == PermanentKind::Service
        && matches!(reader.get(&RecordKey::PermanentRestart(object, replica))?,
            Some(Record::PermanentRestart(restart)) if restart.generation == value.generation && restart.retry_at.is_some()))
}

fn record_exit_restart(
    plan: &mut Plan,
    reader: &impl Reader,
    work: PermanentWork,
    exit: PermanentExit,
    service: bool,
) -> StorageResult<()> {
    let count = if service {
        let key = RecordKey::ServiceRestartStreak(work.object, work.replica);
        let count = match reader.get(&key)? {
            Some(Record::ServiceRestartStreak { generation, count })
                if generation == work.generation() =>
            {
                count.saturating_add(1)
            }
            Some(Record::ServiceRestartStreak { .. }) | None => 1,
            _ => return Err(StoreError::Corrupt),
        };
        plan.put(
            key,
            Record::ServiceRestartStreak {
                generation: work.generation(),
                count,
            },
        );
        count
    } else {
        exit.count
    };
    plan.put(
        RecordKey::PermanentRestart(work.object, work.replica),
        Record::PermanentRestart(PermanentRestart {
            generation: work.generation(),
            retry_at: PermanentExit { count, ..exit }.restart_deadline(),
        }),
    );
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ExitObservation {
    Member,
    RemoteReplica,
    PromoteCommitted,
}

fn accept_observation(
    plan: &mut Plan,
    reader: &impl Reader,
    value: &mut PermanentResource,
    run: &mut PermanentRun,
    sample: PermanentObservation,
    exit_observation: ExitObservation,
) -> Decision<(bool, bool)> {
    use PermanentObservationState::*;
    let work = run.work;
    let current = report_permit(reader, work.object, work.replica)? == Some(work.permit);
    let previous = value
        .observed
        .iter()
        .find(|report| report.permit_id == work.permit.id);
    if !(1..=MAX_API_INTEGER).contains(&sample.sequence)
        || run.sample.is_some_and(|last| {
            sample.sequence < last.sequence
                || (sample.sequence == last.sequence
                    && exit_observation != ExitObservation::PromoteCommitted)
        })
    {
        return Err(ErrorCode::PermanentReportStale.into());
    }
    let sample = if matches!(sample.state, Indeterminate { .. }) {
        let exits = run
            .sample
            .map_or(0, |last| last.exits)
            .max(previous.map_or(0, |last| last.exits));
        let restarts = run
            .sample
            .map_or(0, |last| last.restarts)
            .max(previous.map_or(0, |last| last.restarts));
        PermanentObservation {
            exits,
            restarts,
            ..sample
        }
    } else {
        sample
    };
    if sample.restarts > sample.exits
        || run
            .sample
            .is_some_and(|last| sample.exits < last.exits || sample.restarts < last.restarts)
        || previous.is_some_and(|last| sample.exits < last.exits || sample.restarts < last.restarts)
    {
        return Err(ErrorCode::PermanentReportStale.into());
    }
    let resolution = match sample.state {
        Running { .. } => Some(PermanentResolution::Running),
        Stopped
        | Exited {
            container: None, ..
        } => Some(PermanentResolution::Stopped),
        Absent => Some(PermanentResolution::Absent),
        Exited {
            container: Some(_), ..
        }
        | Indeterminate { .. } => None,
    };
    let repeated = run.sample.is_some_and(|last| {
        last.state == sample.state
            && (!matches!(sample.state, Absent | Stopped)
                || last.uncertain_if_live == sample.uncertain_if_live)
            && match sample.state {
                Indeterminate { reason }
                | Exited {
                    pending_hold: Some(reason),
                    ..
                } => run.hold == Some(reason) && run.resolution.is_none(),
                _ => resolution.is_none_or(|resolution| {
                    run.hold.is_none() && run.resolution == Some(resolution)
                }),
            }
    });
    let Some((ready, endpoint_changed)) =
        service::observe(plan, reader, value, work, sample, repeated)?
    else {
        return Ok((false, false));
    };
    if let Indeterminate { reason } = sample.state {
        run.sample = Some(sample);
        run.hold = Some(reason);
        run.resolution = None;
        return Ok((false, false));
    }

    let live = current && !run.retiring;
    if live {
        if let Exited {
            container, failed, ..
        } = sample.state
        {
            let restarts = |policy| {
                policy == RestartPolicy::Always || (policy == RestartPolicy::OnFailure && failed)
            };
            let restart = match (&value.spec.workload, container) {
                (PermanentConfig::Vm(_), None) => true,
                (PermanentConfig::Service(service), Some(index)) => {
                    let member = service
                        .containers
                        .get(usize::from(index))
                        .ok_or(ErrorCode::InvalidRequest)?;
                    if exit_observation == ExitObservation::RemoteReplica {
                        service
                            .containers
                            .iter()
                            .any(|member| restarts(member.restart_policy))
                    } else {
                        restarts(member.restart_policy)
                    }
                }
                _ => return Err(ErrorCode::InvalidRequest.into()),
            };
            if sample.exits == 0 {
                return Err(ErrorCode::PermanentReportStale.into());
            }
            if run.exit.is_none_or(|exit| exit.count != sample.exits) {
                run.exit = Some(PermanentExit {
                    count: sample.exits,
                    observed_at: maintenance::clock(reader)?.at,
                    restart,
                });
            }
        }
        // Once the engine runs again, its previous exit no longer justifies
        // treating later absence as completion of that exit.
        if matches!(sample.state, Running { .. }) {
            run.exit = None;
        }
    }
    let service = value.spec.kind() == PermanentKind::Service;
    let retire_after_exit = live
        && run.exit.is_some_and(|exit| {
            exit.count == sample.exits
                && (sample.state == Absent
                    || (service
                        && exit.restart
                        && run.hold.is_none()
                        && matches!(
                            sample.state,
                            Exited {
                                pending_hold: None,
                                ..
                            }
                        )))
        });
    if retire_after_exit {
        let exit = run.exit.ok_or(StoreError::Corrupt)?;
        record_exit_restart(plan, reader, work, exit, service)?;
        run.retiring = true;
    }

    let state = match sample.state {
        Absent if current && run.retiring => Some(ReplicaState::Stopped),
        Running { .. } if live => Some(if ready {
            ReplicaState::Ready
        } else {
            ReplicaState::NotReady
        }),
        Exited { .. } if live => Some(ReplicaState::NotReady),
        Absent | Stopped if live && sample.uncertain_if_live => Some(ReplicaState::Uncertain),
        _ => None,
    };
    let changed = state.is_some_and(|state| {
        previous.is_none_or(|last| {
            last.state != state
                || last.exits != sample.exits
                || last.restarts != sample.restarts
                || (state == ReplicaState::Stopped
                    && last.stop_evidence != Some(StopEvidence::AbsenceConfirmed))
        })
    });
    if let Some(state) = state {
        let report = ReplicaReport {
            permit_id: work.permit.id,
            replica: work.replica,
            generation: work.generation(),
            sequence: previous.map_or(1, |last| last.sequence.saturating_add(1)),
            exits: sample.exits,
            restarts: sample.restarts,
            state,
            stop_evidence: (state == ReplicaState::Stopped)
                .then_some(StopEvidence::AbsenceConfirmed),
        };
        validate_report(
            reader,
            work.object,
            value,
            work.node(),
            work.permit,
            &report,
        )?;
        if changed {
            project_report(value, report);
        }
    }
    if state == Some(ReplicaState::Stopped) {
        storage::mark_stopped(plan, reader, work)?;
    }
    // A definite observation clears a matching hold only after all report
    // checks pass. Both updates are published by the same transaction plan.
    if let Exited {
        pending_hold: Some(reason),
        ..
    } = sample.state
    {
        run.hold = Some(reason);
        run.resolution = None;
    } else {
        if resolution.is_some() {
            run.hold = None;
        }
        run.resolution = resolution;
    }
    run.sample = Some(sample);
    Ok((changed, live && endpoint_changed))
}

fn unobserved(run: &PermanentRun, resource: &PermanentResource) -> bool {
    run.first_dispatch.is_none()
        && run.sample.is_none()
        && !resource
            .observed
            .iter()
            .any(|report| report.permit_id == run.work.permit.id)
}

/// A remote host proved stop, destroy and detach of this exact execution
/// or supplied a committed exit receipt that already proves the same cleanup.
/// One plan retires the run and records its absence.
pub(super) fn retire_absent_remote_run(
    plan: &mut Plan,
    reader: &impl Reader,
    value: &mut PermanentResource,
    work: PermanentWork,
    sequence: Version,
    promote_committed_exit: bool,
) -> Decision<bool> {
    change_run(
        plan,
        reader,
        value,
        work,
        RunChange::RetireAbsent {
            sequence,
            promote_committed_exit,
        },
    )
}

enum RunChange {
    Update(PermanentRunUpdate),
    RemoteExit(PermanentObservation),
    CleanUnstarted,
    RetireAbsent {
        sequence: Version,
        promote_committed_exit: bool,
    },
}

fn update_run(
    plan: &mut Plan,
    reader: &impl Reader,
    value: &mut PermanentResource,
    work: PermanentWork,
    update: PermanentRunUpdate,
) -> Decision<bool> {
    change_run(plan, reader, value, work, RunChange::Update(update))
}

fn change_run(
    plan: &mut Plan,
    reader: &impl Reader,
    value: &mut PermanentResource,
    work: PermanentWork,
    change: RunChange,
) -> Decision<bool> {
    let key = RecordKey::PermanentRuns(work.object);
    let mut runs = runs(reader, work.object)?;
    let before = runs.get(&work.permit.id).copied();
    if let Some(run) = before {
        if run.work != work {
            return Err(ErrorCode::PermanentReportAuthority.into());
        }
    } else if !matches!(change, RunChange::Update(PermanentRunUpdate::Track { .. }))
        || report_permit(reader, work.object, work.replica)? != Some(work.permit)
    {
        return Err(ErrorCode::PermanentReportAuthority.into());
    }
    let mut report_changed = false;
    let mut freshness_changed = false;
    let mut run = before.unwrap_or(PermanentRun {
        work,
        retiring: false,
        first_dispatch: None,
        hold: None,
        resolution: None,
        sample: None,
        exit: None,
    });
    let exit_observation = match change {
        RunChange::RemoteExit(_) => ExitObservation::RemoteReplica,
        RunChange::RetireAbsent {
            promote_committed_exit: true,
            ..
        } => ExitObservation::PromoteCommitted,
        _ => ExitObservation::Member,
    };
    let update = match change {
        RunChange::Update(update) => update,
        RunChange::RemoteExit(sample) => {
            // A remote exit receipt follows confirmed host cleanup. A
            // generic engine exit sample need not prove whole-replica stop.
            if run.hold == Some(PermanentHold::Start) {
                run.hold = None;
            }
            PermanentRunUpdate::Observe(sample)
        }
        RunChange::CleanUnstarted => {
            if !unobserved(&run, value) || run.hold.is_some() {
                return Err(ErrorCode::PermanentBusy.into());
            }
            run.retiring = true;
            PermanentRunUpdate::Cleaned
        }
        RunChange::RetireAbsent { sequence, .. } => {
            if exit_observation == ExitObservation::PromoteCommitted {
                if !run.sample.is_some_and(|sample| {
                    sample.sequence == sequence
                        && matches!(
                            sample.state,
                            PermanentObservationState::Exited {
                                container: Some(_),
                                pending_hold: None,
                                ..
                            }
                        )
                }) {
                    return Err(ErrorCode::PermanentReportStale.into());
                }
                if !run.retiring
                    && value.state == PermanentState::Desired
                    && value.generation == work.generation()
                {
                    let exit = run.exit.ok_or(StoreError::Corrupt)?;
                    record_exit_restart(plan, reader, work, exit, true)?;
                }
            }
            let reported = value
                .observed
                .iter()
                .find(|report| report.permit_id == work.permit.id);
            run.retiring = true;
            run.resolution = None;
            PermanentRunUpdate::Observe(PermanentObservation {
                sequence,
                exits: run
                    .sample
                    .map_or(0, |last| last.exits)
                    .max(reported.map_or(0, |last| last.exits)),
                restarts: run
                    .sample
                    .map_or(0, |last| last.restarts)
                    .max(reported.map_or(0, |last| last.restarts)),
                state: PermanentObservationState::Absent,
                uncertain_if_live: false,
            })
        }
    };
    let after = match update {
        PermanentRunUpdate::Track { retiring } => {
            if before.is_none() {
                if runs.len() >= MAX_TRACKED_RUNS {
                    return Err(ErrorCode::PermanentBusy.into());
                }
                plan.put(run_key(work), Record::PermanentWork(work));
            }
            if retiring && !run.retiring {
                run.retiring = true;
                run.resolution = None;
            }
            Some(run)
        }
        PermanentRunUpdate::MarkDispatched {
            operation_id,
            unstarted,
        } => {
            if run.hold.is_some() || operation_id.is_nil() {
                return Err(ErrorCode::PermanentReportStale.into());
            }
            if !run.retiring {
                let view = execution(
                    reader,
                    Identity::Node(work.node()),
                    work.object,
                    work.replica,
                )?;
                if !view.runnable
                    || view.volumes.access != VolumeAccess::Ready
                    || (unstarted && !unobserved(&run, value))
                {
                    return Err(ErrorCode::PermanentReportStale.into());
                }
            } else if unstarted {
                return Err(ErrorCode::PermanentReportStale.into());
            }
            run.first_dispatch.get_or_insert(operation_id);
            Some(run)
        }
        PermanentRunUpdate::Hold(reason) => {
            run.hold = Some(reason);
            run.resolution = None;
            Some(run)
        }
        PermanentRunUpdate::Observe(sample) => {
            (report_changed, freshness_changed) =
                accept_observation(plan, reader, value, &mut run, sample, exit_observation)?;
            Some(run)
        }
        PermanentRunUpdate::Resolve(resolution) => {
            if resolution != PermanentResolution::Operator {
                return Err(ErrorCode::InvalidRequest.into());
            }
            run.hold = None;
            run.resolution = Some(resolution);
            Some(run)
        }
        PermanentRunUpdate::Cleaned => {
            let unstarted = unobserved(&run, value);
            if !run.retiring
                || run.hold.is_some()
                || (!unstarted && run.resolution != Some(PermanentResolution::Absent))
            {
                return Err(ErrorCode::PermanentBusy.into());
            }
            if unstarted && report_permit(reader, work.object, work.replica)? == Some(work.permit) {
                let report = ReplicaReport {
                    permit_id: work.permit.id,
                    replica: work.replica,
                    generation: work.generation(),
                    sequence: 1,
                    exits: 0,
                    restarts: 0,
                    state: ReplicaState::Stopped,
                    stop_evidence: Some(StopEvidence::AbsenceConfirmed),
                };
                validate_report(
                    reader,
                    work.object,
                    value,
                    work.node(),
                    work.permit,
                    &report,
                )?;
                project_report(value, report);
                report_changed = true;
            }
            storage::mark_stopped(plan, reader, work)?;
            plan.put(RecordKey::ServiceHealth(work.permit.id), Record::Pruned);
            plan.put(run_key(work), Record::Pruned);
            None
        }
    };
    if after == before {
        return Ok(false);
    }
    if let Some(run) = after {
        runs.insert(work.permit.id, run);
    } else {
        runs.remove(&work.permit.id);
    }
    let holds = runs.values().filter_map(hold_condition).collect::<Vec<_>>();
    // A remote start hold stored under the generic start reason is replaced
    // by its remote reason on the next run change.
    let relabelled = value.conditions.iter().any(|condition| {
        condition.reason == PermanentHold::Start.reason() && !holds.contains(condition)
    });
    let condition_changed = before.and_then(|run| run.hold) != after.and_then(|run| run.hold)
        || before.is_some_and(missing_exit_evidence) != after.is_some_and(missing_exit_evidence)
        || relabelled;
    if condition_changed {
        value
            .conditions
            .retain(|condition| !is_run_condition(condition));
        value.conditions.extend(holds);
        value.conditions.extend(
            runs.values()
                .filter(|run| missing_exit_evidence(**run))
                .map(|run| PermanentCondition {
                    kind: PermanentConditionType::HostUncertain,
                    reason: "exit_evidence_missing".into(),
                    message: Some(format!(
                        "Replica {}, permit {} is absent without matching exit evidence",
                        run.work.replica, run.work.permit.id
                    )),
                    choices: vec!["observe_again".into(), "delete_workload".into()],
                }),
        );
    }
    plan.put(
        key,
        if runs.is_empty() {
            Record::Pruned
        } else {
            Record::PermanentRuns(runs.into_values().collect())
        },
    );
    let endpoint_changed = value.spec.kind() == PermanentKind::Service
        && (freshness_changed
            || before.as_ref().is_some_and(service::running)
                != after.as_ref().is_some_and(service::running));
    Ok(condition_changed || report_changed || endpoint_changed)
}

pub(super) fn observe_remote_exit(
    plan: &mut Plan,
    reader: &impl Reader,
    mut value: PermanentResource,
    work: PermanentWork,
    sequence: Version,
    container: u16,
    exit_status: u32,
) -> Decision<()> {
    let sample = PermanentObservation {
        sequence,
        exits: 1,
        restarts: 0,
        uncertain_if_live: true,
        state: PermanentObservationState::Exited {
            container: Some(container),
            failed: exit_status != 0,
            pending_hold: None,
        },
    };
    if change_run(
        plan,
        reader,
        &mut value,
        work,
        RunChange::RemoteExit(sample),
    )? {
        publish(plan, work.object, value)?;
    }
    Ok(())
}

fn missing_exit_evidence(run: PermanentRun) -> bool {
    !run.retiring
        && run.sample.is_some_and(|sample| {
            sample.state == PermanentObservationState::Absent
                && sample.uncertain_if_live
                && run.exit.is_none_or(|exit| exit.count != sample.exits)
        })
}

pub(super) fn execution(
    reader: &impl Reader,
    identity: Identity,
    object: Object,
    replica: u16,
) -> Decision<PermanentExecution> {
    let Identity::Node(actor) = identity else {
        return Err(ErrorCode::Unauthenticated.into());
    };
    let caller = mutation::current_node(reader, actor)?;
    let permit = report_permit(reader, object, replica)?;
    let runs = runs(reader, object)?;
    let control = caller.cluster.roles.control && caller.cluster.state == NodeState::Active;
    if !(control
        || permit.is_some_and(|grant| grant.node == actor)
        || runs.values().any(|run| run.work.node() == actor))
    {
        return Err(ErrorCode::PermanentReportAuthority.into());
    }
    let resource = row(reader, object)?;
    let protection = protection(reader, object)?;
    let runnable = match permit {
        Some(grant)
            if grant.node == actor
                && protection == PermanentProtection::Local
                && grant.protection == PermanentProtection::Local
                && !runs.values().any(|run| {
                    run.work.replica == replica && (run.work.permit.id != grant.id || run.retiring)
                })
                && !resource.observed.iter().any(|report| {
                    report.permit_id == grant.id && report.state == ReplicaState::Stopped
                })
                && execution_revision(reader, RecordKey::PermanentDrain(actor))? < grant.id
                && grant.generation == resource.generation
                && resource.state == PermanentState::Desired
                && replica < resource.spec.replica_count()
                && caller.cluster.state == NodeState::Active
                && !caller.cluster.placement.fenced
                && !caller.cluster.placement.draining
                && execution_revision(reader, RecordKey::PermanentFence(actor))? < grant.id
                && reader
                    .get(&RecordKey::PermanentExecutionFence(grant.id))?
                    .is_none() =>
        {
            if let Some(request) = resource.spec.placement_for(resource.project, &caller) {
                if caller.cluster.roles.host.contains(&request.role) {
                    match reservation_for_permit(reader, object, &resource, replica, &caller) {
                        Ok(revision) => revision == grant.reservation_revision,
                        Err(Failure::Rejected(_)) => false,
                        Err(error) => return Err(error),
                    }
                } else {
                    false
                }
            } else {
                false
            }
        }
        _ => false,
    };
    let reservation = match reader.get(&RecordKey::PermanentReservation(permanent_assignment(
        object, replica,
    )))? {
        Some(Record::PermanentReservation(reservation)) => Some(reservation),
        None => None,
        _ => return Err(StoreError::Corrupt.into()),
    };
    Ok(PermanentExecution {
        volumes: storage::requirements(reader, &resource, replica, permit)?,
        restart_blocked: restart_blocked(reader, object, replica, resource.generation)?,
        restart_reserved: restart_reserved(reader, object, replica, &resource)?,
        refresh_service_readiness: service::needs_refresh(reader, &resource, permit, &runs)?,
        retiring_replica: retiring_replica(reader, object, &resource)?,
        resource,
        permit,
        runnable,
        reservation,
        reservation_revision: match execution_revision(
            reader,
            RecordKey::AssignmentRevision(permanent_assignment(object, replica)),
        )? {
            0 => None,
            value => Some(value),
        },
        protection,
        runs: runs
            .into_values()
            .filter(|run| control || run.work.node() == actor)
            .collect(),
    })
}

fn is_volume_condition(condition: &PermanentCondition) -> bool {
    matches!(
        condition.kind,
        PermanentConditionType::VolumeNotReady
            | PermanentConditionType::VolumeWriterBusy
            | PermanentConditionType::VolumeDetachHeld
    )
}

pub(super) fn refresh_volumes(
    reader: &impl Reader,
    identity: Identity,
    object: Object,
    replica: u16,
) -> Decision<Plan> {
    let view = execution(reader, identity, object, replica)?;
    let mut value = view.resource;
    let access = view.volumes.access;
    let message = format!("Replica {replica}");
    let wanted = match access {
        VolumeAccess::Blocked(ErrorCode::VolumeWriterBusy) => {
            Some(PermanentConditionType::VolumeWriterBusy)
        }
        VolumeAccess::Blocked(ErrorCode::VolumeDetachHeld) => {
            Some(PermanentConditionType::VolumeDetachHeld)
        }
        VolumeAccess::Blocked(_) | VolumeAccess::RequiresAttachment => {
            Some(PermanentConditionType::VolumeNotReady)
        }
        VolumeAccess::Ready => None,
    };
    let current = value.conditions.iter().find(|condition| {
        is_volume_condition(condition) && condition.message.as_deref() == Some(&message)
    });
    let mut plan = Plan::new(Applied::Empty);
    if current.map(|condition| condition.kind) != wanted {
        value.conditions.retain(|condition| {
            !is_volume_condition(condition) || condition.message.as_deref() != Some(&message)
        });
        if let Some(kind) = wanted {
            let mut condition = kind.condition();
            condition.message = Some(message);
            value.conditions.push(condition);
        }
        publish(&mut plan, object, value)?;
    }
    Ok(plan)
}

/// The operation id control records when it dispatches a remote run. A local
/// driver records its own journal operation id instead.
pub(super) fn remote_operation(work: PermanentWork) -> Uuid {
    Uuid::from_u128(work.permit.id.into())
}

/// The condition a held run shows. A remote start hold names what control
/// knows: the host accepted the launch but never confirmed a start, or it
/// reported a start and then stopped confirming supervision. The hold, its
/// choices and its release are the same for both.
fn hold_condition(run: &PermanentRun) -> Option<PermanentCondition> {
    let hold = run.hold?;
    let remote = run.first_dispatch == Some(remote_operation(run.work));
    let reason = match hold {
        PermanentHold::Start if remote && run.sample.is_some() => PermanentHold::SUPERVISION_LOST,
        PermanentHold::Start if remote => PermanentHold::LAUNCH_UNCONFIRMED,
        hold => hold.reason(),
    };
    Some(PermanentCondition {
        kind: PermanentConditionType::HostUncertain,
        reason: reason.into(),
        message: Some(format!(
            "Replica {}, permit {}",
            run.work.replica, run.work.permit.id
        )),
        choices: vec!["observe_again".into(), "clear_hold".into()],
    })
}

fn is_run_condition(condition: &PermanentCondition) -> bool {
    matches!(
        condition.reason.as_str(),
        "exit_evidence_missing" | "registry_resolution_unconfirmed"
    ) || PermanentHold::is_start_reason(&condition.reason)
        || [
            PermanentHold::Create,
            PermanentHold::Stop,
            PermanentHold::Destroy,
            PermanentHold::Observe,
        ]
        .iter()
        .any(|hold| condition.reason == hold.reason())
}

/// A refused launch names its replica and retired permit. Only the newest
/// refusal of each replica stays, and none once a later permit of that
/// replica has reported, so a ready service shows no refusal of a permit it
/// has moved past. Returns the indexes of the refusals to keep.
fn current_refusals(
    conditions: &[PermanentCondition],
    observed: &[ReplicaReport],
) -> BTreeSet<usize> {
    let refusals: Vec<_> = conditions
        .iter()
        .enumerate()
        .filter(|(_, condition)| {
            matches!(
                condition.reason.as_str(),
                "no_executor" | "remote_executor_refused"
            )
        })
        .map(|(index, condition)| (index, refused_slot(condition)))
        .collect();
    refusals
        .iter()
        .filter(|(_, slot)| {
            let Some((replica, permit)) = *slot else {
                return true;
            };
            !refusals.iter().any(|(_, other)| {
                other.is_some_and(|(other_replica, other_permit)| {
                    other_replica == replica && other_permit > permit
                })
            }) && !observed
                .iter()
                .any(|report| report.replica == replica && report.permit_id > permit)
        })
        .map(|(index, _)| *index)
        .collect()
}

/// The replica and permit a refusal names, as `refusal_message` writes them.
fn refused_slot(condition: &PermanentCondition) -> Option<(u16, Version)> {
    let (replica, permit) = condition
        .message
        .as_deref()?
        .strip_prefix("Replica ")?
        .split_once(", permit ")?;
    Some((replica.parse().ok()?, permit.parse().ok()?))
}

pub(super) fn refusal_message(replica: u16, permit: Version) -> String {
    format!("Replica {replica}, permit {permit}")
}

/// Drop conditions that no code sets any more from a stored record that
/// predates their removal. `resolver_pending` was always present and said
/// nothing; image pins are committed by digest.
pub(super) fn strip_retired_conditions(value: &mut PermanentResource) {
    value.conditions.retain(|condition| {
        !(condition.kind == PermanentConditionType::ReferenceUnresolved
            && condition.reason == "resolver_pending")
    });
}

pub(super) fn publish(
    plan: &mut Plan,
    object: Object,
    mut value: PermanentResource,
) -> Decision<()> {
    value.version = value.version.checked_add(1).ok_or(StoreError::Corrupt)?;
    let mut projected = conditions(&value);
    let refusals = current_refusals(&value.conditions, &value.observed);
    projected.extend(
        value
            .conditions
            .into_iter()
            .enumerate()
            .filter(|(index, condition)| {
                is_run_condition(condition)
                    || is_volume_condition(condition)
                    || condition.kind == PermanentConditionType::ScalingDown
                    || refusals.contains(index)
            })
            .map(|(_, condition)| condition),
    );
    value.conditions = projected;
    value.replica_steps.clear();
    value.ingress_routes.clear();
    let list_key = RecordKey::Subject(Subject::Object(obj(
        Collection::PermanentLive {
            project: value.project,
            resource_kind: value.spec.kind(),
        },
        value.id,
    )));
    let resource = Resource::Permanent(Box::new(value));
    plan.put(list_key, Record::Resource(resource.clone()));
    plan.upsert(Subject::Object(object), resource.clone());
    plan.outcome = Applied::Resource(resource);
    Ok(())
}

pub(super) fn guard(reader: &impl Reader, identity: Identity, mutation: &Mutation) -> Decision<()> {
    use Mutation::*;
    match mutation {
        PermitPermanentReport { .. }
        | SetPermanentProtection { .. }
        | FencePermanentExecution { .. }
        | FinishServiceScaleDown { .. }
        | ConfirmPermanentRemoval { .. } => scheduler_control(reader, identity),
        UpdatePermanentRun { work, .. }
        | ReportServiceProbe { work, .. }
        | RefreshServiceReadiness { work } => {
            if !matches!(identity, Identity::Node(node) if node == work.node()) {
                return Err(ErrorCode::PermanentReportAuthority.into());
            }
            mutation::current_node(reader, work.node())?;
            Ok(())
        }
        ReportPermanent { .. } => {
            let Identity::Node(actor) = identity else {
                return Err(ErrorCode::PermanentReportAuthority.into());
            };
            mutation::current_node(reader, actor)
                .map(|_| ())
                .map_err(|error| match error {
                    Failure::Rejected(_) => Failure::Rejected(ErrorCode::PermanentReportAuthority),
                    other => other,
                })
        }
        _ => Ok(()),
    }
}

pub(super) fn prepare(
    reader: &impl Reader,
    identity: Identity,
    command: &CommandV2,
) -> Decision<Plan> {
    use Mutation::*;
    let object = match command.mutation {
        CreatePermanent { object, .. }
        | EditPermanent { object, .. }
        | DeletePermanent { object }
        | ManagePermanent { object, .. }
        | PermitPermanentReport { object, .. }
        | ReportPermanent { object, .. }
        | FencePermanentExecution { object, .. }
        | SetPermanentProtection { object, .. }
        | FinishServiceScaleDown { object, .. }
        | ConfirmPermanentRemoval { object } => object,
        UpdatePermanentRun { work, .. }
        | ReportServiceProbe { work, .. }
        | RefreshServiceReadiness { work } => work.object,
        _ => return Err(StoreError::Corrupt.into()),
    };
    let Collection::Permanent {
        project,
        resource_kind: kind,
    } = object.collection
    else {
        return Err(ErrorCode::InvalidRequest.into());
    };
    if matches!(
        command.mutation,
        CreatePermanent {
            manager: PermanentManager::Stack { .. },
            ..
        } | EditPermanent {
            manager: PermanentManager::Stack { .. },
            ..
        }
    ) {
        check(
            reader,
            identity,
            Action::ManagePermanent,
            Target::Project(project),
        )?;
    }
    let mut plan = Plan::new(Applied::Empty);
    if let CreatePermanent { spec, manager, .. } = &command.mutation {
        required(reader, project_object(project))?;
        validate_spec(kind, spec, *manager)?;
        if object.id.is_nil() {
            return Err(ErrorCode::InvalidRequest.into());
        }
        if reader
            .get(&RecordKey::Subject(Subject::Object(object)))?
            .is_some()
        {
            return Err(ErrorCode::AlreadyExists.into());
        }
        update_quota(&mut plan, reader, project, None, Some(spec))?;
        storage::update_references(&mut plan, object, project, None, Some(spec));
        plan.put(reconcile_key(object), Record::PermanentObject(object));
        publish(
            &mut plan,
            object,
            PermanentResource {
                id: object.id,
                project,
                spec: *spec.clone(),
                version: 0,
                generation: 1,
                state: PermanentState::Desired,
                managed_by: *manager,
                drift: None,
                observed: Vec::new(),
                conditions: Vec::new(),
                replica_steps: Vec::new(),
                ingress_routes: Vec::new(),
            },
        )?;
        redact_write(&mut plan, identity);
        return Ok(plan);
    }
    // A different host must get the same refusal for a missing object.
    let report_authority = match (&command.mutation, identity) {
        (ReportPermanent { report, .. }, Identity::Node(actor)) => {
            let Some(permit) = report_permit(reader, object, report.replica)? else {
                return Err(ErrorCode::PermanentReportAuthority.into());
            };
            if permit.node != actor || permit.id != report.permit_id {
                return Err(ErrorCode::PermanentReportAuthority.into());
            }
            Some((actor, permit))
        }
        _ => None,
    };
    let mut value = row(reader, object)?;
    let previous_generation = value.generation;
    if matches!(
        command.mutation,
        EditPermanent { .. } | DeletePermanent { .. } | ManagePermanent { .. }
    ) {
        let expected = command.if_match.ok_or(ErrorCode::PreconditionRequired)?;
        if expected != value.version {
            return Ok(Plan::new(Applied::PermanentVersionConflict {
                version: value.version,
            }));
        }
    }
    if kind == PermanentKind::Route
        && matches!(
            command.mutation,
            EditPermanent { .. } | DeletePermanent { .. }
        )
    {
        ingress::require_unclaimed(reader, object)?;
    }
    match &command.mutation {
        ReportServiceProbe { work, report } => {
            service::report(&mut plan, reader, &mut value, *work, *report)?;
            return Ok(plan);
        }
        RefreshServiceReadiness { work } => {
            service::refresh(&mut plan, reader, &mut value, *work)?;
            return Ok(plan);
        }
        UpdatePermanentRun { work, update } => {
            if update_run(&mut plan, reader, &mut value, *work, *update)? {
                publish(&mut plan, object, value)?;
            }
            return Ok(plan);
        }
        SetPermanentProtection {
            protection: class, ..
        } => {
            if value.state != PermanentState::Desired {
                return Err(ErrorCode::PermanentBusy.into());
            }
            if protection(reader, object)? == *class {
                return Ok(plan);
            }
            plan.put(
                RecordKey::PermanentProtection(object),
                Record::PermanentProtection(*class),
            );
            value.generation = value.generation.checked_add(1).ok_or(StoreError::Corrupt)?;
        }
        EditPermanent { patch, manager, .. } => {
            if !patch.is_object() {
                return Err(ErrorCode::InvalidRequest.into());
            }
            let mut merged = serde_json::to_value(&value.spec).map_err(|_| StoreError::Corrupt)?;
            merge_patch(&mut merged, patch);
            let spec = PermanentSpec::decode_write(merged)?;
            validate_spec(kind, &spec, *manager)?;
            if value.state == PermanentState::Deleting {
                return Err(ErrorCode::PermanentBusy.into());
            }
            if value.drift.is_some_and(|drifter| *manager != drifter) {
                return Err(ErrorCode::PermanentManagementConflict.into());
            }
            if value.spec != spec {
                let previous_count = value.spec.replica_count();
                let next_count = spec.replica_count();
                let count_only = previous_count != next_count
                    && value.spec.with_replica_count(next_count) == spec;
                let span = replica_span(reader, object, &value)?;
                if span > previous_count && (!count_only || next_count > previous_count) {
                    return Err(ErrorCode::PermanentBusy.into());
                }
                if count_only {
                    if next_count < previous_count {
                        plan.put(
                            RecordKey::ServiceReplicaSpan(object),
                            Record::ServiceReplicaSpan(span),
                        );
                        if !value
                            .conditions
                            .iter()
                            .any(|entry| entry.kind == PermanentConditionType::ScalingDown)
                        {
                            value
                                .conditions
                                .push(PermanentConditionType::ScalingDown.condition());
                        }
                    } else {
                        update_quota(&mut plan, reader, project, Some(&value.spec), Some(&spec))?;
                    }
                } else {
                    let first = if value.spec.placement_shape() == spec.placement_shape() {
                        spec.replica_count()
                    } else {
                        0
                    };
                    ensure_unbound(&mut plan, reader, object, &value, first)?;
                    value
                        .observed
                        .retain(|report| report.replica < spec.replica_count());
                    update_quota(&mut plan, reader, project, Some(&value.spec), Some(&spec))?;
                    storage::update_references(
                        &mut plan,
                        object,
                        project,
                        Some(&value.spec),
                        Some(&spec),
                    );
                    value
                        .conditions
                        .retain(|condition| !is_volume_condition(condition));
                    value.generation =
                        value.generation.checked_add(1).ok_or(StoreError::Corrupt)?;
                }
                value.spec = spec;
                if *manager != value.managed_by {
                    value.drift = Some(*manager);
                }
            }
        }
        DeletePermanent { .. } => {
            if value.managed_by != PermanentManager::Direct || value.drift.is_some() {
                return Err(ErrorCode::PermanentManagementConflict.into());
            }
            value.state = PermanentState::Deleting;
        }
        ManagePermanent { manager, .. } => {
            if !manager.enabled() {
                return Err(ErrorCode::InvalidRequest.into());
            }
            if value.state != PermanentState::Desired {
                return Err(ErrorCode::PermanentBusy.into());
            }
            value.managed_by = *manager;
            value.drift = None;
        }
        PermitPermanentReport {
            replica,
            generation,
            node,
            ..
        } => {
            if value.state != PermanentState::Desired
                || *generation != value.generation
                || *replica >= value.spec.replica_count()
            {
                return Err(ErrorCode::PermanentReportStale.into());
            }
            if restart_blocked(reader, object, *replica, *generation)? {
                return Err(ErrorCode::PermanentBusy.into());
            }
            let host = active_host(reader, *node)?;
            let reservation_revision =
                reservation_for_permit(reader, object, &value, *replica, &host)?;
            if let Some(previous) = report_permit(reader, object, *replica)? {
                storage::ensure_detached(reader, previous)?;
                if reservation_revision.is_some()
                    && reservation_revision == previous.reservation_revision
                    && reader
                        .get(&RecordKey::PermanentReservation(permanent_assignment(
                            object, *replica,
                        )))?
                        .is_some()
                    && (!restart_reserved(reader, object, *replica, &value)?
                        || runs(reader, object)?
                            .values()
                            .any(|run| run.work.replica == *replica))
                {
                    return Err(ErrorCode::PermanentBusy.into());
                }
                if !confirmed_stop(reader, object, &value, *replica)? {
                    return Err(ErrorCode::PermanentBusy.into());
                }
                plan.put(
                    RecordKey::PermanentExecutionFence(previous.id),
                    Record::Pruned,
                );
            }
            let id = execution_revision(reader, RecordKey::PermanentPermitSequence)?
                .checked_add(1)
                .filter(|id| *id <= MAX_API_INTEGER)
                .ok_or(StoreError::Corrupt)?;
            let permit = ReportPermit {
                id,
                node: *node,
                generation: *generation,
                reservation_revision,
                protection: protection(reader, object)?,
            };
            plan.put(
                RecordKey::PermanentPermitSequence,
                Record::ExecutionRevision(id),
            );
            plan.put(
                RecordKey::PermanentPermit(object, *replica),
                Record::PermanentPermit(permit),
            );
            plan.put(
                RecordKey::PermanentRestart(object, *replica),
                Record::Pruned,
            );
            let before = value.observed.len();
            value.observed.retain(|report| report.replica != *replica);
            if before != value.observed.len() {
                publish(&mut plan, object, value)?;
            }
            plan.outcome = Applied::PermanentPermit(permit);
            return Ok(plan);
        }
        ReportPermanent { report, .. } => {
            let (actor, permit) = report_authority.ok_or(StoreError::Corrupt)?;
            validate_report(reader, object, &value, actor, permit, report)?;
            if report.state == ReplicaState::Ready {
                service::require_ready(reader, object, &value, permit)?;
            }
            if report.state == ReplicaState::Stopped {
                storage::mark_stopped(
                    &mut plan,
                    reader,
                    PermanentWork {
                        object,
                        replica: report.replica,
                        permit,
                    },
                )?;
            }
            project_report(&mut value, report.clone());
        }
        FencePermanentExecution {
            replica, permit_id, ..
        } => {
            let permit = report_permit(reader, object, *replica)?
                .ok_or(ErrorCode::PermanentReportAuthority)?;
            if permit.id != *permit_id {
                return Err(ErrorCode::PermanentReportAuthority.into());
            }
            let key = RecordKey::PermanentExecutionFence(permit.id);
            if reader.get(&key)?.is_none() {
                plan.put(key, Record::ExecutionRevision(permit.id));
                if kind == PermanentKind::Service {
                    publish(&mut plan, object, value)?;
                    plan.outcome = Applied::Empty;
                }
            }
            return Ok(plan);
        }
        FinishServiceScaleDown { replica, .. } => {
            if retiring_replica(reader, object, &value)? != Some(*replica)
                || !confirmed(reader, object, &value, *replica)?
                || runs(reader, object)?
                    .values()
                    .any(|run| run.work.replica == *replica)
            {
                return Err(ErrorCode::PermanentBusy.into());
            }
            if let Some(permit) = report_permit(reader, object, *replica)? {
                storage::ensure_detached(reader, permit)?;
                plan.put(
                    RecordKey::PermanentExecutionFence(permit.id),
                    Record::Pruned,
                );
            }
            plan.put(RecordKey::PermanentPermit(object, *replica), Record::Pruned);
            plan.put(
                RecordKey::PermanentRestart(object, *replica),
                Record::Pruned,
            );
            plan.put(
                RecordKey::ServiceRestartStreak(object, *replica),
                Record::Pruned,
            );
            let remaining = *replica;
            let record = if remaining > value.spec.replica_count() {
                Record::ServiceReplicaSpan(remaining)
            } else {
                value
                    .conditions
                    .retain(|entry| entry.kind != PermanentConditionType::ScalingDown);
                Record::Pruned
            };
            plan.put(RecordKey::ServiceReplicaSpan(object), record);
            update_quota(
                &mut plan,
                reader,
                project,
                Some(&value.spec.with_replica_count(remaining + 1)),
                Some(&value.spec.with_replica_count(remaining)),
            )?;
            value.observed.retain(|report| report.replica != *replica);
        }
        ConfirmPermanentRemoval { .. } => {
            if retiring_replica(reader, object, &value)?.is_some() {
                return Err(ErrorCode::PermanentBusy.into());
            }
            if value.state != PermanentState::Deleting || !runs(reader, object)?.is_empty() {
                return Err(ErrorCode::PermanentBusy.into());
            }
            ensure_unbound(&mut plan, reader, object, &value, 0)?;
            update_quota(&mut plan, reader, project, Some(&value.spec), None)?;
            storage::update_references(&mut plan, object, project, Some(&value.spec), None);
            plan.put(
                RecordKey::Subject(Subject::Object(obj(
                    Collection::PermanentLive {
                        project,
                        resource_kind: kind,
                    },
                    object.id,
                ))),
                Record::Pruned,
            );
            plan.put(reconcile_key(object), Record::Pruned);
            plan.put(RecordKey::PermanentProtection(object), Record::Pruned);
            plan.put(RecordKey::PinnedServiceImages(object), Record::Pruned);
            plan.delete(object, value.version)?;
            return Ok(plan);
        }
        _ => return Err(StoreError::Corrupt.into()),
    }
    if value.generation != previous_generation {
        value.conditions.retain(|condition| {
            condition.reason != super::remote_service::IMAGE_RESOLUTION_UNCONFIRMED
        });
    }
    publish(&mut plan, object, value)?;
    redact_write(&mut plan, identity);
    Ok(plan)
}

fn redact_write(plan: &mut Plan, identity: Identity) {
    if let (Identity::Key { read: false, .. }, Applied::Resource(resource)) =
        (identity, &plan.outcome)
    {
        plan.outcome = Applied::PermanentReceipt {
            version: resource.version(),
        };
    }
}

fn merge_patch(value: &mut serde_json::Value, patch: &serde_json::Value) {
    let Some(fields) = patch.as_object() else {
        *value = patch.clone();
        return;
    };
    if !value.is_object() {
        *value = serde_json::json!({});
    }
    let target = value.as_object_mut().expect("merge target object");
    for (name, value) in fields {
        if value.is_null() {
            target.remove(name);
        } else {
            merge_patch(target.entry(name).or_insert(serde_json::Value::Null), value);
        }
    }
}
