use super::{
    transport::{deadline, Connection},
    CapabilityResult,
};
use canaveral_capability::{
    path_parts, ByteRange, Bytes, CommandStatus, Error, Limits, Process, ProcessState,
    TerminalOutput,
};
use canaveral_domain::ErrorCode;
use russh::{client, ChannelMsg, ChannelWriteHalf, Sig};
use std::{
    collections::VecDeque,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};
use tokio::{
    sync::Notify,
    task::JoinHandle,
    time::{sleep_until, Instant},
};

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
    failure: Option<Error>,
    cancelled: bool,
}

impl Default for Status {
    fn default() -> Self {
        Self {
            stdout: Output::default(),
            stderr: Output::default(),
            state: ProcessState::Running,
            code: None,
            failure: None,
            cancelled: false,
        }
    }
}

pub(super) struct Job {
    writer: Arc<ChannelWriteHalf<client::Msg>>,
    status: Arc<Mutex<Status>>,
    completion: Arc<Notify>,
    task: JoinHandle<()>,
    uncertainty: Option<Arc<AtomicUsize>>,
    last_view: Instant,
}

impl Drop for Job {
    fn drop(&mut self) {
        self.task.abort();
        if let (Some(uncertainty), Ok(status)) = (&self.uncertainty, self.status.lock()) {
            if status.state == ProcessState::Running {
                uncertainty.fetch_add(1, Ordering::SeqCst);
            }
        }
    }
}

pub(super) struct Intent(Option<Arc<AtomicUsize>>);

impl Intent {
    fn begin(uncertainty: Option<Arc<AtomicUsize>>) -> CapabilityResult<Self> {
        if let Some(counter) = &uncertainty {
            if counter.fetch_add(1, Ordering::SeqCst) != 0 {
                counter.fetch_sub(1, Ordering::SeqCst);
                return Err(ErrorCode::CapabilityUnavailable);
            }
        }
        Ok(Self(uncertainty))
    }

    fn settle(self) {
        if let Some(counter) = self.0 {
            counter.fetch_sub(1, Ordering::SeqCst);
        }
    }
}

