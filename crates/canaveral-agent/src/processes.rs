use crate::{
    files::{io_error, os_error},
    lifetime::Lifetime,
};
use canaveral_capability::*;
use rustix::fd::AsFd;
use rustix::fs::{self, Mode, OFlags};
use rustix::process::{self, Pid, Signal, WaitId, WaitIdOptions};
use rustix::pty::{self, OpenptFlags};
use rustix::termios::{self, Winsize};
use std::collections::{BTreeMap, VecDeque};
use std::ffi::CString;
use std::fs::File;
use std::io::{self, Write as _};
use std::os::fd::AsRawFd;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::process::{Child, Command, Stdio};
use std::time::Duration;
use tokio::time::Instant;

const MAX_ARGUMENTS: usize = 128;
const MAX_ARGUMENT_BYTES: usize = 16 * 1024;
/// Further cleanup attempts after a failed stop, one per tick, before the
/// leader is reaped regardless. The leader stays unreaped until then, so its
/// process and group IDs cannot be recycled while they are still signalled.
const CLEANUP_RETRIES: u8 = 8;

fn nonblocking(fd: impl AsFd) -> Result<()> {
    let flags = fs::fcntl_getfl(&fd).map_err(os_error)?;
    fs::fcntl_setfl(fd, flags | OFlags::NONBLOCK).map_err(os_error)
}

fn window(rows: u16, cols: u16) -> Result<Winsize> {
    if rows == 0 || cols == 0 {
        return Err(Error::InvalidRequest);
    }
    Ok(Winsize {
        ws_row: rows,
        ws_col: cols,
        ws_xpixel: 0,
        ws_ypixel: 0,
    })
}

fn pty(size: Winsize) -> Result<(File, File)> {
    let master = pty::openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY).map_err(os_error)?;
    rustix::io::fcntl_setfd(&master, rustix::io::FdFlags::CLOEXEC).map_err(os_error)?;
    pty::grantpt(&master).map_err(os_error)?;
    pty::unlockpt(&master).map_err(os_error)?;
    let name = pty::ptsname(&master, Vec::new()).map_err(os_error)?;
    let slave = fs::open(
        name.as_c_str(),
        OFlags::RDWR | OFlags::NOCTTY | OFlags::CLOEXEC | OFlags::NOFOLLOW,
        Mode::empty(),
    )
    .map_err(os_error)?;
    termios::tcsetwinsize(&slave, size).map_err(os_error)?;
    nonblocking(&master)?;
    Ok((master.into(), slave.into()))
}

/// Program, argument and environment vectors for `execve`, built in the parent
/// so the child does not allocate after fork.
///
/// Commands run directly, never through a shell. `std::process::Command`
/// cannot promise that: with a `pre_exec` callback it forks and, after the
/// callbacks, calls `execvp` (Rust std `do_exec` in
/// `library/std/src/sys/process/unix/unix.rs`). glibc's `execvp`
/// (`posix/execvpe.c`, `maybe_script_execute`) and Apple Libc's `execvP`
/// (`gen/FreeBSD/exec.c`) retry a file that fails with `ENOEXEC` through
/// `/bin/sh`, even for an absolute path. The last callback therefore calls
/// `execve(2)` itself: on success it does not return, and on failure it
/// returns the error to `spawn` before std's `execvp` is reached, on Linux
/// and macOS alike. The kernel still honours a `#!` interpreter line.
struct Exec {
    program: CString,
    argv: Vec<*const libc::c_char>,
    envp: Vec<*const libc::c_char>,
    _strings: Vec<CString>,
}

// SAFETY: the pointer vectors refer into heap buffers owned by `_strings` and
// `program`, which are never mutated or dropped while `Exec` is alive.
unsafe impl Send for Exec {}
// SAFETY: as above; `execute` only reads the vectors.
unsafe impl Sync for Exec {}

impl Exec {
    fn new(spec: &Process, terminal: bool) -> Result<Self> {
        let text = |value: &str| CString::new(value).map_err(|_| Error::InvalidRequest);
        let program = text(&spec.program)?;
        let mut environment = BTreeMap::from([("PATH".to_owned(), "/usr/bin:/bin".to_owned())]);
        if terminal {
            environment.insert("TERM".to_owned(), "xterm-256color".to_owned());
        }
        environment.extend(spec.env.clone());
        let arguments = std::iter::once(spec.program.as_str())
            .chain(spec.args.iter().map(String::as_str))
            .map(text)
            .collect::<Result<Vec<_>>>()?;
        let entries = environment
            .iter()
            .map(|(key, value)| text(&format!("{key}={value}")))
            .collect::<Result<Vec<_>>>()?;
        let terminated = |strings: &[CString]| {
            strings
                .iter()
                .map(|value| value.as_ptr())
                .chain([std::ptr::null()])
                .collect::<Vec<_>>()
        };
        let argv = terminated(&arguments);
        let envp = terminated(&entries);
        Ok(Self {
            program,
            argv,
            envp,
            _strings: arguments.into_iter().chain(entries).collect(),
        })
    }

