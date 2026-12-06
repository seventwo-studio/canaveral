use super::{
    args, current_boot, disk,
    process::{self, Identity, Process, PROCESS_TOKEN_ENV},
    quiet_command, remove_socket,
    wire::{self, BootInstant, Status},
    HALT, QMP_SOCKET, QMP_TIMEOUT, RECORD, RUN, WATCH_SOCKET,
};
use crate::{DriverError, Result};
use rustix::{
    event::{poll, PollFd, PollFlags},
    fd::OwnedFd,
    fs::Mode,
    net::sockopt::socket_peercred,
    process::{self as os_process, Signal},
    time::{
        timerfd_create, timerfd_settime, Itimerspec, TimerfdClockId, TimerfdFlags,
        TimerfdTimerFlags, Timespec,
    },
};
use serde::{Deserialize, Serialize};
use std::{
    ffi::OsString,
    fs,
    io::{self, BufReader, Read, Write},
    os::unix::net::{UnixListener, UnixStream},
    path::Path,
    process::{Child, Stdio},
    time::Duration,
};
use uuid::Uuid;

pub(super) const WATCH: &str = "__canaveral-qemu-watch";
const BOOTSTRAP: &str = "__canaveral-qemu-exec";
const IPC_TIMEOUT: Duration = Duration::from_millis(40);
const QUIT_GRACE: Duration = Duration::from_millis(150);
const TERM_GRACE: Duration = Duration::from_millis(150);
const KILL_GRACE: Duration = Duration::from_millis(250);
const CGROUP_GRACE: Duration = Duration::from_millis(350);

#[derive(Serialize, Deserialize)]
struct Arm {
    generation: Uuid,
    deadline_ns: u64,
}

/// Dispatch these private invocations before parsing the normal daemon CLI.
/// Pass arguments with the executable name removed. Suppress helper argv and
/// environment diagnostics, and exit with status 1 when a helper fails.
pub fn run_helper(arguments: &[OsString]) -> Option<io::Result<()>> {
    match arguments.first()?.to_str()? {
        WATCH => Some((|| {
            let [_, dir, generation] = arguments else {
                return Err(io::ErrorKind::InvalidInput.into());
            };
            let generation = generation
                .to_str()
                .and_then(|value| value.parse().ok())
                .ok_or(io::ErrorKind::InvalidInput)?;
            watch(Path::new(dir), generation)
        })()),
        BOOTSTRAP => Some(bootstrap(&arguments[1..])),
        _ => None,
    }
}

fn bootstrap(arguments: &[OsString]) -> io::Result<()> {
    let [cgroup, binary, arguments @ ..] = arguments else {
        return Err(io::ErrorKind::InvalidInput.into());
    };
    if !cgroup.is_empty() {
        // "0" moves only this process. A numeric PID supplied by the
        // parent could target a recycled PID if bootstrap exited early.
        fs::write(Path::new(cgroup).join("cgroup.procs"), b"0")?;
    }
    let token = std::env::var_os(PROCESS_TOKEN_ENV).ok_or(io::ErrorKind::PermissionDenied)?;
    // EOF means the watchdog died or abandoned launch before authorizing exec.
    let mut go = [0];
    io::stdin().read_exact(&mut go)?;
    if go != [1] {
        return Err(io::ErrorKind::InvalidData.into());
    }
    os_process::umask(Mode::from_raw_mode(0o077));
    let mut command = quiet_command(Path::new(binary));
    command.args(arguments).env(PROCESS_TOKEN_ENV, token);
    Err(process::NativeExec::new(&command)?.exec())
}

