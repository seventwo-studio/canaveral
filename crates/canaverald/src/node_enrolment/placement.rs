use super::*;
use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;

pub(super) const REPLY_BYTES: usize = 512 * 1024;
pub(super) const ENDPOINT_PAGE_SIZE: u16 = 64;
// Up to 64 host slices and 3,904 ready replicas, one row per replica.
pub(super) const PROJECT_ENDPOINT_REPLY_BYTES: usize = 1024 * 1024;
const JOURNAL: &str = "remote-dispatch.json";
const OBSERVATION_PREFIX: &str = "remote-dispatch-observe-";
/// The wait between full scans of this node's dispatches.
const SCAN_PAUSE: Duration = Duration::from_secs(2);
/// The wait between the requests of one scan. Each running execution takes
/// a poll and a report per scan, so with N of them its report cadence is
/// about `SCAN_PAUSE + (2N + 1) * SCAN_STEP` plus round trips: about 3 s
/// alone and 7 s with the eight a host can run. A running sample leaves a
/// consumer 14 s, so that keeps 7 s of slack. One request per step keeps
/// the loop within 20 of a node's 32 placement requests per five seconds.
const SCAN_STEP: Duration = Duration::from_millis(250);
/// A poll needs a mesh grant: an open gate, a verified direct path to the
/// controller and at least 10 s left. Without one the member withholds the
/// poll, so no new work is dispatched, but it keeps observing and reporting
/// the work already executing on this host.
pub(super) const POLL_WITHHELD: &str = "placement_poll_withheld";
/// Control refused a report on executing work as out of sequence, for
/// example a probe result after the running observation lapsed during a
/// cut. The member observes that work again at the next scan step, with or
/// without a mesh grant, and reports from the progress control last
/// acknowledged. A second refusal before an accepted report drops the work
/// until a poll delivers it again.
pub(super) const REPORT_RESYNC: &str = "placement_report_resync";
/// Launch milestones on the member: a poll delivered work to start, the
/// executor took the dispatch (its `result` is normally `unknown`, because
/// the worker launches after the handoff), and control acknowledged the
/// first running report. Each carries the milliseconds since the dispatch
/// was received.
pub(super) const DISPATCH_RECEIVED: &str = "placement_dispatch_received";
pub(super) const START_HANDED_OFF: &str = "placement_start_handed_off";
pub(super) const START_CONFIRMED: &str = "placement_start_confirmed";

#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "operation", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum Request {
    Poll {
        nonce: Uuid,
        after: Option<Uuid>,
    },
    Report {
        nonce: Uuid,
        progress: RemoteProgress,
    },
    Authorize {
        claim: Box<super::first_placement::Claim>,
    },
    FenceFloor {
        nonce: Uuid,
        executions: Vec<Uuid>,
    },
    NetworkSync {
        nonce: Uuid,
        change: Option<NetworkChange>,
        member: Option<PermanentWork>,
    },
    ProjectEndpoints {
        nonce: Uuid,
        consumer: PermanentWork,
    },
    ServiceEndpoints {
        nonce: Uuid,
        consumer: PermanentWork,
        object: Object,
        after: Option<ServiceEndpointCursor>,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum NetworkChange {
    Activate {
        project: ProjectScope,
        generation: Version,
        range_base: std::net::Ipv4Addr,
        range_prefix: u8,
    },
    Cleanup {
        project: ProjectScope,
        generation: Version,
        retirement: Option<Version>,
    },
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "operation", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum Reply {
    Challenge {
        nonce: Uuid,
        challenge: Uuid,
        controller: NodeActor,
        recipient: SubjectId,
    },
    Dispatch {
        nonce: Uuid,
        controller: NodeActor,
        recipient: SubjectId,
        epoch: u64,
        revision: u64,
        dispatch: Option<Box<RemoteDispatch>>,
        next_after: Option<Uuid>,
    },
    Reported {
        nonce: Uuid,
        recipient: SubjectId,
        progress: RemoteProgress,
    },
    Authority {
        grant: Box<super::first_placement::Grant>,
    },
    SharedContainerHost {
        nonce: Uuid,
    },
    FenceFloor {
        nonce: Uuid,
        controller: NodeActor,
        recipient: SubjectId,
        fenced: Vec<Uuid>,
    },
    NetworkSync {
        nonce: Uuid,
        controller: NodeActor,
        recipient: SubjectId,
        networks: Vec<HostProjectNetwork>,
        member_address: Option<std::net::Ipv4Addr>,
    },
    ProjectEndpoints {
        nonce: Uuid,
        controller: NodeActor,
        recipient: SubjectId,
        snapshot: ProjectEndpointSnapshot,
    },
    Endpoints {
        nonce: Uuid,
        controller: NodeActor,
        recipient: SubjectId,
        object: Object,
        page: ServiceEndpointPage,
    },
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Proof {
    pub challenge: Uuid,
    pub remaining_ms: u64,
}

/// start is called only after local intent and control acceptance are durable.
/// observe must inspect this exact execution and cannot create, start or
/// destroy anything. An unprovable outcome is RemoteResult::Unknown.
pub(crate) trait Executor: Send + Sync {
    fn start<'a>(
        &'a self,
        dispatch: &'a RemoteDispatch,
    ) -> std::pin::Pin<Box<dyn Future<Output = RemoteResult> + Send + 'a>>;
    fn observe<'a>(
        &'a self,
        dispatch: &'a RemoteDispatch,
    ) -> std::pin::Pin<Box<dyn Future<Output = RemoteResult> + Send + 'a>>;

    fn acknowledge_terminal(&self, _progress: RemoteProgress) -> Result<(), Failure> {
        Ok(())
    }
}

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(tag = "phase", rename_all = "snake_case")]
enum Stage {
    Prepared { work: PermanentWork },
    Executing { work: PermanentWork },
    Report { progress: RemoteProgress },
}

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Journal {
    subject: SubjectId,
    revision: u64,
    active: Option<Stage>,
}

pub(super) struct Member {
    journal: Journal,
    file: std::path::PathBuf,
    after: Option<Uuid>,
    poll_failed: bool,
    observations: std::path::PathBuf,
    observation_after: u64,
    /// Dispatches this member has seen executing, with the progress control
    /// last acknowledged, so their reports continue while polls are
    /// withheld. Memory only: after a restart a poll must deliver them first.
    executing: BTreeMap<u64, RemoteDispatch>,
    /// Permits delivered by the scan under way. A complete scan drops the
    /// executing work it no longer delivers.
    scanned: BTreeSet<u64>,
    scan_complete: bool,
    /// Whether the last poll was withheld for want of a mesh grant.
    withheld: bool,
    /// The last permit observed in the current withheld sweep, if one is
    /// under way.
    sweep: Option<u64>,
    /// Executing permits whose last report control refused as out of
    /// sequence and that have had no report accepted since.
    out_of_sequence: BTreeSet<u64>,
    /// The executing permit to observe again before anything else.
    resync: Option<u64>,
    /// When each launch this member has not yet seen running was
    /// received, for the launch milestones only.
    launches: BTreeMap<u64, std::time::Instant>,
    /// Whether the pending report last failed for want of a connection to
    /// control. It is retried at the next scan step, so it reaches control
    /// within a step of the path coming back rather than after a full pause.
    report_unreached: bool,
}

impl Member {
    pub(super) fn open(directory: &Path, subject: SubjectId) -> Result<Self, Failure> {
        let file = directory.join(JOURNAL);
        let journal = load::<Journal>(&file)?;
        let journal = match journal {
            Some(journal) if journal.subject == subject => journal,
            Some(_) => return Err(local("dispatch journal belongs to another enrolment")),
            None => {
                let journal = Journal {
                    subject,
                    revision: 0,
                    active: None,
                };
                save(&file, &journal, false)?;
                journal
            }
        };
        Ok(Self {
            journal,
            file,
            after: None,
            poll_failed: false,
            observations: directory.to_path_buf(),
            observation_after: 0,
            executing: BTreeMap::new(),
            scanned: BTreeSet::new(),
            scan_complete: false,
            withheld: false,
            sweep: None,
            out_of_sequence: BTreeSet::new(),
            resync: None,
            launches: BTreeMap::new(),
            report_unreached: false,
        })
    }

    /// How long to wait before the next pass: a short step while a scan is
    /// under way (a report to send, more dispatches to poll or more executing
    /// work to observe while polls are withheld, or a pending report that
    /// last failed for want of a connection), otherwise and after any other
    /// failure a full pause.
    pub(super) fn next_pause(&self, passed: bool) -> Duration {
        let report = matches!(self.journal.active, Some(Stage::Report { .. }));
        let mid_scan = self.after.is_some()
            || self.resync.is_some()
            || (self.withheld && self.sweep.is_some())
            || report;
        if (passed && mid_scan) || (!passed && report && self.report_unreached) {
            SCAN_STEP
        } else {
            SCAN_PAUSE
        }
    }

