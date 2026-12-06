use super::{
    wire::{BootInstant, Qmp},
    QMP_SOCKET,
};
use rustix::{
    event::{poll, PollFd, PollFlags, Timespec},
    fd::OwnedFd,
    process::{self, Pid, PidfdFlags, Signal},
};
use serde::{Deserialize, Serialize};
use std::{
    ffi::CString,
    fs::{self, File},
    io::{self, Read},
    os::fd::AsRawFd,
    os::unix::{
        ffi::OsStrExt,
        fs::{MetadataExt, PermissionsExt},
        process::CommandExt,
    },
    path::Path,
    process::{Child, Command},
    ptr,
    sync::Arc,
};
use uuid::Uuid;

pub(super) const PROCESS_TOKEN_ENV: &str = "CANAVERAL_QEMU_PROCESS";

#[derive(Deserialize, Serialize)]
pub(super) struct Identity {
    pub(super) pid: i32,
    start_ticks: u64,
    pub(super) token: Uuid,
}

fn stat(pid: Pid) -> io::Result<(u64, bool)> {
    let path = format!("/proc/{}/stat", pid.as_raw_nonzero());
    let data = fs::read(path)?;
    // comm can contain spaces, parentheses, or non-UTF-8 bytes.
    let end = data
        .iter()
        .rposition(|byte| *byte == b')')
        .ok_or(io::ErrorKind::InvalidData)?;
    let fields = std::str::from_utf8(&data[end + 1..]).map_err(|_| io::ErrorKind::InvalidData)?;
    let mut fields = fields.split_ascii_whitespace();
    let state = fields.next().ok_or(io::ErrorKind::InvalidData)?;
    let start_ticks = fields
        .nth(18)
        .and_then(|field| field.parse().ok())
        .ok_or(io::ErrorKind::InvalidData)?;
    Ok((start_ticks, matches!(state, "Z" | "X")))
}

impl Identity {
    pub(super) fn record(pid: u32, token: Uuid) -> io::Result<Self> {
        let pid = i32::try_from(pid)
            .ok()
            .and_then(Pid::from_raw)
            .ok_or(io::ErrorKind::InvalidData)?;
        let (start_ticks, exited) = stat(pid)?;
        if exited {
            return Err(io::ErrorKind::NotFound.into());
        }
        Ok(Self {
            pid: pid.as_raw_nonzero().get(),
            start_ticks,
            token,
        })
    }

