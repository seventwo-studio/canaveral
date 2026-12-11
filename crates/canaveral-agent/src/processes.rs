//! Commands and terminals the agent starts, and their cleanup.
//!
//! # Cleanup invariants
//!
//! 1. The agent never signals a process or group identifier that could have
//!    been recycled. Every signal goes to a target it holds stable: its own
//!    unreaped leader, that leader's group and session (whose IDs equal the
//!    leader's process ID, which cannot be reused while the leader is
//!    unreaped), or, on Linux, a session member through a pidfd it opened
//!    and then checked. The leader is collected only after the last signal
//!    round. No group ID read from elsewhere, such as a terminal's
//!    foreground group, is ever signalled. A separate group that no stable
//!    target reaches, such as a job-control group on macOS or a process that
//!    left the session, is the supervisor's to clean up. Session membership
//!    on Linux is checked when the member is looked up and can change before
//!    the signal is delivered; the pidfd still targets the process that was
//!    checked, never a recycled ID.
//!
//!    This rests on exclusive reaping: only the agent collects its
//!    children. `waitid` with `WNOWAIT` leaves the leader waitable, but an
//!    ignored `SIGCHLD`, `SA_NOCLDWAIT` or another thread collecting with
//!    `waitpid(-1)` releases its ID behind the agent's back. The executable
//!    calls `establish_child_reaping` at startup; embedders must provide
//!    the same. Any unexpected wait error, such as `ECHILD`, means the agent
//!    no longer holds the ID: it signals nothing more for that process and
//!    records the cleanup as unresolved.
//! 2. No cleanup call blocks without bound. Signalling never waits, and the
//!    leader is collected with non-blocking waits on later ticks, up to
//!    `COLLECT_WINDOW`. `Drop` and `shutdown` spread the signal rounds and
//!    their polls over at most `DROP_COLLECT`, and run any round still due
//!    at its end at once.
//! 3. Cleanup that cannot be completed is never dropped silently. A process
//!    is tracked from the moment it is spawned: a later setup failure
//!    retires it like any other. A process that leaves the API (closed,
//!    expired, evicted, or failed during setup) before its cleanup finishes
//!    stays tracked in `retiring`. When the signal rounds run out with a
//!    failure, the leader is still not collected at the end of the window,
//!    or a wait fails unexpectedly, the cleanup is handed to the supervisor
//!    and recorded in `unresolved`: `commands.inspect` and terminal reads
//!    report its failure, and `Agent::unresolved_cleanup` lists every
//!    record. `Agent::shutdown` stops everything, collects within the
//!    bounded window and returns the records. `Drop` is a bounded best
//!    effort that records nothing; the supervisor's containment teardown is
//!    the backstop for a dropped agent.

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
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::process::{Child, Command, Stdio};
use std::time::Duration;
use tokio::time::Instant;

const MAX_ARGUMENTS: usize = 128;
const MAX_ARGUMENT_BYTES: usize = 16 * 1024;
/// Signal rounds in one cleanup: the first when the process stops, then one
/// per tick while a round fails. The leader stays unreaped until a round
/// succeeds or the rounds run out.
const SIGNAL_ROUNDS: u8 = 8;
/// How long ticks keep collecting a signalled leader, without blocking,
/// before the cleanup is handed to the supervisor.
const COLLECT_WINDOW: Duration = Duration::from_secs(10);
/// How long `Drop` polls for signalled leaders before it hands them to the
/// supervisor.
const DROP_COLLECT: Duration = Duration::from_millis(100);
/// Unresolved cleanups recorded, and retiring processes tracked, per
/// incarnation. At either bound new commands and terminals are refused.
pub const MAX_UNRESOLVED: usize = 64;

/// A command or terminal by its API identifier.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum Resource {
    Command(u64),
    Terminal(u64),
}

/// Cleanup the agent could not complete and handed to the supervisor. The
/// record stays for the life of the incarnation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct UnresolvedCleanup {
    pub resource: Resource,
    pub failure: Error,
}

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

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Cleanup {
    /// The process has not stopped.
    Idle,
    /// Signal rounds left; the leader is not collected yet.
    Signalling { rounds: u8, until: Instant },
    /// Collecting the leader without blocking until `until`.
    Collecting { until: Instant },
    /// The leader was collected, or the cleanup was handed over.
    Done,
}

