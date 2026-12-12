#[cfg(not(target_os = "linux"))]
fn main() {}

#[cfg(target_os = "linux")]
mod native {
    use canaveral_vm::{
        firecracker::{Config, FirecrackerDriver},
        qemu,
        testing::{supervised_driver_conformance, LaunchCut},
        Architecture, Boot, BootDisk, Driver, DriverError, ErrorCode, InstanceHandle, Limits,
        Network, Prepared, RunRef, StopOutcome, SupervisorToken, VmSpec, VmState,
    };
    use rustix::event::{poll, PollFd, PollFlags, Timespec};
    use rustix::process::{pidfd_open, pidfd_send_signal, Pid, PidfdFlags, Signal};
    use sha2::{Digest, Sha256};
    use std::{
        env, fs,
        io::{self, BufRead, BufReader, Read, Write},
        net::{TcpListener, TcpStream},
        os::unix::{
            fs::{MetadataExt, PermissionsExt},
            net::UnixStream,
        },
        path::{Path, PathBuf},
        process::{self, Child, Command, Stdio},
        time::{Duration, Instant},
    };
    use uuid::Uuid;

    const LIMIT: Duration = Duration::from_secs(30);
    const FIRST_ID: u32 = 70_001;

    fn path(name: &str) -> PathBuf {
        env::var_os(name)
            .unwrap_or_else(|| panic!("missing {name}"))
            .into()
    }

    fn config(root: &Path, installation: Uuid) -> Config {
        Config {
            installation,
            root: root.into(),
            engine_store: path("CNV_FC_STORE"),
            helper: env::current_exe().unwrap(),
            cgroup_subtree: path("CNV_FC_CGROUP"),
            limits: Limits {
                vcpus: 2,
                memory_mib: 1024,
            },
            jail_ids: FIRST_ID..=FIRST_ID + 7,
        }
    }

    fn driver(root: &Path, installation: Uuid) -> FirecrackerDriver {
        let driver = FirecrackerDriver::new(config(root, installation)).unwrap();
        let probe = driver.probe().unwrap();
        assert!(probe.accelerator_present && probe.architectures.contains(&architecture()));
        driver
    }

    fn architecture() -> Architecture {
        match env::consts::ARCH {
            "x86_64" => Architecture::X86_64,
            "aarch64" => Architecture::Aarch64,
            arch => panic!("unsupported Firecracker fixture architecture: {arch}"),
        }
    }

    fn spec() -> VmSpec {
        let store = path("CNV_FC_STORE");
        let base = store.join("root.ext4");
        let digest = Sha256::digest(fs::read(&base).unwrap()).into();
        VmSpec {
            architecture: architecture(),
            vcpus: 1,
            memory_mib: 256,
            disk: BootDisk {
                base,
                sha256: digest,
            },
            boot: Boot::Kernel {
                kernel: store.join("kernel"),
                initrd: None,
                command_line:
                    "console=ttyS0 keep_bootcon panic=1 root=/dev/vda rw init=/init net.ifnames=0"
                        .into(),
            },
            network: Network::Isolated,
            serial_log: true,
            agent_channel: true,
            additional_devices: Vec::new(),
        }
    }

    fn await_condition<T>(message: &str, mut check: impl FnMut() -> Option<T>) -> T {
        let deadline = Instant::now() + LIMIT;
        loop {
            if let Some(result) = check() {
                return result;
            }
            assert!(Instant::now() < deadline, "{message}");
            std::thread::park_timeout(Duration::from_millis(10));
        }
    }

    fn state(driver: &dyn Driver, handle: &InstanceHandle, expected: VmState) {
        await_condition(&format!("instance did not reach {expected:?}"), || {
            (driver.observe(handle).ok()?.state == expected).then_some(())
        });
    }

    fn arm(driver: &dyn Driver, run: &RunRef, after: Duration, epoch: u64) {
        let due = driver.continuous_now().unwrap().checked_add(after).unwrap();
        driver.arm_deadline(run, due, epoch).unwrap();
    }

    fn resume(driver: &dyn Driver, run: &RunRef) {
        match driver.resume(run) {
            Ok(()) | Err(DriverError::OutcomeUnknown(_)) => (),
            result => panic!("resume: {result:?}"),
        }
        state(driver, &run.instance, VmState::Running);
    }

    fn echo(driver: &FirecrackerDriver, prepared: &Prepared) {
        let mut connection: UnixStream =
            await_condition("guest vsock listener did not become ready", || {
                driver
                    .connect_agent(&prepared.instance, Duration::from_millis(350))
                    .ok()
            });
        connection.set_read_timeout(Some(LIMIT)).unwrap();
        connection.set_write_timeout(Some(LIMIT)).unwrap();
        let payload = b"\x00Canaveral sandbox\n\xff";
        connection.write_all(payload).unwrap();
        let mut reply = [0; 20];
        connection.read_exact(&mut reply).unwrap();
        assert_eq!(&reply, payload);
    }

    fn engine_pid(root: &Path, run: &RunRef) -> u64 {
        let directory = root.join(run.instance.id.to_string());
        let record: serde_json::Value =
            serde_json::from_slice(&fs::read(directory.join("run.json")).unwrap()).unwrap();
        let adapter = record["identity"]["pid"].as_u64().unwrap();
        let group = path("CNV_FC_CGROUP").join(format!("{}-{}", run.instance.id, run.generation));
        let members = fs::read_to_string(group.join("cgroup.procs")).unwrap();
        members
            .lines()
            .filter_map(|line| line.parse::<u64>().ok())
            .find(|pid| {
                *pid != adapter
                    && fs::read_link(format!("/proc/{pid}/exe"))
                        .is_ok_and(|exe| exe.ends_with("firecracker"))
            })
            .expect("pinned engine is missing from the recorded workload cgroup")
    }

    fn assert_jailer(root: &Path, run: &RunRef) {
        let engine = engine_pid(root, run);
        let directory = root.join(run.instance.id.to_string());
        let status = fs::read_to_string(format!("/proc/{engine}/status")).unwrap();
        let ownership: serde_json::Value =
            serde_json::from_slice(&fs::read(directory.join("owner.json")).unwrap()).unwrap();
        let identity = ownership["protected_owner_v1"]["firecracker"]["uid"]
            .as_u64()
            .unwrap()
            .to_string();
        for field in ["Uid:", "Gid:"] {
            let ids = status
                .lines()
                .find_map(|line| line.strip_prefix(field))
                .unwrap();
            assert_eq!(
                ids.split_ascii_whitespace().collect::<Vec<_>>(),
                [identity.as_str(); 4]
            );
        }
        assert!(status.lines().any(|line| line == "Seccomp:\t2"));
        // The Jailer pivots into its own mount namespace, so the symlink
        // can print "/" even though it refers to the instance's jail inode.
        let root = fs::metadata(format!("/proc/{engine}/root")).unwrap();
        let jail = fs::metadata(directory.join("j/firecracker/microvm/root")).unwrap();
        assert_eq!((root.dev(), root.ino()), (jail.dev(), jail.ino()));
        for namespace in ["mnt", "net", "pid"] {
            assert_ne!(
                fs::read_link(format!("/proc/{engine}/ns/{namespace}")).unwrap(),
                fs::read_link(format!("/proc/self/ns/{namespace}")).unwrap(),
            );
        }
    }

