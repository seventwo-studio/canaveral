use crate::workload_host::*;
use canaveral_domain::{
    permanent_assignment, Actor, Applied, Command, CommandV2, ErrorCode, Fingerprint, Mutation,
    NodeActor, Object, Operation, Outcome, PermanentConditionType, PermanentConfig,
    PermanentExecution, PermanentHold, PermanentObservation, PermanentObservationState,
    PermanentProtection, PermanentResolution, PermanentResource, PermanentRun, PermanentRunUpdate,
    PermanentState, PlacementDecision, Query, QueryKind, ReplicaReport, ReplicaState, Resource,
    StopEvidence, Store, StoreError, Version, View, VolumeAccess,
};
use serde::{Deserialize, Serialize};
use std::{
    io,
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::sync::{mpsc, oneshot};
use uuid::Uuid;

pub const MAX_RECONCILE_STEPS_PER_WAKE: usize = 4_096;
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

struct RunView {
    resource: Option<PermanentResource>,
    tracked: Option<PermanentRun>,
    version: Version,
    current: bool,
    runnable: bool,
    reported: bool,
    volume_access: VolumeAccess,
}

impl RunView {
    fn for_slot(view: PermanentExecution, work: Execution) -> Self {
        let current = view.permit == Some(work.permit);
        Self {
            current,
            volume_access: view.volumes.access,
            runnable: current && can_start(&view, work),
            tracked: view.runs.into_iter().find(|run| run.work == work),
            version: view.resource.version,
            reported: view
                .resource
                .observed
                .iter()
                .any(|report| report.permit_id == work.permit.id),
            resource: Some(view.resource),
        }
    }
}

#[derive(Default, Deserialize, Serialize)]
struct Journal {
    pending: Option<DriverOperation>,
    held: bool,
    attempt: u32,
    created: bool,
    started: bool,
}

enum HoldRequest {
    Read(Execution, oneshot::Sender<Result<Option<DriverOperation>>>),
    Clear(DriverOperation, oneshot::Sender<Result<bool>>),
    ClearObservation(Execution, oneshot::Sender<Result<bool>>),
    Drain(bool, oneshot::Sender<Result<()>>),
    Issue(oneshot::Sender<Option<ReconcileIssue>>),
}

/// Last diagnostic emitted by the reconciliation loop.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ReconcileIssue {
    pub object: Option<Object>,
    pub code: Option<ErrorCode>,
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
    pub async fn clear_observation(&self, work: Execution) -> Result<bool> {
        let (reply, result) = oneshot::channel();
        self.0
            .send(HoldRequest::ClearObservation(work, reply))
            .await
            .map_err(|_| StoreError::Unavailable)?;
        result.await.map_err(|_| StoreError::Unavailable)?
    }

    pub async fn drain(&self, draining: bool) -> Result<()> {
        let (reply, result) = oneshot::channel();
        self.0
            .send(HoldRequest::Drain(draining, reply))
            .await
            .map_err(|_| StoreError::Unavailable)?;
        result.await.map_err(|_| StoreError::Unavailable)?
    }

    pub async fn issue(&self) -> Result<Option<ReconcileIssue>> {
        let (reply, result) = oneshot::channel();
        self.0
            .send(HoldRequest::Issue(reply))
            .await
            .map_err(|_| StoreError::Unavailable)?;
        result.await.map_err(|_| StoreError::Unavailable.into())
    }
}

type RetrySlot = (Object, u16, Option<Version>);
type RetryPage = (bool, Option<Uuid>);

/// One serial local dispatch loop. The exclusive store owner must only run
/// one reconciler with this journal directory and driver.
pub struct Reconciler<D> {
    driver: D,
    driver_timeout: Duration,
    node: NodeActor,
    journal: PathBuf,
    after: Option<Uuid>,
    runs_after: Option<Uuid>,
    scanning_runs: bool,
    completed_scan: bool,
    active_slot: Option<RetrySlot>,
    issue: Option<ReconcileIssue>,
    next_issue_log: Option<tokio::time::Instant>,
    issue_retries: std::collections::BTreeMap<RetrySlot, tokio::time::Instant>,
    page_retries: std::collections::BTreeMap<RetryPage, (tokio::time::Instant, Option<Uuid>)>,
    observe_skips: std::collections::BTreeMap<Version, (u8, u8)>,
    current: Option<(Object, u16, u16, Option<u16>)>,
    holds: WorkloadHolds,
    hold_requests: mpsc::Receiver<HoldRequest>,
}

