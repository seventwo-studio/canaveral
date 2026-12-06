#[cfg(target_os = "linux")]
mod linux {
    use canaveral_container::*;
    use std::collections::BTreeMap;
    use std::env;
    use std::num::NonZeroU64;
    use std::path::PathBuf;
    use std::process::Command;
    use uuid::Uuid;

    const CASE: &str = "pinned_containerd_replica_lifecycle";
    const FIXTURE: &str = "CNV_CONTAINER_FIXTURE";
    const IMAGE: &str =
        "docker.io/library/busybox@sha256:f6a95d611e0a8780fabdb2aec43e31275b2720dfefa3e41b16835bfc42454478";

    fn check_isolation(root: &std::path::Path) {
        let listing = Command::new(root.join("bin/ctr"))
            .arg("--address")
            .arg(root.join("run/containerd.sock"))
            .args([
                "--namespace",
                "org-00000000000000000000000000000001",
                "tasks",
                "list",
            ])
            .output()
            .unwrap();
        assert!(listing.status.success(), "task inventory unavailable");
        let text = std::str::from_utf8(&listing.stdout).unwrap();
        let mut count = 0;
        for row in text.lines().skip(1).filter(|line| !line.trim().is_empty()) {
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
            for kind in ["pid", "net", "ipc", "uts", "mnt", "cgroup"] {
                assert_ne!(
                    std::fs::read_link(task.join("ns").join(kind)).unwrap(),
                    std::fs::read_link(PathBuf::from("/proc/self/ns").join(kind)).unwrap(),
                    "task reused the host {kind} namespace"
                );
            }
            let cgroup = PathBuf::from("/sys/fs/cgroup").join(id);
            for (file, expected) in [
                ("cpu.max", "50000 100000"),
                ("memory.max", "33554432"),
                ("pids.max", "32"),
            ] {
                assert_eq!(
                    std::fs::read_to_string(cgroup.join(file)).unwrap().trim(),
                    expected
                );
            }
            count += 1;
        }
        assert_eq!(count, 2);
    }

    pub fn run() {
        let arguments: Vec<_> = env::args().skip(1).collect();
        if arguments.iter().any(|arg| arg == "--list") {
            println!("{CASE}: test");
            return;
        }
        let root = PathBuf::from(env::var(FIXTURE).expect("CNV_CONTAINER_FIXTURE is required"));
        if arguments != ["--privileged"] {
            let status = Command::new("sudo")
                .args(["-n", "env"])
                .arg(format!("{FIXTURE}={}", root.display()))
                .arg(env::current_exe().unwrap())
                .arg("--privileged")
                .status()
                .unwrap();
            assert!(status.success(), "native containerd acceptance failed");
            return;
        }
        let tool = |name| {
            let binary = root.join("bin").join(name);
            let digest = std::fs::read_to_string(root.join(format!("{name}.sha256"))).unwrap();
            VerifiedTool::new(binary, digest.trim().into()).unwrap()
        };
        let open = || {
            Containerd::open(
                &root.join("journal"),
                ContainerdConfig {
                    socket: root.join("run/containerd.sock"),
                    version: std::fs::read_to_string(root.join("version"))
                        .unwrap()
                        .trim()
                        .into(),
                    ctr: tool("ctr"),
                    shim: tool("containerd-shim-runc-v2"),
                    runc: tool("runc"),
                },
            )
            .unwrap()
        };
        let id = |value| Id::try_from(Uuid::from_u128(value)).unwrap();
        let n = |value| NonZeroU64::new(value).unwrap();
        let request = |operation| Request {
            operation: n(operation),
            execution: Execution {
                organisation: id(1),
                workload: id(2),
                generation: n(1),
                slot: 0,
                node_incarnation: n(1),
                permit: id(3),
            },
        };
        let member = |name: &str| ContainerSpec {
            name: name.to_owned().try_into().unwrap(),
            image: IMAGE.to_owned().try_into().unwrap(),
            command: vec!["/bin/sleep".into(), "90".into()],
            environment: BTreeMap::new(),
            limits: Limits {
                cpu_millis: 500,
                memory_bytes: 32 << 20,
                processes: 32,
            },
            ports: Vec::new(),
            volumes: Vec::new(),
            secrets: Vec::new(),
        };
        let mut runtime = open();
        assert_eq!(
            runtime
                .create(
                    request(1),
                    ReplicaSpec {
                        containers: vec![member("web"), member("sidecar")],
                    }
                )
                .unwrap(),
            Outcome::Applied(Effect::Create)
        );
        assert_eq!(
            runtime.start(request(2)).unwrap(),
            Outcome::Applied(Effect::Start)
        );
        drop(runtime);
        let mut runtime = open();
        let Outcome::Observed(running) = runtime.observe(request(3), Readiness::Ready).unwrap()
        else {
            panic!("running observation refused");
        };
        assert_eq!(running.replica, Lifecycle::Running, "{running:?}");
        assert_eq!(running.members.len(), 2);
        assert!(running
            .members
            .iter()
            .all(|member| member.lifecycle == Lifecycle::Running));
        check_isolation(&root);
        assert_eq!(
            runtime.stop(request(4)).unwrap(),
            Outcome::Applied(Effect::Stop)
        );
        let Outcome::Observed(stopped) = runtime.observe(request(5), Readiness::Unknown).unwrap()
        else {
            panic!("stop evidence refused");
        };
        assert!(
            matches!(stopped.replica, Lifecycle::Absent { sequence: 1.. }),
            "{stopped:?}"
        );
        assert_eq!(
            runtime.destroy(request(6)).unwrap(),
            Outcome::Applied(Effect::Destroy)
        );
        let Outcome::Observed(destroyed) = runtime.observe(request(7), Readiness::Unknown).unwrap()
        else {
            panic!("destroy evidence refused");
        };
        assert!(
            matches!(destroyed.replica, Lifecycle::Absent { sequence: 1.. }),
            "{destroyed:?}"
        );
        assert!(destroyed.foreign.is_empty());
        println!("Real containerd and runc ran two digest-pinned OCI tasks; task and cgroup stop proof and owned cleanup passed");
    }
}

fn main() {
    #[cfg(target_os = "linux")]
    linux::run();
}
