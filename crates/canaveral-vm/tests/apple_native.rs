#[cfg(all(target_os = "macos", feature = "testing"))]
fn main() {
    match std::env::args().nth(1).as_deref() {
        Some("--list") => println!("native_recovery_and_descriptor_cleanup: test"),
        Some(arg) if arg.parse::<u32>().is_ok() => native::child(),
        _ => native::run(),
    }
}

#[cfg(not(all(target_os = "macos", feature = "testing")))]
fn main() {}

#[cfg(all(target_os = "macos", feature = "testing"))]
mod native {
    use canaveral_vm::{
        apple::{AppleDriver, Backend, Channel, NativeBackend, Recovery},
        apple_protocol::{self, Frame, Reply, Request},
        testing::verify_supervisor,
        Driver, DriverError, InstanceHandle, Observation, RunRef, StopOutcome, SupervisorToken,
        VmState,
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

    fn fd_count() -> usize {
        fs::read_dir("/dev/fd")
            .unwrap()
            .collect::<io::Result<Vec<_>>>()
            .unwrap()
            .len()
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
        let golden: Value = serde_json::from_str(include_str!("apple-protocol-v1.json")).unwrap();
        let spec = &golden["requests"][2]["message"]["body"]["spec"];
        let protected_golden: Value =
            serde_json::from_str(include_str!("apple-protocol-v2.json")).unwrap();
        let configure = &protected_golden["requests"][2];
        let token: SupervisorToken = serde_json::from_value(configure["owner"].clone()).unwrap();
        let verifier = &configure["message"]["body"]["supervisor_verifier"];

        // Hold one intentionally inheritable FD. The helper must never see it.
        let guard = File::create(root.path().join("host-only")).unwrap();
        // SAFETY: fcntl duplicates our open descriptor and returns a new owned fd.
        let inherited = unsafe { libc::fcntl(guard.as_raw_fd(), libc::F_DUPFD, 100) };
        assert!(inherited >= 100);
        use std::os::fd::FromRawFd;
        // SAFETY: inherited is a successful duplicate and is owned by this test.
        let _owned = unsafe { File::from_raw_fd(inherited) };
        let baseline = fd_count();

        for (hang, protected) in [
            (false, false),
            (false, true),
            (false, false),
            (false, false),
            (true, false),
        ] {
            let run = RunRef {
                instance: InstanceHandle::issue(instance.installation, Uuid::new_v4()),
                generation: Uuid::new_v4(),
            };
            let directory = root.path().join(run.instance.id.to_string());
            fs::create_dir(&directory).unwrap();
            let path = directory.as_path();
            // Seed daemon records from before the restart. A real prepare would
            // probe hypervisor support, which this child-process test doesn't use.
            let mut ownership = json!({"instance": run.instance, "spec": spec});
            if protected {
                ownership["supervisor_verifier"] = verifier.clone();
                ownership = json!({"protected_owner_v1": ownership});
                fs::write(path.join("fixture-verifier"), verifier.to_string()).unwrap();
            }
            fs::write(path.join("owner.json"), ownership.to_string()).unwrap();
            fs::write(
                path.join("run.json"),
                json!({"reference": run, "supervised": true, "state": VmState::Paused}).to_string(),
            )
            .unwrap();
            assert!(!successor.stopped_proof(&run, path).unwrap());
            assert!(!rebooted.stopped_proof(&run, path).unwrap());
            fs::write(path.join("fd-to-check"), inherited.to_string()).unwrap();
            if hang {
                fs::write(path.join("hang-stop"), []).unwrap();
            }
            let mut original = backend.launch(&run, path).unwrap();
            let _fixture = OwnedFixture(&backend, &run);
            hello(&mut *original);
            assert!(rebooted.stopped_proof(&run, path).unwrap());
            assert!(path.join("helper-process.json").is_file());
            assert_eq!(
                call(&mut *original, Request::Pause { run: run.clone() }),
                Reply::Ack
            );
            let scoped = recovered.for_supervisor(&token);
            let controller: &dyn Driver = if protected {
                assert_eq!(
                    recovered.observe(&run.instance).unwrap(),
                    Observation::new(VmState::Unknown, Some(run.generation))
                );
                &*scoped
            } else {
                &recovered
            };
            assert!(matches!(
                controller.observe(&run.instance),
                Err(DriverError::OutcomeUnknown(_))
            ));
            if hang {
                assert_eq!(
                    controller.force_stop(&run),
                    Err(DriverError::OutcomeUnknown(
                        canaveral_vm::ErrorCode::RunContainmentUnverified
                    ))
                );
                assert!(!successor.stopped_proof(&run, path).unwrap());
            } else {
                assert_eq!(controller.force_stop(&run).unwrap(), StopOutcome::Stopped);
                assert!(successor.stopped_proof(&run, path).unwrap());
                controller.destroy(&run.instance).unwrap();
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
            successor.recover(&run, directory.path(), None),
            Ok(Recovery::Reaped)
        ));
        assert!(!successor.stopped_proof(&run, directory.path()).unwrap());
        assert!(!successor.helper_exit_proves_containment());
        drop(channel);
        backend.release(&run);
    }

    fn fifo(name: &str) -> File {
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
                owner: None,
                message,
            },
        )
        .unwrap();
    }

    fn next(input: impl Read) -> Frame<Request> {
        apple_protocol::read(input).unwrap()
    }

    pub fn child() {
        let fd: i32 = fs::read_to_string("fd-to-check").unwrap().parse().unwrap();
        // SAFETY: fcntl only inspects the designated descriptor number.
        assert_eq!(unsafe { libc::fcntl(fd, libc::F_GETFD) }, -1);
        let hello = next(io::stdin().lock());
        assert!(matches!(hello.message, Request::Hello { .. }));
        respond(io::stdout().lock(), hello.id, Reply::Hello { version: 1 });
        let pause = next(io::stdin().lock());
        let Request::Pause { run } = pause.message else {
            panic!("expected detach trigger")
        };
        respond(io::stdout().lock(), pause.id, Reply::Ack);

        let mut input = fifo("attach.in");
        let mut output = fifo("attach.out");
        let verifier = match fs::read("fixture-verifier") {
            Ok(bytes) => Some(serde_json::from_slice::<[u8; 32]>(&bytes).unwrap()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => panic!("read fixture verifier: {error}"),
        };
        for garble in [true, false] {
            let attach = next(&mut input);
            verify_supervisor(verifier, attach.owner).unwrap();
            let Request::Attach {
                run: recovered,
                ticket,
                ..
            } = attach.message
            else {
                panic!("expected attach");
            };
            let mut record: Value =
                serde_json::from_slice(&fs::read("attach.json").unwrap()).unwrap();
            assert_eq!(recovered, run);
            assert_eq!(record["ticket"], ticket.to_string());
            record["ticket"] = json!(Uuid::new_v4());
            fs::write("next-attach.json", record.to_string()).unwrap();
            fs::rename("next-attach.json", "attach.json").unwrap();
            respond(&mut output, attach.id, Reply::Ack);
            let hello = next(&mut input);
            assert!(matches!(hello.message, Request::Hello { .. }));
            respond(
                &mut output,
                hello.id,
                Reply::Hello {
                    version: if verifier.is_some() { 2 } else { 1 },
                },
            );
            if garble {
                assert_eq!(
                    next(&mut input).message,
                    Request::Observe { run: run.clone() }
                );
                output.write_all(&[0, 0, 0, 0]).unwrap();
            }
        }
        let stop = next(&mut input);
        verify_supervisor(verifier, stop.owner).unwrap();
        assert_eq!(stop.message, Request::Stop { run: run.clone() });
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
            stop.id,
            Reply::Stopped {
                generation: run.generation,
                outcome: StopOutcome::Stopped,
            },
        );
    }
}
