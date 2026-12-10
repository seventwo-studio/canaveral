#[cfg(all(target_os = "macos", feature = "testing"))]
fn main() {
    match std::env::args().nth(1).as_deref() {
        Some("--list") => {
            println!("native_recovery_and_descriptor_cleanup: test");
            println!("native_launch_failure_permits_retry_and_destroy: test");
        }
        Some(arg) if arg.parse::<u32>().is_ok() => native::child(),
        _ => {
            native::launch_failure();
            native::run();
        }
    }
}

#[cfg(not(all(target_os = "macos", feature = "testing")))]
fn main() {}

#[cfg(all(target_os = "macos", feature = "testing"))]
mod native {
    use canaveral_vm::{
        apple::{AppleDriver, Backend, Channel, NativeBackend, Recovery},
        apple_protocol::{self, Frame, Reply, Request},
        Driver, DriverError, ErrorCode, InstanceHandle, RunRef, StopOutcome, VmState,
    };
    use serde_json::{json, Value};
    use std::{
        fs::{self, File, OpenOptions},
        io::{self, Read, Write},
        os::fd::AsRawFd,
        os::unix::fs::PermissionsExt,
        path::Path,
        thread,
        time::{Duration, Instant},
    };
    use uuid::Uuid;

    const BOUND: Duration = Duration::from_secs(3);
    /// Longer than the driver's per-request bound, so its exchange times out.
    const LATE: Duration = Duration::from_millis(2_300);

    /// What the fake helper does wrong on its first FIFO attachment.
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    enum Scenario {
        /// Answer the first observation with an invalid frame.
        Garble,
        /// Accept the first attach but acknowledge it only after the driver gave up.
        LoseAttachAck,
        /// Answer the first observation only after the driver gave up.
        SlowObserve,
    }

    impl Scenario {
        fn file(self) -> &'static str {
            match self {
                Self::Garble => "scenario-garble",
                Self::LoseAttachAck => "scenario-lose-attach-ack",
                Self::SlowObserve => "scenario-slow-observe",
            }
        }