fn watch(dir: &Path, generation: Uuid) -> io::Result<()> {
    let root = dir.parent().ok_or(io::ErrorKind::InvalidInput)?;
    let id = dir
        .file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| name.parse().ok())
        .ok_or(io::ErrorKind::InvalidInput)?;
    disk::private_directory(root)?;
    let lock = disk::lock(root, id, BootInstant::after(super::START_TIMEOUT))?;
    disk::private_directory(dir)?;
    let owner: super::Record = disk::read(&dir.join(RECORD))?;
    let mut run: super::Run = disk::read(&dir.join(RUN))?;
    let boot = current_boot()?;
    if run.generation != generation
        || owner.handle.id != id
        || run.boot != boot
        || run.identity.is_some()
        || BootInstant::from_nanos(run.startup_deadline_ns).expired()
    {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    if (run.software && !cfg!(feature = "testing")) || (!run.software && !super::kvm_available()) {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    let arguments = args::build(&owner.spec, dir, run.software)?;
    for path in [
        dir.join(QMP_SOCKET),
        dir.join(WATCH_SOCKET),
        owner.spec.agent_socket,
    ] {
        remove_socket(&path)?;
    }
    os_process::umask(Mode::from_raw_mode(0o077));
    let listener = UnixListener::bind(dir.join(WATCH_SOCKET))?;
    listener.set_nonblocking(true)?;

    let cgroup = run.cgroup(id);
    if let Some(subtree) = &run.cgroup_subtree {
        validate_cgroup(subtree)?;
    }
    if let Some(path) = &cgroup {
        fs::create_dir(path)?;
        fs::OpenOptions::new()
            .write(true)
            .open(path.join("cgroup.kill"))?;
    }
    let token = Uuid::new_v4();
    let mut command = quiet_command(&run.helper);
    command
        .arg(BOOTSTRAP)
        .arg(
            cgroup
                .as_deref()
                .map_or_else(|| std::ffi::OsStr::new(""), Path::as_os_str),
        )
        .arg(&run.qemu)
        .args(arguments)
        .current_dir(dir)
        .env(PROCESS_TOKEN_ENV, token.to_string())
        .stdin(Stdio::piped());
    process::configure_child(&mut command);
    let mut child = process::spawn_native(&mut command)?;

    #[cfg(feature = "testing")]
    if run.cut_after_spawn {
        // Simulate losing the watchdog after spawn and before writing the PID.
        // The child has PDEATHSIG and has not received authorization to exec.
        std::process::exit(1);
    }

    let process = match permit_exec(dir, &mut run, &mut child, token) {
        Ok(process) => process,
        Err(error) => {
            drop(child.stdin.take());
            let _ = child.kill();
            let _ = child.wait();
            return Err(error);
        }
    };
    drop(lock);
    if let Err(error) = supervise(dir, root, id, &run, &process, &mut child, &listener) {
        let _ = process.signal(Signal::KILL);
        return Err(error);
    }
    Ok(())
}

fn permit_exec(
    dir: &Path,
    run: &mut super::Run,
    child: &mut Child,
    token: Uuid,
) -> io::Result<Process> {
    let identity = Identity::record(child.id(), token)?;
    let process = identity.open()?.ok_or(io::ErrorKind::NotFound)?;
    run.identity = Some(identity);
    disk::write(&dir.join(RUN), run)?;
    let mut gate = child.stdin.take().ok_or(io::ErrorKind::BrokenPipe)?;
    gate.write_all(&[1])?;
    Ok(process)
}

fn supervise(
    dir: &Path,
    root: &Path,
    id: Uuid,
    run: &super::Run,
    process: &Process,
    child: &mut Child,
    listener: &UnixListener,
) -> io::Result<()> {
    let timer = timerfd_create(TimerfdClockId::Boottime, TimerfdFlags::CLOEXEC)?;
    let mut deadline: Option<BootInstant> = None;
    loop {
        if child.try_wait()?.is_some() {
            let _ = empty_cgroup(id, run);
            return Ok(());
        }
        if deadline.is_some_and(BootInstant::expired) {
            // The daemon may be stopped while it holds this lock. The
            // watchdog still signals its pidfd, but cannot certify a QMP
            // halt against a concurrent resume unless it owns the lock.
            let lock = disk::lock(root, id, BootInstant::now()).ok();
            let _ = stop(dir, id, run, process, lock.is_some());
            if child.try_wait()?.is_some() {
                return Ok(());
            }
            BootInstant::after(IPC_TIMEOUT).sleep_slice();
            continue;
        }
        let mut fds = [
            process.poll_fd(),
            PollFd::new(&timer, PollFlags::IN),
            PollFd::new(listener, PollFlags::IN),
        ];
        match poll(&mut fds, None) {
            Ok(_) => {}
            Err(rustix::io::Errno::INTR) => continue,
            Err(error) => return Err(error.into()),
        }
        if !fds[2].revents().contains(PollFlags::IN) || deadline.is_some_and(BootInstant::expired) {
            continue;
        }
        match listener.accept() {
            Ok((socket, _)) => {
                let io_deadline = BootInstant::after(IPC_TIMEOUT);
                let io_deadline = deadline.map_or(io_deadline, |armed| armed.min(io_deadline));
                let _ = accept_arm(socket, &timer, run.generation, &mut deadline, io_deadline);
            }
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                ) => {}
            Err(error) => return Err(error),
        }
    }
}

