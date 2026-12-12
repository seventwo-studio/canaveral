use super::*;
use crate::container_output::{Read, Relay, RelayFailure, ReplicaOutput, Slot, Tail};
use std::collections::BTreeMap;

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Mode {
    LastExit,
    Running,
}

#[derive(Deserialize)]
struct Options {
    output: Option<Mode>,
}

pub(super) async fn get<S: Store>(
    state: &State<S>,
    actor: Actor,
    object: Object,
    query: Option<&str>,
) -> ApiResult<Response> {
    let Options { output } = serde_urlencoded::from_str(query.unwrap_or_default())
        .map_err(|_| ErrorCode::InvalidRequest)?;
    let mut service = authorised(state, actor, object).await?;
    let Some(output) = output else {
        return resource_response(StatusCode::OK, Resource::Permanent(service));
    };
    let relay = state.diagnostics.as_ref().and_then(|d| d.output.as_deref());
    let mut tails = unavailable(&service);
    // Keep an admission slot until the JSON response has been constructed.
    let permit = relay.and_then(|relay| relay.admission.try_acquire().ok());
    if relay.is_some() && permit.is_none() {
        for entry in &mut tails {
            if matches!(entry.tail, Tail::HostUnreachable) {
                entry.tail = Tail::OutputBusy;
            }
        }
    }
    if let (Some(relay), Some(_)) = (relay, &permit) {
        let (fetched, routes) = tokio::time::timeout(
            std::time::Duration::from_secs(6),
            fetch(
                state,
                relay,
                object,
                &service,
                matches!(output, Mode::LastExit),
            ),
        )
        .await
        .unwrap_or_else(|_| (unavailable(&service), BTreeMap::new()));
        if fetched
            .iter()
            .any(|entry| matches!(entry.tail, Tail::Running { .. } | Tail::Exited { .. }))
        {
            // A revocation or deletion while the host was answering must
            // take effect before any bytes are returned.
            let latest = authorised(state, actor, object).await?;
            tails = if latest.state == service.state
                && latest.generation == service.generation
                && latest.replica_steps == service.replica_steps
                && placement_routes(state, object, &latest).await == routes
            {
                fetched
            } else {
                unavailable(&latest)
            };
            service = latest;
        } else {
            tails = fetched;
        }
    }
    for entry in &mut tails {
        entry.tail.escape_controls();
    }
    let version = service.version;
    let mut body = Resource::Permanent(service)
        .api_body()
        .map_err(|_| ErrorCode::Internal)?;
    body["replicaOutput"] = serde_json::to_value(tails).map_err(|_| ErrorCode::Internal)?;
    let mut response = Json(body).into_response();
    set_etag(&mut response, version);
    Ok(response)
}

async fn authorised<S: Store>(
    state: &State<S>,
    actor: Actor,
    object: Object,
) -> ApiResult<Box<PermanentResource>> {
    match state
        .read(actor, QueryKind::Get(Subject::Object(object)))
        .await?
        .value
    {
        View::Resource(Resource::Permanent(service)) => Ok(service),
        _ => Err(ErrorCode::Internal.into()),
    }
}

fn unavailable(service: &PermanentResource) -> Vec<ReplicaOutput> {
    service
        .replica_steps
        .iter()
        .map(|step| ReplicaOutput {
            replica: step.replica,
            tail: match step.remote_placement {
                RemotePlacementStep::Placed { .. } => Tail::HostUnreachable,
                _ => Tail::TailGone,
            },
        })
        .collect()
}

type Routes = BTreeMap<u16, (NodeActor, Slot)>;