    fn set(&mut self, journal: Journal) -> Result<(), Failure> {
        save(&self.file, &journal, true)?;
        self.journal = journal;
        Ok(())
    }

    fn retain_observation(&self, dispatch: &RemoteDispatch) -> Result<(), Failure> {
        save(&self.observation_file(dispatch.work), dispatch, true)
    }

    fn observation_file(&self, work: PermanentWork) -> std::path::PathBuf {
        self.observations
            .join(format!("{OBSERVATION_PREFIX}{}", work.permit.id))
    }

    fn forget_observation(&self, work: PermanentWork) -> Result<(), Failure> {
        private_file::remove_durable(&self.observation_file(work))
            .map_err(|_| local("could not remove dispatch observation"))
    }

    async fn observe_detached(&mut self, executor: &dyn Executor) -> Result<(), Failure> {
        let entries = std::fs::read_dir(&self.observations)
            .map_err(|_| local("could not read dispatch observation directory"))?;
        let mut next = None;
        for entry in entries {
            let entry = entry.map_err(|_| local("could not read dispatch observation entry"))?;
            let Some(id) = entry
                .file_name()
                .to_str()
                .and_then(|name| name.strip_prefix(OBSERVATION_PREFIX))
                .and_then(|id| id.parse::<u64>().ok())
            else {
                continue;
            };
            if id > self.observation_after && next.as_ref().is_none_or(|(before, _)| id < *before) {
                next = Some((id, entry.path()));
            }
        }
        let Some((id, path)) = next else {
            self.observation_after = 0;
            return Ok(());
        };
        self.observation_after = id;
        let Some(dispatch) = load::<RemoteDispatch>(&path)? else {
            return Ok(());
        };
        if dispatch.work.node() != self.journal.subject.actor() || dispatch.work.permit.id != id {
            return Err(local("dispatch observation belongs to another execution"));
        }
        if matches!(
            tokio::time::timeout(DEADLINE, executor.observe(&dispatch)).await,
            Ok(RemoteResult::Exited { .. } | RemoteResult::Refused { .. } | RemoteResult::Absent)
        ) {
            self.forget_observation(dispatch.work)?;
        }
        Ok(())
    }

    pub(super) async fn pass<F, Fut>(
        &mut self,
        probe: &mesh::Probe,
        executor: Option<&dyn Executor>,
        exchange: &mut F,
    ) -> Result<(), Failure>
    where
        F: FnMut(Request, mesh::Probe) -> Fut,
        Fut: Future<Output = Result<Reply, Failure>>,
    {
        let subject = self.journal.subject;
        if let Some(Stage::Report { progress }) = self.journal.active {
            let sent = send_report(subject, progress, probe, exchange).await;
            self.report_unreached = matches!(sent, Err(Failure::Network));
            match sent {
                Ok(()) => {
                    if let Some(executor) = executor {
                        acknowledge_terminal(executor, progress)?;
                    }
                    self.forget_observation(progress.work)?;
                    self.acknowledged(progress);
                }
                Err(Failure::Api(code)) if definitive_report_refusal(code) => {
                    log_report_refusal(progress, code);
                    self.after = None;
                    let permit = progress.work.permit.id;
                    // The refused report is never sent again, and control
                    // keeps its sequence check. One fresh observation,
                    // numbered after the acknowledged progress, gets one
                    // more chance before the work waits for a poll.
                    if code == ErrorCode::PermanentReportStale
                        && self
                            .executing
                            .get(&permit)
                            .is_some_and(|dispatch| dispatch.work == progress.work)
                        && self.out_of_sequence.insert(permit)
                    {
                        tracing::info!(
                            condition = REPORT_RESYNC,
                            permit,
                            sequence = progress.sequence,
                            "dispatch report out of sequence; observing again from the acknowledged progress"
                        );
                        self.resync = Some(permit);
                    } else {
                        self.out_of_sequence.remove(&permit);
                        self.executing.remove(&permit);
                    }
                }
                Err(error) => return Err(error),
            }
            self.set(Journal {
                active: None,
                ..self.journal
            })?;
            return Ok(());
        }
        if let Some(permit) = self.resync.take() {
            // A report needs no mesh grant, so this does not wait for one.
            let dispatch = self.executing.get(&permit).cloned();
            if let (Some(executor), Some(dispatch), None) =
                (executor, dispatch, self.journal.active)
            {
                return self.observe_executing(executor, &dispatch).await;
            }
        }
        if self.withheld && self.sweep.is_some() {
            return self.report_executing(executor).await;
        }
        if self.after.is_none() {
            // A new scan. A complete previous one shows which executing work
            // control still delivers.
            let scanned = std::mem::take(&mut self.scanned);
            if std::mem::take(&mut self.scan_complete) {
                self.executing.retain(|permit, _| scanned.contains(permit));
                self.launches.retain(|permit, _| scanned.contains(permit));
            }
        }
        let nonce = Uuid::new_v4();
        let polled = async {
            let reply = exchange(
                Request::Poll {
                    nonce,
                    after: self.after,
                },
                probe.clone(),
            )
            .await?;
            let Reply::Dispatch {
                nonce: echoed,
                controller,
                recipient,
                epoch,
                revision,
                dispatch,
                next_after,
            } = reply
            else {
                return Err(crypto_error());
            };
            if recipient != subject
                || echoed != nonce
                || epoch != EPOCH
                || revision < self.journal.revision
            {
                return Err(local("stale or foreign placement reply"));
            }
            if dispatch.as_ref().is_some_and(|dispatch| {
                let work = dispatch.work;
                work.node() != subject.actor()
                    || work.permit.reservation_revision.is_none()
                    || dispatch.assignment_id != permanent_assignment(work.object, work.replica)
                    || dispatch
                        .progress
                        .is_some_and(|progress| progress.work != work)
            }) {
                return Err(local("dispatch belongs to a different execution"));
            }
            Ok((controller, revision, dispatch, next_after))
        }
        .await;
        let (controller, revision, dispatch, next_after) = match polled {
            Ok(reply) => reply,
            Err(Failure::Local(reason)) if reason == POLL_WITHHELD => {
                if !self.withheld {
                    tracing::warn!(
                        condition = POLL_WITHHELD,
                        executing = self.executing.len(),
                        "placement poll withheld: mesh grant unavailable; reporting executing work only"
                    );
                }
                self.withheld = true;
                self.after = None;
                return self.report_executing(executor).await;
            }
            Err(error) => {
                if !std::mem::replace(&mut self.poll_failed, true) {
                    tracing::warn!(
                        condition = "placement_poll_failed",
                        control_condition = super::member::control_contact_condition(&error),
                        %error,
                        "dispatch poll failed",
                    );
                }
                return Err(error);
            }
        };
        if std::mem::take(&mut self.poll_failed) {
            tracing::warn!(
                condition = "placement_poll_recovered",
                "dispatch poll recovered"
            );
        }
        self.withheld = false;
        self.sweep = None;
        self.after = next_after;
        self.scan_complete = next_after.is_none();
        let Some(dispatch) = dispatch else {
            if next_after.is_none() {
                // A full scan did not deliver this work. Prepared work has no
                // side effects. An uncertain launch keeps its observation file.
                if let Some(Stage::Prepared { work }) = self.journal.active {
                    self.forget_observation(work)?;
                }
                if self.journal.active.is_some() {
                    self.set(Journal {
                        revision,
                        active: None,
                        ..self.journal
                    })?;
                }
                if let Some(executor) = executor {
                    self.observe_detached(executor).await?;
                }
            }
            return Ok(());
        };
        let work = dispatch.work;
        self.scanned.insert(work.permit.id);
        let progress = dispatch.progress;
        if matches!(
            progress.map(|progress| progress.result),
            Some(RemoteResult::Refused { .. } | RemoteResult::Exited { .. } | RemoteResult::Absent)
        ) {
            self.executing.remove(&work.permit.id);
            if let (Some(executor), Some(progress)) = (executor, progress) {
                acknowledge_terminal(executor, progress)?;
            }
            return Ok(());
        }
        let start = match self.journal.active {
            Some(Stage::Prepared { work: active }) if active == work => true,
            Some(Stage::Executing { work: active }) if active == work => false,
            None if progress.is_none() => true,
            None => false,
            _ => return Ok(()),
        };
        if start {
            let received = *self
                .launches
                .entry(work.permit.id)
                .or_insert_with(std::time::Instant::now);
            tracing::info!(
                condition = DISPATCH_RECEIVED,
                service = %work.object.id,
                replica = work.replica,
                permit = work.permit.id,
                since_received_ms = elapsed_ms(received),
                "dispatch received to start"
            );
            self.set(Journal {
                revision,
                active: Some(Stage::Prepared { work }),
                ..self.journal
            })?;
            let accepted = RemoteProgress {
                work,
                sequence: 1,
                result: RemoteResult::Accepted,
            };
            match send_report(subject, accepted, probe, exchange).await {
                Ok(()) => {}
                Err(Failure::Api(code)) if definitive_report_refusal(code) => {
                    log_report_refusal(accepted, code);
                    self.launches.remove(&work.permit.id);
                    self.forget_observation(work)?;
                    self.set(Journal {
                        active: None,
                        ..self.journal
                    })?;
                    return Ok(());
                }
                Err(error) => {
                    self.after = None;
                    return Err(error);
                }
            }
            if executor.is_some() {
                self.retain_observation(&dispatch)?;
            }
            self.set(Journal {
                active: Some(Stage::Executing { work }),
                ..self.journal
            })?;
            // Check the gate after the last durable step, immediately before dispatch.
            if !mesh::probe_grant(probe, controller.node_id)
                .await
                .is_some_and(|remaining| remaining > 0)
            {
                // This pass knows it never called start. A crash before
                // saving this fact still recovers conservatively via observe.
                self.set(Journal {
                    active: Some(Stage::Prepared { work }),
                    ..self.journal
                })?;
                self.forget_observation(work)?;
                self.after = None;
                return Err(Failure::Api(ErrorCode::Unavailable));
            }
        }
        let result = match (start, executor) {
            (true, Some(executor)) => tokio::time::timeout(DEADLINE, executor.start(&dispatch))
                .await
                .unwrap_or(RemoteResult::Unknown),
            (false, Some(executor)) => tokio::time::timeout(DEADLINE, executor.observe(&dispatch))
                .await
                .unwrap_or(RemoteResult::Unknown),
            (true, None) => RemoteResult::Refused {
                reason: RemoteRefusal::NoExecutor,
            },
            (false, None) => RemoteResult::Unknown,
        };
        if result == RemoteResult::Accepted {
            return Err(local("executor returned an invalid result"));
        }
        if start {
            tracing::info!(
                condition = START_HANDED_OFF,
                permit = work.permit.id,
                ?result,
                since_received_ms = self.launches.get(&work.permit.id).map(|at| elapsed_ms(*at)),
                "dispatch handed to the executor"
            );
        }
        if executor.is_some() {
            self.executing.insert(work.permit.id, (*dispatch).clone());
        }
        if result != RemoteResult::Started
            && progress.is_some_and(|previous| result == previous.result)
        {
            self.forget_observation(work)?;
            self.set(Journal {
                revision,
                active: None,
                ..self.journal
            })?;
            return Ok(());
        }
        if !start && executor.is_some() {
            self.retain_observation(&dispatch)?;
        }
        let next = RemoteProgress {
            work,
            sequence: progress.map_or(2, |previous| previous.sequence.saturating_add(1)),
            result,
        };
        self.set(Journal {
            revision,
            active: Some(Stage::Report { progress: next }),
            ..self.journal
        })?;
        Ok(())
    }

