#[cfg(target_os = "linux")]
#[path = "support/native_registry.rs"]
mod native_registry;
#[cfg(target_os = "linux")]
#[path = "support/registry.rs"]
mod registry_fixture;

#[cfg(target_os = "linux")]
mod linux {
    use canaveral_container::registry::RegistryProject;
    use canaveral_container::*;
    use std::collections::BTreeMap;
    use std::env;
    use std::fs::File;
    use std::io::{Read, Seek, SeekFrom};
    use std::num::NonZeroU64;
    use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::time::{Duration, Instant};
    use uuid::Uuid;

    const CASE: &str = "pinned_containerd_replica_lifecycle";
    const REGISTRY_CASE: &str = "https_registry_pull_and_replica_start";
    const NETWORK_CASE: &str = "containerd_joins_pinned_project_network";
    const DEADLINE_CASE: &str = "containerd_cgroup_watchdog_stops_without_engine_call";
    const FIXTURE: &str = "CNV_CONTAINER_FIXTURE";
    const IMAGE: &str =
        "registry-1.docker.io/library/busybox@sha256:f6a95d611e0a8780fabdb2aec43e31275b2720dfefa3e41b16835bfc42454478";
    const NAMESPACE: &str = "org-00000000000000000000000000000001";

    fn require_started(root: &Path, outcome: Result<Outcome, Error>) {
        if !matches!(outcome, Ok(Outcome::Applied(Effect::Start))) {
            if let Ok(mut log) = File::open(root.join("runc.stderr")) {
                let mut tail = Vec::new();
                if log.metadata().is_ok_and(|info| {
                    log.seek(SeekFrom::Start(info.len().saturating_sub(4096)))
                        .is_ok()
                }) && log.take(4096).read_to_end(&mut tail).is_ok()
                {
                    if let Some(line) = String::from_utf8_lossy(&tail).lines().rev().find(|line| {
                        !line.trim().is_empty()
                            && *line != "fixture rejected runc create before execution"
                    }) {
                        eprintln!("native start failed, runc/workload stderr: {line}");
                    }
                }
            }
        }
        assert_eq!(outcome.unwrap(), Outcome::Applied(Effect::Start));
    }

    fn boottime_ns() -> u64 {
        let value = rustix::time::clock_gettime(rustix::time::ClockId::Boottime);
        u64::try_from(value.tv_sec).unwrap() * 1_000_000_000 + u64::try_from(value.tv_nsec).unwrap()
    }

    struct PinnedNamespace(PathBuf);

    impl PinnedNamespace {
        fn create(path: PathBuf) -> Self {
            File::create(&path).unwrap();
            assert!(Command::new("unshare")
                .args([
                    "--net",
                    "--",
                    "sh",
                    "-ec",
                    "exec mount --bind /proc/self/ns/net \"$1\"",
                    "fixture",
                ])
                .arg(&path)
                .status()
                .unwrap()
                .success());
            Self(path)
        }
    }

    impl Drop for PinnedNamespace {
        fn drop(&mut self) {
            let result = Command::new("umount").arg(&self.0).status();
            if !std::thread::panicking() {
                assert!(result.unwrap().success());
            }
        }
    }

    fn ctr(root: &Path, args: &[&str]) -> String {
        let listing = Command::new(root.join("bin/ctr"))
            .env_clear()
            .arg("--address")
            .arg(root.join("run/containerd.sock"))
            .args(["--namespace", NAMESPACE, "--timeout", "8s"])
            .args(args)
            .output()
            .unwrap();
        assert!(
            listing.status.success(),
            "native fixture inventory command failed: {args:?}"
        );
        String::from_utf8(listing.stdout).unwrap()
    }