        fn current() -> Self {
            [Self::LoseAttachAck, Self::SlowObserve]
                .into_iter()
                .find(|scenario| Path::new(scenario.file()).exists())
                .unwrap_or(Self::Garble)
        }
    }

    struct OwnedFixture<'a>(&'a NativeBackend, &'a RunRef);

    impl Drop for OwnedFixture<'_> {
        fn drop(&mut self) {
            self.0.release(self.1);
        }
    }

    fn call(channel: &mut dyn Channel, message: Request) -> Reply {
        let reply = channel
            .exchange(Frame { id: 8, message }, BOUND)
            .expect("fake helper reply");
        assert_eq!(reply.id, 8);
        reply.message
    }

    fn hello(channel: &mut dyn Channel) {
        assert_eq!(
            call(channel, Request::Hello { versions: vec![1] }),
            Reply::Hello { version: 1 }
        );
    }

    fn fd_count() -> usize {
        fs::read_dir("/dev/fd")
            .unwrap()
            .collect::<io::Result<Vec<_>>>()
            .unwrap()
            .len()
    }

    fn seed(path: &Path, run: &RunRef, spec: &Value) {
        // Seed daemon records from before the restart. A real prepare would
        // probe hypervisor support, which these child-process tests don't use.
        fs::write(
            path.join("owner.json"),
            json!({"instance": run.instance, "spec": spec}).to_string(),
        )
        .unwrap();
        fs::write(
            path.join("run.json"),
            json!({"reference": run, "supervised": true, "state": VmState::Paused}).to_string(),
        )
        .unwrap();
    }

    fn golden_spec() -> Value {
        let golden: Value = serde_json::from_str(include_str!("apple-protocol-v1.json")).unwrap();
        golden["requests"][2]["message"]["body"]["spec"].clone()
    }

    /// A helper that cannot be spawned leaves explicit proof that the
    /// generation never ran, so retry and destroy need no helper identity.
    pub fn launch_failure() {
        let root = tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir()
            .unwrap();
        let invalid = root.path().join("not-executable");
        fs::write(&invalid, b"#!/bin/sh\n").unwrap();
        fs::set_permissions(&invalid, fs::Permissions::from_mode(0o600)).unwrap();
        let spec = golden_spec();
        for helper in [root.path().join("missing-helper"), invalid] {
            let backend = NativeBackend::new(helper)
                .unwrap()
                .with_test_boot_session(Uuid::new_v4())
                .with_reconnect_grace(BOUND)
                .unwrap();
            let installation = Uuid::new_v4();
            let driver = AppleDriver::new(root.path().to_owned(), installation, backend).unwrap();
            let instance = InstanceHandle::issue(installation, Uuid::new_v4());
            let directory = root.path().join(instance.id.to_string());
            fs::create_dir(&directory).unwrap();
            fs::write(
                directory.join("owner.json"),
                json!({"instance": instance, "spec": spec}).to_string(),
            )
            .unwrap();
            let refused = Err(DriverError::Failed(ErrorCode::CannotLaunchWatchdog));
            assert_eq!(driver.start(&instance), refused);
            assert!(!directory.join("helper-process.json").exists());
            // Same boot session: only the launch-failure record proves the stop.
            assert_eq!(driver.observe(&instance).unwrap().state, VmState::Stopped);
            assert_eq!(driver.start_paused(&instance), refused);
            assert_eq!(driver.start(&instance), refused);
            driver.destroy(&instance).unwrap();
            assert!(!directory.exists());
        }
    }

    pub fn run() {
        let root = tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir()
            .unwrap();
        let executable = std::env::current_exe().unwrap();
        let boot = Uuid::new_v4();
        let backend = NativeBackend::new(executable.clone())
            .unwrap()
            .with_test_boot_session(boot)
            .with_reconnect_grace(BOUND)
            .unwrap();
        let successor = NativeBackend::new(executable.clone())
            .unwrap()
            .with_test_boot_session(boot);
        let rebooted = NativeBackend::new(executable)
            .unwrap()
            .with_test_boot_session(Uuid::new_v4());
        let instance = InstanceHandle::issue(Uuid::new_v4(), Uuid::new_v4());
        let recovered = AppleDriver::new(
            root.path().to_owned(),
            instance.installation,
            successor.clone(),
        )
        .unwrap();
        let spec = golden_spec();

        // Hold one intentionally inheritable FD. The helper must never see it.
        let guard = File::create(root.path().join("host-only")).unwrap();
        // SAFETY: fcntl duplicates our open descriptor and returns a new owned fd.
        let inherited = unsafe { libc::fcntl(guard.as_raw_fd(), libc::F_DUPFD, 100) };
        assert!(inherited >= 100);
        use std::os::fd::FromRawFd;
        // SAFETY: inherited is a successful duplicate and is owned by this test.
        let _owned = unsafe { File::from_raw_fd(inherited) };
        let baseline = fd_count();

        for (scenario, hang) in [
            (Scenario::Garble, false),
            (Scenario::Garble, false),
            (Scenario::LoseAttachAck, false),
            (Scenario::SlowObserve, false),
            (Scenario::Garble, true),
        ] {
            let run = RunRef {
                instance: InstanceHandle::issue(instance.installation, Uuid::new_v4()),
                generation: Uuid::new_v4(),
            };
            let directory = root.path().join(run.instance.id.to_string());
            fs::create_dir(&directory).unwrap();
            let path = directory.as_path();
            seed(path, &run, &spec);
            assert!(!successor.stopped_proof(&run, path).unwrap());
            assert!(!rebooted.stopped_proof(&run, path).unwrap());
            fs::write(path.join("fd-to-check"), inherited.to_string()).unwrap();
            fs::write(path.join(scenario.file()), []).unwrap();
            if hang {
                fs::write(path.join("hang-stop"), []).unwrap();
            }
            let mut original = backend.launch(&run, path).unwrap();
            let _fixture = OwnedFixture(&backend, &run);
            hello(&mut *original);
            assert!(rebooted.stopped_proof(&run, path).unwrap());
            assert!(path.join("helper-process.json").is_file());
            // The fake helper treats this as the loss of its parent.
            assert_eq!(
                call(&mut *original, Request::Pause { run: run.clone() }),
                Reply::Ack
            );
            // The first attachment or the request after it fails on this side
            // while the helper stays attached to this live process.
            assert!(matches!(
                recovered.observe(&run.instance),
                Err(DriverError::OutcomeUnknown(_))
            ));
            if scenario == Scenario::LoseAttachAck {
                // Another process holding the current ticket cannot take over
                // from the live attached parent.
                assert_eq!(
                    foreign_attach(path, &run),
                    Reply::Error(DriverError::Refused(ErrorCode::InstanceNotOwned))
                );
                // The same parent re-attaches and regains observation.
                assert_eq!(
                    recovered.observe(&run.instance).unwrap().state,
                    VmState::Paused
                );
            }
            // force_stop re-attaches after the invalidated channel.
            if hang {
                assert_eq!(
                    recovered.force_stop(&run),
                    Err(DriverError::OutcomeUnknown(
                        ErrorCode::RunContainmentUnverified
                    ))
                );
                assert!(!successor.stopped_proof(&run, path).unwrap());
            } else {
                assert_eq!(recovered.force_stop(&run).unwrap(), StopOutcome::Stopped);
                assert!(successor.stopped_proof(&run, path).unwrap());
                recovered.destroy(&run.instance).unwrap();
                assert!(!path.exists());
            }
            let ceiling = Instant::now() + BOUND;
            while !original.reaped().unwrap() {
                assert!(Instant::now() < ceiling, "fake child did not exit");
                thread::yield_now();
            }
            drop(original);
            backend.release(&run);
            let ceiling = Instant::now() + BOUND;
            while fd_count() > baseline {
                assert!(Instant::now() < ceiling, "control descriptors leaked");
                thread::yield_now();
            }
        }

        let directory = tempfile::tempdir_in(root.path()).unwrap();
        let run = RunRef {
            instance,
            generation: Uuid::new_v4(),
        };
        fs::write(directory.path().join("fd-to-check"), inherited.to_string()).unwrap();
        let mut channel = backend.launch(&run, directory.path()).unwrap();
        let _fixture = OwnedFixture(&backend, &run);
        hello(&mut *channel);
        assert!(channel.terminate(BOUND).unwrap());
        assert!(matches!(
            successor.recover(&run, directory.path()),
            Ok(Recovery::Reaped)
        ));
        assert!(!successor.stopped_proof(&run, directory.path()).unwrap());
        assert!(!successor.helper_exit_proves_containment());
        drop(channel);
        backend.release(&run);
    }

    /// Present the current ticket from a different parent process ID.
    fn foreign_attach(directory: &Path, run: &RunRef) -> Reply {
        let record: Value =
            serde_json::from_slice(&fs::read(directory.join("attach.json")).unwrap()).unwrap();
        let ticket: Uuid = record["ticket"].as_str().unwrap().parse().unwrap();
        let mut input = fifo(directory.join("attach.in"));
        let mut output = fifo(directory.join("attach.out"));
        let id = u64::MAX;
        apple_protocol::write(
            &mut input,
            &Frame {
                id,
                message: Request::Attach {
                    run: run.clone(),
                    ticket,
                    parent_pid: 1,
                },
            },
        )
        .unwrap();
        loop {
            // Skip the late acknowledgement of the abandoned attach.
            let reply: Frame<Reply> = apple_protocol::read(&mut output).unwrap();
            if reply.id == id {
                return reply.message;
            }
        }
    }

    fn fifo(name: impl AsRef<Path>) -> File {
        OpenOptions::new()
            .read(true)
            .write(true)
            .open(name)
            .unwrap()
    }

    fn respond(output: impl Write, id: u64, message: Reply) {
        apple_protocol::write(output, &Frame { id, message }).unwrap();
    }

    fn next(input: impl Read) -> Frame<Request> {
        apple_protocol::read(input).unwrap()
    }

    /// Mirrors the Swift helper's attachment rules: after parent loss any
    /// parent may attach within the grace period; while attached over the
    /// FIFOs only the same parent may attach again. Both need the current
    /// ticket, which rotates on every accepted attachment.
    struct Attachment {
        parent_lost: bool,
        detach_until: Option<Instant>,
        over_fifo: bool,
        watched: u32,
        negotiated: bool,
    }

    impl Attachment {
        fn admits(&self, run: &RunRef, attach: &Request) -> bool {
            let Request::Attach {
                run: presented,
                ticket,
                parent_pid,
            } = attach
            else {
                return false;
            };
            let record: Value = serde_json::from_slice(&fs::read("attach.json").unwrap()).unwrap();
            let admitted = if self.parent_lost {
                self.detach_until.is_some_and(|end| Instant::now() < end)
            } else {
                self.over_fifo && *parent_pid == self.watched
            };
            admitted && presented == run && record["ticket"] == ticket.to_string()
        }

        fn attach(&mut self, parent: u32) {
            let mut record: Value =
                serde_json::from_slice(&fs::read("attach.json").unwrap()).unwrap();
            record["ticket"] = json!(Uuid::new_v4());
            fs::write("next-attach.json", record.to_string()).unwrap();
            fs::rename("next-attach.json", "attach.json").unwrap();
            self.parent_lost = false;
            self.detach_until = None;
            self.over_fifo = true;
            self.watched = parent;
            self.negotiated = false;
        }
    }

    pub fn child() {
        let fd: i32 = fs::read_to_string("fd-to-check").unwrap().parse().unwrap();
        // SAFETY: fcntl only inspects the designated descriptor number.
        assert_eq!(unsafe { libc::fcntl(fd, libc::F_GETFD) }, -1);
        let parent: u32 = std::env::args().nth(1).unwrap().parse().unwrap();
        let grace = {
            let record: Value = serde_json::from_slice(&fs::read("attach.json").unwrap()).unwrap();
            Duration::from_nanos(record["grace_nanos"].as_u64().unwrap())
        };
        let scenario = Scenario::current();
        let hello = next(io::stdin().lock());
        assert!(matches!(hello.message, Request::Hello { .. }));
        respond(io::stdout().lock(), hello.id, Reply::Hello { version: 1 });
        let pause = next(io::stdin().lock());
        let Request::Pause { run } = pause.message else {
            panic!("expected detach trigger")
        };
        respond(io::stdout().lock(), pause.id, Reply::Ack);
        let mut state = Attachment {
            parent_lost: true,
            detach_until: Some(Instant::now() + grace),
            over_fifo: false,
            watched: parent,
            negotiated: false,
        };

        let mut input = fifo("attach.in");
        let mut output = fifo("attach.out");
        let (mut attaches, mut observes) = (0, 0);
        loop {
            let request = next(&mut input);
            let reply = match &request.message {
                Request::Attach { parent_pid, .. } => {
                    if state.admits(&run, &request.message) {
                        state.attach(*parent_pid);
                        attaches += 1;
                        if scenario == Scenario::LoseAttachAck && attaches == 1 {
                            thread::sleep(LATE);
                        }
                        Reply::Ack
                    } else {
                        Reply::Error(DriverError::Refused(ErrorCode::InstanceNotOwned))
                    }
                }
                Request::Hello { .. } => {
                    state.negotiated = true;
                    Reply::Hello { version: 1 }
                }
                _ if !state.negotiated => Reply::Unknown,
                _ if state.parent_lost => {
                    Reply::Error(DriverError::Refused(ErrorCode::InstanceStopIsInProgress))
                }
                Request::Observe { run: observed } if *observed == run => {
                    observes += 1;
                    if observes == 1 && scenario == Scenario::Garble {
                        output.write_all(&[0, 0, 0, 0]).unwrap();
                        continue;
                    }
                    if observes == 1 && scenario == Scenario::SlowObserve {
                        thread::sleep(LATE);
                    }
                    Reply::Observed(canaveral_vm::Observation::new(
                        VmState::Paused,
                        Some(run.generation),
                    ))
                }
                Request::Stop { run: stopped } if *stopped == run => {
                    if Path::new("hang-stop").exists() {
                        let _ = next(&mut input);
                        return;
                    }
                    fs::write(
                        Path::new("framework-stopped.json"),
                        serde_json::to_vec(&run.generation).unwrap(),
                    )
                    .unwrap();
                    respond(
                        &mut output,
                        request.id,
                        Reply::Stopped {
                            generation: run.generation,
                            outcome: StopOutcome::Stopped,
                        },
                    );
                    return;
                }
                _ => Reply::Error(DriverError::Refused(ErrorCode::StaleRun)),
            };
            respond(&mut output, request.id, reply);
        }
    }
}
