use super::*;
use canaverald::ingress::{Clock, Platform, Refusal, Report};
use std::collections::{BTreeMap, BTreeSet};

// Up to 512 TCP publications plus bounded HTTP-01 grants with explicit addresses.
pub(super) const REPLY_BYTES: usize = 8 * 1024 * 1024;

#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "operation", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum Request {
    Snapshot {
        nonce: Uuid,
        observations: IngressObservations,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        challenge_ack: Option<Version>,
    },
    Certificate {
        nonce: Uuid,
        listener: IngressRetirement,
    },
    Withdrawn {
        nonce: Uuid,
        withdrawal: IngressRetirement,
    },
}

impl Request {
    pub(super) fn nonce(&self) -> Uuid {
        match self {
            Self::Snapshot { nonce, .. }
            | Self::Certificate { nonce, .. }
            | Self::Withdrawn { nonce, .. } => *nonce,
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct Reply {
    pub nonce: Uuid,
    pub recipient: SubjectId,
    pub controller: NodeActor,
    pub projection: Option<Box<IngressProjection>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub certificate: Option<CertificateDelivery>,
}

/// The only serializable plaintext key is carried in this mutually
/// authenticated node reply. Never include it in diagnostic formatting.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct CertificateDelivery {
    pub listener: IngressRetirement,
    pub hostname: String,
    pub certificate: HostnameCertificate,
    pub chain_pem: String,
    #[serde(with = "private_der")]
    pub private_key: zeroize::Zeroizing<Vec<u8>>,
}

mod private_der {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};
    use zeroize::Zeroizing;

    pub(super) fn serialize<S: Serializer>(
        bytes: &Zeroizing<Vec<u8>>,
        s: S,
    ) -> Result<S::Ok, S::Error> {
        bytes.as_slice().serialize(s)
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        d: D,
    ) -> Result<Zeroizing<Vec<u8>>, D::Error> {
        let bytes = Zeroizing::new(Vec::<u8>::deserialize(d)?);
        if bytes.is_empty() || bytes.len() > canaveral_domain::MAX_HOSTNAME_PRIVATE_KEY_BYTES {
            return Err(serde::de::Error::custom("invalid certificate key length"));
        }
        Ok(bytes)
    }
}

impl Reply {
    pub(super) fn matches_certificate(
        &self,
        nonce: Uuid,
        recipient: SubjectId,
        controller: NodeActor,
        listener: IngressRetirement,
    ) -> bool {
        self.nonce == nonce
            && self.recipient == recipient
            && self.controller == controller
            && self.projection.is_none()
            && self
                .certificate
                .as_ref()
                .is_some_and(|certificate| certificate.listener == listener)
    }

