use crate::{Fault, Message, Result};
use std::io::{self, Write};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::time::timeout;

pub const MAX_FRAME_BYTES: usize = 128 * 1024;
pub const IO_TIMEOUT: Duration = Duration::from_secs(30);

struct Limited(Vec<u8>);

impl Write for Limited {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        if data.len() > MAX_FRAME_BYTES - self.0.len() {
            return Err(io::Error::other("frame exceeds size limit"));
        }
        self.0.extend_from_slice(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub fn encode(message: &Message) -> Result<Vec<u8>> {
    let mut buffer = Limited(Vec::new());
    serde_json::to_writer(&mut buffer, message).map_err(|error| {
        if error.is_io() {
            Fault::FrameSize
        } else {
            Fault::InvalidJson
        }
    })?;
    let mut frame = Vec::with_capacity(4 + buffer.0.len());
    frame.extend_from_slice(&(buffer.0.len() as u32).to_be_bytes());
    frame.extend(buffer.0);
    Ok(frame)
}

/// A failed, timed-out or externally cancelled frame ends the connection.
/// In particular, never retry a partially completed write on the same stream.
pub async fn send(
    writer: &mut (impl AsyncWrite + Unpin),
    message: &Message,
    budget: Duration,
) -> Result<()> {
    let frame = encode(message)?;
    timeout(budget, async {
        writer.write_all(&frame).await?;
        writer.flush().await
    })
    .await
    .map_err(|_| Fault::Deadline)?
    .map_err(|_| Fault::Io)
}

pub async fn receive(reader: &mut (impl AsyncRead + Unpin), budget: Duration) -> Result<Message> {
    FrameReader::default().receive(reader, budget).await
}

/// Holds partial reads across scheduling decisions in the node driver.
#[derive(Default)]
pub(crate) struct FrameReader {
    length: [u8; 4],
    header_read: usize,
    data: Vec<u8>,
    body_read: usize,
    deadline: Option<tokio::time::Instant>,
}

impl FrameReader {
    pub(crate) async fn receive(
        &mut self,
        reader: &mut (impl AsyncRead + Unpin),
        budget: Duration,
    ) -> Result<Message> {
        let deadline = *self
            .deadline
            .get_or_insert_with(|| tokio::time::Instant::now() + budget);
        tokio::time::timeout_at(deadline, self.read(reader))
            .await
            .map_err(|_| Fault::Deadline)?
    }

    async fn read(&mut self, reader: &mut (impl AsyncRead + Unpin)) -> Result<Message> {
        while self.header_read < self.length.len() {
            self.header_read += read_progress(reader, &mut self.length[self.header_read..]).await?;
        }
        if self.data.is_empty() {
            let bytes = u32::from_be_bytes(self.length) as usize;
            if !(1..=MAX_FRAME_BYTES).contains(&bytes) {
                return Err(Fault::FrameSize);
            }
            self.data.resize(bytes, 0);
        }
        while self.body_read < self.data.len() {
            self.body_read += read_progress(reader, &mut self.data[self.body_read..]).await?;
        }
        let message = serde_json::from_slice(&self.data).map_err(|_| Fault::InvalidJson)?;
        *self = Self::default();
        Ok(message)
    }
}

async fn read_progress(reader: &mut (impl AsyncRead + Unpin), buffer: &mut [u8]) -> Result<usize> {
    match reader.read(buffer).await {
        Ok(0) => Err(Fault::Disconnected),
        Ok(bytes) => Ok(bytes),
        Err(_) => Err(Fault::Io),
    }
}