    fn watchdog_loss(
        root: &Path,
        driver: &FirecrackerDriver,
        owner: &SupervisorToken,
        injected_error: bool,
    ) {
        let scoped = driver.for_supervisor(owner);
        let prepared = scoped.prepare(Uuid::new_v4(), &spec()).unwrap();
        let run = scoped.start_paused(&prepared.instance).unwrap();
        arm(&*scoped, &run, LIMIT, 1);
        resume(&*scoped, &run);
        echo(driver, &prepared);

        let subgroup = path("CNV_FC_CGROUP");
        let name = format!("{}-{}", prepared.instance.id, run.generation);
        let watchdog = subgroup.join(format!("watch-{name}"));
        let pid = fs::read_to_string(watchdog.join("cgroup.procs")).unwrap();
        let pid = Pid::from_raw(pid.trim().parse().unwrap()).unwrap();
        let pidfd = pidfd_open(pid, PidfdFlags::empty()).unwrap();
        let group = subgroup.join(name);
        let dir = root.join(prepared.instance.id.to_string());
        let marker = dir.join("fixture-watchdog-error");
        if injected_error {
            fs::write(&marker, b"").unwrap();
            let due = scoped.continuous_now().unwrap().checked_add(LIMIT).unwrap();
            let _ = scoped.arm_deadline(&run, due, 1);
            await_condition(
                "watchdog did not park after its error-path cgroup kill",
                || {
                    dir.join("fixture-watchdog-error-parked")
                        .exists()
                        .then_some(())
                },
            );
        } else {
            pidfd_send_signal(&pidfd, Signal::KILL).unwrap();
        }
        // This is a test ceiling for a scheduled kernel kill, independent of
        // the driver's synchronous force-stop budget. Keep the watchdog alive
        // to exclude both its parent-death signal and its PID-group fallback.
        let bound = Instant::now() + Duration::from_secs(8);
        while cgroup_populated(&group) && Instant::now() < bound {
            std::thread::park_timeout(Duration::from_millis(5));
        }
        let contained = !cgroup_populated(&group);
        if injected_error {
            let watchdog_exited = pidfd_ready(&pidfd, Duration::ZERO);
            fs::remove_file(marker).unwrap();
            assert!(
                !watchdog_exited,
                "watchdog exited before containment was checked"
            );
        }
        assert!(contained, "watchdog loss left the workload running");
        // An empty workload cgroup proves containment, but the watchdog
        // can still hold the instance lock while it records the exit.
        await_condition(
            "watchdog cleanup did not release the instance lock",
            || match scoped.force_stop(&run) {
                Err(DriverError::OutcomeUnknown(ErrorCode::InstanceLockUnavailable)) => None,
                Ok(outcome) => Some(outcome),
                Err(error) => panic!("watchdog cleanup failed: {error:?}"),
            },
        );
        scoped.acknowledge_exit(&run).unwrap();
        scoped.destroy(&prepared.instance).unwrap();
        assert_removed(root, &run);
    }