    /// Runs only in the forked child. Returns only on failure.
    fn execute(&self) -> io::Error {
        // SAFETY: all three arguments are NUL-terminated and owned by `self`.
        unsafe {
            libc::execve(
                self.program.as_ptr(),
                self.argv.as_ptr(),
                self.envp.as_ptr(),
            )
        };
        io::Error::last_os_error()
    }
}

struct Running {
    child: Child,
    deadline: Instant,
    state: ProcessState,
    code: Option<i32>,
    signal: Option<i32>,
    failure: Option<Error>,
    /// Cleanup attempts left after a failed stop. Zero once cleanup finished
    /// or was abandoned and the leader was reaped.
    retries: u8,
    #[cfg(test)]
    stop_error: Option<Error>,
    /// Injected failures of the first terminal cleanup step: the session scan
    /// on Linux, the foreground group elsewhere.
    #[cfg(test)]
    scan_errors: u8,
}

impl Running {
    fn spawn(spec: Process, dir: File, limits: &Limits, slave: Option<File>) -> Result<Self> {
        if spec.program.is_empty()
            || !spec.program.starts_with('/')
            || spec.args.len() > MAX_ARGUMENTS
            || spec.program.len() + spec.args.iter().map(String::len).sum::<usize>()
                > MAX_ARGUMENT_BYTES
            || spec.env.len() > limits.env_entries as usize
            || spec
                .env
                .iter()
                .map(|(key, value)| key.len() + value.len())
                .sum::<usize>()
                > limits.env_bytes as usize
            || spec
                .env
                .keys()
                .any(|key| key.is_empty() || key.contains(['=', '\0']))
            || spec.env.values().any(|value| value.contains('\0'))
            || spec.stdin.as_slice().len() > limits.stdin_bytes as usize
            || (slave.is_some() && !spec.stdin.as_slice().is_empty())
            || spec.timeout_ms == 0
            || spec.timeout_ms > limits.timeout_ms
        {
            return Err(Error::InvalidRequest);
        }

        let terminal = slave.is_some();
        let exec = Exec::new(&spec, terminal)?;
        let mut command = Command::new(&spec.program);
        // The child never reaches std's own exec; see `Exec`. Clearing the
        // inherited environment keeps even that unreachable path literal.
        command.env_clear();
        if let Some(slave) = slave {
            command
                .stdin(slave.try_clone().map_err(io_error)?)
                .stdout(slave.try_clone().map_err(io_error)?)
                .stderr(slave);
        } else {
            command
                .stdin(if spec.stdin.as_slice().is_empty() {
                    Stdio::null()
                } else {
                    Stdio::piped()
                })
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .process_group(0);
        }

        // SAFETY: this callback runs after fork. It only uses async-signal-safe
        // syscalls (fchdir/setsid/ioctl/execve), leaves allocation to the
        // parent, and uses stdin only after Command has installed the PTY
        // slave there. `exec` owns every pointer it passes to execve.
        unsafe {
            command.pre_exec(move || {
                process::fchdir(&dir)?;
                if terminal {
                    process::setsid()?;
                    if libc::ioctl(libc::STDIN_FILENO, libc::TIOCSCTTY as libc::c_ulong, 0) < 0 {
                        return Err(io::Error::last_os_error());
                    }
                }
                Err(exec.execute())
            });
        }
        let child = command
            .spawn()
            .map_err(|error| match error.raw_os_error() {
                // The file exists and is executable but is not a format the
                // kernel runs directly. No shell is tried.
                Some(libc::ENOEXEC) => Error::InvalidRequest,
                _ => io_error(error),
            })?;
        Ok(Self {
            child,
            deadline: Instant::now() + Duration::from_millis(spec.timeout_ms.into()),
            state: ProcessState::Running,
            code: None,
            signal: None,
            failure: None,
            retries: 0,
            #[cfg(test)]
            stop_error: None,
            #[cfg(test)]
            scan_errors: 0,
        })
    }

    fn finish(&mut self, state: ProcessState, terminal: Option<&File>) -> Result<()> {
        self.finish_with(terminal, |process| process.stop(state, terminal))
    }

    fn finish_with(
        &mut self,
        terminal: Option<&File>,
        stop: impl FnOnce(&mut Self) -> Result<()>,
    ) -> Result<()> {
        if self.state != ProcessState::Running {
            return self.failure.map_or(Ok(()), Err);
        }
        let result = stop(self);
        if let Err(error) = result {
            self.fail(error, terminal);
        }
        result
    }