    fn inject_probes(root: &Path, count: usize) {
        let inventory = ctr(root, &["containers", "list", "--quiet"]);
        let members: Vec<_> = inventory
            .lines()
            .filter(|row| row.starts_with("cnv-"))
            .collect();
        assert_eq!(members.len(), count);
        let snapshots = root.join("root/io.containerd.snapshotter.v1.overlayfs/snapshots");
        for member in members {
            let mount = ctr(root, &["snapshots", "mounts", "--", "/unused", member]);
            let upper = mount
                .split(|ch: char| ch == ',' || ch.is_ascii_whitespace())
                .find_map(|field| field.strip_prefix("upperdir="))
                .expect("fixture overlay upperdir");
            let upper = Path::new(upper).canonicalize().unwrap();
            assert!(upper.starts_with(&snapshots) && upper.ends_with("fs"));
            std::fs::copy(root.join("isolation"), upper.join("isolation")).unwrap();
        }
    }

    fn check_isolation(root: &Path, parent: &Path) {
        let listing = ctr(root, &["tasks", "list"]);
        let mut count = 0;
        for row in listing
            .lines()
            .skip(1)
            .filter(|line| !line.trim().is_empty())
        {
            let fields: Vec<_> = row.split_whitespace().collect();
            let [id, pid, "RUNNING"] = fields.as_slice() else {
                panic!("unexpected task inventory row")
            };
            let pid = pid.parse::<u32>().unwrap();
            let task = PathBuf::from(format!("/proc/{pid}"));
            let status = std::fs::read_to_string(task.join("status")).unwrap();
            for pair in [
                ("Uid:", "65534	65534	65534	65534"),
                ("CapEff:", "0000000000000000"),
                ("CapPrm:", "0000000000000000"),
                ("CapBnd:", "0000000000000000"),
                ("NoNewPrivs:", "1"),
                ("Seccomp:", "2"),
            ] {
                assert!(
                    status.lines().any(|line| line
                        .strip_prefix(pair.0)
                        .is_some_and(|value| value.trim() == pair.1)),
                    "runc did not enforce {}",
                    pair.0
                );
            }
            assert_eq!(
                std::fs::read_to_string(task.join("oom_score_adj"))
                    .unwrap()
                    .trim(),
                "1000"
            );
            for kind in ["pid", "net", "ipc", "uts", "mnt", "cgroup"] {
                assert_ne!(
                    std::fs::read_link(task.join("ns").join(kind)).unwrap(),
                    std::fs::read_link(PathBuf::from("/proc/self/ns").join(kind)).unwrap(),
                    "task reused the host {kind} namespace"
                );
            }
            let membership = std::fs::read_to_string(task.join("cgroup")).unwrap();
            let cgroup = PathBuf::from(format!(
                "/sys/fs/cgroup{}",
                membership.trim().strip_prefix("0::").unwrap()
            ));
            assert!(cgroup.starts_with(parent) && cgroup.ends_with(id));
            assert_ne!(cgroup.parent(), Some(parent), "replica level missing");
            for (file, expected) in [
                ("cpu.max", "50000 100000"),
                ("memory.max", "33554432"),
                ("memory.swap.max", "0"),
                ("pids.max", "32"),
            ] {
                assert_eq!(
                    std::fs::read_to_string(cgroup.join(file)).unwrap().trim(),
                    expected
                );
            }
            let mounts = std::fs::read_to_string(task.join("mountinfo")).unwrap();
            for path in [
                "/",
                "/proc/asound",
                "/proc/bus",
                "/proc/fs",
                "/proc/irq",
                "/proc/sys",
                "/proc/sysrq-trigger",
            ] {
                if task
                    .join("root")
                    .join(path.trim_start_matches('/'))
                    .exists()
                {
                    assert!(
                        mounts.lines().any(|record| {
                            let record: Vec<_> = record.split_whitespace().collect();
                            record[4] == path && record[5].split(',').any(|value| value == "ro")
                        }),
                        "missing read-only mount {path}"
                    );
                }
            }
            let guest_root = task.join("root");
            let null = std::fs::metadata(guest_root.join("dev/null")).unwrap();
            for path in [
                "proc/acpi",
                "proc/kcore",
                "proc/keys",
                "proc/latency_stats",
                "proc/timer_list",
                "proc/scsi",
                "proc/sched_debug",
                "proc/timer_stats",
                "proc/interrupts",
                "proc/uptime",
                "sys/firmware",
            ] {
                if let Ok(masked) = std::fs::metadata(guest_root.join(path)) {
                    assert!(
                        masked.is_dir()
                            && mounts.lines().any(|record| {
                                let record: Vec<_> = record.split_whitespace().collect();
                                record[4].strip_prefix('/') == Some(path)
                                    && record[5].split(',').any(|value| value == "ro")
                            })
                            || masked.file_type().is_char_device() && masked.rdev() == null.rdev(),
                        "unmasked {path}"
                    );
                }
            }
            count += 1;
        }
        assert_eq!(count, 2);
        for (file, value) in [
            ("cpu.max", "100000 100000"),
            ("memory.max", "268435456"),
            ("memory.swap.max", "0"),
            ("pids.max", "128"),
        ] {
            assert_eq!(
                std::fs::read_to_string(parent.join(file)).unwrap().trim(),
                value
            );
        }
        println!("native read-back: aggregate and per-member cgroups, swap, capability sets, OOM score and read-only mounts");
    }