impl<D: WorkloadDriver> Reconciler<D> {
    pub fn new(node: NodeActor, journal: PathBuf, driver: D) -> Self {
        let (requests, hold_requests) = mpsc::channel(8);
        Self {
            driver,
            driver_timeout: DRIVER_TIMEOUT,
            node,
            journal,
            after: None,
            runs_after: None,
            scanning_runs: false,
            completed_scan: false,
            active_slot: None,
            issue: None,
            next_issue_log: None,
            issue_retries: Default::default(),
            page_retries: Default::default(),
            observe_skips: Default::default(),
            current: None,
            holds: WorkloadHolds(requests),
            hold_requests,
        }
    }

    /// Bound both driver observations and effects. A short bound is useful
    /// for tests with a driver that never responds.
    pub fn with_driver_timeout(mut self, timeout: Duration) -> Self {
        self.driver_timeout = timeout;
        self
    }

    pub fn holds(&self) -> WorkloadHolds {
        self.holds.clone()
    }

    async fn handle_hold(
        &mut self,
        store: &impl Store,
        signal: &crate::ChangeSignal,
        request: HoldRequest,
    ) {
        match request {
            HoldRequest::Read(execution, reply) => {
                let _ = reply.send(self.hold(store, execution).await);
            }
            HoldRequest::Clear(operation, reply) => {
                let _ = reply.send(self.clear_hold(store, operation).await);
                signal.notify();
            }
            HoldRequest::ClearObservation(work, reply) => {
                let _ = reply.send(self.clear_observation(store, work).await);
                signal.notify();
            }
            HoldRequest::Drain(draining, reply) => {
                let _ = reply.send(self.set_draining(store, draining).await);
                signal.notify();
            }
            HoldRequest::Issue(reply) => {
                let _ = reply.send(self.issue);
            }
        }
    }

    /// Drive committed levels on notifications and a periodic observation
    /// turn. The daemon owns this future together with its other roles.
    pub async fn run(&mut self, store: &impl Store, signal: &crate::ChangeSignal) {
        let mut changes = signal.subscribe();
        let mut interval = tokio::time::interval(Duration::from_secs(1));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        interval.tick().await;
        loop {
            let now = tokio::time::Instant::now();
            self.issue_retries.retain(|_, until| *until > now);
            self.page_retries.retain(|_, (until, _)| *until > now);
            let mut progress = false;
            for step in 0..MAX_RECONCILE_STEPS_PER_WAKE {
                if let Ok(request) = self.hold_requests.try_recv() {
                    self.handle_hold(store, signal, request).await;
                }
                match self.step(store).await {
                    Ok(ReconcileStep::Progress) => {
                        progress = true;
                        signal.notify();
                        changes.borrow_and_update();
                    }
                    Ok(_) => {}
                    Err(error) => {
                        self.report_issue(&error);
                        if self.active_slot.is_none() {
                            self.completed_scan = true;
                        }
                    }
                }
                if self.completed_scan {
                    if !progress {
                        break;
                    }
                    progress = false;
                }
                if (step + 1) % 64 == 0 {
                    tokio::task::yield_now().await;
                }
            }
            tokio::select! {
                _ = changes.changed() => {},
                _ = interval.tick() => {},
                Some(request) = self.hold_requests.recv() => self.handle_hold(store, signal, request).await,
            }
        }
    }

    fn report_issue(&mut self, error: &ReconcileError) {
        let code = match error {
            ReconcileError::Rejected(code) => Some(*code),
            ReconcileError::ProtectionUnavailable | ReconcileError::RemoteDispatchUnavailable => {
                return
            }
            _ => None,
        };
        let issue = ReconcileIssue {
            object: self.active_slot.map(|slot| slot.0),
            code,
        };
        let now = tokio::time::Instant::now();
        if self.next_issue_log.is_none_or(|next| now >= next) {
            tracing::warn!(object = ?issue.object.map(|object| object.id), code = ?code, "permanent reconciliation step failed");
            self.next_issue_log = Some(now + Duration::from_secs(1));
        }
        self.issue = Some(issue);
        if let Some(slot) = self.active_slot {
            self.issue_retries
                .insert(slot, now + Duration::from_secs(1));
        }
    }