    pub(super) fn matches(
        &self,
        nonce: Uuid,
        recipient: SubjectId,
        controller: NodeActor,
        snapshot: bool,
    ) -> bool {
        self.nonce == nonce
            && self.recipient == recipient
            && self.controller == controller
            && self.certificate.is_none()
            && self.projection.is_some() == snapshot
            && self.projection.as_ref().is_none_or(|projection| {
                projection.version == INGRESS_PROJECTION_VERSION
                    && projection.node == recipient.actor()
            })
    }
}

pub(super) async fn exchange(
    stream: &mut (impl AsyncRead + AsyncWrite + Unpin),
    request: Request,
) -> Result<super::Reply, Failure> {
    write_frame(
        stream,
        &super::Request::IngressV1 { request },
        REQUEST_LIMIT,
    )
    .await
    .map_err(|error| match error {
        Failure::Network => local("could not write ingress request"),
        error => error,
    })?;
    read_frame_detailed(stream, REPLY_BYTES)
        .await
        .map_err(|error| {
            local(match error {
                FrameReadError::Length => "could not read ingress reply length",
                FrameReadError::Size => "invalid ingress reply size",
                FrameReadError::Payload => "could not read ingress reply payload",
                FrameReadError::Decode => "could not decode ingress reply",
            })
        })
}

const WITHDRAWAL_JOURNAL_VERSION: u8 = 1;
const WITHDRAWAL_ACK_BUDGET: Duration = Duration::from_millis(INGRESS_ACK_BUDGET_MILLIS);

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Withdrawals {
    #[serde(default)]
    version: u8,
    recipient: SubjectId,
    pending: Vec<IngressRetirement>,
}

fn journal_error() -> Failure {
    local("ingress_withdrawal_journal_unavailable")
}

fn load_withdrawals(file: &Path, recipient: SubjectId) -> Result<(Withdrawals, bool), Failure> {
    let empty = Withdrawals {
        version: WITHDRAWAL_JOURNAL_VERSION,
        recipient,
        pending: Vec::new(),
    };
    let Some(mut journal) = load::<Withdrawals>(file).map_err(|_| journal_error())? else {
        return Ok((empty, false));
    };
    if journal.version > WITHDRAWAL_JOURNAL_VERSION
        || journal.pending.len() > usize::from(MAX_INGRESS_LISTENERS_PER_NODE)
        || journal.recipient.installation_id != recipient.installation_id
        || journal.recipient.node_id != recipient.node_id
        || journal.recipient.incarnation > recipient.incarnation
    {
        return Err(journal_error());
    }
    if journal.recipient.incarnation < recipient.incarnation {
        journal = empty;
        save(file, &journal, true).map_err(|_| journal_error())?;
    } else if journal.version == 0 {
        journal.version = WITHDRAWAL_JOURNAL_VERSION;
        save(file, &journal, true).map_err(|_| journal_error())?;
    }
    Ok((journal, true))
}

pub(super) async fn drive<F, Fut, P, Probe>(
    directory: &Path,
    recipient: SubjectId,
    platform: Option<Arc<dyn Platform>>,
    probe: P,
    contact: F,
) where
    F: FnMut(Request) -> Fut,
    Fut: std::future::Future<Output = Result<Reply, Failure>>,
    P: FnMut(Uuid) -> Probe,
    Probe: std::future::Future<Output = Option<u64>>,
{
    let Some(platform) = platform else {
        return std::future::pending::<()>().await;
    };
    drive_platform(
        directory,
        recipient,
        platform,
        || canaveral_supervisor::BootClock::open().map(|clock| Arc::new(clock) as Arc<dyn Clock>),
        probe,
        contact,
    )
    .await;
}

async fn drive_platform<F, Fut, P, Probe>(
    directory: &Path,
    recipient: SubjectId,
    platform: Arc<dyn Platform>,
    open_clock: impl Fn() -> Option<Arc<dyn Clock>>,
    mut probe: P,
    mut contact: F,
) where
    F: FnMut(Request) -> Fut,
    Fut: std::future::Future<Output = Result<Reply, Failure>>,
    P: FnMut(Uuid) -> Probe,
    Probe: std::future::Future<Output = Option<u64>>,
{
    let mut retry = Duration::from_millis(700);
    loop {
        let result = if let Some(clock) = open_clock() {
            run(
                directory,
                recipient,
                platform.clone(),
                clock,
                &mut probe,
                &mut contact,
            )
            .await
        } else {
            Err(crypto_error())
        };
        if let Err(error) = result {
            tracing::warn!(condition = %error, "ingress reconciliation will retry after closing forwarding");
        }
        tokio::time::sleep(retry).await;
        retry = (retry * 2).min(Duration::from_secs(5));
    }
}

async fn flush_withdrawal_acks<F, Fut>(
    file: &Path,
    journal: &mut Withdrawals,
    contact: &mut F,
) -> Result<(), Failure>
where
    F: FnMut(Request) -> Fut,
    Fut: std::future::Future<Output = Result<Reply, Failure>>,
{
    let ack_until = tokio::time::Instant::now() + WITHDRAWAL_ACK_BUDGET;
    for _ in 0..8 {
        let Some(&withdrawal) = journal.pending.first() else {
            break;
        };
        let Ok(result) = tokio::time::timeout_at(
            ack_until,
            contact(Request::Withdrawn {
                nonce: Uuid::new_v4(),
                withdrawal,
            }),
        )
        .await
        else {
            break;
        };
        if !matches!(
            result,
            Ok(_) | Err(Failure::Api(ErrorCode::IngressClaimStale))
        ) {
            break;
        }
        journal.pending.remove(0);
        save(file, journal, true).map_err(|_| journal_error())?;
    }
    Ok(())
}

async fn run<F, Fut, P, Probe>(
    directory: &Path,
    recipient: SubjectId,
    platform: Arc<dyn Platform>,
    clock: Arc<dyn Clock>,
    mut probe: P,
    contact: &mut F,
) -> Result<(), Failure>
where
    F: FnMut(Request) -> Fut,
    Fut: std::future::Future<Output = Result<Reply, Failure>>,
    P: FnMut(Uuid) -> Probe,
    Probe: std::future::Future<Output = Option<u64>>,
{
    use canaverald::ingress::{ChallengeResponder, Engine, Horizon};
    let engine = Engine::spawn(recipient.actor(), clock.clone(), platform.connector())
        .map_err(|_| local("could not start ingress forwarding reactor"))?;
    let file = directory.join("ingress-withdrawals.json");
    let (mut journal, mut created) = load_withdrawals(&file, recipient)?;
    let descriptor_limit = rustix::process::getrlimit(rustix::process::Resource::Nofile).current;
    let mut capacity_refused = false;
    let mut cadence = Duration::from_millis(INGRESS_FASTEST_REFRESH_MILLIS);
    let mut observations = IngressObservations::default();
    let mut challenges: Option<ChallengeResponder> = None;
    loop {
        tokio::time::sleep(cadence).await;
        flush_withdrawal_acks(&file, &mut journal, contact).await?;
        let Some((boot, sent)) = clock.sample() else {
            continue;
        };
        let request = Request::Snapshot {
            nonce: Uuid::new_v4(),
            observations: std::mem::take(&mut observations),
            challenge_ack: challenges
                .as_ref()
                .and_then(|responder| responder.acknowledgement(clock.as_ref())),
        };
        let reply = match contact(request).await {
            Ok(reply) => reply,
            Err(Failure::Api(
                ErrorCode::IngressNodeUnavailable
                | ErrorCode::InvalidCredentials
                | ErrorCode::StaleIncarnation,
            )) => {
                challenges = None;
                engine
                    .suspend()
                    .await
                    .map_err(|_| local("ingress forwarding reactor stopped"))?;
                continue;
            }
            Err(_) => continue,
        };
        let Some(mut projection) = reply.projection.map(|projection| *projection) else {
            continue;
        };
        cadence = Duration::from_millis(projection.limits.refresh_interval_millis());
        let permits_capacity = canaverald::ingress::descriptor_budget_allows(
            descriptor_limit,
            projection.limits.node_listeners,
            projection.limits.node_connections,
        );
        if !permits_capacity && !capacity_refused {
            tracing::warn!(
                condition = "ingress_descriptor_limit_insufficient",
                "ingress listener capacity refused"
            );
        }
        capacity_refused = !permits_capacity;
        if capacity_refused {
            projection.limits.node_connections = 0;
        }
        let Ok(report) = engine.restrict(boot, sent, projection.clone()).await else {
            continue;
        };
        let bound = report.bound;
        challenges = None;
        for withdrawal in report.closed {
            if journal.pending.contains(&withdrawal) {
                continue;
            }
            if journal.pending.len() >= usize::from(MAX_INGRESS_LISTENERS_PER_NODE) {
                return Err(crypto_error());
            }
            if platform.withdrawn(withdrawal).await.is_ok() {
                journal.pending.push(withdrawal);
                save(&file, &journal, created).map_err(|_| journal_error())?;
                created = true;
            }
        }
        if capacity_refused {
            observations =
                complete_observations(projection.publications.iter().map(|publication| {
                    (
                        publication.generation,
                        IngressRuntimeState::DescriptorLimitInsufficient,
                    )
                }));
            continue;
        }
        let Some((probe_boot, probe_start)) = clock.sample() else {
            continue;
        };
        let Some(remaining) = probe(reply.controller.node_id).await else {
            continue;
        };
        if probe_boot != boot || remaining < INGRESS_ACTIVATION_MARGIN_SECONDS * 1000 {
            continue;
        }
        let Some(lease_deadline_nanos) =
            probe_start.checked_add(remaining.saturating_mul(1_000_000))
        else {
            continue;
        };
        let horizon = Horizon {
            boot,
            sent_nanos: sent,
            lease_deadline_nanos,
        };
        projection.publications.retain(|publication| {
            !journal.pending.contains(&IngressRetirement {
                route: publication.route,
                generation: publication.generation,
            })
        });
        // Platform preparation can block without extending the old engine horizon.
        let Ok(mut prepared) = platform.prepare(&projection, horizon, &bound).await else {
            continue;
        };
        let address_in_use = std::mem::take(&mut prepared.address_in_use);
        let responder = ChallengeResponder::from_projection(
            recipient.actor(),
            clock.as_ref(),
            horizon,
            &projection,
        );
        let Ok(report) = engine
            .reconcile_prepared(horizon, projection, prepared)
            .await
        else {
            continue;
        };
        challenges = responder;
        observations = listener_observations(report, address_in_use);
    }
}

fn listener_observations(
    report: Report,
    address_in_use: BTreeSet<(Object, Version)>,
) -> IngressObservations {
    let mut states: BTreeMap<_, _> = report
        .listening
        .into_iter()
        .map(|listener| (listener.generation, IngressRuntimeState::Listening))
        .collect();
    for (listener, reason) in report.refused {
        let state = match reason {
            Refusal::ProjectConnectionShareExhausted => {
                IngressRuntimeState::ProjectConnectionShareExhausted
            }
            Refusal::NodeConnectionLimitExhausted => {
                IngressRuntimeState::NodeConnectionLimitExhausted
            }
        };
        states.insert(listener.generation, state);
    }
    for (_, generation) in address_in_use {
        states.insert(generation, IngressRuntimeState::ListenerAddressInUse);
    }
    complete_observations(states)
}

fn complete_observations(
    states: impl IntoIterator<Item = (Version, IngressRuntimeState)>,
) -> IngressObservations {
    let mut groups = BTreeMap::<_, Vec<_>>::new();
    for (generation, state) in states {
        groups.entry(state).or_default().push(generation);
    }
    IngressObservations::Complete(groups)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{future::Future, pin::Pin};

    #[test]
    fn ingress_reports_every_listener_in_one_bounded_request() {
        let count = u64::from(MAX_INGRESS_LISTENERS_PER_NODE);
        let route = Object {
            id: Uuid::from_u128(4),
            collection: Collection::Permanent {
                project: ProjectScope {
                    organisation_id: Uuid::from_u128(5),
                    project_id: Uuid::from_u128(6),
                },
                resource_kind: PermanentKind::Route,
            },
        };
        let generations: Vec<_> = (u64::MAX - count + 1..=u64::MAX).collect();
        let report = Report {
            closed: Vec::new(),
            listening: generations
                .iter()
                .map(|&generation| IngressRetirement {
                    route: Object {
                        id: Uuid::from_u128(u128::from(generation)),
                        ..route
                    },
                    generation,
                })
                .collect(),
            bound: Vec::new(),
            refused: Vec::new(),
        };
        let request = super::super::Request::IngressV1 {
            request: Request::Snapshot {
                nonce: Uuid::from_u128(1),
                observations: listener_observations(report, BTreeSet::new()),
                challenge_ack: Some(u64::MAX),
            },
        };
        let frame = serde_json::to_vec(&request).unwrap();
        assert!(
            frame.len() <= REQUEST_LIMIT,
            "report has {} bytes",
            frame.len()
        );
        let super::super::Request::IngressV1 {
            request:
                Request::Snapshot {
                    observations: IngressObservations::Complete(states),
                    challenge_ack: Some(u64::MAX),
                    ..
                },
        } = serde_json::from_slice(&frame).unwrap()
        else {
            panic!("expected a complete ingress report");
        };
        assert_eq!(
            states,
            BTreeMap::from([(IngressRuntimeState::Listening, generations)])
        );
    }

    #[test]
    fn ingress_withdrawal_journal_recovers_and_discards_an_older_incarnation() {
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("withdrawals.json");
        let recipient = SubjectId {
            installation_id: Uuid::from_u128(1),
            node_id: Uuid::from_u128(2),
            incarnation: 2,
        };
        let old = SubjectId {
            incarnation: 1,
            ..recipient
        };
        let withdrawal = IngressRetirement {
            route: Object {
                id: Uuid::from_u128(4),
                collection: Collection::Permanent {
                    project: ProjectScope {
                        organisation_id: Uuid::from_u128(5),
                        project_id: Uuid::from_u128(6),
                    },
                    resource_kind: PermanentKind::Route,
                },
            },
            generation: 1,
        };
        let previous = Withdrawals {
            version: 0,
            recipient: old,
            pending: vec![withdrawal],
        };
        private_file::write_durable(&file, b"broken", false).unwrap();
        assert!(matches!(
            load_withdrawals(&file, recipient),
            Err(Failure::Local("ingress_withdrawal_journal_unavailable"))
        ));
        save(&file, &previous, true).unwrap();
        let (recovered, present) = load_withdrawals(&file, old).unwrap();
        assert!(present);
        assert_eq!(recovered.pending, [withdrawal]);
        assert_eq!(recovered.version, WITHDRAWAL_JOURNAL_VERSION);
        let (replaced, present) = load_withdrawals(&file, recipient).unwrap();
        assert!(present && replaced.pending.is_empty());
        assert_eq!(replaced.recipient, recipient);
        assert!(load_withdrawals(&file, old).is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn ingress_withdrawal_acks_share_one_refresh_budget() {
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("withdrawals.json");
        let recipient = SubjectId {
            installation_id: Uuid::from_u128(1),
            node_id: Uuid::from_u128(2),
            incarnation: 1,
        };
        let route = Object {
            id: Uuid::from_u128(4),
            collection: Collection::Permanent {
                project: ProjectScope {
                    organisation_id: Uuid::from_u128(5),
                    project_id: Uuid::from_u128(6),
                },
                resource_kind: PermanentKind::Route,
            },
        };
        let pending: Vec<_> = (1..=8)
            .map(|generation| IngressRetirement { route, generation })
            .collect();
        let mut journal = Withdrawals {
            version: WITHDRAWAL_JOURNAL_VERSION,
            recipient,
            pending: pending.clone(),
        };
        save(&file, &journal, false).unwrap();
        let start = tokio::time::Instant::now();
        flush_withdrawal_acks(&file, &mut journal, &mut |_| async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            Err(Failure::Api(ErrorCode::IngressClaimStale))
        })
        .await
        .unwrap();
        assert_eq!(start.elapsed(), WITHDRAWAL_ACK_BUDGET);
        assert_eq!(journal.pending, pending[2..]);
        assert_eq!(
            load_withdrawals(&file, recipient).unwrap().0.pending,
            pending[2..]
        );
    }

    struct TestClock;

    impl Clock for TestClock {
        fn sample(&self) -> Option<(Uuid, u64)> {
            Some((Uuid::from_u128(1), 1))
        }
    }

    struct TestPlatform;

    impl canaverald::ingress::Connector for TestPlatform {
        fn connect<'a>(
            &'a self,
            _: &'a IngressPublication,
            _: IngressBackend,
        ) -> Pin<Box<dyn Future<Output = std::io::Result<tokio::net::TcpStream>> + Send + 'a>>
        {
            unreachable!("no ingress routes to dial in this test")
        }
    }

    impl canaverald::ingress::Platform for TestPlatform {
        fn connector(&self) -> Arc<dyn canaverald::ingress::Connector> {
            Arc::new(Self)
        }

        fn prepare<'a>(
            &'a self,
            _: &'a IngressProjection,
            _: canaverald::ingress::Horizon,
            _: &'a [canaverald::ingress::BoundAddress],
        ) -> Pin<
            Box<
                dyn Future<Output = std::io::Result<canaverald::ingress::PreparedPorts>>
                    + Send
                    + 'a,
            >,
        > {
            unreachable!("the fixture stops at the snapshot request")
        }

        fn withdrawn(
            &self,
            _: IngressRetirement,
        ) -> Pin<Box<dyn Future<Output = std::io::Result<()>> + Send + '_>> {
            unreachable!("no ingress routes to withdraw in this test")
        }
    }

    #[tokio::test(start_paused = true)]
    async fn ingress_driver_retries_after_a_withdrawal_journal_io_error() {
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("ingress-withdrawals.json");
        std::fs::create_dir(&file).unwrap();
        let recipient = SubjectId {
            installation_id: Uuid::from_u128(1),
            node_id: Uuid::from_u128(2),
            incarnation: 1,
        };
        let (observed, mut contacted) = tokio::sync::mpsc::unbounded_channel();
        let driving = drive_platform(
            directory.path(),
            recipient,
            Arc::new(TestPlatform),
            || Some(Arc::new(TestClock)),
            |_| std::future::ready(None),
            |request| {
                assert!(matches!(request, Request::Snapshot { .. }));
                observed.send(()).unwrap();
                std::future::ready(Err(Failure::Network))
            },
        );
        let verify = async {
            assert!(
                tokio::time::timeout(Duration::from_secs(2), contacted.recv())
                    .await
                    .is_err()
            );
            std::fs::remove_dir(&file).unwrap();
            assert_eq!(
                tokio::time::timeout(Duration::from_secs(6), contacted.recv())
                    .await
                    .unwrap(),
                Some(())
            );
        };
        tokio::select! {
            _ = driving => panic!("ingress driver exited"),
            _ = verify => {}
        }
    }

    #[tokio::test]
    async fn ingress_wire_reports_the_failed_reply_stage() {
        let request = Request::Snapshot {
            nonce: Uuid::from_u128(1),
            observations: IngressObservations::default(),
            challenge_ack: None,
        };
        let invalid_frames: &[(&[u8], &str)] = &[
            (b"", "could not read ingress reply length"),
            (b"\x00\x00\x00\x00", "invalid ingress reply size"),
            (b"\x00\x00\x00\x02{", "could not read ingress reply payload"),
            (b"\x00\x00\x00\x02{}", "could not decode ingress reply"),
        ];
        for &(frame, expected) in invalid_frames {
            let mut connection = tokio::io::join(frame, tokio::io::sink());
            assert!(matches!(
                exchange(&mut connection, request.clone()).await,
                Err(Failure::Local(message)) if message == expected
            ));
        }
    }

    #[test]
    fn ingress_wire_binds_version_nonce_controller_and_exact_recipient() {
        let subject = SubjectId {
            installation_id: Uuid::from_u128(1),
            node_id: Uuid::from_u128(2),
            incarnation: 3,
        };
        let nonce = Uuid::from_u128(4);
        let controller = NodeActor {
            node_id: Uuid::from_u128(5),
            incarnation: 6,
        };
        let mut reply = Reply {
            nonce,
            recipient: subject,
            controller,
            certificate: None,
            projection: Some(Box::new(IngressProjection {
                version: INGRESS_PROJECTION_VERSION,
                node: subject.actor(),
                revision: 1,
                clock: 10,
                grant_deadline: 45,
                limits: IngressLimits::default(),
                preparations: Vec::new(),
                publications: Vec::new(),
                withdrawals: Vec::new(),
                hostname_challenges: Vec::new(),
            })),
        };
        assert!(reply.matches(nonce, subject, controller, true));
        assert!(!reply.matches(Uuid::from_u128(7), subject, controller, true));
        assert!(!reply.matches(
            nonce,
            SubjectId {
                incarnation: 4,
                ..subject
            },
            controller,
            true
        ));
        assert!(!reply.matches(
            nonce,
            subject,
            NodeActor {
                incarnation: 7,
                ..controller
            },
            true
        ));
        assert!(!reply.matches(nonce, subject, controller, false));
        reply.projection.as_mut().unwrap().node.incarnation += 1;
        assert!(!reply.matches(nonce, subject, controller, true));
        reply.projection.as_mut().unwrap().node = subject.actor();
        reply.projection.as_mut().unwrap().version = 1;
        assert!(!reply.matches(nonce, subject, controller, true));
        let body = serde_json::to_value(super::super::Request::IngressV1 {
            request: Request::Snapshot {
                nonce,
                observations: IngressObservations::default(),
                challenge_ack: None,
            },
        })
        .unwrap();
        assert_eq!(body["type"], "ingress_v1");
        let mut unknown = body;
        unknown["type"] = serde_json::json!("ingress_v2");
        assert!(serde_json::from_value::<super::super::Request>(unknown).is_err());
    }
}
