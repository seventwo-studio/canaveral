use super::*;
#[cfg(any(target_os = "linux", test))]
use canaveral_supervisor::{BootClock, Instant};
#[cfg(any(target_os = "linux", test))]
use canaverald::control_renewal::roster_from_verified_checkpoint;
use std::path::PathBuf;

pub(super) const ACTIVE_EXECUTIONS: usize = 8;
#[cfg(any(target_os = "linux", test))]
use std::{future::Future, pin::Pin};

#[cfg(any(target_os = "linux", test))]
/// Durable handoff between the enrolment daemon and the separate supervisor.
/// The daemon can queue committed work and observe results.
#[derive(Clone)]
pub(crate) struct Queue {
    root: PathBuf,
    subject: SubjectId,
    clock: Option<Arc<BootClock>>,
}

#[cfg(any(target_os = "linux", test))]
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Intent {
    installation: Uuid,
    pub(super) generation: Uuid,
    dispatch: RemoteDispatch,
}

#[cfg(any(target_os = "linux", test))]
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Receipt {
    work: PermanentWork,
    generation: Uuid,
    boot: Uuid,
    valid_through: Instant,
    result: RemoteResult,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    condition: Option<String>,
}

#[cfg(any(target_os = "linux", test))]
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct TerminalAck {
    work: PermanentWork,
    generation: Uuid,
}

#[cfg(any(target_os = "linux", test))]
const RENEWAL_RECORDING_FAILED: &str = "host_executor_renewal_recording_failed";

#[cfg(any(target_os = "linux", test))]
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RenewalStatus {
    work: PermanentWork,
    generation: Uuid,
    condition: Option<String>,
    recording_failures: u64,
}

#[cfg(any(target_os = "linux", test))]
impl Queue {
    #[cfg(target_os = "linux")]
    pub(super) fn open(root: PathBuf, subject: SubjectId) -> Result<Self, Failure> {
        let clock =
            BootClock::open().ok_or_else(|| local("host_executor_boot_clock_unavailable"))?;
        Self::open_with_clock(root, subject, Some(Arc::new(clock)))
    }

    fn open_with_clock(
        root: PathBuf,
        subject: SubjectId,
        clock: Option<Arc<BootClock>>,
    ) -> Result<Self, Failure> {
        private_file::private_state_dir(&root)
            .map_err(|_| local("host_executor_private_queue_unavailable"))?;
        Ok(Self {
            root,
            subject,
            clock,
        })
    }

    #[cfg(test)]
    pub(super) fn test_queue(root: PathBuf, subject: SubjectId) -> Self {
        Self::open_with_clock(root, subject, Some(Arc::new(BootClock::open().unwrap()))).unwrap()
    }

    #[cfg(test)]
    pub(super) fn record_test_observation(
        &self,
        dispatch: &RemoteDispatch,
        report: Option<ServiceProbeReport>,
    ) {
        let intent = self.intent(dispatch).unwrap().expect("executor intent");
        let (boot, at) = self.sample().unwrap();
        save(
            &self.path(dispatch.work, "receipt"),
            &Receipt {
                work: dispatch.work,
                generation: intent.generation,
                boot,
                valid_through: Instant(at.0 + 30_000_000_000),
                result: RemoteResult::Started,
                condition: None,
            },
            true,
        )
        .unwrap();
        if let Some(report) = report {
            probes::record_test_sample(self, &intent, boot, at, report);
        }
    }

    pub(super) fn sample(&self) -> Option<(Uuid, Instant)> {
        self.clock.as_ref()?.sample_non_decreasing()
    }

    fn path(&self, work: PermanentWork, suffix: &str) -> PathBuf {
        self.root.join(format!("{}-{suffix}.json", work.permit.id))
    }

    pub(super) fn intent(&self, dispatch: &RemoteDispatch) -> Result<Option<Intent>, Failure> {
        let intent = self.bound_intent(dispatch)?;
        if intent.as_ref().is_some_and(|intent| {
            container_launch_digest(&intent.dispatch.spec, &intent.dispatch.images)
                != container_launch_digest(&dispatch.spec, &dispatch.images)
        }) {
            return Err(local("host_executor_work_conflict"));
        }
        Ok(intent)
    }

    fn bound_intent(&self, dispatch: &RemoteDispatch) -> Result<Option<Intent>, Failure> {
        if dispatch.work.node() != self.subject.actor()
            || dispatch.work.permit.reservation_revision.is_none()
            || dispatch.assignment_id
                != permanent_assignment(dispatch.work.object, dispatch.work.replica)
            || !matches!(dispatch.spec.workload, PermanentConfig::Service(_))
        {
            return Err(local("host_executor_wrong_work"));
        }
        let intent: Option<Intent> = load(&self.path(dispatch.work, "intent"))?;
        match intent {
            Some(intent)
                if intent.installation == self.subject.installation_id
                    && intent.dispatch.work == dispatch.work
                    && intent.dispatch.assignment_id == dispatch.assignment_id
                    && !intent.generation.is_nil() =>
            {
                Ok(Some(intent))
            }
            None => Ok(None),
            Some(_) => Err(local("host_executor_work_conflict")),
        }
    }

    fn enqueue(&self, dispatch: &RemoteDispatch) -> Result<(), Failure> {
        if Self::is_cleanup_dispatch(dispatch) {
            return Err(local("host_executor_cleanup_only"));
        }
        if self.intent(dispatch)?.is_some() {
            return Ok(());
        }
        let intent = Intent {
            installation: self.subject.installation_id,
            generation: Uuid::new_v4(),
            dispatch: RemoteDispatch {
                progress: None,
                ..dispatch.clone()
            },
        };
        save(&self.path(dispatch.work, "intent"), &intent, false)
    }

    fn refuse(&self, intent: &Intent, condition: &str) -> Result<(), Failure> {
        let work = intent.dispatch.work;
        save(
            &self.path(work, "receipt"),
            &Receipt {
                work,
                generation: intent.generation,
                boot: Uuid::nil(),
                valid_through: Instant(0),
                result: refused(),
                condition: Some(condition.to_owned()),
            },
            true,
        )
    }

    fn queued_intents(&self) -> Result<Vec<Intent>, Failure> {
        let mut intents = Vec::new();
        for row in
            std::fs::read_dir(&self.root).map_err(|_| local("host_executor_queue_scan_failed"))?
        {
            let row = match row {
                Ok(row) => row,
                Err(error) => {
                    tracing::warn!(condition = "host_executor_queue_row_invalid", kind = ?error.kind());
                    continue;
                }
            };
            let name = row.file_name();
            if let Some(permit) = name.to_str().and_then(|name| {
                name.strip_suffix("-execution.json")
                    .or_else(|| name.strip_suffix("-terminal-ack.json"))?
                    .parse::<u64>()
                    .ok()
            }) {
                if let Err(error) = self.prune_completed_orphan(permit) {
                    tracing::debug!(condition = "host_executor_prune_deferred", permit, %error);
                }
                continue;
            }
            let Some(permit) = name
                .to_str()
                .and_then(|name| name.strip_suffix("-intent.json"))
            else {
                continue;
            };
            let path = row.path();
            match load::<Intent>(&path) {
                Ok(Some(intent))
                    if self.path(intent.dispatch.work, "intent") == path
                        && self
                            .intent(&intent.dispatch)
                            .is_ok_and(|saved| saved.as_ref() == Some(&intent)) =>
                {
                    intents.push(intent);
                }
                _ => tracing::debug!(
                    condition = "host_executor_queue_row_invalid",
                    permit = permit.parse::<u64>().ok(),
                    "invalid container intent"
                ),
            }
        }
        intents.sort_unstable_by_key(|intent| intent.dispatch.work.permit.id);
        Ok(intents)
    }