    /// Take one bounded turn over the committed level state. Cursors only
    /// control scan fairness. Every new process starts its scan from zero.
    pub async fn step(&mut self, store: &impl Store) -> Result<ReconcileStep> {
        self.completed_scan = false;
        self.active_slot = None;
        if self.scanning_runs {
            return self.cleanup_step(store).await;
        }
        if self.current.is_none() {
            match self.scan_page(store, (false, self.after)).await {
                Ok(View::PermanentReconcile { items, next_after }) => {
                    self.after = next_after;
                    self.current = items
                        .first()
                        .map(|item| (item.object, 0, item.replicas, item.retiring));
                }
                Err(next) => {
                    self.after = next;
                    self.scanning_runs = next.is_none();
                    return Ok(ReconcileStep::Idle);
                }
                Ok(_) => unreachable!("scan_page validates the response"),
            }
        }
        let Some((object, next, replicas, retiring)) = self.current else {
            self.scanning_runs = true;
            return self.cleanup_step(store).await;
        };
        // Advance before reading the slot, so a failed read or skipped retry
        // cannot hide any of the remaining siblings on this pass.
        let replica = retiring.unwrap_or(next);
        let next = next + u16::from(retiring.is_none());
        let retiring = retiring
            .and_then(|slot| slot.checked_sub(1))
            .filter(|slot| *slot >= replicas);
        self.current =
            (next < replicas || retiring.is_some()).then_some((object, next, replicas, retiring));
        let slot = (object, replica, None);
        self.active_slot = Some(slot);
        if self.defer_issue_retry(slot) {
            return Ok(ReconcileStep::Idle);
        }
        let view = match self.execution(store, object, replica).await {
            Err(ReconcileError::Rejected(ErrorCode::NotFound)) => return Ok(ReconcileStep::Idle),
            other => other?,
        };
        if replica >= view.resource.spec.replica_count()
            && view.retiring_replica.is_none_or(|last| replica > last)
        {
            return Ok(ReconcileStep::Idle);
        }
        self.reconcile(store, object, replica, view).await
    }

    async fn cleanup_step(&mut self, store: &impl Store) -> Result<ReconcileStep> {
        let work = match self.scan_page(store, (true, self.runs_after)).await {
            Ok(View::PermanentRunScan { work, next_after }) => {
                self.runs_after = next_after;
                work
            }
            Err(next) => {
                self.runs_after = next;
                if next.is_none() {
                    self.scanning_runs = false;
                    self.completed_scan = true;
                }
                return Ok(ReconcileStep::Idle);
            }
            Ok(_) => unreachable!("scan_page validates the response"),
        };
        let Some(work) = work else {
            self.scanning_runs = false;
            self.completed_scan = true;
            return Ok(ReconcileStep::Idle);
        };
        let slot = (work.object, work.replica, Some(work.permit.id));
        self.active_slot = Some(slot);
        if self.defer_issue_retry(slot) {
            return Ok(ReconcileStep::Idle);
        }
        let view = match self.run_view(store, work).await {
            Ok(view) => view,
            Err(ReconcileError::Rejected(ErrorCode::NotFound)) => return Ok(ReconcileStep::Idle),
            Err(error) => return Err(error),
        };
        if view.current || view.tracked.is_none() {
            return Ok(ReconcileStep::Idle);
        }
        self.drive(store, work, view).await
    }

    async fn scan_page(
        &mut self,
        store: &impl Store,
        page: RetryPage,
    ) -> std::result::Result<View, Option<Uuid>> {
        if let Some((until, next)) = self.page_retries.get(&page) {
            if *until > tokio::time::Instant::now() {
                return Err(*next);
            }
        }
        self.page_retries.remove(&page);
        let (runs, after) = page;
        let query = if runs {
            QueryKind::PermanentRunScan { after }
        } else {
            QueryKind::PermanentReconcile { after, limit: 1 }
        };
        let error = match (runs, self.read(store, query).await) {
            (true, Ok(view @ View::PermanentRunScan { .. }))
            | (false, Ok(view @ View::PermanentReconcile { .. })) => return Ok(view),
            (_, Err(error)) => error,
            _ => StoreError::Corrupt.into(),
        };
        self.report_issue(&error);
        let next = match self
            .read(store, QueryKind::PermanentScanAfter { after, runs })
            .await
        {
            Ok(View::PermanentScanAfter(next)) if next > after => next,
            _ => None,
        };
        self.page_retries.insert(
            page,
            (tokio::time::Instant::now() + Duration::from_secs(1), next),
        );
        Err(next)
    }