    fn cgroup_populated(group: &Path) -> bool {
        match fs::read_to_string(group.join("cgroup.events")) {
            Ok(value) => {
                assert!(value
                    .lines()
                    .any(|line| matches!(line, "populated 0" | "populated 1")));
                value.lines().any(|line| line == "populated 1")
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => false,
            Err(error) => panic!("read workload cgroup events: {error}"),
        }
    }

    fn pidfd_ready(pidfd: &rustix::fd::OwnedFd, timeout: Duration) -> bool {
        let mut fds = [PollFd::new(pidfd, PollFlags::IN)];
        let timeout = Timespec {
            tv_sec: timeout.as_secs() as i64,
            tv_nsec: timeout.subsec_nanos().into(),
        };
        match poll(&mut fds, Some(&timeout)) {
            Ok(events) => events != 0,
            Err(rustix::io::Errno::INTR) => false,
            Err(error) => panic!("poll pidfd: {error}"),
        }
    }

    fn rejects_untrusted_agent_socket(
        root: &Path,
        driver: &FirecrackerDriver,
        owner: &SupervisorToken,
    ) {
        use std::os::unix::{fs::symlink, net::UnixListener};
        let scoped = driver.for_supervisor(owner);
        let prepared = scoped.prepare(Uuid::new_v4(), &spec()).unwrap();
        let endpoint = prepared.agent_socket.unwrap();
        fs::create_dir_all(endpoint.parent().unwrap()).unwrap();
        let decoy = root.join("decoy.sock");
        let listener = UnixListener::bind(&decoy).unwrap();
        symlink(&decoy, &endpoint).unwrap();
        assert_eq!(
            driver
                .connect_agent(&prepared.instance, LIMIT)
                .unwrap_err()
                .raw_os_error(),
            Some(libc::ELOOP)
        );
        fs::remove_file(&endpoint).unwrap();
        drop(listener);
        let listener = UnixListener::bind(&endpoint).unwrap();
        assert_eq!(
            driver
                .connect_agent(&prepared.instance, LIMIT)
                .unwrap_err()
                .kind(),
            io::ErrorKind::PermissionDenied
        );
        let (mut client, _) = listener.accept().unwrap();
        let mut first = [0];
        assert_eq!(
            client.read(&mut first).unwrap(),
            0,
            "agent handshake reached wrong credentials"
        );
        scoped.destroy(&prepared.instance).unwrap();
    }

    fn driver_refusal(error: &io::Error) -> Option<&DriverError> {
        error.get_ref()?.downcast_ref::<DriverError>()
    }

    /// A connection authenticated for one instance stays bound to that
    /// instance's listener. After destroy and a same-ID replacement with the
    /// same jail identity, the retired handle reaches neither the
    /// replacement nor a new connection. A durable destroy intent also
    /// refuses new connections.
    fn retired_agent_handle_is_refused(
        root: &Path,
        driver: &FirecrackerDriver,
        owner: &SupervisorToken,
    ) {
        let scoped = driver.for_supervisor(owner);
        let id = Uuid::new_v4();
        let spec = spec();
        let identity = |instance: &InstanceHandle| {
            let path = root.join(format!(".fc-identity-{}", instance.id));
            serde_json::from_slice::<serde_json::Value>(&fs::read(path).unwrap()).unwrap()
                ["identity"]
                .as_u64()
                .unwrap()
        };
        let launch = |prepared: &Prepared| {
            let run = scoped.start_paused(&prepared.instance).unwrap();
            arm(&*scoped, &run, 3 * LIMIT, 1);
            resume(&*scoped, &run);
            echo(driver, prepared);
            run
        };
        let retired = scoped.prepare(id, &spec).unwrap();
        let retired_identity = identity(&retired.instance);
        let retired_run = launch(&retired);

        let reservation = root.join(format!(".fc-identity-{id}"));
        let original = fs::read(&reservation).unwrap();
        let mut retiring: serde_json::Value = serde_json::from_slice(&original).unwrap();
        retiring["retiring"] = true.into();
        fs::write(&reservation, serde_json::to_vec(&retiring).unwrap()).unwrap();
        let error = driver.connect_agent(&retired.instance, LIMIT).unwrap_err();
        assert_eq!(
            driver_refusal(&error),
            Some(&DriverError::Refused(ErrorCode::InstanceStopIsInProgress)),
            "destroy intent admitted an agent connection: {error:?}"
        );
        fs::write(&reservation, &original).unwrap();

        let hold = driver.hold_agent_after_connect();
        std::thread::scope(|threads| {
            let pending = threads.spawn(|| driver.connect_agent(&retired.instance, LIMIT));
            assert!(hold.reached(), "agent connection did not reach the hold");
            assert_eq!(
                scoped.force_stop(&retired_run).unwrap(),
                StopOutcome::Stopped
            );
            scoped.destroy(&retired.instance).unwrap();
            assert_removed(root, &retired_run);
            let replacement = scoped.prepare(id, &spec).unwrap();
            assert_ne!(replacement.instance, retired.instance);
            assert_eq!(identity(&replacement.instance), retired_identity);
            let replacement_run = launch(&replacement);
            hold.release();
            assert!(
                pending.join().unwrap().is_err(),
                "a pinned connection reached the replacement instance"
            );
            let error = driver.connect_agent(&retired.instance, LIMIT).unwrap_err();
            assert_eq!(
                driver_refusal(&error),
                Some(&DriverError::Refused(ErrorCode::InstanceNotOwned)),
                "retired handle connected after replacement: {error:?}"
            );
            echo(driver, &replacement);
            assert_eq!(
                scoped.force_stop(&replacement_run).unwrap(),
                StopOutcome::Stopped
            );
            scoped.destroy(&replacement.instance).unwrap();
            assert_removed(root, &replacement_run);
        });
    }

    fn identities_are_isolated(root: &Path, installation: Uuid, owner: &SupervisorToken) {
        let driver = FirecrackerDriver::new(Config {
            jail_ids: FIRST_ID..=FIRST_ID + 1,
            ..config(root, installation)
        })
        .unwrap();
        let scoped = driver.for_supervisor(owner);
        let spec = spec();
        let first = scoped.prepare(Uuid::new_v4(), &spec).unwrap();
        let second = scoped.prepare(Uuid::new_v4(), &spec).unwrap();
        let last = Uuid::new_v4();
        assert_eq!(
            scoped.prepare(last, &spec),
            Err(DriverError::Refused(
                ErrorCode::FirecrackerIdentityExhausted
            ))
        );
        let reservation = |instance: &InstanceHandle| {
            let path = root.join(format!(".fc-identity-{}", instance.id));
            serde_json::from_slice::<serde_json::Value>(&fs::read(path).unwrap()).unwrap()
                ["identity"]
                .as_u64()
                .unwrap()
        };
        let uid = reservation(&first.instance);
        assert_ne!(uid, reservation(&second.instance));
        let runs = [
            scoped.start_paused(&first.instance).unwrap(),
            scoped.start_paused(&second.instance).unwrap(),
        ];
        for run in &runs {
            arm(&*scoped, run, LIMIT, 1);
            resume(&*scoped, run);
            assert_jailer(root, run);
        }
        let first_pid = engine_pid(root, &runs[0]);
        let second_pid = engine_pid(root, &runs[1]);
        assert_ne!(
            fs::read_link(format!("/proc/{first_pid}/ns/pid")).unwrap(),
            fs::read_link(format!("/proc/{second_pid}/ns/pid")).unwrap()
        );
        for (from, to) in [(0, 1), (1, 0)] {
            let uid = reservation(&runs[from].instance);
            let engine = engine_pid(root, &runs[to]);
            let other_disk = root
                .join(runs[to].instance.id.to_string())
                .join("sandbox-disk");
            let status = Command::new("/usr/bin/setpriv")
                .args([
                    "--reuid",
                    &uid.to_string(),
                    "--regid",
                    &uid.to_string(),
                    "--clear-groups",
                    "/bin/sh",
                    "-ec",
                    "test ! -r \"$2\" && ! kill -0 \"$1\" 2>/dev/null",
                    "isolation",
                    &engine.to_string(),
                ])
                .arg(other_disk)
                .status()
                .unwrap();
            assert!(
                status.success(),
                "a jail UID could read or signal another sandbox"
            );
        }
        for run in &runs {
            scoped.force_stop(run).unwrap();
            scoped.destroy(&run.instance).unwrap();
            assert_removed(root, run);
        }
        let reused = scoped.prepare(last, &spec).unwrap();
        assert_eq!(reservation(&reused.instance), uid);
        scoped.destroy(&reused.instance).unwrap();
    }

    fn identity_range_policy(root: &Path, installation: Uuid) {
        // The account changes are visible only inside this child mount namespace.
        let status = Command::new("unshare")
            .args(["--mount", "--propagation", "private", "--"])
            .arg(env::current_exe().unwrap())
            .arg("fixture-identity-policy")
            .arg(root)
            .arg(installation.to_string())
            .status()
            .unwrap();
        assert!(status.success(), "identity policy fixture failed: {status}");
    }

    fn identity_policy_in_child(root: &Path, installation: Uuid) {
        let invalid = DriverError::Refused(ErrorCode::FirecrackerIdentityRangeInvalid);
        let in_use = DriverError::Refused(ErrorCode::FirecrackerIdentityInUse);
        for jail_ids in [
            65_535..=65_536,
            FIRST_ID..=u32::MAX,
            std::ops::RangeInclusive::new(FIRST_ID + 1, FIRST_ID),
        ] {
            assert_eq!(
                FirecrackerDriver::new(Config {
                    jail_ids,
                    ..config(root, installation)
                })
                .err(),
                Some(invalid)
            );
        }
        let driver = driver(root, installation);
        let owner = SupervisorToken::issue();
        let scoped = driver.for_supervisor(&owner);
        let request = spec();
        let tail = FIRST_ID + 7;
        for (database, collision) in [
            (
                "/etc/passwd",
                format!("canaveral-fixture:x:{tail}:0::/:/bin/false"),
            ),
            ("/etc/group", format!("canaveral-fixture:x:{tail}:")),
        ] {
            let original = fs::read_to_string(database).unwrap();
            let mock = tempfile::NamedTempFile::new_in(root).unwrap();
            fs::write(mock.path(), format!("{original}\n{collision}\n")).unwrap();
            assert!(Command::new("mount")
                .arg("--bind")
                .arg(mock.path())
                .arg(database)
                .status()
                .unwrap()
                .success());
            assert_eq!(
                FirecrackerDriver::new(config(root, installation)).err(),
                Some(in_use)
            );
            let id = Uuid::new_v4();
            assert_eq!(scoped.prepare(id, &request), Err(in_use));
            assert!(!root.join(format!(".fc-identity-{id}")).exists());
            assert!(Command::new("umount")
                .arg(database)
                .status()
                .unwrap()
                .success());
        }
    }

    fn failed_prepares_release_identity(root: &Path, installation: Uuid, owner: &SupervisorToken) {
        let driver = FirecrackerDriver::new(Config {
            jail_ids: FIRST_ID..=FIRST_ID,
            ..config(root, installation)
        })
        .unwrap();
        let scoped = driver.for_supervisor(owner);
        let request = spec();
        let mut bad = request.clone();
        let Boot::Kernel { kernel, .. } = &mut bad.boot else {
            unreachable!()
        };
        *kernel = root.join("missing-kernel");
        for _ in 0..3 {
            let id = Uuid::new_v4();
            assert_eq!(
                scoped.prepare(id, &bad),
                Err(DriverError::Failed(
                    ErrorCode::CannotStageInstanceDiskOrBootFiles
                ))
            );
            for name in [
                format!(".fc-identity-{id}"),
                format!(".fc-stage-{id}"),
                format!(".fc-stage-{id}.owner"),
            ] {
                assert!(!root.join(name).exists());
            }
        }
        let abandoned = Uuid::new_v4();
        let marker = root.join("fixture-firecracker-reserve");
        fs::write(&marker, b"").unwrap();
        let mut child = Launcher(
            Command::new(env::current_exe().unwrap())
                .arg("fixture-directory")
                .arg(root)
                .arg(installation.to_string())
                .arg(abandoned.to_string())
                .arg("reserve")
                .stdin(Stdio::piped())
                .spawn()
                .unwrap(),
        );
        serde_json::to_writer(child.0.stdin.take().unwrap(), owner).unwrap();
        assert_eq!(child.0.wait().unwrap().code(), Some(86));
        fs::remove_file(marker).unwrap();
        let reservation = root.join(format!(".fc-identity-{abandoned}"));
        assert!(reservation.is_file());
        assert!(!root.join(format!(".fc-stage-{abandoned}")).exists());
        let fresh = scoped.prepare(Uuid::new_v4(), &request).unwrap();
        assert!(!reservation.exists());
        assert_eq!(
            fs::metadata(
                root.join(fresh.instance.id.to_string())
                    .join("sandbox-disk")
            )
            .unwrap()
            .uid(),
            FIRST_ID
        );
        scoped.destroy(&fresh.instance).unwrap();
    }

    fn assert_removed(root: &Path, run: &RunRef) {
        assert!(!root.join(run.instance.id.to_string()).exists());
        await_condition("generation left an owned cgroup", || {
            let group = path("CNV_FC_CGROUP");
            let name = format!("{}-{}", run.instance.id, run.generation);
            (!group.join(&name).exists() && !group.join(format!("watch-{name}")).exists())
                .then_some(())
        });
    }

    fn engine_refusal(root: &Path, installation: Uuid, owner: &SupervisorToken) {
        for member in ["firecracker", "jailer"] {
            let bad = FirecrackerDriver::new(Config {
                engine_store: path("CNV_FC_STORE").join(format!("refusal-{member}")),
                ..config(root, installation)
            })
            .unwrap();
            assert!(bad.probe().unwrap().architectures.is_empty());
            assert_eq!(
                bad.for_supervisor(owner).prepare(Uuid::new_v4(), &spec()),
                Err(DriverError::Refused(ErrorCode::FirecrackerEngineUnverified)),
            );
            assert!(bad.list().unwrap().is_empty());
        }
    }

    fn lifecycle(root: &Path, driver: &FirecrackerDriver, owner: &SupervisorToken) {
        let id = Uuid::new_v4();
        let spec = spec();
        assert!(matches!(
            driver.prepare(id, &spec),
            Err(DriverError::Refused(ErrorCode::SupervisorTokenRequired))
        ));
        let scoped = driver.for_supervisor(owner);
        let prepared = scoped.prepare(id, &spec).unwrap();
        let run = scoped.start_paused(&prepared.instance).unwrap();
        state(&*scoped, &prepared.instance, VmState::Paused);
        assert!(matches!(scoped.resume(&run), Err(DriverError::Refused(_))));
        assert!(matches!(
            driver.resume(&run),
            Err(DriverError::Refused(ErrorCode::SupervisorTokenRequired))
        ));
        let wrong = driver.for_supervisor(&SupervisorToken::issue());
        assert!(matches!(
            wrong.destroy(&run.instance),
            Err(DriverError::Refused(ErrorCode::SupervisorTokenMismatch))
        ));
        arm(&*scoped, &run, 3 * LIMIT, 2);
        let due = scoped
            .continuous_now()
            .unwrap()
            .checked_add(4 * LIMIT)
            .unwrap();
        assert!(matches!(
            scoped.arm_deadline(&run, due, 1),
            Err(DriverError::Refused(_))
        ));
        resume(&*scoped, &run);
        echo(driver, &prepared);
        let engine = engine_pid(root, &run);
        let interface = Command::new("/usr/bin/nsenter")
            .arg(format!("--net=/proc/{engine}/ns/net"))
            .args(["ip", "-json", "address", "show", "dev", "sandbox0"])
            .output()
            .unwrap();
        assert!(
            interface.status.success(),
            "{}",
            String::from_utf8_lossy(&interface.stderr)
        );
        let interface: serde_json::Value = serde_json::from_slice(&interface.stdout).unwrap();
        assert!(interface[0]["addr_info"].as_array().unwrap().is_empty());
        assert_jailer(root, &run);
        scoped.pause(&run).unwrap();
        state(&*scoped, &prepared.instance, VmState::Paused);
        resume(&*scoped, &run);
        echo(driver, &prepared);
        assert_eq!(scoped.force_stop(&run).unwrap(), StopOutcome::Stopped);
        state(&*scoped, &prepared.instance, VmState::Stopped);
        assert_eq!(
            Sha256::digest(fs::read(&spec.disk.base).unwrap()).as_slice(),
            &spec.disk.sha256
        );
        let changed_disk = root
            .join(prepared.instance.id.to_string())
            .join("sandbox-disk");
        let marker = |disk: &Path| {
            let output = Command::new("/usr/sbin/debugfs")
                .args(["-R", "cat /fixture-write"])
                .arg(disk)
                .output()
                .unwrap();
            assert!(output.status.success());
            output.stdout
        };
        assert_eq!(marker(&changed_disk), b"sandbox");
        assert_eq!(marker(&spec.disk.base), b"default");
        scoped.destroy(&prepared.instance).unwrap();
        assert_removed(root, &run);
    }

    fn read_run(root: &Path, instance: &InstanceHandle) -> RunRef {
        let directory = root.join(instance.id.to_string());
        let record: serde_json::Value =
            serde_json::from_slice(&fs::read(directory.join("run.json")).unwrap()).unwrap();
        RunRef {
            instance: instance.clone(),
            generation: serde_json::from_value(record["generation"].clone()).unwrap(),
        }
    }

    fn isolation_positive_control(
        root: &Path,
        driver: &FirecrackerDriver,
        owner: &SupervisorToken,
    ) {
        let scoped = driver.for_supervisor(owner);
        let prepared = scoped.prepare(Uuid::new_v4(), &spec()).unwrap();
        let run = scoped.start_paused(&prepared.instance).unwrap();
        let engine = engine_pid(root, &run);
        // Deliberately give the sandbox's private TAP a reachable TCP canary.
        // The host network stays unchanged. The same guest init must now fail.
        let mut canary = Launcher(
            Command::new("/usr/bin/nsenter")
                .arg(format!("--net=/proc/{engine}/ns/net"))
                .args([
                    "/bin/sh",
                    "-ec",
                    "ip addr add 192.0.2.1/24 dev sandbox0; exec \"$1\" fixture-canary",
                    "fixture",
                ])
                .arg(env::current_exe().unwrap())
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap(),
        );
        let mut output = canary.0.stdout.take().unwrap();
        let mut expect_canary = |expected: u8, seconds, message: &str| {
            let mut event = [PollFd::new(&output, PollFlags::IN)];
            let timeout = Timespec {
                tv_sec: seconds,
                tv_nsec: 0,
            };
            assert_eq!(poll(&mut event, Some(&timeout)).unwrap(), 1, "{message}");
            let mut reply = [0];
            output.read_exact(&mut reply).expect(message);
            assert_eq!(reply, [expected], "{message}");
        };
        expect_canary(b'R', 5, "TAP canary did not report readiness");
        arm(&*scoped, &run, LIMIT, 1);
        resume(&*scoped, &run);
        // PID 1 exits after a successful probe, so the kernel panic can
        // interrupt its serial diagnostic. Read the TCP confirmation here.
        expect_canary(
            b'!',
            LIMIT.as_secs() as i64,
            "guest failed to reach the deliberately exposed TAP canary",
        );
        drop(canary);
        scoped.force_stop(&run).unwrap();
        scoped.acknowledge_exit(&run).unwrap();
        scoped.destroy(&prepared.instance).unwrap();
        assert_removed(root, &run);
    }

    fn directory_recovery(
        root: &Path,
        installation: Uuid,
        driver: &FirecrackerDriver,
        owner: &SupervisorToken,
    ) {
        let scoped = driver.for_supervisor(owner);
        for destroy_stage in ["destroy", "reap"] {
            let pending = Uuid::new_v4();
            let id = Uuid::new_v4();
            for (id, operation) in [(pending, "pending"), (id, "prepare"), (id, destroy_stage)] {
                let marker = root.join(format!("fixture-firecracker-{operation}"));
                fs::write(&marker, b"").unwrap();
                let mut child = Launcher(
                    Command::new(env::current_exe().unwrap())
                        .arg("fixture-directory")
                        .arg(root)
                        .arg(installation.to_string())
                        .arg(id.to_string())
                        .arg(operation)
                        .stdin(Stdio::piped())
                        .spawn()
                        .unwrap(),
                );
                serde_json::to_writer(child.0.stdin.take().unwrap(), owner).unwrap();
                assert_eq!(child.0.wait().unwrap().code(), Some(86));
                fs::remove_file(marker).unwrap();
                let reservation = root.join(format!(".fc-identity-{id}"));
                let saved = fs::read(&reservation).unwrap();
                let reserved: serde_json::Value = serde_json::from_slice(&saved).unwrap();
                let handle = serde_json::from_value(reserved["handle"].clone()).unwrap();
                assert!(driver.list().unwrap().is_empty());
                if matches!(operation, "pending" | "prepare") {
                    let wrong = driver.for_supervisor(&SupervisorToken::issue());
                    assert!(wrong.prepare(id, &spec()).is_err());
                    assert_eq!(scoped.prepare(id, &spec()).unwrap().instance, handle);
                    assert_eq!(fs::read(&reservation).unwrap(), saved);
                    if operation == "pending" {
                        scoped.destroy(&handle).unwrap();
                        assert!(!reservation.exists());
                    }
                } else {
                    let detached = root.join(format!(".fc-reap-{id}"));
                    assert!(detached.is_dir());
                    assert_eq!(detached.join("owner.json").exists(), operation == "destroy");
                    scoped.destroy(&handle).unwrap();
                    assert!(!detached.exists());
                    assert!(!reservation.exists());
                }
            }
            for id in [pending, id] {
                assert!(!root.join(format!(".fc-stage-{id}.owner")).exists());
            }
        }
        assert_no_pending(root);
    }

    fn assert_no_pending(root: &Path) {
        for entry in fs::read_dir(root).unwrap() {
            let name = entry.unwrap().file_name();
            assert!(
                !name.to_string_lossy().starts_with(".fc-pending-"),
                "unpublished staging directory left behind: {name:?}"
            );
        }
    }

    /// Crashes `operation` in a child, then puts a service-owned 0700
    /// directory with copies of the ownership records and a sentinel at
    /// `path`. Returns where the original was moved.
    fn substitute_after_cut(
        root: &Path,
        installation: Uuid,
        owner: &SupervisorToken,
        id: Uuid,
        operation: &str,
        path: &Path,
    ) -> PathBuf {
        let marker = root.join(format!("fixture-firecracker-{operation}"));
        fs::write(&marker, b"").unwrap();
        let mut child = Launcher(
            Command::new(env::current_exe().unwrap())
                .arg("fixture-directory")
                .arg(root)
                .arg(installation.to_string())
                .arg(id.to_string())
                .arg(operation)
                .stdin(Stdio::piped())
                .spawn()
                .unwrap(),
        );
        serde_json::to_writer(child.0.stdin.take().unwrap(), owner).unwrap();
        assert_eq!(child.0.wait().unwrap().code(), Some(86));
        fs::remove_file(marker).unwrap();
        let original = root.join(format!("saved-{id}"));
        fs::rename(path, &original).unwrap();
        fs::create_dir(path).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
        // Copied markers prove that only device and inode can authenticate.
        for name in ["owner.json", ".directory-owner.json"] {
            if original.join(name).exists() {
                fs::copy(original.join(name), path.join(name)).unwrap();
            }
        }
        fs::write(path.join("sentinel"), b"must survive").unwrap();
        original
    }

    fn restore_original(path: &Path, original: &Path) {
        assert_eq!(fs::read(path.join("sentinel")).unwrap(), b"must survive");
        fs::remove_dir_all(path).unwrap();
        fs::rename(original, path).unwrap();
    }

    fn directory_substitution(
        root: &Path,
        installation: Uuid,
        driver: &FirecrackerDriver,
        owner: &SupervisorToken,
    ) {
        let scoped = driver.for_supervisor(owner);
        let refused = Err(DriverError::Refused(ErrorCode::InstanceNotOwned));

        // Stage recovery on a retried prepare.
        let id = Uuid::new_v4();
        let stage = root.join(format!(".fc-stage-{id}"));
        let original = substitute_after_cut(root, installation, owner, id, "prepare", &stage);
        assert_eq!(scoped.prepare(id, &spec()).map(|_| ()), refused);
        restore_original(&stage, &original);
        let prepared = scoped.prepare(id, &spec()).unwrap();
        scoped.destroy(&prepared.instance).unwrap();

        // Reclaim of an abandoned stage while reserving another identity.
        let id = Uuid::new_v4();
        let stage = root.join(format!(".fc-stage-{id}"));
        let original = substitute_after_cut(root, installation, owner, id, "prepare", &stage);
        assert_eq!(scoped.prepare(Uuid::new_v4(), &spec()).map(|_| ()), refused);
        restore_original(&stage, &original);
        let other = scoped.prepare(Uuid::new_v4(), &spec()).unwrap();
        assert!(!stage.exists());
        scoped.destroy(&other.instance).unwrap();

        // Reap after a crash that followed the detach.
        let prepared = scoped.prepare(Uuid::new_v4(), &spec()).unwrap();
        let id = prepared.instance.id;
        let reap = root.join(format!(".fc-reap-{id}"));
        let original = substitute_after_cut(root, installation, owner, id, "destroy", &reap);
        assert_eq!(scoped.destroy(&prepared.instance), refused);
        restore_original(&reap, &original);
        scoped.destroy(&prepared.instance).unwrap();
        assert!(!reap.exists());
        assert!(!root.join(format!(".fc-identity-{id}")).exists());
        assert_no_pending(root);
    }

    struct BindMount(PathBuf);

    impl Drop for BindMount {
        fn drop(&mut self) {
            let _ = Command::new("umount").arg(&self.0).status();
        }
    }

    fn settle(scoped: &dyn Driver, run: &RunRef) {
        await_condition(
            "generation did not settle to a proven exit",
            || match scoped.force_stop(run) {
                Ok(StopOutcome::Stopped | StopOutcome::ExitedUnverified) => Some(()),
                _ => None,
            },
        );
        scoped.acknowledge_exit(run).unwrap();
    }

    fn jail_teardown_stays_inside(
        root: &Path,
        installation: Uuid,
        original: &FirecrackerDriver,
        owner: &SupervisorToken,
    ) {
        let scoped = original.for_supervisor(owner);
        let prepared = scoped.prepare(Uuid::new_v4(), &spec()).unwrap();
        let dir = root.join(prepared.instance.id.to_string());
        fs::write(dir.join("fixture-firecracker-cut"), "jail").unwrap();
        assert!(scoped.start_paused(&prepared.instance).is_err());
        drop(scoped);
        let reloaded = driver(root, installation);
        let scoped = reloaded.for_supervisor(owner);
        settle(scoped.as_ref(), &read_run(root, &prepared.instance));
        fs::remove_file(dir.join("fixture-firecracker-cut")).unwrap();

        // Entries the jail user could have swapped: a link out of the jail
        // and a mount of a directory outside the instance.
        let outside = root.join(format!("outside-{}", prepared.instance.id));
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("sentinel"), b"outside the jail").unwrap();
        let jail = dir.join("j/firecracker/microvm/root");
        assert!(jail.is_dir(), "the jail cut did not stage a jail");
        std::os::unix::fs::symlink(&outside, jail.join("escape")).unwrap();
        let bound = jail.join("bound");
        fs::create_dir(&bound).unwrap();
        assert!(Command::new("mount")
            .arg("--bind")
            .arg(&outside)
            .arg(&bound)
            .status()
            .unwrap()
            .success());
        let mut mount = BindMount(bound.clone());

        // The next generation tears down the old jail first and stops at
        // the mount without entering it.
        assert!(scoped.start_paused(&prepared.instance).is_err());
        settle(scoped.as_ref(), &read_run(root, &prepared.instance));
        assert_eq!(
            fs::read(outside.join("sentinel")).unwrap(),
            b"outside the jail"
        );
        assert!(bound.join("sentinel").exists(), "the mount was removed");
        // The reap also refuses to cross it, and completes once it is gone.
        assert!(scoped.destroy(&prepared.instance).is_err());
        assert!(outside.join("sentinel").exists());
        // The detach moved the mount point with the instance directory.
        mount.0 = root
            .join(format!(".fc-reap-{}", prepared.instance.id))
            .join("j/firecracker/microvm/root/bound");
        assert!(mount.0.join("sentinel").exists());
        drop(mount);
        scoped.destroy(&prepared.instance).unwrap();
        assert!(!root
            .join(format!(".fc-reap-{}", prepared.instance.id))
            .exists());
        assert_eq!(
            fs::read(outside.join("sentinel")).unwrap(),
            b"outside the jail"
        );
        fs::remove_dir_all(outside).unwrap();
    }