    #[cfg(test)]
    pub(crate) fn fixture_attachment_committed(
        &self,
        work: PermanentWork,
        generation: Uuid,
    ) -> Result<bool, Failure> {
        Ok(
            load::<recovery::Cut<serde_json::Value>>(&self.path(work, "execution"))?.is_some_and(
                |cut| {
                    cut.generation == generation
                        && cut.attach_issued
                        && cut.attachment.is_some()
                        && !cut.done
                },
            ),
        )
    }

    fn prune_completed_orphan(&self, permit: u64) -> Result<(), Failure> {
        if !self
            .root
            .join(format!("{permit}-intent.json"))
            .symlink_metadata()
            .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
        {
            return Ok(());
        }
        let cut = self.root.join(format!("{permit}-execution.json"));
        // A prune removes the intent only after checking retirement and
        // removing sidecars. Keep the done cut until the final unlink.
        if load::<recovery::Cut<serde_json::Value>>(&cut)?.is_none_or(|cut| cut.done) {
            for path in [self.root.join(format!("{permit}-terminal-ack.json")), cut] {
                private_file::remove_durable(&path)
                    .map_err(|_| local("host_executor_prune_failed"))?;
            }
        }
        Ok(())
    }

    fn retirement_confirmed(&self, intent: &Intent, fenced: &[Uuid]) -> bool {
        let work = intent.dispatch.work;
        if load::<TerminalAck>(&self.path(work, "terminal-ack")).is_ok_and(|ack| {
            ack.is_some_and(|ack| ack.work == work && ack.generation == intent.generation)
        }) {
            return true;
        }
        // A fence withdraws execution authority immediately. Control can
        // still need this receipt to release a superseded permit.
        fenced.contains(&intent.generation)
            && self
                .path(work, "receipt")
                .symlink_metadata()
                .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
    }

    fn prune_retired_sidecars(&self, intent: &Intent) -> Result<(), Failure> {
        let private = self.root.join(intent.generation.to_string());
        match private.join("netns").symlink_metadata() {
            Ok(_) => return Err(local("host_executor_prune_namespace_present")),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return Err(local("host_executor_prune_failed")),
        }
        match std::fs::remove_dir_all(&private) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return Err(local("host_executor_prune_failed")),
        }
        self.remove_execution_rows(
            intent,
            &["receipt", "probes", "probe-acks", "renewal-status"],
        )
    }

    fn remove_execution_rows(&self, intent: &Intent, suffixes: &[&str]) -> Result<(), Failure> {
        for suffix in suffixes {
            private_file::remove_durable(&self.path(intent.dispatch.work, suffix))
                .map_err(|_| local("host_executor_prune_failed"))?;
        }
        Ok(())
    }

    fn track_renewal_recording<T>(
        &self,
        intent: &Intent,
        request: Result<T, canaveral_supervisor::Outcome>,
    ) -> Result<Option<T>, Failure> {
        let work = intent.dispatch.work;
        let path = self.path(work, "renewal-status");
        let status = load::<RenewalStatus>(&path)
            .and_then(|status| {
                if status.as_ref().is_some_and(|status| {
                    status.work != work || status.generation != intent.generation
                }) {
                    return Err(local("host_executor_renewal_status_conflict"));
                }
                Ok(status)
            })
            .inspect_err(|error| {
                if let Err(outcome) = &request {
                    tracing::warn!(condition = RENEWAL_RECORDING_FAILED, permit = work.permit.id,
                    ?outcome, %error, "supervisor could not record lease renewal");
                }
            })?;
        match request {
            Ok(request) => {
                if let Some(mut status) = status {
                    if status.condition.take().is_some() {
                        save(&path, &status, true)?;
                    }
                }
                Ok(Some(request))
            }
            Err(outcome) => {
                let replace = status.is_some();
                let mut status = status.unwrap_or(RenewalStatus {
                    work,
                    generation: intent.generation,
                    condition: None,
                    recording_failures: 0,
                });
                status.condition = Some(RENEWAL_RECORDING_FAILED.to_owned());
                status.recording_failures = status.recording_failures.saturating_add(1);
                tracing::warn!(
                    condition = RENEWAL_RECORDING_FAILED,
                    permit = work.permit.id,
                    ?outcome,
                    recording_failures = status.recording_failures,
                    "supervisor could not record lease renewal"
                );
                save(&path, &status, replace)?;
                Ok(None)
            }
        }
    }

    fn result(&self, dispatch: &RemoteDispatch, clock: Option<(Uuid, Instant)>) -> RemoteResult {
        let Ok(Some(intent)) = self.intent(dispatch) else {
            return RemoteResult::Unknown;
        };
        let Ok(Some(receipt)) = load::<Receipt>(&self.path(dispatch.work, "receipt")) else {
            return RemoteResult::Unknown;
        };
        if receipt.work != dispatch.work || receipt.generation != intent.generation {
            return RemoteResult::Unknown;
        }
        match receipt.result {
            RemoteResult::Started
                if clock.is_some_and(|(boot, now)| {
                    boot == receipt.boot && now < receipt.valid_through
                }) =>
            {
                RemoteResult::Started
            }
            RemoteResult::Started => {
                tracing::debug!(
                    permit = dispatch.work.permit.id,
                    receipt_due_ns = receipt.valid_through.0,
                    observed_ns = clock.map(|(_, now)| now.0),
                    same_boot = clock.is_some_and(|(boot, _)| boot == receipt.boot),
                    "running execution receipt is no longer usable"
                );
                RemoteResult::Unknown
            }
            RemoteResult::Refused { .. } | RemoteResult::Exited { .. } | RemoteResult::Absent => {
                receipt.result
            }
            _ => RemoteResult::Unknown,
        }
    }

    fn is_cleanup_dispatch(dispatch: &RemoteDispatch) -> bool {
        dispatch.images.is_empty()
            && dispatch
                .progress
                .is_some_and(|progress| progress.work == dispatch.work)
    }

    fn terminal_cleanup_result(&self, dispatch: &RemoteDispatch) -> RemoteResult {
        let work = dispatch.work;
        let Ok(Some(intent)) = self.bound_intent(dispatch) else {
            return RemoteResult::Unknown;
        };
        let Ok(Some(receipt)) = load::<Receipt>(&self.path(work, "receipt")) else {
            return RemoteResult::Unknown;
        };
        if receipt.work == work
            && receipt.generation == intent.generation
            && matches!(
                receipt.result,
                RemoteResult::Absent | RemoteResult::Exited { .. } | RemoteResult::Refused { .. }
            )
        {
            receipt.result
        } else {
            RemoteResult::Unknown
        }
    }
}

