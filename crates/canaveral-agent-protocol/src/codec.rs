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
    timeout(budget, async {
        let mut length = [0; 4];
        read_exact(reader, &mut length).await?;
        let length = u32::from_be_bytes(length) as usize;
        if !(1..=MAX_FRAME_BYTES).contains(&length) {
            return Err(Fault::FrameSize);
        }
        let mut data = vec![0; length];
        read_exact(reader, &mut data).await?;
        serde_json::from_slice(&data).map_err(|_| Fault::InvalidJson)
    })
    .await
    .map_err(|_| Fault::Deadline)?
}

async fn read_exact(reader: &mut (impl AsyncRead + Unpin), data: &mut [u8]) -> Result<()> {
    reader.read_exact(data).await.map_err(|error| {
        if error.kind() == io::ErrorKind::UnexpectedEof {
            Fault::Disconnected
        } else {
            Fault::Io
        }
    })?;
    Ok(())
}