async fn placement_routes<S: Store>(
    state: &State<S>,
    object: Object,
    service: &PermanentResource,
) -> Routes {
    if service
        .replica_steps
        .iter()
        .all(|step| !matches!(step.remote_placement, RemotePlacementStep::Placed { .. }))
    {
        return BTreeMap::new();
    }
    let Some(node_id) = state.diagnostics.as_ref().map(|d| d.node_id) else {
        return BTreeMap::new();
    };
    let Ok(local) = state
        .read(Actor::Internal, QueryKind::LocalNode { node_id })
        .await
    else {
        return BTreeMap::new();
    };
    let View::Resource(Resource::Node(local)) = local.value else {
        return BTreeMap::new();
    };
    let control = Actor::Node(NodeActor {
        node_id,
        incarnation: local.cluster.incarnation,
    });
    let mut routes = BTreeMap::new();
    for step in &service.replica_steps {
        let RemotePlacementStep::Placed { node_id } = step.remote_placement else {
            continue;
        };
        let Ok(current) = state
            .read(
                control,
                QueryKind::PermanentExecution {
                    object,
                    replica: step.replica,
                },
            )
            .await
        else {
            continue;
        };
        let View::PermanentExecution(view) = current.value else {
            continue;
        };
        let Some(held) = view
            .reservation
            .filter(|held| held.node.node_id == node_id && held.generation == service.generation)
        else {
            continue;
        };
        let Some(reservation_revision) = view.reservation_revision else {
            continue;
        };
        routes.insert(
            step.replica,
            (
                held.node,
                Slot {
                    object,
                    generation: service.generation,
                    replica: step.replica,
                    reservation_revision,
                },
            ),
        );
    }
    routes
}