#[cfg(any(target_os = "linux", test))]
impl Queue {
    /// Writes this execution's receipt. An `Unknown` receipt keeps a
    /// condition already recorded for the same execution, so a named loss of
    /// authority survives the cleanup that follows it.
    fn save_receipt(
        &self,
        intent: &Intent,
        boot: Uuid,
        valid_through: Instant,
        result: RemoteResult,
    ) -> Result<(), Failure> {
        let work = intent.dispatch.work;
        let path = self.path(work, "receipt");
        // An unknown rewrite and a proven absence after cleanup keep the same
        // execution's loss condition, so the operator sees why the replica
        // went away. Any other result clears it.
        let condition = if matches!(result, RemoteResult::Unknown | RemoteResult::Absent) {
            load::<Receipt>(&path)
                .ok()
                .flatten()
                .filter(|receipt| receipt.work == work && receipt.generation == intent.generation)
                .and_then(|receipt| receipt.condition)
        } else {
            None
        };
        save(
            &path,
            &Receipt {
                work,
                generation: intent.generation,
                boot,
                valid_through,
                result,
                condition,
            },
            true,
        )
    }

    /// Reports by name, at warn level, that a running execution lost its
    /// authority, and carries that condition in its receipt.
    fn record_authority_loss(
        &self,
        intent: &Intent,
        loss: liveness::AuthorityLoss,
        detail: &dyn std::fmt::Debug,
    ) -> Result<(), Failure> {
        let work = intent.dispatch.work;
        let condition = loss.condition();
        tracing::warn!(
            condition,
            permit = work.permit.id,
            ?detail,
            "container execution lost its authority to run"
        );
        save(
            &self.path(work, "receipt"),
            &Receipt {
                work,
                generation: intent.generation,
                boot: Uuid::nil(),
                valid_through: Instant(0),
                result: RemoteResult::Unknown,
                condition: Some(condition.to_owned()),
            },
            true,
        )
    }
}

/// The executor's first placement and renewals are issued by the sole
/// control voter, the same rule control applies before it starts ordinary
/// renewal. A checkpoint with any other voter is refused by that rule's name
/// before control is contacted. Learners are not in the checkpoint; control
/// refuses those.
#[cfg(any(target_os = "linux", test))]
pub(super) fn sole_control_voter(
    checkpoint: &Checkpoint,
) -> Result<(Uuid, canaveral_supervisor::renewal::Roster), Failure> {
    let single_voter = super::renewal::StartupRefusal::RequiresSingleVoter.condition();
    let voters: std::collections::BTreeSet<_> = checkpoint.voter_sets.iter().flatten().collect();
    if checkpoint.voter_sets.len() != 1 || voters.len() != 1 {
        tracing::warn!(
            condition = single_voter,
            voters = voters.len(),
            voter_sets = checkpoint.voter_sets.len(),
            "container executor requires exactly one control voter"
        );
        return Err(local(single_voter));
    }
    let roster = roster_from_verified_checkpoint(checkpoint).ok_or_else(crypto_error)?;
    let [(&control, _)] = roster.keys.iter().collect::<Vec<_>>().as_slice() else {
        return Err(local(single_voter));
    };
    Ok((control, roster))
}

#[cfg(any(target_os = "linux", test))]
fn refused() -> RemoteResult {
    RemoteResult::Refused {
        reason: RemoteRefusal::ExecutorRefused,
    }
}

#[cfg(any(target_os = "linux", test))]
impl placement::Executor for Queue {
    fn acknowledge_terminal(&self, progress: RemoteProgress) -> Result<(), Failure> {
        if !matches!(
            progress.result,
            RemoteResult::Refused { .. } | RemoteResult::Exited { .. } | RemoteResult::Absent
        ) {
            return Ok(());
        }
        let work = progress.work;
        let intent = load::<Intent>(&self.path(work, "intent"));
        let receipt = load::<Receipt>(&self.path(work, "receipt"));
        if intent.is_err() || receipt.is_err() {
            tracing::warn!(
                condition = "host_executor_queue_row_invalid",
                permit = work.permit.id,
                "cannot match a committed terminal report to the local queue"
            );
            return Ok(());
        }
        let (Ok(Some(intent)), Ok(Some(receipt))) = (intent, receipt) else {
            return Ok(());
        };
        if intent.dispatch.work != work
            || receipt.work != work
            || receipt.generation != intent.generation
            || receipt.result != progress.result
        {
            return Ok(());
        }
        let ack = self.path(work, "terminal-ack");
        if ack.symlink_metadata().is_ok_and(|entry| !entry.is_file()) {
            tracing::warn!(
                condition = "host_executor_queue_row_invalid",
                permit = work.permit.id,
                "terminal acknowledgement path is not a regular file"
            );
            return Ok(());
        }
        save(
            &ack,
            &TerminalAck {
                work,
                generation: intent.generation,
            },
            true,
        )
    }

    fn start<'a>(
        &'a self,
        dispatch: &'a RemoteDispatch,
    ) -> Pin<Box<dyn Future<Output = RemoteResult> + Send + 'a>> {
        let queue = self.clone();
        let dispatch = dispatch.clone();
        Box::pin(async move {
            tokio::task::spawn_blocking(move || {
                if Self::is_cleanup_dispatch(&dispatch) {
                    return RemoteResult::Unknown;
                }
                if queue.enqueue(&dispatch).is_ok() {
                    return RemoteResult::Unknown;
                }
                // A failed directory sync can leave an intent reachable.
                // Never assert no launch while that handoff can still occur.
                if queue
                    .path(dispatch.work, "intent")
                    .symlink_metadata()
                    .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
                {
                    tracing::warn!(
                        condition = "host_executor_enqueue_refused",
                        "executor refused dispatch"
                    );
                    return refused();
                }
                tracing::warn!(
                    condition = "host_executor_intent_unconfirmed",
                    "executor dispatch held"
                );
                RemoteResult::Unknown
            })
            .await
            .unwrap_or(RemoteResult::Unknown)
        })
    }

    fn observe<'a>(
        &'a self,
        dispatch: &'a RemoteDispatch,
    ) -> Pin<Box<dyn Future<Output = RemoteResult> + Send + 'a>> {
        let queue = self.clone();
        let dispatch = dispatch.clone();
        Box::pin(async move {
            tokio::task::spawn_blocking(move || {
                if Self::is_cleanup_dispatch(&dispatch) {
                    return queue.terminal_cleanup_result(&dispatch);
                }
                let clock = queue.sample();
                let result = queue.result(&dispatch, clock);
                if let (RemoteResult::Started, Some((boot, now))) = (result, clock) {
                    if let Ok(Some(intent)) = queue.intent(&dispatch) {
                        return probes::observed(&queue, &intent, dispatch.progress, boot, now)
                            .unwrap_or(RemoteResult::Unknown);
                    }
                }
                result
            })
            .await
            .unwrap_or(RemoteResult::Unknown)
        })
    }
}

#[derive(clap::Args)]
pub(crate) struct Worker {
    #[arg(long, env = "CANAVERAL_CORE_STATE_DIR")]
    state_dir: PathBuf,
    #[arg(long, env = "CANAVERAL_HOST_EXECUTOR_QUEUE")]
    queue: PathBuf,
    #[arg(long)]
    config: PathBuf,
}

#[cfg(not(target_os = "linux"))]
impl Worker {
    pub(crate) async fn run(self) -> Result<(), Failure> {
        Err(local("host_executor_requires_linux"))
    }
}