    /// Record a failure and still clean up. The leader is killed and every
    /// group the process may have left behind is signalled; a step that fails
    /// is retried on later ticks before the leader is reaped.
    fn fail(&mut self, error: Error, terminal: Option<&File>) {
        self.state = ProcessState::Failed;
        self.failure = Some(error);
        self.retries = CLEANUP_RETRIES;
        self.retry_cleanup(terminal);
    }

    /// One more cleanup attempt for a failed process.
    fn retry_cleanup(&mut self, terminal: Option<&File>) {
        if self.retries == 0 {
            return;
        }
        let exited = match self.child_pid().map(child_exited) {
            Some(Ok(exited)) => exited,
            // Already reaped: its IDs may have been recycled, so signal
            // nothing more.
            None | Some(Err(rustix::io::Errno::CHILD)) => {
                self.retries = 0;
                return;
            }
            Some(Err(_)) => false,
        };
        if !exited {
            let _ = self.child.kill();
        }
        let done = self
            .child_pid()
            .is_none_or(|pid| self.signal_all(pid, exited, terminal).is_ok());
        self.retries -= 1;
        if done || self.retries == 0 {
            self.retries = 0;
            self.collect();
        }
    }

    /// Reap a failed leader once it has exited, keeping its status.
    fn collect(&mut self) {
        if let Ok(Some(status)) = self.child.try_wait() {
            self.code = status.code();
            self.signal = status.signal();
        }
    }

    /// Use every remaining attempt now, when no later tick will come.
    fn settle(&mut self, terminal: Option<&File>) {
        while self.retries > 0 {
            self.retry_cleanup(terminal);
        }
    }

    fn stop(&mut self, state: ProcessState, terminal: Option<&File>) -> Result<()> {
        #[cfg(test)]
        if let Some(error) = self.stop_error.take() {
            return Err(error);
        }
        let Some(pid) = self.child_pid() else {
            return self.reap(state);
        };
        match child_exited(pid) {
            Err(rustix::io::Errno::CHILD) => return self.reap(state),
            result => {
                result.map_err(os_error)?;
            }
        }
        // Keep the leader waitable until after signalling its group, so the
        // kernel cannot recycle the process ID in between.
        self.signal_all(pid, state == ProcessState::Exited, terminal)?;
        self.reap(state)
    }

    /// Signal the session members, the terminal's foreground group and the
    /// leader's group. Every step runs even when an earlier one fails; the
    /// first failure is returned.
    fn signal_all(&mut self, pid: Pid, exited: bool, terminal: Option<&File>) -> Result<()> {
        let mut first = None;
        if terminal.is_some() {
            // The first terminal step: the session scan on Linux, the
            // foreground group elsewhere.
            let injected = self.injected_scan_error();
            if injected {
                note(&mut first, Err(Error::Io));
            }
            #[cfg(target_os = "linux")]
            if !injected {
                note(&mut first, kill_terminal_session(pid));
            }
            if let Some(foreground) = terminal.and_then(foreground_group) {
                if foreground != pid && (cfg!(target_os = "linux") || !injected) {
                    note(&mut first, signal_group(foreground));
                }
            }
        }
        match signal_group(pid) {
            Err(Error::PermissionDenied) if exited && only_exited_leader(pid) => {}
            result => note(&mut first, result),
        }
        first.map_or(Ok(()), Err)
    }

    #[cfg(test)]
    fn injected_scan_error(&mut self) -> bool {
        self.scan_errors
            .checked_sub(1)
            .map(|left| self.scan_errors = left)
            .is_some()
    }

    #[cfg(not(test))]
    fn injected_scan_error(&mut self) -> bool {
        false
    }

    fn child_pid(&self) -> Option<Pid> {
        i32::try_from(self.child.id()).ok().and_then(positive_pid)
    }

    fn reap(&mut self, state: ProcessState) -> Result<()> {
        match self.child.wait() {
            Ok(status) => {
                self.code = status.code();
                self.signal = status.signal();
            }
            Err(error) if error.raw_os_error() == Some(libc::ECHILD) => {}
            Err(error) => return Err(io_error(error)),
        }
        self.state = state;
        Ok(())
    }

    fn tick(&mut self, now: Instant, terminal: Option<&File>) -> Result<()> {
        if self.state != ProcessState::Running {
            if self.state == ProcessState::Failed {
                if self.retries > 0 {
                    self.retry_cleanup(terminal);
                } else {
                    self.collect();
                }
            }
            return Ok(());
        }
        if now >= self.deadline {
            return self.finish(ProcessState::TimedOut, terminal);
        }
        let Some(pid) = self.child_pid() else {
            return self.reap(ProcessState::Exited);
        };
        match child_exited(pid) {
            Ok(true) => self.finish(ProcessState::Exited, terminal),
            Ok(false) => Ok(()),
            Err(rustix::io::Errno::CHILD) => self.reap(ProcessState::Exited),
            Err(error) => Err(os_error(error)),
        }
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.finish(ProcessState::Cancelled, None);
        self.settle(None);
        let _ = self.child.try_wait();
    }
}

