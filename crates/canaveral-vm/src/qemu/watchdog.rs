use super::{
    args, current_boot, disk,
    process::{self, Identity, Process, PROCESS_TOKEN_ENV},
    quiet_command, remove_socket,
    wire::{self, BootInstant, Status},
    AGENT_SOCKET, QMP_SOCKET, QMP_TIMEOUT, RECORD, RUN, WATCH_SOCKET,
};
use crate::{DriverError, Result};
use crate::{ErrorCode, StopOutcome};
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
    fs::{self, File},
    io::{self, BufReader, Read, Write},
    os::fd::AsRawFd,
    os::unix::net::{UnixListener, UnixStream},
    path::Path,
    process::{Child, Stdio},
    time::Duration,
};
use uuid::Uuid;

struct KillWorkload(File);

impl Drop for KillWorkload {
    fn drop(&mut self) {
        let _ = (&self.0).write_all(b"1");
    }
}

pub(super) const WATCH: &str = "__canaveral-qemu-watch";
const TPM_BOOTSTRAP: &str = "__canaveral-tpm-exec";
const BOOTSTRAP: &str = "__canaveral-qemu-exec";
const IPC_TIMEOUT: Duration = Duration::from_millis(40);
const QUIT_GRACE: Duration = Duration::from_millis(150);
const TERM_GRACE: Duration = Duration::from_millis(150);
const KILL_GRACE: Duration = Duration::from_millis(250);
const CGROUP_GRACE: Duration = Duration::from_millis(350);

#[derive(Serialize, Deserialize)]
struct DeadlineRequest {
    generation: Uuid,
    update: Option<(u64, u64)>,
}

#[derive(Default)]
struct Deadline {
    instant: Option<BootInstant>,
    epoch: Option<u64>,
}

/// Dispatch these private invocations before parsing the normal daemon CLI.
/// Pass arguments with the executable name removed. Suppress helper argv and
/// environment diagnostics, and exit with status 1 when a helper fails.
pub fn run_helper(arguments: &[OsString]) -> Option<io::Result<()>> {
    match arguments.first()?.to_str()? {
        WATCH => Some((|| {
            let [_, dir, generation, fd] = arguments else {
                return Err(io::ErrorKind::InvalidInput.into());
            };
            let generation = generation
                .to_str()
                .and_then(|value| value.parse().ok())
                .ok_or(io::ErrorKind::InvalidInput)?;
            let dir = Path::new(dir);
            let result =
                process::take_inherited_base(fd).and_then(|base| watch(dir, generation, base));
            if result.is_err() {
                record_unclassified_failure(dir, generation);
            }
            result
        })()),
        BOOTSTRAP => Some(bootstrap(&arguments[1..])),
        TPM_BOOTSTRAP => Some(tpm_bootstrap(&arguments[1..])),
        super::firecracker_adapter::ENTRY => Some(super::firecracker_adapter::run(&arguments[1..])),
        _ => None,
    }
}

fn record_unclassified_failure(dir: &Path, generation: Uuid) {
    let (Some(root), Some(id)) = (
        dir.parent(),
        dir.file_name()
            .and_then(|name| name.to_str())
            .and_then(|name| name.parse().ok()),
    ) else {
        return;
    };
    if disk::private_directory(root).is_err() || disk::private_directory(dir).is_err() {
        return;
    }
    let Ok(_lock) = disk::lock(root, id, BootInstant::after(IPC_TIMEOUT)) else {
        return;
    };
    if let Ok(Some(run)) = super::read_run(dir) {
        if run.generation == generation
            && super::validate_namespace(&run).is_ok()
            && matches!(super::read_launch_error(dir, &run), Ok(None))
        {
            super::launch_error(
                dir,
                generation,
                ErrorCode::CannotLaunchWatchdog,
                "watchdog could not complete its work",
            );
        }
    }
}

