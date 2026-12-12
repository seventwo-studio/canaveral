use super::*;
use crate::{
    node_enrolment::{executor, member::contact_placement, placement::Executor},
    registry_fixture::{reply, request, Registry},
};
use std::{collections::BTreeMap, path::PathBuf};

const MANIFEST: &str = "application/vnd.oci.image.manifest.v1+json";
const CONFIG: &str = "application/vnd.oci.image.config.v1+json";
const LAYER: &str = "application/vnd.oci.image.layer.v1.tar";
/// How long the client resolves the ready server every 250 ms from its own
/// namespace before its one request. Longer than every cadence and lifetime
/// that keeps the answer current: the 2 to 7 s report cadence, the 15 s
/// observation grant plus two 5 s clock ticks, the 11 s consumer margin, the
/// 3 s read cache and the 3 s started receipt. A single well-timed lookup
/// cannot pass it.
const STEADY_SECONDS: u64 = 45;

// The observer in host_http.c sleeps for this period after each DNS reply.
const DNS_WATCH_PERIOD: Duration = Duration::from_millis(250);
const POST_PRUNE_DNS_WINDOW: Duration = Duration::from_secs(2);
// Allow a period for the sleep and one for the reply and scheduling.
const DNS_WATCH_MAX_GAP: Duration = DNS_WATCH_PERIOD.saturating_mul(2);

/// A resolver of one name, run from a member's network namespace with
/// nsenter, that prints every lookup with its time, outcome and response
/// code, to the log or to `output`. The time series records when and how
/// project DNS stopped answering. The watcher is killed on drop, before
/// the namespace has to go.
struct DnsWatch(std::process::Child);

impl DnsWatch {
    fn start(
        root: &Path,
        private: &Path,
        name: &str,
        label: &str,
        command: &str,
        seconds: u64,
        output: Option<&Path>,
    ) -> Option<Self> {
        let (namespace, resolver) = (private.join("netns"), private.join("resolv.conf"));
        if !namespace.exists() || !resolver.exists() {
            return None;
        }
        let child = std::process::Command::new("nsenter")
            .arg(format!("--net={}", namespace.display()))
            .arg(root.join("host-http"))
            .args([command, name, &seconds.to_string()])
            .arg(resolver)
            .arg(label)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(output.map_or_else(std::process::Stdio::inherit, |path| {
                std::fs::File::create(path).unwrap().into()
            }))
            .spawn()
            .unwrap();
        Some(Self(child))
    }
}

impl Drop for DnsWatch {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// The server's own name, looked up from its namespace through the client's
/// life and cleanup. The resolver answered every lookup, never with
/// NXDOMAIN, always with one address when it named one, and the lookups
/// went on past the client's cleanup. SERVFAIL is allowed: the server is
/// deliberately unready for a while after it serves its one GET. Before
/// member-level fences, the client's cleanup fence silenced the whole
/// project for 0.85 to 2 s.
fn check_server_dns(log: &str, client_ended: std::time::SystemTime, pruned: std::time::SystemTime) {
    let seconds = |at: std::time::SystemTime| {
        at.duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs_f64()
    };
    let mut addresses = std::collections::BTreeSet::new();
    let mut last_after_exit = seconds(client_ended);
    for line in log
        .split_inclusive('\n')
        .take_while(|line| line.ends_with('\n'))
    {
        let line = line.trim_end();
        println!("{line}");
        // server-dns <seconds> #<n> <outcome> rcode=<r> address=<a> took_ms=<t>
        let fields: Vec<&str> = line.split_whitespace().collect();
        assert!(fields.len() == 7 && fields[0] == "server-dns", "{line}");
        let at: f64 = fields[1].parse().unwrap();
        assert_ne!(
            fields[3], "silent",
            "project DNS went silent for the server during the client's life or cleanup: {line}"
        );
        assert!(
            matches!(
                (fields[3], fields[4]),
                ("ok", "rcode=0") | ("no-address", "rcode=2")
            ),
            "unexpected project DNS reply for the server's name: {line}"
        );
        if fields[3] == "ok" {
            addresses.insert(fields[5].to_owned());
        }
        if at >= seconds(client_ended) {
            assert!(
                at - last_after_exit <= DNS_WATCH_MAX_GAP.as_secs_f64(),
                "no DNS observation for {:.3}s after the client ended: {line}",
                at - last_after_exit
            );
            last_after_exit = at;
        }
    }
    assert_eq!(addresses.len(), 1, "the server resolved to {addresses:?}");
    assert!(
        last_after_exit >= seconds(pruned + POST_PRUNE_DNS_WINDOW),
        "the last DNS observation was {:.3}s after pruning, expected at least {POST_PRUNE_DNS_WINDOW:?}",
        last_after_exit - seconds(pruned)
    );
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

fn fixture_registry(root: &Path) -> (Registry, [String; 2]) {
    use serde_json::json;
    let layer = std::process::Command::new(root.join("tar-header"))
        .arg("write-pax")
        .stdin(std::fs::File::open(root.join("host-http")).unwrap())
        .output()
        .unwrap();
    assert!(layer.status.success());
    let layer = layer.stdout;
    let architecture = match std::env::consts::ARCH {
        "aarch64" => "arm64",
        "x86_64" => "amd64",
        other => panic!("unsupported {other}"),
    };
    let mut routes = BTreeMap::new();
    let descriptor =
        |kind, bytes: &[u8]| json!({"digest":digest(bytes),"size":bytes.len(),"mediaType":kind});
    // The client image defaults to serving, with a config distinct from the
    // server's. Only the service spec's declared command and arguments make
    // it fetch, so a dropped override times out.
    let digests = [
        json!({"Entrypoint": ["/hello", "serve"]}),
        json!({"Entrypoint": ["/hello"], "Cmd": ["serve"]}),
    ]
    .map(|process| {
        let config = serde_json::to_vec(&json!({
            "architecture": architecture, "os": "linux",
            "rootfs": {"type":"layers","diff_ids":[digest(&layer)]},
            "config": process,
        }))
        .unwrap();
        let manifest = serde_json::to_vec(&json!({
            "schemaVersion": 2, "mediaType": MANIFEST,
            "config": descriptor(CONFIG, &config), "layers":[descriptor(LAYER, &layer)]
        }))
        .unwrap();
        let manifest_digest = digest(&manifest);
        routes.insert(
            format!("/v2/host/fixture/manifests/{manifest_digest}"),
            (MANIFEST, manifest),
        );
        routes.insert(
            format!("/v2/host/fixture/blobs/{}", digest(&config)),
            ("application/octet-stream", config),
        );
        manifest_digest
    });
    routes.insert(
        format!("/v2/host/fixture/blobs/{}", digest(&layer)),
        ("application/octet-stream", layer),
    );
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
    let registry = Registry::spawn(move |socket| {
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
    });
    (registry, digests)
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
        "conntrack": system("conntrack"),
    });
    save(&path, &config, false).unwrap();
    path
}

