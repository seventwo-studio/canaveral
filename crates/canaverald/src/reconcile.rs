use crate::workload_host::*;
use canaveral_domain::{
    permanent_assignment, Actor, Applied, Command, CommandV2, ErrorCode, Fingerprint, Mutation,
    NodeActor, Object, Operation, Outcome, PermanentConfig, PermanentExecution, PermanentResource,
    PermanentState, PlacementDecision, Query, QueryKind, ReplicaReport, ReplicaState, Resource,
    RestartPolicy, StopEvidence, Store, StoreError, Timestamp, View,
};
use serde::{Deserialize, Serialize};
use std::{
    io,
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::sync::{mpsc, oneshot};
use uuid::Uuid;

const DRIVER_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ExecutionPath {
    Local,
    FailoverProtected,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ReconcileStep {
    Idle,
    Progress,
    PlacementBlocked(ErrorCode),
    Held(DriverStep),
}

#[derive(Debug)]
pub enum ReconcileError {
    Store(StoreError),
    Rejected(ErrorCode),
    Journal(io::Error),
    ProtectionUnavailable,
    RemoteDispatchUnavailable,
}

impl From<StoreError> for ReconcileError {
    fn from(error: StoreError) -> Self {
        Self::Store(error)
    }
}

impl From<io::Error> for ReconcileError {
    fn from(error: io::Error) -> Self {
        Self::Journal(error)
    }
}

type Result<T> = std::result::Result<T, ReconcileError>;

#[derive(Default, Deserialize, Serialize)]
struct Journal {
    pending: Option<DriverOperation>,
    held: bool,
    exit: Option<(u32, Timestamp)>,
}

enum Next {
    Effect(DriverStep, Option<u16>),
    Report(ReplicaState),
}

enum HoldRequest {
    Read(Execution, oneshot::Sender<Result<Option<DriverOperation>>>),
    Clear(DriverOperation, oneshot::Sender<Result<bool>>),
}

/// Local operator interface. Calls are serialized with the host's journal
/// updates. This handle is intended for a trusted local administrator.
#[derive(Clone)]
pub struct WorkloadHolds(mpsc::Sender<HoldRequest>);

impl WorkloadHolds {
    pub async fn read(&self, execution: Execution) -> Result<Option<DriverOperation>> {
        let (reply, result) = oneshot::channel();
        self.0
            .send(HoldRequest::Read(execution, reply))
            .await
            .map_err(|_| StoreError::Unavailable)?;
        result.await.map_err(|_| StoreError::Unavailable)?
    }

    pub async fn clear(&self, operation: DriverOperation) -> Result<bool> {
        let (reply, result) = oneshot::channel();
        self.0
            .send(HoldRequest::Clear(operation, reply))
            .await
            .map_err(|_| StoreError::Unavailable)?;
        result.await.map_err(|_| StoreError::Unavailable)?
    }
}

/// One serial local dispatch loop. The exclusive store owner must only run
/// one reconciler with this journal directory and driver.
pub struct Reconciler<D> {
    driver: D,
    node: NodeActor,
    journal: PathBuf,
    after: Option<Uuid>,
    current: Option<(Object, u16)>,
    holds: WorkloadHolds,
    hold_requests: mpsc::Receiver<HoldRequest>,
}

impl<D: WorkloadDriver> Reconciler<D> {
    pub fn new(node: NodeActor, journal: PathBuf, driver: D) -> Self {
        let (requests, hold_requests) = mpsc::channel(8);
        Self {
            driver,
            node,
            journal,
            after: None,
            current: None,
            holds: WorkloadHolds(requests),
            hold_requests,
        }
    }

    pub fn holds(&self) -> WorkloadHolds {
        self.holds.clone()
    }

    fn handle_hold(&mut self, request: HoldRequest) {
        match request {
            HoldRequest::Read(execution, reply) => {
                let _ = reply.send(self.hold(execution));
            }
            HoldRequest::Clear(operation, reply) => {
                let _ = reply.send(self.clear_hold(operation));
            }
        }
    }

    /// Drive committed levels on notifications and a periodic observation
    /// turn. The daemon owns this future together with its other roles.
    pub async fn run(&mut self, store: &impl Store, signal: &crate::ChangeSignal) {
        let mut changes = signal.subscribe();
        let mut interval = tokio::time::interval(Duration::from_secs(1));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            if let Ok(request) = self.hold_requests.try_recv() {
                self.handle_hold(request);
            }
            let progress = matches!(self.step(store).await, Ok(ReconcileStep::Progress));
            if progress {
                signal.notify();
                tokio::task::yield_now().await;
            } else {
                tokio::select! {
                    _ = changes.changed() => {},
                    _ = interval.tick() => {},
                    Some(request) = self.hold_requests.recv() => self.handle_hold(request),
                }
            }
        }
    }

    /// Take one bounded turn over the committed level state. Cursors only
    /// control scan fairness. Every new process starts its scan from zero.
    pub async fn step(&mut self, store: &impl Store) -> Result<ReconcileStep> {
        if self.current.is_none() {
            let View::PermanentReconcile { items, next_after } = self
                .read(
                    store,
                    QueryKind::PermanentReconcile {
                        after: self.after,
                        limit: 1,
                    },
                )
                .await?
            else {
                return Err(StoreError::Corrupt.into());
            };
            self.after = next_after;
            self.current = items.first().map(|object| (*object, 0));
        }
        let Some((object, replica)) = self.current else {
            return Ok(ReconcileStep::Idle);
        };
        // Rotate even when a replica is blocked, held, or its driver fails.
        self.current = None;
        let view = match self.execution(store, object, replica).await {
            Err(ReconcileError::Rejected(ErrorCode::NotFound)) => return Ok(ReconcileStep::Idle),
            other => other?,
        };
        if replica >= view.resource.spec.replica_count() {
            return Ok(ReconcileStep::Idle);
        }
        if replica + 1 < view.resource.spec.replica_count() {
            self.current = Some((object, replica + 1));
        }
        self.reconcile(store, object, replica, view).await
    }

    /// A remote transport must authenticate the sending control node and
    /// target incarnation. Delivery alone grants no authority: the receiver
    /// compares the exact committed permit and reservation through this read.
    pub async fn dispatch(
        &mut self,
        store: &impl Store,
        execution: Execution,
        path: ExecutionPath,
    ) -> Result<ReconcileStep> {
        if path == ExecutionPath::FailoverProtected {
            return Err(ReconcileError::ProtectionUnavailable);
        }
        if execution.node() != self.node {
            return Err(ReconcileError::RemoteDispatchUnavailable);
        }
        let view = self
            .execution(store, execution.object, execution.replica)
            .await?;
        if view.permit != Some(execution.permit) || !can_start(&view, execution) {
            return Err(ReconcileError::Rejected(ErrorCode::PermanentReportStale));
        }
        self.drive(store, execution, view).await
    }

    /// Drain this local node through the committed placement hold. Only
    /// P10 can establish fencing, so this method preserves the fence bit.
    pub async fn set_draining(&self, store: &impl Store, draining: bool) -> Result<()> {
        let View::Resource(Resource::Node(node)) = self
            .read(
                store,
                QueryKind::LocalNode {
                    node_id: self.node.node_id,
                },
            )
            .await?
        else {
            return Err(StoreError::Corrupt.into());
        };
        let View::CapacityLedger(ledger) = self
            .read(store, QueryKind::CapacityLedger { node: self.node })
            .await?
        else {
            return Err(StoreError::Corrupt.into());
        };
        if ledger.revision != node.cluster.ledger_revision {
            return Err(ReconcileError::Rejected(ErrorCode::VersionConflict));
        }
        let mut hold = node.cluster.placement;
        hold.draining = draining;
        self.propose(
            store,
            Mutation::SetPlacementHold {
                node: self.node,
                expected_revision: ledger.revision,
                hold,
            },
            ledger.revision,
        )
        .await?;
        Ok(())
    }

    /// Local operator recovery. Clearing a hold retains the original operation
    /// ID. The next turn must observe it again before any retry.
    pub fn clear_hold(&mut self, operation: DriverOperation) -> Result<bool> {
        let path = self.path(operation.execution);
        let mut journal = read_journal(&path)?;
        if journal.pending != Some(operation) || !journal.held {
            return Ok(false);
        }
        journal.held = false;
        save_journal(&path, &journal)?;
        Ok(true)
    }

    pub fn hold(&self, execution: Execution) -> Result<Option<DriverOperation>> {
        let journal = read_journal(&self.path(execution))?;
        Ok(journal.pending.filter(|_| journal.held))
    }

    fn path(&self, execution: Execution) -> PathBuf {
        self.journal
            .join(format!("{}.json", operation_id(&execution).0))
    }

    fn remove_journal(&self, execution: Execution) -> Result<()> {
        match std::fs::remove_file(self.path(execution)) {
            Ok(()) => std::fs::File::open(&self.journal)?.sync_all()?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        Ok(())
    }

    async fn read(&self, store: &impl Store, kind: QueryKind) -> Result<View> {
        let actor = match kind {
            QueryKind::LocalNode { .. } | QueryKind::CapacityLedger { .. } | QueryKind::Clock => {
                Actor::Internal
            }
            _ => Actor::Node(self.node),
        };
        Ok(store
            .read(Query { actor, at: 0, kind })
            .await?
            .map_err(ReconcileError::Rejected)?
            .value)
    }

    async fn execution(
        &self,
        store: &impl Store,
        object: Object,
        replica: u16,
    ) -> Result<PermanentExecution> {
        match self
            .read(store, QueryKind::PermanentExecution { object, replica })
            .await?
        {
            View::PermanentExecution(view) => Ok(*view),
            _ => Err(StoreError::Corrupt.into()),
        }
    }

    async fn propose(
        &self,
        store: &impl Store,
        mutation: Mutation,
        revision: u64,
    ) -> Result<Applied> {
        let (_, operation) = operation_id(&(self.node, revision, &mutation));
        let command = Command::V2(CommandV2 {
            actor: Actor::Node(self.node),
            at: 0,
            if_match: None,
            operation: Some(operation),
            mutation,
        });
        let result = match store.propose(command.clone()).await {
            Err(StoreError::Unavailable) => store.propose(command).await?,
            other => other?,
        };
        let Outcome::V1(applied) = result;
        match applied {
            Applied::Rejected(code) => Err(ReconcileError::Rejected(code)),
            other => Ok(other),
        }
    }

    async fn reconcile(
        &mut self,
        store: &impl Store,
        object: Object,
        replica: u16,
        view: PermanentExecution,
    ) -> Result<ReconcileStep> {
        let resource = &view.resource;
        let revision = resource.version;
        let workload_id = permanent_assignment(object, replica);
        let View::AssignmentNode(assignment) = self
            .read(store, QueryKind::AssignmentNode { workload_id })
            .await?
        else {
            return Err(StoreError::Corrupt.into());
        };
        if assignment.is_some_and(|node| node != self.node)
            || view.permit.is_some_and(|permit| permit.node != self.node)
        {
            return Err(ReconcileError::RemoteDispatchUnavailable);
        }
        let deleting = resource.state == PermanentState::Deleting;
        if let Some(permit) = view.permit {
            let execution = Execution {
                object,
                replica,
                permit,
            };
            if !resource.observed.iter().any(|report| {
                report.replica == replica
                    && report.permit_id == permit.id
                    && report.state == ReplicaState::Stopped
            }) {
                return self.drive(store, execution, view).await;
            }
            self.remove_journal(execution)?;
        }
        let View::Resource(Resource::Node(node)) = self
            .read(
                store,
                QueryKind::LocalNode {
                    node_id: self.node.node_id,
                },
            )
            .await?
        else {
            return Err(StoreError::Corrupt.into());
        };
        let eligible_role = resource
            .spec
            .placement_for(resource.project, &node)
            .is_some_and(|request| node.cluster.roles.host.contains(&request.role));
        let current_reservation = view.reservation.is_some_and(|reserved| {
            reserved.node == self.node && reserved.generation == resource.generation
        });
        if assignment.is_some()
            && (deleting
                || !current_reservation
                || !eligible_role
                || node.cluster.placement.draining
                || node.cluster.placement.fenced)
        {
            return self.release(store, workload_id, revision).await;
        }
        if deleting {
            if replica + 1 == resource.spec.replica_count() {
                return match self
                    .propose(
                        store,
                        Mutation::ConfirmPermanentRemoval { object },
                        revision,
                    )
                    .await
                {
                    Ok(_) => Ok(ReconcileStep::Progress),
                    Err(ReconcileError::Rejected(ErrorCode::PermanentBusy)) => {
                        Ok(ReconcileStep::Idle)
                    }
                    Err(error) => Err(error),
                };
            }
            return Ok(ReconcileStep::Idle);
        }
        let Some(mut request) = resource.spec.placement_for(resource.project, &node) else {
            return Ok(ReconcileStep::Idle); // ingress owns routes
        };
        request.required_node = Some(self.node.node_id);
        if assignment.is_none() {
            let View::PlacementDecision(decision) = self
                .read(
                    store,
                    QueryKind::PlanPlacement {
                        workload_id,
                        request,
                    },
                )
                .await?
            else {
                return Err(StoreError::Corrupt.into());
            };
            match decision {
                PlacementDecision::Place {
                    node,
                    expected_revision,
                    ..
                } if node == self.node => {
                    self.propose(
                        store,
                        Mutation::AssignPermanent {
                            node,
                            expected_revision,
                            object,
                            replica,
                            generation: resource.generation,
                        },
                        revision,
                    )
                    .await?;
                }
                PlacementDecision::Blocked { reason, .. } => {
                    return Ok(ReconcileStep::PlacementBlocked(reason))
                }
                _ => return Err(ReconcileError::RemoteDispatchUnavailable),
            }
        } else {
            // The grant is durable and binds the reservation revision. A
            // delayed or replayed reply never goes straight to the driver.
            let result = self
                .propose(
                    store,
                    Mutation::PermitPermanentReport {
                        object,
                        replica,
                        generation: resource.generation,
                        node: self.node,
                    },
                    revision,
                )
                .await;
            if matches!(
                result,
                Err(ReconcileError::Rejected(
                    ErrorCode::PermanentReportAuthority
                ))
            ) {
                // A node policy change can invalidate the reservation shape.
                // The domain refuses release unless there is stop evidence.
                return self.release(store, workload_id, revision).await;
            }
            result?;
        }
        Ok(ReconcileStep::Progress)
    }

    async fn release(
        &self,
        store: &impl Store,
        workload_id: Uuid,
        revision: u64,
    ) -> Result<ReconcileStep> {
        let View::CapacityLedger(ledger) = self
            .read(store, QueryKind::CapacityLedger { node: self.node })
            .await?
        else {
            return Err(StoreError::Corrupt.into());
        };
        self.propose(
            store,
            Mutation::Unassign {
                node: self.node,
                expected_revision: ledger.revision,
                workload_id,
            },
            revision,
        )
        .await?;
        Ok(ReconcileStep::Progress)
    }

    async fn drive(
        &mut self,
        store: &impl Store,
        execution: Execution,
        view: PermanentExecution,
    ) -> Result<ReconcileStep> {
        let path = self.path(execution);
        let mut journal = read_journal(&path)?;
        if journal.held {
            let operation = journal.pending.ok_or(StoreError::Corrupt)?;
            if self
                .report_uncertain(store, execution, &view.resource)
                .await?
            {
                return Ok(ReconcileStep::Progress);
            }
            return Ok(ReconcileStep::Held(operation.step));
        }
        let observed = tokio::time::timeout(
            DRIVER_TIMEOUT,
            self.driver.observe(execution, journal.pending),
        )
        .await;
        let Ok(Ok(observed)) = observed else {
            return self
                .indeterminate(store, execution, &view.resource, &path, &mut journal)
                .await;
        };
        if observed.state == DriverState::Indeterminate {
            return self
                .indeterminate(store, execution, &view.resource, &path, &mut journal)
                .await;
        }
        if let Some(pending) = journal.pending {
            match observed.pending {
                OperationStatus::Applied => {
                    journal.pending = None;
                    save_journal(&path, &journal)?;
                }
                OperationStatus::NotApplied => {
                    if can_start(&view, execution)
                        || matches!(pending.step, DriverStep::Stop | DriverStep::Destroy)
                    {
                        return self.effect(store, pending).await;
                    }
                    journal.pending = None;
                    save_journal(&path, &journal)?;
                }
                OperationStatus::Indeterminate => {
                    return self
                        .indeterminate(store, execution, &view.resource, &path, &mut journal)
                        .await
                }
            }
        }

        let next = if can_start(&view, execution) {
            self.next_running(store, &view.resource, &observed, &mut journal, &path)
                .await?
        } else {
            match observed.state {
                DriverState::Absent => Next::Report(ReplicaState::Stopped),
                DriverState::Running { .. } | DriverState::Exited { .. } => {
                    Next::Effect(DriverStep::Stop, None)
                }
                DriverState::Stopped => Next::Effect(DriverStep::Destroy, None),
                DriverState::Indeterminate => unreachable!("checked above"),
            }
        };
        match next {
            Next::Effect(step, restart_container) => {
                let (id, _) = operation_id(&(execution, step, restart_container, observed.exits));
                let operation = DriverOperation {
                    execution,
                    step,
                    id,
                    restart_container,
                };
                journal.pending = Some(operation);
                save_journal(&path, &journal)?;
                self.effect(store, operation).await?;
                Ok(ReconcileStep::Progress)
            }
            Next::Report(state) => {
                let changed = self
                    .report(
                        store,
                        execution,
                        &view.resource,
                        state,
                        observed.exits,
                        observed.restarts,
                    )
                    .await?;
                if state == ReplicaState::Stopped {
                    self.remove_journal(execution)?;
                }
                Ok(if changed {
                    ReconcileStep::Progress
                } else {
                    ReconcileStep::Idle
                })
            }
        }
    }

    async fn next_running(
        &self,
        store: &impl Store,
        resource: &PermanentResource,
        observed: &DriverObservation,
        journal: &mut Journal,
        path: &Path,
    ) -> Result<Next> {
        Ok(match &observed.state {
            DriverState::Absent if observed.exits == 0 => Next::Effect(DriverStep::Create, None),
            DriverState::Stopped if observed.exits == 0 => Next::Effect(DriverStep::Start, None),
            DriverState::Running { ready } => Next::Report(if *ready {
                ReplicaState::Ready
            } else {
                ReplicaState::NotReady
            }),
            DriverState::Exited { container, failed } => {
                let (policy, restart_container) = match &resource.spec.workload {
                    PermanentConfig::Service(service) => service
                        .containers
                        .iter()
                        .enumerate()
                        .find(|(_, item)| Some(item.name.as_str()) == container.as_deref())
                        .map_or((RestartPolicy::Never, None), |(index, item)| {
                            (item.restart_policy, Some(index as u16))
                        }),
                    PermanentConfig::Vm(_) => (RestartPolicy::Always, None),
                    PermanentConfig::Route(_) => (RestartPolicy::Never, None),
                };
                if observed.exits == 0
                    || policy == RestartPolicy::Never
                    || (policy == RestartPolicy::OnFailure && !failed)
                {
                    return Ok(Next::Report(ReplicaState::NotReady));
                }
                let View::Clock(now) = self.read(store, QueryKind::Clock).await? else {
                    return Err(StoreError::Corrupt.into());
                };
                let since = match journal.exit {
                    Some((exits, since)) if exits == observed.exits => since,
                    _ => {
                        journal.exit = Some((observed.exits, now));
                        save_journal(path, journal)?;
                        now
                    }
                };
                if now.saturating_sub(since) >= 1u64 << observed.exits.min(6) {
                    Next::Effect(DriverStep::Start, restart_container)
                } else {
                    Next::Report(ReplicaState::NotReady)
                }
            }
            _ => Next::Report(ReplicaState::Uncertain),
        })
    }

    async fn effect(
        &mut self,
        store: &impl Store,
        operation: DriverOperation,
    ) -> Result<ReconcileStep> {
        let view = self
            .execution(
                store,
                operation.execution.object,
                operation.execution.replica,
            )
            .await?;
        let starting = matches!(operation.step, DriverStep::Create | DriverStep::Start);
        if view.permit != Some(operation.execution.permit)
            || (starting && !can_start(&view, operation.execution))
        {
            return Err(ReconcileError::Rejected(ErrorCode::PermanentReportStale));
        }
        // Timeout or a lost reply leaves the original ID in the journal. Only
        // a fresh authoritative observation may resolve it or allow replay.
        let _reply = tokio::time::timeout(DRIVER_TIMEOUT, async {
            match operation.step {
                DriverStep::Create => self.driver.create(operation, &view.resource.spec).await,
                DriverStep::Start => self.driver.start(operation).await,
                DriverStep::Stop => self.driver.stop(operation).await,
                DriverStep::Destroy => self.driver.destroy(operation).await,
            }
        })
        .await;
        Ok(ReconcileStep::Progress)
    }

    async fn indeterminate(
        &self,
        store: &impl Store,
        execution: Execution,
        resource: &PermanentResource,
        path: &Path,
        journal: &mut Journal,
    ) -> Result<ReconcileStep> {
        let step = if let Some(operation) = journal.pending {
            journal.held = true;
            save_journal(path, journal)?;
            ReconcileStep::Held(operation.step)
        } else {
            // No attempted effect to hold. Continue observing on later turns.
            ReconcileStep::Idle
        };
        if self.report_uncertain(store, execution, resource).await? {
            Ok(ReconcileStep::Progress)
        } else {
            Ok(step)
        }
    }

    async fn report_uncertain(
        &self,
        store: &impl Store,
        execution: Execution,
        resource: &PermanentResource,
    ) -> Result<bool> {
        if resource.generation == execution.generation()
            && resource.state == PermanentState::Desired
        {
            let previous = resource
                .observed
                .iter()
                .find(|value| value.permit_id == execution.permit.id);
            let (exits, restarts) = previous.map_or((0, 0), |value| (value.exits, value.restarts));
            return self
                .report(
                    store,
                    execution,
                    resource,
                    ReplicaState::Uncertain,
                    exits,
                    restarts,
                )
                .await;
        }
        Ok(false)
    }

    async fn report(
        &self,
        store: &impl Store,
        execution: Execution,
        resource: &PermanentResource,
        state: ReplicaState,
        exits: u32,
        restarts: u32,
    ) -> Result<bool> {
        let previous = resource
            .observed
            .iter()
            .find(|value| value.permit_id == execution.permit.id);
        if previous.is_some_and(|value| {
            value.state == state && value.exits == exits && value.restarts == restarts
        }) {
            return Ok(false);
        }
        let sequence = previous.map_or(1, |value| value.sequence.saturating_add(1));
        self.propose(
            store,
            Mutation::ReportPermanent {
                object: execution.object,
                report: ReplicaReport {
                    permit_id: execution.permit.id,
                    replica: execution.replica,
                    generation: execution.generation(),
                    sequence,
                    exits,
                    restarts,
                    state,
                    stop_evidence: (state == ReplicaState::Stopped)
                        .then_some(StopEvidence::AbsenceConfirmed),
                },
            },
            resource.version,
        )
        .await?;
        Ok(true)
    }
}

fn can_start(view: &PermanentExecution, execution: Execution) -> bool {
    view.runnable
        && view.reservation.is_some_and(|reservation| {
            reservation.node == execution.node() && reservation.generation == execution.generation()
        })
}

fn operation_id(value: &impl Serialize) -> (Uuid, Operation) {
    let bytes = serde_json::to_vec(value).expect("serializable execution identity");
    let fingerprint = Fingerprint::of(&bytes);
    let id = Uuid::from_bytes(fingerprint.bytes()[..16].try_into().expect("fixed length"));
    (id, Operation { id, fingerprint })
}

fn read_journal(path: &Path) -> io::Result<Journal> {
    match std::fs::File::open(path) {
        Ok(file) => serde_json::from_reader(file).map_err(io::Error::other),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Journal::default()),
        Err(error) => Err(error),
    }
}

fn save_journal(path: &Path, journal: &Journal) -> io::Result<()> {
    use std::{io::Write, os::unix::fs::DirBuilderExt};
    let directory = path.parent().expect("journal parent");
    std::fs::DirBuilder::new()
        .mode(0o700)
        .recursive(true)
        .create(directory)?;
    let mut temporary = tempfile::NamedTempFile::new_in(directory)?;
    temporary.write_all(&serde_json::to_vec(journal).map_err(io::Error::other)?)?;
    temporary.as_file().sync_all()?;
    temporary.persist(path)?;
    std::fs::File::open(directory)?.sync_all()?;
    // The directory itself may be new.
    if let Some(parent) = directory.parent() {
        std::fs::File::open(parent)?.sync_all()?;
    }
    Ok(())
}