    /// Control committed this progress: later reports of the same work
    /// follow it, and terminal work is no longer executing.
    fn acknowledged(&mut self, progress: RemoteProgress) {
        let permit = progress.work.permit.id;
        self.out_of_sequence.remove(&permit);
        if progress.result == RemoteResult::Started {
            if let Some(received) = self.launches.remove(&permit) {
                tracing::info!(
                    condition = START_CONFIRMED,
                    permit,
                    sequence = progress.sequence,
                    since_received_ms = elapsed_ms(received),
                    "control acknowledged the first running report"
                );
            }
        }
        if matches!(
            progress.result,
            RemoteResult::Refused { .. } | RemoteResult::Exited { .. } | RemoteResult::Absent
        ) {
            self.launches.remove(&permit);
            self.executing.remove(&permit);
        } else if let Some(dispatch) = self
            .executing
            .get_mut(&permit)
            .filter(|dispatch| dispatch.work == progress.work)
        {
            dispatch.progress = Some(progress);
        }
    }

    /// While polls are withheld, observe the next executing dispatch and
    /// queue its report. Observation cannot create, start or destroy
    /// anything, and a report needs no mesh grant: control still checks the
    /// host's standing, enrolment key, incarnation and execution fence. One
    /// sweep visits each executing dispatch once at the scan step, and the
    /// next one starts with another poll attempt.
    async fn report_executing(&mut self, executor: Option<&dyn Executor>) -> Result<(), Failure> {
        let withheld = Failure::Local(POLL_WITHHELD);
        let Some(executor) = executor else {
            return Err(withheld);
        };
        if self.journal.active.is_some() {
            return Err(withheld);
        }
        let from = self.sweep.map_or(0, |last| last.saturating_add(1));
        let Some(dispatch) = self.executing.range(from..).next().map(|(_, d)| d.clone()) else {
            self.sweep = None;
            return Err(withheld);
        };
        let permit = dispatch.work.permit.id;
        self.sweep = self
            .executing
            .range(permit.saturating_add(1)..)
            .next()
            .map(|_| permit);
        self.observe_executing(executor, &dispatch).await
    }

    /// Observe one executing dispatch and queue its report, numbered after
    /// the progress control last acknowledged.
    async fn observe_executing(
        &mut self,
        executor: &dyn Executor,
        dispatch: &RemoteDispatch,
    ) -> Result<(), Failure> {
        let result = tokio::time::timeout(DEADLINE, executor.observe(dispatch))
            .await
            .unwrap_or(RemoteResult::Unknown);
        if result == RemoteResult::Accepted {
            return Err(local("executor returned an invalid result"));
        }
        let progress = dispatch.progress;
        if result != RemoteResult::Started
            && progress.is_some_and(|previous| result == previous.result)
        {
            return Ok(());
        }
        let next = RemoteProgress {
            work: dispatch.work,
            sequence: progress.map_or(2, |previous| previous.sequence.saturating_add(1)),
            result,
        };
        self.set(Journal {
            active: Some(Stage::Report { progress: next }),
            ..self.journal
        })?;
        Ok(())
    }
}

fn acknowledge_terminal(executor: &dyn Executor, progress: RemoteProgress) -> Result<(), Failure> {
    if matches!(
        progress.result,
        RemoteResult::Refused { .. } | RemoteResult::Exited { .. } | RemoteResult::Absent
    ) {
        executor.acknowledge_terminal(progress)?;
    }
    Ok(())
}

fn definitive_report_refusal(code: ErrorCode) -> bool {
    matches!(
        code,
        ErrorCode::PermanentReportAuthority
            | ErrorCode::PermanentReportStale
            | ErrorCode::StaleIncarnation
            | ErrorCode::NotFound
            | ErrorCode::InvalidCredentials
            | ErrorCode::Unauthenticated
            | ErrorCode::Forbidden
            | ErrorCode::InvalidRequest
    )
}

fn elapsed_ms(since: std::time::Instant) -> u64 {
    u64::try_from(since.elapsed().as_millis()).unwrap_or(u64::MAX)
}

fn log_report_refusal(progress: RemoteProgress, code: ErrorCode) {
    tracing::warn!(
        permit = progress.work.permit.id,
        sequence = progress.sequence,
        code = code.code(),
        "dispatch report permanently refused"
    );
}

async fn send_report<F, Fut>(
    subject: SubjectId,
    progress: RemoteProgress,
    probe: &mesh::Probe,
    exchange: &mut F,
) -> Result<(), Failure>
where
    F: FnMut(Request, mesh::Probe) -> Fut,
    Fut: Future<Output = Result<Reply, Failure>>,
{
    let nonce = Uuid::new_v4();
    let reply = exchange(Request::Report { nonce, progress }, probe.clone())
        .await
        .inspect_err(|error| {
            let field = match (&progress.result, error) {
                (RemoteResult::Probe { sample }, Failure::Api(ErrorCode::InvalidRequest)) => {
                    if sample.version != 1 {
                        "progress.result.sample.version"
                    } else if !(1..=MAX_API_INTEGER).contains(&sample.sequence) {
                        "progress.result.sample.sequence"
                    } else {
                        "progress.result.sample.container"
                    }
                }
                (_, Failure::Api(ErrorCode::PermanentReportAuthority)) => "progress.work",
                (_, Failure::Api(ErrorCode::PermanentReportStale)) => "progress",
                _ => "",
            };
            tracing::debug!(
                request = "report",
                path = "placement_v1/report",
                field,
                %error,
                "execution progress report held"
            );
        })?;
    match reply {
        Reply::Reported {
            nonce: echoed,
            recipient,
            progress: applied,
        } if echoed == nonce && recipient == subject && applied == progress => {
            if let RemoteResult::Probe { sample } = applied.result {
                tracing::debug!(
                    request = "report",
                    path = "placement_v1/report",
                    container = sample.container,
                    sequence = sample.sequence,
                    passed = sample.passed,
                    "control committed service probe"
                );
            }
            Ok(())
        }
        _ => Err(crypto_error()),
    }
}

