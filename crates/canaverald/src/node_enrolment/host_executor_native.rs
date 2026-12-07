use super::*;
use crate::{
    node_enrolment::{executor, member::contact_placement, placement::Executor},
    registry_fixture::{reply, request, Registry},
};
use canaveral_container::registry::{self, RegistryCredentials, RegistryProject};
use std::{collections::BTreeMap, path::PathBuf};

const MANIFEST: &str = "application/vnd.oci.image.manifest.v1+json";
const CONFIG: &str = "application/vnd.oci.image.config.v1+json";
const LAYER: &str = "application/vnd.oci.image.layer.v1.tar";

struct Anonymous;
impl RegistryCredentials for Anonymous {
    fn bearer_login(
        &self,
        _: RegistryProject,
        _: &str,
        _: &str,
        _: &reqwest::Url,
    ) -> Result<Option<registry::RegistryLogin>, registry::PullError> {
        Ok(None)
    }
}

fn digest(bytes: &[u8]) -> String {
    format!("sha256:{}", hex(bytes))
}

fn hex(bytes: &[u8]) -> String {
    Fingerprint::of(bytes)
        .bytes()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn fixture_registry(root: &Path) -> Registry {
    use serde_json::json;
    let layer = std::process::Command::new(root.join("tar-header"))
        .arg("write-pax")
        .stdin(std::fs::File::open(root.join("registry-hello")).unwrap())
        .output()
        .unwrap();
    assert!(layer.status.success());
    let layer = layer.stdout;
    let architecture = match std::env::consts::ARCH {
        "aarch64" => "arm64",
        "x86_64" => "amd64",
        other => panic!("unsupported {other}"),
    };
    let config = serde_json::to_vec(&json!({
        "architecture": architecture, "os": "linux",
        "rootfs": {"type":"layers","diff_ids":[digest(&layer)]},
        "config": {"Entrypoint":["/hello"]},
    }))
    .unwrap();
    let descriptor =
        |kind, bytes: &[u8]| json!({"digest":digest(bytes),"size":bytes.len(),"mediaType":kind});
    let manifest = serde_json::to_vec(&json!({
        "schemaVersion": 2, "mediaType": MANIFEST,
        "config": descriptor(CONFIG, &config), "layers":[descriptor(LAYER, &layer)]
    }))
    .unwrap();
    let routes = BTreeMap::from([
        (
            "/v2/host/fixture/manifests/initial".to_string(),
            (MANIFEST, manifest.clone()),
        ),
        (
            format!("/v2/host/fixture/manifests/{}", digest(&manifest)),
            (MANIFEST, manifest),
        ),
        (
            format!("/v2/host/fixture/blobs/{}", digest(&config)),
            ("application/octet-stream", config),
        ),
        (
            format!("/v2/host/fixture/blobs/{}", digest(&layer)),
            ("application/octet-stream", layer),
        ),
    ]);
    let cert = CertificateDer::from(std::fs::read(root.join("registry-cert.der")).unwrap());
    let key = PrivateKeyDer::from(PrivatePkcs8KeyDer::from(
        std::fs::read(root.join("registry-key.der")).unwrap(),
    ));
    let config = Arc::new(
        rustls::ServerConfig::builder_with_provider(provider())
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![cert], key)
            .unwrap(),
    );
    Registry::spawn(move |socket| {
        let server = rustls::ServerConnection::new(config.clone()).unwrap();
        let mut stream = rustls::StreamOwned::new(server, socket);
        let Some(request) = request(&mut stream) else {
            return;
        };
        assert!(request.authorization.is_none());
        if let Some((kind, body)) = routes.get(&request.path) {
            reply(&mut stream, 200, &[("Content-Type", kind)], body).unwrap();
        } else {
            reply(&mut stream, 404, &[], &[]).unwrap();
        }
        stream.conn.send_close_notify();
        let _ = stream.conn.write_tls(&mut stream.sock);
    })
}

fn tool(path: PathBuf) -> serde_json::Value {
    let path = path.canonicalize().unwrap();
    serde_json::json!({"path": path, "sha256":hex(&std::fs::read(path).unwrap())})
}