    pub fn run() {
        let arguments: Vec<_> = env::args().skip(1).collect();
        if arguments.iter().any(|arg| arg == "--list") {
            println!("{CASE}: test");
            println!("{REGISTRY_CASE}: test");
            println!("{NETWORK_CASE}: test");
            println!("{DEADLINE_CASE}: test");
            return;
        }
        if let [option, reference] = arguments.as_slice() {
            if option == "--scan-image" {
                crate::native_registry::check(reference);
                return;
            }
        }
        let Some(root) = env::var_os(FIXTURE).filter(|path| !path.is_empty()) else {
            eprintln!("native containerd fixture requires {FIXTURE}");
            std::process::exit(2);
        };
        let root = PathBuf::from(root);
        let registry_only = arguments.iter().any(|arg| arg == "--registry-only");
        if !arguments.iter().any(|arg| arg == "--privileged") {
            for registry in [true, false] {
                let mut child = Command::new("sudo");
                child
                    .args(["-n", "env"])
                    .arg(format!("{FIXTURE}={}", root.display()));
                if registry {
                    child.arg(format!(
                        "SSL_CERT_FILE={}",
                        root.join("registry-ca.pem").display()
                    ));
                }
                child.arg(env::current_exe().unwrap()).arg("--privileged");
                if registry {
                    child.arg("--registry-only");
                }
                assert!(
                    child.status().unwrap().success(),
                    "native containerd acceptance failed"
                );
            }
            return;
        }
        let tool = |name| {
            let binary = root.join("bin").join(name);
            let digest = std::fs::read_to_string(root.join(format!("{name}.sha256"))).unwrap();
            VerifiedTool::new(binary, digest.trim().into()).unwrap()
        };
        let id = |value| Id::try_from(Uuid::from_u128(value)).unwrap();
        let n = |value| NonZeroU64::new(value).unwrap();
        let floors =
            AuthorityFloors::new(None, BTreeMap::new(), Default::default(), BTreeMap::new());
        let cgroup = PathBuf::from(std::fs::read_to_string(root.join("cgroup")).unwrap().trim());
        let open_at = |journal: &Path| {
            Containerd::open(
                journal,
                ContainerdConfig {
                    organisation: id(1),
                    supervisor_key: None,
                    cgroups: CgroupBudget {
                        parent: cgroup.clone(),
                        limits: Limits {
                            cpu_millis: 1000,
                            memory_bytes: 256 << 20,
                            processes: 128,
                        },
                    },
                    image_disk: ImageDiskBudget {
                        root: root.join("root"),
                        max_cache_bytes: 256 << 20,
                        max_image_bytes: 32 << 20,
                    },
                    socket: root.join("run/containerd.sock"),
                    version: std::fs::read_to_string(root.join("version"))
                        .unwrap()
                        .trim()
                        .into(),
                    ctr: tool("ctr"),
                    shim: tool("containerd-shim-runc-v2"),
                    runc: tool("runc"),
                },
                &floors,
            )
            .unwrap()
        };
        let open = || open_at(&root.join("journal"));
        let request = |operation, generation| Request {
            operation: n(operation),
            execution: Execution {
                organisation: id(1),
                workload: id(2),
                generation: n(generation),
                slot: 0,
                node_incarnation: n(1),
                permit: id(u128::from(generation) + 2),
            },
        };
        let project = RegistryProject {
            organisation: id(1),
            project: id(8),
        };
        if registry_only {
            crate::native_registry::refuses_ambiguous_tar(&root, project);
            assert!(ctr(&root, &["images", "list", "--quiet"]).is_empty());
            assert!(ctr(&root, &["containers", "list", "--quiet"]).is_empty());
            let pulled = crate::native_registry::loopback(&root, project);
            let image = pulled.image_digest().clone();
            let request = |operation| {
                let mut request = request(operation, 1);
                request.execution.workload = id(7);
                request
            };
            let spec = ReplicaSpec {
                containers: vec![ContainerSpec {
                    name: "hello".to_owned().try_into().unwrap(),
                    image: image.clone(),
                    command: vec!["/hello".into()],
                    environment: BTreeMap::new(),
                    limits: Limits {
                        cpu_millis: 500,
                        memory_bytes: 32 << 20,
                        processes: 32,
                    },
                    ports: Vec::new(),
                    volumes: Vec::new(),
                    secrets: Vec::new(),
                }],
            };
            let mut runtime = open();
            assert_eq!(
                runtime
                    .create(request(1100), spec.clone(), &floors)
                    .unwrap(),
                Outcome::Refused(Refusal::ImageNotPrepared)
            );
            assert_eq!(
                runtime
                    .create_with_registry_images(
                        project,
                        request(1100),
                        spec,
                        vec![pulled],
                        &floors
                    )
                    .unwrap(),
                Outcome::Applied(Effect::Create)
            );
            require_started(&root, runtime.start(request(1101), &floors));
            let Outcome::Observed(probe) = runtime
                .observe(request(1102), Readiness::Unknown, &floors)
                .unwrap()
            else {
                panic!("registry replica observation refused");
            };
            assert_eq!(probe.replica, Lifecycle::Running);
            assert_eq!(
                runtime.stop(request(1103), &floors).unwrap(),
                Outcome::Applied(Effect::Stop)
            );
            assert_eq!(
                runtime.destroy(request(1104), &floors).unwrap(),
                Outcome::Applied(Effect::Destroy)
            );
            assert_eq!(
                runtime
                    .prune_cached_image(request(1105), image, &floors)
                    .unwrap(),
                Outcome::CachePruned
            );
            println!("loopback HTTPS registry image imported and ran in containerd");
            return;
        }
        let pulled = crate::native_registry::external(&root, project, IMAGE);
        let image = pulled.image_digest().clone();
        let member = |name: &str| {
            ContainerSpec {
            name: name.to_owned().try_into().unwrap(),
            image: image.clone(),
            command: ["/bin/sh", "-ec",
                "mkdir /tmp/ordinary; echo ready >/tmp/ordinary/file; rm /tmp/ordinary/file; rmdir /tmp/ordinary; exec /bin/sleep 120"]
                .into_iter().map(str::to_owned).collect(),
            environment: BTreeMap::new(),
            limits: Limits { cpu_millis: 500, memory_bytes: 32 << 20, processes: 32 },
            ports: Vec::new(), volumes: Vec::new(), secrets: Vec::new(),
        }
        };
        let mut runtime = open();
        assert_eq!(
            runtime
                .create_with_registry_images(
                    project,
                    request(1, 1),
                    ReplicaSpec {
                        containers: vec![member("web"), member("sidecar")],
                    },
                    vec![pulled],
                    &floors
                )
                .unwrap(),
            Outcome::Applied(Effect::Create)
        );
        let ids = ctr(&root, &["containers", "list", "--quiet"]);
        assert_eq!(ids.lines().count(), 2);
        for id in ids.lines() {
            let info = ctr(&root, &["snapshots", "info", id]);
            let snapshot: serde_json::Value = serde_json::from_str(&info).unwrap();
            assert_eq!(snapshot["Labels"]["containerd.io/gc.root"], "canaveral");
        }
        std::fs::write(root.join("fail-runc-create"), b"1\n").unwrap();
        assert_eq!(
            runtime.start(request(2, 1), &floors).unwrap(),
            Outcome::Failed(Effect::Start)
        );
        assert!(ctr(&root, &["tasks", "list", "--quiet"]).trim().is_empty());
        drop(runtime);
        let mut runtime = open();
        assert_eq!(
            runtime.start(request(2, 1), &floors).unwrap(),
            Outcome::Failed(Effect::Start)
        );
        println!("native recovery: staged sibling removed after runc rejected create");
        require_started(&root, runtime.start(request(3, 1), &floors));
        drop(runtime);
        let mut runtime = open();
        let Outcome::Observed(running) = runtime
            .observe(request(4, 1), Readiness::Ready, &floors)
            .unwrap()
        else {
            panic!("running observation refused")
        };
        assert_eq!(running.replica, Lifecycle::Running, "{running:?}");
        assert_eq!(running.members.len(), 2);
        assert!(running
            .members
            .iter()
            .all(|member| member.lifecycle == Lifecycle::Running));
        check_isolation(&root, &cgroup);
        let cache = member("web").image;
        assert_eq!(
            runtime
                .prune_cached_image(request(5, 1), cache.clone(), &floors)
                .unwrap(),
            Outcome::Refused(Refusal::WrongPhase)
        );
        assert_eq!(
            runtime.stop(request(6, 1), &floors).unwrap(),
            Outcome::Applied(Effect::Stop)
        );
        let Outcome::Observed(stopped) = runtime
            .observe(request(7, 1), Readiness::Unknown, &floors)
            .unwrap()
        else {
            panic!("stop evidence refused")
        };
        assert!(
            matches!(stopped.replica, Lifecycle::Absent { sequence: 1.. }),
            "{stopped:?}"
        );
        assert_eq!(
            runtime.destroy(request(8, 1), &floors).unwrap(),
            Outcome::Applied(Effect::Destroy)
        );
        let Outcome::Observed(destroyed) = runtime
            .observe(request(9, 1), Readiness::Unknown, &floors)
            .unwrap()
        else {
            panic!("destroy evidence refused")
        };
        assert!(
            matches!(destroyed.replica, Lifecycle::Absent { sequence: 1.. }),
            "{destroyed:?}"
        );
        assert!(destroyed.foreign.is_empty());

        let pulled = crate::native_registry::external(&root, project, IMAGE);
        let mut probe = member("probe");
        probe.command = [
            "/bin/sh",
            "-ec",
            "printf '%s\\n' stdout; printf '%s\\n' stderr >&2; exec /isolation",
        ]
        .map(str::to_owned)
        .to_vec();
        probe.limits.memory_bytes = 96 << 20;
        assert_eq!(
            runtime
                .create_with_registry_images(
                    project,
                    request(10, 2),
                    ReplicaSpec {
                        containers: vec![probe]
                    },
                    vec![pulled],
                    &floors
                )
                .unwrap(),
            Outcome::Applied(Effect::Create)
        );
        inject_probes(&root, 1);
        require_started(&root, runtime.start(request(11, 2), &floors));
        let deadline = Instant::now() + Duration::from_secs(30);
        for operation in 12..1000 {
            let Outcome::Observed(probe) = runtime
                .observe(request(operation, 2), Readiness::Unknown, &floors)
                .unwrap()
            else {
                panic!("probe observation refused")
            };
            if let Lifecycle::Exited { status, .. } = probe.replica {
                assert_eq!(status, 0, "native isolation probe failed, stage {status}");
                #[cfg(target_arch = "x86_64")]
                println!("native in-task x86-64 fork, creat and open syscalls confirmed");
                println!("native shell writes to stdout and stderr under set -e");
                println!("native libc positional writes and sendfile response bytes confirmed");
                println!("native preadv2, pwritev2 and clone3 syscalls return ENOSYS");
                for name in [
                    "unshare",
                    "mount",
                    "socket(AF_VSOCK)",
                    "rootfs write",
                    "/proc/kcore read",
                    "mknod",
                    "PID limit",
                    "tmpfs limit",
                    "unprivileged socket(AF_NETLINK, NETLINK_ROUTE)",
                    "/proc/uptime mask",
                ] {
                    println!("native in-task denial confirmed: {name}");
                }
                break;
            }
            assert!(
                operation < 999 && Instant::now() < deadline,
                "probe failed to exit before its deadline"
            );
            std::thread::sleep(Duration::from_millis(25));
        }
        assert_eq!(
            runtime.stop(request(1000, 2), &floors).unwrap(),
            Outcome::Applied(Effect::Stop)
        );
        assert_eq!(
            runtime.destroy(request(1001, 2), &floors).unwrap(),
            Outcome::Applied(Effect::Destroy)
        );
        assert_eq!(
            runtime
                .prune_cached_image(request(1002, 2), cache, &floors)
                .unwrap(),
            Outcome::CachePruned
        );
        assert!(ctr(&root, &["images", "list", "--quiet"]).trim().is_empty());

        let network_dir = tempfile::tempdir_in(&root).unwrap();
        std::fs::set_permissions(network_dir.path(), std::fs::Permissions::from_mode(0o700))
            .unwrap();
        let namespace = PinnedNamespace::create(network_dir.path().join("namespace"));
        let resolver = network_dir.path().join("resolv.conf");
        let contents = b"nameserver 192.168.10.1\nsearch cnv\n";
        let write_resolver = |path: &Path| {
            std::fs::write(path, contents).unwrap();
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o444)).unwrap();
        };
        write_resolver(&resolver);
        let mut attached = member("attached");
        attached.command = [
            "/bin/sh",
            "-ec",
            "read -r server </etc/resolv.conf; test \"$server\" = 'nameserver 192.168.10.1'; exec /bin/sleep 120",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        let network = AttachedNetwork::open(
            project,
            request(1200, 3).execution,
            &namespace.0,
            &resolver,
            "192.168.10.1".parse().unwrap(),
        )
        .unwrap();
        let pulled = crate::native_registry::external(&root, project, IMAGE);
        assert_eq!(
            runtime
                .create_with_registry_images_and_network(
                    project,
                    request(1200, 3),
                    ReplicaSpec {
                        containers: vec![attached]
                    },
                    vec![pulled],
                    network,
                    &floors,
                )
                .unwrap(),
            Outcome::Applied(Effect::Create),
        );
        drop(runtime);
        let mut runtime = open();
        assert_eq!(
            runtime.start(request(1201, 3), &floors).unwrap(),
            Outcome::Failed(Effect::Start)
        );
        assert!(ctr(&root, &["tasks", "list", "--quiet"]).trim().is_empty());
        let watchdog = std::sync::Arc::new(
            runtime
                .arm_stop_watchdog(
                    request(1201, 3).execution,
                    boottime_ns() + 60_000_000_000,
                    &floors,
                )
                .unwrap(),
        );
        let saved_resolver = resolver.with_extension("original");
        std::fs::rename(&resolver, &saved_resolver).unwrap();
        write_resolver(&resolver);
        assert_eq!(
            runtime
                .start_guarded(request(1202, 3), &watchdog, &floors)
                .unwrap(),
            Outcome::Failed(Effect::Start)
        );
        assert!(ctr(&root, &["tasks", "list", "--quiet"]).trim().is_empty());
        std::fs::rename(&saved_resolver, &resolver).unwrap();
        require_started(
            &root,
            runtime.start_guarded(request(1203, 3), &watchdog, &floors),
        );
        let tasks = ctr(&root, &["tasks", "list"]);
        let pid = tasks
            .lines()
            .nth(1)
            .unwrap()
            .split_whitespace()
            .nth(1)
            .unwrap();
        let task_ns = std::fs::metadata(format!("/proc/{pid}/ns/net")).unwrap();
        let pinned = std::fs::metadata(&namespace.0).unwrap();
        assert_eq!((task_ns.dev(), task_ns.ino()), (pinned.dev(), pinned.ino()));
        assert_eq!(
            std::fs::read(format!("/proc/{pid}/root/etc/resolv.conf")).unwrap(),
            contents
        );
        watchdog.renew(boottime_ns() + 250_000_000).unwrap();
        let until = Instant::now() + Duration::from_secs(8);
        while !watchdog.frozen_and_empty().unwrap() {
            assert!(
                Instant::now() < until,
                "independent cgroup stop did not finish"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        watchdog.fence();
        assert!(watchdog.renew(boottime_ns() + 60_000_000_000).is_err());
        assert_eq!(
            runtime.stop(request(1204, 3), &floors).unwrap(),
            Outcome::Applied(Effect::Stop)
        );
        assert_eq!(
            runtime.destroy(request(1205, 3), &floors).unwrap(),
            Outcome::Applied(Effect::Destroy)
        );
        assert_eq!(
            runtime
                .prune_cached_image(request(1206, 3), image, &floors)
                .unwrap(),
            Outcome::CachePruned
        );
        // A fresh journal against the same engine, as on a re-joined host,
        // reads the namespace the first journal labelled as another journal's.
        assert_eq!(
            runtime.namespace_claim(request(1206, 3).execution).unwrap(),
            NamespaceClaim::ThisJournal
        );
        drop(runtime);
        let rejoined = root.join("journal-rejoined");
        let _ = std::fs::remove_dir_all(&rejoined);
        std::fs::create_dir(&rejoined).unwrap();
        std::fs::set_permissions(&rejoined, std::fs::Permissions::from_mode(0o700)).unwrap();
        let mut fresh = open_at(&rejoined);
        let NamespaceClaim::OtherJournal(previous) =
            fresh.namespace_claim(request(1206, 3).execution).unwrap()
        else {
            panic!("a fresh journal did not read the namespace as another journal's");
        };
        println!("a fresh journal reads the namespace as another journal's");
        // The operator's clear removes the emptied namespace and its images.
        let cleared = fresh.clear_foreign_namespace(previous).unwrap();
        assert!(cleared.is_ok(), "namespace clear refused: {cleared:?}");
        assert_eq!(
            fresh.namespace_claim(request(1206, 3).execution).unwrap(),
            NamespaceClaim::Absent
        );
        assert!(ctr(&root, &["namespaces", "list", "--quiet"])
            .lines()
            .all(|name| name != NAMESPACE));
        drop(fresh);
        std::fs::remove_dir_all(&rejoined).unwrap();
        println!("the operator clear removed the namespace another journal left behind");
        println!("native task joined its pinned namespace with its read-only resolver");
        println!("Real containerd and runc ran the pinned OCI fixture; task, cgroup stop proof and owned cache cleanup passed");
    }
}

fn main() {
    #[cfg(target_os = "linux")]
    linux::run();
}
