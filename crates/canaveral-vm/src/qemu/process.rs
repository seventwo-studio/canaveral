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
    os::fd::{AsRawFd, FromRawFd},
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

#[derive(Clone, Deserialize, Eq, PartialEq, Serialize)]
pub(super) struct Identity {
    pub(super) pid: i32,
    start_ticks: u64,
    session: i32,
    cgroup: String,
    pub(super) token: Uuid,
}

struct ProcStat {
    pgid: i32,
    session: i32,
    start_ticks: u64,
    exited: bool,
}

fn stat(path: &Path) -> io::Result<ProcStat> {
    let data = fs::read(path.join("stat"))?;
    // comm can contain spaces, parentheses, or non-UTF-8 bytes.
    let end = data
        .iter()
        .rposition(|byte| *byte == b')')
        .ok_or(io::ErrorKind::InvalidData)?;
    let fields = std::str::from_utf8(&data[end + 1..]).map_err(|_| io::ErrorKind::InvalidData)?;
    let mut fields = fields.split_ascii_whitespace();
    let state = fields.next().ok_or(io::ErrorKind::InvalidData)?;
    let pgid = fields
        .nth(1)
        .and_then(|field| field.parse().ok())
        .ok_or(io::ErrorKind::InvalidData)?;
    let session = fields
        .next()
        .and_then(|field| field.parse().ok())
        .ok_or(io::ErrorKind::InvalidData)?;
    let start_ticks = fields
        .nth(15)
        .and_then(|field| field.parse().ok())
        .ok_or(io::ErrorKind::InvalidData)?;
    Ok(ProcStat {
        pgid,
        session,
        start_ticks,
        exited: matches!(state, "Z" | "X"),
    })
}

fn cgroup(path: &Path) -> io::Result<String> {
    let membership = fs::read_to_string(path.join("cgroup"))?;
    if let Some(unified) = membership.lines().find_map(|line| line.strip_prefix("0::")) {
        return unified
            .starts_with('/')
            .then(|| unified.to_owned())
            .ok_or_else(|| io::ErrorKind::InvalidData.into());
    }
    // A nondelegated run can also share cgroup v1 hierarchies. Keep the
    // complete membership comparable, and fail closed on missing data.
    let mut groups: Vec<_> = membership.lines().collect();
    if groups.is_empty()
        || groups.iter().any(|entry| {
            !entry
                .splitn(3, ':')
                .nth(2)
                .is_some_and(|path| path.starts_with('/'))
        })
    {
        return Err(io::ErrorKind::InvalidData.into());
    }
    groups.sort_unstable();
    Ok(groups.join("\n"))
}

