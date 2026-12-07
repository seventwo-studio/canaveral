use super::*;

const REPORT_FRESH_NS: u64 = 3_000_000_000;
const RUNNING_REFRESH_NS: u64 = 4_000_000_000;

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Sample {
    boot: Uuid,
    at: Instant,
    report: ServiceProbeReport,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Journal {
    work: PermanentWork,
    generation: Uuid,
    rows: [Option<Sample>; 8],
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Acknowledged {
    work: PermanentWork,
    generation: Uuid,
    boot: Uuid,
    progress: Option<u64>,
    after: Instant,
    started_at: Instant,
    samples: [u64; 8],
}

fn acknowledgements(
    queue: &Queue,
    intent: &Intent,
    boot: Uuid,
) -> Result<Option<Acknowledged>, Failure> {
    let path = queue.path(intent.dispatch.work, "probe-acks");
    let ack: Option<Acknowledged> = load(&path)?;
    match ack {
        Some(ack) if ack.work == intent.dispatch.work && ack.generation == intent.generation => {
            Ok((ack.boot == boot).then_some(ack))
        }
        None => Ok(None),
        _ => Err(local("host_executor_probe_ack_conflict")),
    }
}

fn read_samples(queue: &Queue, intent: &Intent) -> Result<Journal, Failure> {
    let work = intent.dispatch.work;
    match load::<Journal>(&queue.path(work, "probes"))? {
        Some(saved) if saved.work == work && saved.generation == intent.generation => Ok(saved),
        None => Ok(Journal {
            work,
            generation: intent.generation,
            rows: [None; 8],
        }),
        _ => Err(local("host_executor_probe_journal_conflict")),
    }
}

pub(super) fn observed(
    queue: &Queue,
    intent: &Intent,
    progress: Option<RemoteProgress>,
    boot: Uuid,
    now: Instant,
) -> Result<RemoteResult, Failure> {
    let work = intent.dispatch.work;
    let has_checks = matches!(&intent.dispatch.spec.workload, PermanentConfig::Service(service)
        if service.containers.iter().any(|member| member.health_check.is_some()));
    if !has_checks {
        return Ok(RemoteResult::Started);
    }
    if progress.is_some_and(|progress| progress.work != work) {
        return Err(local("host_executor_probe_ack_conflict"));
    }
    let previous = progress.map(|progress| progress.result);
    let version = progress.map(|progress| progress.sequence);
    let mut ack = acknowledgements(queue, intent, boot)?.unwrap_or(Acknowledged {
        work,
        generation: intent.generation,
        boot,
        progress: None,
        after: now,
        started_at: now,
        samples: [0; 8],
    });
    if ack.progress.is_some() && version < ack.progress {
        // Detached observations can carry an old dispatch. They may use
        // physical evidence but cannot reset committed probe watermarks.
        return Ok(RemoteResult::Started);
    }
    let started = matches!(
        previous,
        Some(RemoteResult::Started | RemoteResult::Probe { .. })
    );
    if ack.progress != version || version.is_none() {
        ack.progress = version;
        match previous {
            Some(RemoteResult::Started) => ack.started_at = now,
            Some(RemoteResult::Probe { sample }) => {
                let slot = ack
                    .samples
                    .get_mut(usize::from(sample.container))
                    .ok_or_else(|| local("host_executor_probe_ack_ordinal"))?;
                *slot = (*slot).max(sample.sequence);
            }
            _ => ack.after = now,
        }
        save(&queue.path(work, "probe-acks"), &ack, true)?;
    }
    if !started || now.0.saturating_sub(ack.started_at.0) >= RUNNING_REFRESH_NS {
        return Ok(RemoteResult::Started);
    }
    let journal = read_samples(queue, intent)?;
    Ok(journal
        .rows
        .iter()
        .flatten()
        .filter(|sample| {
            let ordinal = usize::from(sample.report.container);
            sample.boot == boot
                && sample.at >= ack.after
                && sample.at <= now
                && now.0 - sample.at.0 <= REPORT_FRESH_NS
                && ack
                    .samples
                    .get(ordinal)
                    .is_some_and(|seen| *seen < sample.report.sequence)
        })
        .min_by_key(|sample| sample.at)
        .map_or(RemoteResult::Started, |sample| RemoteResult::Probe {
            sample: sample.report,
        }))
}

#[cfg(target_os = "linux")]
mod linux {
    use super::*;
    use rustix::thread::{move_into_link_name_space, LinkNameSpaceType};
    use std::{
        fs::File,
        net::{Ipv4Addr, SocketAddr},
        os::fd::AsFd,
        thread::JoinHandle,
    };

    struct Check {
        ordinal: u16,
        port: u16,
        interval: Duration,
        timeout: Duration,
        next: Instant,
        passed_at: Option<Instant>,
        pending: Option<ProbeTask>,
    }

    struct ProbeTask {
        cancel: tokio::sync::oneshot::Sender<()>,
        thread: JoinHandle<Option<(Uuid, Instant, bool)>>,
    }

    pub(in crate::node_enrolment::executor) struct Probes {
        namespace: Arc<File>,
        address: Ipv4Addr,
        journal: Journal,
        checks: Vec<Check>,
    }

    impl Probes {
        pub(in crate::node_enrolment::executor) fn open(
            queue: &Queue,
            intent: &Intent,
            namespace: File,
            address: Ipv4Addr,
        ) -> Result<Self, Failure> {
            let PermanentConfig::Service(service) = &intent.dispatch.spec.workload else {
                return Err(local("host_executor_workload_unsupported"));
            };
            let mut checks = Vec::new();
            for (index, member) in service.containers.iter().enumerate() {
                let Some(check) = &member.health_check else {
                    continue;
                };
                let port = member
                    .ports
                    .iter()
                    .find(|port| port.name == check.port)
                    .ok_or_else(|| local("host_executor_probe_port_unavailable"))?;
                checks.push(Check {
                    ordinal: u16::try_from(index).expect("replica member ordinal"),
                    port: port.port,
                    interval: Duration::from_secs(check.interval_seconds.into()),
                    timeout: Duration::from_secs(check.timeout_seconds.into()),
                    next: Instant(0),
                    passed_at: None,
                    pending: None,
                });
            }
            Ok(Self {
                namespace: Arc::new(namespace),
                address,
                checks,
                journal: read_samples(queue, intent)?,
            })
        }

        pub(in crate::node_enrolment::executor) fn publication_expiry(
            &self,
            observed_running: Instant,
        ) -> Option<Instant> {
            let mut cutoff = Instant(observed_running.0.saturating_add(REPORT_FRESH_NS));
            for check in &self.checks {
                let at = check.passed_at?;
                let window = 3 * check.interval.as_nanos() + check.timeout.as_nanos();
                cutoff = cutoff.min(Instant(at.0.saturating_add(window as u64)));
            }
            Some(cutoff)
        }

        pub(in crate::node_enrolment::executor) fn pass(
            &mut self,
            queue: &Queue,
            intent: &Intent,
        ) -> Result<(), Failure> {
            if self.checks.is_empty() {
                return Ok(());
            }
            let (boot, now) = queue.sample().ok_or_else(crypto_error)?;
            let acknowledged = acknowledgements(queue, intent, boot)?;
            let mut changed = false;
            for check in &mut self.checks {
                let ordinal = usize::from(check.ordinal);
                let slot = &mut self.journal.rows[ordinal];
                if check
                    .pending
                    .as_ref()
                    .is_some_and(|task| task.thread.is_finished())
                {
                    let completed = check.pending.take().expect("completed check");
                    let (sample_boot, at, passed) = completed
                        .thread
                        .join()
                        .ok()
                        .flatten()
                        .unwrap_or((boot, now, false));
                    if passed && sample_boot == boot {
                        check.passed_at = Some(at);
                    }
                    let sequence =
                        slot.map_or(1, |sample| sample.report.sequence.saturating_add(1));
                    *slot = Some(Sample {
                        boot: sample_boot,
                        at,
                        report: ServiceProbeReport {
                            version: 1,
                            container: check.ordinal,
                            sequence,
                            passed,
                        },
                    });
                    changed = true;
                }
                if check.pending.is_some()
                    || now < check.next
                    || slot.is_some_and(|sample| {
                        sample.boot == boot
                            && now.0.saturating_sub(sample.at.0) <= REPORT_FRESH_NS
                            && acknowledged
                                .as_ref()
                                .is_none_or(|ack| ack.samples[ordinal] < sample.report.sequence)
                    })
                {
                    continue;
                }
                let namespace = Arc::clone(&self.namespace);
                let target = SocketAddr::from((self.address, check.port));
                let timeout = check.timeout;
                let container = check.ordinal;
                check.next = Instant(now.0.saturating_add(check.interval.as_nanos() as u64));
                let clock = queue.clock.clone().ok_or_else(crypto_error)?;
                let (cancel, cancelled) = tokio::sync::oneshot::channel();
                let thread = std::thread::Builder::new()
                    .name("service-probe".into())
                    .spawn(move || {
                        // Only the disposable trusted probe thread enters
                        // this namespace. Its socket uses the attachment IP.
                        let connect = || {
                            move_into_link_name_space(
                                namespace.as_fd(), Some(LinkNameSpaceType::Network),
                            ).map_err(|error| ("setns", Some(error.raw_os_error())))?;
                            let runtime = tokio::runtime::Builder::new_current_thread().enable_all()
                                .build().map_err(|error| ("create_runtime", error.raw_os_error()))?;
                            runtime.block_on(async {
                                tokio::select! {
                                    _ = cancelled => Err(("cancelled", None)),
                                    connected = tokio::time::timeout(timeout, tokio::net::TcpStream::connect(target)) => {
                                        connected.map_err(|_| ("connect_timeout", None))?
                                            .map_err(|error| ("tcp_connect", error.raw_os_error()))
                                    }
                                }
                            })
                        };
                        let passed = match connect() {
                            Ok(_) => true,
                            Err((stage, errno)) => {
                                tracing::debug!(container, stage, errno, "service TCP probe failed");
                                false
                            }
                        };
                        let (boot, at) = clock.sample_non_decreasing()?;
                        Some((boot, at, passed))
                    }).map_err(|_| local("host_executor_probe_unavailable"))?;
                check.pending = Some(ProbeTask { cancel, thread });
            }
            if changed {
                save(
                    &queue.path(intent.dispatch.work, "probes"),
                    &self.journal,
                    true,
                )?;
            }
            Ok(())
        }
    }

    impl Drop for Probes {
        fn drop(&mut self) {
            for check in &mut self.checks {
                if let Some(task) = check.pending.take() {
                    let _ = task.cancel.send(());
                    let _ = task.thread.join();
                }
            }
        }
    }
}

#[cfg(target_os = "linux")]
pub(super) use linux::Probes;

#[cfg(test)]
pub(super) fn record_test_sample(
    queue: &Queue,
    intent: &Intent,
    boot: Uuid,
    at: Instant,
    report: ServiceProbeReport,
) {
    let mut journal = read_samples(queue, intent).unwrap();
    journal.rows[usize::from(report.container)] = Some(Sample { boot, at, report });
    save(&queue.path(intent.dispatch.work, "probes"), &journal, true).unwrap();
}

#[cfg(test)]
mod tests {

    use super::*;

    #[test]
    fn durable_probe_waits_for_started_and_does_not_repeat_after_restart_or_unknown() {
        let (subject, mut dispatch) = super::super::tests::fixture();
        let work = dispatch.work;
        let PermanentConfig::Service(service) = &mut dispatch.spec.workload else {
            panic!("fixture service");
        };
        service.containers.push(ServiceContainer {
            name: "server".into(),
            image: ImageRef {
                id: Uuid::from_u128(124),
            },
            resources: Resources::default(),
            ports: vec![ServicePort {
                name: "http".into(),
                port: 8080,
            }],
            health_check: Some(HealthCheck {
                port: "http".into(),
                interval_seconds: 5,
                timeout_seconds: 1,
                failure_threshold: 1,
                success_threshold: 2,
            }),
            restart_policy: RestartPolicy::Never,
            volumes: Vec::new(),
            secrets: Vec::new(),
            command: None,
            args: None,
        });
        let path = tempfile::tempdir().unwrap();
        let queue = Queue::open_with_clock(path.path().join("queue"), subject, None).unwrap();
        queue.enqueue(&dispatch).unwrap();
        let intent = queue.intent(&dispatch).unwrap().unwrap();
        let boot = Uuid::from_u128(37);
        let report = ServiceProbeReport {
            version: 1,
            container: 0,
            sequence: 1,
            passed: true,
        };
        let progress = |sequence, result| {
            Some(RemoteProgress {
                work,
                sequence,
                result,
            })
        };
        assert_eq!(
            observed(
                &queue,
                &intent,
                progress(1, RemoteResult::Accepted),
                boot,
                Instant(1)
            )
            .unwrap(),
            RemoteResult::Started
        );
        let mut samples = read_samples(&queue, &intent).unwrap();
        samples.rows[0] = Some(Sample {
            boot,
            at: Instant(3),
            report,
        });
        save(&queue.path(work, "probes"), &samples, false).unwrap();
        assert_eq!(
            observed(
                &queue,
                &intent,
                progress(2, RemoteResult::Started),
                boot,
                Instant(4)
            )
            .unwrap(),
            RemoteResult::Probe { sample: report }
        );
        let reopened = Queue::open_with_clock(queue.root.clone(), subject, None).unwrap();
        assert_eq!(
            observed(
                &reopened,
                &intent,
                progress(3, RemoteResult::Probe { sample: report }),
                boot,
                Instant(5)
            )
            .unwrap(),
            RemoteResult::Started
        );
        samples.rows[0] = Some(Sample {
            boot,
            at: Instant(6),
            report: ServiceProbeReport {
                sequence: 2,
                passed: false,
                ..report
            },
        });
        save(&queue.path(work, "probes"), &samples, true).unwrap();
        for (sequence, previous) in [(4, RemoteResult::Unknown), (5, RemoteResult::Started)] {
            assert_eq!(
                observed(
                    &reopened,
                    &intent,
                    progress(sequence, previous),
                    boot,
                    Instant(7)
                )
                .unwrap(),
                RemoteResult::Started
            );
        }
    }

    #[test]
    fn a_probe_is_reported_only_after_started_and_only_from_this_boot() {
        let (subject, mut dispatch) = super::super::tests::fixture();
        let work = dispatch.work;
        let PermanentConfig::Service(service) = &mut dispatch.spec.workload else {
            panic!("fixture service");
        };
        service.containers.push(ServiceContainer {
            name: "server".into(),
            image: ImageRef {
                id: Uuid::from_u128(124),
            },
            resources: Resources::default(),
            ports: vec![ServicePort {
                name: "http".into(),
                port: 8080,
            }],
            health_check: Some(HealthCheck {
                port: "http".into(),
                interval_seconds: 5,
                timeout_seconds: 1,
                failure_threshold: 1,
                success_threshold: 2,
            }),
            restart_policy: RestartPolicy::Never,
            volumes: Vec::new(),
            secrets: Vec::new(),
            command: None,
            args: None,
        });
        let path = tempfile::tempdir().unwrap();
        let queue = Queue::open_with_clock(path.path().join("queue"), subject, None).unwrap();
        queue.enqueue(&dispatch).unwrap();
        let intent = queue.intent(&dispatch).unwrap().unwrap();
        let boot = Uuid::from_u128(37);
        let report = ServiceProbeReport {
            version: 1,
            container: 0,
            sequence: 1,
            passed: true,
        };
        let progress = |sequence, result| {
            Some(RemoteProgress {
                work,
                sequence,
                result,
            })
        };
        // A fresh sample cannot be reported before control saw Started.
        record_test_sample(&queue, &intent, boot, Instant(5), report);
        assert_eq!(
            observed(
                &queue,
                &intent,
                progress(1, RemoteResult::Accepted),
                boot,
                Instant(5)
            )
            .unwrap(),
            RemoteResult::Started
        );
        // After Started, a sample from another boot is not this replica's.
        record_test_sample(&queue, &intent, Uuid::from_u128(38), Instant(6), report);
        let started = progress(2, RemoteResult::Started);
        assert_eq!(
            observed(&queue, &intent, started, boot, Instant(7)).unwrap(),
            RemoteResult::Started
        );
        record_test_sample(&queue, &intent, boot, Instant(6), report);
        assert_eq!(
            observed(&queue, &intent, started, boot, Instant(7)).unwrap(),
            RemoteResult::Probe { sample: report }
        );
    }
}
