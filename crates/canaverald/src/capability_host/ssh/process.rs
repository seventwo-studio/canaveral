use super::{
    pending::{Attempt, Pending},
    transport::{deadline, Connection, Dialer},
    CapabilityResult, MAX_SSH_JOBS,
};
use canaveral_capability::{
    path_parts, ByteRange, Bytes, CommandStatus, Error, Limits, Process, ProcessState,
    TerminalOutput,
};
use canaveral_domain::ErrorCode;
use russh::{client, ChannelMsg, ChannelWriteHalf, Sig};
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{sync::Notify, time::Instant};

fn quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn command(process: &Process, limits: &Limits) -> CapabilityResult<String> {
    path_parts(&process.cwd, true).map_err(super::contract_error)?;
    if !process.program.starts_with('/')
        || process.program.contains('\0')
        || process.args.iter().any(|arg| arg.contains('\0'))
        || process.args.len() > 128
        || process.program.len() + process.args.iter().map(String::len).sum::<usize>() > 16 * 1024
        || process.timeout_ms == 0
        || process.timeout_ms > limits.timeout_ms
        || process.stdin.as_slice().len() > limits.stdin_bytes as usize
        || process.env.len() > limits.env_entries as usize
        || process
            .env
            .iter()
            .map(|(name, value)| name.len() + value.len())
            .sum::<usize>()
            > limits.env_bytes as usize
    {
        return Err(ErrorCode::InvalidRequest);
    }
    let cwd = format!("./{}", process.cwd);
    let mut line = format!("cd {} && ", quote(&cwd));
    for (name, value) in &process.env {
        if !matches!(name.as_str(), "TERM" | "LANG" | "LC_ALL" | "LC_CTYPE") || value.contains('\0')
        {
            return Err(ErrorCode::CapabilityUnsupported);
        }
        line.push_str(&format!("{name}={} ", quote(value)));
    }
    line.push_str("exec ");
    line.push_str(&quote(&process.program));
    for arg in &process.args {
        line.push(' ');
        line.push_str(&quote(arg));
    }
    Ok(line)
}

#[derive(Default)]
struct Output {
    start: u64,
    data: VecDeque<u8>,
}

impl Output {
    fn push(&mut self, received: &[u8], cap: usize, tail: bool) -> bool {
        let room = cap.saturating_sub(self.data.len());
        let lost = received.len().saturating_sub(room);
        if lost == 0 {
            self.data.extend(received);
            return true;
        }
        if !tail {
            self.data.extend(&received[..room]);
            return false;
        }
        let discard = lost.min(self.data.len());
        self.data.drain(..discard);
        self.start += lost as u64;
        self.data.extend(&received[lost - discard..]);
        true
    }

    fn read(&self, offset: u64, limit: u32, done: bool) -> CapabilityResult<ByteRange> {
        let skip = offset
            .checked_sub(self.start)
            .ok_or(ErrorCode::CursorExpired)?;
        if skip > self.data.len() as u64 {
            return Err(ErrorCode::InvalidRequest);
        }
        let skip = skip as usize;
        let bytes = self
            .data
            .iter()
            .skip(skip)
            .take(limit as usize)
            .copied()
            .collect::<Vec<_>>();
        let eof = done && skip + bytes.len() == self.data.len();
        Ok(ByteRange {
            offset,
            data: Bytes::new(bytes).map_err(super::contract_error)?,
            eof,
        })
    }
    fn discard(&mut self, offset: u64) {
        self.data.drain(..(offset - self.start) as usize);
        self.start = offset;
    }
}

struct Status {
    stdout: Output,
    stderr: Output,
    state: ProcessState,
    code: Option<i32>,
    signal: Option<i32>,
    failure: Option<Error>,
    cancelled: bool,
    exit: Option<Exit>,
}

impl Default for Status {
    fn default() -> Self {
        Self {
            stdout: Output::default(),
            stderr: Output::default(),
            state: ProcessState::Running,
            code: None,
            signal: None,
            failure: None,
            cancelled: false,
            exit: None,
        }
    }
}

