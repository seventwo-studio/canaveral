// Built as an example in a private archive of the caller's driver ref.
use canaveral_vm::{
    apple::{AppleDriver, NativeBackend},
    Architecture, Boot, BootDisk, Driver, InstanceHandle, Network, SupervisorToken, VmSpec,
    VmState,
};
use serde::{Deserialize, Serialize};
use std::{
    env, fs,
    io::{self, Read, Write},
    net::Shutdown,
    os::unix::{net::UnixStream, process::ExitStatusExt},
    path::PathBuf,
    process::{Child, Command, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};
use uuid::Uuid;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

#[derive(Clone)]
struct Trial {
    artifacts: PathBuf,
    state: PathBuf,
    helper: PathBuf,
    evidence: PathBuf,
    readiness: PathBuf,
}

#[derive(Serialize, Deserialize)]
struct Launch {
    installation: Uuid,
    workload: Uuid,
    owner: SupervisorToken,
}

#[derive(Serialize, Deserialize)]
struct Ready {
    instance: InstanceHandle,
    generation: Uuid,
    deadline_ms: u64,
    vsock_exchanged: bool,
}

fn wait_for<T>(timeout: Duration, mut poll: impl FnMut() -> Result<Option<T>>) -> Result<T> {
    let end = Instant::now() + timeout;
    loop {
        if let Some(value) = poll()? {
            return Ok(value);
        }
        if Instant::now() >= end {
            return Err("timed out waiting for rehearsal evidence".into());
        }
        thread::sleep(Duration::from_millis(25));
    }
}

impl Trial {
    fn driver(&self, installation: Uuid) -> Result<AppleDriver<NativeBackend>> {
        let backend = NativeBackend::new(self.helper.clone())?
            .with_reconnect_grace(Duration::from_secs(5))?;
        Ok(AppleDriver::new(self.state.clone(), installation, backend)?)
    }

    fn launch(&self) -> Result<()> {
        let launch: Launch = serde_json::from_reader(io::stdin().lock())?;
        let apple = self.driver(launch.installation)?;
        let driver = apple.for_supervisor(&launch.owner);
        let probe = driver.probe()?;
        if !probe.accelerator_present || !probe.architectures.contains(&Architecture::Aarch64) {
            return Err("Apple virtualization support unavailable".into());
        }
        let digest = fs::read_to_string(self.artifacts.join("raw.sha256"))?;
        let mut sha256 = [0; 32];
        for (index, byte) in sha256.iter_mut().enumerate() {
            *byte = u8::from_str_radix(&digest[index * 2..index * 2 + 2], 16)?;
        }
        let guest = driver.prepare(
            launch.workload,
            &VmSpec {
                architecture: Architecture::Aarch64,
                vcpus: 2,
                memory_mib: 2048,
                disk: BootDisk {
                    base: self.artifacts.join("base.raw"),
                    sha256,
                },
                boot: Boot::Kernel {
                    kernel: self.artifacts.join("kernel"),
                    initrd: Some(self.artifacts.join("rehearsal-initrd")),
                    command_line: "root=LABEL=cloudimg-rootfs ro console=hvc0 rdinit=/cnv-lab-init"
                        .into(),
                },
                network: Network::None,
                serial_log: true,
                agent_channel: true,
            },
        )?;
        let run = driver.start_paused(&guest.instance)?;
        let due = driver
            .continuous_now()?
            .checked_add(Duration::from_secs(35))
            .ok_or("deadline overflow")?;
        driver.arm_deadline(&run, due, 1)?;
        driver.resume(&run)?;
        let serial = guest.serial_log.ok_or("driver returned no serial log")?;
        wait_for(Duration::from_secs(24), || {
            let ready = Command::new("/usr/bin/awk")
                .arg("-f")
                .arg(&self.readiness)
                .arg(&serial)
                .stderr(Stdio::null())
                .status()?
                .success();
            Ok(ready.then_some(()))
        })?;
        println!("Guest root mounted and userspace ready through serial.");
        fs::copy(&serial, self.evidence.join("guest-serial.log"))?;
        let vsock_exchanged = if let Some(path) = guest.agent_socket {
            match exchange_vsock(path) {
                Ok(()) => {
                    println!("Real vsock exchange passed through the helper relay.");
                    true
                }
                Err(error) => {
                    println!("Vsock exchange failed: {error}");
                    false
                }
            }
        } else {
            println!("Driver returned no agent socket.");
            false
        };
        let notice = Ready {
            instance: run.instance,
            generation: run.generation,
            deadline_ms: due.elapsed().as_millis().try_into()?,
            vsock_exchanged,
        };
        let stage = self.artifacts.join("ready.tmp");
        fs::write(&stage, serde_json::to_vec(&notice)?)?;
        fs::rename(stage, self.artifacts.join("ready.json"))?;
        loop {
            thread::park();
        }
    }

    fn supervise(&self) -> Result<()> {
        let launch = Launch {
            installation: Uuid::new_v4(),
            workload: Uuid::new_v4(),
            owner: SupervisorToken::issue(),
        };
        let mut arguments = env::args_os();
        arguments.next();
        let launcher_log = fs::File::create(self.evidence.join("launcher.log"))?;
        let mut child = Launcher(
            Command::new(env::current_exe()?)
                .args(arguments)
                .arg("--launcher")
                .stdin(Stdio::piped())
                .stdout(launcher_log.try_clone()?)
                .stderr(launcher_log)
                .spawn()?,
        );
        let mut input = child.0.stdin.take().ok_or("launcher stdin unavailable")?;
        serde_json::to_writer(&mut input, &launch)?;
        drop(input);

        let directory = self.state.join(launch.workload.to_string());
        let observer = self.driver(launch.installation)?;
        let successor = observer.for_supervisor(&launch.owner);
        let now_ms = || -> Result<u64> {
            Ok(observer
                .continuous_now()?
                .elapsed()
                .as_millis()
                .try_into()?)
        };
        let proof = directory.join("framework-stopped.json");
        let result: Result<()> = (|| {
            let ready: Ready = wait_for(Duration::from_secs(55), || {
                if let Some(status) = child.0.try_wait()? {
                    return Err(format!("launcher exited before becoming ready: {status}").into());
                }
                match fs::read(self.artifacts.join("ready.json")) {
                    Ok(bytes) => Ok(Some(serde_json::from_slice(&bytes)?)),
                    Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
                    Err(error) => Err(error.into()),
                }
            })?;
            let kill_at = ready.deadline_ms.saturating_sub(2_000);
            wait_for(Duration::from_secs(35), || {
                Ok((now_ms()? >= kill_at).then_some(()))
            })?;
            let killed_at = now_ms()?;
            if killed_at >= ready.deadline_ms || proof.exists() {
                return Err("launcher loss could not be induced before deadline".into());
            }
            child.0.kill()?;
            if child.0.wait()?.signal() != Some(9) {
                return Err("launcher did not exit from SIGKILL".into());
            }
            println!(
                "Launcher killed at {killed_at} ms. Lease due at {} ms.",
                ready.deadline_ms
            );
            let stop_at = wait_for(Duration::from_secs(7), || {
                if !proof.exists() {
                    return Ok(None);
                }
                let stopped: Uuid = serde_json::from_slice(&fs::read(&proof)?)?;
                if stopped != ready.generation {
                    return Err("framework stop proof belongs to another generation".into());
                }
                Ok(Some(now_ms()?))
            })?;
            println!("Generation-matched framework stop observed at {stop_at} ms.");
            let state = successor.observe(&ready.instance)?.state;
            if state != VmState::Stopped {
                return Err(format!("fresh driver observed {state:?} after helper stop").into());
            }
            println!("Fresh driver observed a stopped guest and did not adopt an executing run.");
            if stop_at < ready.deadline_ms || stop_at >= killed_at + 5_000 {
                return Err("stop proof was outside the deadline-before-grace window".into());
            }
            if !ready.vsock_exchanged {
                return Err("vsock exchange was not proven".into());
            }
            Ok(())
        })();

        if let Err(ref error) = result {
            eprintln!("First rehearsal error: {error}");
            if child.0.try_wait()?.is_none() {
                child.0.kill()?;
                child.0.wait()?;
            }
        }
        let inventory = observer.list()?;
        println!("Driver inventory before cleanup: {}", inventory.len());
        if let Some(owned) = inventory.first() {
            let serial = directory.join("serial.log");
            if serial.is_file() {
                fs::copy(&serial, self.evidence.join("guest-serial.log"))?;
            }
            let handle = &owned.instance;
            let stopped = wait_for(Duration::from_secs(7), || {
                Ok(
                    matches!(successor.observe(handle), Ok(o) if o.state == VmState::Stopped)
                        .then_some(()),
                )
            });
            if stopped.is_err() {
                return Err("driver could not confirm stop for cleanup".into());
            }
            successor.destroy(handle)?;
        }
        let remaining = observer.list()?.len();
        println!("Driver inventory after cleanup: {remaining}");
        if remaining != 0 {
            return Err("driver inventory is not empty".into());
        }
        result
    }
}

struct Launcher(Child);

impl Drop for Launcher {
    fn drop(&mut self) {
        if matches!(self.0.try_wait(), Ok(None)) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

fn exchange_vsock(path: PathBuf) -> Result<()> {
    let (send, receive) = mpsc::sync_channel(1);
    // Connecting to a full Unix socket backlog can block even before read
    // and write timeouts apply. Keep launcher progress independent of it.
    thread::spawn(move || {
        let end = Instant::now() + Duration::from_secs(4);
        let result = loop {
            match probe_vsock(&path) {
                Ok(()) => break Ok(()),
                Err(error) if Instant::now() >= end => break Err(error),
                Err(_) => thread::sleep(Duration::from_millis(25)),
            }
        };
        let _ = send.send(result);
    });
    Ok(receive.recv_timeout(Duration::from_secs(5))??)
}

fn probe_vsock(path: &PathBuf) -> io::Result<()> {
    let mut socket = UnixStream::connect(path)?;
    socket.set_read_timeout(Some(Duration::from_millis(350)))?;
    socket.set_write_timeout(Some(Duration::from_millis(350)))?;
    let probe = b"canaveral-lab-vsock";
    socket.write_all(probe)?;
    socket.shutdown(Shutdown::Write)?;
    let mut echoed = [0; 19];
    socket.read_exact(&mut echoed)?;
    if &echoed != probe {
        return Err(io::Error::other("guest replied with different bytes"));
    }
    Ok(())
}

fn main() -> Result<()> {
    let mut args = env::args_os().skip(1);
    let mut next = || {
        args.next()
            .map(PathBuf::from)
            .ok_or("missing rehearsal path")
    };
    let trial = Trial {
        artifacts: next()?,
        state: next()?,
        helper: next()?,
        evidence: next()?,
        readiness: next()?,
    };
    if args
        .next()
        .as_deref()
        .is_some_and(|arg| arg == "--launcher")
    {
        trial.launch()
    } else {
        trial.supervise()
    }
}