impl Job {
    pub async fn open(
        connection: &Connection,
        spec: Process,
        dimensions: Option<(u16, u16)>,
        limits: &Limits,
        uncertainty: Option<Arc<AtomicUsize>>,
    ) -> CapabilityResult<Self> {
        let line = command(&spec, limits)?;
        let terminal = dimensions.is_some();
        if terminal && !spec.stdin.as_slice().is_empty() {
            return Err(ErrorCode::InvalidRequest);
        }
        let mut channel = connection.channel().await?;
        if let Some((rows, cols)) = dimensions {
            window(rows, cols)?;
            deadline(channel.request_pty(true, "xterm", cols.into(), rows.into(), 0, 0, &[]))
                .await?
                .map_err(|_| ErrorCode::CapabilityIo)?;
            acknowledge(&mut channel)
                .await?
                .then_some(())
                .ok_or(ErrorCode::CapabilityUnsupported)?;
        }
        let intent = Intent::begin(uncertainty.clone())?;
        // A missing SSH request reply can mean exec already ran. Retain the
        // uncertainty on this execution and let the host retire the channel.
        if !matches!(deadline(channel.exec(true, line)).await, Ok(Ok(()))) {
            return Err(ErrorCode::CapabilityChannelLost);
        }
        let accepted = acknowledge(&mut channel)
            .await
            .map_err(|_| ErrorCode::CapabilityChannelLost)?;
        intent.settle();
        if !accepted {
            return Err(ErrorCode::CapabilityPermissionDenied);
        }
        let (reader, writer) = channel.split();
        let writer = Arc::new(writer);
        let status = Arc::new(Mutex::new(Status::default()));
        let completion = Arc::new(Notify::new());
        let cap = if terminal {
            limits.terminal_replay_bytes
        } else {
            limits.process_output_bytes
        } as usize;
        let end = Instant::now() + Duration::from_millis(spec.timeout_ms.into());
        let task = tokio::spawn(pump(
            reader,
            writer.clone(),
            status.clone(),
            completion.clone(),
            uncertainty.clone(),
            cap,
            terminal,
            end,
        ));
        let job = Self {
            writer,
            status,
            completion,
            task,
            uncertainty,
            last_view: Instant::now(),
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

    pub fn finished(&self) -> bool {
        self.status
            .lock()
            .is_ok_and(|status| status.state != ProcessState::Running)
    }

    pub fn inspect(&self, stdout: u64, stderr: u64, limit: u32) -> CapabilityResult<CommandStatus> {
        let mut state = self.status.lock().map_err(|_| ErrorCode::Internal)?;
        let done = state.state != ProcessState::Running;
        let stdout_range = state.stdout.read(stdout, limit, done)?;
        let stderr_range = state.stderr.read(stderr, limit, done)?;
        state.stdout.discard(stdout);
        state.stderr.discard(stderr);
        Ok(CommandStatus {
            state: state.state,
            code: state.code,
            failure: state.failure,
            stdout: stdout_range,
            stderr: stderr_range,
        })
    }

    pub fn attach(
        &mut self,
        cursor: u64,
        limit: u32,
        reconnect: Option<Duration>,
    ) -> CapabilityResult<TerminalOutput> {
        if reconnect.is_some_and(|window| self.last_view.elapsed() > window) {
            return Err(ErrorCode::CursorExpired);
        }
        let state = self.status.lock().map_err(|_| ErrorCode::Internal)?;
        let done = state.state != ProcessState::Running;
        let earliest = state.stdout.start;
        let output = state.stdout.read(cursor, limit, done)?;
        self.last_view = Instant::now();
        Ok(TerminalOutput { earliest, output })
    }

    pub async fn cancel(&self) -> CapabilityResult<()> {
        {
            let mut state = self.status.lock().map_err(|_| ErrorCode::Internal)?;
            if state.state != ProcessState::Running {
                return Ok(());
            }
            state.cancelled = true;
        }
        deadline(self.writer.signal(Sig::KILL))
            .await?
            .map_err(|_| ErrorCode::CapabilityChannelLost)?;
        deadline(async {
            loop {
                let changed = self.completion.notified();
                if self.status.lock().map_err(|_| ErrorCode::Internal)?.state
                    != ProcessState::Running
                {
                    return Ok(());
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

enum End {
    Exited(u32),
    Signal,
    Overflow,
    Timeout,
    Lost,
}

#[allow(clippy::too_many_arguments)]
async fn pump(
    mut reader: russh::ChannelReadHalf,
    writer: Arc<ChannelWriteHalf<client::Msg>>,
    status: Arc<Mutex<Status>>,
    completion: Arc<Notify>,
    uncertainty: Option<Arc<AtomicUsize>>,
    cap: usize,
    terminal: bool,
    end: Instant,
) {
    let alarm = sleep_until(end);
    tokio::pin!(alarm);
    let mut exit = None;
    let cause = loop {
        let message = tokio::select! {
            biased;
            () = &mut alarm => break End::Timeout,
            message = reader.wait() => message,
        };
        let (data, error) = match message {
            Some(ChannelMsg::Data { data }) => (data, false),
            Some(ChannelMsg::ExtendedData { data, ext: 1 }) => (data, !terminal),
            Some(ChannelMsg::ExitStatus { exit_status }) => {
                exit = Some(End::Exited(exit_status));
                continue;
            }
            Some(ChannelMsg::ExitSignal { .. }) => {
                exit = Some(End::Signal);
                continue;
            }
            Some(ChannelMsg::Close) | None => break exit.unwrap_or(End::Lost),
            _ => continue,
        };
        let Ok(mut state) = status.lock() else { return };
        let output = if error {
            &mut state.stderr
        } else {
            &mut state.stdout
        };
        if !output.push(&data, cap, terminal) {
            break End::Overflow;
        }
    };
    if matches!(cause, End::Overflow | End::Timeout | End::Lost) {
        if let Some(counter) = uncertainty {
            counter.fetch_add(1, Ordering::SeqCst);
        }
        let _ = deadline(writer.signal(Sig::KILL)).await;
        let _ = deadline(writer.close()).await;
    }
    if let Ok(mut state) = status.lock() {
        (state.state, state.code, state.failure) = match cause {
            End::Exited(code) => (ProcessState::Exited, i32::try_from(code).ok(), None),
            End::Signal if state.cancelled => (ProcessState::Cancelled, None, None),
            End::Signal | End::Lost => (ProcessState::Failed, None, Some(Error::Io)),
            End::Overflow => (ProcessState::Failed, None, Some(Error::LimitExceeded)),
            End::Timeout => (ProcessState::TimedOut, None, Some(Error::DeadlineExceeded)),
        };
    }
    completion.notify_one();
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