impl Status {
    /// Publish the outcome the exit report proves, or unknown without one.
    fn finish(&mut self) {
        (self.state, self.code, self.signal, self.failure) = match self.exit {
            Some(Exit::Code(code)) => (ProcessState::Exited, i32::try_from(code).ok(), None, None),
            Some(Exit::Signal(_)) if self.cancelled => (ProcessState::Cancelled, None, None, None),
            // The contract reports the signal that ended the process.
            Some(Exit::Signal(Some(signal))) => (ProcessState::Exited, None, Some(signal), None),
            // A signal without a portable number cannot be reported as one.
            Some(Exit::Signal(None)) => (ProcessState::Failed, None, None, Some(Error::Io)),
            None => (ProcessState::Unknown, None, None, None),
        };
    }

    /// Whether a cancellation has the exit evidence it needs. A termination
    /// signal after the cancel request publishes `cancelled` at once and
    /// discards later output. An exit status means the command ended on its
    /// own: SSH may still deliver output after it, so the state stays running
    /// until the channel closes.
    fn finish_cancelled(&mut self) -> bool {
        match self.exit {
            None => false,
            Some(Exit::Signal(_)) if self.cancelled => {
                if self.state == ProcessState::Running {
                    self.finish();
                }
                true
            }
            Some(_) => true,
        }
    }
}

pub(super) struct Job {
    writer: Arc<ChannelWriteHalf<client::Msg>>,
    status: Arc<Mutex<Status>>,
    completion: Arc<Notify>,
    progress: Arc<Notify>,
    stop: Arc<Notify>,
    view: View,
}

impl Drop for Job {
    /// A job evicted or dropped while its channel is open still owns a
    /// transport. Its pump closes the channel and the transport.
    fn drop(&mut self) {
        self.stop.notify_one();
    }
}

struct View {
    last_progress: Instant,
    acknowledged: Option<u64>,
}

impl View {
    fn check(&self, window: Duration) -> CapabilityResult<()> {
        if self.last_progress.elapsed() >= window {
            return Err(ErrorCode::CursorExpired);
        }
        Ok(())
    }

    fn observe(&mut self, cursor: u64) {
        if self.acknowledged.is_none_or(|prior| cursor > prior) {
            self.last_progress = Instant::now();
            self.acknowledged = Some(cursor);
        }
    }
}

impl Job {
    pub async fn open(
        dialer: &Dialer,
        spec: Process,
        dimensions: Option<(u16, u16)>,
        limits: &Limits,
        pending: Option<(&Arc<Pending<MAX_SSH_JOBS>>, u64)>,
    ) -> CapabilityResult<Self> {
        let line = command(&spec, limits)?;
        let terminal = dimensions.is_some();
        if terminal && !spec.stdin.as_slice().is_empty() {
            return Err(ErrorCode::InvalidRequest);
        }
        if let Some((rows, cols)) = dimensions {
            window(rows, cols)?;
        }
        let connection = dialer.connect().await?;
        let mut channel = connection.channel().await?;
        if let Some((rows, cols)) = dimensions {
            let accepted = async {
                deadline(channel.request_pty(true, "xterm", cols.into(), rows.into(), 0, 0, &[]))
                    .await?
                    .map_err(|_| ErrorCode::CapabilityChannelLost)?;
                acknowledge(&mut channel).await
            }
            .await;
            match accepted {
                Ok(true) => {}
                result => {
                    close_channel(&channel).await?;
                    connection.close().await;
                    return Err(result.err().unwrap_or(ErrorCode::CapabilityUnsupported));
                }
            }
        }
        let attempt = match pending
            .map(|(ledger, id)| ledger.begin(&id.to_be_bytes()))
            .transpose()
        {
            Ok(attempt) => attempt,
            Err(error) => {
                close_channel(&channel).await?;
                connection.close().await;
                return Err(error);
            }
        };
        // Transport loss during exec can leave a running remote command.
        if !matches!(deadline(channel.exec(true, line)).await, Ok(Ok(()))) {
            return Err(ErrorCode::CapabilityChannelLost);
        }
        if !acknowledge(&mut channel)
            .await
            .map_err(|_| ErrorCode::CapabilityChannelLost)?
        {
            if let Some(attempt) = attempt {
                attempt.settle()?;
            }
            close_channel(&channel).await?;
            connection.close().await;
            return Err(ErrorCode::CapabilityPermissionDenied);
        }
        let (reader, writer) = channel.split();
        let writer = Arc::new(writer);
        let status = Arc::new(Mutex::new(Status::default()));
        let completion = Arc::new(Notify::new());
        let progress = Arc::new(Notify::new());
        let stop = Arc::new(Notify::new());
        let cap = if terminal {
            limits.terminal_replay_bytes
        } else {
            limits.process_output_bytes
        } as usize;
        let end = Instant::now() + Duration::from_millis(spec.timeout_ms.into());
        tokio::spawn(pump(
            connection,
            reader,
            writer.clone(),
            status.clone(),
            completion.clone(),
            progress.clone(),
            stop.clone(),
            attempt,
            cap,
            terminal,
            end,
        ));
        let job = Self {
            writer,
            status,
            completion,
            progress,
            stop,
            view: View {
                last_progress: Instant::now(),
                acknowledged: None,
            },
        };
        if !terminal {
            let input = spec.stdin.into_vec();
            if !input.is_empty() {
                job.write(input)
                    .await
                    .map_err(|_| ErrorCode::CapabilityChannelLost)?;
            }
            deadline(job.writer.eof())
                .await
                .map_err(|_| ErrorCode::CapabilityChannelLost)?
                .map_err(|_| ErrorCode::CapabilityChannelLost)?;
        }
        Ok(job)
    }