    fn directory_cut(root: &Path, installation: Uuid, id: Uuid, operation: &str) {
        let owner = serde_json::from_reader(io::stdin().lock()).unwrap();
        let driver = driver(root, installation);
        let scoped = driver.for_supervisor(&owner);
        if matches!(operation, "pending" | "prepare" | "reserve") {
            scoped.prepare(id, &spec()).unwrap();
        } else {
            let prepared = driver
                .list()
                .unwrap()
                .into_iter()
                .find(|instance| instance.instance.id == id)
                .unwrap();
            scoped.destroy(&prepared.instance).unwrap();
        }
        panic!("process reached past the {operation} interruption");
    }

    fn crash_recovery(
        root: &Path,
        installation: Uuid,
        original: &FirecrackerDriver,
        owner: &SupervisorToken,
    ) {
        let cases = [
            ("intent", Some(LaunchCut::AfterIntent)),
            ("spawn", Some(LaunchCut::AfterSpawnBeforeProcessRecord)),
            ("identity", Some(LaunchCut::AfterIdentityBeforeExec)),
            ("jail", None),
            ("tap", None),
            ("engine", None),
            ("configured", None),
        ];
        for (stage, cut) in cases {
            eprintln!("Firecracker crash cut: {stage}");
            let scoped = original.for_supervisor(owner);
            let prepared = scoped.prepare(Uuid::new_v4(), &spec()).unwrap();
            let dir = root.join(prepared.instance.id.to_string());
            if let Some(cut) = cut {
                original.interrupt_next_launch(cut);
            } else {
                fs::write(dir.join("fixture-firecracker-cut"), stage).unwrap();
            }
            assert!(
                scoped.start_paused(&prepared.instance).is_err(),
                "cut {stage} must interrupt start"
            );
            drop(scoped);
            let reloaded = driver(root, installation);
            let scoped = reloaded.for_supervisor(owner);
            let run = read_run(root, &prepared.instance);
            await_condition("crash cut did not settle to a proven exit", || match scoped
                .force_stop(&run)
            {
                Ok(StopOutcome::Stopped | StopOutcome::ExitedUnverified) => Some(()),
                _ => None,
            });
            scoped.acknowledge_exit(&run).unwrap();
            scoped.destroy(&run.instance).unwrap();
            assert_removed(root, &run);
        }
    }