fn child_exited(pid: Pid) -> rustix::io::Result<bool> {
    let flags = WaitIdOptions::NOHANG | WaitIdOptions::EXITED | WaitIdOptions::NOWAIT;
    loop {
        match process::waitid(WaitId::Pid(pid), flags) {
            Ok(status) => return Ok(status.is_some()),
            Err(rustix::io::Errno::INTR) => continue,
            Err(error) => return Err(error),
        }
    }
}

/// Keep the first failure of a cleanup that carries on past it.
fn note(first: &mut Option<Error>, result: Result<()>) {
    if let Err(error) = result {
        first.get_or_insert(error);
    }
}

fn positive_pid(raw: libc::pid_t) -> Option<Pid> {
    if raw > 0 {
        Pid::from_raw(raw)
    } else {
        None
    }
}

fn foreground_group(pty: &File) -> Option<Pid> {
    // SAFETY: the live file descriptor is borrowed for this call. The raw
    // result can be nonpositive when there is no foreground process group.
    positive_pid(unsafe { libc::tcgetpgrp(pty.as_raw_fd()) })
}

fn signal_group(pid: Pid) -> Result<()> {
    match process::kill_process_group(pid, Signal::KILL) {
        Ok(()) | Err(rustix::io::Errno::SRCH) => Ok(()),
        Err(error) => Err(os_error(error)),
    }
}

#[derive(Default)]
struct Buffer {
    start: u64,
    data: VecDeque<u8>,
    end: bool,
}

impl Buffer {
    fn discard(&mut self, cursor: u64) -> Result<()> {
        if cursor < self.start {
            return Err(Error::CursorExpired);
        }
        if cursor > self.start + self.data.len() as u64 {
            return Err(Error::InvalidRequest);
        }
        self.data.drain(..(cursor - self.start) as usize);
        self.start = cursor;
        Ok(())
    }

    fn output(&self, cursor: u64, limit: u32) -> Result<ByteRange> {
        if cursor < self.start {
            return Err(Error::CursorExpired);
        }
        let index = usize::try_from(cursor - self.start).map_err(|_| Error::InvalidRequest)?;
        if index > self.data.len() {
            return Err(Error::InvalidRequest);
        }
        let data = Bytes::new(
            self.data
                .iter()
                .skip(index)
                .take(limit as usize)
                .copied()
                .collect(),
        )?;
        let eof = self.end && index + data.as_slice().len() == self.data.len();
        Ok(ByteRange {
            offset: cursor,
            data,
            eof,
        })
    }

    fn fill(&mut self, input: &mut impl io::Read, cap: usize, replay: bool) -> Result<()> {
        if self.end {
            return Ok(());
        }
        let count = if replay { cap } else { cap - self.data.len() };
        if count == 0 {
            return Ok(());
        }
        let mut chunk = [0; CHUNK_BYTES];
        let count = count.min(chunk.len());
        let length = match input.read(&mut chunk[..count]) {
            Ok(0) => {
                self.end = true;
                return Ok(());
            }
            Ok(length) => length,
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                ) =>
            {
                return Ok(())
            }
            // Linux PTYs report EIO on final slave close.
            Err(error) if replay && error.raw_os_error() == Some(libc::EIO) => {
                self.end = true;
                return Ok(());
            }
            Err(error) => return Err(io_error(error)),
        };
        let discard = (self.data.len() + length).saturating_sub(cap);
        self.data.drain(..discard);
        self.start += discard as u64;
        self.data.extend(&chunk[..length]);
        Ok(())
    }
}

struct Job {
    process: Running,
    output: Buffer,
    errors: Buffer,
    expires: Instant,
    input: Vec<u8>,
    input_offset: usize,
}

impl Job {
    fn fill(&mut self, limits: &Limits) -> Result<()> {
        if let Some(pipe) = &mut self.process.child.stdin {
            match pipe.write(&self.input[self.input_offset..]) {
                Ok(bytes) => self.input_offset += bytes,
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                    ) => {}
                Err(error) if error.kind() == io::ErrorKind::BrokenPipe => {
                    self.input_offset = self.input.len()
                }
                Err(error) => return Err(io_error(error)),
            }
            if self.input_offset == self.input.len() {
                self.process.child.stdin.take();
                self.input = Vec::new();
            }
        }
        let cap = limits.process_output_bytes as usize;
        if let Some(pipe) = &mut self.process.child.stdout {
            self.output.fill(pipe, cap, false)?;
        }
        if let Some(pipe) = &mut self.process.child.stderr {
            self.errors.fill(pipe, cap, false)?;
        }
        Ok(())
    }

    fn drained(&self) -> bool {
        self.process.state != ProcessState::Running
            && self.output.end
            && self.errors.end
            && self.output.data.is_empty()
            && self.errors.data.is_empty()
    }
}