/// Removes the organisation's container namespace that a previous executor
/// journal left behind, with that journal's images. Run it only with the
/// executor stopped, after `host_executor_namespace_foreign` named the
/// journal; it refuses while anything else remains in the namespace.
#[derive(clap::Args)]
pub(crate) struct ClearNamespace {
    #[arg(long, env = "CANAVERAL_HOST_EXECUTOR_QUEUE")]
    queue: PathBuf,
    #[arg(long)]
    config: PathBuf,
    /// The journal UUID that `host_executor_namespace_foreign` logged.
    #[arg(long)]
    previous_journal: Uuid,
}

#[cfg(not(target_os = "linux"))]
impl ClearNamespace {
    pub(crate) fn run(self) -> Result<serde_json::Value, Failure> {
        let _ = (self.queue, self.config, self.previous_journal);
        Err(local("host_executor_requires_linux"))
    }
}

/// Takes the executor's queue lock. A running executor holds it, so holding
/// it also proves the executor stays stopped meanwhile.
#[cfg(any(target_os = "linux", test))]
pub(super) fn own_queue(queue: &std::path::Path) -> Result<std::fs::File, Failure> {
    private_file::private_state_dir(queue)
        .map_err(|_| local("host_executor_engine_unavailable"))?;
    let owner = private_file::open_private(&queue.join("supervisor.lock"), true)
        .map_err(|_| local("host_executor_engine_unavailable"))?;
    owner
        .try_lock()
        .map_err(|_| local("host_executor_already_owned"))?;
    Ok(owner)
}

/// Names an operator's refused namespace clear. Nothing was deleted.
#[cfg(any(target_os = "linux", test))]
pub(super) fn clear_refusal_condition(refusal: &canaveral_container::ClearRefusal) -> &'static str {
    use canaveral_container::ClearRefusal::*;
    match refusal {
        LiveJournal => "host_executor_namespace_is_live",
        Absent => "host_executor_namespace_absent",
        OtherLabel(_) => "host_executor_namespace_label_mismatch",
        Present(_) | ReplicasRemain => "host_executor_namespace_not_empty",
    }
}

/// This journal's emptied namespace stayed in place; the reason says why.
#[cfg(any(target_os = "linux", test))]
pub(super) const NAMESPACE_RETAINED: &str = "host_executor_namespace_retained";
/// A retained namespace is tried again no sooner than this.
#[cfg(any(target_os = "linux", test))]
pub(super) const NAMESPACE_RETRY: std::time::Duration = std::time::Duration::from_secs(30);
/// An idle host keeps its emptied namespace, and the images in it, this long
/// before removing it. A replacement dispatched after a restart or redeploy
/// arrives well inside it and finds its images in place.
#[cfg(any(target_os = "linux", test))]
pub(super) const NAMESPACE_SETTLE: std::time::Duration = std::time::Duration::from_secs(60);

/// Paces the removal of this journal's own namespace once the host has held
/// no execution for the settle period, and names each changed outcome once. A failure never touches
/// an execution: the namespace stays and the next idle scan retries.
#[cfg(any(target_os = "linux", test))]
#[derive(Default)]
pub(super) struct NamespaceRetirement {
    retry_at: Option<std::time::Instant>,
    reported: Option<&'static str>,
    idle_since: Option<std::time::Instant>,
}

#[cfg(any(target_os = "linux", test))]
impl NamespaceRetirement {
    /// An execution is queued or running, which includes preparing its
    /// images, so the settle period starts again once the host is idle.
    pub(super) fn busy(&mut self) {
        self.idle_since = None;
    }

    /// Called on each idle scan: whether the host has now been idle for the
    /// settle period and no retry pause holds.
    pub(super) fn due(&mut self, now: std::time::Instant) -> bool {
        let since = *self.idle_since.get_or_insert(now);
        now >= since + NAMESPACE_SETTLE && self.retry_at.is_none_or(|at| now >= at)
    }

    /// Records the runtime's answer, or `Err` when it could not be asked.
    pub(super) fn record(
        &mut self,
        now: std::time::Instant,
        outcome: Result<Option<Result<usize, canaveral_container::ClearRefusal>>, ()>,
    ) {
        let (reason, refusal) = match outcome {
            Ok(None) => {
                *self = Self::default();
                return;
            }
            Ok(Some(Ok(images))) => {
                tracing::info!(
                    condition = "host_executor_namespace_removed",
                    images,
                    "removed this journal's emptied container namespace"
                );
                *self = Self::default();
                return;
            }
            Ok(Some(Err(refusal))) => (clear_refusal_condition(&refusal), Some(refusal)),
            Err(()) => ("host_executor_engine_unavailable", None),
        };
        if self.reported != Some(reason) {
            tracing::warn!(
                condition = NAMESPACE_RETAINED,
                reason,
                ?refusal,
                "kept this journal's emptied container namespace; it is tried again later"
            );
            self.reported = Some(reason);
        }
        self.retry_at = Some(now + NAMESPACE_RETRY);
    }
}

/// A create refused because the organisation's container namespace names
/// another executor journal, such as one a previous incarnation of this host
/// left behind. Every create stays refused until an operator clears it.
#[cfg(any(target_os = "linux", test))]
pub(super) const NAMESPACE_FOREIGN: &str = "host_executor_namespace_foreign";
/// Any other ownership refusal on create.
#[cfg(any(target_os = "linux", test))]
pub(super) const OWNERSHIP_REFUSED: &str = "host_executor_ownership_refused";

/// Names a create the container runtime did not apply. Only an ownership
/// refusal reads the namespace label, so the common outcomes cost no engine
/// call; a failed read still names the ownership refusal.
#[cfg(any(target_os = "linux", test))]
pub(super) fn prepare_refusal(
    result: &canaveral_container::Outcome,
    claim: impl FnOnce() -> Result<canaveral_container::NamespaceClaim, Failure>,
) -> &'static str {
    use canaveral_container::{NamespaceClaim, Outcome, Refusal};
    if *result != Outcome::Refused(Refusal::Ownership) {
        return "host_executor_prepare_unconfirmed";
    }
    match claim() {
        Ok(NamespaceClaim::OtherJournal(previous)) => {
            tracing::warn!(
                condition = NAMESPACE_FOREIGN,
                %previous,
                "the organisation's container namespace belongs to another executor journal; \
                 stop the executor and run `canaverald host-executor-clear-namespace \
                 --previous-journal <previous>` to remove it"
            );
            NAMESPACE_FOREIGN
        }
        claim => {
            tracing::warn!(
                condition = OWNERSHIP_REFUSED,
                claim = ?claim.ok(),
                "the container runtime refused ownership of this execution"
            );
            OWNERSHIP_REFUSED
        }
    }
}

#[cfg(test)]
mod endpoints;
#[cfg(any(target_os = "linux", test))]
mod fence_floor;
#[cfg(any(target_os = "linux", test))]
mod liveness;
#[cfg(any(target_os = "linux", test))]
mod output;
#[cfg(any(target_os = "linux", test))]
mod probes;
#[cfg(any(target_os = "linux", test))]
mod project_endpoints;
#[cfg(any(target_os = "linux", test))]
mod recovery;
#[cfg(any(target_os = "linux", test))]
mod threads;