fn setup_worker(root: &Path, private: &Path, project: ProjectScope) -> PathBuf {
    let path = private.join("host-worker.json");
    let bin = |name| tool(root.join("bin").join(name));
    let system = |name: &str| {
        let output = std::process::Command::new("sh")
            .args(["-c", "command -v \"$1\"", "fixture", name])
            .output()
            .unwrap();
        assert!(output.status.success(), "native fixture tool {name}");
        tool(PathBuf::from(
            String::from_utf8(output.stdout).unwrap().trim(),
        ))
    };
    let config = serde_json::json!({
        "organisation": project.organisation_id,
        "runtimeRoot": private.join("runtime"),
        "networkRoot": private.join("network"),
        "registryStaging": private.join("staging"),
        "containerdSocket": root.join("run/containerd.sock"),
        "containerdVersion": std::fs::read_to_string(root.join("version")).unwrap().trim(),
        "cgroupParent": std::fs::read_to_string(root.join("cgroup")).unwrap().trim(),
        "cpuMillis": 1000, "memoryBytes": 268_435_456u64, "processLimit": 64,
        "imageRoot": root.join("root"), "imageCacheBytes": 268_435_456u64, "imageBytes": 33_554_432u64,
        "range": { "base": "10.80.0.0", "prefix": 24, "project_prefix": 28 },
        "ctr": bin("ctr"), "shim": bin("containerd-shim-runc-v2"), "runc": bin("runc"),
        "ip": system("ip"), "nsenter": system("nsenter"), "nft": system("nft"),
        "conntrack": system("conntrack"), "unshare": system("unshare"),
    });
    save(&path, &config, false).unwrap();
    path
}