fn authorize_exec() -> io::Result<()> {
    // EOF means the watchdog died or abandoned launch before authorizing exec.
    let mut go = [0];
    io::stdin().read_exact(&mut go)?;
    if go != [1] {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(())
}

fn tpm_bootstrap(arguments: &[OsString]) -> io::Result<()> {
    let [cgroup, binary, expected, generation] = arguments else {
        return Err(io::ErrorKind::InvalidInput.into());
    };
    if !cgroup.is_empty() {
        fs::write(Path::new(cgroup).join("cgroup.procs"), b"0")?;
    }
    authorize_exec()?;
    os_process::umask(Mode::from_raw_mode(0o077));
    let token = std::env::var_os(PROCESS_TOKEN_ENV).ok_or(io::ErrorKind::PermissionDenied)?;
    let mut command = quiet_command(Path::new(binary));
    let (owner, phase) = serde_json::from_slice(expected.as_encoded_bytes())?;
    let generation = generation
        .to_str()
        .and_then(|value| value.parse().ok())
        .ok_or(io::ErrorKind::InvalidInput)?;
    let (state, _) =
        super::windows::verify_tpm(&owner, Path::new("."), phase).map_err(|error| {
            record_failure(
                Path::new("."),
                generation,
                ErrorCode::WindowsTpmStateUnverified,
                "cannot verify permanent TPM state",
                error,
            )
        })?;
    rustix::io::fcntl_setfd(&state, rustix::io::FdFlags::empty())?;
    command
        .args(super::windows::tpm_args(Path::new(&format!(
            "/proc/self/fd/{}",
            state.as_raw_fd()
        )))?)
        .env(PROCESS_TOKEN_ENV, token);
    Err(process::NativeExec::new(&command)?.exec())
}

fn bootstrap(arguments: &[OsString]) -> io::Result<()> {
    let [cgroup, fd, stamp, generation, startup_deadline, binary, windows, arguments @ ..] =
        arguments
    else {
        return Err(io::ErrorKind::InvalidInput.into());
    };
    let base = process::take_inherited_base(fd)?;
    let stamp: disk::BaseStamp = serde_json::from_slice(stamp.as_encoded_bytes())?;
    let generation = generation
        .to_str()
        .and_then(|value| value.parse().ok())
        .ok_or(io::ErrorKind::InvalidInput)?;
    let startup_deadline = startup_deadline
        .to_str()
        .and_then(|value| value.parse().ok())
        .map(BootInstant::from_nanos)
        .ok_or(io::ErrorKind::InvalidInput)?;
    if !cgroup.is_empty() {
        // "0" moves only this process. A numeric PID supplied by the
        // parent could target a recycled PID if bootstrap exited early.
        fs::write(Path::new(cgroup).join("cgroup.procs"), b"0").map_err(|error| {
            record_failure(
                Path::new("."),
                generation,
                ErrorCode::CgroupDelegationUnavailable,
                "cannot join workload cgroup",
                error,
            )
        })?;
    }
    let token = std::env::var_os(PROCESS_TOKEN_ENV).ok_or(io::ErrorKind::PermissionDenied)?;
    authorize_exec()?;
    #[cfg(feature = "testing")]
    hold_for_fixture(
        Path::new("fixture-block-exec"),
        Path::new("fixture-exec-held"),
    )?;
    os_process::umask(Mode::from_raw_mode(0o077));
    let mut command = quiet_command(Path::new(binary));
    command.args(arguments).env(PROCESS_TOKEN_ENV, token);
    let _windows_assets = if windows.is_empty() {
        Vec::new()
    } else {
        #[cfg(feature = "testing")]
        if Path::new("fixture-block-windows-handoff").exists() {
            fs::write("fixture-windows-handoff", b"")?;
            let deadline = BootInstant::after(super::START_TIMEOUT);
            while Path::new("fixture-block-windows-handoff").exists() {
                if deadline.expired() {
                    return Err(io::ErrorKind::TimedOut.into());
                }
                deadline.sleep_slice();
            }
        }
        let (owner, phase) = serde_json::from_slice(windows.as_encoded_bytes())?;
        super::windows::add_media_descriptors(&owner, phase, &mut command).map_err(|error| {
            record_failure(
                Path::new("."),
                generation,
                ErrorCode::WindowsMediaUnverified,
                "private Windows media or variables changed",
                error,
            )
        })?
    };
    #[cfg(feature = "testing")]
    if Path::new("fixture-block-verified-windows-media").exists() {
        fs::write("fixture-verified-windows-media", b"")?;
        let deadline = BootInstant::after(super::START_TIMEOUT);
        while Path::new("fixture-block-verified-windows-media").exists() {
            if deadline.expired() {
                return Err(io::ErrorKind::TimedOut.into());
            }
            deadline.sleep_slice();
        }
    }
    let executable = process::NativeExec::new(&command).map_err(|error| {
        record_failure(
            Path::new("."),
            generation,
            ErrorCode::CannotLaunchWatchdog,
            "cannot open workload executable",
            error,
        )
    })?;
    stamp.verify(&base).map_err(|error| {
        record_failure(
            Path::new("."),
            generation,
            ErrorCode::BaseImageVerificationFailed,
            "verified base descriptor changed",
            error,
        )
    })?;
    // Opening and checking the executable and base can block. The watchdog
    // authorized this exec within the startup window, so never start the
    // workload after it: the launching start may already have given up.
    if startup_deadline.expired() {
        return Err(record_failure(
            Path::new("."),
            generation,
            ErrorCode::LaunchNotConfirmedWithinStartupWindow,
            "startup window ended before exec",
            io::ErrorKind::TimedOut.into(),
        ));
    }
    let error = executable.exec();
    drop(base);
    Err(record_failure(
        Path::new("."),
        generation,
        ErrorCode::CannotLaunchWatchdog,
        "cannot execute workload",
        error,
    ))
}

/// Block while `marker` exists, after creating `held`. Bounded so a failed
/// test cannot leave the process behind.
#[cfg(feature = "testing")]
fn hold_for_fixture(marker: &Path, held: &Path) -> io::Result<()> {
    if marker.exists() {
        fs::write(held, b"")?;
        let limit = BootInstant::after(Duration::from_secs(15));
        while marker.exists() && !limit.expired() {
            limit.sleep_slice();
        }
    }
    Ok(())
}

fn record_failure(
    dir: &Path,
    generation: Uuid,
    code: ErrorCode,
    detail: &'static str,
    error: io::Error,
) -> io::Error {
    super::launch_error(dir, generation, code, detail);
    error
}

fn watch(dir: &Path, generation: Uuid, base: File) -> io::Result<()> {
    let root = dir.parent().ok_or(io::ErrorKind::InvalidInput)?;
    let id = dir
        .file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| name.parse().ok())
        .ok_or(io::ErrorKind::InvalidInput)?;
    disk::private_directory(root)?;
    let lock = disk::lock(root, id, BootInstant::after(super::START_TIMEOUT))?;
    disk::private_directory(dir)?;
    let mut owner = super::read_owner(&dir.join(RECORD))?;
    let mut run = super::read_run(dir)
        .map_err(io::Error::other)?
        .ok_or(io::ErrorKind::NotFound)?;
    let boot = current_boot()?;
    super::validate_namespace(&run).map_err(io::Error::other)?;
    if run.generation != generation
        || owner.handle.id != id
        || run.boot != boot
        || run.identity.is_some()
        || run.tpm.is_some()
        || owner.spec.boot.is_windows() != run.windows.is_some()
        || run.windows.is_some() != run.swtpm.is_some()
        || (owner.supervisor_verifier.is_some() && !run.supervised)
        || (owner.firecracker.is_some()
            && (owner.supervisor_verifier.is_none() || run.cgroup_subtree.is_none()))
        || super::halt_recorded(dir, &run).map_err(io::Error::other)?
        || BootInstant::from_nanos(run.startup_deadline_ns).expired()
    {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    if (run.software && !cfg!(feature = "testing")) || (!run.software && !super::kvm_available()) {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    #[cfg(feature = "testing")]
    if dir.join("fixture-block-base-handoff").exists() {
        fs::write(dir.join("fixture-base-handoff"), b"")?;
        let deadline = BootInstant::from_nanos(run.startup_deadline_ns);
        while dir.join("fixture-block-base-handoff").exists() {
            if deadline.expired() {
                return Err(io::ErrorKind::TimedOut.into());
            }
            deadline.sleep_slice();
        }
    }
    run.base_stamp.verify(&base).map_err(|error| {
        record_failure(
            dir,
            generation,
            ErrorCode::BaseImageVerificationFailed,
            "verified base descriptor changed",
            error,
        )
    })?;
    if let Some(windows) = &owner.windows {
        super::windows::verify_assets(windows, dir)?;
        if Some(super::windows::phase(windows, dir)?) != run.windows {
            return Err(io::ErrorKind::InvalidData.into());
        }
        remove_socket(&dir.join(super::windows::TPM_SOCKET))?;
    }
    let arguments = if owner.firecracker.is_some() {
        vec![
            super::firecracker_adapter::ENTRY.to_owned(),
            generation.to_string(),
            base.as_raw_fd().to_string(),
        ]
    } else {
        args::build(
            &owner.spec,
            dir,
            run.software,
            owner.firmware_code.as_deref(),
            base.as_raw_fd(),
            run.windows.map(|phase| (phase, id)),
        )?
    };
    for path in [
        dir.join(QMP_SOCKET),
        dir.join(WATCH_SOCKET),
        dir.join(AGENT_SOCKET),
    ] {
        remove_socket(&path)?;
    }
    os_process::umask(Mode::from_raw_mode(0o077));
    let listener = UnixListener::bind(dir.join(WATCH_SOCKET))?;
    listener.set_nonblocking(true)?;

    let cgroup = run.cgroup(id);
    let delegation = |error| {
        record_failure(
            dir,
            generation,
            ErrorCode::CgroupDelegationUnavailable,
            "cannot create or enter delegated cgroups",
            error,
        )
    };
    let kill_interface = |error| {
        record_failure(
            dir,
            generation,
            ErrorCode::CgroupKillUnavailable,
            "cannot open workload cgroup.kill",
            error,
        )
    };
    #[cfg(feature = "testing")]
    {
        if dir.join("fixture-no-delegation").exists() {
            return Err(delegation(io::ErrorKind::PermissionDenied.into()));
        }
        if dir.join("fixture-no-cgroup-kill").exists() {
            return Err(kill_interface(io::ErrorKind::NotFound.into()));
        }
    }
    if let Some(subtree) = &run.cgroup_subtree {
        validate_cgroup(subtree).map_err(delegation)?;
        require_separate_subtree(subtree).map_err(delegation)?;
        let watchdog = run.watch_cgroup(id).ok_or(io::ErrorKind::InvalidInput)?;
        fs::create_dir(&watchdog).map_err(delegation)?;
        fs::write(watchdog.join("cgroup.procs"), b"0").map_err(delegation)?;
    }
    let kill_workload = if let Some(path) = &cgroup {
        fs::create_dir(path).map_err(delegation)?;
        let file = fs::OpenOptions::new()
            .write(true)
            .open(path.join("cgroup.kill"))
            .map_err(kill_interface)?;
        Some(KillWorkload(file))
    } else {
        None
    };
    // Everything since the intent was read can block. Never spawn a workload
    // bootstrap once the window has ended.
    if BootInstant::from_nanos(run.startup_deadline_ns).expired() {
        return Err(window_ended(
            dir,
            generation,
            "startup window ended before spawn",
        ));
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
        .arg(base.as_raw_fd().to_string())
        .arg(serde_json::to_string(&run.base_stamp)?)
        .arg(generation.to_string())
        .arg(run.startup_deadline_ns.to_string())
        .arg(&run.qemu)
        .arg(
            if let Some(windows) = owner.windows.as_ref().zip(run.windows) {
                serde_json::to_string(&windows)?
            } else {
                String::new()
            },
        )
        .args(arguments)
        .current_dir(dir)
        .env(PROCESS_TOKEN_ENV, token.to_string())
        .stdin(Stdio::piped());
    if owner.firecracker.is_none() && owner.spec.serial_log {
        command.stdout(Stdio::piped());
    }
    if owner.firecracker.is_some() {
        // SAFETY: this single-purpose watchdog creates one workload child.
        // unshare affects only the PID namespace of subsequently created children.
        if unsafe { libc::unshare(libc::CLONE_NEWPID) } != 0 {
            return Err(io::Error::last_os_error());
        }
        process::configure_namespace_init(&mut command);
    } else {
        process::configure_child(&mut command);
    }
    let mut child = process::spawn_with_base(&mut command, Some(base), false).map_err(|error| {
        if error.raw_os_error() == Some(process::CLOSE_RANGE_FAILURE) {
            record_failure(
                dir,
                generation,
                ErrorCode::CloseRangeUnavailable,
                "cannot close inherited descriptors",
                error,
            )
        } else {
            record_failure(
                dir,
                generation,
                ErrorCode::CannotLaunchWatchdog,
                "cannot launch the workload bootstrap",
                error,
            )
        }
    })?;

    #[cfg(feature = "testing")]
    if run.cut == Some(crate::testing::LaunchCut::AfterSpawnBeforeProcessRecord) {
        disk::write(&dir.join("fixture-spawn-cut"), &generation)?;
        // Simulate losing the watchdog after spawn and before writing the PID.
        // The child has PDEATHSIG and has not received authorization to exec.
        std::process::exit(1);
    }

    if let Some(stdout) = child.stdout.take() {
        super::serial::collect(stdout, &dir.join(super::SERIAL_LOG));
    }
    let (process, _tpm_child) = match permit_exec(
        dir,
        &mut run,
        &mut child,
        token,
        cgroup.as_deref(),
        &mut owner,
    ) {
        Ok(children) => children,
        Err(error) => {
            drop(child.stdin.take());
            let _ = child.kill();
            // The bootstrap never received the exec byte, and once reaped it
            // cannot receive it. Its generation is stopped. Without a reap
            // the run stays unverified. The lock is still held. Write the
            // records only while the intent names this generation and no
            // process other than this bootstrap.
            if child.wait().is_ok()
                && super::read_run(dir).ok().flatten().is_some_and(|current| {
                    current.generation == generation
                        && current
                            .identity
                            .as_ref()
                            .is_none_or(|identity| identity.token == token)
                })
            {
                let _ = super::record_end(dir, &run);
                let _ = super::persist_halt(dir, &run, super::HaltEvidence::CancelledBeforeExec);
            }
            return Err(error);
        }
    };
    drop(lock);
    hand_over();
    if let Err(error) = supervise(dir, root, id, &run, &process, &mut child, &listener) {
        drop(kill_workload);
        #[cfg(feature = "testing")]
        if dir.join("fixture-watchdog-error").exists() {
            let _ = fs::write(dir.join("fixture-watchdog-error-parked"), b"");
            let limit = BootInstant::after(Duration::from_secs(20));
            while dir.join("fixture-watchdog-error").exists() && !limit.expired() {
                limit.sleep_slice();
            }
        }
        process.signal_group(Signal::KILL, true);
        let _ = child.wait();
        return Err(error);
    }
    Ok(())
}

/// Tell the launching start that the launch is recorded and the instance
/// lock is released. Standard output is the start's end of a socket pair,
/// and exiting closes it instead. Never block or raise SIGPIPE here.
fn hand_over() {
    // SAFETY: descriptor 1 stays open for the life of this process.
    let output = unsafe { rustix::fd::BorrowedFd::borrow_raw(1) };
    while let Err(rustix::io::Errno::INTR) = rustix::net::send(
        output,
        &[1],
        rustix::net::SendFlags::NOSIGNAL | rustix::net::SendFlags::DONTWAIT,
    ) {}
    // End of file also reports the handover, even if the byte was not sent.
    let _ = rustix::net::shutdown(output, rustix::net::Shutdown::Write);
}

fn window_ended(dir: &Path, generation: Uuid, detail: &'static str) -> io::Error {
    record_failure(
        dir,
        generation,
        ErrorCode::LaunchNotConfirmedWithinStartupWindow,
        detail,
        io::ErrorKind::TimedOut.into(),
    )
}

fn permit_exec(
    dir: &Path,
    run: &mut super::Run,
    child: &mut Child,
    token: Uuid,
    cgroup: Option<&Path>,
    owner: &mut crate::qemu_owner::Record,
) -> io::Result<(Process, Option<TpmChild>)> {
    let identity = Identity::record(child.id(), token, cgroup)?;
    let process = identity.open()?.ok_or(io::ErrorKind::NotFound)?;
    let tpm = if let Some(binary) = &run.swtpm {
        let state_owner = owner
            .windows
            .as_ref()
            .zip(run.windows)
            .ok_or(io::ErrorKind::InvalidData)?;
        let mut command = quiet_command(&run.helper);
        command
            .arg(TPM_BOOTSTRAP)
            .arg(cgroup.map_or_else(|| std::ffi::OsStr::new(""), Path::as_os_str))
            .arg(binary)
            .arg(serde_json::to_string(&state_owner)?)
            .arg(run.generation.to_string())
            .env(PROCESS_TOKEN_ENV, token.to_string())
            .current_dir(dir)
            .stdin(Stdio::piped());
        process::configure_group_member(&mut command, identity.pid);
        let tpm = TpmChild(process::spawn_native(&mut command)?);
        #[cfg(feature = "testing")]
        if dir.join("fixture-tpm-before-record").exists() {
            std::process::exit(86);
        }
        run.tpm = Some(Identity::record(tpm.0.id(), token, cgroup)?);
        Some(tpm)
    } else {
        None
    };
    run.identity = Some(identity);
    super::write_run(dir, run)?;
    #[cfg(feature = "testing")]
    if run.cut == Some(crate::testing::LaunchCut::AfterIdentityBeforeExec) {
        std::process::exit(1);
    }
    #[cfg(feature = "testing")]
    hold_for_fixture(
        &dir.join("fixture-block-identity-write"),
        &dir.join("fixture-identity-write-held"),
    )?;
    let mut tpm = tpm;
    if let Some(sidecar) = &mut tpm {
        let fresh = owner
            .windows
            .as_ref()
            .is_some_and(|windows| windows.tpm_state == crate::qemu_owner::TpmState::Fresh);
        super::windows::reserve_tpm(dir, owner, run.generation, !fresh)?;
        if BootInstant::from_nanos(run.startup_deadline_ns).expired() {
            return Err(window_ended(
                dir,
                run.generation,
                "startup window ended before TPM authorization",
            ));
        }
        send_permit(&mut sidecar.0)?;
        let deadline = BootInstant::from_nanos(run.startup_deadline_ns);
        loop {
            if sidecar.0.try_wait()?.is_some() || deadline.expired() {
                if super::read_launch_error(dir, run).ok().flatten().is_some() {
                    return Err(io::ErrorKind::InvalidData.into());
                }
                return Err(record_failure(
                    dir,
                    run.generation,
                    ErrorCode::SwtpmUnavailable,
                    "TPM did not become ready",
                    io::ErrorKind::TimedOut.into(),
                ));
            }
            if super::windows::socket_ready(dir, deadline)? {
                break;
            }
            deadline.sleep_slice();
        }
        if fresh {
            super::windows::initialize_tpm(dir, deadline).map_err(|error| {
                record_failure(
                    dir,
                    run.generation,
                    ErrorCode::WindowsTpmStateUnverified,
                    "cannot initialize permanent TPM state",
                    error,
                )
            })?;
            // QEMU is permitted only after this record, so a guest never
            // uses a TPM whose initialisation is not durable.
            super::windows::reserve_tpm(dir, owner, run.generation, true)?;
        }
        #[cfg(feature = "testing")]
        if dir.join("fixture-tpm-before-qemu").exists() {
            std::process::exit(86);
        }
    }
    let mut gate = child.stdin.take().ok_or(io::ErrorKind::BrokenPipe)?;
    // The durable write above can stall past the window that the launching
    // start waits for. Recheck the persisted intent last: only a clock read
    // and a one-byte write to an empty pipe follow it.
    let current: super::Run = disk::read(&dir.join(RUN))?;
    if current.generation != run.generation
        || current.identity.as_ref().map(|identity| identity.token) != Some(token)
    {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    if BootInstant::from_nanos(current.startup_deadline_ns).expired() {
        return Err(window_ended(
            dir,
            run.generation,
            "startup window ended before authorization",
        ));
    }
    gate.write_all(&[1])?;
    Ok((process, tpm))
}

fn send_permit(child: &mut Child) -> io::Result<()> {
    child
        .stdin
        .take()
        .ok_or(io::ErrorKind::BrokenPipe)?
        .write_all(&[1])
}

struct TpmChild(Child);

impl Drop for TpmChild {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

pub(super) fn stop_tpm(run: &super::Run, deadline: BootInstant) -> Result<()> {
    if let Some(process) = super::tpm_process(run)? {
        let unknown = |_| DriverError::OutcomeUnknown(ErrorCode::CannotVerifyWorkloadStop);
        process.signal(Signal::TERM).map_err(unknown)?;
        if !process
            .wait_for_exit(BootInstant::after(TERM_GRACE).min(deadline))
            .map_err(unknown)?
        {
            process.signal(Signal::KILL).map_err(unknown)?;
            if !process.wait_for_exit(deadline).map_err(unknown)? {
                return Err(DriverError::OutcomeUnknown(
                    ErrorCode::CannotVerifyWorkloadStop,
                ));
            }
        }
    }
    Ok(())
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
    let mut deadline = Deadline::default();
    let mut enforcing = false;
    let tpm = super::tpm_process(run).map_err(io::Error::other)?;
    loop {
        #[cfg(feature = "testing")]
        if dir.join("fixture-watchdog-error").exists() {
            return Err(io::Error::other("injected watchdog error"));
        }
        if process.exited()? {
            if run.windows.is_some() {
                stop_tpm(run, BootInstant::after(TERM_GRACE + KILL_GRACE))
                    .map_err(io::Error::other)?;
            }
            process.signal_group(Signal::KILL, true);
            let containment = empty_cgroup(id, run).is_ok();
            if process.group_empty()? {
                if containment {
                    if let Ok(_lock) = disk::lock(root, id, BootInstant::now()) {
                        if super::read_run(dir)
                            .ok()
                            .flatten()
                            .is_some_and(|current| current.generation == run.generation)
                        {
                            let _ = super::windows::seal_tpm(dir, run);
                            let _ = super::record_end(dir, run);
                        }
                    }
                }
                #[cfg(feature = "testing")]
                if dir.join("fixture-watchdog-exit").exists() {
                    fs::write(dir.join("fixture-watchdog-exit-parked"), b"")?;
                    let limit = BootInstant::after(Duration::from_secs(20));
                    while dir.join("fixture-watchdog-exit").exists() && !limit.expired() {
                        limit.sleep_slice();
                    }
                }
                let _ = child.wait();
                return Ok(());
            }
            BootInstant::after(IPC_TIMEOUT).sleep_slice();
            continue;
        }
        if run.windows.is_some()
            && tpm
                .as_ref()
                .map(Process::exited)
                .transpose()?
                .unwrap_or(true)
        {
            let _ = stop_inner(dir, id, run, process, Some(root), false);
            if !process.exited()? {
                return Err(io::Error::other("TPM exited while QEMU remained live"));
            }
            continue;
        }
        if deadline.instant.is_some_and(BootInstant::expired) {
            // The daemon may be stopped while it holds this lock. The
            // watchdog still signals its pidfd, but cannot certify a QMP
            // halt against a concurrent resume unless it owns the lock.
            if enforcing {
                process.signal_group(Signal::KILL, true);
            } else {
                enforcing = true;
                let _ = stop_inner(dir, id, run, process, Some(root), false);
            }
            BootInstant::after(IPC_TIMEOUT).sleep_slice();
            continue;
        }
        let mut fds = vec![
            process.poll_fd(),
            PollFd::new(&timer, PollFlags::IN),
            PollFd::new(listener, PollFlags::IN),
        ];
        if let Some(tpm) = &tpm {
            fds.push(tpm.poll_fd());
        }
        match poll(&mut fds, None) {
            Ok(_) => {}
            Err(rustix::io::Errno::INTR) => continue,
            Err(error) => return Err(error.into()),
        }
        if !fds[2].revents().contains(PollFlags::IN)
            || deadline.instant.is_some_and(BootInstant::expired)
        {
            continue;
        }
        match listener.accept() {
            Ok((socket, _)) => {
                let io_deadline = BootInstant::after(IPC_TIMEOUT);
                let io_deadline = deadline
                    .instant
                    .map_or(io_deadline, |armed| armed.min(io_deadline));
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
    deadline: &mut Deadline,
    limit: BootInstant,
) -> io::Result<()> {
    if socket_peercred(&stream)?.uid != os_process::geteuid() {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    stream.set_nonblocking(true)?;
    let mut reader = BufReader::new(stream);
    let request: DeadlineRequest = serde_json::from_slice(&wire::read_line(&mut reader, limit)?)?;
    let valid =
        request.generation == generation && !deadline.instant.is_some_and(BootInstant::expired);
    let Some((epoch, deadline_ns)) = request.update else {
        return wire::write_all(
            reader.get_mut(),
            if valid && deadline.instant.is_some() {
                b"ok\n"
            } else {
                b"unarmed\n"
            },
            limit,
        );
    };
    if deadline.epoch.is_some_and(|highest| epoch < highest) {
        return wire::write_all(reader.get_mut(), b"epoch\n", limit);
    }
    let mut accepted = valid;
    if accepted {
        let value = Duration::from_nanos(deadline_ns);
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
        accepted = !deadline.instant.is_some_and(BootInstant::expired);
        if accepted {
            deadline.instant = Some(BootInstant::from_nanos(deadline_ns));
            deadline.epoch = Some(epoch);
        }
    }
    wire::write_all(
        reader.get_mut(),
        if accepted { b"ok\n" } else { b"no\n" },
        limit,
    )
}

pub(super) fn arm(dir: &Path, generation: Uuid, deadline_ns: u64, epoch: u64) -> Result<()> {
    deadline_request(
        dir,
        DeadlineRequest {
            generation,
            update: Some((epoch, deadline_ns)),
        },
    )
}

pub(super) fn check_armed(dir: &Path, generation: Uuid) -> Result<()> {
    deadline_request(
        dir,
        DeadlineRequest {
            generation,
            update: None,
        },
    )
}

fn deadline_request(dir: &Path, request: DeadlineRequest) -> Result<()> {
    let limit = BootInstant::after(QMP_TIMEOUT);
    let exchange = || -> io::Result<Vec<u8>> {
        let mut stream = wire::connect(&dir.join(WATCH_SOCKET), limit)?;
        if socket_peercred(&stream)?.uid != os_process::geteuid() {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let mut request = serde_json::to_vec(&request)?;
        request.push(b'\n');
        wire::write_all(&mut stream, &request, limit)?;
        wire::read_line(&mut BufReader::new(stream), limit)
    };
    match exchange().as_deref() {
        Ok(b"ok\n") => Ok(()),
        Ok(b"epoch\n") => Err(DriverError::Refused(ErrorCode::DeadlineEpochStale)),
        Ok(b"unarmed\n") => Err(DriverError::Refused(ErrorCode::DeadlineRequired)),
        Ok(b"no\n") => Err(DriverError::Refused(
            ErrorCode::DeadlineOrLaunchGenerationExpired,
        )),
        _ => Err(DriverError::OutcomeUnknown(
            ErrorCode::WatchdogAcknowledgementUnavailable,
        )),
    }
}

fn require_separate_subtree(subtree: &Path) -> io::Result<()> {
    let membership = fs::read_to_string("/proc/self/cgroup")?;
    let caller = membership
        .lines()
        .find_map(|line| line.strip_prefix("0::/"))
        .ok_or(io::ErrorKind::InvalidData)?;
    let mount = Path::new("/sys/fs/cgroup").canonicalize()?;
    let caller = mount.join(caller).canonicalize()?;
    let subtree = subtree.canonicalize()?;
    if subtree.starts_with(caller) || !subtree.starts_with(mount) {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(())
}

pub(super) fn remove_watch_group(id: Uuid, run: &super::Run) -> Result<()> {
    if let Some(path) = run.watch_cgroup(id) {
        // The launcher that would normally reap the watchdog may be gone.
        // Wait for the watchdog to leave before forgetting this generation.
        // The watchdog's post-exit instance lock attempt is nonblocking.
        let deadline = BootInstant::after(super::STOP_BOUND);
        loop {
            match cgroup_empty(&path) {
                Ok(true) => break,
                Ok(false) if !deadline.expired() => deadline.sleep_slice(),
                _ => {
                    return Err(DriverError::OutcomeUnknown(
                        ErrorCode::CannotVerifyEmptyInstanceCgroup,
                    ))
                }
            }
        }
        remove_empty_cgroup(&path)?;
    }
    Ok(())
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
            .map_err(|_| DriverError::OutcomeUnknown(ErrorCode::CannotEmptyInstanceCgroup))?;
        remove_cgroup(id, run)?;
    }
    Ok(())
}

pub(super) fn verify_empty(id: Uuid, run: &super::Run) -> Result<()> {
    if let Some(path) = run.cgroup(id) {
        if !matches!(cgroup_empty(&path), Ok(true)) {
            return Err(DriverError::OutcomeUnknown(
                ErrorCode::CannotVerifyEmptyInstanceCgroup,
            ));
        }
    }
    Ok(())
}

pub(super) fn remove_cgroup(id: Uuid, run: &super::Run) -> Result<()> {
    if let Some(path) = run.cgroup(id) {
        remove_empty_cgroup(&path)?;
    }
    Ok(())
}

fn remove_empty_cgroup(path: &Path) -> Result<()> {
    match fs::remove_dir(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(_) => Err(DriverError::Failed(
            ErrorCode::CannotRemoveEmptyInstanceCgroup,
        )),
    }
}

pub(super) fn stop(
    dir: &Path,
    id: Uuid,
    run: &super::Run,
    process: &Process,
    exclusive: bool,
) -> Result<StopOutcome> {
    stop_inner(dir, id, run, process, None, exclusive)
}

fn stop_inner(
    dir: &Path,
    id: Uuid,
    run: &super::Run,
    process: &Process,
    watchdog_root: Option<&Path>,
    exclusive: bool,
) -> Result<StopOutcome> {
    let unknown = || DriverError::OutcomeUnknown(ErrorCode::CannotVerifyWorkloadStop);
    let (send, receive) = std::sync::mpsc::sync_channel(1);
    let qmp_process = process.clone();
    let qmp_dir = dir.to_owned();
    let root = watchdog_root.map(Path::to_owned);
    #[cfg(feature = "testing")]
    if root.is_some() {
        let _ = hold_for_fixture(
            &dir.join("fixture-block-watchdog-stop"),
            &dir.join("fixture-watchdog-stop-held"),
        );
    }
    let qmp_end = BootInstant::after(2 * QMP_TIMEOUT);
    // Disk access (even Unix socket path resolution) can block. Signals
    // are issued by this thread without waiting indefinitely for QMP.
    let _ = std::thread::Builder::new().spawn(move || {
        let lock = root.and_then(|root| disk::lock(&root, id, BootInstant::now()).ok());
        let halted = (|| -> io::Result<bool> {
            let deadline = BootInstant::after(QMP_TIMEOUT).min(qmp_end);
            let mut qmp = qmp_process.qmp(&qmp_dir, deadline)?;
            if qmp.status(deadline)? == Status::Running {
                qmp.command("stop", deadline)?;
            }
            Ok(qmp.status(deadline)? != Status::Running)
        })();
        if let Ok(mut qmp) = qmp_process.qmp(&qmp_dir, qmp_end) {
            let _ = qmp.command("quit", qmp_end);
        }
        let _ = send.send((matches!(halted, Ok(true)), lock));
    });
    let confirmation = receive.recv_timeout(qmp_end.remaining()).ok();
    let parent = watchdog_root.is_some();
    let _ = process.wait_for_exit(BootInstant::after(QUIT_GRACE));
    if run.windows.is_some() && process.exited().map_err(|_| unknown())? {
        stop_tpm(run, BootInstant::after(TERM_GRACE + KILL_GRACE))?;
    }
    if !process.exited().unwrap_or(false) || !process.group_empty().unwrap_or(false) {
        process.signal_group(Signal::TERM, parent);
        let deadline = BootInstant::after(TERM_GRACE);
        let _ = process.wait_for_exit(deadline);
        while !deadline.expired() && !process.group_empty().unwrap_or(false) {
            deadline.sleep_slice();
        }
    }
    if !process.exited().unwrap_or(false) || !process.group_empty().unwrap_or(false) {
        process.signal_group(Signal::KILL, parent);
        let deadline = BootInstant::after(KILL_GRACE);
        let _ = process.wait_for_exit(deadline);
        while !deadline.expired() && !process.group_empty().unwrap_or(false) {
            deadline.sleep_slice();
        }
    }
    empty_cgroup(id, run).map_err(|_| unknown())?;
    if super::tpm_process(run)?.is_some() {
        return Err(unknown());
    }
    if !process.exited().map_err(|_| unknown())? || !process.group_empty().map_err(|_| unknown())? {
        return Err(unknown());
    }
    #[cfg(feature = "testing")]
    if dir.join("fixture-hide-exit").exists() {
        return Err(unknown());
    }
    let (halted, lock) = confirmation.unwrap_or((false, None));
    // A caller with `exclusive` holds the lock and has matched the run. The
    // watchdog's lock can come late, after this run was stopped and another
    // generation started or ended. Its records must never replace those.
    let current = exclusive
        || (lock.is_some()
            && super::read_run(dir)
                .ok()
                .flatten()
                .is_some_and(|current| current.generation == run.generation));
    if current {
        let _ = super::windows::seal_tpm(dir, run);
        let _ = super::record_end(dir, run);
        if halted {
            #[cfg(feature = "testing")]
            while dir.join("fixture-block-halt").exists() {
                std::thread::sleep(Duration::from_millis(10));
            }
            #[cfg(feature = "testing")]
            if dir.join("fixture-drop-halt").exists() {
                return Ok(StopOutcome::ExitedUnverified);
            }
            if super::persist_halt(dir, run, super::HaltEvidence::Confirmed).is_ok() {
                return Ok(StopOutcome::Stopped);
            }
        }
    }
    Ok(StopOutcome::ExitedUnverified)
}