    pub(super) fn open(&self) -> io::Result<Option<Process>> {
        let pid = Pid::from_raw(self.pid).ok_or(io::ErrorKind::InvalidData)?;
        let fd = match process::pidfd_open(pid, PidfdFlags::empty()) {
            Ok(fd) => fd,
            Err(rustix::io::Errno::SRCH) => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        let process = Process {
            pid,
            fd: Arc::new(fd),
        };
        let (ticks, exited) = match stat(pid) {
            Ok(stat) => stat,
            Err(_) if process.exited()? => return Ok(None),
            Err(error) => return Err(error),
        };
        if ticks != self.start_ticks || exited || process.exited()? {
            return Ok(None);
        }
        let env = fs::read(format!("/proc/{}/environ", self.pid));
        if process.exited()? {
            return Ok(None);
        }
        let expected = format!("{PROCESS_TOKEN_ENV}={}", self.token);
        if !env?
            .split(|byte| *byte == 0)
            .any(|entry| entry == expected.as_bytes())
        {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        Ok(Some(process))
    }
}

#[derive(Clone)]
pub(super) struct Process {
    pub(super) pid: Pid,
    fd: Arc<OwnedFd>,
}

impl Process {
    pub(super) fn poll_fd(&self) -> PollFd<'_> {
        PollFd::new(self.fd.as_ref(), PollFlags::IN)
    }

    pub(super) fn exited(&self) -> io::Result<bool> {
        let mut fds = [self.poll_fd()];
        poll(
            &mut fds,
            Some(&Timespec {
                tv_sec: 0,
                tv_nsec: 0,
            }),
        )?;
        Ok(fds[0].revents().intersects(PollFlags::IN | PollFlags::HUP))
    }

    pub(super) fn wait_for_exit(&self, deadline: BootInstant) -> io::Result<bool> {
        loop {
            if self.exited()? {
                return Ok(true);
            }
            if deadline.expired() {
                return Ok(false);
            }
            deadline.sleep_slice();
        }
    }

    pub(super) fn signal(&self, signal: Signal) -> io::Result<()> {
        match process::pidfd_send_signal(self.fd.as_ref(), signal) {
            Ok(()) | Err(rustix::io::Errno::SRCH) => Ok(()),
            Err(error) => Err(error.into()),
        }
    }

    pub(super) fn signal_group(&self, signal: Signal, direct_parent: bool) {
        if direct_parent {
            // The watchdog never reaps its child until the group is empty.
            let _ = process::kill_process_group(self.pid, signal);
            return;
        }
        // Linux 6.9 PIDFD_SIGNAL_PROCESS_GROUP. Unlike kill(-pgid),
        // this cannot target a recycled process group.
        // SAFETY: fd is live, siInfo is null, and all other arguments are scalars.
        const PIDFD_SIGNAL_PROCESS_GROUP: u32 = 1 << 2;
        unsafe {
            libc::syscall(
                libc::SYS_pidfd_send_signal,
                self.fd.as_raw_fd(),
                signal.as_raw(),
                ptr::null::<libc::siginfo_t>(),
                PIDFD_SIGNAL_PROCESS_GROUP,
            )
        };
        let _ = self.signal(signal);
    }

    pub(super) fn group_empty(&self) -> io::Result<bool> {
        group_empty(self.pid.as_raw_nonzero().get())
    }

    pub(super) fn qmp(&self, dir: &Path, deadline: BootInstant) -> io::Result<Qmp> {
        let path = dir.join(QMP_SOCKET);
        let mode = fs::symlink_metadata(&path)?.permissions().mode();
        if mode & 0o077 != 0 {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let qmp = Qmp::open(&path, self.pid, deadline)?;
        if self.exited()? {
            return Err(io::ErrorKind::NotFound.into());
        }
        Ok(qmp)
    }
}

pub(super) fn configure_child(command: &mut Command) {
    let parent = process::getpid();
    command.process_group(0);
    // SAFETY: this child runs only raw process syscalls before exec. Recheck
    // PPID after setting PDEATHSIG to close the exit-before-prctl race.
    unsafe {
        command.pre_exec(move || {
            process::set_parent_process_death_signal(Some(Signal::KILL))?;
            if process::getppid() != Some(parent) {
                return Err(io::Error::from_raw_os_error(
                    rustix::io::Errno::SRCH.raw_os_error(),
                ));
            }
            Ok(())
        });
    }
}

const MAX_EXEC_ITEMS: usize = 128;

fn native_file(path: &Path) -> io::Result<File> {
    let mut file = File::open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.mode() & 0o111 == 0 || metadata.mode() & 0o6000 != 0 {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    match rustix::fs::fgetxattr_query(&file, "security.capability") {
        Err(rustix::io::Errno::NODATA | rustix::io::Errno::NOTSUP) => {}
        _ => return Err(io::ErrorKind::PermissionDenied.into()),
    }
    let mut magic = [0; 4];
    file.read_exact(&mut magic)?;
    if magic != *b"\x7fELF" {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(file)
}

pub(super) fn native_available(path: &Path) -> bool {
    native_file(path).is_ok()
}

pub(super) struct NativeExec {
    file: File,
    argv: Vec<CString>,
    envp: Vec<CString>,
}

impl NativeExec {
    pub(super) fn new(command: &Command) -> io::Result<Self> {
        let path = Path::new(command.get_program());
        let argv = std::iter::once(command.get_program())
            .chain(command.get_args())
            .map(|arg| CString::new(arg.as_bytes()))
            .collect::<std::result::Result<Vec<_>, _>>()?;
        let envp = command
            .get_envs()
            .filter_map(|(name, value)| {
                value.map(|value| {
                    let mut variable = name.as_bytes().to_vec();
                    variable.push(b'=');
                    variable.extend_from_slice(value.as_bytes());
                    CString::new(variable)
                })
            })
            .collect::<std::result::Result<Vec<_>, _>>()?;
        if argv.len() >= MAX_EXEC_ITEMS || envp.len() >= MAX_EXEC_ITEMS {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        Ok(Self {
            file: native_file(path)?,
            argv,
            envp,
        })
    }

    pub(super) fn exec(&self) -> io::Error {
        let mut argv = [ptr::null(); MAX_EXEC_ITEMS];
        let mut envp = [ptr::null(); MAX_EXEC_ITEMS];
        for (slot, value) in argv.iter_mut().zip(&self.argv) {
            *slot = value.as_ptr();
        }
        for (slot, value) in envp.iter_mut().zip(&self.envp) {
            *slot = value.as_ptr();
        }
        // SAFETY: the open ELF fd and owned C strings outlive execveat.
        // The pointer arrays end in NULL. The raw syscall avoids allocation
        // and libc's execvp shell fallback in the pre-exec child.
        unsafe {
            libc::syscall(
                libc::SYS_execveat,
                self.file.as_raw_fd(),
                c"".as_ptr(),
                argv.as_ptr(),
                envp.as_ptr(),
                libc::AT_EMPTY_PATH,
            )
        };
        io::Error::last_os_error()
    }
}

pub(super) fn spawn_native(command: &mut Command) -> io::Result<Child> {
    let executable = NativeExec::new(command)?;
    // SAFETY: this pre-exec callback uses only stack storage and async-signal-safe syscalls.
    // It never returns successfully to std's execvp shell fallback.
    unsafe {
        command.pre_exec(move || {
            // The watchdog must retain its exited child until group
            // cleanup completes. SIG_IGN inherited across exec would
            // otherwise let the kernel auto-reap it and free its PGID.
            if libc::signal(libc::SIGCHLD, libc::SIG_DFL) == libc::SIG_ERR {
                return Err(io::Error::last_os_error());
            }
            // Mark inherited descriptors close-on-exec, including the std
            // exec error pipe and our ELF fd. Both are needed until exec.
            const CLOSE_RANGE_CLOEXEC: u32 = 1 << 2;
            if libc::syscall(libc::SYS_close_range, 3u32, u32::MAX, CLOSE_RANGE_CLOEXEC) != 0 {
                return Err(io::Error::last_os_error());
            }
            Err(executable.exec())
        })
    };
    command.spawn()
}

fn group_empty(group: i32) -> io::Result<bool> {
    for entry in fs::read_dir("/proc")? {
        let entry = entry?;
        if !entry
            .file_name()
            .to_str()
            .is_some_and(|name| name.parse::<i32>().is_ok())
        {
            continue;
        }
        let bytes = match fs::read(entry.path().join("stat")) {
            Ok(bytes) => bytes,
            Err(error)
                if matches!(error.kind(), io::ErrorKind::NotFound)
                    || error.raw_os_error() == Some(libc::ESRCH) =>
            {
                continue
            }
            Err(error) => return Err(error),
        };
        let end = bytes
            .iter()
            .rposition(|byte| *byte == b')')
            .ok_or(io::ErrorKind::InvalidData)?;
        let text =
            std::str::from_utf8(&bytes[end + 1..]).map_err(|_| io::ErrorKind::InvalidData)?;
        let mut fields = text.split_ascii_whitespace();
        let state = fields.next().ok_or(io::ErrorKind::InvalidData)?;
        let pgid: i32 = fields
            .nth(1)
            .and_then(|value| value.parse().ok())
            .ok_or(io::ErrorKind::InvalidData)?;
        if pgid == group && !matches!(state, "Z" | "X") {
            return Ok(false);
        }
    }
    Ok(true)
}

pub(super) fn verify_group_empty(identity: Option<&Identity>) -> crate::Result<()> {
    if let Some(identity) = identity {
        if !matches!(group_empty(identity.pid), Ok(true)) {
            return Err(crate::DriverError::OutcomeUnknown(
                crate::ErrorCode::RunContainmentUnverified,
            ));
        }
    }
    Ok(())
}