    pub fn drained(&self) -> bool {
        self.status.lock().is_ok_and(|status| {
            status.exit.is_some()
                && status.state != ProcessState::Running
                && status.stdout.data.is_empty()
                && status.stderr.data.is_empty()
        })
    }

    pub fn inspect(&self, stdout: u64, stderr: u64, limit: u32) -> CapabilityResult<CommandStatus> {
        let mut state = self.status.lock().map_err(|_| ErrorCode::Internal)?;
        let done = state.state != ProcessState::Running;
        let stdout_range = state.stdout.read(stdout, limit, done)?;
        let stderr_range = state.stderr.read(stderr, limit, done)?;
        state.stdout.discard(stdout);
        state.stderr.discard(stderr);
        self.progress.notify_one();
        Ok(CommandStatus {
            state: state.state,
            code: state.code,
            signal: state.signal,
            failure: state.failure,
            stdout: stdout_range,
            stderr: stderr_range,
        })
    }

    pub fn attach(
        &mut self,
        cursor: u64,
        limit: u32,
        reconnect: Duration,
    ) -> CapabilityResult<TerminalOutput> {
        self.view.check(reconnect)?;
        let state = self.status.lock().map_err(|_| ErrorCode::Internal)?;
        let done = state.state != ProcessState::Running;
        let earliest = state.stdout.start;
        let output = state.stdout.read(cursor, limit, done)?;
        self.view.observe(cursor);
        Ok(TerminalOutput { earliest, output })
    }

    pub async fn cancel(&self) -> CapabilityResult<()> {
        {
            let mut state = self.status.lock().map_err(|_| ErrorCode::Internal)?;
            if state.finish_cancelled() {
                return Ok(());
            }
            if state.state != ProcessState::Running {
                return Err(ErrorCode::CapabilityChannelLost);
            }
            state.cancelled = true;
        }
        self.progress.notify_one();
        deadline(self.writer.signal(Sig::KILL))
            .await
            .map_err(|_| ErrorCode::CapabilityChannelLost)?
            .map_err(|_| ErrorCode::CapabilityChannelLost)?;
        deadline(async {
            loop {
                let changed = self.completion.notified();
                {
                    let mut state = self.status.lock().map_err(|_| ErrorCode::Internal)?;
                    if state.finish_cancelled() {
                        return Ok(());
                    }
                    if state.state != ProcessState::Running {
                        return Err(ErrorCode::CapabilityChannelLost);
                    }
                }
                changed.await;
            }
        })
        .await
        .map_err(|_| ErrorCode::CapabilityChannelLost)?
    }

    pub async fn resize(&self, rows: u16, cols: u16) -> CapabilityResult<()> {
        window(rows, cols)?;
        deadline(self.writer.window_change(cols.into(), rows.into(), 0, 0))
            .await?
            .map_err(|_| ErrorCode::CapabilityIo)
    }

    pub async fn write(&self, data: Vec<u8>) -> CapabilityResult<()> {
        deadline(self.writer.data_bytes(data))
            .await?
            .map_err(|_| ErrorCode::CapabilityChannelLost)
    }

    pub async fn close(&self) -> CapabilityResult<()> {
        deadline(self.writer.close())
            .await?
            .map_err(|_| ErrorCode::CapabilityChannelLost)
    }
}