struct Terminal {
    process: Running,
    master: File,
    replay: Buffer,
    detach_deadline: Option<Instant>,
    lifetime: Lifetime,
    attached_once: bool,
}

impl Drop for Terminal {
    fn drop(&mut self) {
        let _ = self
            .process
            .finish(ProcessState::Cancelled, Some(&self.master));
        self.process.settle(Some(&self.master));
    }
}

#[derive(Default)]
pub(crate) struct Processes {
    commands: BTreeMap<u64, Job>,
    terminals: BTreeMap<u64, Terminal>,
}

impl Processes {
    #[cfg(test)]
    pub(crate) fn fail_command_cleanup(&mut self, id: u64) {
        self.commands.get_mut(&id).unwrap().process.stop_error = Some(Error::PermissionDenied);
    }

    pub fn tick(&mut self, now: Instant, limits: &Limits) -> Result<()> {
        for job in self.commands.values_mut() {
            if let Err(error) = job.process.tick(now, None).and_then(|()| job.fill(limits)) {
                if job.process.failure.is_none() {
                    job.process.fail(error, None);
                }
            }
        }
        self.commands
            .retain(|_, job| job.process.state == ProcessState::Running || now < job.expires);
        self.terminals.retain(|_, terminal| {
            terminal.detach_deadline.is_none_or(|expires| now < expires)
                && terminal.lifetime.live(now)
        });
        for terminal in self.terminals.values_mut() {
            if let Err(error) = terminal
                .process
                .tick(now, Some(&terminal.master))
                .and_then(|()| {
                    terminal.replay.fill(
                        &mut terminal.master,
                        limits.terminal_replay_bytes as usize,
                        true,
                    )
                })
            {
                if terminal.process.failure.is_none() {
                    terminal.process.fail(error, Some(&terminal.master));
                }
            }
        }
        Ok(())
    }

    pub fn detach(&mut self, limits: &Limits) {
        for job in self.commands.values_mut() {
            let _ = job.process.finish(ProcessState::Cancelled, None);
        }
        let deadline = Instant::now() + Duration::from_millis(limits.reconnect_ms.into());
        for terminal in self.terminals.values_mut() {
            terminal.detach_deadline.get_or_insert(deadline);
        }
    }

    pub fn detach_one(&mut self, session: u64, limits: &Limits) {
        if let Some(terminal) = self.terminals.get_mut(&session) {
            let deadline = Instant::now() + Duration::from_millis(limits.reconnect_ms.into());
            terminal.detach_deadline.get_or_insert(deadline);
        }
    }

    pub fn run(&mut self, spec: Process, dir: File, limits: &Limits, id: u64) -> Result<CommandId> {
        if self.commands.len() >= limits.concurrent_commands as usize {
            if let Some((&retired, _)) = self.commands.iter().find(|(_, job)| job.drained()) {
                self.commands.remove(&retired);
            } else {
                return Err(Error::LimitExceeded);
            }
        }
        let input = spec.stdin.as_slice().to_vec();
        let process = Running::spawn(spec, dir, limits, None)?;
        if let Some(pipe) = &process.child.stdin {
            nonblocking(pipe)?;
        }
        nonblocking(process.child.stdout.as_ref().ok_or(Error::Io)?)?;
        nonblocking(process.child.stderr.as_ref().ok_or(Error::Io)?)?;
        let expires = Instant::now()
            + Duration::from_millis(
                u64::from(limits.timeout_ms) + u64::from(Limits::default().reconnect_ms),
            );
        self.commands.insert(
            id,
            Job {
                process,
                output: Buffer::default(),
                errors: Buffer::default(),
                expires,
                input,
                input_offset: 0,
            },
        );
        Ok(CommandId { command: id })
    }

    pub fn inspect(&mut self, args: Inspect, limits: &Limits) -> Result<CommandStatus> {
        let job = self
            .commands
            .get_mut(&args.command)
            .ok_or(Error::NotFound)?;
        let stdout = job.output.output(args.stdout, limits.chunk_bytes)?;
        // Keep the combined base64 response inside a frame.
        let stderr = job.errors.output(args.stderr, limits.chunk_bytes)?;
        job.output.discard(args.stdout)?;
        job.errors.discard(args.stderr)?;
        Ok(CommandStatus {
            state: job.process.state,
            code: job.process.code,
            signal: job.process.signal,
            failure: job.process.failure,
            stdout,
            stderr,
        })
    }