    fn defer_issue_retry(&mut self, slot: RetrySlot) -> bool {
        if self
            .issue_retries
            .get(&slot)
            .is_some_and(|until| *until > tokio::time::Instant::now())
        {
            return true;
        }
        self.issue_retries.remove(&slot);
        false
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
        if view.protection != PermanentProtection::Local
            || execution.permit.protection != PermanentProtection::Local
        {
            return Err(ReconcileError::ProtectionUnavailable);
        }
        match view.volumes.access {
            VolumeAccess::Ready => {}
            VolumeAccess::Blocked(reason) => return Ok(ReconcileStep::PlacementBlocked(reason)),
            VolumeAccess::RequiresAttachment => {
                return Ok(ReconcileStep::PlacementBlocked(ErrorCode::VolumeNotReady));
            }
        }
        if view.permit != Some(execution.permit) || !can_start(&view, execution) {
            return Err(ReconcileError::Rejected(ErrorCode::PermanentReportStale));
        }
        self.drive(store, execution, RunView::for_slot(view, execution))
            .await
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
    pub async fn clear_hold(
        &mut self,
        store: &impl Store,
        operation: DriverOperation,
    ) -> Result<bool> {
        self.clear_committed_hold(store, operation.execution, Some(operation))
            .await
    }

    pub async fn clear_observation(&mut self, store: &impl Store, work: Execution) -> Result<bool> {
        self.clear_committed_hold(store, work, None).await
    }

    async fn clear_committed_hold(
        &mut self,
        store: &impl Store,
        work: Execution,
        pending: Option<DriverOperation>,
    ) -> Result<bool> {
        let view = self.run_view(store, work).await?;
        let path = self.path(work);
        let mut journal = read_journal(&path)?;
        if journal.pending != pending || !view.tracked.is_some_and(|run| run.hold.is_some()) {
            return Ok(false);
        }
        self.update_run(
            store,
            work,
            PermanentRunUpdate::Resolve(PermanentResolution::Operator),
            view.version,
        )
        .await?;
        journal.held = false;
        save_journal(&path, &journal)?;
        self.observe_skips.remove(&work.permit.id);
        Ok(true)
    }

    pub async fn hold(
        &self,
        store: &impl Store,
        work: Execution,
    ) -> Result<Option<DriverOperation>> {
        let view = self.run_view(store, work).await?;
        let held = view.tracked.is_some_and(|run| run.hold.is_some());
        Ok(read_journal(&self.path(work))?.pending.filter(|_| held))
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

    async fn run_view(&self, store: &impl Store, work: Execution) -> Result<RunView> {
        let slot = self.execution(store, work.object, work.replica).await;
        match slot {
            Ok(view)
                if view.permit == Some(work.permit)
                    || view.runs.iter().any(|run| run.work == work) =>
            {
                return Ok(RunView::for_slot(view, work))
            }
            Ok(_)
            | Err(ReconcileError::Rejected(
                ErrorCode::NotFound | ErrorCode::PermanentReportAuthority,
            )) => {}
            Err(error) => return Err(error),
        }
        match self
            .read(store, QueryKind::PermanentCleanupRun { work })
            .await
        {
            Ok(View::PermanentCleanupRun {
                run,
                revision,
                reported,
            }) => Ok(RunView {
                resource: None,
                tracked: Some(run),
                version: revision,
                current: false,
                runnable: false,
                volume_access: VolumeAccess::Ready,
                reported,
            }),
            Ok(_) => Err(StoreError::Corrupt.into()),
            Err(ReconcileError::Rejected(ErrorCode::NotFound)) => {
                slot.map(|view| RunView::for_slot(view, work))
            }
            Err(error) => Err(error),
        }
    }

    async fn propose(
        &self,
        store: &impl Store,
        mutation: Mutation,
        revision: u64,
    ) -> Result<Applied> {
        let operation = match mutation {
            Mutation::UpdatePermanentRun {
                update: PermanentRunUpdate::Observe(_),
                ..
            }
            | Mutation::ReportServiceProbe { .. } => None,
            _ => Some(operation_id(&(self.node, revision, &mutation)).1),
        };
        let command = Command::V2(CommandV2 {
            actor: Actor::Node(self.node),
            at: 0,
            if_match: matches!(mutation, Mutation::UpdatePermanentRun { .. }).then_some(revision),
            operation,
            mutation,
        });
        let result = match store.propose(command.clone()).await {
            Err(StoreError::Unavailable) => store.propose(command).await?,
            other => other?,
        };
        let Outcome::V1(applied) = result;
        match applied {
            Applied::Rejected(code) => Err(ReconcileError::Rejected(code)),
            Applied::PermanentVersionConflict { .. } => {
                Err(ReconcileError::Rejected(ErrorCode::VersionConflict))
            }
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
        let scaling_down = replica >= resource.spec.replica_count()
            && view.retiring_replica.is_some_and(|last| replica <= last);
        let protected = view.protection != PermanentProtection::Local;
        if !deleting && !scaling_down && !protected {
            let desired = match view.volumes.access {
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
            let replica_label = format!("Replica {replica}");
            let current = resource.conditions.iter().find(|condition| {
                matches!(
                    condition.kind,
                    PermanentConditionType::VolumeWriterBusy
                        | PermanentConditionType::VolumeDetachHeld
                        | PermanentConditionType::VolumeNotReady
                ) && condition.message.as_deref() == Some(replica_label.as_str())
            });
            if desired != current.map(|condition| condition.kind) {
                self.propose(
                    store,
                    Mutation::RefreshPermanentVolumes { object, replica },
                    revision,
                )
                .await?;
                return Ok(ReconcileStep::Progress);
            }
        }
        if view
            .runs
            .iter()
            .any(|run| run.work.replica == replica && Some(run.work.permit) != view.permit)
        {
            return Ok(ReconcileStep::Idle);
        }
        if let Some(permit) = view.permit {
            let execution = Execution {
                object,
                replica,
                permit,
            };
            if view.refresh_service_readiness {
                self.propose(
                    store,
                    Mutation::RefreshServiceReadiness { work: execution },
                    revision,
                )
                .await?;
                return Ok(ReconcileStep::Progress);
            }
            let tracked = view.runs.iter().any(|run| run.work == execution);
            let stopped = resource.observed.iter().any(|report| {
                report.replica == replica
                    && report.permit_id == permit.id
                    && report.state == ReplicaState::Stopped
            });
            if tracked || !stopped {
                if !tracked && can_start(&view, execution) {
                    match view.volumes.access {
                        VolumeAccess::Blocked(reason) => {
                            return Ok(ReconcileStep::PlacementBlocked(reason))
                        }
                        VolumeAccess::RequiresAttachment => {
                            self.propose(
                                store,
                                Mutation::GrantVolumeAttachments { work: execution },
                                revision,
                            )
                            .await?;
                            return Ok(ReconcileStep::Idle);
                        }
                        VolumeAccess::Ready => {}
                    }
                }
                return self
                    .drive(store, execution, RunView::for_slot(view, execution))
                    .await;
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
                || scaling_down
                || protected
                || view.permit.is_some_and(|permit| {
                    !view.restart_reserved
                        && permit.reservation_revision == view.reservation_revision
                })
                || !current_reservation
                || !eligible_role
                || node.cluster.placement.draining
                || node.cluster.placement.fenced)
        {
            return self.release(store, workload_id, revision).await;
        }
        if scaling_down {
            // Cleanup and capacity release are independent. The committed span
            // and its project quota still contract from the highest ordinal.
            if view.retiring_replica != Some(replica) {
                return Ok(ReconcileStep::Idle);
            }
            return match self
                .propose(
                    store,
                    Mutation::FinishServiceScaleDown { object, replica },
                    revision,
                )
                .await
            {
                Ok(_) => Ok(ReconcileStep::Progress),
                Err(ReconcileError::Rejected(ErrorCode::PermanentBusy)) => Ok(ReconcileStep::Idle),
                Err(error) => Err(error),
            };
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
        if protected {
            return Err(ReconcileError::ProtectionUnavailable);
        }
        if view.restart_blocked {
            return Ok(ReconcileStep::Idle);
        }
        let Some(mut request) = resource.spec.placement_for(resource.project, &node) else {
            return Ok(ReconcileStep::Idle); // ingress owns routes
        };
        if let VolumeAccess::Blocked(reason) = view.volumes.access {
            return Ok(ReconcileStep::PlacementBlocked(reason));
        }
        if view.volumes.node.is_some_and(|node| node != self.node) {
            return Ok(ReconcileStep::PlacementBlocked(ErrorCode::VolumeNotReady));
        }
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

    async fn update_run(
        &self,
        store: &impl Store,
        work: Execution,
        update: PermanentRunUpdate,
        version: Version,
    ) -> Result<()> {
        self.propose(
            store,
            Mutation::UpdatePermanentRun { work, update },
            version,
        )
        .await?;
        Ok(())
    }

    fn defer_observation(&mut self, work: Execution) {
        let (skips, failures) = self.observe_skips.entry(work.permit.id).or_default();
        *skips = 1 << (*failures).min(2);
        *failures = failures.saturating_add(1);
    }

    async fn drive(
        &mut self,
        store: &impl Store,
        execution: Execution,
        view: RunView,
    ) -> Result<ReconcileStep> {
        let version = view.version;
        let runnable = view.runnable;
        let tracked = view.tracked;
        if tracked.is_none_or(|run| !runnable && !run.retiring) {
            self.update_run(
                store,
                execution,
                PermanentRunUpdate::Track {
                    retiring: !runnable,
                },
                version,
            )
            .await?;
        }
        let path = self.path(execution);
        let mut journal = read_journal(&path)?;
        let held = tracked.and_then(|run| run.hold);
        if journal.held != held.is_some() {
            journal.held = held.is_some();
            save_journal(&path, &journal)?;
        }
        if let Some((skips, _)) = self.observe_skips.get_mut(&execution.permit.id) {
            if *skips > 0 {
                *skips -= 1;
                return Ok(held_step(&journal));
            }
        }
        let observed = tokio::time::timeout(
            self.driver_timeout,
            self.driver.observe(execution, journal.pending),
        )
        .await;
        let Ok(Ok(observed)) = observed else {
            self.defer_observation(execution);
            if let Some(resource) = view.resource.as_ref().filter(|_| {
                runnable
                    && tracked
                        .is_some_and(|run| run.first_dispatch.is_some() || run.sample.is_some())
            }) {
                self.report_uncertain(store, execution, resource).await?;
            }
            return Ok(held_step(&journal));
        };
        if observed.execution != execution {
            self.defer_observation(execution);
            return self
                .indeterminate(store, execution, &view, &mut journal, held, 0)
                .await;
        }
        if observed.state == DriverState::Unknown {
            let initial_create =
                journal_operation(execution, DriverStep::Create, None, 0, journal.attempt);
            let fresh_intent = !journal.created
                && !journal.started
                && held.is_none()
                && tracked.is_none_or(|run| run.first_dispatch.is_none() && run.sample.is_none())
                && !view.reported;
            if fresh_intent
                && journal
                    .pending
                    .is_none_or(|pending| pending == initial_create)
            {
                if runnable {
                    if view.volume_access != VolumeAccess::Ready {
                        return Ok(ReconcileStep::PlacementBlocked(ErrorCode::VolumeNotReady));
                    }
                    return self
                        .dispatch_effect(store, initial_create, &mut journal, version, Some(true))
                        .await;
                }
                self.update_run(store, execution, PermanentRunUpdate::Cleaned, version)
                    .await?;
                self.remove_journal(execution)?;
                return Ok(ReconcileStep::Progress);
            }
            if journal.pending == Some(initial_create)
                && !journal.created
                && !journal.started
                && observed.pending == OperationStatus::Indeterminate
                && tracked.is_some_and(|run| {
                    run.first_dispatch == Some(initial_create.id)
                        && run.sample.is_none()
                        && (run.hold.is_none() || run.hold == Some(PermanentHold::Create))
                })
            {
                self.defer_observation(execution);
                let pending = self
                    .indeterminate(store, execution, &view, &mut journal, held, 0)
                    .await?;
                if runnable {
                    if view.volume_access == VolumeAccess::Ready {
                        self.effect(store, initial_create, true).await?;
                    }
                } else {
                    // Recording retirement does not prove that create never arrived.
                    // Seal the ID at the engine and wait for its absence sample.
                    let _ = tokio::time::timeout(
                        self.driver_timeout,
                        self.driver.seal_create(initial_create),
                    )
                    .await;
                }
                return Ok(pending);
            }
        }
        // A pending operation may still apply. A known exit is retained
        // even in that case, but it does not authorize an effect.
        let unresolved =
            journal.pending.is_some() && observed.pending == OperationStatus::Indeterminate;
        let exit = matches!(observed.state, DriverState::Exited { .. });
        if matches!(
            observed.state,
            DriverState::Indeterminate | DriverState::Unknown
        ) || (unresolved && !exit)
        {
            self.defer_observation(execution);
            return self
                .indeterminate(
                    store,
                    execution,
                    &view,
                    &mut journal,
                    held,
                    if observed.state == DriverState::Unknown {
                        0
                    } else {
                        observed.sequence
                    },
                )
                .await;
        }
        let exit_held = unresolved
            || (held.is_some()
                && matches!(
                    observed.state,
                    DriverState::Exited {
                        container: Some(_),
                        ..
                    }
                ));
        self.observe_skips.remove(&execution.permit.id);

        let container_index = |name: &str| match view
            .resource
            .as_ref()
            .map(|resource| &resource.spec.workload)
        {
            Some(PermanentConfig::Service(service)) => service
                .containers
                .iter()
                .position(|item| item.name == name)
                .and_then(|index| u16::try_from(index).ok()),
            _ => None,
        };
        let state = match &observed.state {
            DriverState::Running { ready } => PermanentObservationState::Running { ready: *ready },
            DriverState::Absent => PermanentObservationState::Absent,
            DriverState::Stopped => PermanentObservationState::Stopped,
            DriverState::Exited { container, failed } => PermanentObservationState::Exited {
                container: match (container, runnable) {
                    (Some(name), true) => Some(
                        container_index(name)
                            .ok_or(ReconcileError::Rejected(ErrorCode::InvalidRequest))?,
                    ),
                    // For a retiring permit, only distinguish a component
                    // exit from an exit of the whole VM.
                    (Some(_), false) => Some(0),
                    (None, _) => None,
                },
                failed: *failed,
                pending_hold: unresolved.then(|| pending_reason(&journal)),
            },
            DriverState::Indeterminate | DriverState::Unknown => unreachable!("checked above"),
        };
        let applied = journal
            .pending
            .filter(|_| observed.pending == OperationStatus::Applied);
        let created = journal.created || applied.is_some_and(|op| op.step == DriverStep::Create);
        let started = journal.started || applied.is_some_and(|op| op.step == DriverStep::Start);
        let uncertain_if_live = match observed.state {
            DriverState::Absent => observed.exits != 0 || created || started,
            DriverState::Stopped => observed.exits != 0 || started,
            _ => false,
        };
        let result = self
            .propose(
                store,
                Mutation::UpdatePermanentRun {
                    work: execution,
                    update: PermanentRunUpdate::Observe(PermanentObservation {
                        sequence: observed.sequence,
                        exits: observed.exits,
                        restarts: observed.restarts,
                        state,
                        uncertain_if_live,
                    }),
                },
                version,
            )
            .await?;
        let projected = match &result {
            Applied::Resource(Resource::Permanent(resource)) => Some(resource.as_ref()),
            _ => None,
        };
        let version = match result {
            Applied::PermanentReceipt { version } => version,
            _ => version,
        };
        let mut changed = projected.is_some();
        if runnable && state == (PermanentObservationState::Running { ready: true }) {
            if let Some(PermanentConfig::Service(service)) = view
                .resource
                .as_ref()
                .map(|resource| &resource.spec.workload)
            {
                if service
                    .containers
                    .iter()
                    .any(|container| container.health_check.is_some())
                {
                    if let Ok(Ok(reports)) = tokio::time::timeout(
                        self.driver_timeout,
                        self.driver.probe_service(execution, service),
                    )
                    .await
                    {
                        if reports.len() > service.containers.len() {
                            return Err(ReconcileError::Rejected(ErrorCode::InvalidRequest));
                        }
                        for report in reports {
                            match self
                                .propose(
                                    store,
                                    Mutation::ReportServiceProbe {
                                        work: execution,
                                        report,
                                    },
                                    version,
                                )
                                .await
                            {
                                Ok(Applied::Resource(_)) => changed = true,
                                Ok(_)
                                | Err(ReconcileError::Rejected(ErrorCode::PermanentReportStale)) => {
                                }
                                Err(error) => return Err(error),
                            }
                        }
                    }
                }
            }
        }
        let stopped = state == PermanentObservationState::Absent
            && projected.is_some_and(|resource| {
                resource.observed.iter().any(|report| {
                    report.permit_id == execution.permit.id && report.state == ReplicaState::Stopped
                })
            });
        if exit_held {
            if !journal.held {
                journal.held = true;
                save_journal(&path, &journal)?;
            }
            return Ok(if changed {
                ReconcileStep::Progress
            } else {
                held_step(&journal)
            });
        }
        if journal.pending.is_some() || journal.held {
            journal.created = created;
            journal.started = started;
            if journal.pending.is_some() && observed.pending == OperationStatus::NotApplied {
                journal.attempt = journal.attempt.checked_add(1).ok_or(StoreError::Corrupt)?;
            }
            journal.pending = None;
            journal.held = false;
            save_journal(&path, &journal)?;
        }
        if state == PermanentObservationState::Absent && (!runnable || stopped) {
            self.remove_journal(execution)?;
            self.update_run(store, execution, PermanentRunUpdate::Cleaned, version)
                .await?;
            return Ok(ReconcileStep::Progress);
        }
        let effect = if runnable {
            if view.volume_access == VolumeAccess::Ready {
                let service = view.resource.as_ref().is_some_and(|resource| {
                    resource.spec.kind() == canaveral_domain::PermanentKind::Service
                });
                self.next_running_effect(
                    store,
                    tracked,
                    service,
                    state,
                    observed.exits,
                    uncertain_if_live,
                )
                .await?
            } else {
                None
            }
        } else {
            match state {
                PermanentObservationState::Running { .. }
                | PermanentObservationState::Exited { .. } => Some((DriverStep::Stop, None)),
                PermanentObservationState::Stopped => Some((DriverStep::Destroy, None)),
                PermanentObservationState::Absent
                | PermanentObservationState::Indeterminate { .. } => None,
            }
        };
        let Some((step, restart_container)) = effect else {
            return Ok(if changed {
                ReconcileStep::Progress
            } else {
                ReconcileStep::Idle
            });
        };
        let operation = journal_operation(
            execution,
            step,
            restart_container,
            observed.exits,
            journal.attempt,
        );
        self.dispatch_effect(
            store,
            operation,
            &mut journal,
            version,
            tracked
                .is_none_or(|run| run.first_dispatch.is_none())
                .then_some(false),
        )
        .await
    }

    async fn dispatch_effect(
        &mut self,
        store: &impl Store,
        operation: DriverOperation,
        journal: &mut Journal,
        version: Version,
        mark: Option<bool>,
    ) -> Result<ReconcileStep> {
        journal.pending = Some(operation);
        save_journal(&self.path(operation.execution), journal)?;
        if let Some(unstarted) = mark {
            self.update_run(
                store,
                operation.execution,
                PermanentRunUpdate::MarkDispatched {
                    operation_id: operation.id,
                    unstarted,
                },
                version,
            )
            .await?;
        }
        self.effect(store, operation, false).await
    }

    async fn next_running_effect(
        &self,
        store: &impl Store,
        run: Option<PermanentRun>,
        service: bool,
        state: PermanentObservationState,
        exits: u32,
        uncertain: bool,
    ) -> Result<Option<(DriverStep, Option<u16>)>> {
        Ok(match state {
            PermanentObservationState::Absent if !uncertain => Some((DriverStep::Create, None)),
            PermanentObservationState::Stopped if !uncertain => Some((DriverStep::Start, None)),
            PermanentObservationState::Exited { container, .. } => {
                // A service restarts through a fresh permit after its run retires.
                if service {
                    return Ok(None);
                }
                let Some(exit) = run
                    .and_then(|run| run.exit)
                    .filter(|exit| exit.count == exits && exit.restart)
                else {
                    return Ok(None);
                };
                let View::Clock(now) = self.read(store, QueryKind::Clock).await? else {
                    return Err(StoreError::Corrupt.into());
                };
                (now.saturating_sub(exit.observed_at) >= 1u64 << exits.min(6))
                    .then_some((DriverStep::Start, container))
            }
            _ => None,
        })
    }

    async fn effect(
        &mut self,
        store: &impl Store,
        operation: DriverOperation,
        retry_first_create: bool,
    ) -> Result<ReconcileStep> {
        let view = self.run_view(store, operation.execution).await?;
        let starting = matches!(operation.step, DriverStep::Create | DriverStep::Start);
        let run = view.tracked;
        let tracked_retiring = run.is_some_and(|run| run.retiring);
        let held = run.and_then(|run| run.hold);
        let replay_allowed = operation.step == DriverStep::Create
            && run.is_some_and(|run| {
                run.first_dispatch == Some(operation.id)
                    && run.sample.is_none()
                    && (held.is_none() || held == Some(PermanentHold::Create))
            });
        if (retry_first_create && !replay_allowed)
            || (held.is_some() && !retry_first_create)
            || run.is_none_or(|run| run.first_dispatch.is_none())
            || (starting && (!view.runnable || view.volume_access != VolumeAccess::Ready))
            || (!starting && !tracked_retiring)
        {
            return Err(ReconcileError::Rejected(ErrorCode::PermanentReportStale));
        }
        // Timeout or a lost reply leaves the original ID in the journal. Only
        // a fresh authoritative observation may resolve it or allow replay.
        let _reply = tokio::time::timeout(self.driver_timeout, async {
            match operation.step {
                DriverStep::Create => {
                    let resource = view.resource.as_ref().ok_or(DriverFault)?;
                    self.driver.create(operation, &resource.spec).await
                }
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
        view: &RunView,
        journal: &mut Journal,
        held: Option<PermanentHold>,
        sequence: Version,
    ) -> Result<ReconcileStep> {
        let reason = pending_reason(journal);
        if sequence != 0 {
            self.update_run(
                store,
                execution,
                PermanentRunUpdate::Observe(PermanentObservation {
                    sequence,
                    exits: 0,
                    restarts: 0,
                    state: PermanentObservationState::Indeterminate { reason },
                    uncertain_if_live: false,
                }),
                view.version,
            )
            .await?;
        }
        if sequence == 0 && held != Some(reason) {
            self.update_run(
                store,
                execution,
                PermanentRunUpdate::Hold(reason),
                view.version,
            )
            .await?;
        }
        if !journal.held {
            journal.held = true;
            save_journal(&self.path(execution), journal)?;
        }
        if let Some(resource) = view.resource.as_ref().filter(|_| view.runnable) {
            if self.report_uncertain(store, execution, resource).await? {
                return Ok(ReconcileStep::Progress);
            }
        }
        Ok(held_step(journal))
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
            value.state == state
                && value.exits == exits
                && value.restarts == restarts
                && (state != ReplicaState::Stopped
                    || value.stop_evidence == Some(StopEvidence::AbsenceConfirmed))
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

fn pending_reason(journal: &Journal) -> PermanentHold {
    match journal.pending.map(|operation| operation.step) {
        Some(DriverStep::Create) => PermanentHold::Create,
        Some(DriverStep::Start) => PermanentHold::Start,
        Some(DriverStep::Stop) => PermanentHold::Stop,
        Some(DriverStep::Destroy) => PermanentHold::Destroy,
        None => PermanentHold::Observe,
    }
}

fn journal_operation(
    execution: Execution,
    step: DriverStep,
    restart_container: Option<u16>,
    exits: u32,
    attempt: u32,
) -> DriverOperation {
    let (id, _) = operation_id(&(execution, step, restart_container, exits, attempt));
    DriverOperation {
        execution,
        step,
        id,
        restart_container,
    }
}

fn held_step(journal: &Journal) -> ReconcileStep {
    journal
        .pending
        .filter(|_| journal.held)
        .map_or(ReconcileStep::Idle, |operation| {
            ReconcileStep::Held(operation.step)
        })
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