#[cfg(target_os = "linux")]
mod worker;
#[cfg(all(test, target_os = "linux", feature = "native-host-fixture"))]
pub(crate) use worker::FixtureControl;

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::node_enrolment::placement::Executor;

    #[test]
    fn a_namespace_clear_needs_the_stopped_executor_and_names_each_refusal() {
        use canaveral_container::ClearRefusal::*;
        let directory = tempfile::tempdir().unwrap();
        let queue = directory.path().join("queue");
        let running = own_queue(&queue).unwrap();
        assert_eq!(
            own_queue(&queue).unwrap_err().to_string(),
            local("host_executor_already_owned").to_string()
        );
        drop(running);
        drop(own_queue(&queue).unwrap());
        for (refusal, condition) in [
            (LiveJournal, "host_executor_namespace_is_live"),
            (Absent, "host_executor_namespace_absent"),
            (OtherLabel(None), "host_executor_namespace_label_mismatch"),
            (
                Present(vec!["task t".into()]),
                "host_executor_namespace_not_empty",
            ),
            (ReplicasRemain, "host_executor_namespace_not_empty"),
        ] {
            assert_eq!(clear_refusal_condition(&refusal), condition);
        }
    }

    #[test]
    fn a_retained_namespace_is_named_once_and_retried_after_a_pause() {
        use crate::node_enrolment::mesh::tests::conditions;
        use canaveral_container::ClearRefusal::*;
        let idle = std::time::Instant::now();
        let mut retirement = NamespaceRetirement::default();
        assert!(!retirement.due(idle));
        let start = idle + NAMESPACE_SETTLE;
        assert!(retirement.due(start));
        let (_, logged) = conditions(|| {
            retirement.record(start, Ok(Some(Err(Present(vec!["lease l".into()])))));
            retirement.record(start, Ok(Some(Err(Present(vec!["lease l".into()])))));
        });
        assert_eq!(logged, [("WARN".to_owned(), NAMESPACE_RETAINED.to_owned())]);
        assert!(!retirement.due(start + NAMESPACE_RETRY - std::time::Duration::from_millis(1)));
        assert!(retirement.due(start + NAMESPACE_RETRY));
        // A changed reason is named again; a removal is named and resets.
        let (_, logged) = conditions(|| {
            retirement.record(start, Err(()));
            retirement.record(start, Ok(Some(Ok(2))));
            retirement.record(start, Ok(None));
        });
        assert_eq!(
            logged,
            [
                ("WARN".to_owned(), NAMESPACE_RETAINED.to_owned()),
                (
                    "INFO".to_owned(),
                    "host_executor_namespace_removed".to_owned()
                ),
            ]
        );
        // A reset waits out a fresh settle period before the next attempt.
        assert!(!retirement.due(start));
        assert!(retirement.due(start + NAMESPACE_SETTLE));
    }

    #[test]
    fn a_restart_keeps_the_images_for_a_replacement_dispatched_after_the_old_replicas_go() {
        let started = std::time::Instant::now();
        let at = |seconds: u64| started + std::time::Duration::from_secs(seconds);
        let mut retirement = NamespaceRetirement::default();
        // Restart containment destroys the old replicas: every scan is busy.
        retirement.busy();
        // The queue empties at 9 s; the lab saw the replacement about 5 to
        // 12 s later. Every idle scan, four a second, keeps the namespace.
        for quarter in 36..84 {
            let now = started + std::time::Duration::from_millis(quarter * 250);
            assert!(!retirement.due(now), "removed at {quarter} quarter seconds");
        }
        // The replacement is queued at 21 s, pulls, runs and later leaves.
        retirement.busy();
        // Only a full settle period of idleness after that removes it.
        assert!(!retirement.due(at(300)));
        assert!(!retirement.due(at(300) + NAMESPACE_SETTLE - std::time::Duration::from_millis(1)));
        assert!(retirement.due(at(300) + NAMESPACE_SETTLE));
        // The settle period outlasts a missed report window and a lapsed
        // mesh grant, the longest a replacement normally takes to arrive.
        assert!(NAMESPACE_SETTLE >= std::time::Duration::from_secs(25 + 20));
    }

    #[test]
    fn an_ownership_refusal_names_a_namespace_left_by_another_journal() {
        use crate::node_enrolment::mesh::tests::conditions;
        use canaveral_container::{Effect, NamespaceClaim, Outcome, Refusal};
        let refused = Outcome::Refused(Refusal::Ownership);
        let previous = Uuid::from_u128(7);
        let (named, logged) =
            conditions(|| prepare_refusal(&refused, || Ok(NamespaceClaim::OtherJournal(previous))));
        assert_eq!(named, NAMESPACE_FOREIGN);
        assert_eq!(logged, [("WARN".to_owned(), NAMESPACE_FOREIGN.to_owned())]);
        for claim in [
            Ok(NamespaceClaim::ThisJournal),
            Ok(NamespaceClaim::Absent),
            Ok(NamespaceClaim::Unlabelled),
            Err(local("host_executor_engine_unavailable")),
        ] {
            let (named, logged) = conditions(|| prepare_refusal(&refused, || claim));
            assert_eq!(named, OWNERSHIP_REFUSED);
            assert_eq!(logged, [("WARN".to_owned(), OWNERSHIP_REFUSED.to_owned())]);
        }
        // Other outcomes keep their name and never read the namespace.
        for outcome in [
            Outcome::Held,
            Outcome::Refused(Refusal::Capacity),
            Outcome::Failed(Effect::Create),
        ] {
            let (named, logged) = conditions(|| {
                prepare_refusal(&outcome, || panic!("read the namespace for {outcome:?}"))
            });
            assert_eq!(named, "host_executor_prepare_unconfirmed");
            assert!(logged.is_empty());
        }
    }

    #[test]
    fn dns_probe_waits_for_the_exact_committed_attachment() {
        let (subject, dispatch) = fixture();
        let directory = tempfile::tempdir().unwrap();
        let queue = Queue::open_with_clock(directory.path().join("queue"), subject, None).unwrap();
        queue.enqueue(&dispatch).unwrap();
        let generation = queue.intent(&dispatch).unwrap().unwrap().generation;
        let private = queue.root.join(generation.to_string());
        // Both files exist before the host creates and attaches the veth.
        for file in ["netns", "resolv.conf"] {
            private_file::write_durable(&private.join(file), b"fixture", false).unwrap();
        }
        let work = dispatch.work;
        let committed = || {
            queue
                .fixture_attachment_committed(work, generation)
                .unwrap()
        };
        assert!(!committed());
        let path = queue.path(work, "execution");
        let mut cut = recovery::Cut::<u8>::new(generation);
        cut.attach_issued = true;
        save(&path, &cut, false).unwrap();
        assert!(!committed());
        cut.attachment = Some(1);
        save(&path, &cut, true).unwrap();
        assert!(committed());
        assert!(!queue
            .fixture_attachment_committed(work, Uuid::new_v4())
            .unwrap());
        cut.done = true;
        save(&path, &cut, true).unwrap();
        assert!(!committed());
    }

    #[test]
    fn queue_scan_skips_corrupt_and_misnamed_intents() {
        let (subject, dispatch) = fixture();
        let directory = tempfile::tempdir().unwrap();
        let queue = Queue::open_with_clock(directory.path().join("queue"), subject, None).unwrap();
        queue.enqueue(&dispatch).unwrap();
        let intent = queue.intent(&dispatch).unwrap().unwrap();
        save(&queue.root.join("999-intent.json"), &intent, false).unwrap();
        private_file::write_durable(&queue.root.join("1-intent.json"), b"broken", false).unwrap();
        assert_eq!(queue.queued_intents().unwrap(), vec![intent]);
    }

    #[test]
    fn retired_queue_row_cleanup_resumes_and_preserves_a_namespace_pin() {
        let (subject, dispatch) = fixture();
        let directory = tempfile::tempdir().unwrap();
        let queue = Queue::open_with_clock(directory.path().join("queue"), subject, None).unwrap();
        queue.enqueue(&dispatch).unwrap();
        let intent = queue.intent(&dispatch).unwrap().unwrap();
        let private = queue.root.join(intent.generation.to_string());
        let pin = private.join("netns");
        private_file::write_durable(&pin, b"", false).unwrap();
        let receipt = queue.path(dispatch.work, "receipt");
        private_file::write_durable(&receipt, b"fixture", false).unwrap();
        assert!(queue.prune_retired_sidecars(&intent).is_err());
        assert!(receipt.exists() && pin.exists());
        private_file::remove_durable(&pin).unwrap();
        queue.prune_retired_sidecars(&intent).unwrap();
        let reopened = Queue::open_with_clock(queue.root.clone(), subject, None).unwrap();
        assert_eq!(reopened.intent(&dispatch).unwrap(), Some(intent.clone()));
        reopened.prune_retired_sidecars(&intent).unwrap();
        reopened
            .remove_execution_rows(&intent, &["intent", "execution"])
            .unwrap();
        assert!(!private.exists() && !receipt.exists());
        assert!(reopened.intent(&dispatch).unwrap().is_none());
    }

    #[test]
    fn acknowledged_prelaunch_refusal_prunes_without_a_lease_record() {
        let (subject, dispatch) = fixture();
        let directory = tempfile::tempdir().unwrap();
        let queue = Queue::open_with_clock(directory.path().join("queue"), subject, None).unwrap();
        queue.enqueue(&dispatch).unwrap();
        let intent = queue.intent(&dispatch).unwrap().unwrap();
        queue
            .refuse(&intent, "host_executor_first_placement_refused")
            .unwrap();
        let cut = recovery::Cut::<u8> {
            done: true,
            ..recovery::Cut::new(intent.generation)
        };
        let path = queue.path(dispatch.work, "execution");
        save(&path, &cut, false).unwrap();
        let mut report = RemoteProgress {
            work: dispatch.work,
            sequence: 3,
            result: refused(),
        };
        let mut wrong = report;
        wrong.work.permit.reservation_revision = Some(99);
        queue.acknowledge_terminal(wrong).unwrap();
        assert!(!queue.retirement_confirmed(&intent, &[]));
        assert!(!queue.retirement_confirmed(&intent, &[intent.generation]));
        report.result = RemoteResult::Exited {
            container: 0,
            exit_status: 0,
        };
        queue.acknowledge_terminal(report).unwrap();
        assert!(!queue.retirement_confirmed(&intent, &[]));
        report.result = refused();
        let marker = queue.path(dispatch.work, "terminal-ack");
        std::fs::create_dir(&marker).unwrap();
        queue.acknowledge_terminal(report).unwrap();
        assert!(!queue.retirement_confirmed(&intent, &[]));
        std::fs::remove_dir(&marker).unwrap();
        // A receipt from another generation of the same work is not this
        // execution's terminal result.
        let receipt_path = queue.path(dispatch.work, "receipt");
        let original = std::fs::read(&receipt_path).unwrap();
        let mut stale: Receipt = load(&receipt_path).unwrap().unwrap();
        stale.generation = Uuid::new_v4();
        save(&receipt_path, &stale, true).unwrap();
        queue.acknowledge_terminal(report).unwrap();
        assert!(!queue.retirement_confirmed(&intent, &[]));
        private_file::write_durable(&receipt_path, &original, true).unwrap();
        queue.acknowledge_terminal(report).unwrap();
        let reopened = Queue::open_with_clock(queue.root.clone(), subject, None).unwrap();
        assert!(reopened.retirement_confirmed(&intent, &[]));
        let mut other = intent.clone();
        other.generation = Uuid::new_v4();
        assert!(!reopened.retirement_confirmed(&other, &[intent.generation]));
        // Simulate a crash after the intent was durably removed.
        reopened.prune_retired_sidecars(&intent).unwrap();
        reopened
            .remove_execution_rows(&intent, &["intent"])
            .unwrap();
        assert!(path.exists());
        assert!(reopened.queued_intents().unwrap().is_empty());
        assert!(!path.exists());
        assert!(!reopened.retirement_confirmed(&intent, &[]));
        // A report acknowledgement already in flight can finish after the
        // reaper removes the cut. This sidecar is also safe to remove.
        let ack = reopened.path(intent.dispatch.work, "terminal-ack");
        save(
            &ack,
            &TerminalAck {
                work: dispatch.work,
                generation: intent.generation,
            },
            false,
        )
        .unwrap();
        assert!(reopened.queued_intents().unwrap().is_empty());
        assert!(!ack.exists());
        // A cut whose cleanup is not done stays, with its acknowledgement,
        // even when no intent remains.
        save(&path, &recovery::Cut::<u8>::new(intent.generation), false).unwrap();
        save(
            &ack,
            &TerminalAck {
                work: dispatch.work,
                generation: intent.generation,
            },
            false,
        )
        .unwrap();
        assert!(reopened.queued_intents().unwrap().is_empty());
        assert!(path.exists() && ack.exists());
    }

    #[test]
    fn renewal_recording_failure_is_counted_and_visible_after_reopen() {
        use canaveral_supervisor::Outcome;
        let (subject, dispatch) = fixture();
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("queue");
        let queue = Queue::open_with_clock(root.clone(), subject, None).unwrap();
        queue.enqueue(&dispatch).unwrap();
        let intent = queue.intent(&dispatch).unwrap().unwrap();
        let path = queue.path(dispatch.work, "renewal-status");
        assert_eq!(
            queue.track_renewal_recording(&intent, Ok(1)).unwrap(),
            Some(1)
        );
        assert!(!path.exists());
        for (index, outcome) in [Outcome::WrongRenewalPolicy, Outcome::JournalFull]
            .into_iter()
            .enumerate()
        {
            assert_eq!(
                queue
                    .track_renewal_recording::<()>(&intent, Err(outcome))
                    .unwrap(),
                None
            );
            let status: RenewalStatus = load(&path).unwrap().unwrap();
            assert_eq!(status.condition.as_deref(), Some(RENEWAL_RECORDING_FAILED));
            assert_eq!(status.recording_failures, index as u64 + 1);
            assert_eq!(status.work, dispatch.work);
            assert_eq!(status.generation, intent.generation);
        }
        let reopened = Queue::open_with_clock(root, subject, None).unwrap();
        assert_eq!(
            reopened.track_renewal_recording(&intent, Ok(2)).unwrap(),
            Some(2)
        );
        let status: RenewalStatus = load(&path).unwrap().unwrap();
        assert_eq!(status.condition, None);
        assert_eq!(status.recording_failures, 2);
    }

    #[test]
    fn authority_loss_is_named_in_the_receipt_and_survives_cleanup() {
        let (subject, dispatch) = fixture();
        let directory = tempfile::tempdir().unwrap();
        let queue = Queue::open_with_clock(directory.path().join("queue"), subject, None).unwrap();
        queue.enqueue(&dispatch).unwrap();
        let intent = queue.intent(&dispatch).unwrap().unwrap();
        let path = queue.path(dispatch.work, "receipt");
        let condition = || load::<Receipt>(&path).unwrap().unwrap().condition;
        let boot = Uuid::from_u128(33);
        let running = Some((boot, Instant(10)));
        queue
            .save_receipt(&intent, boot, Instant(50), RemoteResult::Started)
            .unwrap();
        assert_eq!(queue.result(&dispatch, running), RemoteResult::Started);
        for loss in [
            liveness::AuthorityLoss::LeaseExpired,
            liveness::AuthorityLoss::AttachmentCutoff,
            liveness::AuthorityLoss::AttachmentRenewalUnconfirmed,
            liveness::AuthorityLoss::AssignmentFenced,
            liveness::AuthorityLoss::ClockUnavailable,
        ] {
            queue
                .record_authority_loss(&intent, loss, &"fixture")
                .unwrap();
            assert_eq!(queue.result(&dispatch, running), RemoteResult::Unknown);
            assert_eq!(condition().as_deref(), Some(loss.condition()));
            assert!(loss.condition().starts_with("host_executor_"));
            // Cleanup rewrites an unknown receipt before it stops anything.
            queue
                .save_receipt(&intent, Uuid::nil(), Instant(0), RemoteResult::Unknown)
                .unwrap();
            assert_eq!(condition().as_deref(), Some(loss.condition()));
        }
        let reopened = Queue::open_with_clock(queue.root.clone(), subject, None).unwrap();
        reopened
            .save_receipt(&intent, Uuid::nil(), Instant(0), RemoteResult::Unknown)
            .unwrap();
        assert_eq!(
            condition().as_deref(),
            Some("host_executor_boot_clock_unavailable")
        );
        reopened
            .save_receipt(&intent, Uuid::nil(), Instant(0), RemoteResult::Absent)
            .unwrap();
        assert_eq!(
            condition().as_deref(),
            Some("host_executor_boot_clock_unavailable")
        );
        assert_eq!(reopened.result(&dispatch, running), RemoteResult::Absent);
        let exited = RemoteResult::Exited {
            container: 0,
            exit_status: 1,
        };
        reopened
            .save_receipt(&intent, Uuid::nil(), Instant(0), exited)
            .unwrap();
        assert_eq!(condition(), None);
        assert_eq!(reopened.result(&dispatch, running), exited);
        // Another execution's condition is never carried over.
        reopened
            .record_authority_loss(&intent, liveness::AuthorityLoss::LeaseExpired, &"fixture")
            .unwrap();
        let other = Intent {
            generation: Uuid::from_u128(99),
            ..intent.clone()
        };
        reopened
            .save_receipt(&other, Uuid::nil(), Instant(0), RemoteResult::Unknown)
            .unwrap();
        assert_eq!(condition(), None);
    }

    #[tokio::test]
    async fn a_second_control_voter_is_refused_by_name_before_contact() {
        let checkpoint = super::super::control::renewal_tests::heartbeat_tls()
            .await
            .checkpoint;
        let [voters] = checkpoint.voter_sets.as_slice() else {
            panic!("fixture has one voter set");
        };
        let sole = *voters.iter().next().unwrap();
        let (control, roster) = sole_control_voter(&checkpoint).unwrap();
        assert_eq!(control, sole);
        assert_eq!(roster.keys.len(), 1);
        let second = Uuid::from_u128(4242);
        let mut joined = checkpoint.clone();
        joined.voter_sets = vec![[sole, second].into_iter().collect()];
        let authority = joined.authorities[&sole].clone();
        joined.authorities.insert(second, authority);
        let mut joint = checkpoint.clone();
        joint.voter_sets.push([sole, second].into_iter().collect());
        let mut replaced = checkpoint.clone();
        replaced.voter_sets.push([second].into_iter().collect());
        for checkpoint in [joined, joint, replaced] {
            assert!(matches!(
                sole_control_voter(&checkpoint),
                Err(Failure::Local(name))
                if name == super::super::renewal::StartupRefusal::RequiresSingleVoter.condition()
            ));
        }
    }

    #[tokio::test]
    async fn a_failed_handoff_is_refused_only_while_no_intent_is_on_disk() {
        let (subject, dispatch) = fixture();
        let directory = tempfile::tempdir().unwrap();
        let queue = Queue::open_with_clock(directory.path().join("queue"), subject, None).unwrap();
        let mut wrong = dispatch.clone();
        wrong.work.permit.reservation_revision = None;
        assert!(queue.enqueue(&wrong).is_err());
        assert_eq!(queue.start(&wrong).await, refused());
        // A conflicting intent reachable on disk can still be launched.
        let mut conflicting = dispatch.clone();
        conflicting.spec.name.push_str("-earlier");
        queue.enqueue(&conflicting).unwrap();
        assert!(queue.enqueue(&dispatch).is_err());
        assert_eq!(queue.start(&dispatch).await, RemoteResult::Unknown);
    }

    pub(in crate::node_enrolment) fn fixture() -> (SubjectId, RemoteDispatch) {
        let subject = SubjectId {
            installation_id: Uuid::from_u128(1),
            node_id: Uuid::from_u128(2),
            incarnation: 4,
        };
        let work = PermanentWork {
            object: Object {
                id: Uuid::from_u128(3),
                collection: Collection::Permanent {
                    project: ProjectScope {
                        organisation_id: Uuid::from_u128(5),
                        project_id: Uuid::from_u128(6),
                    },
                    resource_kind: PermanentKind::Service,
                },
            },
            replica: 0,
            permit: ReportPermit {
                id: 8,
                reservation_revision: Some(12),
                protection: PermanentProtection::Local,
                node: subject.actor(),
                generation: 1,
            },
        };
        let manifest = RegistryBlob {
            digest: format!("sha256:{}", "a".repeat(64)),
            size: 642,
            media_type: "application/vnd.oci.image.manifest.v1+json".into(),
        };
        (
            subject,
            RemoteDispatch {
                work,
                assignment_id: permanent_assignment(work.object, work.replica),
                spec: PermanentSpec {
                    schema_version: 1,
                    name: "fixture".into(),
                    workload: PermanentConfig::Service(ServiceSpec {
                        architecture: "aarch64".into(),
                        containers: vec![],
                        replicas: 1,
                    }),
                },
                images: [(
                    Uuid::from_u128(9),
                    RegistryImageDescriptor {
                        name: RegistryRepository {
                            registry: "registry.example".into(),
                            repository: "fixture/hello".into(),
                        },
                        root: manifest.clone(),
                        manifest,
                        platform: RegistryPlatform::Arm64,
                    },
                )]
                .into(),
                progress: None,
            },
        )
    }

    #[tokio::test]
    async fn superseded_dispatch_observes_only_its_durable_terminal_receipt() {
        let (subject, original) = fixture();
        let directory = tempfile::tempdir().unwrap();
        let queue = Queue::open_with_clock(directory.path().join("queue"), subject, None).unwrap();
        queue.enqueue(&original).unwrap();
        let intent = queue.intent(&original).unwrap().unwrap();
        let mut retiring = original.clone();
        retiring.spec.name.push_str("-edited");
        retiring.images.clear();
        retiring.progress = Some(RemoteProgress {
            work: original.work,
            sequence: 3,
            result: RemoteResult::Unknown,
        });
        assert!(queue.enqueue(&retiring).is_err());
        assert_eq!(queue.start(&retiring).await, RemoteResult::Unknown);
        assert_eq!(queue.observe(&retiring).await, RemoteResult::Unknown);
        assert!(queue.retirement_confirmed(&intent, &[intent.generation]));
        queue
            .save_receipt(
                &intent,
                Uuid::from_u128(77),
                Instant(u64::MAX),
                RemoteResult::Started,
            )
            .unwrap();
        assert_eq!(queue.observe(&retiring).await, RemoteResult::Unknown);
        queue
            .save_receipt(&intent, Uuid::nil(), Instant(0), RemoteResult::Absent)
            .unwrap();
        let reopened = Queue::open_with_clock(queue.root.clone(), subject, None).unwrap();
        assert!(!reopened.retirement_confirmed(&intent, &[intent.generation]));
        assert_eq!(reopened.observe(&retiring).await, RemoteResult::Absent);
        reopened
            .acknowledge_terminal(RemoteProgress {
                work: retiring.work,
                sequence: 4,
                result: RemoteResult::Absent,
            })
            .unwrap();
        assert!(reopened.retirement_confirmed(&intent, &[intent.generation]));

        let mut wrong = retiring.clone();
        wrong.work.permit.generation += 1;
        wrong.progress.as_mut().unwrap().work = wrong.work;
        assert_eq!(reopened.observe(&wrong).await, RemoteResult::Unknown);
        wrong = retiring.clone();
        wrong.assignment_id = Uuid::nil();
        assert_eq!(reopened.observe(&wrong).await, RemoteResult::Unknown);
        let wrong_intent = Intent {
            generation: Uuid::from_u128(99),
            ..intent
        };
        reopened
            .save_receipt(&wrong_intent, Uuid::nil(), Instant(0), RemoteResult::Absent)
            .unwrap();
        assert_eq!(reopened.observe(&retiring).await, RemoteResult::Unknown);
    }

    #[tokio::test]
    async fn executor_observes_exact_durable_work_without_launching() {
        let (subject, mut dispatch) = fixture();
        let directory = tempfile::tempdir().unwrap();
        let queue =
            Queue::open_with_clock(directory.path().join("private"), subject, None).unwrap();
        assert_eq!(queue.observe(&dispatch).await, RemoteResult::Unknown);
        assert!(queue.intent(&dispatch).unwrap().is_none());
        assert_eq!(queue.start(&dispatch).await, RemoteResult::Unknown);
        let intent = queue.intent(&dispatch).unwrap().unwrap();
        let restarted = Queue::open_with_clock(queue.root.clone(), subject, None).unwrap();
        dispatch.progress = Some(RemoteProgress {
            work: dispatch.work,
            sequence: 2,
            result: RemoteResult::Unknown,
        });
        assert_eq!(restarted.start(&dispatch).await, RemoteResult::Unknown);
        assert_eq!(restarted.intent(&dispatch).unwrap(), Some(intent.clone()));
        let boot = Uuid::from_u128(33);
        let mut receipt = Receipt {
            work: dispatch.work,
            generation: intent.generation,
            boot,
            valid_through: Instant(50),
            result: RemoteResult::Started,
            condition: None,
        };
        save(&queue.path(dispatch.work, "receipt"), &receipt, false).unwrap();
        assert_eq!(
            queue.result(&dispatch, Some((boot, Instant(49)))),
            RemoteResult::Started
        );
        assert_eq!(
            queue.result(&dispatch, Some((boot, Instant(50)))),
            RemoteResult::Unknown
        );
        assert_eq!(
            queue.result(&dispatch, Some((Uuid::nil(), Instant(49)))),
            RemoteResult::Unknown
        );
        let mut changed = dispatch.clone();
        let PermanentConfig::Service(service) = &mut changed.spec.workload else {
            unreachable!();
        };
        service.replicas += 1;
        assert_eq!(queue.intent(&changed).unwrap(), Some(intent.clone()));
        changed.spec.name.push_str("-changed");
        assert!(queue.intent(&changed).is_err());
        let path = queue.path(dispatch.work, "receipt");
        receipt.generation = Uuid::nil();
        save(&path, &receipt, true).unwrap();
        assert_eq!(
            queue.result(&dispatch, Some((boot, Instant(49)))),
            RemoteResult::Unknown
        );
        receipt.generation = intent.generation;
        save(&path, &receipt, true).unwrap();
        dispatch.work.permit.reservation_revision = Some(13);
        assert_eq!(
            queue.result(&dispatch, Some((boot, Instant(49)))),
            RemoteResult::Unknown
        );
        assert!(queue.enqueue(&dispatch).is_err());
    }

    #[tokio::test]
    async fn proven_absence_is_terminal_and_bound_to_the_exact_intent() {
        let (subject, dispatch) = fixture();
        let directory = tempfile::tempdir().unwrap();
        let queue =
            Queue::open_with_clock(directory.path().join("private"), subject, None).unwrap();
        assert_eq!(queue.start(&dispatch).await, RemoteResult::Unknown);
        let intent = queue.intent(&dispatch).unwrap().unwrap();
        let path = queue.path(dispatch.work, "receipt");
        let mut receipt = Receipt {
            work: dispatch.work,
            generation: intent.generation,
            boot: Uuid::nil(),
            valid_through: Instant(0),
            result: RemoteResult::Absent,
            condition: None,
        };
        save(&path, &receipt, false).unwrap();
        // Absence needs no live clock, unlike a running receipt.
        assert_eq!(queue.result(&dispatch, None), RemoteResult::Absent);
        assert_eq!(queue.observe(&dispatch).await, RemoteResult::Absent);
        // A committed absence report confirms retirement for pruning.
        let report = RemoteProgress {
            work: dispatch.work,
            sequence: 4,
            result: RemoteResult::Absent,
        };
        assert!(!queue.retirement_confirmed(&intent, &[]));
        placement::Executor::acknowledge_terminal(&queue, report).unwrap();
        assert!(queue.retirement_confirmed(&intent, &[]));
        receipt.generation = Uuid::from_u128(77);
        save(&path, &receipt, true).unwrap();
        assert_eq!(queue.result(&dispatch, None), RemoteResult::Unknown);
        // A dispatch that carries a different command conflicts with the
        // queued intent instead of replacing it.
        let mut substituted = dispatch.clone();
        let PermanentConfig::Service(service) = &mut substituted.spec.workload else {
            unreachable!()
        };
        service.containers.push(ServiceContainer {
            name: "client".into(),
            image: ImageRef {
                id: Uuid::from_u128(5),
            },
            resources: Resources::default(),
            ports: Vec::new(),
            health_check: None,
            restart_policy: RestartPolicy::Never,
            volumes: Vec::new(),
            secrets: Vec::new(),
            command: Some(vec!["/bin/sh".into()]),
            args: None,
        });
        assert!(queue.intent(&substituted).is_err());
    }
}
