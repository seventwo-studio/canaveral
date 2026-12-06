use crate::files::{io_error, os_error};
use canaveral_capability::*;
use rustix::fd::AsFd;
use rustix::fs::{self, Mode, OFlags};
use rustix::process::{self, Pid, Signal, WaitId, WaitIdOptions};
use rustix::pty::{self, OpenptFlags};
use rustix::termios::{self, Winsize};
use std::collections::{BTreeMap, VecDeque};
use std::fs::File;
use std::io::{self, Write as _};
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const MAX_ARGUMENTS: usize = 128;
const MAX_ARGUMENT_BYTES: usize = 16 * 1024;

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

struct Running {
    child: Child,
    deadline: Instant,
    state: ProcessState,
    code: Option<i32>,
}

impl Running {
    fn spawn(spec: Process, dir: File, limits: &Limits, slave: Option<File>) -> Result<Self> {
        if spec.program.is_empty()
            || !spec.program.starts_with('/')
            || spec.args.len() > MAX_ARGUMENTS
            || spec.program.len() + spec.args.iter().map(String::len).sum::<usize>()
                > MAX_ARGUMENT_BYTES
            || spec.timeout_ms == 0
            || spec.timeout_ms > limits.timeout_ms
        {
            return Err(Error::InvalidRequest);
        }

        let mut command = Command::new(spec.program);
        command
            .args(spec.args)
            .env_clear()
            .env("PATH", "/usr/bin:/bin");
        let terminal = slave.is_some();
        if let Some(slave) = slave {
            command
                .env("TERM", "xterm-256color")
                .stdin(slave.try_clone().map_err(io_error)?)
                .stdout(slave.try_clone().map_err(io_error)?)
                .stderr(slave);
        } else {
            command
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .process_group(0);
        }

        // SAFETY: this callback runs after fork. It only uses async-signal-safe
        // syscalls (fchdir/setsid/ioctl), leaves allocation to the parent, and
        // uses stdin only after Command has installed the PTY slave there.
        unsafe {
            command.pre_exec(move || {
                process::fchdir(&dir)?;
                if terminal {
                    process::setsid()?;
                    if libc::ioctl(libc::STDIN_FILENO, libc::TIOCSCTTY as libc::c_ulong, 0) < 0 {
                        return Err(io::Error::last_os_error());
                    }
                }
                Ok(())
            });
        }
        let child = command.spawn().map_err(io_error)?;
        Ok(Self {
            child,
            deadline: Instant::now() + Duration::from_millis(spec.timeout_ms.into()),
            state: ProcessState::Running,
            code: None,
        })
    }

    fn finish(&mut self, state: ProcessState, terminal: Option<&File>) -> Result<()> {
        if self.state != ProcessState::Running {
            return Ok(());
        }
        let pid = Pid::from_child(&self.child);
        // Keep the leader waitable until after signalling its group, so the
        // kernel cannot recycle the process ID in between.
        if let Some(foreground) = terminal.and_then(|pty| termios::tcgetpgrp(pty).ok()) {
            if foreground != pid {
                signal_group(foreground)?;
            }
        }
        match signal_group(pid) {
            Err(Error::PermissionDenied)
                if state == ProcessState::Exited && only_exited_leader(pid) => {}
            result => result?,
        }
        self.code = self.child.wait().map_err(io_error)?.code();
        self.state = state;
        Ok(())
    }

    fn tick(&mut self, now: Instant, terminal: Option<&File>) -> Result<()> {
        if self.state != ProcessState::Running {
            return Ok(());
        }
        if now >= self.deadline {
            return self.finish(ProcessState::TimedOut, terminal);
        }
        let pid = Pid::from_child(&self.child);
        let flags = WaitIdOptions::NOHANG | WaitIdOptions::EXITED | WaitIdOptions::NOWAIT;
        match process::waitid(WaitId::Pid(pid), flags) {
            Ok(Some(_)) => self.finish(ProcessState::Exited, terminal),
            Ok(None) | Err(rustix::io::Errno::INTR) => Ok(()),
            Err(error) => Err(os_error(error)),
        }
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.finish(ProcessState::Cancelled, None);
    }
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
}

impl Job {
    fn fill(&mut self, limits: &Limits) -> Result<()> {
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
}

impl Drop for Terminal {
    fn drop(&mut self) {
        let _ = self
            .process
            .finish(ProcessState::Cancelled, Some(&self.master));
    }
}

#[derive(Default)]
pub(crate) struct Processes {
    commands: BTreeMap<u64, Job>,
    terminals: BTreeMap<u64, Terminal>,
}

impl Processes {
    pub fn tick(&mut self, now: Instant, limits: &Limits) -> Result<()> {
        for job in self.commands.values_mut() {
            job.process.tick(now, None)?;
            job.fill(limits)?;
        }
        self.commands
            .retain(|_, job| job.process.state == ProcessState::Running || now < job.expires);
        self.terminals.retain(|_, terminal| {
            terminal.detach_deadline.is_none_or(|expires| now < expires)
                && now < terminal.process.deadline
        });
        for terminal in self.terminals.values_mut() {
            terminal.process.tick(now, Some(&terminal.master))?;
            terminal.replay.fill(
                &mut terminal.master,
                limits.terminal_replay_bytes as usize,
                true,
            )?;
        }
        Ok(())
    }

    pub fn detach(&mut self, limits: &Limits) {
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
        let process = Running::spawn(spec, dir, limits, None)?;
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
        let process = Running::spawn(args.process, dir, limits, Some(slave))?;
        let detach_deadline =
            Some(Instant::now() + Duration::from_millis(limits.reconnect_ms.into()));
        self.terminals.insert(
            id,
            Terminal {
                process,
                master,
                replay: Buffer::default(),
                detach_deadline,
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
        if reconnect && terminal.detach_deadline.is_none() {
            return Err(Error::Conflict);
        }
        let output = terminal.replay.output(args.cursor, cap)?;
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