fn window(rows: u16, cols: u16) -> CapabilityResult<()> {
    if rows == 0 || cols == 0 || rows > 512 || cols > 512 {
        return Err(ErrorCode::InvalidRequest);
    }
    Ok(())
}

pub(super) async fn acknowledge(
    channel: &mut russh::Channel<client::Msg>,
) -> CapabilityResult<bool> {
    deadline(async {
        loop {
            match channel.wait().await {
                Some(ChannelMsg::Success) => return Ok(true),
                Some(ChannelMsg::Failure | ChannelMsg::OpenFailure(_)) => return Ok(false),
                Some(ChannelMsg::WindowAdjusted { .. }) => {}
                _ => return Err(ErrorCode::CapabilityIo),
            }
        }
    })
    .await?
}

pub(super) async fn close_channel(channel: &russh::Channel<client::Msg>) -> CapabilityResult<()> {
    deadline(channel.close())
        .await
        .map_err(|_| ErrorCode::CapabilityChannelLost)?
        .map_err(|_| ErrorCode::CapabilityChannelLost)
}

#[derive(Clone, Copy)]
enum Exit {
    Code(u32),
    /// The signal number, when SSH named a signal whose number POSIX fixes.
    Signal(Option<i32>),
}

/// The number of a signal OpenSSH reports by name. Only signals whose
/// numbers are the same on every POSIX guest are mapped.
fn signal_number(signal: &Sig) -> Option<i32> {
    Some(match signal {
        Sig::HUP => 1,
        Sig::INT => 2,
        Sig::QUIT => 3,
        Sig::ILL => 4,
        Sig::ABRT => 6,
        Sig::FPE => 8,
        Sig::KILL => 9,
        Sig::SEGV => 11,
        Sig::PIPE => 13,
        Sig::ALRM => 14,
        Sig::TERM => 15,
        Sig::USR1 | Sig::Custom(_) => return None,
    })
}

async fn buffer(
    mut data: &[u8],
    stderr: bool,
    cap: usize,
    terminal: bool,
    status: &Mutex<Status>,
    progress: &Notify,
) {
    loop {
        let changed = progress.notified();
        {
            let Ok(mut state) = status.lock() else { return };
            if state.state != ProcessState::Running {
                return;
            }
            let cancelled = state.cancelled;
            let output = if stderr {
                &mut state.stderr
            } else {
                &mut state.stdout
            };
            if terminal {
                output.push(data, cap, true);
                return;
            }
            let count = data.len().min(cap.saturating_sub(output.data.len()));
            output.data.extend(&data[..count]);
            data = &data[count..];
            if data.is_empty() || cancelled {
                return;
            }
        }
        changed.await;
    }
}

#[allow(clippy::too_many_arguments)]
/// How a job's channel stopped being read.
#[derive(Clone, Copy, Eq, PartialEq)]
enum Ended {
    /// The server closed the channel.
    Closed,
    /// A termination signal acknowledged a cancel; later output is discarded.
    Cancelled,
    /// The command's deadline passed.
    Expired,
    /// The job was evicted or its session dropped.
    Stopped,
}