struct Running {
    child: Child,
    deadline: Instant,
    state: ProcessState,
    code: Option<i32>,
    signal: Option<i32>,
    failure: Option<Error>,
    cleanup: Cleanup,
    /// The leader's status was collected. Its IDs may be recycled from then
    /// on, so nothing is signalled.
    reaped: bool,
    /// A wait failed unexpectedly, for example with `ECHILD` because
    /// something else collected the leader. The agent no longer holds its
    /// ID, so nothing is signalled and the cleanup is handed over.
    lost: bool,
    /// The cleanup could not be completed and is the supervisor's.
    handed_over: bool,
    /// A terminal leader, which leads its own session. Only Linux walks it.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    session: bool,
    /// Injected failure of the next signal round, alongside its steps.
    #[cfg(test)]
    stop_error: Option<Error>,
    /// Injected failures of the first step of the next rounds: on Linux the
    /// session walk is skipped as if it failed.
    #[cfg(test)]
    step_errors: u8,
    /// A leader that never exits as far as collection can tell.
    #[cfg(test)]
    hold: bool,
    /// Injected error of the next wait on the leader at one probe point.
    #[cfg(test)]
    wait_error: Option<(Probe, rustix::io::Errno)>,
    /// Injected refusal of the next group signal, as Seatbelt can give.
    #[cfg(test)]
    refuse_group: bool,
    /// Signal steps that used a process or group number.
    #[cfg(test)]
    numeric_signals: u32,
    /// Observe the start of the first signal round.
    #[cfg(test)]
    on_signal: Option<Box<dyn FnOnce() + Send + Sync + std::panic::UnwindSafe>>,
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
            cleanup: Cleanup::Idle,
            reaped: false,
            lost: false,
            handed_over: false,
            session: terminal,
            #[cfg(test)]
            stop_error: None,
            #[cfg(test)]
            step_errors: 0,
            #[cfg(test)]
            hold: false,
            #[cfg(test)]
            wait_error: None,
            #[cfg(test)]
            refuse_group: false,
            #[cfg(test)]
            numeric_signals: 0,
            #[cfg(test)]
            on_signal: None,
        })
    }

    /// Stop a running process: signal it now and collect it on later ticks.
    /// Returns the error of a failed first signal round; the failure is also
    /// recorded and the rounds continue on later ticks.
    fn finish(&mut self, state: ProcessState) -> Result<()> {
        if self.state != ProcessState::Running {
            return self.failure.map_or(Ok(()), Err);
        }
        self.state = state;
        self.begin()
    }

    /// Record a failure and still clean up.
    fn fail(&mut self, error: Error) {
        self.record(error);
        if self.cleanup == Cleanup::Idle {
            let _ = self.begin();
        }
    }

    fn record(&mut self, error: Error) {
        self.state = ProcessState::Failed;
        self.failure.get_or_insert(error);
    }

    fn begin(&mut self) -> Result<()> {
        let now = Instant::now();
        self.cleanup = Cleanup::Signalling {
            rounds: SIGNAL_ROUNDS,
            until: now + COLLECT_WINDOW,
        };
        self.advance(now)
    }

    /// One non-blocking cleanup step: a signal round while one is due, then
    /// a collection attempt. Returns the error of this step's signal round.
    fn advance(&mut self, now: Instant) -> Result<()> {
        let mut result = Ok(());
        if let Cleanup::Signalling { rounds, until } = self.cleanup {
            result = self.signal_round();
            if self.lost {
                return result;
            }
            let rounds = rounds - 1;
            self.cleanup = match &result {
                Err(error) => {
                    self.record(*error);
                    if rounds == 0 {
                        // Some target may survive; the leader can now be
                        // collected, after which nothing more is signalled.
                        self.handed_over = true;
                        Cleanup::Collecting { until }
                    } else {
                        Cleanup::Signalling { rounds, until }
                    }
                }
                Ok(()) => Cleanup::Collecting { until },
            };
        }
        if let Cleanup::Collecting { until } = self.cleanup {
            self.collect();
            if self.reaped {
                self.cleanup = Cleanup::Done;
            } else if now >= until {
                self.record(Error::DeadlineExceeded);
                self.handed_over = true;
                self.cleanup = Cleanup::Done;
            }
        }
        result
    }

    /// Signal every target this cleanup holds stable: the unreaped leader,
    /// its group and, on Linux, the checked members of its session. Every
    /// step runs even when an earlier one fails; the first failure is
    /// returned.
    fn signal_round(&mut self) -> Result<()> {
        #[cfg(test)]
        if let Some(on_signal) = self.on_signal.take() {
            on_signal();
        }
        let mut first = None;
        #[cfg(test)]
        if let Some(error) = self.stop_error.take() {
            note(&mut first, Err(error));
        }
        let skipped = self.injected_step_error();
        if skipped {
            note(&mut first, Err(Error::Io));
        }
        let Some(pid) = self.leader() else {
            return first.map_or(Ok(()), Err);
        };
        // Every probe that fails means the leader's IDs may have been
        // recycled (collected outside this cleanup, or no longer waitable):
        // the cleanup is lost and nothing more is signalled.
        let lost = |this: &mut Self, first: &mut Option<Error>, error| {
            this.lose(error);
            note(first, Err(os_error(error)));
            first.map_or(Ok(()), Err)
        };
        if let Err(error) = self.exited(Probe::Round, pid) {
            return lost(self, &mut first, error);
        }
        #[cfg(target_os = "linux")]
        if self.session && !skipped {
            self.count_signal();
            note(&mut first, kill_terminal_session(pid));
        }
        // The group first, which holds the leader unless it moved itself.
        self.count_signal();
        let group = signal_leader_group(pid);
        match self.injected_group_refusal(group) {
            // Seatbelt can refuse a group that holds only its exited leader.
            Err(Error::PermissionDenied) => match self.exited(Probe::GroupRefused, pid) {
                Ok(true) if only_exited_leader(pid) => {}
                Ok(_) => note(&mut first, Err(Error::PermissionDenied)),
                Err(error) => return lost(self, &mut first, error),
            },
            result => note(&mut first, result),
        }
        match self.exited(Probe::AfterGroup, pid) {
            Ok(false) => {
                self.count_signal();
                note(&mut first, self.child.kill().map_err(io_error));
            }
            Ok(true) => {}
            Err(error) => return lost(self, &mut first, error),
        }
        first.map_or(Ok(()), Err)
    }

    /// Whether the unreaped leader has exited, leaving it waitable. Every
    /// caller hands an error to `lose`.
    fn exited(&mut self, _at: Probe, pid: Pid) -> rustix::io::Result<bool> {
        #[cfg(test)]
        if let Some(error) = self.injected_wait_error(_at) {
            return Err(error);
        }
        child_exited(pid)
    }

    #[cfg(test)]
    fn injected_wait_error(&mut self, at: Probe) -> Option<rustix::io::Errno> {
        match self.wait_error {
            Some((probe, error)) if probe == at => {
                self.wait_error = None;
                Some(error)
            }
            _ => None,
        }
    }

    #[cfg(test)]
    fn injected_group_refusal(&mut self, result: Result<()>) -> Result<()> {
        if std::mem::take(&mut self.refuse_group) {
            Err(Error::PermissionDenied)
        } else {
            result
        }
    }

    #[cfg(not(test))]
    fn injected_group_refusal(&mut self, result: Result<()>) -> Result<()> {
        result
    }

    /// A wait failed unexpectedly: the agent no longer holds the leader's
    /// ID. Signal nothing more, never wait on that ID again (another child
    /// of the agent may hold it by now), and hand the cleanup over. The
    /// record stays whatever happens to the process afterwards.
    fn lose(&mut self, error: rustix::io::Errno) {
        self.lost = true;
        self.record(os_error(error));
        self.handed_over = true;
        self.cleanup = Cleanup::Done;
    }

    #[cfg(test)]
    fn count_signal(&mut self) {
        self.numeric_signals += 1;
    }

    #[cfg(not(test))]
    fn count_signal(&mut self) {}

    #[cfg(test)]
    fn injected_step_error(&mut self) -> bool {
        self.step_errors
            .checked_sub(1)
            .map(|left| self.step_errors = left)
            .is_some()
    }

    #[cfg(not(test))]
    fn injected_step_error(&mut self) -> bool {
        false
    }

    /// The leader's process ID while it is unreaped, and so stable.
    fn leader(&self) -> Option<Pid> {
        if self.reaped || self.lost {
            return None;
        }
        i32::try_from(self.child.id()).ok().and_then(positive_pid)
    }

    /// Collect the leader without blocking, keeping its status.
    fn collect(&mut self) {
        #[cfg(test)]
        if self.hold {
            return;
        }
        if self.reaped || self.lost {
            return;
        }
        #[cfg(test)]
        if let Some(error) = self.injected_wait_error(Probe::Collect) {
            return self.lose(error);
        }
        match self.child.try_wait() {
            Ok(Some(status)) => {
                self.code = status.code();
                self.signal = status.signal();
                self.reaped = true;
            }
            Ok(None) => {}
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => self.lose(
                error
                    .raw_os_error()
                    .map_or(rustix::io::Errno::IO, rustix::io::Errno::from_raw_os_error),
            ),
        }
    }

    /// Nothing is left to do or report for this process.
    fn settled(&self) -> bool {
        self.cleanup == Cleanup::Done && (self.reaped || self.lost)
    }

    fn tick(&mut self, now: Instant) -> Result<()> {
        if self.state != ProcessState::Running {
            match self.cleanup {
                // A handed-over leader that exits late is collected; nothing
                // is signalled.
                Cleanup::Done => self.collect(),
                _ => {
                    let _ = self.advance(now);
                }
            }
            return Ok(());
        }
        if now >= self.deadline {
            return self.finish(ProcessState::TimedOut);
        }
        let Some(pid) = self.leader() else {
            return self.finish(ProcessState::Exited);
        };
        match self.exited(Probe::Running, pid) {
            Ok(true) => self.finish(ProcessState::Exited),
            Ok(false) => Ok(()),
            Err(error) => {
                self.lose(error);
                Ok(())
            }
        }
    }

    /// Run every signal round now, without waiting between them.
    fn signal_now(&mut self) {
        if self.state == ProcessState::Running {
            let _ = self.finish(ProcessState::Cancelled);
        }
        while let Cleanup::Signalling { .. } = self.cleanup {
            let _ = self.advance(Instant::now());
        }
    }

    /// Give up collecting: the supervisor owns what is left.
    fn hand_over(&mut self) {
        if self.cleanup != Cleanup::Done {
            if !self.reaped {
                self.record(Error::DeadlineExceeded);
            }
            self.handed_over = true;
            self.cleanup = Cleanup::Done;
        }
    }
}

