#[cfg(all(target_os = "macos", feature = "testing"))]
fn main() {
    match std::env::args().nth(1).as_deref() {
        Some("--list") => {
            println!("native_failed_cleanups_share_one_reaper: test");
            println!("native_stale_helper_cannot_prove_a_later_generation: test");
            println!("native_unverifiable_previous_helper_refuses_relaunch: test");
            println!("native_stale_helper_cannot_replace_a_later_generations_proof: test");
            println!("native_legacy_stop_proof_is_reported_until_a_reboot: test");
            println!("native_upgrade_preflight_reports_every_instance: test");
            println!("native_reboot_recovery_admission_matches_observation: test");
            println!("native_unreadable_boot_id_refuses_recovery: test");
            println!("native_recovery_and_descriptor_cleanup: test");
            println!("native_control_state_transitions: test");
            println!("native_broken_stdio_recovers_over_fifos: test");
            println!("native_launch_failure_permits_retry_and_destroy: test");
            println!("native_reaped_unrequested_helper_never_ran: test");
            println!("native_protected_legacy_helper_is_ended_unconfigured: test");
            println!("native_accepted_attach_revokes_the_previous_channel: test");
            println!("native_revoked_channel_never_signals_the_helper: test");
        }
        Some(arg) if arg.parse::<u32>().is_ok() => native::child(),
        _ => {
            // First, while no other test's threads are winding down.
            native::shared_reaper();
            native::stale_helper();
            native::stale_proof();
            native::unverifiable_helper();
            native::legacy_stop_proof();
            native::upgrade_preflight_scan();
            native::reboot_recovery_table();
            native::unreadable_boot_id();
            native::launch_failure();
            native::reaped_unrequested_helper();
            native::protected_legacy_helper();
            native::revocation();
            native::revoked_channel();
            native::control_state_transitions();
            native::broken_stdio_recovers();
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
        testing::verify_supervisor,
        Driver, DriverError, ErrorCode, InstanceHandle, Observation, RunRef, StopOutcome,
        SupervisorToken, VmState,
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

    /// What the fake helper does wrong on its first FIFO attachment.
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    enum Scenario {
        /// Answer the first observation with an invalid frame.
        Garble,
        /// Accept the first attach and lose its acknowledgement.
        LoseAttachAck,
        /// Hold the first observation reply until the next attach.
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
                    owner: None,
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

    /// Configure the fake helper over standard I/O. Like the shipped helper,
    /// it opens its attach FIFOs only after configuration.
    fn configure(channel: &mut dyn Channel, run: &RunRef) {
        assert_eq!(
            call(
                channel,
                Request::Configure {
                    run: run.clone(),
                    spec: Box::new(serde_json::from_value(golden_spec()).unwrap()),
                    supervised: true,
                    supervisor_verifier: None,
                },
            ),
            Reply::Ack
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

    /// The protected-run token and its verifier from the v2 wire fixture.
    fn golden_owner() -> (SupervisorToken, Value) {
        let golden: Value = serde_json::from_str(include_str!("apple-protocol-v2.json")).unwrap();
        let configure = &golden["requests"][2];
        (
            serde_json::from_value(configure["owner"].clone()).unwrap(),
            configure["message"]["body"]["supervisor_verifier"].clone(),
        )
    }

    /// Mark a seeded instance protected, as `for_supervisor` prepares it, and
    /// tell the fake helper which verifier it was configured with.
    fn protect(path: &Path, verifier: &Value) {
        let mut owner: Value =
            serde_json::from_slice(&fs::read(path.join("owner.json")).unwrap()).unwrap();
        owner["supervisor_verifier"] = verifier.clone();
        fs::write(
            path.join("owner.json"),
            json!({ "protected_owner_v1": owner }).to_string(),
        )
        .unwrap();
        fs::write(path.join("fixture-verifier"), verifier.to_string()).unwrap();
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
                .with_test_boot_session(Uuid::new_v4());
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

    /// A helper that exited and was reaped before any request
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
            .with_test_boot_session(Uuid::new_v4());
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

        // A rendezvous that cannot be prepared is refused before any helper
        // is spawned, so that too proves the generation never ran.
        let (instance, directory) = prepare(0o700);
        fs::create_dir(directory.join("attach.in")).unwrap();
        let refused = Err(DriverError::Failed(ErrorCode::CannotLaunchWatchdog));
        assert_eq!(driver.start_paused(&instance), refused);
        assert!(!directory.join("helper-process.json").exists());
        assert_eq!(driver.observe(&instance).unwrap().state, VmState::Stopped);
        driver.destroy(&instance).unwrap();
    }

    /// The fake helper negotiates only v1, which a protected run never
    /// configures. The driver records that no guest exists and kills and
    /// reaps the helper, which ignores its closed input, before returning.
    pub fn protected_legacy_helper() {
        let root = private_root();
        let backend = NativeBackend::new(std::env::current_exe().unwrap())
            .unwrap()
            .with_test_boot_session(Uuid::new_v4());
        let installation = Uuid::new_v4();
        let driver = AppleDriver::new(root.path().to_owned(), installation, backend).unwrap();
        let instance = InstanceHandle::issue(installation, Uuid::new_v4());
        let directory = root.path().join(instance.id.to_string());
        private_dir(&directory);
        fs::write(
            directory.join("owner.json"),
            json!({"instance": instance, "spec": golden_spec()}).to_string(),
        )
        .unwrap();
        let (owner, verifier) = golden_owner();
        protect(&directory, &verifier);
        fs::write(directory.join("fd-to-check"), "-1").unwrap();
        fs::write(directory.join("ignore-eof"), []).unwrap();
        let scoped = driver.for_supervisor(&owner);
        assert_eq!(
            scoped.start_paused(&instance),
            Err(DriverError::Refused(
                ErrorCode::ProtectedHelperProtocolUnsupported
            ))
        );
        let (generation, helper): (Uuid, Value) =
            serde_json::from_slice(&fs::read(directory.join("helper-process.json")).unwrap())
                .unwrap();
        let pid = i32::try_from(helper["pid"].as_u64().unwrap()).unwrap();
        // SAFETY: signal 0 only checks whether the process still exists.
        let alive = unsafe { libc::kill(pid, 0) } == 0;
        assert!(!alive, "the helper was killed and reaped");
        assert_eq!(io::Error::last_os_error().raw_os_error(), Some(libc::ESRCH));
        let run: Value =
            serde_json::from_slice(&fs::read(directory.join("run.json")).unwrap()).unwrap();
        assert_eq!(run["state"], json!(VmState::Stopped));
        assert_eq!(run["never_launched"], json!(true));
        let run = RunRef {
            instance: instance.clone(),
            generation,
        };
        // Same boot session: only the never-launched record proves the stop.
        assert_eq!(
            driver.observe(&instance).unwrap(),
            Observation::new(VmState::Stopped, Some(generation))
        );
        assert_eq!(scoped.force_stop(&run), Ok(StopOutcome::Stopped));
        scoped.destroy(&instance).unwrap();
    }

    /// Threads in this process, from the kernel's task information.
    fn thread_count() -> i32 {
        let mut info = std::mem::MaybeUninit::<libc::proc_taskinfo>::uninit();
        let size = i32::try_from(std::mem::size_of::<libc::proc_taskinfo>()).unwrap();
        // SAFETY: proc_pidinfo writes at most size bytes into our storage.
        let count = unsafe {
            libc::proc_pidinfo(
                libc::getpid(),
                libc::PROC_PIDTASKINFO,
                0,
                info.as_mut_ptr().cast(),
                size,
            )
        };
        assert_eq!(count, size);
        // SAFETY: a full record was delivered above.
        unsafe { info.assume_init() }.pti_threadnum
    }

    fn recorded_helper(directory: &Path) -> (Uuid, i32) {
        let (generation, helper): (Uuid, Value) =
            serde_json::from_slice(&fs::read(directory.join("helper-process.json")).unwrap())
                .unwrap();
        (
            generation,
            i32::try_from(helper["pid"].as_u64().unwrap()).unwrap(),
        )
    }

    /// True while the process exists, including as an unreaped zombie.
    fn exists(pid: i32) -> bool {
        // SAFETY: signal 0 only checks whether the process still exists.
        unsafe { libc::kill(pid, 0) == 0 }
    }

    fn await_reaped(pid: i32) {
        let ceiling = Instant::now() + Duration::from_secs(5);
        while exists(pid) {
            assert!(Instant::now() < ceiling, "helper {pid} was not reaped");
            thread::sleep(Duration::from_millis(10));
        }
    }

    /// Foreground cleanup that cannot end a helper leaves it to one shared
    /// reaper. Each child is registered once, however many cleanup paths
    /// give it up: discarding it unconfigured when signalling fails, and
    /// dropping its channel. Many such failures add at most one thread, and
    /// that thread reaps every child once it exits and then ends.
    pub fn shared_reaper() {
        let root = private_root();
        let backend = NativeBackend::new(std::env::current_exe().unwrap())
            .unwrap()
            .with_test_boot_session(Uuid::new_v4())
            .with_test_signal_failure();
        let baseline = thread_count();
        let mut helpers = Vec::new();
        for round in 0..12 {
            let run = RunRef {
                instance: InstanceHandle::issue(Uuid::new_v4(), Uuid::new_v4()),
                generation: Uuid::new_v4(),
            };
            let directory = root.path().join(run.instance.id.to_string());
            private_dir(&directory);
            fs::write(directory.join("fd-to-check"), "-1").unwrap();
            // The fake helper outlives its closed input.
            fs::write(directory.join("ignore-eof"), []).unwrap();
            let mut channel = backend.launch(&run, &directory).unwrap();
            hello(&mut *channel);
            helpers.push(recorded_helper(&directory).1);
            if round < 3 {
                // Two foreground windows, then the helper is left running.
                backend.discard(&run);
            } else {
                backend.release(&run);
            }
            drop(channel);
            assert!(exists(*helpers.last().unwrap()));
        }
        // Keepalive threads of the closed channels end within one interval.
        thread::sleep(Duration::from_secs(6));
        let held = thread_count();
        assert!(
            held <= baseline + 1,
            "{} threads for {} unreaped helpers",
            held - baseline,
            helpers.len()
        );
        for &pid in &helpers {
            // SAFETY: each fake helper is an unreaped child of this process,
            // so its PID cannot have been reused.
            assert_eq!(unsafe { libc::kill(pid, libc::SIGKILL) }, 0);
        }
        for &pid in &helpers {
            await_reaped(pid);
        }
        let ceiling = Instant::now() + Duration::from_secs(2);
        while thread_count() > baseline {
            assert!(Instant::now() < ceiling, "the reaper did not end");
            thread::sleep(Duration::from_millis(10));
        }
    }

    /// The stale-helper sequence. Helper A stalls before it reads its
    /// rendezvous. The driver gives up at negotiation, records that A's
    /// generation never ran, and here fails to signal A. A retry is refused
    /// while A lives, and A's proof still stands. A launch that replaces the
    /// rendezvous anyway, made here directly through the backend, cannot
    /// lend A its generation: A refuses the later rendezvous and publishes
    /// nothing, and proof for the later generation counts only from that
    /// generation's own helper. Once A is gone the retry succeeds.
    pub fn stale_helper() {
        let root = private_root();
        let backend = NativeBackend::new(std::env::current_exe().unwrap())
            .unwrap()
            .with_test_boot_session(Uuid::new_v4())
            .with_test_signal_failure();
        let installation = Uuid::new_v4();
        let driver =
            AppleDriver::new(root.path().to_owned(), installation, backend.clone()).unwrap();
        let instance = InstanceHandle::issue(installation, Uuid::new_v4());
        let directory = root.path().join(instance.id.to_string());
        private_dir(&directory);
        fs::write(
            directory.join("owner.json"),
            json!({"instance": instance, "spec": golden_spec()}).to_string(),
        )
        .unwrap();
        fs::write(directory.join("fd-to-check"), "-1").unwrap();
        fs::write(directory.join("stall-before-rendezvous"), []).unwrap();
        assert_eq!(
            driver.start_paused(&instance),
            Err(DriverError::Failed(ErrorCode::CannotLaunchWatchdog))
        );
        assert!(directory.join("stalled").exists());
        let (stale, pid) = recorded_helper(&directory);
        assert!(exists(pid), "the stalled helper outlived its cleanup");
        let never_ran = Observation::new(VmState::Stopped, Some(stale));
        assert_eq!(driver.observe(&instance).unwrap(), never_ran);

        assert_eq!(
            driver.start_paused(&instance),
            Err(DriverError::Refused(
                ErrorCode::InstanceStillHasALiveProcess
            ))
        );
        assert_eq!(driver.observe(&instance).unwrap(), never_ran);
        assert_eq!(recorded_helper(&directory), (stale, pid));

        let later = RunRef {
            instance: instance.clone(),
            generation: Uuid::new_v4(),
        };
        let mut successor = backend.launch(&later, &directory).unwrap();
        let (_, successor_pid) = recorded_helper(&directory);
        fs::write(directory.join("wake"), []).unwrap();
        await_reaped(pid);
        assert!(!directory.join(proof_name(later.generation)).exists());
        assert!(!directory.join(proof_name(stale)).exists());
        assert!(!backend.stopped_proof(&later, &directory).unwrap());
        let proof = |pid: i32| {
            fs::write(
                directory.join(proof_name(later.generation)),
                json!({"generation": later.generation, "helper_pid": pid}).to_string(),
            )
            .unwrap();
            backend.stopped_proof(&later, &directory).unwrap()
        };
        assert!(!proof(pid), "proof from another generation's helper");
        assert!(proof(successor_pid));
        fs::remove_file(directory.join(proof_name(later.generation))).unwrap();
        backend.release(&later);
        let ceiling = Instant::now() + BOUND;
        while !successor.reaped().unwrap() {
            assert!(Instant::now() < ceiling, "fake child did not exit on EOF");
            thread::yield_now();
        }
        drop(successor);

        let next = driver.start_paused(&instance).unwrap();
        assert_ne!(next.generation, stale);
        assert_eq!(driver.force_stop(&next), Ok(StopOutcome::Stopped));
        driver.destroy(&instance).unwrap();
    }

    /// The stop proof file the helper of `generation` writes.
    fn proof_name(generation: Uuid) -> String {
        format!("framework-stopped-{generation}.json")
    }

    fn rewrite_helper_record(directory: &Path, change: impl FnOnce(&mut Value)) {
        let path = directory.join("helper-process.json");
        let mut record: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        change(&mut record[1]);
        fs::write(path, record.to_string()).unwrap();
    }

    /// A second daemon process holds no child handle for the helper it finds
    /// recorded, so only the kernel's process information can show that the
    /// helper is gone. Any failed query, including `EPERM`, which Darwin
    /// returns for another user's process, refuses the launch. Only a
    /// definite absence admits it, or a different process at the PID as
    /// identified by its kernel unique ID. A record from an earlier build
    /// has only the start time and refuses in the same way.
    pub fn unverifiable_helper() {
        let root = private_root();
        let boot = Uuid::new_v4();
        let executable = std::env::current_exe().unwrap();
        let backend = NativeBackend::new(executable.clone())
            .unwrap()
            .with_test_boot_session(boot);
        let second = || {
            NativeBackend::new(executable.clone())
                .unwrap()
                .with_test_boot_session(boot)
        };
        let run = RunRef {
            instance: InstanceHandle::issue(Uuid::new_v4(), Uuid::new_v4()),
            generation: Uuid::new_v4(),
        };
        let directory = root.path().join(run.instance.id.to_string());
        private_dir(&directory);
        fs::write(directory.join("fd-to-check"), "-1").unwrap();
        let mut channel = backend.launch(&run, &directory).unwrap();
        hello(&mut *channel);
        let (_, pid) = recorded_helper(&directory);
        assert!(exists(pid));
        let unverified = Err(DriverError::Refused(ErrorCode::CannotVerifyProcessIdentity));
        let live = Err(DriverError::Refused(
            ErrorCode::InstanceStillHasALiveProcess,
        ));
        let refusals = [libc::EPERM, libc::EACCES, libc::EINVAL, libc::EIO];
        for errno in refusals {
            let refused = second()
                .with_test_process_error(errno)
                .admit_launch(&directory);
            assert_eq!(refused, unverified, "errno {errno}");
        }
        assert_eq!(second().admit_launch(&directory), live);
        // No such process admits.
        let absent = second().with_test_process_error(libc::ESRCH);
        assert_eq!(absent.admit_launch(&directory), Ok(()));

        let unique = recorded_unique_id(&directory);
        rewrite_helper_record(&directory, |helper| {
            helper["unique_id"] = json!(unique + 1);
        });
        assert_eq!(second().admit_launch(&directory), Ok(()), "a reused PID");
        rewrite_helper_record(&directory, |helper| {
            helper.as_object_mut().unwrap().remove("unique_id");
        });
        assert_eq!(second().admit_launch(&directory), live, "a legacy record");
        for errno in refusals {
            let refused = second()
                .with_test_process_error(errno)
                .admit_launch(&directory);
            assert_eq!(refused, unverified, "legacy record, errno {errno}");
        }

        backend.release(&run);
        let ceiling = Instant::now() + BOUND;
        while !channel.reaped().unwrap() {
            assert!(Instant::now() < ceiling, "fake child did not exit on EOF");
            thread::yield_now();
        }
        drop(channel);
        assert_eq!(second().admit_launch(&directory), Ok(()));
    }

    fn recorded_unique_id(directory: &Path) -> u64 {
        let (_, helper): (Uuid, Value) =
            serde_json::from_slice(&fs::read(directory.join("helper-process.json")).unwrap())
                .unwrap();
        helper["unique_id"].as_u64().unwrap()
    }

    /// Helper A accepts its own rendezvous and then stalls. A launch of B
    /// that bypassed admission, as a refused process query once allowed,
    /// reuses the instance's names, and B stops with proof. When A wakes and
    /// publishes its own proof, B's proof stands: each generation's proof
    /// has its own name, so stop correctness does not depend on admission.
    pub fn stale_proof() {
        let root = private_root();
        let backend = NativeBackend::new(std::env::current_exe().unwrap())
            .unwrap()
            .with_test_boot_session(Uuid::new_v4())
            .with_test_signal_failure();
        let installation = Uuid::new_v4();
        let driver =
            AppleDriver::new(root.path().to_owned(), installation, backend.clone()).unwrap();
        let instance = InstanceHandle::issue(installation, Uuid::new_v4());
        let directory = root.path().join(instance.id.to_string());
        private_dir(&directory);
        fs::write(
            directory.join("owner.json"),
            json!({"instance": instance, "spec": golden_spec()}).to_string(),
        )
        .unwrap();
        fs::write(directory.join("fd-to-check"), "-1").unwrap();
        fs::write(directory.join("stall-after-rendezvous"), []).unwrap();
        assert_eq!(
            driver.start_paused(&instance),
            Err(DriverError::Failed(ErrorCode::CannotLaunchWatchdog))
        );
        assert!(directory.join("stalled").exists());
        let (stale, pid) = recorded_helper(&directory);
        assert!(exists(pid), "the stalled helper outlived its cleanup");

        let later = RunRef {
            instance: instance.clone(),
            generation: Uuid::new_v4(),
        };
        let mut successor = backend.launch(&later, &directory).unwrap();
        hello(&mut *successor);
        configure(&mut *successor, &later);
        assert_eq!(
            call(&mut *successor, Request::Stop { run: later.clone() }),
            Reply::Stopped {
                generation: later.generation,
                outcome: StopOutcome::Stopped
            }
        );
        assert!(backend.stopped_proof(&later, &directory).unwrap());
        let proof = fs::read(directory.join(proof_name(later.generation))).unwrap();

        fs::write(directory.join("wake"), []).unwrap();
        await_reaped(pid);
        assert!(directory.join(proof_name(stale)).exists());
        assert!(backend.stopped_proof(&later, &directory).unwrap());
        assert_eq!(
            fs::read(directory.join(proof_name(later.generation))).unwrap(),
            proof
        );
        backend.release(&later);
        drop(successor);
    }

    /// Records an earlier driver and helper build left: the helper stopped on
    /// its own, wrote only the bare generation to the shared proof name and
    /// exited before the driver recorded a confirmed stop. This build does
    /// not accept that proof. The preflight reports the run; on the same
    /// boot observation, stop, exit acknowledgement and destroy stay
    /// uncertain. A stop confirmed in the run record still counts. After a
    /// reboot the earlier-boot rule settles the run while its rendezvous
    /// stays readable, and destroy succeeds.
    pub fn legacy_stop_proof() {
        use canaveral_vm::apple::{UpgradeFinding, UpgradeState};
        let root = private_root();
        let installation = Uuid::new_v4();
        let before = Uuid::new_v4();
        let driver_on = |boot: Uuid| {
            let backend = NativeBackend::new(std::env::current_exe().unwrap())
                .unwrap()
                .with_test_boot_session(boot);
            AppleDriver::new(root.path().to_owned(), installation, backend).unwrap()
        };
        // An exited helper's identity, as an earlier build recorded it.
        let mut exited = std::process::Command::new("/usr/bin/true").spawn().unwrap();
        let exited_pid = exited.id();
        exited.wait().unwrap();
        let seed_legacy = |confirmed: bool, rendezvous: bool| {
            let run = RunRef {
                instance: InstanceHandle::issue(installation, Uuid::new_v4()),
                generation: Uuid::new_v4(),
            };
            let directory = root.path().join(run.instance.id.to_string());
            private_dir(&directory);
            fs::write(
                directory.join("owner.json"),
                json!({"instance": run.instance, "spec": golden_spec()}).to_string(),
            )
            .unwrap();
            let state = if confirmed {
                VmState::Stopped
            } else {
                VmState::Running
            };
            fs::write(
                directory.join("run.json"),
                json!({
                    "reference": run,
                    "supervised": true,
                    "state": state,
                    "framework_stop_confirmed": confirmed,
                    "never_launched": false,
                })
                .to_string(),
            )
            .unwrap();
            if rendezvous {
                let path = directory.join("attach.json");
                fs::write(
                    &path,
                    json!({
                        "generation": run.generation,
                        "boot": before,
                        "ticket": Uuid::new_v4(),
                        "fifos": [],
                    })
                    .to_string(),
                )
                .unwrap();
                fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
            }
            fs::write(
                directory.join("helper-process.json"),
                json!([
                    run.generation,
                    {"pid": exited_pid, "start_seconds": 1, "start_micros": 2}
                ])
                .to_string(),
            )
            .unwrap();
            fs::write(
                directory.join("framework-stopped.json"),
                json!(run.generation).to_string(),
            )
            .unwrap();
            run
        };
        let stranded = seed_legacy(false, true);
        let confirmed = seed_legacy(true, true);
        let unreadable = seed_legacy(false, false);

        let driver = driver_on(before);
        let mut findings = driver.upgrade_preflight().unwrap();
        findings.sort_by_key(|finding| finding.instance);
        let mut expected = vec![
            UpgradeFinding {
                instance: stranded.instance.id,
                run: Some(stranded.clone()),
                state: UpgradeState::LegacyStopProofOnly,
            },
            UpgradeFinding {
                instance: unreadable.instance.id,
                run: Some(unreadable.clone()),
                state: UpgradeState::LegacyStopProofOnly,
            },
        ];
        expected.sort_by_key(|finding| finding.instance);
        assert_eq!(findings, expected);
        assert_eq!(
            driver.observe(&confirmed.instance).unwrap(),
            Observation::new(VmState::Stopped, Some(confirmed.generation))
        );
        for run in [&stranded, &unreadable] {
            assert!(matches!(
                driver.observe(&run.instance),
                Err(DriverError::OutcomeUnknown(_))
            ));
            assert!(matches!(
                driver.force_stop(run),
                Err(DriverError::OutcomeUnknown(_))
            ));
            assert!(matches!(
                driver.acknowledge_exit(run),
                Err(DriverError::OutcomeUnknown(_))
            ));
            assert!(matches!(
                driver.destroy(&run.instance),
                Err(DriverError::OutcomeUnknown(_))
            ));
        }

        // A host reboot: a new boot session.
        let driver = driver_on(Uuid::new_v4());
        assert_eq!(
            driver.upgrade_preflight().unwrap(),
            vec![UpgradeFinding {
                instance: unreadable.instance.id,
                run: Some(unreadable.clone()),
                state: UpgradeState::LegacyStopProofOnly,
            }]
        );
        assert_eq!(
            driver.observe(&stranded.instance).unwrap(),
            Observation::new(VmState::Stopped, Some(stranded.generation))
        );
        assert!(matches!(
            driver.observe(&unreadable.instance),
            Err(DriverError::OutcomeUnknown(_))
        ));
        for run in [&stranded, &confirmed] {
            driver.destroy(&run.instance).unwrap();
            assert!(!root.path().join(run.instance.id.to_string()).exists());
        }
        assert!(driver.upgrade_preflight().unwrap().len() == 1);
    }

    /// Write a file as an owner-only regular file, as the driver does.
    fn write_private(path: &Path, contents: impl AsRef<[u8]>) {
        fs::write(path, contents).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
    }

    /// The records a daemon leaves for a run it has not seen stop: the
    /// owner record, an unconfirmed run record and, unless `boot` is
    /// `None`, a rendezvous written in that host boot.
    fn seed_unconfirmed(root: &Path, installation: Uuid, boot: Option<Uuid>) -> (RunRef, PathBuf) {
        let run = RunRef {
            instance: InstanceHandle::issue(installation, Uuid::new_v4()),
            generation: Uuid::new_v4(),
        };
        let directory = root.join(run.instance.id.to_string());
        private_dir(&directory);
        seed(&directory, &run, &golden_spec());
        if let Some(boot) = boot {
            write_private(
                &directory.join("attach.json"),
                json!({
                    "generation": run.generation,
                    "boot": boot,
                    "ticket": Uuid::new_v4(),
                    "fifos": [],
                })
                .to_string(),
            );
        }
        (run, directory)
    }

    /// This test process's identity in the form the driver records for a
    /// helper: a live process the kernel can describe.
    fn own_identity() -> Value {
        let pid = std::process::id();
        let mut info = std::mem::MaybeUninit::<libc::proc_bsdinfo>::uninit();
        let size = i32::try_from(std::mem::size_of::<libc::proc_bsdinfo>()).unwrap();
        // SAFETY: proc_pidinfo writes at most size bytes into our storage.
        let count = unsafe {
            libc::proc_pidinfo(
                pid as i32,
                libc::PROC_PIDTBSDINFO,
                0,
                info.as_mut_ptr().cast(),
                size,
            )
        };
        assert_eq!(count, size);
        // SAFETY: a full record was delivered above.
        let info = unsafe { info.assume_init() };
        // `struct proc_uniqidentifierinfo`: a 16-byte executable UUID, then
        // the unique ID, in 56 bytes. 17 is `PROC_PIDUNIQIDENTIFIERINFO`.
        let mut unique = [0u64; 7];
        // SAFETY: proc_pidinfo writes at most 56 bytes into our 56 bytes.
        let count =
            unsafe { libc::proc_pidinfo(pid as i32, 17, 0, unique.as_mut_ptr().cast(), 56) };
        assert_eq!(count, 56);
        json!({
            "pid": pid,
            "start_seconds": info.pbi_start_tvsec,
            "start_micros": info.pbi_start_tvusec,
            "unique_id": unique[2],
        })
    }

    /// The preflight scans every instance. Evidence it cannot read or parse
    /// is reported for that instance alone, naming the file and the fault,
    /// and is never taken for a stop. Legacy proof does not hide such a
    /// fault. A stop confirmed in the run record needs no other evidence.
    /// Only failing to list the instances fails the call.
    pub fn upgrade_preflight_scan() {
        use canaveral_vm::apple::{
            EvidenceFault, EvidenceFile, UnreadableEvidence, UpgradeFinding, UpgradeState,
        };
        let root = private_root();
        let installation = Uuid::new_v4();
        let boot = Uuid::new_v4();
        let backend = NativeBackend::new(std::env::current_exe().unwrap())
            .unwrap()
            .with_test_boot_session(boot);
        let driver = AppleDriver::new(root.path().to_owned(), installation, backend).unwrap();
        let legacy = |directory: &Path, run: &RunRef| {
            fs::write(
                directory.join("framework-stopped.json"),
                json!(run.generation).to_string(),
            )
            .unwrap();
        };

        let (bad_rendezvous, directory) = seed_unconfirmed(root.path(), installation, None);
        write_private(&directory.join("attach.json"), "{");
        legacy(&directory, &bad_rendezvous);
        let (bad_run, directory) = seed_unconfirmed(root.path(), installation, Some(boot));
        fs::write(directory.join("run.json"), "{").unwrap();
        legacy(&directory, &bad_run);
        let (shared_rendezvous, directory) =
            seed_unconfirmed(root.path(), installation, Some(boot));
        fs::set_permissions(
            directory.join("attach.json"),
            fs::Permissions::from_mode(0o640),
        )
        .unwrap();
        let bad_owner = Uuid::new_v4();
        let directory = root.path().join(bad_owner.to_string());
        private_dir(&directory);
        fs::write(directory.join("owner.json"), "{").unwrap();
        let (stranded, directory) = seed_unconfirmed(root.path(), installation, Some(boot));
        legacy(&directory, &stranded);
        let (clean, _) = seed_unconfirmed(root.path(), installation, Some(boot));
        let (confirmed, directory) = seed_unconfirmed(root.path(), installation, None);
        fs::write(
            directory.join("run.json"),
            json!({
                "reference": confirmed,
                "supervised": true,
                "state": VmState::Stopped,
                "framework_stop_confirmed": true,
            })
            .to_string(),
        )
        .unwrap();
        write_private(&directory.join("attach.json"), "{");

        let unreadable =
            |file, fault| UpgradeState::UnreadableEvidence(UnreadableEvidence { file, fault });
        let mut expected = vec![
            UpgradeFinding {
                instance: bad_rendezvous.instance.id,
                run: Some(bad_rendezvous.clone()),
                state: unreadable(EvidenceFile::Rendezvous, EvidenceFault::Malformed),
            },
            UpgradeFinding {
                instance: bad_run.instance.id,
                run: None,
                state: unreadable(EvidenceFile::Run, EvidenceFault::Malformed),
            },
            UpgradeFinding {
                instance: shared_rendezvous.instance.id,
                run: Some(shared_rendezvous.clone()),
                state: unreadable(EvidenceFile::Rendezvous, EvidenceFault::NotPrivate),
            },
            UpgradeFinding {
                instance: bad_owner,
                run: None,
                state: unreadable(EvidenceFile::Owner, EvidenceFault::Malformed),
            },
            UpgradeFinding {
                instance: stranded.instance.id,
                run: Some(stranded.clone()),
                state: UpgradeState::LegacyStopProofOnly,
            },
        ];
        expected.sort_by_key(|finding| finding.instance);
        assert_eq!(driver.upgrade_preflight().unwrap(), expected);
        for run in [&bad_rendezvous, &shared_rendezvous, &stranded, &clean] {
            assert!(
                matches!(
                    driver.observe(&run.instance),
                    Err(DriverError::OutcomeUnknown(_))
                ),
                "{run:?} was taken for stopped"
            );
        }
        assert_eq!(
            driver.observe(&confirmed.instance).unwrap(),
            Observation::new(VmState::Stopped, Some(confirmed.generation))
        );

        // Without a readable root there is no listing.
        fs::set_permissions(root.path(), fs::Permissions::from_mode(0o300)).unwrap();
        let listed = driver.upgrade_preflight();
        fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700)).unwrap();
        assert!(matches!(listed, Err(DriverError::OutcomeUnknown(_))));
    }

    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    enum BootEvidence {
        /// The rendezvous names an earlier host boot.
        Earlier,
        /// The rendezvous names the current host boot.
        Same,
        /// The rendezvous cannot be parsed.
        MalformedRendezvous,
        /// Reading the current boot session fails.
        UnreadableBootId,
    }

    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    enum IdentityRecord {
        /// `helper-process.json` names a live process.
        Valid,
        Malformed,
        Missing,
    }

    /// Observation and relaunch admission apply the same earlier-boot rule
    /// first, from the rendezvous and the current boot session. Where it
    /// establishes an earlier boot, observation reports the run stopped and
    /// admission admits, whatever `helper-process.json` and stop proof
    /// hold. Elsewhere the identity rules apply unchanged: a live or
    /// unreadable identity record refuses, and only a missing one admits on
    /// its own. Relaunch observes before it admits and launches only where
    /// observation reports a definite stop.
    pub fn reboot_recovery_table() {
        let root = private_root();
        let installation = Uuid::new_v4();
        let current = Uuid::new_v4();
        for boot in [
            BootEvidence::Earlier,
            BootEvidence::Same,
            BootEvidence::MalformedRendezvous,
            BootEvidence::UnreadableBootId,
        ] {
            for identity in [
                IdentityRecord::Valid,
                IdentityRecord::Malformed,
                IdentityRecord::Missing,
            ] {
                let label = format!("{boot:?} boot, {identity:?} identity record");
                let rendezvous = if boot == BootEvidence::Earlier {
                    Uuid::new_v4()
                } else {
                    current
                };
                let (run, directory) =
                    seed_unconfirmed(root.path(), installation, Some(rendezvous));
                fs::write(directory.join("fd-to-check"), "-1").unwrap();
                if boot == BootEvidence::MalformedRendezvous {
                    write_private(&directory.join("attach.json"), "{");
                }
                let record = directory.join("helper-process.json");
                match identity {
                    IdentityRecord::Valid => {
                        fs::write(&record, json!([run.generation, own_identity()]).to_string())
                            .unwrap();
                    }
                    IdentityRecord::Malformed => {
                        fs::write(&record, "{").unwrap();
                        // Proof whose helper cannot be checked against the
                        // unreadable record.
                        fs::write(
                            directory.join(proof_name(run.generation)),
                            json!({"generation": run.generation, "helper_pid": 2}).to_string(),
                        )
                        .unwrap();
                    }
                    IdentityRecord::Missing => {}
                }
                let backend = NativeBackend::new(std::env::current_exe().unwrap())
                    .unwrap()
                    .with_test_boot_session(current);
                let backend = if boot == BootEvidence::UnreadableBootId {
                    backend.with_test_boot_session_unreadable()
                } else {
                    backend
                };
                let driver =
                    AppleDriver::new(root.path().to_owned(), installation, backend.clone())
                        .unwrap();

                let observed = driver.observe(&run.instance).map(|seen| seen.state);
                let stopped = observed == Ok(VmState::Stopped);
                assert_eq!(
                    stopped,
                    boot == BootEvidence::Earlier,
                    "{label}: observed {observed:?}"
                );
                if !stopped {
                    assert!(
                        matches!(observed, Err(DriverError::OutcomeUnknown(_))),
                        "{label}: observed {observed:?}"
                    );
                }
                let admitted = backend.admit_launch(&directory);
                let expected = match (boot, identity) {
                    (BootEvidence::Earlier, _) | (_, IdentityRecord::Missing) => Ok(()),
                    (_, IdentityRecord::Valid) => Err(DriverError::Refused(
                        ErrorCode::InstanceStillHasALiveProcess,
                    )),
                    (_, IdentityRecord::Malformed) => {
                        Err(DriverError::Refused(ErrorCode::CannotVerifyProcessIdentity))
                    }
                };
                assert_eq!(admitted, expected, "{label}");
                // Admission alone admits only in the earlier-boot rows and
                // where no helper identity was ever recorded.
                if admitted.is_ok() && !stopped {
                    assert_eq!(identity, IdentityRecord::Missing, "{label}");
                }

                let relaunch = driver.start_paused(&run.instance);
                assert_eq!(relaunch.is_ok(), stopped, "{label}: relaunch {relaunch:?}");
                match relaunch {
                    Ok(next) => {
                        assert_ne!(next.generation, run.generation, "{label}");
                        assert_eq!(driver.force_stop(&next), Ok(StopOutcome::Stopped));
                        driver.destroy(&run.instance).unwrap();
                    }
                    Err(_) => {
                        let recorded: Value =
                            serde_json::from_slice(&fs::read(directory.join("run.json")).unwrap())
                                .unwrap();
                        assert_eq!(
                            recorded["reference"]["generation"],
                            json!(run.generation),
                            "{label}"
                        );
                    }
                }
            }
        }
    }

    /// When the current boot session cannot be read, no boot comparison is
    /// possible: an earlier-boot rendezvous establishes nothing.
    /// Observation, stop and reattachment report unknown, relaunch admission
    /// falls back to the identity record and refuses a live or unreadable
    /// one, and the preflight names the boot session.
    pub fn unreadable_boot_id() {
        use canaveral_vm::apple::{
            EvidenceFault, EvidenceFile, UnreadableEvidence, UpgradeFinding, UpgradeState,
        };
        let root = private_root();
        let installation = Uuid::new_v4();
        let exe = std::env::current_exe().unwrap();
        let readable = NativeBackend::new(exe.clone())
            .unwrap()
            .with_test_boot_session(Uuid::new_v4());
        let unreadable = readable.clone().with_test_boot_session_unreadable();
        let driver =
            AppleDriver::new(root.path().to_owned(), installation, unreadable.clone()).unwrap();
        let (run, directory) = seed_unconfirmed(root.path(), installation, Some(Uuid::new_v4()));
        let record = directory.join("helper-process.json");
        fs::write(&record, json!([run.generation, own_identity()]).to_string()).unwrap();
        fs::write(
            directory.join("framework-stopped.json"),
            json!(run.generation).to_string(),
        )
        .unwrap();
        // With a readable boot session the rendezvous is from an earlier boot.
        assert!(readable.stopped_proof(&run, &directory).unwrap());

        let boot_id = DriverError::OutcomeUnknown(ErrorCode::CannotReadBootId);
        assert_eq!(unreadable.stopped_proof(&run, &directory), Err(boot_id));
        assert_eq!(
            driver.observe(&run.instance).map(|seen| seen.state),
            Err(boot_id)
        );
        assert_eq!(driver.force_stop(&run), Err(boot_id));
        assert!(matches!(
            unreadable.recover(&run, &directory, None),
            Err(DriverError::OutcomeUnknown(_))
        ));
        assert_eq!(
            unreadable.admit_launch(&directory),
            Err(DriverError::Refused(
                ErrorCode::InstanceStillHasALiveProcess
            ))
        );
        assert!(driver.start_paused(&run.instance).is_err());
        assert_eq!(
            driver.upgrade_preflight().unwrap(),
            vec![UpgradeFinding {
                instance: run.instance.id,
                run: Some(run.clone()),
                state: UpgradeState::UnreadableEvidence(UnreadableEvidence {
                    file: EvidenceFile::BootSession,
                    fault: EvidenceFault::Unreadable,
                }),
            }]
        );
        fs::write(&record, "{").unwrap();
        assert_eq!(
            unreadable.admit_launch(&directory),
            Err(DriverError::Refused(ErrorCode::CannotVerifyProcessIdentity))
        );
        assert_eq!(readable.admit_launch(&directory), Ok(()));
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
        configure(&mut *original, &run);
        assert_eq!(
            call(&mut *original, Request::Pause { run: run.clone() }),
            Reply::Ack
        );
        (run, directory, original)
    }

    pub fn broken_stdio_recovers() {
        let root = private_root();
        let backend = NativeBackend::new(std::env::current_exe().unwrap())
            .unwrap()
            .with_test_boot_session(Uuid::new_v4());
        let installation = Uuid::new_v4();
        let run = RunRef {
            instance: InstanceHandle::issue(installation, Uuid::new_v4()),
            generation: Uuid::new_v4(),
        };
        let path = root.path().join(run.instance.id.to_string());
        private_dir(&path);
        seed(&path, &run, &golden_spec());
        fs::write(path.join("fd-to-check"), "-1").unwrap();
        fs::write(path.join("break-stdio"), []).unwrap();
        fs::write(path.join(Scenario::Revocation.file()), []).unwrap();
        let mut original = backend.launch(&run, &path).unwrap();
        let _fixture = OwnedFixture(&backend, &run);
        hello(&mut *original);
        configure(&mut *original, &run);
        assert!(original
            .exchange(
                Frame {
                    id: 8,
                    session: None,
                    owner: None,
                    message: Request::Pause { run: run.clone() },
                },
                BOUND
            )
            .is_err());
        assert!(original.broken());
        let driver =
            AppleDriver::new(root.path().to_owned(), installation, backend.clone()).unwrap();
        assert_eq!(
            driver.observe(&run.instance).unwrap().state,
            VmState::Paused
        );
        assert_eq!(driver.force_stop(&run), Ok(StopOutcome::Stopped));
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
            .with_test_boot_session(boot);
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
        // A refused attach must preserve the usable channel already cached.
        assert_eq!(first.observe(&run.instance).unwrap().state, VmState::Paused);
        fs::write(path.join("deny-attach"), []).unwrap();
        assert!(matches!(
            second.observe(&run.instance),
            Err(DriverError::OutcomeUnknown(_))
        ));
        assert_eq!(first.observe(&run.instance).unwrap().state, VmState::Paused);
        fs::remove_file(path.join("deny-attach")).unwrap();
        // A second driver attaching revokes the previous controller.
        assert_eq!(
            second.observe(&run.instance).unwrap().state,
            VmState::Paused
        );
        assert_eq!(raw_exchange(path, Some(raw), observe.clone()), not_owned);
        let Ok(Recovery::Connected(mut superseded)) = second_backend.recover(&run, path, None)
        else {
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
                    owner: None,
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
    /// whose refusal is lost times out and leaves the outcome unknown. Only a later attach with the
    /// current ticket makes it the controller again.
    pub fn revoked_channel() {
        let root = private_root();
        let executable = std::env::current_exe().unwrap();
        let boot = Uuid::new_v4();
        let launcher = NativeBackend::new(executable.clone())
            .unwrap()
            .with_test_boot_session(boot);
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
        launcher.release(&run);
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
            .with_test_boot_session(boot);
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
        let (token, verifier) = golden_owner();

        // Hold one intentionally inheritable FD. The helper must never see it.
        let guard = File::create(root.path().join("host-only")).unwrap();
        // SAFETY: fcntl duplicates our open descriptor and returns a new owned fd.
        let inherited = unsafe { libc::fcntl(guard.as_raw_fd(), libc::F_DUPFD, 100) };
        assert!(inherited >= 100);
        use std::os::fd::FromRawFd;
        // SAFETY: inherited is a successful duplicate and is owned by this test.
        let _owned = unsafe { File::from_raw_fd(inherited) };
        let baseline = fd_count();

        for (scenario, hang, protected) in [
            (Scenario::Garble, false, false),
            (Scenario::Garble, false, true),
            (Scenario::LoseAttachAck, false, false),
            (Scenario::SlowObserve, false, false),
            (Scenario::WrongReplyId, false, false),
            (Scenario::Garble, true, false),
            (Scenario::Garble, true, true),
        ] {
            let run = RunRef {
                instance: InstanceHandle::issue(instance.installation, Uuid::new_v4()),
                generation: Uuid::new_v4(),
            };
            let directory = root.path().join(run.instance.id.to_string());
            private_dir(&directory);
            let path = directory.as_path();
            seed(path, &run, &spec);
            if protected {
                protect(path, &verifier);
            }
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
            configure(&mut *original, &run);
            assert!(rebooted.stopped_proof(&run, path).unwrap());
            assert!(path.join("helper-process.json").is_file());
            // The fake helper treats this as the loss of its parent.
            assert_eq!(
                call(&mut *original, Request::Pause { run: run.clone() }),
                Reply::Ack
            );
            let scoped = recovered.for_supervisor(&token);
            let controller: &dyn Driver = if protected {
                // An ordinary handle never attaches to a protected helper, so
                // it cannot revoke the supervisor's channel, and it can
                // neither stop nor destroy the instance.
                assert_eq!(
                    recovered.observe(&run.instance).unwrap(),
                    Observation::new(VmState::Unknown, Some(run.generation))
                );
                let required = DriverError::Refused(ErrorCode::SupervisorTokenRequired);
                assert_eq!(recovered.force_stop(&run), Err(required));
                assert_eq!(recovered.destroy(&run.instance), Err(required));
                // The helper refuses an attach without the token on the wire.
                let record: Value =
                    serde_json::from_slice(&fs::read(path.join("attach.json")).unwrap()).unwrap();
                let ticket: Uuid = record["ticket"].as_str().unwrap().parse().unwrap();
                assert_eq!(
                    raw_exchange(
                        path,
                        None,
                        Request::Attach {
                            run: run.clone(),
                            ticket,
                            parent_pid: std::process::id(),
                        },
                    ),
                    Reply::Error(DriverError::Refused(ErrorCode::SupervisorTokenRequired))
                );
                &*scoped
            } else {
                &recovered
            };
            // The first attachment or the request after it fails on this side
            // while the helper stays attached to this live process.
            assert!(matches!(
                controller.observe(&run.instance),
                Err(DriverError::OutcomeUnknown(_))
            ));
            if scenario == Scenario::LoseAttachAck {
                // The same parent re-attaches with the rotated ticket, which
                // replaces the session of the lost acknowledgement.
                assert_eq!(
                    controller.observe(&run.instance).unwrap().state,
                    VmState::Paused
                );
            }
            // force_stop re-attaches after the invalidated channel.
            if hang {
                assert_eq!(
                    controller.force_stop(&run),
                    Err(DriverError::OutcomeUnknown(
                        ErrorCode::CannotVerifyWorkloadStop
                    ))
                );
                assert!(!successor.stopped_proof(&run, path).unwrap());
                assert!(!original.reaped().unwrap());
                fs::remove_file(path.join("hang-stop")).unwrap();
            }
            assert_eq!(controller.force_stop(&run).unwrap(), StopOutcome::Stopped);
            assert!(successor.stopped_proof(&run, path).unwrap());
            controller.destroy(&run.instance).unwrap();
            assert!(!path.exists());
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
        backend.release(&run);
        let ceiling = Instant::now() + BOUND;
        while !channel.reaped().unwrap() {
            assert!(Instant::now() < ceiling, "fake child did not exit on EOF");
            thread::yield_now();
        }
        assert!(matches!(
            successor.recover(&run, directory.path(), None),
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
                owner: None,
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
                owner: None,
                message,
            },
        )
        .unwrap();
    }

    fn respond_fifo(output: impl Write, id: u64, message: Reply) {
        apple_protocol::write_limited(
            output,
            &Frame {
                id,
                session: None,
                owner: None,
                message,
            },
            FIFO_FRAME_LIMIT,
        )
        .unwrap();
    }

    fn next_fifo(input: impl Read) -> Frame<Request> {
        apple_protocol::read_limited(input, FIFO_FRAME_LIMIT).unwrap()
    }

    // The subprocess and the shared transition scenarios drive the same
    // fixture model. Only the subprocess supplies real elapsed time.
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    enum Control {
        Launch,
        Detached,
        Unconfirmed(Uuid, Duration),
        Attached(Uuid),
        Stopping,
        Stopped,
    }

    impl Control {
        fn admits(self, same_parent: bool) -> bool {
            match self {
                Self::Launch | Self::Unconfirmed(..) | Self::Attached(..) => same_parent,
                Self::Detached => true,
                Self::Stopping | Self::Stopped => false,
            }
        }

        fn session(self) -> Option<Uuid> {
            match self {
                Self::Unconfirmed(session, _) | Self::Attached(session) => Some(session),
                _ => None,
            }
        }
    }

    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    enum Guest {
        Configured,
        Running,
        Paused,
        Stopped,
    }

    struct FixtureRun {
        control: Control,
        guest: Guest,
        idle_until: Option<Duration>,
        deadline: Option<Duration>,
        stop_limit: Option<Duration>,
        fail_stop: bool,
        hard_exited: bool,
        ticket: Uuid,
        ticket_published: bool,
    }

    impl FixtureRun {
        fn new(ticket: Uuid, guest: Guest) -> Self {
            Self {
                control: Control::Launch,
                guest,
                idle_until: Some(Duration::from_secs(30)),
                deadline: None,
                stop_limit: None,
                fail_stop: false,
                hard_exited: false,
                ticket,
                ticket_published: true,
            }
        }

        fn rotate(&mut self, publish: &mut impl FnMut(Uuid) -> bool) {
            self.ticket = Uuid::new_v4();
            self.ticket_published = publish(self.ticket);
        }

        fn attach(
            &mut self,
            now: Duration,
            ticket: Uuid,
            same_parent: bool,
            publish: &mut impl FnMut(Uuid) -> bool,
        ) -> Option<Uuid> {
            if !self.control.admits(same_parent) || !self.ticket_published || self.ticket != ticket
            {
                return None;
            }
            self.rotate(publish);
            self.idle_until = None;
            if !self.ticket_published {
                self.control = Control::Detached;
                return None;
            }
            let session = Uuid::new_v4();
            self.control = Control::Unconfirmed(session, now + Duration::from_secs(5));
            Some(session)
        }

        fn hello(&mut self, session: Option<Uuid>, now: Duration) -> bool {
            let accepted = match (self.control, session) {
                (Control::Launch, None) => true,
                (Control::Unconfirmed(current, _), Some(session)) if current == session => {
                    self.control = Control::Attached(session);
                    true
                }
                (Control::Attached(current), Some(session)) => current == session,
                _ => false,
            };
            if accepted {
                self.renew_idle(now);
            }
            accepted
        }

        fn renew_idle(&mut self, now: Duration) {
            if matches!(self.control, Control::Launch | Control::Attached(_)) {
                self.idle_until = Some(now + Duration::from_secs(30));
            }
        }

        fn detach(&mut self, publish: &mut impl FnMut(Uuid) -> bool) {
            if self.control == Control::Launch || self.control.session().is_some() {
                self.control = Control::Detached;
                self.idle_until = None;
                self.rotate(publish);
            }
        }

        fn arm(&mut self, now: Duration, until: Duration) {
            assert!(self.deadline.is_none_or(|previous| now < previous));
            self.deadline = Some(until);
        }

        fn stop(&mut self, now: Duration) {
            self.control = Control::Stopping;
            self.stop_limit.get_or_insert(now + Duration::from_secs(1));
            if !self.fail_stop {
                self.control = Control::Stopped;
                self.guest = Guest::Stopped;
            } else if self.deadline.is_some_and(|deadline| now >= deadline)
                && self.guest == Guest::Running
            {
                self.guest = Guest::Paused;
            }
        }

        fn tick(&mut self, now: Duration, publish: &mut impl FnMut(Uuid) -> bool) {
            if self.control == Control::Stopped || self.hard_exited {
                return;
            }
            let hard_limit = self.deadline.map(|end| end + Duration::from_secs(1));
            if [self.stop_limit, hard_limit]
                .into_iter()
                .flatten()
                .any(|end| now >= end)
            {
                self.hard_exited = true;
            } else if self.control == Control::Stopping
                || self.deadline.is_some_and(|end| now >= end)
            {
                self.stop(now);
            } else if matches!(self.control, Control::Unconfirmed(_, end) if now >= end)
                || self.idle_until.is_some_and(|end| now >= end)
            {
                self.detach(publish);
            } else if self.control == Control::Detached && !self.ticket_published {
                self.ticket_published = publish(self.ticket);
            }
        }
    }

    pub fn control_state_transitions() {
        let cases: Vec<Value> =
            serde_json::from_str(include_str!("apple-control-transitions.json")).unwrap();
        for case in cases {
            let at = Duration::from_secs;
            let mut now = Duration::ZERO;
            let first = Uuid::new_v4();
            let guest = if case["supervised"].as_bool().unwrap() {
                Guest::Configured
            } else {
                Guest::Running
            };
            let mut run = FixtureRun::new(first, guest);
            let mut published = first;
            let mut blocked = false;
            let (mut latest, mut stale) = (None, None);
            for step in case["steps"].as_array().unwrap() {
                let event = step["event"].as_str().unwrap();
                let seconds = || at(step["seconds"].as_u64().unwrap());
                let context = format!("{}: {event}", case["name"]);
                let previous_ticket = published;
                let mut publish = |ticket| {
                    if blocked {
                        return false;
                    }
                    published = ticket;
                    true
                };
                let response = match event {
                    "silence" => {
                        now += seconds();
                        run.tick(now, &mut publish);
                        None
                    }
                    "parentLoss" => {
                        run.detach(&mut publish);
                        None
                    }
                    "transportFailure" | "stdioEOF" => {
                        if (event == "transportFailure" && run.control.session().is_some())
                            || (event == "stdioEOF" && run.control == Control::Launch)
                        {
                            run.detach(&mut publish);
                        }
                        None
                    }
                    "hello" | "staleHello" | "stdioHello" => {
                        let session = match event {
                            "hello" => latest,
                            "staleHello" => stale,
                            _ => None,
                        };
                        Some(if run.hello(session, now) {
                            "hello"
                        } else {
                            "error"
                        })
                    }
                    "attach" | "replace" | "replay" | "otherParent" | "lateAttach" => {
                        if event == "lateAttach" {
                            now += seconds();
                        }
                        run.tick(now, &mut publish);
                        let ticket = if event == "replay" {
                            first
                        } else {
                            previous_ticket
                        };
                        if let Some(session) =
                            run.attach(now, ticket, event != "otherParent", &mut publish)
                        {
                            stale = latest;
                            latest = Some(session);
                            Some("attached")
                        } else {
                            Some("error")
                        }
                    }
                    "arm" => {
                        run.arm(now, now + seconds());
                        run.renew_idle(now);
                        Some("ack")
                    }
                    "resume" | "pause" | "start" => {
                        run.renew_idle(now);
                        if event == "start" && run.guest == Guest::Paused {
                            Some("error")
                        } else {
                            run.guest = if event == "pause" {
                                Guest::Paused
                            } else {
                                Guest::Running
                            };
                            Some("ack")
                        }
                    }
                    "stop" => {
                        run.stop(now);
                        Some(if run.control == Control::Stopped {
                            "stopped"
                        } else {
                            "error"
                        })
                    }
                    "failStop" => {
                        run.fail_stop = true;
                        None
                    }
                    "recoverStop" => {
                        run.fail_stop = false;
                        run.tick(now, &mut publish);
                        None
                    }
                    "blockPublish" => {
                        blocked = true;
                        None
                    }
                    "restorePublish" => {
                        blocked = false;
                        now += seconds();
                        run.tick(now, &mut |ticket| {
                            published = ticket;
                            true
                        });
                        None
                    }
                    _ => panic!("unknown transition event {event}"),
                };
                let phase = match run.control {
                    Control::Launch => "launch",
                    Control::Detached => "detached",
                    Control::Unconfirmed(..) => "unconfirmed",
                    Control::Attached(..) => "attached",
                    Control::Stopping => "stopping",
                    Control::Stopped => "stopped",
                };
                let guest = match run.guest {
                    Guest::Configured => "configured",
                    Guest::Running => "running",
                    Guest::Paused => "paused",
                    Guest::Stopped => "stopped",
                };
                assert_eq!(step["phase"], phase, "{context}");
                assert_eq!(step["guest"], guest, "{context}");
                assert_eq!(step["reply"].as_str(), response, "{context}");
                assert_eq!(
                    step["rotated"].as_bool().unwrap_or(false),
                    published != previous_ticket,
                    "{context}"
                );
                assert_eq!(
                    step["hardExits"].as_u64().unwrap_or(0),
                    u64::from(run.hard_exited),
                    "{context}"
                );
            }
        }
    }

    fn publish_ticket(record: &mut Value, ticket: Uuid) -> bool {
        use std::os::unix::fs::OpenOptionsExt;
        record["ticket"] = json!(ticket);
        let stage = format!(".attach-{ticket}");
        let result = OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&stage)
            .and_then(|mut file| file.write_all(record.to_string().as_bytes()))
            .and_then(|()| fs::rename(&stage, "attach.json"));
        if result.is_err() {
            let _ = fs::remove_file(stage);
        }
        result.is_ok()
    }

    /// The shipped helper's proof, under its own generation's name: its
    /// launch generation and its own PID.
    fn prove_stop(generation: Uuid) {
        fs::write(
            proof_name(generation),
            json!({"generation": generation, "helper_pid": std::process::id()}).to_string(),
        )
        .unwrap();
    }

    pub fn child() {
        let fd: i32 = fs::read_to_string("fd-to-check").unwrap().parse().unwrap();
        // SAFETY: fcntl only inspects the designated descriptor number.
        assert_eq!(unsafe { libc::fcntl(fd, libc::F_GETFD) }, -1);
        let parent: u32 = std::env::args().nth(1).unwrap().parse().unwrap();
        let generation: Uuid = std::env::args().nth(2).unwrap().parse().unwrap();
        // The first helper launched with this marker stalls before it reads
        // its rendezvous until the test wakes it.
        let stalled = fs::remove_file("stall-before-rendezvous").is_ok();
        if stalled {
            fs::write("stalled", []).unwrap();
            let limit = Instant::now() + Duration::from_secs(30);
            while !Path::new("wake").exists() && Instant::now() < limit {
                thread::sleep(Duration::from_millis(10));
            }
        }
        let mut record: Value = serde_json::from_slice(&fs::read("attach.json").unwrap()).unwrap();
        let recorded: Uuid = record["generation"].as_str().unwrap().parse().unwrap();
        // As the shipped helper does, refuse a rendezvous for any generation
        // other than the one in its own arguments, and exit without proof.
        if recorded != generation {
            return;
        }
        // The first helper launched with this marker stalls after it has
        // accepted its own rendezvous, then stops without a guest.
        if fs::remove_file("stall-after-rendezvous").is_ok() {
            fs::write("stalled", []).unwrap();
            let limit = Instant::now() + Duration::from_secs(30);
            while !Path::new("wake").exists() && Instant::now() < limit {
                thread::sleep(Duration::from_millis(10));
            }
            while apple_protocol::read::<_, Request>(io::stdin().lock()).is_ok() {}
            prove_stop(recorded);
            return;
        }
        if stalled {
            // As the shipped helper does when its input ends before
            // configuration: no guest exists, so publish stop proof.
            while apple_protocol::read::<_, Request>(io::stdin().lock()).is_ok() {}
            prove_stop(recorded);
            return;
        }
        let scenario = Scenario::current();
        let mut watched = parent;
        let ticket = record["ticket"].as_str().unwrap().parse().unwrap();
        let mut state = FixtureRun::new(ticket, Guest::Paused);
        let mut publish = |ticket| publish_ticket(&mut record, ticket);
        let Ok(hello) = apple_protocol::read::<_, Request>(io::stdin().lock()) else {
            return;
        };
        assert!(matches!(hello.message, Request::Hello { .. }));
        respond(io::stdout().lock(), hello.id, Reply::Hello { version: 1 });
        let mut configured = false;
        let (pause_id, run) = loop {
            let Ok(request) = apple_protocol::read::<_, Request>(io::stdin().lock()) else {
                if Path::new("ignore-eof").exists() {
                    // An older helper that outlives its closed input must be
                    // killed; give up well after the driver's bound.
                    thread::sleep(Duration::from_secs(30));
                }
                return;
            };
            match request.message {
                Request::Configure { run, .. } if run.generation == generation => {
                    configured = true;
                    respond(io::stdout().lock(), request.id, Reply::Ack);
                }
                Request::Stop { run } if configured && run.generation == generation => {
                    prove_stop(generation);
                    respond(
                        io::stdout().lock(),
                        request.id,
                        Reply::Stopped {
                            generation,
                            outcome: StopOutcome::Stopped,
                        },
                    );
                    return;
                }
                // The shipped helper serves its attach FIFOs only after
                // configuration, so reattachment is only exercised then.
                Request::Pause { run } if configured => break (request.id, run),
                other => panic!("unexpected request over standard I/O: {other:?}"),
            }
        };
        let clock = Instant::now();
        state.detach(&mut publish);
        if Path::new("break-stdio").exists() {
            io::stdout().lock().write_all(&[0, 0, 0, 0]).unwrap();
        } else {
            respond(io::stdout().lock(), pause_id, Reply::Ack);
        }
        let mut input = fifo("attach.in");
        let mut output = fifo("attach.out");
        let verifier = match fs::read("fixture-verifier") {
            Ok(bytes) => Some(serde_json::from_slice::<[u8; 32]>(&bytes).unwrap()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => panic!("read fixture verifier: {error}"),
        };
        let (mut attaches, mut observes) = (0, 0);
        let mut late = None;
        loop {
            state.tick(clock.elapsed(), &mut publish);
            let mut descriptor = libc::pollfd {
                fd: input.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: poll receives one valid pollfd.
            if unsafe { libc::poll(&mut descriptor, 1, 50) } <= 0 {
                continue;
            }
            let request = next_fifo(&mut input);
            let now = clock.elapsed();
            state.tick(now, &mut publish);
            let owner = match &request.message {
                Request::Attach { .. } | Request::Stop { .. } => {
                    verify_supervisor(verifier, request.owner)
                }
                _ => Ok(()),
            };
            let reply = match &request.message {
                // A refused token leaves control, the ticket and the session
                // as they were.
                Request::Attach { .. } if owner.is_err() => Reply::Error(owner.unwrap_err()),
                Request::Attach {
                    run: presented,
                    ticket,
                    parent_pid,
                } => {
                    let session = if presented == &run && !Path::new("deny-attach").exists() {
                        state.attach(now, *ticket, *parent_pid == watched, &mut publish)
                    } else {
                        None
                    };
                    if let Some(session) = session {
                        watched = *parent_pid;
                        attaches += 1;
                        if scenario == Scenario::LoseAttachAck && attaches == 1 {
                            continue;
                        }
                        if let Some((id, old_reply)) = late.take() {
                            respond_fifo(&mut output, id, old_reply);
                        }
                        Reply::Attached { session }
                    } else {
                        Reply::Error(DriverError::Refused(ErrorCode::InstanceNotOwned))
                    }
                }
                _ if state.control.session().is_none()
                    || request.session != state.control.session() =>
                {
                    if Path::new("mute-stale").exists() {
                        continue;
                    }
                    Reply::Error(DriverError::Refused(ErrorCode::InstanceNotOwned))
                }
                Request::Hello { versions } if versions.contains(&1) => {
                    assert!(state.hello(request.session, now));
                    let version = if verifier.is_some() { 2 } else { 1 };
                    assert!(versions.contains(&version));
                    Reply::Hello { version }
                }
                _ if matches!(state.control, Control::Unconfirmed(..)) => Reply::Unknown,
                Request::Observe { run: observed } if *observed == run => {
                    state.renew_idle(now);
                    observes += 1;
                    if observes == 1 && scenario == Scenario::Garble {
                        output.write_all(&[0, 0, 0, 0]).unwrap();
                        continue;
                    }
                    let observed = Reply::Observed(canaveral_vm::Observation::new(
                        VmState::Paused,
                        Some(run.generation),
                    ));
                    if observes == 1 && scenario == Scenario::SlowObserve {
                        late = Some((request.id, observed));
                        continue;
                    }
                    if observes == 1 && scenario == Scenario::WrongReplyId {
                        respond_fifo(&mut output, request.id ^ 1, observed);
                        continue;
                    }
                    observed
                }
                Request::Stop { .. } if owner.is_err() => Reply::Error(owner.unwrap_err()),
                Request::Stop { run: stopped } if *stopped == run => {
                    if Path::new("hang-stop").exists() {
                        continue;
                    }
                    state.stop(now);
                    assert_eq!(state.control, Control::Stopped);
                    prove_stop(run.generation);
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
