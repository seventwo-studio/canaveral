use super::*;

// 512 publications with up to 32 backend permits and explicit addresses.
pub(super) const REPLY_BYTES: usize = 6 * 1024 * 1024;

#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "operation", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum Request {
    Snapshot {
        nonce: Uuid,
        observations: Vec<IngressObservation>,
    },
    Withdrawn {
        nonce: Uuid,
        withdrawal: IngressRetirement,
    },
}

impl Request {
    pub(super) fn nonce(&self) -> Uuid {
        match self {
            Self::Snapshot { nonce, .. } | Self::Withdrawn { nonce, .. } => *nonce,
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
}

impl Reply {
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

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Withdrawals {
    recipient: SubjectId,
    pending: Vec<IngressRetirement>,
}

pub(super) async fn drive<F, Fut>(
    directory: &Path,
    recipient: SubjectId,
    platform: Option<Arc<dyn canaverald::ingress::Platform>>,
    probe: mesh::Probe,
    mut contact: F,
) where
    F: FnMut(Request) -> Fut,
    Fut: std::future::Future<Output = Result<Reply, Failure>>,
{
    let Some(platform) = platform else {
        return std::future::pending::<()>().await;
    };
    let result = run(directory, recipient, platform, probe, &mut contact).await;
    if result.is_err() {
        tracing::error!("ingress reconciliation stopped and forwarding closed");
    }
    std::future::pending::<()>().await;
}

async fn run<F, Fut>(
    directory: &Path,
    recipient: SubjectId,
    platform: Arc<dyn canaverald::ingress::Platform>,
    probe: mesh::Probe,
    contact: &mut F,
) -> Result<(), Failure>
where
    F: FnMut(Request) -> Fut,
    Fut: std::future::Future<Output = Result<Reply, Failure>>,
{
    use canaverald::ingress::{Engine, Horizon, Refusal};
    let clock = Arc::new(canaveral_supervisor::BootClock::open().ok_or_else(crypto_error)?);
    let engine = Engine::spawn(recipient.actor(), clock.clone(), platform.connector())
        .map_err(|_| local("could not start ingress forwarding reactor"))?;
    let file = directory.join("ingress-withdrawals.json");
    let stored = load::<Withdrawals>(&file)?;
    let mut created = stored.is_some();
    let mut journal = stored.unwrap_or(Withdrawals {
        recipient,
        pending: Vec::new(),
    });
    if journal.recipient != recipient
        || journal.pending.len() > usize::from(MAX_INGRESS_LISTENERS_PER_NODE)
    {
        return Err(crypto_error());
    }
    let mut cadence = Duration::from_millis(700);
    let mut observations = Vec::new();
    let mut observation_offset = 0;
    loop {
        tokio::time::sleep(cadence).await;
        for _ in 0..8 {
            let Some(&withdrawal) = journal.pending.first() else {
                break;
            };
            let result = contact(Request::Withdrawn {
                nonce: Uuid::new_v4(),
                withdrawal,
            })
            .await;
            if !matches!(
                result,
                Ok(_) | Err(Failure::Api(ErrorCode::IngressClaimStale))
            ) {
                break;
            }
            journal.pending.remove(0);
            save(&file, &journal, true)?;
        }
        let Some((boot, sent)) = clock.sample_non_decreasing() else {
            continue;
        };
        let request = Request::Snapshot {
            nonce: Uuid::new_v4(),
            observations: std::mem::take(&mut observations),
        };
        let reply = match contact(request).await {
            Ok(reply) => reply,
            Err(Failure::Api(
                ErrorCode::IngressNodeUnavailable
                | ErrorCode::InvalidCredentials
                | ErrorCode::StaleIncarnation,
            )) => {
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
        cadence = Duration::from_millis(700.max(5_000_u64.div_ceil(u64::from(
            projection.limits.node_refreshes_per_five_seconds.max(1),
        ))));
        let Ok(report) = engine.restrict(boot, sent.0, projection.clone()).await else {
            continue;
        };
        let bound = report.bound;
        for withdrawal in report.closed {
            if journal.pending.contains(&withdrawal) {
                continue;
            }
            if journal.pending.len() >= usize::from(MAX_INGRESS_LISTENERS_PER_NODE) {
                return Err(crypto_error());
            }
            if platform.withdrawn(withdrawal).await.is_ok() {
                journal.pending.push(withdrawal);
                save(&file, &journal, created)?;
                created = true;
            }
        }
        let Some((probe_boot, probe_start)) = clock.sample_non_decreasing() else {
            continue;
        };
        let Some(remaining) = mesh::probe_grant(&probe, reply.controller.node_id).await else {
            continue;
        };
        if probe_boot != boot || remaining < INGRESS_ACTIVATION_MARGIN_SECONDS * 1000 {
            continue;
        }
        let Some(lease_deadline_nanos) = probe_start
            .0
            .checked_add(remaining.saturating_mul(1_000_000))
        else {
            continue;
        };
        let horizon = Horizon {
            boot,
            sent_nanos: sent.0,
            lease_deadline_nanos,
        };
        projection.publications.retain(|publication| {
            !journal.pending.contains(&IngressRetirement {
                route: publication.route,
                generation: publication.generation,
            })
        });
        // Platform preparation can block without extending the old engine horizon.
        let Ok(prepared) = platform.prepare(&projection, horizon, &bound).await else {
            continue;
        };
        for publication in &mut projection.publications {
            publication.backends.retain(|backend| {
                prepared
                    .reachable
                    .contains(&(publication.route, backend.permit))
            });
        }
        let ports = prepared
            .ports
            .into_iter()
            .filter(|port| {
                projection.publications.iter().any(|publication| {
                    publication.route == port.route
                        && publication.generation == port.generation
                        && !publication.backends.is_empty()
                        && publication.project_connections != 0
                })
            })
            .collect();
        let Ok(report) = engine.reconcile(horizon, projection, ports).await else {
            continue;
        };
        for (listener, reason) in report.refused.into_iter().take(MAX_INGRESS_OBSERVATIONS) {
            let state = match reason {
                Refusal::ProjectConnectionShareExhausted => {
                    IngressRuntimeState::ProjectConnectionShareExhausted
                }
                Refusal::NodeConnectionLimitExhausted => {
                    IngressRuntimeState::NodeConnectionLimitExhausted
                }
            };
            observations.push(IngressObservation { listener, state });
        }
        let count = report.listening.len();
        if count > 0 {
            for index in 0..count.min(MAX_INGRESS_OBSERVATIONS - observations.len()) {
                let listener = report.listening[(observation_offset + index) % count];
                if !observations.iter().any(|entry| entry.listener == listener) {
                    observations.push(IngressObservation {
                        listener,
                        state: IngressRuntimeState::Listening,
                    });
                }
            }
            observation_offset = (observation_offset + MAX_INGRESS_OBSERVATIONS) % count;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn ingress_wire_reports_the_failed_reply_stage() {
        let request = Request::Snapshot {
            nonce: Uuid::from_u128(1),
            observations: Vec::new(),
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
            projection: Some(Box::new(IngressProjection {
                version: 1,
                node: subject.actor(),
                revision: 1,
                clock: 10,
                grant_deadline: 45,
                limits: IngressLimits::default(),
                publications: Vec::new(),
                withdrawals: Vec::new(),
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
        reply.projection.as_mut().unwrap().version = 2;
        assert!(!reply.matches(nonce, subject, controller, true));
        let body = serde_json::to_value(super::super::Request::IngressV1 {
            request: Request::Snapshot {
                nonce,
                observations: Vec::new(),
            },
        })
        .unwrap();
        assert_eq!(body["type"], "ingress_v1");
        let mut unknown = body;
        unknown["type"] = serde_json::json!("ingress_v2");
        assert!(serde_json::from_value::<super::super::Request>(unknown).is_err());
    }
}