#[tokio::test]
#[ignore = "requires the prepared Linux host executor fixture"]
async fn enrolled_container_stops_when_its_control_grants_end() {
    let _ = tracing_subscriber::fmt().with_test_writer().try_init();
    let root = PathBuf::from(
        std::env::var_os("CNV_CONTAINER_FIXTURE")
            .expect("native host executor fixture requires CNV_CONTAINER_FIXTURE"),
    );
    let fixture = RenewalFixture::start().await;
    let endpoint = fixture.listener.local_addr().unwrap();
    let controller = fixture.subject.actor();
    let trusted = [fixture.authority.certificate.clone()];
    let (stop, server) = serve_renewal_listener(
        fixture.listener,
        fixture.store.clone(),
        fixture.directory.path().to_owned(),
        Arc::new(renewal::Lane::new(OrdinaryRenewal::FixedEpoch)),
    );
    let registry = fixture_registry(&root);
    let mut inventory = canaverald::inventory(fixture.directory.path(), true)
        .await
        .unwrap();
    inventory.platform = HostPlatform::Linux;
    inventory.architecture = std::env::consts::ARCH.into();
    let (key, issued) = tests::enrol_host(
        &fixture.store,
        fixture.operator,
        &inventory,
        endpoint,
        &trusted,
        [33; 32],
        HostRole::Container,
    )
    .await;
    let subject = issued.subject;
    let project = ProjectScope {
        organisation_id: Uuid::new_v4(),
        project_id: Uuid::new_v4(),
    };
    let object = Object {
        collection: Collection::Permanent {
            project,
            resource_kind: PermanentKind::Service,
        },
        id: Uuid::new_v4(),
    };
    let resources = Resources {
        cpu_millicores: 100,
        memory_bytes: 32 << 20,
        disk_bytes: 8 << 20,
        gpu_memory_bytes: 0,
    };
    let current = cluster_for(&fixture.store, true).await.unwrap();
    let version = current
        .nodes
        .iter()
        .find(|node| node.id == subject.node_id)
        .unwrap()
        .version;
    let image_id = Uuid::new_v4();
    for (mutation, if_match) in [
        (
            Mutation::CreateOrganisation {
                organisation_id: project.organisation_id,
                name: "Executor fixture".into(),
                first_owner_id: Uuid::new_v4(),
                setup: None,
            },
            None,
        ),
        (
            Mutation::ConfigureNode {
                node: subject.actor(),
                name: None,
                roles: None,
                budgets: Some(NodeBudgets {
                    permanent: resources,
                    ..NodeBudgets::default()
                }),
                tenancy: Some(NodeTenancy::Dedicated {
                    organisation_id: project.organisation_id,
                }),
            },
            Some(version),
        ),
        (
            Mutation::CreateProject {
                project,
                name: "Executor project".into(),
                first_owner_id: Uuid::new_v4(),
            },
            None,
        ),
        (
            Mutation::CreatePermanent {
                object,
                manager: PermanentManager::Direct,
                spec: Box::new(PermanentSpec {
                    schema_version: 1,
                    name: "hello".into(),
                    workload: PermanentConfig::Service(ServiceSpec {
                        architecture: inventory.architecture.clone(),
                        replicas: 1,
                        containers: vec![ServiceContainer {
                            name: "hello".into(),
                            image: ImageRef { id: image_id },
                            resources,
                            ports: vec![],
                            health_check: None,
                            restart_policy: RestartPolicy::Never,
                            volumes: vec![],
                            secrets: vec![],
                        }],
                    }),
                }),
            },
            None,
        ),
    ] {
        let operation = Some(Operation {
            id: Uuid::new_v4(),
            fingerprint: Fingerprint::of(&serde_json::to_vec(&mutation).unwrap()),
        });
        let result = fixture
            .store
            .propose(Command::V2(CommandV2 {
                actor: fixture.operator,
                at: 0,
                operation,
                if_match,
                mutation,
            }))
            .await
            .unwrap();
        assert!(
            matches!(result, Outcome::V1(Applied::Resource(_))),
            "{result:?}"
        );
    }
    let current = cluster_for(&fixture.store, true).await.unwrap();
    publish_mesh(
        &fixture.store,
        true,
        None,
        current,
        subject,
        &mesh::Request {
            nonce: Uuid::new_v4(),
            public_key: [33; 32],
            endpoint: "192.0.2.33:51820".parse().unwrap(),
            publish_new_key: true,
            previous_public: None,
            floor: None,
            applied: None,
        },
    )
    .await
    .unwrap();

    let local = tempfile::tempdir_in(&root).unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(local.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    private_file::private_state_dir(local.path()).unwrap();
    let queue_path = local.path().join("queue");
    let daemon = local.path().join("daemon");
    private_file::private_state_dir(&daemon).unwrap();
    let checkpoint = control_proof::current(&fixture.store).await.unwrap();
    let state = MemberState::placement_fixture(endpoint, trusted[0].clone(), issued)
        .persist_executor_fixture(&daemon, checkpoint, &key);

    let staging = local.path().join("resolve");
    private_file::private_state_dir(&staging).unwrap();
    let ca = std::fs::read(root.join("registry-ca.pem")).unwrap();
    let image_client = registry::RegistryClient::native_fixture(
        RegistryProject {
            organisation: project.organisation_id.try_into().unwrap(),
            project: project.project_id.try_into().unwrap(),
        },
        Arc::new(Anonymous),
        staging,
        registry::PullLimits::default(),
        Some(&ca),
    )
    .unwrap();
    let reference =
        registry::RegistryReference::parse(&format!("{}/host/fixture:initial", registry.address))
            .unwrap();
    let pinned = image_client.resolve(&reference).await.unwrap();
    let pinned = serde_json::from_value(serde_json::to_value(pinned).unwrap()).unwrap();
    crate::remote_placement::submit(
        &fixture.store,
        true,
        controller,
        RemotePlacement::ResolveImages {
            object,
            generation: 1,
            images: Some(BTreeMap::from([(image_id, pinned)])),
        },
        None,
    )
    .await
    .unwrap();
    let (probe, mut probes) = mesh::probe_channel();
    let _admission = tokio::spawn(async move {
        while let Some((_, reply)) = probes.recv().await {
            let _ = reply.send(Some(15_000));
        }
    });
    let poll = || placement::Request::Poll {
        nonce: Uuid::new_v4(),
        after: None,
    };
    let mut planner = crate::remote_placement::PlacementReconciler::new(controller);
    let dispatch = tokio::time::timeout(DEADLINE, async {
        loop {
            let response = contact_placement(&state, &key, poll(), probe.clone()).await;
            if let Ok(placement::Reply::Dispatch {
                dispatch: Some(dispatch),
                ..
            }) = response
            {
                break dispatch;
            }
            planner
                .step(&fixture.store, true, None, None)
                .await
                .unwrap();
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("committed container dispatch did not arrive");
    let roster = roster_from_verified_checkpoint(state.verified_checkpoint().unwrap()).unwrap();
    let premature = crate::node_enrolment::first_placement::Claim {
        nonce: Uuid::new_v4(),
        work: dispatch.work,
        heartbeat: Heartbeat {
            execution: Execution {
                target: LeaseTarget {
                    installation: subject.installation_id,
                    host: subject.node_id,
                    workload: dispatch.assignment_id,
                },
                placement: Placement {
                    epoch: EPOCH,
                    incarnation: subject.incarnation,
                    generation: dispatch.work.generation(),
                },
                generation: Uuid::new_v4(),
            },
            request: LeaseRequest {
                origin: ClockOrigin {
                    boot: Uuid::new_v4(),
                    supervisor: 1,
                },
                challenge: 1,
                sent: LeaseInstant(1),
            },
            policy: roster.policy(LeaseDuration(LEASE_DURATION_NS)),
            term_floor: roster.id.term,
        },
        retry: false,
    };
    assert!(matches!(
        contact_placement(
            &state,
            &key,
            placement::Request::Authorize {
                claim: Box::new(premature)
            },
            probe.clone()
        )
        .await,
        Err(Failure::Api(ErrorCode::InvalidRequest))
    ));
    let mut host_member = placement::Member::open(&daemon, subject).unwrap();
    let queue = executor::Queue::open(queue_path.clone(), subject).unwrap();
    host_member
        .pass(&probe, Some(&queue), &mut |request, probe| {
            contact_placement(&state, &key, request, probe)
        })
        .await
        .unwrap();
    let config = setup_worker(&root, local.path(), project);
    let worker = tokio::task::spawn_blocking(move || {
        executor::Worker::run_fixture(daemon, queue_path, config, ca)
    });
    tokio::time::timeout(Duration::from_secs(30), async {
        while queue.observe(&dispatch).await != RemoteResult::Started {
            assert!(
                !worker.is_finished(),
                "host executor ended before releasing the replica"
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("host did not pull, attach and release the replica");
    let intent = queue.intent(&dispatch).unwrap().unwrap();
    for _ in 0..3 {
        host_member
            .pass(&probe, Some(&queue), &mut |request, probe| {
                contact_placement(&state, &key, request, probe)
            })
            .await
            .unwrap();
    }
    drop(stop);
    server.await.unwrap();
    tokio::time::timeout(Duration::from_secs(100), worker)
        .await
        .expect("host did not contain workload after control stopped")
        .unwrap()
        .unwrap();
    assert_eq!(queue.observe(&dispatch).await, RemoteResult::Unknown);
    assert!(!local
        .path()
        .join("queue")
        .join(intent.generation.to_string())
        .join("netns")
        .exists());
    let namespace = format!("org-{}", project.organisation_id.simple());
    for command in ["tasks", "containers"] {
        let output = std::process::Command::new(root.join("bin/ctr"))
            .arg("--address")
            .arg(root.join("run/containerd.sock"))
            .args([
                "--timeout",
                "5s",
                "--namespace",
                &namespace,
                command,
                "list",
                "--quiet",
            ])
            .output()
            .unwrap();
        assert!(output.status.success(), "fixture {command} inventory");
        assert!(output.stdout.is_empty(), "fixture left owned {command}");
    }
    println!("enrolled dedicated host verified authority, pulled, attached, started, fenced and detached");
}
