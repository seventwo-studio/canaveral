#[cfg(all(target_os = "macos", feature = "testing"))]
fn main() {
    match std::env::args().nth(1).as_deref() {
        Some("--list") => {
            println!("native_recovery_and_descriptor_cleanup: test");
            println!("native_launch_failure_permits_retry_and_destroy: test");
            println!("native_reaped_unrequested_helper_never_ran: test");
            println!("native_accepted_attach_revokes_the_previous_channel: test");
            println!("native_revoked_channel_never_signals_the_helper: test");
        }
        Some(arg) if arg.parse::<u32>().is_ok() => native::child(),
        _ => {
            native::launch_failure();
            native::reaped_unrequested_helper();
            native::revocation();
            native::revoked_channel();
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
        apple_protocol::{self, Frame, Reply, Request, FIFO_FRAME_LIMIT},
        Driver, DriverError, ErrorCode, InstanceHandle, RunRef, StopOutcome, VmState,
    };
    use serde_json::{json, Value};
    use std::{
        fs::{self, DirBuilder, File, OpenOptions},
        io::{self, Read, Write},
        os::fd::AsRawFd,
        os::unix::fs::{DirBuilderExt, PermissionsExt},
        path::{Path, PathBuf},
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
        /// Answer the first observation with another request's ID.
        WrongReplyId,
        /// No fault: the test attaches several controllers in turn.
        Revocation,
    }

    impl Scenario {
        fn file(self) -> &'static str {
            match self {
                Self::Garble => "scenario-garble",
                Self::LoseAttachAck => "scenario-lose-attach-ack",
                Self::SlowObserve => "scenario-slow-observe",
                Self::WrongReplyId => "scenario-wrong-reply-id",
                Self::Revocation => "scenario-revocation",
            }
        }

        fn current() -> Self {
            [
                Self::LoseAttachAck,
                Self::SlowObserve,
                Self::WrongReplyId,
                Self::Revocation,
            ]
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
            .exchange(
                Frame {
                    id: 8,
                    session: None,
                    message,
                },
                BOUND,
            )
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

    /// Instance directories are owner-only, as `prepare` creates them; the
    /// helper and the backend refuse FIFOs in anything wider.
    fn private_dir(path: &Path) {
        DirBuilder::new().mode(0o700).create(path).unwrap();
    }

    fn private_root() -> tempfile::TempDir {
        tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir()
            .unwrap()
    }

    fn golden_spec() -> Value {
        let golden: Value = serde_json::from_str(include_str!("apple-protocol-v1.json")).unwrap();
        golden["requests"][2]["message"]["body"]["spec"].clone()
    }

    /// A helper that cannot be spawned leaves explicit proof that the
    /// generation never ran, so retry and destroy need no helper identity.
    pub fn launch_failure() {
        let root = private_root();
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
            private_dir(&directory);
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

    /// A helper that started but was killed and reaped before any request
    /// reached it never ran the generation: the helper creates a guest only
    /// on `configure` (asserted by the Swift helper tests). Its identity
    /// record cannot be written here, so the backend abandons the child.
    /// Separately, a group-accessible instance directory is refused before
    /// any helper is spawned.
    pub fn reaped_unrequested_helper() {
        let root = private_root();
        let executable = std::env::current_exe().unwrap();
        let backend = NativeBackend::new(executable)
            .unwrap()
            .with_test_boot_session(Uuid::new_v4())
            .with_reconnect_grace(BOUND)
            .unwrap();
        let installation = Uuid::new_v4();
        let driver = AppleDriver::new(root.path().to_owned(), installation, backend).unwrap();
        let spec = golden_spec();
        let prepare = |mode: u32| {
            let instance = InstanceHandle::issue(installation, Uuid::new_v4());
            let directory = root.path().join(instance.id.to_string());
            private_dir(&directory);
            fs::write(
                directory.join("owner.json"),
                json!({"instance": instance, "spec": spec}).to_string(),
            )
            .unwrap();
            fs::set_permissions(&directory, fs::Permissions::from_mode(mode)).unwrap();
            (instance, directory)
        };
        let run_state = |directory: &PathBuf| -> Value {
            serde_json::from_slice(&fs::read(directory.join("run.json")).unwrap()).unwrap()
        };

        let (instance, directory) = prepare(0o700);
        // The identity record path is occupied, so recording it fails after
        // the child was spawned and before any request was written.
        fs::create_dir(directory.join("helper-process.json")).unwrap();
        fs::write(directory.join("fd-to-check"), "-1").unwrap();
        let refused = Err(DriverError::Failed(ErrorCode::CannotLaunchWatchdog));
        assert_eq!(driver.start_paused(&instance), refused);
        let run = run_state(&directory);
        assert_eq!(run["state"], json!(VmState::Stopped));
        assert_eq!(run["never_launched"], json!(true));
        // Same boot session: only the never-launched record proves the stop.
        assert_eq!(driver.observe(&instance).unwrap().state, VmState::Stopped);
        driver.destroy(&instance).unwrap();
        assert!(!directory.exists());

        let (instance, directory) = prepare(0o750);
        let refused = Err(DriverError::Failed(
            ErrorCode::StateDirectoryMustBeOwnerOnly,
        ));
        assert_eq!(driver.start_paused(&instance), refused);
        assert!(!directory.join("attach.json").exists());
        assert!(!directory.join("attach.in").exists());
        assert!(!directory.join("helper-process.json").exists());
        assert_eq!(driver.observe(&instance).unwrap().state, VmState::Stopped);
    }

    /// Launch the fake helper, then make it lose its parent so that it
    /// accepts attachments over its FIFOs.
    fn detached_helper(
        backend: &NativeBackend,
        root: &Path,
        installation: Uuid,
        scenario: Scenario,
    ) -> (RunRef, PathBuf, Box<dyn Channel>) {
        let run = RunRef {
            instance: InstanceHandle::issue(installation, Uuid::new_v4()),
            generation: Uuid::new_v4(),
        };
        let directory = root.join(run.instance.id.to_string());
        private_dir(&directory);
        seed(&directory, &run, &golden_spec());
        fs::write(directory.join("fd-to-check"), "-1").unwrap();
        fs::write(directory.join(scenario.file()), []).unwrap();
        let mut original = backend.launch(&run, &directory).unwrap();
        hello(&mut *original);
        assert_eq!(
            call(&mut *original, Request::Pause { run: run.clone() }),
            Reply::Ack
        );
        (run, directory, original)
    }

    /// An accepted attach revokes the previous controller: the helper refuses
    /// the old session, and the superseded channel object in this process is
    /// poisoned so it cannot write again. The PID every caller presents here
    /// is this process's real one; it is not what decides admission.
    pub fn revocation() {
        let root = private_root();
        let executable = std::env::current_exe().unwrap();
        let boot = Uuid::new_v4();
        let launcher = NativeBackend::new(executable.clone())
            .unwrap()
            .with_test_boot_session(boot)
            .with_reconnect_grace(BOUND)
            .unwrap();
        let first_backend = NativeBackend::new(executable.clone())
            .unwrap()
            .with_test_boot_session(boot);
        let second_backend = NativeBackend::new(executable)
            .unwrap()
            .with_test_boot_session(boot);
        let installation = Uuid::new_v4();
        let (run, directory, mut original) =
            detached_helper(&launcher, root.path(), installation, Scenario::Revocation);
        let _fixture = OwnedFixture(&launcher, &run);
        let path = directory.as_path();
        let first =
            AppleDriver::new(root.path().to_owned(), installation, first_backend.clone()).unwrap();
        let second =
            AppleDriver::new(root.path().to_owned(), installation, second_backend.clone()).unwrap();
        let not_owned = Reply::Error(DriverError::Refused(ErrorCode::InstanceNotOwned));
        let observe = Request::Observe { run: run.clone() };

        // The first driver attaches and controls the helper.
        assert_eq!(first.observe(&run.instance).unwrap().state, VmState::Paused);
        // A writer holding the current ticket attaches: the first driver's
        // session is revoked and its next request is refused by the helper.
        let raw = raw_attach(path, &run);
        assert_eq!(
            raw_exchange(path, Some(raw), Request::Hello { versions: vec![1] }),
            Reply::Hello { version: 1 }
        );
        assert!(matches!(
            raw_exchange(path, Some(raw), observe.clone()),
            Reply::Observed(_)
        ));
        assert_eq!(
            first.observe(&run.instance),
            Err(DriverError::Refused(ErrorCode::InstanceNotOwned))
        );
        // A request without the session is refused as well.
        assert_eq!(raw_exchange(path, None, observe.clone()), not_owned);
        // A second driver attaching revokes the previous controller.
        assert_eq!(
            second.observe(&run.instance).unwrap().state,
            VmState::Paused
        );
        assert_eq!(raw_exchange(path, Some(raw), observe.clone()), not_owned);
        let Ok(Recovery::Connected(mut superseded)) = second_backend.recover(&run, path) else {
            panic!("the second driver keeps its attached channel")
        };
        // The first driver re-attaches. The second driver's channel object is
        // poisoned in this process and refuses to write at all.
        assert_eq!(first.observe(&run.instance).unwrap().state, VmState::Paused);
        assert!(superseded.broken());
        assert!(superseded
            .exchange(
                Frame {
                    id: 8,
                    session: None,
                    message: observe.clone(),
                },
                BOUND,
            )
            .is_err());
        drop(superseded);
        second_backend.release(&run);
        assert_eq!(first.force_stop(&run).unwrap(), StopOutcome::Stopped);
        let ceiling = Instant::now() + BOUND;
        while !original.reaped().unwrap() {
            assert!(Instant::now() < ceiling, "fake child did not exit");
            thread::yield_now();
        }
        first_backend.release(&run);
    }

    /// A controller whose session another attach revoked no longer owns the
    /// run. Its stop, pause and destroy are refused as not owned, and it
    /// never signals the helper: the other controller keeps control. A stop
    /// whose refusal is lost times out, and with the ticket rotated the
    /// driver has no evidence of control, so it reports an unknown outcome
    /// and still leaves the helper alone. Only a later attach with the
    /// current ticket makes it the controller again.
    pub fn revoked_channel() {
        let root = private_root();
        let executable = std::env::current_exe().unwrap();
        let boot = Uuid::new_v4();
        let launcher = NativeBackend::new(executable.clone())
            .unwrap()
            .with_test_boot_session(boot)
            .with_reconnect_grace(BOUND)
            .unwrap();
        let backend = NativeBackend::new(executable)
            .unwrap()
            .with_test_boot_session(boot);
        let installation = Uuid::new_v4();
        let (run, directory, mut original) =
            detached_helper(&launcher, root.path(), installation, Scenario::Revocation);
        let _fixture = OwnedFixture(&launcher, &run);
        let path = directory.as_path();
        let driver =
            AppleDriver::new(root.path().to_owned(), installation, backend.clone()).unwrap();
        let not_owned = DriverError::Refused(ErrorCode::InstanceNotOwned);
        let observe = Request::Observe { run: run.clone() };
        let run_file = || fs::read(path.join("run.json")).unwrap();
        let recorded = run_file();
        // The driver attaches, then a writer with the current ticket revokes it.
        let revoke = || {
            assert_eq!(
                driver.observe(&run.instance).unwrap().state,
                VmState::Paused
            );
            let raw = raw_attach(path, &run);
            assert_eq!(
                raw_exchange(path, Some(raw), Request::Hello { versions: vec![1] }),
                Reply::Hello { version: 1 }
            );
            raw
        };
        let mut untouched = |raw: Uuid| {
            assert!(!original.reaped().unwrap(), "the helper was signalled");
            assert!(matches!(
                raw_exchange(path, Some(raw), observe.clone()),
                Reply::Observed(_)
            ));
            assert_eq!(run_file(), recorded);
            assert!(path.is_dir());
        };

        let raw = revoke();
        assert_eq!(driver.force_stop(&run), Err(not_owned));
        untouched(raw);
        let raw = revoke();
        assert_eq!(driver.pause(&run), Err(not_owned));
        untouched(raw);
        let raw = revoke();
        assert_eq!(driver.destroy(&run.instance), Err(not_owned));
        untouched(raw);
        let raw = revoke();
        fs::write(path.join("mute-stale"), []).unwrap();
        assert_eq!(
            driver.force_stop(&run),
            Err(DriverError::OutcomeUnknown(
                ErrorCode::CannotVerifyWorkloadStop
            ))
        );
        fs::remove_file(path.join("mute-stale")).unwrap();
        untouched(raw);

        // Attaching with the current ticket makes the driver the controller.
        assert_eq!(driver.force_stop(&run).unwrap(), StopOutcome::Stopped);
        let ceiling = Instant::now() + BOUND;
        while !original.reaped().unwrap() {
            assert!(Instant::now() < ceiling, "fake child did not exit");
            thread::yield_now();
        }
        backend.release(&run);
    }

    pub fn run() {
        let root = private_root();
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
            (Scenario::WrongReplyId, false),
            (Scenario::Garble, true),
        ] {
            let run = RunRef {
                instance: InstanceHandle::issue(instance.installation, Uuid::new_v4()),
                generation: Uuid::new_v4(),
            };
            let directory = root.path().join(run.instance.id.to_string());
            private_dir(&directory);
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
                // The same parent re-attaches with the rotated ticket, which
                // replaces the session of the lost acknowledgement.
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

        let directory = tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir_in(root.path())
            .unwrap();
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

    /// Attach over the FIFOs with the current ticket and this process's PID.
    fn raw_attach(directory: &Path, run: &RunRef) -> Uuid {
        let record: Value =
            serde_json::from_slice(&fs::read(directory.join("attach.json")).unwrap()).unwrap();
        let ticket: Uuid = record["ticket"].as_str().unwrap().parse().unwrap();
        let attach = Request::Attach {
            run: run.clone(),
            ticket,
            parent_pid: std::process::id(),
        };
        let Reply::Attached { session } = raw_exchange(directory, None, attach.clone()) else {
            panic!("attach with the current ticket was refused")
        };
        // The ticket rotated; replaying it is refused.
        assert_eq!(
            raw_exchange(directory, None, attach),
            Reply::Error(DriverError::Refused(ErrorCode::InstanceNotOwned))
        );
        session
    }

    fn raw_exchange(directory: &Path, session: Option<Uuid>, message: Request) -> Reply {
        let mut input = fifo(directory.join("attach.in"));
        let mut output = fifo(directory.join("attach.out"));
        let id = Uuid::new_v4().as_u64_pair().0;
        apple_protocol::write_limited(
            &mut input,
            &Frame {
                id,
                session,
                message,
            },
            FIFO_FRAME_LIMIT,
        )
        .unwrap();
        loop {
            let reply: Frame<Reply> = apple_protocol::read_limited(&mut output, FIFO_FRAME_LIMIT)
                .expect("fake helper reply");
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
        apple_protocol::write(
            output,
            &Frame {
                id,
                session: None,
                message,
            },
        )
        .unwrap();
    }

    fn next(input: impl Read) -> Frame<Request> {
        apple_protocol::read(input).unwrap()
    }

    fn respond_fifo(output: impl Write, id: u64, message: Reply) {
        apple_protocol::write_limited(
            output,
            &Frame {
                id,
                session: None,
                message,
            },
            FIFO_FRAME_LIMIT,
        )
        .unwrap();
    }

    fn next_fifo(input: impl Read) -> Frame<Request> {
        apple_protocol::read_limited(input, FIFO_FRAME_LIMIT).unwrap()
    }

    /// Mirrors the Swift helper's attachment rules. The capability is the
    /// current ticket, which rotates on every accepted attachment. After
    /// parent loss an attach is admitted within the grace period; while
    /// attached, an attach naming the watched PID is admitted. The PID is not
    /// authenticated and only keeps honest callers apart. Every accepted
    /// attach issues a new session and every later request must carry it, so
    /// the previous channel is revoked.
    struct Attachment {
        parent_lost: bool,
        detach_until: Option<Instant>,
        session: Option<Uuid>,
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
                self.session.is_some() && *parent_pid == self.watched
            };
            admitted && presented == run && record["ticket"] == ticket.to_string()
        }

        fn attach(&mut self, parent: u32) -> Uuid {
            let mut record: Value =
                serde_json::from_slice(&fs::read("attach.json").unwrap()).unwrap();
            record["ticket"] = json!(Uuid::new_v4());
            fs::write("next-attach.json", record.to_string()).unwrap();
            fs::rename("next-attach.json", "attach.json").unwrap();
            let session = Uuid::new_v4();
            self.parent_lost = false;
            self.detach_until = None;
            self.session = Some(session);
            self.watched = parent;
            self.negotiated = false;
            session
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
            session: None,
            watched: parent,
            negotiated: false,
        };

        let mut input = fifo("attach.in");
        let mut output = fifo("attach.out");
        let (mut attaches, mut observes) = (0, 0);
        loop {
            let request = next_fifo(&mut input);
            let reply = match &request.message {
                Request::Attach { parent_pid, .. } => {
                    if state.admits(&run, &request.message) {
                        let session = state.attach(*parent_pid);
                        attaches += 1;
                        if scenario == Scenario::LoseAttachAck && attaches == 1 {
                            thread::sleep(LATE);
                        }
                        Reply::Attached { session }
                    } else {
                        Reply::Error(DriverError::Refused(ErrorCode::InstanceNotOwned))
                    }
                }
                // Only the latest attachment's session controls the helper.
                // With `mute-stale`, the refusal is lost, as when another
                // controller's exchange consumed it.
                _ if state.session.is_none() || request.session != state.session => {
                    if Path::new("mute-stale").exists() {
                        continue;
                    }
                    Reply::Error(DriverError::Refused(ErrorCode::InstanceNotOwned))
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
                    if observes == 1 && scenario == Scenario::WrongReplyId {
                        respond_fifo(
                            &mut output,
                            request.id ^ 1,
                            Reply::Observed(canaveral_vm::Observation::new(
                                VmState::Paused,
                                Some(run.generation),
                            )),
                        );
                        continue;
                    }
                    Reply::Observed(canaveral_vm::Observation::new(
                        VmState::Paused,
                        Some(run.generation),
                    ))
                }
                Request::Stop { run: stopped } if *stopped == run => {
                    if Path::new("hang-stop").exists() {
                        let _ = next_fifo(&mut input);
                        return;
                    }
                    fs::write(
                        Path::new("framework-stopped.json"),
                        serde_json::to_vec(&run.generation).unwrap(),
                    )
                    .unwrap();
                    respond_fifo(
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
            respond_fifo(&mut output, request.id, reply);
        }
    }
}