pub(super) async fn run_member<F, Fut>(
    directory: &Path,
    subject: SubjectId,
    probe: mesh::Probe,
    executor: Option<&dyn Executor>,
    mut exchange: F,
) where
    F: FnMut(Request, mesh::Probe) -> Fut,
    Fut: Future<Output = Result<Reply, Failure>>,
{
    let Ok(mut member) = Member::open(directory, subject) else {
        tracing::error!("remote dispatch journal unavailable");
        std::future::pending::<()>().await;
        return;
    };
    loop {
        let passed = member.pass(&probe, executor, &mut exchange).await.is_ok();
        tokio::time::sleep(member.next_pause(passed)).await;
    }
}

pub(super) async fn committed_clock(store: &canaveral_store::SqliteStore) -> Result<u64, Failure> {
    let reply = store
        .read(Query {
            actor: Actor::Internal,
            at: 0,
            kind: QueryKind::Clock,
        })
        .await
        .map_err(|_| Failure::Api(ErrorCode::Unavailable))?
        .map_err(Failure::Api)?;
    match reply.value {
        View::Clock(clock) => Ok(clock),
        _ => Err(crypto_error()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        cell::{Cell, RefCell},
        future::ready,
        sync::atomic::{AtomicBool, AtomicUsize, Ordering},
    };

    struct FakeExecutor {
        starts: AtomicUsize,
        observes: AtomicUsize,
        acknowledgements: AtomicUsize,
        fail_acknowledgement: AtomicBool,
        observation: RemoteResult,
    }

    impl FakeExecutor {
        fn new(observation: RemoteResult) -> Self {
            Self {
                starts: 0.into(),
                observes: 0.into(),
                acknowledgements: 0.into(),
                fail_acknowledgement: false.into(),
                observation,
            }
        }
    }

    impl Executor for FakeExecutor {
        fn acknowledge_terminal(&self, _: RemoteProgress) -> Result<(), Failure> {
            if self.fail_acknowledgement.swap(false, Ordering::SeqCst) {
                return Err(local("simulated acknowledgement write failure"));
            }
            self.acknowledgements.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }

        fn start<'a>(
            &'a self,
            _: &'a RemoteDispatch,
        ) -> std::pin::Pin<Box<dyn Future<Output = RemoteResult> + Send + 'a>> {
            self.starts.fetch_add(1, Ordering::SeqCst);
            Box::pin(ready(RemoteResult::Started))
        }

        fn observe<'a>(
            &'a self,
            _: &'a RemoteDispatch,
        ) -> std::pin::Pin<Box<dyn Future<Output = RemoteResult> + Send + 'a>> {
            self.observes.fetch_add(1, Ordering::SeqCst);
            Box::pin(ready(self.observation))
        }
    }

    fn subject() -> SubjectId {
        SubjectId {
            installation_id: Uuid::from_u128(1),
            node_id: Uuid::from_u128(2),
            incarnation: 1,
        }
    }

    #[tokio::test]
    async fn poll_status_recovers_only_after_a_current_dispatch_reply() {
        let directory = tempfile::tempdir().unwrap();
        let subject = subject();
        let mut member = Member::open(directory.path(), subject).unwrap();
        let (probe, _unused) = mesh::probe_channel();
        let mut refused = |_, _| ready(Err(Failure::Api(ErrorCode::Unavailable)));
        for _ in 0..2 {
            assert!(member.pass(&probe, None, &mut refused).await.is_err());
            assert!(member.poll_failed);
        }
        let reply = |nonce| Reply::Dispatch {
            nonce,
            controller: subject.actor(),
            recipient: subject,
            epoch: EPOCH,
            revision: 1,
            dispatch: None,
            next_after: None,
        };
        let mut stale = |_, _| ready(Ok(reply(Uuid::nil())));
        assert!(member.pass(&probe, None, &mut stale).await.is_err());
        assert!(member.poll_failed);
        let mut current = |request, _| {
            let Request::Poll { nonce, .. } = request else {
                panic!("expected poll");
            };
            ready(Ok(reply(nonce)))
        };
        member.pass(&probe, None, &mut current).await.unwrap();
        assert!(!member.poll_failed);
    }

    #[tokio::test]
    async fn terminal_cleanup_acknowledgement_requires_exact_committed_reply() {
        let directory = tempfile::tempdir().unwrap();
        let subject = subject();
        let mut member = Member::open(directory.path(), subject).unwrap();
        let progress = RemoteProgress {
            work: dispatch().work,
            sequence: 3,
            result: RemoteResult::Refused {
                reason: RemoteRefusal::ExecutorRefused,
            },
        };
        let executor = FakeExecutor::new(RemoteResult::Unknown);
        let (probe, _unused) = mesh::probe_channel();
        member
            .set(Journal {
                active: Some(Stage::Report { progress }),
                ..member.journal
            })
            .unwrap();
        let mut exchange = |request, _| {
            let Request::Report { nonce, progress } = request else {
                panic!("expected report")
            };
            ready(Ok(Reply::Reported {
                nonce,
                recipient: subject,
                progress: RemoteProgress {
                    sequence: progress.sequence + 1,
                    ..progress
                },
            }))
        };
        assert!(member
            .pass(&probe, Some(&executor), &mut exchange)
            .await
            .is_err());
        assert_eq!(executor.acknowledgements.load(Ordering::SeqCst), 0);
        let mut exchange = |request, _| {
            let Request::Report {
                nonce,
                progress: submitted,
            } = request
            else {
                panic!("expected retried report")
            };
            assert_eq!(submitted, progress);
            ready(Ok(Reply::Reported {
                nonce,
                recipient: subject,
                progress,
            }))
        };
        executor.fail_acknowledgement.store(true, Ordering::SeqCst);
        assert!(member
            .pass(&probe, Some(&executor), &mut exchange)
            .await
            .is_err());
        drop(member);
        let mut member = Member::open(directory.path(), subject).unwrap();
        assert!(matches!(member.journal.active, Some(Stage::Report { .. })));
        member
            .pass(&probe, Some(&executor), &mut exchange)
            .await
            .unwrap();
        assert_eq!(executor.acknowledgements.load(Ordering::SeqCst), 1);
        assert!(member.journal.active.is_none());
    }

    fn control() -> NodeActor {
        NodeActor {
            node_id: Uuid::from_u128(3),
            incarnation: 1,
        }
    }

    fn dispatch() -> RemoteDispatch {
        let project = ProjectScope {
            organisation_id: Uuid::from_u128(4),
            project_id: Uuid::from_u128(5),
        };
        let work = PermanentWork {
            object: Object {
                collection: Collection::Permanent {
                    project,
                    resource_kind: PermanentKind::Service,
                },
                id: Uuid::from_u128(6),
            },
            replica: 0,
            permit: ReportPermit {
                id: 8,
                reservation_revision: Some(9),
                protection: PermanentProtection::Local,
                node: subject().actor(),
                generation: 1,
            },
        };
        RemoteDispatch {
            work,
            assignment_id: permanent_assignment(work.object, work.replica),
            spec: PermanentSpec {
                schema_version: 1,
                name: "fixture".into(),
                workload: PermanentConfig::Service(ServiceSpec {
                    architecture: "aarch64".into(),
                    replicas: 1,
                    containers: vec![],
                }),
            },
            images: Default::default(),
            progress: None,
        }
    }

    async fn probing(
        probe: &mesh::Probe,
        rx: &mut tokio::sync::mpsc::Receiver<(Uuid, tokio::sync::oneshot::Sender<Option<u64>>)>,
    ) {
        let (node, reply) = tokio::time::timeout(Duration::from_secs(3), rx.recv())
            .await
            .expect("final mesh gate was not checked")
            .unwrap();
        assert_eq!(node, control().node_id);
        assert!(reply.send(Some(15_000)).is_ok());
        assert!(!probe.is_closed());
    }

    #[tokio::test]
    async fn dispatch_journal_restarts_at_each_cut_and_retries_lost_receipts() {
        let dir = tempfile::tempdir().unwrap();
        let first = dispatch();
        let subject = subject();
        let executor = FakeExecutor::new(RemoteResult::Started);
        let current = RefCell::new(None::<RemoteProgress>);
        let lose = RefCell::new(Some(RemoteResult::Accepted));
        let mut exchange = |request, _: mesh::Probe| {
            ready(match request {
                Request::Poll { nonce, .. } => Ok(Reply::Dispatch {
                    nonce,
                    controller: control(),
                    recipient: subject,
                    epoch: EPOCH,
                    revision: 10,
                    dispatch: Some(Box::new(RemoteDispatch {
                        progress: *current.borrow(),
                        ..first.clone()
                    })),
                    next_after: None,
                }),
                Request::Report { nonce, progress } => {
                    let latest = *current.borrow();
                    assert!(
                        latest == Some(progress)
                            || progress.sequence == latest.map_or(1, |latest| latest.sequence + 1)
                    );
                    current.replace(Some(progress));
                    if *lose.borrow() == Some(progress.result) {
                        lose.replace(None);
                        Err(Failure::Network)
                    } else {
                        Ok(Reply::Reported {
                            nonce,
                            recipient: subject,
                            progress,
                        })
                    }
                }
                Request::Authorize { .. }
                | Request::FenceFloor { .. }
                | Request::ServiceEndpoints { .. }
                | Request::ProjectEndpoints { .. }
                | Request::NetworkSync { .. } => {
                    panic!("unexpected lease request")
                }
            })
        };
        let (probe, mut probes) = mesh::probe_channel();

        let mut member = Member::open(dir.path(), subject).unwrap();
        assert!(member
            .pass(&probe, Some(&executor), &mut exchange)
            .await
            .is_err());
        assert_eq!(executor.starts.load(Ordering::SeqCst), 0);
        let mut member = Member::open(dir.path(), subject).unwrap();
        let (result, ()) = tokio::join!(
            member.pass(&probe, Some(&executor), &mut exchange),
            probing(&probe, &mut probes),
        );
        result.unwrap();
        assert_eq!(executor.starts.load(Ordering::SeqCst), 1);

        // A crash before sending the final report replays only the journaled
        // result, including when the acknowledgement is lost after apply.
        lose.replace(Some(RemoteResult::Started));
        let mut member = Member::open(dir.path(), subject).unwrap();
        assert!(member
            .pass(&probe, Some(&executor), &mut exchange)
            .await
            .is_err());
        assert_eq!(current.borrow().unwrap().result, RemoteResult::Started);
        let mut member = Member::open(dir.path(), subject).unwrap();
        member
            .pass(&probe, Some(&executor), &mut exchange)
            .await
            .unwrap();
        assert!(member.journal.active.is_none());
        assert_eq!(executor.starts.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn stale_local_stage_does_not_block_new_dispatch_after_a_full_scan() {
        let subject = subject();
        let old = dispatch();
        let mut next = old.clone();
        next.work.permit.id += 1;
        let old_id = old.work.permit.id;
        for stage in [
            Stage::Prepared { work: old.work },
            Stage::Executing { work: old.work },
        ] {
            let directory = tempfile::tempdir().unwrap();
            let mut member = Member::open(directory.path(), subject).unwrap();
            member
                .set(Journal {
                    active: Some(stage),
                    ..member.journal
                })
                .unwrap();
            let executing = matches!(stage, Stage::Executing { .. });
            if executing {
                member.retain_observation(&old).unwrap();
            }
            let mut member = Member::open(directory.path(), subject).unwrap();
            let executor = FakeExecutor::new(RemoteResult::Unknown);
            let cursor = Uuid::from_u128(51);
            let observed_old = Cell::new(false);
            let mut exchange = |request, _: mesh::Probe| {
                ready(match request {
                    Request::Authorize { .. }
                    | Request::FenceFloor { .. }
                    | Request::ServiceEndpoints { .. }
                    | Request::ProjectEndpoints { .. }
                    | Request::NetworkSync { .. } => {
                        panic!("placement journal fixture received an executor request")
                    }
                    Request::Poll { nonce, after } => Ok(Reply::Dispatch {
                        nonce,
                        controller: control(),
                        recipient: subject,
                        epoch: EPOCH,
                        revision: 10,
                        dispatch: after.is_none().then(|| Box::new(next.clone())),
                        next_after: after.is_none().then_some(cursor),
                    }),
                    Request::Report { nonce, progress } => {
                        assert_ne!(progress.work.permit.id, old_id);
                        assert_eq!(observed_old.get(), executing);
                        Ok(Reply::Reported {
                            nonce,
                            recipient: subject,
                            progress,
                        })
                    }
                })
            };
            let (probe, mut probes) = mesh::probe_channel();
            member
                .pass(&probe, Some(&executor), &mut exchange)
                .await
                .unwrap();
            assert!(
                member.journal.active.is_some(),
                "partial scan cleared the stage"
            );
            member
                .pass(&probe, Some(&executor), &mut exchange)
                .await
                .unwrap();
            assert!(
                member.journal.active.is_none(),
                "full scan did not clear the stage"
            );
            observed_old.set(executor.observes.load(Ordering::SeqCst) == 1);

            tokio::time::timeout(Duration::from_secs(3), async {
                let (result, ()) = tokio::join!(
                    member.pass(&probe, Some(&executor), &mut exchange),
                    probing(&probe, &mut probes),
                );
                result.unwrap();
            })
            .await
            .expect("new work blocked behind retired stage");
            assert_eq!(executor.starts.load(Ordering::SeqCst), 1);
            assert_eq!(member.observation_file(old.work).exists(), executing);
        }
    }

    #[tokio::test]
    async fn every_running_execution_reports_within_seven_seconds_inside_its_budget() {
        let directory = tempfile::tempdir().unwrap();
        let subject = subject();
        let dispatches: Vec<_> = (0..8u16)
            .map(|replica| {
                let mut next = dispatch();
                next.work.replica = replica;
                next.work.permit.id = 8 + u64::from(replica);
                next.assignment_id = permanent_assignment(next.work.object, replica);
                next.progress = Some(RemoteProgress {
                    work: next.work,
                    sequence: 2,
                    result: RemoteResult::Started,
                });
                next
            })
            .collect();
        let executor = FakeExecutor::new(RemoteResult::Started);
        let mut member = Member::open(directory.path(), subject).unwrap();
        let (probe, _probes) = mesh::probe_channel();
        // Time advances only by the loop's own pauses: round trips are zero.
        let clock = Cell::new(Duration::ZERO);
        let requests = RefCell::new(Vec::new());
        let reports = RefCell::new(std::collections::BTreeMap::<u64, Vec<Duration>>::new());
        let mut exchange = |request, _: mesh::Probe| {
            requests.borrow_mut().push(clock.get());
            ready(match request {
                Request::Poll { nonce, after } => {
                    let index = after.map_or(0, |cursor| cursor.as_u128() as usize + 1);
                    Ok(Reply::Dispatch {
                        nonce,
                        controller: control(),
                        recipient: subject,
                        epoch: EPOCH,
                        revision: 10,
                        dispatch: dispatches.get(index).cloned().map(Box::new),
                        next_after: (index + 1 < dispatches.len())
                            .then(|| Uuid::from_u128(index as u128)),
                    })
                }
                Request::Report { nonce, progress } => {
                    reports
                        .borrow_mut()
                        .entry(progress.work.permit.id)
                        .or_default()
                        .push(clock.get());
                    Ok(Reply::Reported {
                        nonce,
                        recipient: subject,
                        progress,
                    })
                }
                _ => panic!("member loop sent an executor request"),
            })
        };
        while clock.get() < Duration::from_secs(120) {
            let passed = member
                .pass(&probe, Some(&executor), &mut exchange)
                .await
                .is_ok();
            assert!(passed);
            clock.set(clock.get() + member.next_pause(passed));
        }
        let reports = reports.into_inner();
        assert_eq!(reports.len(), dispatches.len());
        for times in reports.values() {
            let widest = times
                .windows(2)
                .map(|pair| pair[1] - pair[0])
                .max()
                .unwrap();
            assert!(widest <= Duration::from_secs(7), "{widest:?}");
        }
        let requests = requests.into_inner();
        for (index, start) in requests.iter().enumerate() {
            let within = requests[index..]
                .iter()
                .take_while(|at| **at - *start < MIN_HEARTBEAT)
                .count();
            assert!(within <= 20, "{within} requests in one window");
        }
    }

    #[tokio::test]
    async fn final_gate_refusal_records_unstarted_work_and_recovers() {
        let directory = tempfile::tempdir().unwrap();
        let subject = subject();
        let dispatch = dispatch();
        let work = dispatch.work;
        let mut member = Member::open(directory.path(), subject).unwrap();
        let executor = FakeExecutor::new(RemoteResult::Unknown);
        let accepted = Cell::new(None);
        let mut exchange = |request, _: mesh::Probe| {
            ready(Ok(match request {
                Request::Authorize { .. }
                | Request::FenceFloor { .. }
                | Request::ServiceEndpoints { .. }
                | Request::ProjectEndpoints { .. }
                | Request::NetworkSync { .. } => {
                    panic!("placement journal fixture received an executor request")
                }
                Request::Poll { nonce, .. } => Reply::Dispatch {
                    nonce,
                    controller: control(),
                    recipient: subject,
                    epoch: EPOCH,
                    revision: 10,
                    dispatch: Some(Box::new(RemoteDispatch {
                        progress: accepted.get(),
                        ..dispatch.clone()
                    })),
                    next_after: Some(Uuid::from_u128(51)),
                },
                Request::Report { nonce, progress } => {
                    assert_eq!(
                        (progress.work, progress.result),
                        (work, RemoteResult::Accepted)
                    );
                    accepted.set(Some(progress));
                    Reply::Reported {
                        nonce,
                        recipient: subject,
                        progress,
                    }
                }
            }))
        };
        let (probe, receiver) = mesh::probe_channel();
        drop(receiver);
        assert!(matches!(
            member.pass(&probe, Some(&executor), &mut exchange).await,
            Err(Failure::Api(ErrorCode::Unavailable))
        ));
        assert_eq!(executor.starts.load(Ordering::SeqCst), 0);
        let mut member = Member::open(directory.path(), subject).unwrap();
        assert!(
            matches!(member.journal.active, Some(Stage::Prepared { work: saved }) if saved == work)
        );
        assert!(!member.observation_file(work).exists());
        let (probe, mut probes) = mesh::probe_channel();
        tokio::time::timeout(Duration::from_secs(3), async {
            let (result, ()) = tokio::join!(
                member.pass(&probe, Some(&executor), &mut exchange),
                probing(&probe, &mut probes),
            );
            result.unwrap();
        })
        .await
        .expect("recovered start did not check the final gate");
        assert_eq!(executor.starts.load(Ordering::SeqCst), 1);
        assert_eq!(executor.observes.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn definitive_report_refusals_do_not_wedge_dispatch() {
        let subject = subject();
        let progress = RemoteProgress {
            work: dispatch().work,
            sequence: 2,
            result: RemoteResult::Started,
        };
        let (probe, _) = mesh::probe_channel();
        for code in [
            ErrorCode::PermanentReportAuthority,
            ErrorCode::PermanentReportStale,
            ErrorCode::NotFound,
            ErrorCode::StaleIncarnation,
            ErrorCode::InvalidCredentials,
            ErrorCode::Unauthenticated,
            ErrorCode::Forbidden,
            ErrorCode::InvalidRequest,
        ] {
            let directory = tempfile::tempdir().unwrap();
            let mut member = Member::open(directory.path(), subject).unwrap();
            member
                .set(Journal {
                    active: Some(Stage::Report { progress }),
                    ..member.journal
                })
                .unwrap();
            for transient in [ErrorCode::Unavailable, ErrorCode::RateLimited] {
                let mut retry = |_, _: mesh::Probe| ready(Err(Failure::Api(transient)));
                assert!(matches!(member.pass(&probe, None, &mut retry).await,
                    Err(Failure::Api(code)) if code == transient));
                assert!(matches!(member.journal.active, Some(Stage::Report { .. })));
            }
            let mut refuse = |request, _: mesh::Probe| {
                assert!(
                    matches!(request, Request::Report { progress: sent, .. } if sent == progress)
                );
                ready(Err(Failure::Api(code)))
            };
            member.pass(&probe, None, &mut refuse).await.unwrap();
            let mut member = Member::open(directory.path(), subject).unwrap();
            let mut poll = |request, _: mesh::Probe| {
                let Request::Poll { nonce, after: None } = request else {
                    panic!("refused report is still pending");
                };
                ready(Ok(Reply::Dispatch {
                    nonce,
                    controller: control(),
                    recipient: subject,
                    epoch: EPOCH,
                    revision: 1,
                    dispatch: None,
                    next_after: None,
                }))
            };
            member.pass(&probe, None, &mut poll).await.unwrap();
        }
    }

    /// A report that fails for want of a connection to control is retried
    /// at the next scan step, so after a cut it reaches control within a
    /// step of the path coming back instead of up to a full pause later.
    /// An answer from control, such as unavailable or rate limited, still
    /// waits a full pause, and no step sends more than one request.
    #[tokio::test]
    async fn an_unreached_report_is_retried_at_the_next_scan_step() {
        let directory = tempfile::tempdir().unwrap();
        let subject = subject();
        let progress = RemoteProgress {
            work: dispatch().work,
            sequence: 2,
            result: RemoteResult::Started,
        };
        let (probe, _) = mesh::probe_channel();
        let mut member = Member::open(directory.path(), subject).unwrap();
        member
            .set(Journal {
                active: Some(Stage::Report { progress }),
                ..member.journal
            })
            .unwrap();
        for transient in [ErrorCode::Unavailable, ErrorCode::RateLimited] {
            let mut answer = |_, _: mesh::Probe| ready(Err(Failure::Api(transient)));
            assert!(member.pass(&probe, None, &mut answer).await.is_err());
            assert_eq!(member.next_pause(false), SCAN_PAUSE);
        }

        // Control is unreachable until 40 s, then accepts the report.
        let clock = Cell::new(Duration::ZERO);
        let restored = Duration::from_secs(40);
        let attempts = RefCell::new(Vec::new());
        let mut exchange = |request, _: mesh::Probe| {
            let Request::Report {
                nonce,
                progress: sent,
            } = request
            else {
                panic!("a pending report goes first");
            };
            assert_eq!(sent, progress);
            attempts.borrow_mut().push(clock.get());
            ready(if clock.get() < restored {
                Err(Failure::Network)
            } else {
                Ok(Reply::Reported {
                    nonce,
                    recipient: subject,
                    progress,
                })
            })
        };
        while member.journal.active.is_some() {
            let passed = member.pass(&probe, None, &mut exchange).await.is_ok();
            assert!(passed || matches!(member.journal.active, Some(Stage::Report { .. })));
            clock.set(clock.get() + member.next_pause(passed));
        }
        let attempts = attempts.into_inner();
        let accepted = *attempts.last().unwrap();
        assert!(accepted >= restored && accepted < restored + SCAN_STEP);
        assert!(attempts
            .windows(2)
            .all(|pair| pair[1] - pair[0] == SCAN_STEP));
        // Twenty requests per five seconds, within a node's placement limit.
        assert_eq!(attempts.len(), 161);
    }

    #[tokio::test]
    async fn definitive_acceptance_refusal_discards_never_launched_work() {
        let directory = tempfile::tempdir().unwrap();
        let mut member = Member::open(directory.path(), subject()).unwrap();
        let dispatch = dispatch();
        let work = dispatch.work;
        // Crash after retaining the dispatch but before marking Executing.
        member.retain_observation(&dispatch).unwrap();
        member
            .set(Journal {
                active: Some(Stage::Prepared { work }),
                ..member.journal
            })
            .unwrap();
        let mut member = Member::open(directory.path(), subject()).unwrap();
        let executor = FakeExecutor::new(RemoteResult::Unknown);
        let (probe, _) = mesh::probe_channel();
        let mut exchange = |request, _: mesh::Probe| {
            ready(match request {
                Request::Authorize { .. }
                | Request::FenceFloor { .. }
                | Request::ServiceEndpoints { .. }
                | Request::ProjectEndpoints { .. }
                | Request::NetworkSync { .. } => {
                    panic!("placement journal fixture received an executor request")
                }
                Request::Poll { nonce, .. } => Ok(Reply::Dispatch {
                    nonce,
                    controller: control(),
                    recipient: subject(),
                    epoch: EPOCH,
                    revision: 1,
                    dispatch: Some(Box::new(dispatch.clone())),
                    next_after: Some(dispatch.assignment_id),
                }),
                Request::Report { progress, .. } => {
                    assert_eq!(
                        (progress.work, progress.result),
                        (work, RemoteResult::Accepted)
                    );
                    Err(Failure::Api(ErrorCode::PermanentReportStale))
                }
            })
        };
        member
            .pass(&probe, Some(&executor), &mut exchange)
            .await
            .unwrap();
        assert_eq!(executor.starts.load(Ordering::SeqCst), 0);
        assert!(member.journal.active.is_none());
        assert!(!member.observation_file(work).exists());
    }

    #[tokio::test]
    async fn uncertain_execution_reopens_for_observation_only() {
        let directory = tempfile::tempdir().unwrap();
        let subject = subject();
        let dispatch = dispatch();
        let mut member = Member::open(directory.path(), subject).unwrap();
        member
            .set(Journal {
                revision: 5,
                active: Some(Stage::Executing {
                    work: dispatch.work,
                }),
                ..member.journal
            })
            .unwrap();
        let mut member = Member::open(directory.path(), subject).unwrap();
        let (probe, _) = mesh::probe_channel();
        let executor = FakeExecutor::new(RemoteResult::Unknown);
        let mut exchange = |request, _: mesh::Probe| {
            let Request::Poll { nonce, .. } = request else {
                panic!("expected poll");
            };
            ready(Ok(Reply::Dispatch {
                nonce,
                controller: control(),
                recipient: subject,
                epoch: EPOCH,
                revision: 5,
                dispatch: Some(Box::new(RemoteDispatch {
                    progress: Some(RemoteProgress {
                        work: dispatch.work,
                        sequence: 1,
                        result: RemoteResult::Accepted,
                    }),
                    ..dispatch.clone()
                })),
                next_after: None,
            }))
        };
        member
            .pass(&probe, Some(&executor), &mut exchange)
            .await
            .unwrap();
        assert!(
            matches!(member.journal.active, Some(Stage::Report { progress })
            if progress.work == dispatch.work && progress.result == RemoteResult::Unknown && progress.sequence == 2)
        );
        assert_eq!(executor.starts.load(Ordering::SeqCst), 0);
        assert_eq!(executor.observes.load(Ordering::SeqCst), 1);
        assert!(Member::open(
            directory.path(),
            SubjectId {
                incarnation: 2,
                ..subject
            }
        )
        .is_err());
    }

    #[tokio::test]
    async fn committed_proven_absence_is_never_started_or_observed_again() {
        let directory = tempfile::tempdir().unwrap();
        let subject = subject();
        let dispatch = dispatch();
        let mut member = Member::open(directory.path(), subject).unwrap();
        let (probe, _) = mesh::probe_channel();
        let executor = FakeExecutor::new(RemoteResult::Started);
        let mut exchange = |request, _: mesh::Probe| {
            let Request::Poll { nonce, .. } = request else {
                panic!("expected poll");
            };
            ready(Ok(Reply::Dispatch {
                nonce,
                controller: control(),
                recipient: subject,
                epoch: EPOCH,
                revision: 5,
                dispatch: Some(Box::new(RemoteDispatch {
                    progress: Some(RemoteProgress {
                        work: dispatch.work,
                        sequence: 3,
                        result: RemoteResult::Absent,
                    }),
                    ..dispatch.clone()
                })),
                next_after: None,
            }))
        };
        member
            .pass(&probe, Some(&executor), &mut exchange)
            .await
            .unwrap();
        assert!(member.journal.active.is_none());
        assert_eq!(executor.starts.load(Ordering::SeqCst), 0);
        assert_eq!(executor.observes.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn rejects_stale_and_foreign_dispatch_before_acceptance() {
        let directory = tempfile::tempdir().unwrap();
        let subject = subject();
        let valid = dispatch();
        let mut member = Member::open(directory.path(), subject).unwrap();
        member
            .set(Journal {
                revision: 10,
                ..member.journal
            })
            .unwrap();
        let (probe, _) = mesh::probe_channel();
        for mismatch in [
            "nonce",
            "recipient",
            "epoch",
            "revision",
            "node",
            "incarnation",
            "assignment",
            "reservation",
            "progress",
        ] {
            let mut exchange = |request, _: mesh::Probe| {
                let Request::Poll { mut nonce, .. } = request else {
                    panic!("invalid dispatch was acknowledged");
                };
                let (mut recipient, mut epoch, mut revision, mut dispatch) =
                    (subject, EPOCH, 10, valid.clone());
                match mismatch {
                    "nonce" => nonce = Uuid::nil(),
                    "recipient" => recipient.installation_id = Uuid::nil(),
                    "epoch" => epoch += 1,
                    "revision" => revision -= 1,
                    "node" => dispatch.work.permit.node.node_id = Uuid::from_u128(7),
                    "incarnation" => dispatch.work.permit.node.incarnation += 1,
                    "assignment" => dispatch.assignment_id = Uuid::nil(),
                    "reservation" => dispatch.work.permit.reservation_revision = None,
                    "progress" => {
                        dispatch.progress = Some(RemoteProgress {
                            work: PermanentWork {
                                replica: 1,
                                ..dispatch.work
                            },
                            sequence: 1,
                            result: RemoteResult::Accepted,
                        })
                    }
                    _ => unreachable!(),
                }
                ready(Ok(Reply::Dispatch {
                    nonce,
                    recipient,
                    controller: control(),
                    epoch,
                    revision,
                    dispatch: Some(Box::new(dispatch)),
                    next_after: None,
                }))
            };
            assert!(
                member.pass(&probe, None, &mut exchange).await.is_err(),
                "{mismatch}"
            );
            assert!(member.journal.active.is_none());
        }
    }

    /// A withheld poll (no mesh grant) dispatches nothing new, while the work
    /// already executing keeps reporting at the scan cadence, and an exit
    /// seen during the outage is reported once and acknowledged.
    #[tokio::test]
    async fn a_withheld_poll_starts_nothing_but_executing_work_keeps_reporting() {
        let directory = tempfile::tempdir().unwrap();
        let subject = subject();
        let mut running = dispatch();
        running.progress = Some(RemoteProgress {
            work: running.work,
            sequence: 2,
            result: RemoteResult::Started,
        });
        let mut waiting = dispatch();
        waiting.work.replica = 1;
        waiting.work.permit.id = 99;
        waiting.assignment_id = permanent_assignment(waiting.work.object, 1);
        let executor = FakeExecutor::new(RemoteResult::Started);
        let exited = FakeExecutor::new(RemoteResult::Exited {
            container: 0,
            exit_status: 1,
        });
        let mut member = Member::open(directory.path(), subject).unwrap();
        let (probe, _probes) = mesh::probe_channel();
        let clock = Cell::new(Duration::ZERO);
        let granted = Cell::new(true);
        let delivered = Cell::new(0);
        let reports = RefCell::new(Vec::<(Duration, RemoteProgress)>::new());
        let mut exchange = |request, _: mesh::Probe| {
            ready(match request {
                // What contact_placement returns without a mesh grant.
                Request::Poll { .. } if !granted.get() => Err(Failure::Local(POLL_WITHHELD)),
                Request::Poll { nonce, after } => {
                    // The first page holds the running work. The waiting
                    // work would follow on the next page, but every later
                    // poll is withheld.
                    let dispatch = if after.is_none() { &running } else { &waiting };
                    delivered.set(delivered.get() + 1);
                    Ok(Reply::Dispatch {
                        nonce,
                        controller: control(),
                        recipient: subject,
                        epoch: EPOCH,
                        revision: 10,
                        dispatch: Some(Box::new(dispatch.clone())),
                        next_after: after.is_none().then(|| Uuid::from_u128(1)),
                    })
                }
                Request::Report { nonce, progress } => {
                    reports.borrow_mut().push((clock.get(), progress));
                    Ok(Reply::Reported {
                        nonce,
                        recipient: subject,
                        progress,
                    })
                }
                _ => panic!("member loop sent an executor request"),
            })
        };
        // With a grant the running work is delivered, observed and reported.
        for _ in 0..2 {
            let passed = member
                .pass(&probe, Some(&executor), &mut exchange)
                .await
                .is_ok();
            assert!(passed);
            clock.set(clock.get() + member.next_pause(passed));
        }
        assert_eq!(reports.borrow().len(), 1);
        assert_eq!(delivered.get(), 1);

        // The grant lapses: no later poll delivers anything and nothing
        // starts, but the running work reports at least every seven seconds.
        granted.set(false);
        let cut = clock.get();
        while clock.get() < cut + Duration::from_secs(60) {
            let passed = member
                .pass(&probe, Some(&executor), &mut exchange)
                .await
                .is_ok();
            clock.set(clock.get() + member.next_pause(passed));
        }
        assert_eq!(delivered.get(), 1);
        assert_eq!(executor.starts.load(Ordering::SeqCst), 0);
        let during = reports.borrow()[1..].to_vec();
        assert!(during.len() >= 8, "{}", during.len());
        let mut last = cut;
        let mut sequence = 3;
        for (at, progress) in &during {
            assert!(*at - last <= Duration::from_secs(7), "{:?}", *at - last);
            assert_eq!(progress.work, running.work);
            assert_eq!(progress.result, RemoteResult::Started);
            sequence += 1;
            assert_eq!(progress.sequence, sequence);
            last = *at;
        }

        // An exit observed while withheld is reported once and acknowledged.
        let before = reports.borrow().len();
        for _ in 0..20 {
            let passed = member
                .pass(&probe, Some(&exited), &mut exchange)
                .await
                .is_ok();
            clock.set(clock.get() + member.next_pause(passed));
        }
        let after = reports.borrow()[before..].to_vec();
        assert_eq!(after.len(), 1);
        assert_eq!(
            after[0].1.result,
            RemoteResult::Exited {
                container: 0,
                exit_status: 1
            }
        );
        assert_eq!(after[0].1.sequence, sequence + 1);
        assert_eq!(exited.acknowledgements.load(Ordering::SeqCst), 1);
        assert_eq!(exited.starts.load(Ordering::SeqCst), 0);
        assert!(member.executing.is_empty());
    }

    /// Follows the host executor's rule in `probes::observed`: it reports a
    /// probe result while control's last acknowledged progress is a running
    /// one. The same acknowledged progress observed twice means control
    /// committed nothing in between, and only a running sample can
    /// re-establish a lapsed observation.
    struct ProbingExecutor {
        seen: std::sync::Mutex<Option<RemoteProgress>>,
        samples: AtomicUsize,
    }

    impl Executor for ProbingExecutor {
        fn start<'a>(
            &'a self,
            _: &'a RemoteDispatch,
        ) -> std::pin::Pin<Box<dyn Future<Output = RemoteResult> + Send + 'a>> {
            Box::pin(ready(RemoteResult::Started))
        }

        fn observe<'a>(
            &'a self,
            dispatch: &'a RemoteDispatch,
        ) -> std::pin::Pin<Box<dyn Future<Output = RemoteResult> + Send + 'a>> {
            let mut seen = self.seen.lock().unwrap();
            let running = matches!(
                dispatch.progress.map(|progress| progress.result),
                Some(RemoteResult::Started | RemoteResult::Probe { .. })
            );
            let result = if !running || *seen == dispatch.progress {
                RemoteResult::Started
            } else {
                let sequence = self.samples.fetch_add(1, Ordering::SeqCst) as u64 + 1;
                RemoteResult::Probe {
                    sample: ServiceProbeReport {
                        version: 1,
                        container: 0,
                        sequence,
                        passed: true,
                    },
                }
            };
            *seen = dispatch.progress;
            Box::pin(ready(result))
        }
    }

    /// A cut longer than the running grant lapses control's running
    /// observation, so control refuses the first probe result after it as
    /// out of sequence. The member observes the work again at the next scan
    /// step and its running sample is accepted, while polls are still
    /// withheld for want of a mesh grant: the replica reports again within
    /// a second of the refusal, not when a poll next delivers it. A report
    /// that is still out of sequence after that drops the work, and no
    /// refused report is sent again.
    #[tokio::test]
    async fn an_out_of_sequence_report_resynchronises_without_a_mesh_grant() {
        let directory = tempfile::tempdir().unwrap();
        let subject = subject();
        let mut running = dispatch();
        running.progress = Some(RemoteProgress {
            work: running.work,
            sequence: 2,
            result: RemoteResult::Started,
        });
        let executor = ProbingExecutor {
            seen: std::sync::Mutex::new(None),
            samples: 0.into(),
        };
        let mut member = Member::open(directory.path(), subject).unwrap();
        let (probe, _probes) = mesh::probe_channel();
        let clock = Cell::new(Duration::ZERO);
        let granted = Cell::new(true);
        let cut = Cell::new(false);
        // Control's side: the committed progress and whether its running
        // observation has lapsed.
        let committed = Cell::new(running.progress);
        let lapsed = Cell::new(false);
        let delivered = Cell::new(0);
        let reports = RefCell::new(Vec::<(Duration, RemoteProgress, bool)>::new());
        let mut exchange = |request, _: mesh::Probe| {
            ready(match request {
                Request::Poll { .. } if !granted.get() => Err(Failure::Local(POLL_WITHHELD)),
                Request::Poll { nonce, .. } => {
                    delivered.set(delivered.get() + 1);
                    let mut dispatch = running.clone();
                    dispatch.progress = committed.get();
                    Ok(Reply::Dispatch {
                        nonce,
                        controller: control(),
                        recipient: subject,
                        epoch: EPOCH,
                        revision: 10,
                        dispatch: Some(Box::new(dispatch)),
                        next_after: None,
                    })
                }
                Request::Report { .. } if cut.get() => Err(Failure::Network),
                Request::Report { nonce, progress } => {
                    // The domain's two checks: the next sequence only, and
                    // no probe result once the running observation lapsed.
                    let previous = committed.get();
                    let accepted = previous == Some(progress)
                        || (progress.sequence == previous.map_or(1, |last| last.sequence + 1)
                            && !(lapsed.get()
                                && matches!(progress.result, RemoteResult::Probe { .. })));
                    reports.borrow_mut().push((clock.get(), progress, accepted));
                    if !accepted {
                        Err(Failure::Api(ErrorCode::PermanentReportStale))
                    } else {
                        if progress.result == RemoteResult::Started {
                            lapsed.set(false);
                        }
                        committed.set(Some(progress));
                        Ok(Reply::Reported {
                            nonce,
                            recipient: subject,
                            progress,
                        })
                    }
                }
                _ => panic!("member loop sent an executor request"),
            })
        };
        macro_rules! advance {
            ($seconds:expr) => {
                while clock.get() < Duration::from_secs($seconds) {
                    let passed = member
                        .pass(&probe, Some(&executor), &mut exchange)
                        .await
                        .is_ok();
                    clock.set(clock.get() + member.next_pause(passed));
                }
            };
        }

        // The running work is delivered once, then polls are withheld and
        // probe results keep being accepted.
        advance!(1);
        granted.set(false);
        advance!(10);
        assert_eq!(delivered.get(), 1);
        assert!(reports.borrow().iter().all(|(_, _, accepted)| *accepted));
        assert!(reports
            .borrow()
            .iter()
            .any(|(_, progress, _)| matches!(progress.result, RemoteResult::Probe { .. })));

        // A 40 s cut: reports fail and control's observation lapses.
        cut.set(true);
        lapsed.set(true);
        advance!(50);
        cut.set(false);
        let before = reports.borrow().len();
        advance!(70);
        let after = reports.borrow()[before..].to_vec();
        assert_eq!(delivered.get(), 1, "no poll was granted");
        assert!(
            after.len() > 2,
            "reporting stopped after the refusal: {after:?}"
        );
        let (refused_at, refused, _) = after[0];
        assert!(!after[0].2, "the first report after the cut is refused");
        assert!(matches!(refused.result, RemoteResult::Probe { .. }));
        let (resumed_at, resumed, accepted) = after[1];
        assert!(accepted);
        assert_eq!(resumed.result, RemoteResult::Started);
        assert_eq!(resumed.sequence, refused.sequence);
        assert!(
            resumed_at - refused_at <= Duration::from_secs(1),
            "{:?}",
            resumed_at - refused_at
        );
        // Reporting then continues at the scan cadence, probes included.
        assert!(after[1..].iter().all(|(_, _, accepted)| *accepted));
        assert!(after[2..]
            .iter()
            .any(|(_, progress, _)| matches!(progress.result, RemoteResult::Probe { .. })));
        let mut last = resumed_at;
        for (at, _, _) in &after[2..] {
            assert!(*at - last <= Duration::from_secs(7), "{:?}", *at - last);
            last = *at;
        }

        // Control holds progress the member never had acknowledged: the
        // sequence check still refuses its report, the one resync is
        // refused too, and the work then waits for a poll.
        let mut ahead = committed.get().unwrap();
        ahead.sequence += 5;
        committed.set(Some(ahead));
        let before = reports.borrow().len();
        advance!(100);
        let after = reports.borrow()[before..].to_vec();
        assert_eq!(after.len(), 2, "{after:?}");
        assert!(after.iter().all(|(_, _, accepted)| !accepted));
        assert_eq!(after[1].1.result, RemoteResult::Started);
        assert!(member.executing.is_empty());
        let reports = reports.borrow();
        for (index, (_, progress, accepted)) in reports.iter().enumerate() {
            if !accepted {
                assert!(reports[index + 1..]
                    .iter()
                    .all(|(_, sent, _)| sent != progress));
            }
        }
    }

    /// The launch milestones time a start from the poll that delivered it
    /// to control's acknowledgement of its first running report, and keep
    /// nothing for that permit afterwards.
    #[tokio::test]
    async fn launch_milestones_track_a_start_until_its_first_running_report() {
        let directory = tempfile::tempdir().unwrap();
        let subject = subject();
        let fresh = dispatch();
        let permit = fresh.work.permit.id;
        let executor = FakeExecutor::new(RemoteResult::Started);
        let mut member = Member::open(directory.path(), subject).unwrap();
        let reports = RefCell::new(Vec::<RemoteProgress>::new());
        let mut exchange = |request, _: mesh::Probe| {
            ready(match request {
                Request::Poll { nonce, after } => Ok(Reply::Dispatch {
                    nonce,
                    controller: control(),
                    recipient: subject,
                    epoch: EPOCH,
                    revision: 10,
                    dispatch: after.is_none().then(|| Box::new(fresh.clone())),
                    next_after: None,
                }),
                Request::Report { nonce, progress } => {
                    reports.borrow_mut().push(progress);
                    Ok(Reply::Reported {
                        nonce,
                        recipient: subject,
                        progress,
                    })
                }
                _ => panic!("member loop sent an executor request"),
            })
        };
        let (probe, mut probes) = mesh::probe_channel();
        let (result, ()) = tokio::join!(
            member.pass(&probe, Some(&executor), &mut exchange),
            probing(&probe, &mut probes),
        );
        result.unwrap();
        assert_eq!(executor.starts.load(Ordering::SeqCst), 1);
        assert!(member.launches.contains_key(&permit));
        member
            .pass(&probe, Some(&executor), &mut exchange)
            .await
            .unwrap();
        let reports = reports.borrow();
        assert_eq!(
            reports
                .iter()
                .map(|progress| progress.result)
                .collect::<Vec<_>>(),
            [RemoteResult::Accepted, RemoteResult::Started]
        );
        assert!(member.launches.is_empty());
    }
}
