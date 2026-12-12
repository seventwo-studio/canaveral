use rustix::{
    net::{self, AddressFamily, SocketAddrUnix, SocketFlags, SocketType},
    time::{clock_gettime_dynamic, DynamicClockId},
};
use serde_json::{json, Value};
use std::{
    io::{self, BufRead, BufReader, Read, Write},
    os::unix::net::UnixStream,
    path::Path,
    thread,
    time::Duration,
};

const POLL: Duration = Duration::from_millis(5);
const MAX_FRAME: usize = 64 * 1024;

/// Time elapsed since this Linux boot, including time suspended.
/// Only compare values from the same boot.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct BootInstant(Duration);

impl BootInstant {
    pub fn now() -> Self {
        let ts = clock_gettime_dynamic(DynamicClockId::Boottime)
            .expect("CLOCK_BOOTTIME is available on Linux with pidfds");
        Self(Duration::new(ts.tv_sec as u64, ts.tv_nsec as u32))
    }

    pub(super) fn portable(self) -> crate::ContinuousInstant {
        crate::ContinuousInstant::from_elapsed(self.0)
    }

    pub(super) fn remaining(self) -> Duration {
        self.0.saturating_sub(Self::now().0)
    }

    pub fn checked_add(self, duration: Duration) -> Option<Self> {
        self.0.checked_add(duration).map(Self)
    }

    pub(crate) fn after(duration: Duration) -> Self {
        Self::now()
            .checked_add(duration)
            .expect("short local timeout")
    }

    pub(crate) fn nanos(self) -> Option<u64> {
        self.0.as_nanos().try_into().ok()
    }

    pub(crate) fn from_nanos(value: u64) -> Self {
        Self(Duration::from_nanos(value))
    }

    pub(crate) fn expired(self) -> bool {
        Self::now() >= self
    }

    pub(crate) fn sleep_slice(self) {
        thread::sleep(POLL.min(self.0.saturating_sub(Self::now().0)));
    }
}

fn timeout() -> io::Error {
    io::ErrorKind::TimedOut.into()
}

fn retry<T>(deadline: BootInstant, mut call: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    loop {
        if deadline.expired() {
            return Err(timeout());
        }
        match call() {
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => deadline.sleep_slice(),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            result => return result,
        }
    }
}

pub(crate) fn connect(path: &Path, deadline: BootInstant) -> io::Result<UnixStream> {
    let addr = SocketAddrUnix::new(path)?;
    retry(deadline, || {
        let fd = net::socket_with(
            AddressFamily::UNIX,
            SocketType::STREAM,
            SocketFlags::CLOEXEC | SocketFlags::NONBLOCK,
            None,
        )?;
        net::connect(&fd, &addr)?;
        Ok(UnixStream::from(fd))
    })
}

pub(super) fn write_all(
    stream: &mut UnixStream,
    mut data: &[u8],
    deadline: BootInstant,
) -> io::Result<()> {
    while !data.is_empty() {
        let written = retry(deadline, || stream.write(data))?;
        if written == 0 {
            return Err(io::ErrorKind::WriteZero.into());
        }
        data = &data[written..];
    }
    Ok(())
}

pub(super) fn read_exact(
    reader: &mut impl Read,
    mut buffer: &mut [u8],
    deadline: BootInstant,
) -> io::Result<()> {
    while !buffer.is_empty() {
        let read = retry(deadline, || reader.read(buffer))?;
        if read == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        buffer = &mut buffer[read..];
    }
    Ok(())
}

pub(super) fn read_line(
    reader: &mut BufReader<UnixStream>,
    deadline: BootInstant,
) -> io::Result<Vec<u8>> {
    let mut line = Vec::new();
    loop {
        let mut frame_end = false;
        let count = retry(deadline, || {
            let buffer = reader.fill_buf()?;
            if buffer.is_empty() {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            let count = match buffer.iter().position(|byte| *byte == b'\n') {
                Some(index) => {
                    frame_end = true;
                    index + 1
                }
                None => buffer.len(),
            };
            if line.len() + count > MAX_FRAME {
                return Err(io::ErrorKind::InvalidData.into());
            }
            line.extend_from_slice(&buffer[..count]);
            Ok(count)
        })?;
        reader.consume(count);
        if frame_end {
            return Ok(line);
        }
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub(super) enum Status {
    Running,
    Prelaunch,
    Halted,
    Suspended,
}

pub(super) struct Qmp {
    reader: BufReader<UnixStream>,
    request: u64,
}

impl Qmp {
    pub(super) fn open(
        path: &Path,
        expected_pid: rustix::process::Pid,
        deadline: BootInstant,
    ) -> io::Result<Self> {
        let stream = connect(path, deadline)?;
        let peer = net::sockopt::socket_peercred(&stream)?;
        if peer.pid != expected_pid || peer.uid != rustix::process::geteuid() {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let mut client = Self {
            reader: BufReader::new(stream),
            request: 0,
        };
        let greeting = client.read(deadline)?;
        if !greeting.get("QMP").is_some_and(Value::is_object) {
            return Err(io::ErrorKind::InvalidData.into());
        }
        client.command("qmp_capabilities", deadline)?;
        Ok(client)
    }

    fn read(&mut self, deadline: BootInstant) -> io::Result<Value> {
        let line = read_line(&mut self.reader, deadline)?;
        Ok(serde_json::from_slice(&line)?)
    }

    pub(super) fn command(&mut self, command: &str, deadline: BootInstant) -> io::Result<Value> {
        self.send(command, deadline)?;
        self.reply(deadline)
    }

    pub(super) fn send(&mut self, command: &str, deadline: BootInstant) -> io::Result<()> {
        self.request += 1;
        let mut message = serde_json::to_vec(&json!({"execute": command, "id": self.request}))?;
        message.push(b'\n');
        write_all(self.reader.get_mut(), &message, deadline)
    }

    pub(super) fn reply(&mut self, deadline: BootInstant) -> io::Result<Value> {
        loop {
            let response = self.read(deadline)?;
            // Async events can precede a greeting-complete command reply.
            if response.get("event").is_some() {
                continue;
            }
            if response["id"].as_u64() == Some(self.request) {
                return response
                    .get("return")
                    .cloned()
                    .ok_or_else(|| io::Error::other("QMP command failed"));
            }
            return Err(io::ErrorKind::InvalidData.into());
        }
    }

    pub(super) fn status(&mut self, deadline: BootInstant) -> io::Result<Status> {
        let reply = self.command("query-status", deadline)?;
        match (reply["running"].as_bool(), reply["status"].as_str()) {
            (Some(true), Some("running")) => Ok(Status::Running),
            (Some(false), Some("suspended")) => Ok(Status::Suspended),
            (Some(false), Some("prelaunch")) => Ok(Status::Prelaunch),
            (
                Some(false),
                Some("paused" | "shutdown" | "io-error" | "guest-panicked" | "watchdog"),
            ) => Ok(Status::Halted),
            _ => Err(io::ErrorKind::InvalidData.into()),
        }
    }
}