const RESTART_CHILD: &str = "CNV_HOST_EXECUTOR_RESTART_CHILD";

struct FixtureProcess(std::process::Child);

impl Drop for FixtureProcess {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn restart_child(root: &Path, local: &Path) {
    use std::sync::atomic::Ordering;
    let control = Arc::new(executor::FixtureControl::default());
    let observer = control.clone();
    let marker = local.join("restart-worker-opened");
    std::thread::spawn(move || {
        while !observer.opened.load(Ordering::Acquire) {
            std::thread::sleep(Duration::from_millis(20));
        }
        private_file::write_durable(&marker, b"", false).unwrap();
    });
    executor::Worker::run_fixture(
        local.join("daemon"),
        local.join("queue"),
        local.join("host-worker.json"),
        std::fs::read(root.join("registry-ca.pem")).unwrap(),
        control,
    )
    .unwrap();
}

fn assert_restart_contains_before_opening_containerd(
    root: &Path,
    daemon: &Path,
    queue: &Path,
    config: &Path,
    ca: Vec<u8>,
) {
    let local = config.parent().unwrap();
    // Unlike a process exit, stopping the in-process worker can leave an
    // endpoint reader holding the runtime until its next publication check.
    // Prove the journal is free before starting the separate crash fixture.
    {
        let journal = std::fs::File::open(local.join("runtime/.lock")).unwrap();
        let until = std::time::Instant::now() + Duration::from_secs(8);
        loop {
            match journal.try_lock() {
                Ok(()) => break,
                Err(std::fs::TryLockError::WouldBlock) if std::time::Instant::now() < until => {
                    std::thread::sleep(Duration::from_millis(20));
                }
                Err(error) => panic!("previous worker did not release its journal: {error}"),
            }
        }
    }
    let module = module_path!().split_once("::").unwrap().1;
    let case = format!("{module}::enrolled_container_stops_when_its_control_grants_end");
    let mut exited_worker = FixtureProcess(
        std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &case, "--ignored", "--nocapture"])
            .env(RESTART_CHILD, local)
            .spawn()
            .unwrap(),
    );
    let opened = local.join("restart-worker-opened");
    let until = std::time::Instant::now() + Duration::from_secs(8);
    while !opened.exists() {
        assert!(
            exited_worker.0.try_wait().unwrap().is_none(),
            "executor child exited before opening"
        );
        assert!(
            std::time::Instant::now() < until,
            "executor child did not open"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    let parent = std::fs::read_to_string(root.join("cgroup")).unwrap();
    let group = Path::new(parent.trim()).join(format!("r-{:064x}", 1));
    std::fs::create_dir(&group).unwrap();
    let mut survivor = FixtureProcess(
        std::process::Command::new("/bin/sleep")
            .arg("30")
            .spawn()
            .unwrap(),
    );
    std::fs::write(group.join("cgroup.procs"), survivor.0.id().to_string()).unwrap();
    exited_worker.0.kill().unwrap();
    assert!(!exited_worker.0.wait().unwrap().success());
    assert!(std::fs::read_to_string(group.join("cgroup.events"))
        .unwrap()
        .lines()
        .any(|line| line == "populated 1"));
    let mut wrong_version: serde_json::Value = load(config).unwrap().unwrap();
    wrong_version["containerdVersion"] = "0.0.0-restart-fixture".into();
    let wrong_config = config.with_file_name("restart-worker.json");
    save(&wrong_config, &wrong_version, false).unwrap();
    let result = executor::Worker::run_fixture(
        daemon.to_owned(),
        queue.to_owned(),
        wrong_config,
        ca,
        Arc::new(executor::FixtureControl::default()),
    );
    let events = std::fs::read_to_string(group.join("cgroup.events")).unwrap();
    let already_exited = survivor.0.try_wait().unwrap().is_some();
    if !already_exited {
        let _ = survivor.0.kill();
        survivor.0.wait().unwrap();
    }
    std::fs::remove_dir(&group).unwrap();
    assert!(matches!(
        result,
        Err(Failure::Local("host_executor_containerd_unavailable"))
    ));
    assert!(
        events.lines().any(|line| line == "frozen 1")
            && events.lines().any(|line| line == "populated 0"),
        "restart reached the engine before containing the surviving cgroup: {events}"
    );
    println!("restart contained the surviving cgroup before containerd version validation");
}

struct FinishWorker(Arc<executor::FixtureControl>);

impl Drop for FinishWorker {
    fn drop(&mut self) {
        use std::sync::atomic::Ordering;
        self.0.stop.store(true, Ordering::Release);
        self.0.park.store(false, Ordering::Release);
    }
}

fn owned_tasks(root: &Path) -> String {
    let output = std::process::Command::new(root.join("bin/ctr"))
        .arg("--address")
        .arg(root.join("run/containerd.sock"))
        .args([
            "--timeout",
            "5s",
            "--namespace",
            "org-00000000000000000000000000000001",
            "tasks",
            "list",
        ])
        .output()
        .unwrap();
    assert!(output.status.success());
    String::from_utf8(output.stdout).unwrap()
}

fn server_cgroup(root: &Path) -> PathBuf {
    let tasks = owned_tasks(root);
    let mut tasks = tasks.lines().skip(1);
    let server = tasks.next().expect("server task");
    assert!(tasks.next().is_none(), "client task still present");
    let pid = server
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse::<u32>()
        .unwrap();
    let membership = std::fs::read_to_string(format!("/proc/{pid}/cgroup")).unwrap();
    let group = membership
        .lines()
        .find_map(|line| line.strip_prefix("0::/"))
        .unwrap();
    let replica = Path::new("/sys/fs/cgroup")
        .join(group)
        .parent()
        .unwrap()
        .to_path_buf();
    let parent = std::fs::read_to_string(root.join("cgroup")).unwrap();
    assert_eq!(replica.parent().unwrap(), Path::new(parent.trim()));
    replica
}

#[tokio::test]
#[ignore = "requires the prepared Linux host executor fixture"]
async fn enrolled_container_stops_when_its_control_grants_end() {
    use tracing_subscriber::{filter::LevelFilter, layer::SubscriberExt, util::SubscriberInitExt};
    let targets = tracing_subscriber::filter::Targets::new()
        .with_default(LevelFilter::WARN)
        .with_target("canaverald::node_enrolment", LevelFilter::DEBUG);
    let _ = tracing_subscriber::registry()
        .with(targets)
        .with(tracing_subscriber::fmt::layer().with_test_writer())
        .try_init();
    let root = PathBuf::from(
        std::env::var_os("CNV_CONTAINER_FIXTURE")
            .expect("native host executor fixture requires CNV_CONTAINER_FIXTURE"),
    );
    if let Some(local) = std::env::var_os(RESTART_CHILD) {
        tokio::task::spawn_blocking(move || restart_child(&root, Path::new(&local)))
            .await
            .unwrap();
        return;
    }
    let fixture = RenewalFixture::start().await;
    let endpoint = fixture.listener.local_addr().unwrap();
    let controller = fixture.subject.actor();
    // The host fixture exercises real cgroups and containerd. The dedicated
    // mesh wire fixture qualifies the worker that supplies this evidence.
    let (probe, mut probes) = mesh::probe_channel();
    let _admission = tokio::spawn(async move {
        while let Some((node, reply)) = probes.recv().await {
            assert_eq!(node, controller.node_id);
            let _ = reply.send(Some(15_000));
        }
    });
    let output_relay = Arc::new(canaverald::container_output::Relay::default());
    let serve = |socket| {
        let output = Arc::clone(&output_relay);
        let control_store = fixture.store.clone();
        let control_state = fixture.directory.path().to_owned();
        let local_probe = probe.clone();
        async move {
            let mut listener = Listener {
                output,
                socket: Some(socket),
                ..Listener::new(None)
            };
            listener.set_replicated();
            listener
                .enable_ordinary_renewal(&control_store)
                .await
                .unwrap();
            listener.set_local_placement_probe(local_probe);
            let (stop, receiver) = tokio::sync::watch::channel(());
            let server = tokio::spawn(async move {
                listen(
                    listener,
                    control_store,
                    &control_state,
                    true,
                    600,
                    None,
                    receiver,
                )
                .await;
            });
            (stop, server)
        }
    };
    let (stop, server) = serve(fixture.listener).await;
    let executor_root = root.join("host-executor");
    private_file::private_state_dir(&executor_root).unwrap();
    let local = tempfile::Builder::new()
        .prefix("run-")
        .tempdir_in(&executor_root)
        .unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(local.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    private_file::private_state_dir(local.path()).unwrap();
    let queue_path = local.path().join("queue");
    let daemon = local.path().join("daemon");
    private_file::private_state_dir(&daemon).unwrap();
    let mesh_key = mesh::LocalKey::generate().unwrap();
    let mesh_public_key = STANDARD
        .decode(mesh_key.public_string())
        .unwrap()
        .try_into()
        .unwrap();
    mesh::IdentityFile::open_or_create(&daemon, fixture.subject, Some(mesh_key)).unwrap();
    let state = MemberState::bootstrap(
        &daemon,
        fixture.subject,
        &STANDARD.encode(fixture.key.serialize_der()),
        fixture.checkpoint.clone(),
    )
    .await
    .unwrap();
    let (subject, key) = state.local_identity().unwrap();
    assert_eq!(subject, fixture.subject);
    assert_eq!(state.verified_checkpoint().unwrap(), &fixture.checkpoint);
    propose(
        fixture.store.as_ref(),
        None,
        Actor::Node(controller),
        Mutation::ReportInventory {
            node_id: subject.node_id,
            incarnation: subject.incarnation,
            inventory: canaverald::inventory(&daemon, true).await.unwrap(),
        },
        None,
    )
    .await
    .unwrap();
    let project = ProjectScope {
        organisation_id: Uuid::from_u128(1),
        project_id: Uuid::new_v4(),
    };
    let object = Object {
        collection: Collection::Permanent {
            project,
            resource_kind: PermanentKind::Service,
        },
        id: Uuid::new_v4(),
    };
    let client = Object {
        id: Uuid::new_v4(),
        ..object
    };
    let (registry, [server_digest, client_digest]) = fixture_registry(&root);
    let clock_store = fixture.store.clone();
    let clock_worker = tokio::spawn(async move {
        crate::config::drive_clock(&clock_store, true, None).await;
    });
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
    let client_image = Uuid::new_v4();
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
                roles: Some(NodeRoles {
                    control: true,
                    host: [HostRole::Container].into(),
                }),
                budgets: Some(NodeBudgets {
                    permanent: Resources {
                        cpu_millicores: resources.cpu_millicores * 4,
                        memory_bytes: resources.memory_bytes * 4,
                        disk_bytes: resources.disk_bytes * 4,
                        gpu_memory_bytes: 0,
                    },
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
                        architecture: std::env::consts::ARCH.into(),
                        replicas: 1,
                        containers: vec![ServiceContainer {
                            name: "hello".into(),
                            image: ImageRef { id: image_id },
                            resources,
                            ports: vec![ServicePort {
                                name: "http".into(),
                                port: 8080,
                            }],
                            health_check: Some(HealthCheck {
                                port: "http".into(),
                                interval_seconds: 5,
                                timeout_seconds: 1,
                                success_threshold: 2,
                                failure_threshold: 1,
                            }),
                            restart_policy: RestartPolicy::Never,
                            volumes: vec![],
                            secrets: vec![],
                            command: None,
                            args: None,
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
    member::contact_mesh(
        &state,
        &key,
        mesh::Request {
            nonce: Uuid::new_v4(),
            public_key: mesh_public_key,
            endpoint: "192.0.2.33:51820".parse().unwrap(),
            publish_new_key: true,
            previous_public: None,
            floor: None,
            applied: None,
        },
    )
    .await
    .unwrap();

    let ca = std::fs::read(root.join("registry-ca.pem")).unwrap();
    let catalogue = local.path().join("imports.json");
    save(
        &catalogue,
        &serde_json::json!([
            {
                "project": project,
                "imageId": image_id,
                "reference": format!("{}/host/fixture@{server_digest}", registry.address),
            },
            {
                "project": project,
                "imageId": client_image,
                "reference": format!("{}/host/fixture@{client_digest}", registry.address),
            },
        ]),
        false,
    )
    .unwrap();
    let mut imports =
        crate::remote_placement::ImportCatalogue::open(&catalogue, local.path()).unwrap();
    imports.fixture_ca = Some(ca.clone());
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
                .step(&fixture.store, true, Some(&imports), None)
                .await
                .unwrap();
            tokio::time::sleep(Duration::from_millis(150)).await;
        }
    })
    .await
    .expect("committed container dispatch did not arrive");
    let running_slot = canaverald::container_output::Slot {
        object,
        generation: dispatch.work.generation(),
        reservation_revision: dispatch.work.permit.reservation_revision.unwrap(),
        replica: 0,
    };
    // Two queued reads differ only in the intended certificate incarnation.
    // The real TLS connection may only claim the matching job.
    {
        use canaverald::container_output::{Read, Tail};
        let stale = NodeActor {
            incarnation: subject.incarnation + 1,
            ..subject.actor()
        };
        let request = Read {
            slot: running_slot,
            prefer_exit: false,
        };
        let mut other = Box::pin(output_relay.read(stale, vec![request]));
        assert!(futures_util::poll!(other.as_mut()).is_pending());
        let old_reservation = canaverald::container_output::Slot {
            reservation_revision: running_slot.reservation_revision + 1,
            ..running_slot
        };
        let (current, fetched) = tokio::join!(
            output_relay.read(subject.actor(), vec![request]),
            member::poll_output(
                &daemon,
                subject,
                vec![running_slot, old_reservation],
                |read| {
                    assert_eq!(read.slot, running_slot);
                    Tail::TailGone
                },
                |expired| assert_eq!(expired, vec![old_reservation]),
            ),
        );
        assert!(fetched.is_ok());
        assert!(matches!(current.unwrap().as_slice(), [Tail::TailGone]));
        assert!(futures_util::poll!(other.as_mut()).is_pending());
    }
    let roster = roster_from_verified_checkpoint(state.verified_checkpoint().unwrap()).unwrap();
    let premature = crate::node_enrolment::first_placement::Claim {
        nonce: Uuid::new_v4(),
        work: dispatch.work,
        launch: container_launch_digest(&dispatch.spec, &dispatch.images),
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
    // Exercise the real worker's no-authority refusal. The disposable queue
    // receives the still-unaccepted offer without going through the member.
    // Its separate journal never launches the permit into the real queue.
    let unaccepted = local.path().join("unaccepted");
    private_file::private_state_dir(&unaccepted).unwrap();
    let rejected_path = unaccepted.join("queue");
    let refused_queue = executor::Queue::open(rejected_path.clone(), subject).unwrap();
    let _ = refused_queue.start(&dispatch).await;
    let rejected_config = setup_worker(&root, &unaccepted, project);
    let rejected_control = Arc::new(executor::FixtureControl::default());
    let refused_worker = {
        let control = rejected_control.clone();
        let daemon = daemon.clone();
        let ca = ca.clone();
        tokio::task::spawn_blocking(move || {
            executor::Worker::run_fixture(daemon, rejected_path, rejected_config, ca, control)
        })
    };
    let finish_rejected = FinishWorker(rejected_control);
    tokio::time::timeout(Duration::from_secs(12), async {
        while !matches!(
            refused_queue.observe(&dispatch).await,
            RemoteResult::Refused { .. }
        ) {
            assert!(
                !refused_worker.is_finished(),
                "unaccepted worker stopped before publishing refusal"
            );
            tokio::time::sleep(Duration::from_millis(75)).await;
        }
    })
    .await
    .expect("unaccepted dispatch did not receive a definitive refusal");
    assert_eq!(owned_tasks(&root).lines().skip(1).count(), 0);
    drop(finish_rejected);
    tokio::time::timeout(Duration::from_secs(8), refused_worker)
        .await
        .unwrap()
        .unwrap()
        .unwrap();

    let mut host_member = placement::Member::open(&daemon, subject).unwrap();
    let queue = executor::Queue::open(queue_path.clone(), subject).unwrap();
    host_member
        .pass(&probe, Some(&queue), &mut |request, probe| {
            contact_placement(&state, &key, request, probe)
        })
        .await
        .unwrap();
    let config = setup_worker(&root, local.path(), project);
    let control = Arc::new(executor::FixtureControl::default());
    let _finish_worker = FinishWorker(control.clone());
    let finished_worker = control.clone();
    let worker = {
        let (daemon, queue_path, config, ca) = (
            daemon.clone(),
            queue_path.clone(),
            config.clone(),
            ca.clone(),
        );
        tokio::task::spawn_blocking(move || {
            executor::Worker::run_fixture(daemon, queue_path, config, ca, finished_worker)
        })
    };
    let client_terminal = std::cell::Cell::new(None);
    let mut exchange = |request, probe| {
        let (state, key, client_terminal) = (&state, &key, &client_terminal);
        async move {
            let reply = contact_placement(state, key, request, probe).await?;
            if let placement::Reply::Reported { progress, .. } = &reply {
                if progress.work.object == client
                    && matches!(
                        progress.result,
                        RemoteResult::Exited { .. }
                            | RemoteResult::Absent
                            | RemoteResult::Refused { .. }
                    )
                {
                    client_terminal.set(Some(*progress));
                }
            }
            Ok(reply)
        }
    };
    let endpoint_page = |object, consumer| placement::Request::ServiceEndpoints {
        nonce: Uuid::new_v4(),
        consumer,
        object,
        after: None,
    };
    eprintln!("Premature authorization refused. Starting the server readiness check.");
    let ready = tokio::time::timeout(Duration::from_secs(45), async {
        loop {
            assert!(
                !worker.is_finished(),
                "host executor stopped during readiness"
            );
            let _ = host_member.pass(&probe, Some(&queue), &mut exchange).await;
            if let Ok(placement::Reply::Endpoints { page, .. }) = contact_placement(
                &state,
                &key,
                endpoint_page(object, dispatch.work),
                probe.clone(),
            )
            .await
            {
                if page
                    .items
                    .iter()
                    .any(|row| row.execution == dispatch.work && row.port == 8080)
                {
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(750)).await;
        }
    })
    .await;
    ready.expect("the server never reported its actual probe into committed readiness");
    // Readiness and the shim's stdout drain progress independently.
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let capture = output_relay
                .read(
                    subject.actor(),
                    vec![canaverald::container_output::Read {
                        slot: running_slot,
                        prefer_exit: false,
                    }],
                )
                .await
                .unwrap();
            if let [canaverald::container_output::Tail::Running { members }] = capture.as_slice() {
                if members
                    .first()
                    .is_some_and(|member| member.stdout.text == "fixture: running output\n")
                {
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(750)).await;
        }
    })
    .await
    .expect("running output did not arrive through the authenticated host");

    let intent = queue.intent(&dispatch).unwrap().unwrap();
    let namespace_pin = local
        .path()
        .join("queue")
        .join(intent.generation.to_string())
        .join("netns");
    assert!(namespace_pin.exists());
    let other_project = Object {
        collection: Collection::Permanent {
            project: ProjectScope {
                project_id: Uuid::new_v4(),
                ..project
            },
            resource_kind: PermanentKind::Service,
        },
        ..object
    };
    assert!(matches!(
        contact_placement(
            &state,
            &key,
            endpoint_page(other_project, dispatch.work),
            probe.clone()
        )
        .await,
        Err(Failure::Api(ErrorCode::PermanentReportAuthority))
    ));
    let mutation = Mutation::CreatePermanent {
        object: client,
        manager: PermanentManager::Direct,
        spec: Box::new(PermanentSpec {
            schema_version: 1,
            name: "http-client".into(),
            workload: PermanentConfig::Service(ServiceSpec {
                architecture: std::env::consts::ARCH.into(),
                replicas: 1,
                containers: vec![ServiceContainer {
                    name: "client".into(),
                    image: ImageRef { id: client_image },
                    resources,
                    ports: Vec::new(),
                    health_check: None,
                    restart_policy: RestartPolicy::Never,
                    volumes: Vec::new(),
                    secrets: Vec::new(),
                    command: Some(vec!["/hello".into()]),
                    args: Some(vec![
                        "steady".into(),
                        format!("svc-{}.cnv", object.id),
                        STEADY_SECONDS.to_string(),
                    ]),
                }],
            }),
        }),
    };
    let result = fixture
        .store
        .propose(Command::V2(CommandV2 {
            actor: fixture.operator,
            at: 0,
            if_match: None,
            operation: Some(Operation {
                id: Uuid::new_v4(),
                fingerprint: Fingerprint::of(&serde_json::to_vec(&mutation).unwrap()),
            }),
            mutation,
        }))
        .await
        .unwrap();
    assert!(
        matches!(result, Outcome::V1(Applied::Resource(_))),
        "{result:?}"
    );

    let mut client_dispatch = None;
    let mut client_generation = None;
    let server_permit = dispatch.work.permit.id;
    let mut server_renewals_at_client_start = 0;
    let mut dns_watch = None;
    // A second watcher resolves the server's own name from the server's
    // namespace through the client's whole life and cleanup. An operation
    // or a fence for the client takes only the client out of project DNS,
    // so the resolver must never go silent for the server.
    let server_dns = local.path().join("server-dns.log");
    let server_watch = DnsWatch::start(
        &root,
        namespace_pin.parent().unwrap(),
        &format!("svc-{}.cnv", object.id),
        "server-dns",
        "watch",
        STEADY_SECONDS + 300,
        Some(&server_dns),
    )
    .expect("the server's namespace and resolver are pinned");
    // Control, its clock and the member loop share this test's one runtime
    // thread. Record when that thread stalls, since every endpoint read and
    // renewal waits on it.
    let stall_watch = tokio::spawn(async {
        loop {
            let before = std::time::Instant::now();
            tokio::time::sleep(Duration::from_millis(250)).await;
            let late = before.elapsed().saturating_sub(Duration::from_millis(250));
            if late > Duration::from_millis(300) {
                tracing::info!(late_ms = late.as_millis() as u64, "fixture runtime stalled");
            }
        }
    });
    tokio::time::timeout(Duration::from_secs(90 + STEADY_SECONDS), async {
        loop {
            // Qualify one client permit. A second attempt would run during
            // the deliberately unready window caused by the first GET.
            if client_dispatch.is_none() {
                planner
                    .step(&fixture.store, true, Some(&imports), None)
                    .await
                    .unwrap();
            }
            // The member loop runs at its production pacing, so the client's
            // sustained lookups see the real report cadence.
            let passed = host_member
                .pass(&probe, Some(&queue), &mut exchange)
                .await
                .is_ok();
            if client_dispatch.is_none() {
                if let Ok(placement::Reply::Dispatch {
                    dispatch: Some(first),
                    next_after,
                    ..
                }) = contact_placement(&state, &key, poll(), probe.clone()).await
                {
                    if first.work.object == client {
                        client_dispatch = Some(first);
                    } else if let Some(after) = next_after {
                        let request = placement::Request::Poll {
                            nonce: Uuid::new_v4(),
                            after: Some(after),
                        };
                        if let Ok(placement::Reply::Dispatch {
                            dispatch: Some(second),
                            ..
                        }) = contact_placement(&state, &key, request, probe.clone()).await
                        {
                            if second.work.object == client {
                                client_dispatch = Some(second);
                            }
                        }
                    }
                }
            }
            if let Some(dispatch) = client_dispatch.as_ref() {
                if client_generation.is_none() {
                    client_generation = queue
                        .intent(dispatch)
                        .unwrap()
                        .map(|intent| intent.generation);
                    server_renewals_at_client_start = control
                        .extended_leases
                        .lock()
                        .unwrap()
                        .get(&server_permit)
                        .copied()
                        .unwrap_or(0);
                }
            }
            if let (None, Some(generation), Some(dispatch)) = (
                dns_watch.as_ref(),
                client_generation,
                client_dispatch.as_ref(),
            ) {
                if queue
                    .fixture_attachment_committed(dispatch.work, generation)
                    .unwrap()
                {
                    dns_watch = Some(
                        DnsWatch::start(
                            &root,
                            &local.path().join("queue").join(generation.to_string()),
                            &format!("svc-{}.cnv", object.id),
                            "client-dns",
                            "watch-attached",
                            STEADY_SECONDS + 30,
                            None,
                        )
                        .expect(
                            "committed client attachment must retain its namespace and resolver",
                        ),
                    );
                }
            }
            if let Some(watch) = &mut dns_watch {
                if let Some(status) = watch.0.try_wait().unwrap() {
                    assert!(
                        status.success(),
                        "first DNS query after attachment failed or exceeded 250 ms: {status}"
                    );
                }
            }
            if let Some(progress) = client_terminal.get() {
                assert_eq!(
                    Some(progress.work),
                    client_dispatch.as_ref().map(|dispatch| dispatch.work),
                    "terminal report belongs to an unexpected client permit"
                );
                match progress.result {
                    RemoteResult::Exited {
                        container: 0,
                        exit_status: 0,
                    } => break,
                    RemoteResult::Absent => {
                        panic!("attached HTTP client disappeared without a committed exit code")
                    }
                    RemoteResult::Exited { exit_status: 6, .. } => {
                        panic!("attached HTTP client never got a usable DNS answer")
                    }
                    RemoteResult::Exited { exit_status: 7, .. } => {
                        panic!("attached HTTP client resolved DNS but could not connect")
                    }
                    RemoteResult::Exited { exit_status: 8, .. } => {
                        panic!("attached HTTP client connected but never verified the response")
                    }
                    RemoteResult::Exited { exit_status: 9, .. } => panic!(
                        "project DNS answered the ready server's name without its \
                         address during the client's {STEADY_SECONDS} s of lookups"
                    ),
                    RemoteResult::Exited {
                        exit_status: 10, ..
                    } => {
                        panic!("project DNS changed the ready server's address mid-run")
                    }
                    RemoteResult::Exited {
                        exit_status: 11, ..
                    } => panic!(
                        "project DNS did not reply within 1 s during the client's \
                         {STEADY_SECONDS} s of lookups"
                    ),
                    other => panic!("attached HTTP client outcome {other:?}"),
                }
            }
            tokio::time::sleep(host_member.next_pause(passed)).await;
        }
    })
    .await
    .expect("second attached workload did not commit an exit after verifying HTTP 200");
    let client_ended = std::time::SystemTime::now();
    assert!(
        dns_watch.is_some(),
        "no DNS observation after the client attachment committed"
    );
    drop(dns_watch);
    stall_watch.abort();
    println!("attached client received HTTP 200 and verified hello-canaveral");
    let progress = client_terminal.get().unwrap();
    {
        let renewals = control.extended_leases.lock().unwrap();
        assert!(
            renewals.get(&server_permit).copied().unwrap_or(0) > server_renewals_at_client_start,
            "server lease did not extend while the same host ran the client"
        );
        assert!(
            renewals.get(&progress.work.permit.id).copied().unwrap_or(0) >= 2,
            "client lease did not extend independently of the server: {renewals:?}"
        );
    }
    let View::PermanentExecution(client_view) = fixture
        .store
        .read(Query {
            actor: Actor::Node(controller),
            at: 0,
            kind: QueryKind::PermanentExecution {
                object: client,
                replica: 0,
            },
        })
        .await
        .unwrap()
        .unwrap()
        .value
    else {
        panic!("expected client execution after its committed exit");
    };
    assert!(!client_view
        .resource
        .conditions
        .iter()
        .any(|entry| PermanentHold::is_start_reason(&entry.reason)));
    let queue_path = local.path().join("queue");
    let permit = progress.work.permit.id;
    tokio::time::timeout(DEADLINE, async {
        while ["intent", "execution", "receipt", "terminal-ack"]
            .iter()
            .any(|suffix| queue_path.join(format!("{permit}-{suffix}.json")).exists())
        {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("committed terminal report did not prune the client execution");
    if let Some(generation) = client_generation {
        assert!(!queue_path.join(generation.to_string()).exists());
    }
    let pruned = std::time::SystemTime::now();
    // Leave room for the first completed lookup sent past the window's end.
    tokio::time::sleep(POST_PRUNE_DNS_WINDOW + DNS_WATCH_MAX_GAP).await;
    drop(server_watch);
    check_server_dns(
        &std::fs::read_to_string(&server_dns).unwrap(),
        client_ended,
        pruned,
    );
    println!("project DNS answered the server throughout the client's life and cleanup");
    tokio::time::timeout(Duration::from_secs(45), async {
        let mut withdrew = false;
        loop {
            let _ = host_member.pass(&probe, Some(&queue), &mut exchange).await;
            assert!(
                namespace_pin.exists(),
                "health failure stopped or replaced the server"
            );
            if let Ok(placement::Reply::Endpoints { page, .. }) = contact_placement(
                &state,
                &key,
                endpoint_page(object, dispatch.work),
                probe.clone(),
            )
            .await
            {
                if page.items.is_empty() {
                    withdrew = true;
                } else if withdrew && page.items.iter().any(|row| row.execution == dispatch.work) {
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(750)).await;
        }
    })
    .await
    .expect("failed probes did not withdraw and restore the same committed endpoint");
    use std::sync::atomic::Ordering;
    let initial_cutoff = control.first_cutoff_ms.load(Ordering::Acquire);
    assert!(initial_cutoff > 0);
    tokio::time::timeout(Duration::from_secs(100), async {
        while queue.sample().unwrap().1 .0 / 1_000_000 <= initial_cutoff {
            let _ = host_member.pass(&probe, Some(&queue), &mut exchange).await;
            assert!(namespace_pin.exists(), "server lost its project attachment");
            tokio::time::sleep(Duration::from_millis(750)).await;
        }
    })
    .await
    .expect("boot clock did not pass the first installed attachment cutoff");
    let now = queue.sample().unwrap().1;
    let observed = queue.observe(&dispatch).await;
    println!(
        "server observe past first attachment cutoff: now_ns={} first_cutoff_ms={initial_cutoff} result={observed:?}",
        now.0
    );
    assert!(
        matches!(observed, RemoteResult::Started | RemoteResult::Probe { .. }),
        "expected the same server to be running past its first attachment cutoff"
    );
    println!("server remained attached beyond its first certified horizon");

    let cgroup = server_cgroup(&root);
    let populated = || {
        std::fs::read_to_string(cgroup.join("cgroup.events"))
            .unwrap()
            .lines()
            .any(|line| line == "populated 1")
    };
    let renewals = || control.extended_leases.lock().unwrap()[&server_permit];
    let before_restart = renewals();
    drop(stop);
    server.await.unwrap();
    assert!(
        populated(),
        "stopping the control listener killed the workload"
    );
    let (stop, server) = serve(TcpListener::bind(endpoint).await.unwrap()).await;
    let reopened = MemberState::read(&daemon)
        .unwrap()
        .unwrap()
        .local_identity()
        .unwrap();
    assert_eq!(reopened.0, subject);
    assert_eq!(public_key(&reopened.1), public_key(&key));
    tokio::time::timeout(Duration::from_secs(30), async {
        while renewals() == before_restart {
            assert!(
                populated(),
                "the original cgroup emptied during control restart"
            );
            let _ = host_member.pass(&probe, Some(&queue), &mut exchange).await;
            tokio::time::sleep(Duration::from_millis(150)).await;
        }
    })
    .await
    .expect("running container did not renew after the control listener restarted");
    assert!(populated());

    // Qualify live deletion separately so the first server can still prove
    // watchdog containment after control is disconnected.
    let deleting_object = Object {
        id: Uuid::new_v4(),
        ..object
    };
    let mut spec = dispatch.spec.clone();
    spec.name = "delete-while-running".into();
    let create = Mutation::CreatePermanent {
        object: deleting_object,
        manager: PermanentManager::Direct,
        spec: Box::new(spec),
    };
    let mutate = |mutation, if_match| {
        let operation = Some(Operation {
            id: Uuid::new_v4(),
            fingerprint: Fingerprint::of(&serde_json::to_vec(&mutation).unwrap()),
        });
        fixture.store.propose(Command::V2(CommandV2 {
            actor: fixture.operator,
            at: 0,
            if_match,
            operation,
            mutation,
        }))
    };
    let read_delete_target = || {
        fixture.store.read(Query {
            actor: fixture.operator,
            at: 0,
            kind: QueryKind::Get(Subject::Object(deleting_object)),
        })
    };
    let created = mutate(create, None).await.unwrap();
    assert!(
        matches!(created, Outcome::V1(Applied::Resource(_))),
        "{created:?}"
    );
    let version = tokio::time::timeout(Duration::from_secs(45), async {
        loop {
            let passed = host_member
                .pass(&probe, Some(&queue), &mut exchange)
                .await
                .is_ok();
            planner
                .step(&fixture.store, true, Some(&imports), None)
                .await
                .unwrap();
            let View::Resource(Resource::Permanent(value)) =
                read_delete_target().await.unwrap().unwrap().value
            else {
                panic!("expected deletion target");
            };
            let ready_and_renewed = value.observed.iter().any(|row| {
                row.state == ReplicaState::Ready
                    && control
                        .extended_leases
                        .lock()
                        .unwrap()
                        .contains_key(&row.permit_id)
            });
            if ready_and_renewed {
                break value.version;
            }
            tokio::time::sleep(host_member.next_pause(passed)).await;
        }
    })
    .await
    .expect("deletion target did not become ready with a renewed lease");
    let delete_started = std::time::Instant::now();
    // Allow several floor-read and member passes plus cleanup, but require
    // removal far sooner than a newly issued 90-second lease could expire.
    tokio::time::timeout(Duration::from_secs(25), async {
        let deleting = mutate(
            Mutation::DeletePermanent {
                object: deleting_object,
            },
            Some(version),
        )
        .await
        .unwrap();
        assert!(
            matches!(deleting, Outcome::V1(Applied::Resource(_))),
            "{deleting:?}"
        );
        loop {
            let passed = host_member
                .pass(&probe, Some(&queue), &mut exchange)
                .await
                .is_ok();
            planner
                .step(&fixture.store, true, Some(&imports), None)
                .await
                .unwrap();
            match read_delete_target().await.unwrap() {
                Err(ErrorCode::NotFound) => break,
                Ok(_) => {}
                Err(error) => panic!("read of deleting service failed: {error:?}"),
            }
            tokio::time::sleep(host_member.next_pause(passed)).await;
        }
    })
    .await
    .expect("deleting a running service did not finish in 25 seconds with reachable control");
    println!("removed running service in {:?}", delete_started.elapsed());
    assert!(
        namespace_pin.exists(),
        "deletion stopped the unrelated server"
    );

    // Qualify a natural nonzero exit and the separate node-local output read.
    {
        use crate::node_enrolment::output::confirmed_natural_exit_slot;
        use canaverald::container_output::{Read, Tail};
        let failed_object = Object {
            id: Uuid::new_v4(),
            ..object
        };
        let mut spec = dispatch.spec.clone();
        spec.name = "stderr-exit".into();
        let PermanentConfig::Service(service) = &mut spec.workload else {
            panic!("expected server spec");
        };
        service.containers[0].command = Some(vec!["/hello".into()]);
        service.containers[0].args = Some(vec!["fail-with-output".into()]);
        service.containers[0].health_check = None;
        // Last-exit output belongs to the reserved slot. Never releases it
        // during cleanup, while OnFailure keeps it through restart backoff.
        service.containers[0].restart_policy = RestartPolicy::OnFailure;
        let created = mutate(
            Mutation::CreatePermanent {
                object: failed_object,
                manager: PermanentManager::Direct,
                spec: Box::new(spec),
            },
            None,
        )
        .await
        .unwrap();
        assert!(matches!(created, Outcome::V1(Applied::Resource(_))));
        let committed = std::cell::Cell::new(None);
        let mut exit_exchange = |request, probe| {
            let (state, key, committed) = (&state, &key, &committed);
            async move {
                let reply = contact_placement(state, key, request, probe).await?;
                if let placement::Reply::Reported { progress, .. } = &reply {
                    if progress.work.object == failed_object
                        && matches!(
                            progress.result,
                            RemoteResult::Exited { .. }
                                | RemoteResult::Absent
                                | RemoteResult::Refused { .. }
                        )
                    {
                        committed.set(Some(*progress));
                    }
                }
                Ok(reply)
            }
        };
        let slot = tokio::time::timeout(Duration::from_secs(60), async {
            loop {
                planner
                    .step(&fixture.store, true, Some(&imports), None)
                    .await
                    .unwrap();
                let passed = host_member
                    .pass(&probe, Some(&queue), &mut exit_exchange)
                    .await
                    .is_ok();
                if let Some(progress) = committed.get() {
                    let work = progress.work;
                    assert_eq!(work.node(), subject.actor());
                    assert_eq!(work.replica, 0);
                    assert_eq!(
                        progress.result,
                        RemoteResult::Exited {
                            container: 0,
                            exit_status: 42
                        }
                    );
                    let view = fixture
                        .store
                        .read(Query {
                            actor: Actor::Node(controller),
                            at: 0,
                            kind: QueryKind::PermanentExecution {
                                object: failed_object,
                                replica: work.replica,
                            },
                        })
                        .await
                        .unwrap()
                        .unwrap();
                    let View::PermanentExecution(execution) = view.value else {
                        panic!("expected failure execution");
                    };
                    // The exit code is in the accepted reply. Reconciliation
                    // projects the corresponding cleaned execution as absent.
                    if let Some(slot) =
                        confirmed_natural_exit_slot(work, &execution.resource.observed)
                            .filter(|_| execution.permit.is_none())
                    {
                        assert!(
                            execution.restart_blocked && execution.restart_reserved,
                            "restart backoff must retain the failed replica's slot"
                        );
                        assert_eq!(
                            execution.reservation,
                            Some(PermanentReservation {
                                object: work.object,
                                replica: work.replica,
                                generation: work.generation(),
                                node: work.node(),
                            })
                        );
                        assert_eq!(
                            execution.reservation_revision,
                            work.permit.reservation_revision
                        );
                        assert!(!serde_json::to_string(&execution.resource)
                            .unwrap()
                            .contains("fixture: known container stderr"));
                        break slot;
                    }
                }
                tokio::time::sleep(host_member.next_pause(passed)).await;
            }
        })
        .await
        .unwrap_or_else(|_| {
            panic!(
                "fixture did not reconcile the confirmed failure exit; last terminal reply: {:?}",
                committed.get()
            )
        });
        let mut tails = output_relay
            .read(
                subject.actor(),
                vec![Read {
                    slot,
                    prefer_exit: true,
                }],
            )
            .await
            .expect("host did not answer the output read");
        let Some(Tail::Exited { members }) = tails.pop() else {
            panic!("expected a retained exit tail");
        };
        assert_eq!(members.len(), 1);
        assert!(members[0].stdout.text.is_empty());
        assert_eq!(members[0].stderr.text, "fixture: known container stderr\n");
    }

    let cgroup = server_cgroup(&root);
    control.park.store(true, Ordering::Release);
    tokio::time::timeout(Duration::from_secs(8), async {
        while !control.parked.load(Ordering::Acquire) {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("server worker did not park");
    assert!(populated(), "workload was absent before control loss");
    let cut: serde_json::Value = load(&queue_path.join(format!("{server_permit}-execution.json")))
        .unwrap()
        .unwrap();
    let due = cut["armed_deadline"]["due"].as_u64().unwrap();
    let (boot, observed) = queue.sample().unwrap();
    assert_eq!(cut["armed_deadline"]["boot"], serde_json::json!(boot));
    assert!(observed.0 < due, "the running workload had no live lease");
    drop(stop);
    server.await.unwrap();
    clock_worker.abort();
    tokio::time::timeout(Duration::from_secs(100), async {
        loop {
            let events = std::fs::read_to_string(cgroup.join("cgroup.events")).unwrap();
            assert!(
                queue.sample().unwrap().1 .0 <= due + 3_000_000_000,
                "watchdog did not complete containment by the lease deadline plus observation margin"
            );
            if events.lines().any(|line| line == "frozen 1")
                && events.lines().any(|line| line == "populated 0")
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("watchdog never finished containment while the worker was idle");
    assert!(
        namespace_pin.exists(),
        "cleanup ran before independent containment was observed"
    );
    println!("watchdog froze and emptied the live cgroup with the executor parked");
    control.stop.store(true, Ordering::Release);
    control.park.store(false, Ordering::Release);
    tokio::time::timeout(Duration::from_secs(15), worker)
        .await
        .expect("host did not contain workload after control stopped")
        .unwrap()
        .unwrap();
    // Stop, destroy, detach and namespace removal were each proven.
    assert_eq!(queue.observe(&dispatch).await, RemoteResult::Absent);
    assert!(!namespace_pin.exists());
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
    let links = std::process::Command::new("ip")
        .args(["-j", "link", "show", "type", "veth"])
        .output()
        .unwrap();
    assert!(links.status.success());
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&links.stdout).unwrap(),
        serde_json::json!([])
    );
    let rules = std::process::Command::new("nft")
        .args(["list", "ruleset"])
        .output()
        .unwrap();
    assert!(rules.status.success());
    let rules = String::from_utf8(rules.stdout).unwrap();
    assert!(
        !rules.contains("iifname @live") && !rules.contains("oifname @live"),
        "workload rules survived detach"
    );
    tokio::task::spawn_blocking(move || {
        assert_restart_contains_before_opening_containerd(&root, &daemon, &queue_path, &config, ca);
    })
    .await
    .unwrap();
    println!("enrolled dedicated host verified authority, pulled, attached, started, fenced and detached");
}