impl Drop for Running {
    /// Bounded: signal now, poll for the leader for at most `DROP_COLLECT`,
    /// then leave it to the supervisor.
    fn drop(&mut self) {
        settle([self]);
    }
}

/// Stop every process and run their cleanup together for at most
/// `DROP_COLLECT`, then hand over the rest.
///
/// A refused signal round is retried a fraction of the window later, as a
/// tick would, never back to back: a group signal can be refused while a
/// killed leader is still exiting (macOS refuses a terminal session's group),
/// and only once the leader is waitable can a later round accept the refusal
/// for a group that holds nothing else. The leader stays unreaped while
/// rounds remain. Rounds still due when the window closes run at once.
fn settle<'a>(processes: impl IntoIterator<Item = &'a mut Running>) {
    let mut processes: Vec<_> = processes
        .into_iter()
        .filter(|process| process.cleanup != Cleanup::Done)
        .collect();
    for process in &mut processes {
        if process.state == ProcessState::Running {
            let _ = process.finish(ProcessState::Cancelled);
        } else if process.cleanup == Cleanup::Idle {
            let _ = process.begin();
        }
    }
    let start = std::time::Instant::now();
    let spacing = DROP_COLLECT / u32::from(SIGNAL_ROUNDS);
    let mut next_round = start + spacing;
    loop {
        let round_due = std::time::Instant::now() >= next_round;
        if round_due {
            next_round += spacing;
        }
        processes.retain_mut(|process| {
            // A due round also collects the leader when it succeeds.
            if round_due || !matches!(process.cleanup, Cleanup::Signalling { .. }) {
                let _ = process.advance(Instant::now());
            }
            process.cleanup != Cleanup::Done
        });
        if processes.is_empty() || start.elapsed() >= DROP_COLLECT {
            break;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    for process in processes {
        process.signal_now();
        process.hand_over();
    }
}

/// The points where cleanup probes the leader with a non-blocking wait.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Probe {
    /// A running process's liveness check on a tick.
    Running,
    /// The start of a signal round.
    Round,
    /// After the group signal was refused.
    GroupRefused,
    /// After the group signal, before signalling the leader itself.
    AfterGroup,
    /// The collecting wait (`try_wait`). Only tests name it.
    #[cfg(test)]
    Collect,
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

/// Signal the group whose ID is the unreaped leader's process ID. Only
/// `Running::signal_round` calls this, with `Running::leader`.
fn signal_leader_group(leader: Pid) -> Result<()> {
    match process::kill_process_group(leader, Signal::KILL) {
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

#[derive(Default)]
pub(crate) struct Processes {
    commands: BTreeMap<u64, Job>,
    terminals: BTreeMap<u64, Terminal>,
    /// Processes that left the API before their cleanup finished, and
    /// handed-over leaders that may still exit late.
    retiring: Vec<(Resource, Running)>,
    unresolved: BTreeMap<Resource, Error>,
    /// Runs as the first setup step after a command is spawned.
    #[cfg(test)]
    setup: Option<fn(&mut Running) -> Result<()>>,
}

impl Drop for Processes {
    /// Bounded: every process is signalled, then all are collected together
    /// for at most `DROP_COLLECT`.
    fn drop(&mut self) {
        settle(
            self.commands
                .values_mut()
                .map(|job| &mut job.process)
                .chain(
                    self.terminals
                        .values_mut()
                        .map(|terminal| &mut terminal.process),
                )
                .chain(self.retiring.iter_mut().map(|(_, process)| process)),
        );
    }
}

impl Processes {
    #[cfg(test)]
    pub(crate) fn fail_command_cleanup(&mut self, id: u64) {
        self.commands.get_mut(&id).unwrap().process.stop_error = Some(Error::PermissionDenied);
    }

    /// Cleanup the agent handed to the supervisor, for the embedder to act on.
    pub fn unresolved(&self) -> Vec<UnresolvedCleanup> {
        self.unresolved
            .iter()
            .map(|(&resource, &failure)| UnresolvedCleanup { resource, failure })
            .collect()
    }

    fn unresolved_failure(&self, resource: Resource) -> Error {
        self.unresolved
            .get(&resource)
            .copied()
            .unwrap_or(Error::NotFound)
    }

    /// Admit a new process only while unresolved cleanup is bounded.
    fn admit_process(&self) -> Result<()> {
        if self.unresolved.len() >= MAX_UNRESOLVED || self.retiring.len() >= MAX_UNRESOLVED {
            return Err(Error::LimitExceeded);
        }
        Ok(())
    }

    /// Take a process out of the API. Its cleanup starts if needed and keeps
    /// running on later ticks; it is never dropped unfinished.
    fn retire(&mut self, resource: Resource, mut process: Running) {
        if process.state == ProcessState::Running {
            let _ = process.finish(ProcessState::Cancelled);
        }
        if process.handed_over {
            self.unresolved
                .entry(resource)
                .or_insert(process.failure.unwrap_or(Error::Io));
        }
        if !process.settled() {
            self.retiring.push((resource, process));
        }
    }

    pub fn tick(&mut self, now: Instant, limits: &Limits) -> Result<()> {
        for job in self.commands.values_mut() {
            if let Err(error) = job.process.tick(now).and_then(|()| job.fill(limits)) {
                if job.process.failure.is_none() {
                    job.process.fail(error);
                }
            }
        }
        let expired: Vec<_> = self
            .commands
            .iter()
            .filter(|(_, job)| job.process.state != ProcessState::Running && now >= job.expires)
            .map(|(&id, _)| id)
            .collect();
        for id in expired {
            if let Some(job) = self.commands.remove(&id) {
                self.retire(Resource::Command(id), job.process);
            }
        }
        let expired: Vec<_> = self
            .terminals
            .iter()
            .filter(|(_, terminal)| {
                terminal
                    .detach_deadline
                    .is_some_and(|expires| now >= expires)
                    || !terminal.lifetime.live(now)
            })
            .map(|(&id, _)| id)
            .collect();
        for id in expired {
            if let Some(terminal) = self.terminals.remove(&id) {
                self.retire(Resource::Terminal(id), terminal.process);
            }
        }
        for terminal in self.terminals.values_mut() {
            if let Err(error) = terminal.process.tick(now).and_then(|()| {
                terminal.replay.fill(
                    &mut terminal.master,
                    limits.terminal_replay_bytes as usize,
                    true,
                )
            }) {
                if terminal.process.failure.is_none() {
                    terminal.process.fail(error);
                }
            }
        }
        for (_, process) in &mut self.retiring {
            let _ = process.tick(now);
        }
        // Record every cleanup handed over this tick, wherever it is tracked.
        let handed_over = self
            .commands
            .iter()
            .map(|(&id, job)| (Resource::Command(id), &job.process))
            .chain(
                self.terminals
                    .iter()
                    .map(|(&id, terminal)| (Resource::Terminal(id), &terminal.process)),
            )
            .chain(
                self.retiring
                    .iter()
                    .map(|(resource, process)| (*resource, process)),
            )
            .filter(|(_, process)| process.handed_over)
            .map(|(resource, process)| (resource, process.failure.unwrap_or(Error::Io)))
            .collect::<Vec<_>>();
        for (resource, failure) in handed_over {
            self.unresolved.entry(resource).or_insert(failure);
        }
        self.retiring.retain(|(_, process)| !process.settled());
        Ok(())
    }

    pub fn detach(&mut self, limits: &Limits) {
        for job in self.commands.values_mut() {
            let _ = job.process.finish(ProcessState::Cancelled);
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
        self.admit_process()?;
        if self.commands.len() >= limits.concurrent_commands as usize {
            if let Some((&retired, _)) = self.commands.iter().find(|(_, job)| job.drained()) {
                if let Some(job) = self.commands.remove(&retired) {
                    self.retire(Resource::Command(retired), job.process);
                }
            } else {
                return Err(Error::LimitExceeded);
            }
        }
        let input = spec.stdin.as_slice().to_vec();
        let process = Running::spawn(spec, dir, limits, None)?;
        // Tracked from here on: a setup failure retires the process, so its
        // cleanup is finished or recorded like any other.
        let mut job = Job {
            process,
            output: Buffer::default(),
            errors: Buffer::default(),
            expires: Instant::now()
                + Duration::from_millis(
                    u64::from(limits.timeout_ms) + u64::from(Limits::default().reconnect_ms),
                ),
            input,
            input_offset: 0,
        };
        if let Err(error) = self.set_up(&mut job.process) {
            job.process.fail(error);
            self.retire(Resource::Command(id), job.process);
            return Err(error);
        }
        self.commands.insert(id, job);
        Ok(CommandId { command: id })
    }

    /// Make a spawned command's pipes non-blocking.
    fn set_up(&mut self, process: &mut Running) -> Result<()> {
        #[cfg(test)]
        if let Some(setup) = self.setup {
            setup(process)?;
        }
        let child = &process.child;
        if let Some(pipe) = &child.stdin {
            nonblocking(pipe)?;
        }
        nonblocking(child.stdout.as_ref().ok_or(Error::Io)?)?;
        nonblocking(child.stderr.as_ref().ok_or(Error::Io)?)
    }

    /// Stop every command and terminal, collect all of them together for at
    /// most `DROP_COLLECT`, record what is left as unresolved and return
    /// every record. Nothing is left to `Drop`.
    pub fn shutdown(&mut self) -> Vec<UnresolvedCleanup> {
        for (id, job) in std::mem::take(&mut self.commands) {
            self.retire(Resource::Command(id), job.process);
        }
        // Closing the last master sends SIGHUP. Keep the masters open while
        // cleanup signals and collects the leaders: macOS can refuse a group
        // signal while the hangup is making its leader exit but it is still
        // too early to observe that exit with waitid.
        let mut masters = Vec::with_capacity(self.terminals.len());
        for (id, terminal) in std::mem::take(&mut self.terminals) {
            masters.push(terminal.master);
            self.retire(Resource::Terminal(id), terminal.process);
        }
        settle(self.retiring.iter_mut().map(|(_, process)| process));
        drop(masters);
        for (resource, process) in &self.retiring {
            if process.handed_over {
                self.unresolved
                    .entry(*resource)
                    .or_insert(process.failure.unwrap_or(Error::Io));
            }
        }
        self.retiring.clear();
        self.unresolved()
    }

    pub fn inspect(&mut self, args: Inspect, limits: &Limits) -> Result<CommandStatus> {
        let Some(job) = self.commands.get_mut(&args.command) else {
            return Err(self.unresolved_failure(Resource::Command(args.command)));
        };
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
            .finish(ProcessState::Cancelled)?;
        Ok(Empty {})
    }

    pub fn open_terminal(
        &mut self,
        args: TerminalOpen,
        dir: File,
        limits: &Limits,
        id: u64,
    ) -> Result<TerminalId> {
        self.admit_process()?;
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
        let Some(terminal) = self.terminals.get_mut(&args.session) else {
            return Err(self.unresolved_failure(Resource::Terminal(args.session)));
        };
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
        let result = terminal.process.finish(ProcessState::Cancelled);
        self.retire(Resource::Terminal(args.session), terminal.process);
        result.map(|()| Empty {})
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

/// Whether this process's `SIGCHLD` disposition leaves exited children
/// waitable by their parent: not ignored and without `SA_NOCLDWAIT`. With
/// either, the kernel reaps children itself and their IDs can be reused
/// while the agent still means to signal them.
pub fn sigchld_leaves_children_waitable() -> io::Result<bool> {
    let mut current = std::mem::MaybeUninit::<libc::sigaction>::zeroed();
    // SAFETY: a null new action only reads the current one into `current`,
    // which is valid for writes.
    if unsafe { libc::sigaction(libc::SIGCHLD, std::ptr::null(), current.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: sigaction succeeded and filled the zero-initialized struct.
    let current = unsafe { current.assume_init() };
    Ok(current.sa_sigaction != libc::SIG_IGN && current.sa_flags & libc::SA_NOCLDWAIT == 0)
}

/// For agent executables, at startup: reset `SIGCHLD` to its default
/// disposition, which leaves exited children waitable, and verify it.
/// Embedders must instead ensure that nothing else in the process collects
/// the agent's children, since process cleanup relies on that.
pub fn establish_child_reaping() -> io::Result<()> {
    // SAFETY: an all-zero sigaction is a valid value: default handler, no
    // flags, and a mask that sigemptyset then initializes.
    let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
    action.sa_sigaction = libc::SIG_DFL;
    // SAFETY: both calls receive valid pointers to initialized values.
    if unsafe { libc::sigemptyset(&mut action.sa_mask) } != 0
        || unsafe { libc::sigaction(libc::SIGCHLD, &action, std::ptr::null_mut()) } != 0
    {
        return Err(io::Error::last_os_error());
    }
    if !sigchld_leaves_children_waitable()? {
        return Err(io::Error::other(
            "SIGCHLD still reaps children automatically",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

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

    fn spawn(program: &str, args: &[&str]) -> Running {
        Running::spawn(
            fixture(program, args),
            directory(),
            &Limits::default(),
            None,
        )
        .unwrap()
    }

    /// Tick until the cleanup has nothing left to do, as the server would.
    fn settle_by_ticks(running: &mut Running) {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while !running.settled() {
            assert!(
                std::time::Instant::now() < deadline,
                "cleanup did not settle"
            );
            std::thread::sleep(Duration::from_millis(5));
            running.tick(Instant::now()).unwrap();
        }
    }

    fn tick_until(processes: &mut Processes, done: impl Fn(&Processes) -> bool) {
        let limits = Limits::default();
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while !done(processes) {
            assert!(
                std::time::Instant::now() < deadline,
                "condition not reached"
            );
            std::thread::sleep(Duration::from_millis(5));
            processes.tick(Instant::now(), &limits).unwrap();
        }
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
        tick_until(&mut processes, |processes| processes.retiring.is_empty());
        assert!(processes.unresolved().is_empty());
    }

    /// A leader the agent collected itself is settled: nothing more is
    /// signalled and nothing is handed over.
    #[test]
    fn cleanup_accepts_a_leader_it_collected() {
        let mut running = spawn("/bin/sh", &["-c", "exit 7"]);
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while !running.reaped {
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
            running.collect();
        }
        running.finish(ProcessState::Cancelled).unwrap();
        assert!(running.settled());
        assert_eq!(running.code, Some(7));
        assert_eq!(running.state, ProcessState::Cancelled);
        assert!(!running.handed_over);
        assert_eq!(running.numeric_signals, 0);
        assert!(running.leader().is_none(), "nothing more is signalled");
    }

    /// Invariant 1 rests on exclusive reaping. A leader collected by
    /// something else (`ECHILD`), or any other unexpected wait error at any
    /// probe point of the cleanup, means the agent no longer holds its ID:
    /// no process or group number is signalled after the failed probe, the
    /// leader is never waited on again, and the cleanup is recorded as
    /// unresolved and returned by `shutdown`, even when the process exits
    /// (the group signal sent before the failed probe kills it) and a wait
    /// would now succeed.
    #[test]
    fn unexpected_wait_error_signals_nothing_and_is_unresolved() {
        let limits = Limits::default();
        let cases = [
            (None, false),
            (Some(Probe::Running), false),
            (Some(Probe::Round), false),
            (Some(Probe::GroupRefused), true),
            (Some(Probe::AfterGroup), false),
            (Some(Probe::Collect), false),
        ];
        for (probe, refuse_group) in cases {
            let mut processes = Processes::default();
            processes
                .run(fixture("/bin/sleep", &["30"]), directory(), &limits, 1)
                .unwrap();
            let process = &mut processes.commands.get_mut(&1).unwrap().process;
            let pid = process.leader().unwrap();
            match probe {
                None => {
                    // Another reaper collects the leader behind the agent's back.
                    process.child.kill().unwrap();
                    process::waitpid(Some(pid), process::WaitOptions::empty())
                        .unwrap()
                        .unwrap();
                }
                Some(probe) => {
                    process.wait_error = Some((probe, rustix::io::Errno::INVAL));
                    process.refuse_group = refuse_group;
                }
            }
            if probe == Some(Probe::Running) {
                processes.tick(Instant::now(), &limits).unwrap();
            }
            let _ = processes.cancel(CommandId { command: 1 });
            let process = &processes.commands.get(&1).unwrap().process;
            assert!(process.lost, "probe {probe:?}");
            assert!(process.leader().is_none(), "probe {probe:?}");
            assert!(process.settled(), "probe {probe:?}");
            assert!(process.wait_error.is_none(), "probe {probe:?} was reached");
            let signalled = process.numeric_signals;
            // Signals before the failed probe: none when the leader was
            // already gone or the first probe failed, the group signal when
            // a later probe failed, at most group and leader before the
            // collecting wait.
            let expected = match probe {
                None | Some(Probe::Running | Probe::Round) => 0..=0,
                Some(Probe::GroupRefused | Probe::AfterGroup) => 1..=1,
                Some(Probe::Collect) => 1..=2,
            };
            assert!(
                expected.contains(&signalled),
                "probe {probe:?}: {signalled}"
            );
            // The leader exits (the group signal killed it), but nothing
            // waits on it, signals it or drops its record.
            std::thread::sleep(Duration::from_millis(50));
            for _ in 0..5 {
                processes.tick(Instant::now(), &limits).unwrap();
            }
            let process = &processes.commands.get(&1).unwrap().process;
            assert_eq!(process.numeric_signals, signalled, "probe {probe:?}");
            assert!(!process.reaped, "probe {probe:?}: never waited on again");
            let record = vec![UnresolvedCleanup {
                resource: Resource::Command(1),
                failure: Error::Io,
            }];
            assert_eq!(processes.unresolved(), record, "probe {probe:?}");
            let status = processes
                .inspect(
                    Inspect {
                        command: 1,
                        stdout: 0,
                        stderr: 0,
                    },
                    &limits,
                )
                .unwrap();
            assert_eq!(
                (status.state, status.failure),
                (ProcessState::Failed, Some(Error::Io)),
                "probe {probe:?}"
            );
            assert_eq!(processes.shutdown(), record, "probe {probe:?}");
            if probe.is_some() {
                // The agent no longer touches the fixture; end it here.
                let _ = process::kill_process(pid, Signal::KILL);
                process::waitpid(Some(pid), process::WaitOptions::empty()).unwrap();
            }
        }
    }

    /// Invariant 3: a setup failure after a successful spawn retires the
    /// process instead of dropping it. Its cleanup runs on later ticks, and
    /// a cleanup that cannot finish is recorded.
    #[test]
    fn post_spawn_setup_failure_is_tracked_and_reported() {
        fn wait_for_group(process: &Running) {
            let stdout = process.child.stdout.as_ref().unwrap();
            let mut poll_fd = libc::pollfd {
                fd: stdout.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: poll_fd is an initialized entry and stdout owns the fd.
            let ready = unsafe { libc::poll(&mut poll_fd, 1, 5_000) };
            assert_eq!(ready, 1, "shell did not announce its group: {ready}");
            nonblocking(stdout).unwrap();
            let mut marker = [0];
            assert_eq!(rustix::io::read(stdout, &mut marker).unwrap(), 1);
            assert_eq!(&marker, b"R");
        }

        let limits = Limits::default();
        for cleanup_fails in [false, true] {
            let mut processes = Processes::default();
            processes.setup = Some(if cleanup_fails {
                |process: &mut Running| {
                    wait_for_group(process);
                    process.step_errors = u8::MAX;
                    Err(Error::Io)
                }
            } else {
                |process: &mut Running| {
                    wait_for_group(process);
                    // The initial signal round can already reap the leader.
                    // Hold collection until retirement has been checked.
                    process.hold = true;
                    Err(Error::Io)
                }
            });
            assert_eq!(
                processes.run(
                    // Report readiness after both children are in the group
                    // and the shell has no more children to fork.
                    fixture(
                        "/bin/sh",
                        &["-c", "/bin/sleep 30 & /bin/sleep 30 & printf R; wait"]
                    ),
                    directory(),
                    &limits,
                    1
                ),
                Err(Error::Io)
            );
            assert!(processes.commands.is_empty());
            assert_eq!(
                processes.retiring.len(),
                1,
                "the spawned process is tracked"
            );
            let group = processes.retiring[0].1.leader().unwrap();
            processes.retiring[0].1.hold = false;
            tick_until(&mut processes, |processes| processes.retiring.is_empty());
            assert!(group_gone(group), "the command's group survived");
            let expected = cleanup_fails.then_some(UnresolvedCleanup {
                resource: Resource::Command(1),
                failure: Error::Io,
            });
            assert_eq!(processes.unresolved(), Vec::from_iter(expected));
        }
    }

    /// `shutdown` stops every process, collects within the bounded window
    /// and returns what is left, including a leader that does not exit and
    /// records made earlier, before the registry is destroyed.
    #[test]
    fn shutdown_returns_unresolved_cleanup() {
        let limits = Limits::default();
        let mut processes = Processes::default();
        for id in 1..=2 {
            processes
                .run(fixture("/bin/sleep", &["30"]), directory(), &limits, id)
                .unwrap();
        }
        processes.commands.get_mut(&2).unwrap().process.hold = true;
        let open = TerminalOpen {
            process: fixture("/bin/sleep", &["30"]),
            rows: 24,
            cols: 80,
        };
        processes
            .open_terminal(open, directory(), &limits, 3)
            .unwrap();
        let pids: Vec<_> = processes
            .commands
            .values()
            .map(|job| job.process.leader().unwrap())
            .chain([processes.terminals[&3].process.leader().unwrap()])
            .collect();
        processes.unresolved.insert(Resource::Command(9), Error::Io);
        let started = std::time::Instant::now();
        let unresolved = processes.shutdown();
        assert!(started.elapsed() < DROP_COLLECT * 10, "shutdown is bounded");
        for record in [
            UnresolvedCleanup {
                resource: Resource::Command(2),
                failure: Error::DeadlineExceeded,
            },
            UnresolvedCleanup {
                resource: Resource::Command(9),
                failure: Error::Io,
            },
        ] {
            assert!(unresolved.contains(&record), "{record:?} in {unresolved:?}");
        }
        // A loaded host can also miss the window for the others; they are
        // then reported the same way, never dropped.
        assert!(unresolved.iter().all(|record| matches!(
            record,
            UnresolvedCleanup {
                resource: Resource::Command(1 | 2) | Resource::Terminal(3),
                failure: Error::DeadlineExceeded,
            } | UnresolvedCleanup {
                resource: Resource::Command(9),
                failure: Error::Io,
            }
        )));
        assert_eq!(processes.unresolved(), unresolved);
        assert!(processes.commands.is_empty() && processes.terminals.is_empty());
        assert!(processes.retiring.is_empty());
        drop(processes);
        // Every leader was signalled; reap those the window missed.
        for pid in pids {
            let _ = process::waitpid(Some(pid), process::WaitOptions::empty());
        }
    }

    /// Invariants 2 and 3: shutdown retries a refused round a fraction of
    /// the window later instead of exhausting every round at once, stays
    /// bounded, and still records a cleanup whose rounds all fail.
    #[test]
    fn shutdown_spreads_failed_rounds_over_its_window() {
        let limits = Limits::default();
        let mut processes = Processes::default();
        processes
            .run(fixture("/bin/sleep", &["30"]), directory(), &limits, 1)
            .unwrap();
        let pid = processes.commands[&1].process.leader().unwrap();
        processes.commands.get_mut(&1).unwrap().process.step_errors = u8::MAX;
        let started = std::time::Instant::now();
        let unresolved = processes.shutdown();
        let elapsed = started.elapsed();
        let spacing = DROP_COLLECT / u32::from(SIGNAL_ROUNDS);
        assert!(
            elapsed >= spacing * u32::from(SIGNAL_ROUNDS - 1),
            "rounds ran back to back: {elapsed:?}"
        );
        assert!(elapsed < DROP_COLLECT * 10, "shutdown took {elapsed:?}");
        assert_eq!(
            unresolved,
            vec![UnresolvedCleanup {
                resource: Resource::Command(1),
                failure: Error::Io,
            }]
        );
        // Every round still signalled the group; reap the leader if the
        // window missed it.
        let _ = process::waitpid(Some(pid), process::WaitOptions::empty());
    }

    /// Shutdown collects a live terminal and reports nothing unresolved.
    /// On macOS the kernel refuses the group signal for a terminal's session
    /// until its killed leader is waitable; shutdown gives the leader that
    /// time and accepts the refusal only for a group that holds nothing
    /// else. Rounds run back to back failed here on most attempts.
    #[test]
    fn shutdown_collects_a_live_terminal_without_unresolved_cleanup() {
        let limits = Limits::default();
        for attempt in 0..5 {
            let mut processes = Processes::default();
            let open = TerminalOpen {
                process: fixture("/bin/sh", &["-c", "exec /bin/sleep 600"]),
                rows: 24,
                cols: 80,
            };
            let id = processes
                .open_terminal(open, directory(), &limits, 2)
                .unwrap()
                .session;
            std::thread::sleep(Duration::from_millis(20));
            let pid = processes.terminals[&id].process.leader().unwrap();
            assert_eq!(processes.shutdown(), Vec::new(), "attempt {attempt}");
            assert_eq!(
                process::test_kill_process(pid),
                Err(rustix::io::Errno::SRCH),
                "attempt {attempt}: the leader was collected"
            );
        }
    }

    #[test]
    fn shutdown_signals_terminal_before_closing_its_pty() {
        let mut processes = Processes::default();
        let open = TerminalOpen {
            process: fixture("/bin/sleep", &["30"]),
            rows: 24,
            cols: 80,
        };
        let id = processes
            .open_terminal(open, directory(), &Limits::default(), 1)
            .unwrap()
            .session;
        let terminal = processes.terminals.get_mut(&id).unwrap();
        let raw_master = terminal.master.as_raw_fd();
        let slave_name = pty::ptsname(&terminal.master, Vec::new()).unwrap();
        let (observed, observation) = std::sync::mpsc::channel();
        let process = &mut terminal.process;
        process.on_signal = Some(Box::new(move || {
            // SAFETY: fcntl accepts a possibly closed raw fd. A successful
            // duplication gives this callback its own descriptor for the
            // query, and comparing the slave name detects fd reuse.
            let master_open = unsafe {
                let duplicate = libc::fcntl(raw_master, libc::F_DUPFD_CLOEXEC, 0);
                duplicate >= 0
                    && pty::ptsname(OwnedFd::from_raw_fd(duplicate), Vec::new())
                        .is_ok_and(|name| name == slave_name)
            };
            observed.send(master_open).unwrap();
        }));
        let pid = process.leader().unwrap();
        // Keep the exit status available for this test to collect.
        process.hold = true;

        let unresolved = processes.shutdown();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let status = loop {
            if let Some((_, status)) =
                process::waitpid(Some(pid), process::WaitOptions::NOHANG).unwrap()
            {
                break status;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "terminal leader did not exit after shutdown"
            );
            std::thread::sleep(Duration::from_millis(5));
        };
        assert!(
            observation.try_recv().unwrap(),
            "PTY master closed before signalling"
        );
        assert_eq!(status.terminating_signal(), Some(libc::SIGKILL));
        assert_eq!(
            unresolved,
            vec![UnresolvedCleanup {
                resource: Resource::Terminal(id),
                failure: Error::DeadlineExceeded,
            }]
        );
    }

    /// The executable's `SIGCHLD` disposition leaves children waitable.
    /// Changing it here would let the kernel reap other tests' children, so
    /// the check runs in a forked child that calls only async-signal-safe
    /// functions and reports through its exit status.
    #[test]
    fn sigchld_disposition_is_checked_and_established() {
        // SAFETY: the child below calls only sigaction, fork, waitpid and
        // _exit, and allocates nothing on these paths.
        let child = unsafe { libc::fork() };
        assert!(child >= 0);
        if child == 0 {
            let mut failures = 0;
            // SAFETY: zeroed sigaction values are valid; pointers are valid.
            unsafe {
                let mut ignore: libc::sigaction = std::mem::zeroed();
                ignore.sa_sigaction = libc::SIG_IGN;
                libc::sigaction(libc::SIGCHLD, &ignore, std::ptr::null_mut());
                if !matches!(sigchld_leaves_children_waitable(), Ok(false)) {
                    failures |= 1;
                }
                // With SIGCHLD ignored, the kernel reaps an exited child.
                let grandchild = libc::fork();
                if grandchild == 0 {
                    libc::_exit(0);
                }
                let mut status = 0;
                if libc::waitpid(grandchild, &mut status, 0) != -1 {
                    failures |= 2;
                }
                let mut no_wait: libc::sigaction = std::mem::zeroed();
                no_wait.sa_sigaction = libc::SIG_DFL;
                no_wait.sa_flags = libc::SA_NOCLDWAIT;
                libc::sigaction(libc::SIGCHLD, &no_wait, std::ptr::null_mut());
                if !matches!(sigchld_leaves_children_waitable(), Ok(false)) {
                    failures |= 4;
                }
                if establish_child_reaping().is_err()
                    || !matches!(sigchld_leaves_children_waitable(), Ok(true))
                {
                    failures |= 8;
                }
                let grandchild = libc::fork();
                if grandchild == 0 {
                    libc::_exit(0);
                }
                if libc::waitpid(grandchild, &mut status, 0) != grandchild {
                    failures |= 16;
                }
                libc::_exit(failures);
            }
        }
        let mut status = 0;
        // SAFETY: waits for the child forked above.
        assert_eq!(unsafe { libc::waitpid(child, &mut status, 0) }, child);
        assert!(libc::WIFEXITED(status));
        assert_eq!(libc::WEXITSTATUS(status), 0, "failed checks");
    }

    #[test]
    fn terminal_cleanup_during_unwind_with_no_session() {
        let (master, _slave) = pty(window(24, 80).unwrap()).unwrap();
        let running = spawn("/bin/cat", &["/dev/zero"]);
        let pid = running.leader().unwrap();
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
        let mut running = spawn("/bin/sh", &["-c", "/bin/sleep 30 & /bin/sleep 30; wait"]);
        let group = running.leader().unwrap();
        std::thread::sleep(Duration::from_millis(200));
        running.stop_error = Some(Error::PermissionDenied);
        assert_eq!(
            running.finish(ProcessState::Cancelled),
            Err(Error::PermissionDenied)
        );
        assert_eq!(running.state, ProcessState::Failed);
        assert_eq!(running.failure, Some(Error::PermissionDenied));
        settle_by_ticks(&mut running);
        assert!(!running.handed_over, "the second round succeeded");
        assert_eq!(running.signal, Some(libc::SIGKILL));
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
        let group = terminal.process.leader().unwrap();
        // The first step fails on every round but the last.
        terminal.process.step_errors = SIGNAL_ROUNDS - 1;
        assert_eq!(
            terminal.process.finish(ProcessState::Cancelled),
            Err(Error::Io)
        );
        assert_eq!(terminal.process.state, ProcessState::Failed);
        assert_eq!(terminal.process.failure, Some(Error::Io));
        // The leader stays unreaped while rounds remain, so its group ID
        // cannot be recycled, and is collected once a round succeeds.
        assert!(!terminal.process.reaped);
        tick_until(&mut processes, |processes| {
            processes.terminals.get(&id).unwrap().process.settled()
        });
        let terminal = processes.terminals.get(&id).unwrap();
        assert_eq!(terminal.process.step_errors, 0);
        assert!(!terminal.process.handed_over);
        assert_eq!(terminal.process.signal, Some(libc::SIGKILL));
        // Every round signalled the leader's group despite the failed step.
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
        let mut processes = Processes::default();
        let spec = fixture("/bin/cat", &["/dev/zero"]);
        processes
            .run(spec.clone(), directory(), &limits, 1)
            .unwrap();
        processes.fail_command_cleanup(1);
        assert_eq!(
            processes.cancel(CommandId { command: 1 }),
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
        processes.run(spec, directory(), &limits, 2).unwrap();
        processes.cancel(CommandId { command: 2 }).unwrap();
    }

    /// Invariant 3: when every signal round fails, the cleanup is handed to
    /// the supervisor and recorded, whether the terminal was closed or
    /// expired while detached. It is never dropped with the terminal.
    #[test]
    fn exhausted_cleanup_is_recorded_for_closed_and_expired_terminals() {
        let limits = Limits::default();
        for expire in [false, true] {
            let mut processes = Processes::default();
            let open = TerminalOpen {
                process: fixture("/bin/sleep", &["30"]),
                rows: 24,
                cols: 80,
            };
            let id = processes
                .open_terminal(open, directory(), &limits, 1)
                .unwrap()
                .session;
            let terminal = processes.terminals.get_mut(&id).unwrap();
            terminal.process.step_errors = u8::MAX;
            if expire {
                terminal.detach_deadline = Some(Instant::now());
                processes.tick(Instant::now(), &limits).unwrap();
            } else {
                assert_eq!(
                    processes.close_terminal(TerminalId { session: id }),
                    Err(Error::Io)
                );
            }
            assert!(processes.terminals.is_empty());
            assert_eq!(processes.retiring.len(), 1, "cleanup is still tracked");
            tick_until(&mut processes, |processes| processes.retiring.is_empty());
            assert_eq!(
                processes.unresolved(),
                vec![UnresolvedCleanup {
                    resource: Resource::Terminal(id),
                    failure: Error::Io,
                }]
            );
            // The API reports the recorded failure for the gone terminal.
            assert_eq!(
                processes
                    .read_terminal(
                        TerminalRead {
                            session: id,
                            cursor: 0
                        },
                        true,
                        64
                    )
                    .err(),
                Some(Error::Io)
            );
        }
    }

    /// Invariants 2 and 3: a signalled leader that does not exit is never
    /// waited for. Ticks keep collecting it without blocking until the
    /// window ends, then the cleanup is handed over with `deadline_exceeded`
    /// and the API reports it. A late exit is still collected, without any
    /// further signal.
    #[test]
    fn uncollected_leader_is_handed_over_after_the_window() {
        let limits = Limits::default();
        let mut processes = Processes::default();
        processes
            .run(fixture("/bin/sleep", &["30"]), directory(), &limits, 1)
            .unwrap();
        processes.commands.get_mut(&1).unwrap().process.hold = true;
        let started = std::time::Instant::now();
        processes.cancel(CommandId { command: 1 }).unwrap();
        processes.tick(Instant::now(), &limits).unwrap();
        assert!(started.elapsed() < Duration::from_secs(1), "cancel blocked");
        assert!(processes.unresolved().is_empty());
        processes
            .tick(Instant::now() + COLLECT_WINDOW, &limits)
            .unwrap();
        let status = processes
            .inspect(
                Inspect {
                    command: 1,
                    stdout: 0,
                    stderr: 0,
                },
                &limits,
            )
            .unwrap();
        assert_eq!(status.state, ProcessState::Failed);
        assert_eq!(status.failure, Some(Error::DeadlineExceeded));
        assert_eq!(
            processes.unresolved(),
            vec![UnresolvedCleanup {
                resource: Resource::Command(1),
                failure: Error::DeadlineExceeded,
            }]
        );
        let job = &mut processes.commands.get_mut(&1).unwrap().process;
        assert!(job.leader().is_some(), "still unreaped");
        job.hold = false;
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while !job.reaped {
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
            job.tick(Instant::now()).unwrap();
        }
        assert_eq!(job.signal, Some(libc::SIGKILL));
    }

    /// Invariant 2: `Drop` returns promptly with a leader that never exits.
    #[test]
    fn drop_is_bounded_with_a_leader_that_does_not_exit() {
        let mut running = spawn("/bin/sleep", &["30"]);
        running.hold = true;
        let pid = running.leader().unwrap();
        let started = std::time::Instant::now();
        drop(running);
        let elapsed = started.elapsed();
        assert!(elapsed >= DROP_COLLECT, "polled for {elapsed:?}");
        assert!(elapsed < DROP_COLLECT * 10, "drop took {elapsed:?}");
        // The fixture leader was signalled; reap it here so it leaves no zombie.
        process::waitpid(Some(pid), process::WaitOptions::empty()).unwrap();

        let mut processes = Processes::default();
        let limits = Limits::default();
        for id in 1..=4 {
            processes
                .run(fixture("/bin/sleep", &["30"]), directory(), &limits, id)
                .unwrap();
            processes.commands.get_mut(&id).unwrap().process.hold = true;
        }
        let pids: Vec<_> = processes
            .commands
            .values()
            .map(|job| job.process.leader().unwrap())
            .collect();
        let started = std::time::Instant::now();
        drop(processes);
        assert!(started.elapsed() < DROP_COLLECT * 10, "one shared window");
        for pid in pids {
            process::waitpid(Some(pid), process::WaitOptions::empty()).unwrap();
        }
    }

    /// Invariants 1 and 2, as a lint: the production code signals no group
    /// ID it did not derive from its own unreaped leader, reads no foreground
    /// group, and has no blocking wait.
    #[test]
    fn no_raw_group_signal_or_blocking_wait_remains() {
        let source = include_str!("processes.rs");
        let production = &source[..source.find("#[cfg(test)]\nmod tests").unwrap()];
        let code: String = production
            .lines()
            .filter(|line| !line.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n");
        for forbidden in [
            "tcgetpgrp",
            "foreground_group",
            "killpg",
            "libc::kill(",
            "kill_process(",
            ".wait()",
            "waitpid(",
        ] {
            assert!(!code.contains(forbidden), "found {forbidden}");
        }
        assert_eq!(code.matches("kill_process_group(").count(), 1);
        assert_eq!(code.matches("signal_leader_group(").count(), 2);
        assert!(code.contains("let group = signal_leader_group(pid);"));
        assert!(code.contains("match self.injected_group_refusal(group)"));
        // Every probe of the leader goes through `exited`, whose errors
        // each caller hands to `lose`.
        assert_eq!(code.matches("child_exited(").count(), 2);
        assert_eq!(code.matches("self.exited(").count(), 4);
        assert!(code.contains("let Some(pid) = self.leader() else"));
    }
}