fn accept_arm(
    stream: UnixStream,
    timer: &OwnedFd,
    generation: Uuid,
    deadline: &mut Option<BootInstant>,
    limit: BootInstant,
) -> io::Result<()> {
    if socket_peercred(&stream)?.uid != os_process::geteuid() {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    stream.set_nonblocking(true)?;
    let mut reader = BufReader::new(stream);
    let request: Arm = serde_json::from_slice(&wire::read_line(&mut reader, limit)?)?;
    let mut accepted =
        request.generation == generation && !deadline.is_some_and(BootInstant::expired);
    if accepted {
        let value = Duration::from_nanos(request.deadline_ns);
        timerfd_settime(
            timer,
            TimerfdTimerFlags::ABSTIME,
            &Itimerspec {
                it_interval: Timespec {
                    tv_sec: 0,
                    tv_nsec: 0,
                },
                it_value: Timespec {
                    tv_sec: value.as_secs() as i64,
                    tv_nsec: value.subsec_nanos().into(),
                },
            },
        )?;
        // If the watchdog was descheduled in settime, the old deadline
        // still governs. The loop checks it before polling the new timer.
        accepted = !deadline.is_some_and(BootInstant::expired);
        if accepted {
            *deadline = Some(BootInstant::from_nanos(request.deadline_ns));
        }
    }
    wire::write_all(
        reader.get_mut(),
        if accepted { b"ok\n" } else { b"no\n" },
        limit,
    )
}

pub(super) fn arm(dir: &Path, generation: Uuid, deadline_ns: u64) -> Result<()> {
    let limit = BootInstant::after(QMP_TIMEOUT);
    let exchange = || -> io::Result<Vec<u8>> {
        let mut stream = wire::connect(&dir.join(WATCH_SOCKET), limit)?;
        if socket_peercred(&stream)?.uid != os_process::geteuid() {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let mut request = serde_json::to_vec(&Arm {
            generation,
            deadline_ns,
        })?;
        request.push(b'\n');
        wire::write_all(&mut stream, &request, limit)?;
        wire::read_line(&mut BufReader::new(stream), limit)
    };
    match exchange().as_deref() {
        Ok(b"ok\n") => Ok(()),
        Ok(b"no\n") => Err(DriverError::Refused(
            "deadline or launch generation expired",
        )),
        _ => Err(DriverError::OutcomeUnknown(
            "watchdog acknowledgement unavailable",
        )),
    }
}

pub(super) fn validate_cgroup(path: &Path) -> io::Result<()> {
    // CGROUP2_SUPER_MAGIC from Linux uapi/linux/magic.h.
    if rustix::fs::statfs(path)?.f_type != 0x63677270 {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    Ok(())
}

fn cgroup_empty(path: &Path) -> io::Result<bool> {
    match fs::read_to_string(path.join("cgroup.events")) {
        Ok(events) => match events.lines().find(|line| line.starts_with("populated ")) {
            Some("populated 0") => Ok(true),
            Some("populated 1") => Ok(false),
            _ => Err(io::ErrorKind::InvalidData.into()),
        },
        Err(error) if error.kind() == io::ErrorKind::NotFound && !path.try_exists()? => Ok(true),
        Err(error) => Err(error),
    }
}

fn cgroup_kill(path: &Path) -> io::Result<()> {
    let deadline = BootInstant::after(CGROUP_GRACE);
    if cgroup_empty(path)? {
        return Ok(());
    }
    match fs::write(path.join("cgroup.kill"), b"1") {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound && !path.try_exists()? => {
            return Ok(())
        }
        Err(error) => return Err(error),
    }
    while !cgroup_empty(path)? {
        if deadline.expired() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        deadline.sleep_slice();
    }
    Ok(())
}

pub(super) fn empty_cgroup(id: Uuid, run: &super::Run) -> Result<()> {
    if let Some(cgroup) = run.cgroup(id) {
        cgroup_kill(&cgroup)
            .map_err(|_| DriverError::OutcomeUnknown("cannot empty instance cgroup"))?;
        remove_cgroup(id, run)?;
    }
    Ok(())
}

pub(super) fn verify_empty(id: Uuid, run: &super::Run) -> Result<()> {
    if let Some(path) = run.cgroup(id) {
        if !matches!(cgroup_empty(&path), Ok(true)) {
            return Err(DriverError::OutcomeUnknown(
                "cannot verify empty instance cgroup",
            ));
        }
    }
    Ok(())
}

pub(super) fn remove_cgroup(id: Uuid, run: &super::Run) -> Result<()> {
    if let Some(path) = run.cgroup(id) {
        match fs::remove_dir(path) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(_) => return Err(DriverError::Failed("cannot remove empty instance cgroup")),
        }
    }
    Ok(())
}

pub(super) fn stop(
    dir: &Path,
    id: Uuid,
    run: &super::Run,
    process: &Process,
    exclusive: bool,
) -> Result<()> {
    let unknown = || DriverError::OutcomeUnknown("cannot verify workload stop");
    let deadline = BootInstant::after(QMP_TIMEOUT);
    let halted = (|| -> io::Result<bool> {
        let mut qmp = process.qmp(dir, deadline)?;
        if qmp.status(deadline)? == Status::Running {
            qmp.command("stop", deadline)?;
        }
        Ok(qmp.status(deadline)? != Status::Running)
    })();

    // Recording halt before exit lets a restarted driver recover the same
    // proof. An exclusive caller prevents cont after this marker is written.
    let proof = matches!(halted, Ok(true))
        && exclusive
        && disk::write(&dir.join(HALT), &run.generation).is_ok();

    let deadline = BootInstant::after(QMP_TIMEOUT);
    if let Ok(mut qmp) = process.qmp(dir, deadline) {
        let _ = qmp.command("quit", deadline);
    }
    if !process
        .wait_for_exit(BootInstant::after(QUIT_GRACE))
        .unwrap_or(false)
    {
        let _ = process.signal(Signal::TERM);
        if !process
            .wait_for_exit(BootInstant::after(TERM_GRACE))
            .unwrap_or(false)
        {
            let _ = process.signal(Signal::KILL);
            let _ = process.wait_for_exit(BootInstant::after(KILL_GRACE));
        }
    }
    empty_cgroup(id, run).map_err(|_| unknown())?;
    if !process.exited().map_err(|_| unknown())? {
        return Err(unknown());
    }
    if exclusive && (proof || super::stopped_state(dir, run)? == crate::Observation::Stopped) {
        Ok(())
    } else {
        Err(DriverError::OutcomeUnknown(
            "process exited without confirmed vCPU halt",
        ))
    }
}