/// Read one job's channel on the job's own transport, then close both. The
/// transport belongs to this task alone, so an unread buffer here pauses no
/// other job, and the transport closes on every exit path: a normal close,
/// cancel, deadline, eviction, or a panic that drops the task.
#[allow(clippy::too_many_arguments)]
async fn pump(
    connection: Connection,
    mut reader: russh::ChannelReadHalf,
    writer: Arc<ChannelWriteHalf<client::Msg>>,
    status: Arc<Mutex<Status>>,
    completion: Arc<Notify>,
    progress: Arc<Notify>,
    stop: Arc<Notify>,
    mut attempt: Option<Attempt<MAX_SSH_JOBS>>,
    cap: usize,
    terminal: bool,
    end: Instant,
) {
    let run = async {
        while let Some(message) = reader.wait().await {
            let exit = match message {
                ChannelMsg::Data { data } => {
                    buffer(&data, false, cap, terminal, &status, &progress).await;
                    continue;
                }
                ChannelMsg::ExtendedData { data, ext: 1 } => {
                    buffer(&data, !terminal, cap, terminal, &status, &progress).await;
                    continue;
                }
                ChannelMsg::ExitStatus { exit_status } => Exit::Code(exit_status),
                ChannelMsg::ExitSignal { signal_name, .. } => {
                    Exit::Signal(signal_number(&signal_name))
                }
                ChannelMsg::Close => break,
                _ => continue,
            };
            let Ok(mut state) = status.lock() else {
                return Ended::Stopped;
            };
            if state.exit.is_none() {
                if let Some(attempt) = attempt.take() {
                    let _ = attempt.settle();
                }
                state.exit = Some(exit);
                completion.notify_one();
                if state.cancelled && matches!(exit, Exit::Signal(_)) {
                    return Ended::Cancelled;
                }
            }
        }
        Ended::Closed
    };
    let ended = tokio::select! {
        biased;
        _ = stop.notified() => Ended::Stopped,
        ran = tokio::time::timeout_at(end, run) => ran.unwrap_or(Ended::Expired),
    };
    if let Ok(mut state) = status.lock() {
        state.finish();
    }
    drop(attempt);
    completion.notify_one();
    if ended != Ended::Closed {
        let unknown = status.lock().is_ok_and(|state| state.exit.is_none());
        if unknown && ended == Ended::Expired {
            let _ = deadline(writer.signal(Sig::KILL)).await;
        }
        let _ = deadline(writer.close()).await;
    }
    connection.close().await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn repeated_pty_cursor_does_not_extend_the_exact_attach_deadline() {
        let start = Instant::now();
        let mut view = View {
            last_progress: start,
            acknowledged: None,
        };
        view.observe(0);
        let window = Duration::from_secs(30);
        tokio::time::advance(window - Duration::from_millis(1)).await;
        assert_eq!(view.check(window), Ok(()));
        view.observe(0);
        tokio::time::advance(Duration::from_millis(1)).await;
        assert_eq!(start.elapsed(), window);
        assert_eq!(view.check(window), Err(ErrorCode::CursorExpired));
    }

    #[test]
    fn command_output_exhaustion_caps_memory_and_terminal_replay_keeps_the_tail() {
        let mut output = Output::default();
        assert!(output.push(b"abc", 4, false));
        assert!(!output.push(b"def", 4, false));
        assert_eq!(output.data.len(), 4);
        let prefix = output.read(0, 4, true).unwrap();
        assert_eq!(prefix.data.as_slice(), b"abcd");
        assert!(prefix.eof);
        let mut tail = Output::default();
        tail.push(b"abc", 4, true);
        tail.push(b"def", 4, true);
        assert!(matches!(
            tail.read(0, 4, false),
            Err(ErrorCode::CursorExpired)
        ));
        assert_eq!(tail.read(2, 4, false).unwrap().data.as_slice(), b"cdef");
    }

    #[test]
    fn a_signal_exit_reports_its_portable_number() {
        for (exit, expected) in [
            (
                Exit::Signal(Some(15)),
                (ProcessState::Exited, None, Some(15), None),
            ),
            (
                Exit::Signal(None),
                (ProcessState::Failed, None, None, Some(Error::Io)),
            ),
            (Exit::Code(3), (ProcessState::Exited, Some(3), None, None)),
        ] {
            let mut status = Status {
                exit: Some(exit),
                ..Status::default()
            };
            status.finish();
            assert_eq!(
                (status.state, status.code, status.signal, status.failure),
                expected
            );
        }
        assert_eq!(signal_number(&Sig::TERM), Some(15));
        assert_eq!(signal_number(&Sig::USR1), None);
    }

    #[tokio::test]
    async fn only_an_acknowledged_signal_cancel_discards_later_output() {
        let progress = Notify::new();
        for (exit, state, kept) in [
            (
                Exit::Signal(Some(15)),
                ProcessState::Cancelled,
                b"head".as_slice(),
            ),
            (Exit::Code(0), ProcessState::Running, b"headtail".as_slice()),
        ] {
            let status = Mutex::new(Status::default());
            buffer(b"head", false, 64, false, &status, &progress).await;
            {
                let mut status = status.lock().unwrap();
                status.cancelled = true;
                status.exit = Some(exit);
                assert!(status.finish_cancelled());
                assert_eq!(status.state, state);
            }
            buffer(b"tail", false, 64, false, &status, &progress).await;
            let status = status.lock().unwrap();
            assert_eq!(status.stdout.data.iter().copied().collect::<Vec<_>>(), kept);
        }
    }
}