async fn fetch<S: Store>(
    state: &State<S>,
    relay: &Relay,
    object: Object,
    service: &PermanentResource,
    prefer_exit: bool,
) -> (Vec<ReplicaOutput>, Routes) {
    let mut outputs = unavailable(service);
    let routes = placement_routes(state, object, service).await;
    let mut requests = BTreeMap::<NodeActor, Vec<Read>>::new();
    for &(node, slot) in routes.values() {
        requests
            .entry(node)
            .or_default()
            .push(Read { slot, prefer_exit });
    }
    let gathered =
        futures_util::future::join_all(requests.into_iter().map(|(node, reads)| async move {
            let replicas: Vec<_> = reads.iter().map(|read| read.slot.replica).collect();
            let tails = match relay.read(node, reads).await {
                Ok(tails) => tails,
                Err(RelayFailure::Busy) => replicas.iter().map(|_| Tail::OutputBusy).collect(),
                Err(RelayFailure::Unreachable) => return None,
            };
            Some(replicas.into_iter().zip(tails))
        }))
        .await;
    for (replica, tail) in gathered.into_iter().flatten().flatten() {
        if let Some(output) = outputs.iter_mut().find(|output| output.replica == replica) {
            output.tail = tail;
        }
    }
    (outputs, routes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct ForeignService {
        object: Object,
        reads: AtomicUsize,
    }

    impl Store for ForeignService {
        async fn read(&self, query: Query) -> ReadResult<Versioned<View>> {
            self.reads.fetch_add(1, Ordering::Relaxed);
            assert!(matches!(query.actor, Actor::Anonymous));
            assert!(
                matches!(query.kind, QueryKind::Get(Subject::Object(object)) if object == self.object)
            );
            Ok(Err(ErrorCode::Unauthenticated))
        }

        async fn propose(&self, _: Command) -> StorageResult<Outcome> {
            panic!("reading output must not propose a command")
        }

        async fn changes(&self, _: Scope, _: Cursor) -> ReadResult<Batch> {
            panic!("reading output must not use the change log")
        }
    }

    #[tokio::test]
    async fn output_passes_the_callers_identity_and_exact_scope_to_service_authorization() {
        let object = Object {
            id: Uuid::from_u128(1),
            collection: Collection::Permanent {
                project: ProjectScope {
                    organisation_id: Uuid::from_u128(2),
                    project_id: Uuid::from_u128(3),
                },
                resource_kind: PermanentKind::Service,
            },
        };
        let state = build_state(
            Arc::new(ForeignService {
                object,
                reads: AtomicUsize::default(),
            }),
            ApiConfig {
                origin: "http://127.0.0.1".into(),
                secure: false,
                dashboard: None,
                limits: Limits::default(),
                change_signal: ChangeSignal::default(),
            },
            None,
            None,
        )
        .await
        .unwrap();
        for query in [None, Some("output=running")] {
            let result = get(&state, Actor::Anonymous, object, query).await;
            assert_eq!(result.err().unwrap().0, ErrorCode::Unauthenticated);
        }
        assert_eq!(state.store.reads.load(Ordering::Relaxed), 2);
    }

    struct PlacedService {
        object: Object,
        service: PermanentResource,
        reader: Actor,
        controller: NodeActor,
        host: NodeActor,
        revoked: std::sync::atomic::AtomicBool,
        changed: AtomicUsize,
    }

    impl Store for PlacedService {
        async fn read(&self, query: Query) -> ReadResult<Versioned<View>> {
            let change = self.changed.load(Ordering::Relaxed);
            let mut service = self.service.clone();
            if change == 1 {
                service.generation += 1;
            }
            if change == 2 {
                service.replica_steps[0].remote_placement = RemotePlacementStep::Pending;
            }
            let resource = || Resource::Permanent(Box::new(service.clone()));
            let value = match query.kind {
                QueryKind::Get(Subject::Object(object)) => {
                    assert_eq!((query.actor, object), (self.reader, self.object));
                    if self.revoked.load(Ordering::Relaxed) {
                        return Ok(Err(ErrorCode::NotFound));
                    }
                    View::Resource(resource())
                }
                QueryKind::LocalNode { node_id } => {
                    assert_eq!(
                        (query.actor, node_id),
                        (Actor::Internal, self.controller.node_id)
                    );
                    View::Resource(Resource::Node(Node {
                        id: node_id,
                        name: "controller".into(),
                        created_at: 0,
                        version: 1,
                        inventory: serde_json::from_value(json!({
                            "platform": "linux", "architecture": "aarch64",
                            "logicalCpus": 4, "memoryBytes": 1024, "reportedAt": 0
                        }))
                        .unwrap(),
                        cluster: Box::new(NodeCluster {
                            incarnation: self.controller.incarnation,
                            ..Default::default()
                        }),
                    }))
                }
                QueryKind::PermanentExecution { object, replica } => {
                    assert_eq!(
                        (query.actor, object, replica),
                        (Actor::Node(self.controller), self.object, 0)
                    );
                    View::PermanentExecution(Box::new(PermanentExecution {
                        resource: service.clone(),
                        permit: None,
                        runnable: false,
                        reservation: Some(PermanentReservation {
                            object,
                            replica,
                            generation: service.generation,
                            node: self.host,
                        }),
                        reservation_revision: Some(if change == 3 { 2 } else { 1 }),
                        protection: PermanentProtection::Local,
                        runs: Vec::new(),
                        restart_blocked: true,
                        restart_reserved: true,
                        refresh_service_readiness: false,
                        retiring_replica: None,
                        volumes: VolumeRequirements {
                            node: None,
                            access: VolumeAccess::Ready,
                        },
                    }))
                }
                _ => panic!("unexpected output query"),
            };
            Ok(Ok(Versioned {
                cursor: Cursor(0),
                value,
            }))
        }

        async fn propose(&self, _: Command) -> StorageResult<Outcome> {
            panic!("reading output must not propose a command")
        }

        async fn changes(&self, _: Scope, _: Cursor) -> ReadResult<Batch> {
            panic!("reading output must not use the change log")
        }
    }

    #[tokio::test(start_paused = true)]
    async fn relay_returns_only_scoped_tail_after_rechecking_the_grant() {
        let project = ProjectScope {
            organisation_id: Uuid::from_u128(1),
            project_id: Uuid::from_u128(2),
        };
        let object = Object {
            collection: Collection::Permanent {
                project,
                resource_kind: PermanentKind::Service,
            },
            id: Uuid::from_u128(3),
        };
        let controller = NodeActor {
            node_id: Uuid::from_u128(4),
            incarnation: 2,
        };
        let host = NodeActor {
            node_id: Uuid::from_u128(5),
            incarnation: 3,
        };
        let reader = Actor::ProjectKey(
            serde_json::from_value(serde_json::to_value([12; 32]).unwrap()).unwrap(),
        );
        let store = Arc::new(PlacedService {
            object,
            reader,
            controller,
            host,
            revoked: false.into(),
            changed: AtomicUsize::default(),
            service: PermanentResource {
                ingress_routes: vec![],
                id: object.id,
                project,
                version: 1,
                generation: 1,
                state: PermanentState::Desired,
                managed_by: PermanentManager::Direct,
                drift: None,
                observed: vec![],
                conditions: vec![],
                spec: PermanentSpec {
                    schema_version: 1,
                    name: "service".into(),
                    workload: PermanentConfig::Service(ServiceSpec {
                        architecture: "aarch64".into(),
                        replicas: 1,
                        containers: vec![],
                    }),
                },
                replica_steps: vec![ReplicaSteps {
                    replica: 0,
                    remote_placement: RemotePlacementStep::Placed {
                        node_id: host.node_id,
                    },
                }],
            },
        });
        let relay = Arc::<Relay>::default();
        let state = build_state(
            store.clone(),
            ApiConfig {
                origin: "http://127.0.0.1".into(),
                secure: false,
                dashboard: None,
                limits: Limits::default(),
                change_signal: ChangeSignal::default(),
            },
            None,
            Some(Diagnostics {
                incarnation: controller.incarnation,
                hostname_resolver: Arc::new(crate::api::hostname::SystemResolver),
                acme_directory: crate::acme::Directory::default(),
                enrolment_address: None,
                node_id: controller.node_id,
                started: std::time::Instant::now(),
                host_enabled: false,
                health: |_| Box::pin(async { Err(StoreError::Unavailable) }),
                join_material: None,
                control_set: None,
                membership: None,
                output: Some(relay.clone()),
            }),
        )
        .await
        .unwrap();
        for (revoke, change) in [(false, 0), (true, 0), (false, 1), (false, 2), (false, 3)] {
            store.changed.store(0, Ordering::Relaxed);
            store.revoked.store(false, Ordering::Relaxed);
            let (response, ()) =
                tokio::join!(get(&state, reader, object, Some("output=running")), async {
                    let job = relay.take(host).await.expect("routed host read");
                    assert!(!job.reads[0].prefer_exit);
                    assert_eq!(
                        job.reads[0].slot,
                        Slot {
                            object,
                            replica: 0,
                            reservation_revision: 1,
                            generation: 1
                        }
                    );
                    store.revoked.store(revoke, Ordering::Relaxed);
                    store.changed.store(change, Ordering::Relaxed);
                    job.answer
                        .send(Ok(vec![Tail::Running {
                            members: vec![canaveral_container::MemberOutput {
                                member: "web".into(),
                                stdout: canaveral_container::StreamTail {
                                    text: String::new(),
                                    truncated: false,
                                },
                                stderr: canaveral_container::StreamTail {
                                    text: "\x1b[2Jruntime error".into(),
                                    truncated: false,
                                },
                            }],
                        }]))
                        .ok()
                        .unwrap();
                });
            if revoke {
                assert_eq!(response.err().unwrap().0, ErrorCode::NotFound);
            } else {
                let response = response.unwrap();
                let bytes = to_bytes(response.into_body(), 16 * 1024).await.unwrap();
                let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
                if change != 0 {
                    assert_eq!(
                        value["replicaOutput"][0]["state"],
                        if change == 2 {
                            "tail_gone"
                        } else {
                            "host_unreachable"
                        }
                    );
                    assert!(value["replicaOutput"][0].get("members").is_none());
                    continue;
                }
                assert_eq!(value["replicaOutput"][0]["state"], "running");
                assert_eq!(
                    value["replicaOutput"][0]["members"][0]["stderr"]["text"],
                    "\\u{1b}[2Jruntime error"
                );
            }
        }
        store.revoked.store(false, Ordering::Relaxed);
        store.changed.store(0, Ordering::Relaxed);
        let response = get(&state, reader, object, None).await.unwrap();
        let bytes = to_bytes(response.into_body(), 16 * 1024).await.unwrap();
        let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert!(value.get("replicaOutput").is_none());
        let response = get(&state, reader, object, Some("output=last_exit"))
            .await
            .unwrap();
        let bytes = to_bytes(response.into_body(), 16 * 1024).await.unwrap();
        let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(value["replicaOutput"][0]["state"], "host_unreachable");
        let _admission = relay.admission.acquire_many(4).await.unwrap();
        let response = get(&state, reader, object, Some("output=last_exit"))
            .await
            .unwrap();
        let bytes = to_bytes(response.into_body(), 16 * 1024).await.unwrap();
        let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(value["replicaOutput"][0]["state"], "output_busy");
    }
}