pub(super) fn elapsed_ticks() -> io::Result<u64> {
    // SAFETY: sysconf reads the kernel's exported proc clock frequency.
    let frequency = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
    if frequency <= 0 {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let elapsed = BootInstant::now().portable().elapsed().as_nanos();
    (elapsed * frequency as u128 / 1_000_000_000)
        .try_into()
        .map_err(|_| io::ErrorKind::InvalidData.into())
}

impl Identity {
    pub(super) fn record(
        pid: u32,
        token: Uuid,
        workload_cgroup: Option<&Path>,
    ) -> io::Result<Self> {
        let pid = i32::try_from(pid)
            .ok()
            .and_then(Pid::from_raw)
            .ok_or(io::ErrorKind::InvalidData)?;
        let procdir = std::path::PathBuf::from(format!("/proc/{}", pid.as_raw_nonzero()));
        let captured = stat(&procdir)?;
        if captured.exited {
            return Err(io::ErrorKind::NotFound.into());
        }
        let group = match workload_cgroup {
            Some(path) => format!(
                "/{}",
                path.canonicalize()?
                    .strip_prefix("/sys/fs/cgroup")
                    .map_err(|_| io::ErrorKind::InvalidInput)?
                    .to_str()
                    .ok_or(io::ErrorKind::InvalidInput)?
            ),
            None => cgroup(&procdir)?,
        };
        Ok(Self {
            pid: pid.as_raw_nonzero().get(),
            start_ticks: captured.start_ticks,
            session: captured.session,
            cgroup: group,
            token,
        })
    }

    pub(super) fn verify_namespace_init(&self) -> io::Result<()> {
        let own = Path::new("/proc/self");
        let captured = stat(own)?;
        // procfs belongs to the host PID namespace, while getpid() is 1.
        let host_pid = fs::read_link(own)?;
        let token = std::env::var_os(PROCESS_TOKEN_ENV);
        if process::getpid().as_raw_nonzero().get() != 1
            || host_pid.to_str().and_then(|pid| pid.parse().ok()) != Some(self.pid)
            || captured.exited
            || captured.start_ticks != self.start_ticks
            || cgroup(own)? != self.cgroup
            || token.as_deref() != Some(std::ffi::OsStr::new(&self.token.to_string()))
        {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        Ok(())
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
        let procdir = std::path::PathBuf::from(format!("/proc/{}", self.pid));
        let captured = match stat(&procdir) {
            Ok(stat) => stat,
            Err(_) if process.exited()? => return Ok(None),
            Err(error) => return Err(error),
        };
        if captured.start_ticks != self.start_ticks || captured.exited || process.exited()? {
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
        group_empty(self.pid.as_raw_nonzero().get(), None)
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
    configure_contained_child(command, Some(process::getpid()));
}

pub(super) fn configure_namespace_init(command: &mut Command) {
    // The parent is invisible in the child namespace. The bootstrap's
    // exec gate also requires a live parent to send the permit byte.
    configure_contained_child(command, None);
}

fn configure_contained_child(command: &mut Command, parent: Option<Pid>) {
    command.process_group(0);
    configure_parent_death(command, parent);
}

pub(super) fn configure_group_member(command: &mut Command, group: i32) {
    command.process_group(group);
    configure_parent_death(command, Some(process::getpid()));
}

fn configure_parent_death(command: &mut Command, parent: Option<Pid>) {
    // SAFETY: this child runs only raw process syscalls before exec. Recheck
    // PPID after setting PDEATHSIG to close the exit-before-prctl race.
    unsafe {
        command.pre_exec(move || {
            process::set_parent_process_death_signal(Some(Signal::KILL))?;
            if process::getppid() != parent {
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
    check_native_file(File::open(path)?)
}

pub(super) fn check_native_file(mut file: File) -> io::Result<File> {
    use std::io::Seek;
    file.rewind()?;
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
        Self::with_file(command, File::open(Path::new(command.get_program()))?)
    }

    pub(super) fn with_file(command: &Command, file: File) -> io::Result<Self> {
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
            file: check_native_file(file)?,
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
    spawn_with_base(command, None, false)
}

pub(super) const CLOSE_RANGE_FAILURE: i32 = libc::ECANCELED;

pub(super) fn spawn_with_base(
    command: &mut Command,
    base: Option<File>,
    fail_close_range: bool,
) -> io::Result<Child> {
    let executable = NativeExec::new(command)?;
    spawn_executable(command, executable, base, fail_close_range)
}

pub(super) fn spawn_executable(
    command: &mut Command,
    executable: NativeExec,
    base: Option<File>,
    fail_close_range: bool,
) -> io::Result<Child> {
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
            if fail_close_range
                || libc::syscall(libc::SYS_close_range, 3u32, u32::MAX, CLOSE_RANGE_CLOEXEC) != 0
            {
                return Err(io::Error::from_raw_os_error(CLOSE_RANGE_FAILURE));
            }
            if let Some(base) = &base {
                if libc::fcntl(base.as_raw_fd(), libc::F_SETFD, 0) < 0 {
                    return Err(io::Error::last_os_error());
                }
            }
            Err(executable.exec())
        })
    };
    command.spawn()
}

fn foreign_group_member(
    identity: &Identity,
    ended: Option<u64>,
    stat: &ProcStat,
    cgroup: &str,
) -> bool {
    ended.is_some_and(|ended| stat.start_ticks > ended)
        || (stat.session != identity.session && cgroup != identity.cgroup)
}

fn group_empty(group: i32, exit: Option<(&Identity, Option<u64>)>) -> io::Result<bool> {
    for entry in fs::read_dir("/proc")? {
        let entry = entry?;
        if !entry
            .file_name()
            .to_str()
            .is_some_and(|name| name.parse::<i32>().is_ok())
        {
            continue;
        }
        let path = entry.path();
        let process = match stat(&path) {
            Ok(process) => process,
            Err(error) if vanished(&error) => continue,
            Err(error) => return Err(error),
        };
        if process.pgid != group || process.exited {
            continue;
        }
        if let Some((identity, ended)) = exit {
            let group = match cgroup(&path) {
                Ok(group) => group,
                Err(error) if vanished(&error) => continue,
                Err(error) => return Err(error),
            };
            // PID reuse between the stat and cgroup reads cannot lend a
            // different process's cgroup to this stat snapshot.
            match stat(&path) {
                Ok(check)
                    if check.start_ticks == process.start_ticks
                        && check.pgid == process.pgid
                        && check.session == process.session => {}
                Err(error) if vanished(&error) => continue,
                _ => return Err(io::ErrorKind::InvalidData.into()),
            }
            if foreign_group_member(identity, ended, &process, &group) {
                continue;
            }
        }
        return Ok(false);
    }
    Ok(true)
}

fn vanished(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::NotFound || error.raw_os_error() == Some(libc::ESRCH)
}

pub(super) fn verify_group_empty(
    identity: Option<&Identity>,
    ended: Option<u64>,
) -> crate::Result<()> {
    if let Some(identity) = identity {
        if !matches!(group_empty(identity.pid, Some((identity, ended))), Ok(true)) {
            return Err(crate::DriverError::OutcomeUnknown(
                crate::ErrorCode::RunContainmentUnverified,
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_independent_members_are_excluded_after_leader_exit() {
        let identity = Identity {
            pid: 40,
            start_ticks: 100,
            session: 8,
            cgroup: "/old".into(),
            token: Uuid::nil(),
        };
        let mut member = ProcStat {
            pgid: 40,
            session: 8,
            start_ticks: 201,
            exited: false,
        };
        assert!(foreign_group_member(&identity, Some(200), &member, "/old"));
        assert!(!foreign_group_member(&identity, None, &member, "/old"));
        member.start_ticks = 200;
        assert!(!foreign_group_member(&identity, Some(200), &member, "/old"));
        member.session = 9;
        assert!(!foreign_group_member(&identity, Some(200), &member, "/old"));
        assert!(foreign_group_member(&identity, None, &member, "/new"));
        member.session = 8;
        assert!(!foreign_group_member(&identity, None, &member, "/new"));
    }
}

pub(super) fn take_inherited_base(value: &std::ffi::OsStr) -> io::Result<File> {
    let fd = value
        .to_str()
        .and_then(|value| value.parse::<i32>().ok())
        .filter(|fd| *fd >= 3)
        .ok_or(io::ErrorKind::InvalidInput)?;
    // SAFETY: F_GETFL checks the selected process-local descriptor, passed
    // exclusively to this helper through its private exec invocation.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 || flags & libc::O_ACCMODE != libc::O_RDONLY {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    // SAFETY: the helper has just been exec'd. No Rust owner exists for this
    // explicitly inherited descriptor, and ownership transfers only once.
    Ok(unsafe { File::from_raw_fd(fd) })
}

#[derive(Clone, Copy, Eq, PartialEq, Deserialize, Serialize)]
pub(super) struct PidNamespace {
    dev: u64,
    ino: u64,
}

impl PidNamespace {
    pub(super) fn current() -> io::Result<Self> {
        let metadata = fs::metadata("/proc/self/ns/pid")?;
        Ok(Self {
            dev: metadata.dev(),
            ino: metadata.ino(),
        })
    }
}