    struct Launcher(Child);

    impl Drop for Launcher {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    fn deadline(
        root: &Path,
        installation: Uuid,
        driver: &FirecrackerDriver,
        owner: &SupervisorToken,
    ) {
        let scoped = driver.for_supervisor(owner);
        let prepared = scoped.prepare(Uuid::new_v4(), &spec()).unwrap();
        let dir = root.join(prepared.instance.id.to_string());
        let park_exit = dir.join("fixture-watchdog-exit");
        fs::write(&park_exit, b"").unwrap();
        let mut child = Launcher(
            Command::new(env::current_exe().unwrap())
                .arg("fixture-daemon")
                .arg(root)
                .arg(installation.to_string())
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap(),
        );
        let input = child.0.stdin.as_mut().unwrap();
        serde_json::to_writer(&mut *input, &(owner, &prepared.instance)).unwrap();
        writeln!(input).unwrap();
        let output = child.0.stdout.take().unwrap();
        let mut ready = [PollFd::new(&output, PollFlags::IN)];
        let timeout = Timespec {
            tv_sec: 2 * LIMIT.as_secs() as i64,
            tv_nsec: 0,
        };
        assert_eq!(
            poll(&mut ready, Some(&timeout)).unwrap(),
            1,
            "launcher did not report readiness"
        );
        let mut reply = String::new();
        BufReader::new(output).read_line(&mut reply).unwrap();
        let due = Duration::from_nanos(
            reply
                .trim()
                .strip_prefix("running ")
                .unwrap()
                .parse()
                .unwrap(),
        );
        let run = read_run(root, &prepared.instance);
        let record: serde_json::Value = serde_json::from_slice(
            &fs::read(root.join(run.instance.id.to_string()).join("run.json")).unwrap(),
        )
        .unwrap();
        let pid =
            Pid::from_raw(i32::try_from(record["identity"]["pid"].as_i64().unwrap()).unwrap())
                .unwrap();
        let workload = pidfd_open(pid, PidfdFlags::empty()).unwrap();
        drop(child);
        let group = path("CNV_FC_CGROUP").join(format!("{}-{}", run.instance.id, run.generation));
        let now = || driver.continuous_now().unwrap().elapsed();
        let midpoint = due - Duration::from_secs(5);
        assert!(
            now() < midpoint,
            "launcher death was not before the deadline midpoint"
        );
        while now() < midpoint {
            assert!(
                !pidfd_ready(&workload, midpoint.saturating_sub(now())),
                "workload exited early after launcher death"
            );
        }
        // Check guest execution with time to retry a transient observation,
        // then leave the watchdog's lock alone around the expiry transition.
        loop {
            assert!(
                now() < due - driver.stop_bound(),
                "no running observation before deadline"
            );
            if scoped
                .observe(&run.instance)
                .is_ok_and(|state| state.state == VmState::Running)
            {
                break;
            }
            std::thread::park_timeout(Duration::from_millis(10));
        }
        while now() < due {
            let exited = pidfd_ready(&workload, due.saturating_sub(now()));
            assert!(!exited || now() >= due, "workload exited before deadline");
        }
        // Bound task containment, independently of unlinking cgroup files.
        while cgroup_populated(&group) {
            assert!(
                now() < due + driver.stop_bound(),
                "deadline left the workload alive beyond the driver stop bound"
            );
            std::thread::park_timeout(Duration::from_millis(5));
        }
        let physical = await_condition("driver did not recover containment after deadline", || {
            let state = scoped.observe(&run.instance).ok()?.state;
            matches!(state, VmState::Stopped | VmState::ExitedUnverified).then_some(state)
        });
        if physical == VmState::ExitedUnverified {
            // The cgroup proved the exit. A timed-out pause remains unverified.
            scoped.acknowledge_exit(&run).unwrap();
        }
        assert!(scoped.resume(&run).is_err());
        await_condition("watchdog did not park after guest containment", || {
            dir.join("fixture-watchdog-exit-parked")
                .exists()
                .then_some(())
        });
        assert_eq!(
            scoped.destroy(&run.instance),
            Err(DriverError::OutcomeUnknown(
                ErrorCode::CannotVerifyEmptyInstanceCgroup
            ))
        );
        assert!(dir.join("run.json").exists());
        fs::remove_file(park_exit).unwrap();
        scoped.destroy(&run.instance).unwrap();
        assert_removed(root, &run);
    }