    pub fn cancel(&mut self, args: CommandId) -> Result<Empty> {
        self.commands
            .get_mut(&args.command)
            .ok_or(Error::NotFound)?
            .process
            .finish(ProcessState::Cancelled, None)?;
        Ok(Empty {})
    }

    pub fn open_terminal(
        &mut self,
        args: TerminalOpen,
        dir: File,
        limits: &Limits,
        id: u64,
    ) -> Result<TerminalId> {
        if self.terminals.len() >= limits.concurrent_terminals as usize {
            return Err(Error::LimitExceeded);
        }
        let (master, slave) = pty(window(args.rows, args.cols)?)?;
        let idle_ms = args.process.timeout_ms.min(limits.idle_ms);
        let mut process = Running::spawn(args.process, dir, limits, Some(slave))?;
        process.deadline = Instant::now() + Duration::from_millis(limits.absolute_ms.into());
        let lifetime = Lifetime::new(idle_ms, limits.absolute_ms);
        let detach_deadline =
            Some(Instant::now() + Duration::from_millis(limits.reconnect_ms.into()));
        self.terminals.insert(
            id,
            Terminal {
                process,
                master,
                replay: Buffer::default(),
                detach_deadline,
                lifetime,
                attached_once: false,
            },
        );
        Ok(TerminalId { session: id })
    }

    pub fn read_terminal(
        &mut self,
        args: TerminalRead,
        reconnect: bool,
        cap: u32,
    ) -> Result<TerminalOutput> {
        let terminal = self
            .terminals
            .get_mut(&args.session)
            .ok_or(Error::NotFound)?;
        if reconnect && (!terminal.attached_once || terminal.detach_deadline.is_none()) {
            return Err(Error::Conflict);
        }
        if let Some(error) = terminal.process.failure {
            return Err(error);
        }
        let output = terminal.replay.output(args.cursor, cap)?;
        if !terminal.attached_once || reconnect || !output.data.as_slice().is_empty() {
            terminal.lifetime.touch();
        }
        terminal.attached_once = true;
        terminal.detach_deadline = None;
        Ok(TerminalOutput {
            earliest: terminal.replay.start,
            output,
        })
    }

    pub fn resize(&mut self, args: TerminalResize) -> Result<Empty> {
        let terminal = self
            .terminals
            .get_mut(&args.session)
            .ok_or(Error::NotFound)?;
        termios::tcsetwinsize(&terminal.master, window(args.rows, args.cols)?).map_err(os_error)?;
        terminal.lifetime.touch();
        Ok(Empty {})
    }

    pub fn write_terminal(&mut self, args: TerminalWrite, limits: &Limits) -> Result<Written> {
        let terminal = self
            .terminals
            .get_mut(&args.session)
            .ok_or(Error::NotFound)?;
        let data = args.data.as_slice();
        if data.len() > limits.chunk_bytes as usize {
            return Err(Error::LimitExceeded);
        }
        if terminal.process.state != ProcessState::Running {
            return Err(Error::Conflict);
        }
        let count = terminal.master.write(data).map_err(io_error)?;
        if count > 0 {
            terminal.lifetime.touch();
        }
        Ok(Written {
            bytes: count as u32,
        })
    }

    pub fn close_terminal(&mut self, args: TerminalId) -> Result<Empty> {
        let mut terminal = self
            .terminals
            .remove(&args.session)
            .ok_or(Error::NotFound)?;
        terminal
            .process
            .finish(ProcessState::Cancelled, Some(&terminal.master))?;
        Ok(Empty {})
    }
}

#[cfg(target_os = "macos")]
fn only_exited_leader(pid: Pid) -> bool {
    // Seatbelt may report EPERM for a group containing only its zombie
    // leader. Query the kernel's process-group inventory before accepting it.
    const PROC_PGRP_ONLY: u32 = 2;
    let mut members = [0i32; 256];
    let capacity = std::mem::size_of_val(&members);
    // SAFETY: libproc writes at most capacity bytes to this initialized array.
    let bytes = unsafe {
        libc::proc_listpids(
            PROC_PGRP_ONLY,
            pid.as_raw_pid() as u32,
            members.as_mut_ptr().cast(),
            capacity as i32,
        )
    };
    if bytes <= 0 || bytes as usize >= capacity {
        return false;
    }
    let count = bytes as usize / std::mem::size_of::<i32>();
    members[..count]
        .iter()
        .all(|member| *member == 0 || *member == pid.as_raw_pid())
}

#[cfg(not(target_os = "macos"))]
fn only_exited_leader(_pid: Pid) -> bool {
    false
}