    fn daemon(root: &Path, installation: Uuid) {
        let mut message = String::new();
        io::stdin().read_line(&mut message).unwrap();
        let (owner, handle): (SupervisorToken, InstanceHandle) =
            serde_json::from_str(&message).unwrap();
        let driver = driver(root, installation);
        let scoped = driver.for_supervisor(&owner);
        let run = scoped.start_paused(&handle).unwrap();
        arm(&*scoped, &run, LIMIT, 1);
        resume(&*scoped, &run);
        let prepared = driver
            .list()
            .unwrap()
            .into_iter()
            .find(|instance| instance.instance == handle)
            .unwrap();
        echo(&driver, &prepared);
        let due = scoped
            .continuous_now()
            .unwrap()
            .checked_add(Duration::from_secs(10))
            .unwrap();
        scoped.arm_deadline(&run, due, 2).unwrap();
        println!("running {}", due.elapsed().as_nanos());
        let _ = io::stdin().read_line(&mut String::new());
    }

    struct Fixture<'a> {
        root: &'a Path,
        installation: Uuid,
        driver: &'a FirecrackerDriver,
        owner: &'a SupervisorToken,
    }

    type Case = (&'static str, fn(&Fixture<'_>));
    const CASES: &[Case] = &[
        ("engine_refuses_unverified_executable", |f| {
            engine_refusal(f.root, f.installation, f.owner)
        }),
        ("jail_identity_range_policy", |f| {
            identity_range_policy(f.root, f.installation)
        }),
        ("failed_prepares_release_identity", |f| {
            failed_prepares_release_identity(f.root, f.installation, f.owner)
        }),
        ("rejects_untrusted_agent_socket", |f| {
            rejects_untrusted_agent_socket(f.root, f.driver, f.owner)
        }),
        ("retired_agent_handle_is_refused", |f| {
            retired_agent_handle_is_refused(f.root, f.driver, f.owner)
        }),
        ("identities_are_isolated", |f| {
            identities_are_isolated(f.root, f.installation, f.owner)
        }),
        ("jailed_lifecycle_and_network", |f| {
            lifecycle(f.root, f.driver, f.owner)
        }),
        ("isolation_positive_control", |f| {
            isolation_positive_control(f.root, f.driver, f.owner)
        }),
        ("shared_supervised_driver_conformance", |f| {
            let reopened = driver(f.root, f.installation);
            supervised_driver_conformance(f.driver, &reopened, Uuid::new_v4(), &spec(), *f.owner);
        }),
        ("crash_cut_cleanup", |f| {
            crash_recovery(f.root, f.installation, f.driver, f.owner)
        }),
        ("directory_transaction_recovery", |f| {
            directory_recovery(f.root, f.installation, f.driver, f.owner)
        }),
        ("directory_substitution_is_refused", |f| {
            directory_substitution(f.root, f.installation, f.driver, f.owner)
        }),
        ("jail_teardown_stays_inside_the_instance", |f| {
            jail_teardown_stays_inside(f.root, f.installation, f.driver, f.owner)
        }),
        ("watchdog_kill_contains_guest", |f| {
            watchdog_loss(f.root, f.driver, f.owner, false)
        }),
        ("watchdog_error_contains_guest", |f| {
            watchdog_loss(f.root, f.driver, f.owner, true)
        }),
        ("deadline_after_launcher_death", |f| {
            deadline(f.root, f.installation, f.driver, f.owner)
        }),
    ];

    pub fn main() {
        let args: Vec<_> = env::args_os().skip(1).collect();
        if let Some(result) = qemu::run_helper(&args) {
            process::exit(i32::from(result.is_err()));
        }
        if args.first().is_some_and(|value| value == "fixture-canary") {
            let server = TcpListener::bind("192.0.2.1:1024").unwrap();
            let mut output = io::stdout().lock();
            output.write_all(b"R").unwrap();
            output.flush().unwrap();
            let (mut client, _) = server.accept().unwrap();
            let mut confirmation = [0];
            client.read_exact(&mut confirmation).unwrap();
            assert_eq!(&confirmation, b"!");
            output.write_all(&confirmation).unwrap();
            output.flush().unwrap();
            return;
        }
        if args.first().is_some_and(|value| value == "--list") {
            for (name, _) in CASES {
                println!("{name}: test");
            }
            return;
        }
        if args.first().is_some_and(|value| value == "fixture-daemon") {
            daemon(
                Path::new(&args[1]),
                args[2].to_str().unwrap().parse().unwrap(),
            );
            return;
        }
        if args
            .first()
            .is_some_and(|value| value == "fixture-identity-policy")
        {
            identity_policy_in_child(
                Path::new(&args[1]),
                args[2].to_str().unwrap().parse().unwrap(),
            );
            return;
        }
        if args
            .first()
            .is_some_and(|value| value == "fixture-directory")
        {
            directory_cut(
                Path::new(&args[1]),
                args[2].to_str().unwrap().parse().unwrap(),
                args[3].to_str().unwrap().parse().unwrap(),
                args[4].to_str().unwrap(),
            );
            return;
        }
        if env::var_os("CNV_FC_STORE").is_none() {
            eprintln!("Firecracker KVM fixture requires CNV_FC_STORE from the hosted setup");
            process::exit(2);
        }
        if env::var("CNV_FC_FIXTURE_NS").as_deref() != Ok("1") {
            eprintln!("Firecracker KVM fixture requires CNV_FC_FIXTURE_NS from the Cargo runner");
            process::exit(2);
        }
        let canary = TcpListener::bind("192.0.2.1:1024").unwrap();
        let _positive_control = TcpStream::connect(canary.local_addr().unwrap()).unwrap();
        canary.accept().unwrap();
        let root = tempfile::Builder::new()
            .prefix("cf-")
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir_in("/var/lib")
            .unwrap();
        let installation = Uuid::new_v4();
        let driver = driver(root.path(), installation);
        let owner = SupervisorToken::issue();
        let fixture = Fixture {
            root: root.path(),
            installation,
            driver: &driver,
            owner: &owner,
        };
        let result = std::panic::catch_unwind(|| {
            for (name, run) in CASES {
                println!("Firecracker: {name}");
                run(&fixture);
                println!("Firecracker: {name} passed");
            }
        });
        if let Err(failure) = result {
            for entry in fs::read_dir(root.path()).unwrap().filter_map(Result::ok) {
                for log in ["firecracker.stderr", "serial.log"] {
                    if let Ok(bytes) = fs::read(entry.path().join(log)) {
                        let tail = &bytes[bytes.len().saturating_sub(8192)..];
                        eprintln!("{log}:\n{}", String::from_utf8_lossy(tail));
                    }
                }
            }
            let scoped = driver.for_supervisor(&owner);
            if let Ok(instances) = scoped.list() {
                for prepared in instances {
                    if let Ok(observed) = scoped.observe(&prepared.instance) {
                        if let Some(generation) = observed.generation {
                            let _ = scoped.force_stop(&RunRef {
                                instance: prepared.instance.clone(),
                                generation,
                            });
                        }
                    }
                    let _ = scoped.destroy(&prepared.instance);
                }
            }
            std::panic::resume_unwind(failure);
        }
    }
}

#[cfg(target_os = "linux")]
fn main() {
    native::main();
}