// A terminal may create multiple process groups in its session. Linux pidfds
// let us signal a checked session member without signalling a recycled PID.
// A failure for one member does not stop the walk; the first one is returned.
#[cfg(target_os = "linux")]
fn kill_terminal_session(leader: Pid) -> Result<()> {
    let mut first = None;
    for entry in std::fs::read_dir("/proc").map_err(io_error)? {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                first.get_or_insert(io_error(error));
                continue;
            }
        };
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse().ok())
            .and_then(positive_pid)
        else {
            continue;
        };
        if pid == leader || session_of(pid) != Some(leader) {
            continue;
        }
        let fd = match process::pidfd_open(pid, process::PidfdFlags::empty()) {
            Ok(fd) => fd,
            Err(rustix::io::Errno::SRCH) => continue,
            Err(error) => {
                first.get_or_insert(os_error(error));
                continue;
            }
        };
        if session_of(pid) == Some(leader) {
            match process::pidfd_send_signal(fd, Signal::KILL) {
                Ok(()) | Err(rustix::io::Errno::SRCH) => {}
                Err(error) => {
                    first.get_or_insert(os_error(error));
                }
            }
        }
    }
    first.map_or(Ok(()), Err)
}

#[cfg(target_os = "linux")]
fn session_of(pid: Pid) -> Option<Pid> {
    // SAFETY: getsid takes a process number by value. Linux can return zero
    // for a visible task with no session ID in the caller's PID namespace.
    positive_pid(unsafe { libc::getsid(pid.as_raw_pid()) })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(program: &str, args: &[&str]) -> Process {
        Process {
            program: program.to_owned(),
            args: args.iter().map(|arg| (*arg).to_owned()).collect(),
            cwd: String::new(),
            env: BTreeMap::new(),
            stdin: Bytes::default(),
            timeout_ms: 10_000,
        }
    }

    fn directory() -> File {
        File::open(env!("CARGO_MANIFEST_DIR")).unwrap()
    }

    #[test]
    fn cleanup_rejects_nonpositive_process_ids() {
        for raw in [i32::MIN, -1, 0] {
            assert_eq!(positive_pid(raw), None);
        }
        assert_eq!(positive_pid(1).map(Pid::as_raw_pid), Some(1));
    }

    #[test]
    fn failed_terminal_spawn_leaves_no_cleanup_entry() {
        let limits = Limits {
            concurrent_terminals: 1,
            ..Limits::default()
        };
        let mut processes = Processes::default();
        let mut open = TerminalOpen {
            process: fixture("/dev/null/canaveral", &[]),
            rows: 24,
            cols: 80,
        };
        assert!(processes
            .open_terminal(open.clone(), directory(), &limits, 1)
            .is_err());
        assert!(processes.terminals.is_empty());
        open.process = fixture("/bin/cat", &[]);
        let terminal = processes
            .open_terminal(open, directory(), &limits, 2)
            .unwrap();
        processes.close_terminal(terminal).unwrap();
    }

    #[test]
    fn cleanup_accepts_already_reaped_children() {
        for cached in [false, true] {
            let mut running = Running::spawn(
                fixture("/bin/sh", &["-c", "exit 7"]),
                directory(),
                &Limits::default(),
                None,
            )
            .unwrap();
            if cached {
                assert_eq!(running.child.wait().unwrap().code(), Some(7));
            } else {
                process::waitpid(running.child_pid(), process::WaitOptions::empty())
                    .unwrap()
                    .unwrap();
            }
            running.finish(ProcessState::Cancelled, None).unwrap();
            assert_eq!(running.code, cached.then_some(7));
            assert_eq!(running.state, ProcessState::Cancelled);
        }
    }

    #[test]
    fn terminal_cleanup_during_unwind_with_no_session() {
        let (master, _slave) = pty(window(24, 80).unwrap()).unwrap();
        assert!(foreground_group(&master).is_none());
        let running = Running::spawn(
            fixture("/bin/cat", &["/dev/zero"]),
            directory(),
            &Limits::default(),
            None,
        )
        .unwrap();
        let pid = running.child_pid().unwrap();
        let result = std::panic::catch_unwind(move || {
            let _terminal = Terminal {
                process: running,
                master,
                replay: Buffer::default(),
                detach_deadline: None,
                lifetime: Lifetime::new(1_000, 1_000),
                attached_once: false,
            };
            std::panic::resume_unwind(Box::new("fixture unwind"));
        });
        assert_eq!(
            result.unwrap_err().downcast_ref::<&str>(),
            Some(&"fixture unwind")
        );
        assert_eq!(
            process::test_kill_process(pid),
            Err(rustix::io::Errno::SRCH)
        );
    }

    /// Wait until no process is left in `group`. Killed members are zombies
    /// until whoever inherited them reaps them.
    fn group_gone(group: Pid) -> bool {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            match process::test_kill_process_group(group) {
                Err(rustix::io::Errno::SRCH) => return true,
                _ if std::time::Instant::now() >= deadline => return false,
                _ => std::thread::sleep(Duration::from_millis(20)),
            }
        }
    }

    #[test]
    fn failed_command_stop_still_signals_its_group() {
        // The shell waits on a background child in its own process group.
        // A failed stop must not leave that child running.
        let mut running = Running::spawn(
            fixture("/bin/sh", &["-c", "/bin/sleep 30 & /bin/sleep 30; wait"]),
            directory(),
            &Limits::default(),
            None,
        )
        .unwrap();
        let group = running.child_pid().unwrap();
        std::thread::sleep(Duration::from_millis(200));
        running.stop_error = Some(Error::PermissionDenied);
        assert_eq!(
            running.finish(ProcessState::Cancelled, None),
            Err(Error::PermissionDenied)
        );
        assert_eq!(running.state, ProcessState::Failed);
        assert_eq!(running.failure, Some(Error::PermissionDenied));
        assert_eq!(running.retries, 0, "cleanup finished on the first retry");
        assert_eq!(running.child.wait().unwrap().signal(), Some(libc::SIGKILL));
        assert!(group_gone(group), "the command's group survived");
    }

    #[test]
    fn failed_terminal_cleanup_step_still_signals_and_retries() {
        let limits = Limits::default();
        let mut processes = Processes::default();
        let open = TerminalOpen {
            process: fixture("/bin/sh", &["-c", "/bin/sleep 30 & /bin/sleep 30; wait"]),
            rows: 24,
            cols: 80,
        };
        let id = processes
            .open_terminal(open, directory(), &limits, 1)
            .unwrap()
            .session;
        std::thread::sleep(Duration::from_millis(200));
        let terminal = processes.terminals.get_mut(&id).unwrap();
        let group = terminal.process.child_pid().unwrap();
        // The first step fails on the stop and on every retry but the last.
        terminal.process.scan_errors = CLEANUP_RETRIES;
        assert_eq!(
            terminal
                .process
                .finish(ProcessState::Cancelled, Some(&terminal.master)),
            Err(Error::Io)
        );
        assert_eq!(terminal.process.state, ProcessState::Failed);
        assert_eq!(terminal.process.failure, Some(Error::Io));
        // The leader stays unreaped while retries remain, so its group ID
        // cannot be recycled, and is reaped once a retry succeeds.
        assert_eq!(terminal.process.retries, CLEANUP_RETRIES - 1);
        // Ticks are spaced as the server spaces them, so the killed leader
        // has exited by the time the last retry succeeds.
        for _ in 0..CLEANUP_RETRIES {
            std::thread::sleep(Duration::from_millis(20));
            processes.tick(Instant::now(), &limits).unwrap();
        }
        let terminal = processes.terminals.get(&id).unwrap();
        assert_eq!(terminal.process.retries, 0);
        assert_eq!(terminal.process.scan_errors, 0);
        assert_eq!(terminal.process.signal, Some(libc::SIGKILL));
        // Every attempt signalled the leader's group despite the failed step.
        assert!(group_gone(group), "the terminal's group survived");
        assert_eq!(
            processes.read_terminal(
                TerminalRead {
                    session: id,
                    cursor: 0
                },
                false,
                64
            ),
            Err(Error::Io)
        );
    }

    #[test]
    fn cleanup_failure_is_recorded_and_later_commands_still_work() {
        let limits = Limits::default();
        let directory = File::open(env!("CARGO_MANIFEST_DIR")).unwrap();
        let mut processes = Processes::default();
        let spec = Process {
            program: "/bin/cat".to_owned(),
            args: vec!["/dev/zero".to_owned()],
            cwd: String::new(),
            env: BTreeMap::new(),
            stdin: Bytes::default(),
            timeout_ms: 10_000,
        };
        processes
            .run(spec.clone(), directory.try_clone().unwrap(), &limits, 1)
            .unwrap();
        let job = &mut processes.commands.get_mut(&1).unwrap().process;
        assert_eq!(
            job.finish_with(None, |_| Err(Error::PermissionDenied)),
            Err(Error::PermissionDenied)
        );
        processes.tick(Instant::now(), &limits).unwrap();
        let result = processes
            .inspect(
                Inspect {
                    command: 1,
                    stdout: 0,
                    stderr: 0,
                },
                &limits,
            )
            .unwrap();
        assert_eq!(result.state, ProcessState::Failed);
        assert_eq!(result.failure, Some(Error::PermissionDenied));
        processes.run(spec, directory, &limits, 2).unwrap();
        processes.cancel(CommandId { command: 2 }).unwrap();
    }
}
