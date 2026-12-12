//! Stop-and-wait framing for the private bulk data connection.
//!
//! The caller owns TLS authentication, lease checks and stream identity.
//! A data connection is separate from the control connection and its pool.

use super::{Refusal, Result};
use canaveral_capability::CHUNK_BYTES;
use std::sync::Arc;
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    sync::{OwnedSemaphorePermit, Semaphore},
    time::{timeout_at, Instant},
};

/// ALPN for the data connection. The control protocol retains its own ALPN.
pub const ALPN: &[u8] = b"canaveral-capability-data/1";
pub(super) const REUSE_ALPN: &[u8] = b"canaveral-capability-data/2";
pub const MAX_NODE_STREAMS: usize = 32;

/// One chunk of credit per data stream. The operator can reduce these
/// bounds without requiring a protocol version change.
#[derive(Clone, Copy, Debug)]
pub struct DataLimits {
    pub streams: usize,
    pub chunk_bytes: usize,
}

impl Default for DataLimits {
    fn default() -> Self {
        Self {
            streams: MAX_NODE_STREAMS,
            chunk_bytes: CHUNK_BYTES,
        }
    }
}

/// A pool shared by the data connections on this node. Control connections
/// do not use this pool.
pub struct DataAdmission {
    slots: Arc<Semaphore>,
    stream_limit: usize,
    chunk_bytes: u32,
}

impl Default for DataAdmission {
    fn default() -> Self {
        Self {
            slots: Arc::new(Semaphore::new(MAX_NODE_STREAMS)),
            stream_limit: MAX_NODE_STREAMS,
            chunk_bytes: CHUNK_BYTES as u32,
        }
    }
}

impl DataAdmission {
    pub(super) fn stream_limit(&self) -> usize {
        self.stream_limit
    }
    pub fn new(limits: DataLimits) -> Result<Self> {
        if !(1..=MAX_NODE_STREAMS).contains(&limits.streams) {
            return Err(Refusal::NodeLimit);
        }
        if !(1..=CHUNK_BYTES).contains(&limits.chunk_bytes) {
            return Err(Refusal::Protocol);
        }
        Ok(Self {
            slots: Arc::new(Semaphore::new(limits.streams)),
            stream_limit: limits.streams,
            chunk_bytes: limits.chunk_bytes as u32,
        })
    }

    /// Refuse immediately when all data slots are occupied.
    pub(super) fn available(&self) -> bool {
        self.slots.available_permits() != 0
    }

    pub fn open<S>(&self, stream: S) -> Result<DataLane<S>> {
        let permit = self
            .slots
            .clone()
            .try_acquire_owned()
            .map_err(|_| Refusal::NodeLimit)?;
        Ok(DataLane {
            stream: Some(stream),
            chunk_bytes: self.chunk_bytes,
            _permit: permit,
        })
    }
}

/// An ordered data stream. Each receiving call writes one grant and reads
/// one chunk. The owner only issues another grant after accepting the chunk.
/// Dropping a pending I/O call closes the underlying stream so a partial
/// frame cannot be interpreted as the next grant or chunk.
pub struct DataLane<S> {
    stream: Option<S>,
    chunk_bytes: u32,
    _permit: OwnedSemaphorePermit,
}

struct Window {
    offset: u64,
    bytes: u32,
}

impl Window {
    fn check(&self, maximum: u32) -> Result<()> {
        if self.bytes == 0
            || self.bytes > maximum
            || self.offset.checked_add(u64::from(self.bytes)).is_none()
        {
            return Err(Refusal::Protocol);
        }
        Ok(())
    }

    async fn read(stream: &mut (impl AsyncRead + Unpin)) -> std::io::Result<Self> {
        Ok(Self {
            offset: stream.read_u64().await?,
            bytes: stream.read_u32().await?,
        })
    }

    async fn write(&self, stream: &mut (impl AsyncWrite + Unpin)) -> std::io::Result<()> {
        let mut bytes = [0; 12];
        bytes[..8].copy_from_slice(&self.offset.to_be_bytes());
        bytes[8..].copy_from_slice(&self.bytes.to_be_bytes());
        stream.write_all(&bytes).await
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> DataLane<S> {
    pub(super) fn chunk_bytes(&self) -> u32 {
        self.chunk_bytes
    }

    pub(super) fn transport(&mut self) -> Result<&mut S> {
        self.stream.as_mut().ok_or(Refusal::Protocol)
    }

    pub(super) async fn write_control(&mut self, frame: &impl serde::Serialize) -> Result<()> {
        let mut stream = self.stream.take().ok_or(Refusal::Protocol)?;
        super::write_frame(&mut stream, frame).await?;
        self.stream = Some(stream);
        Ok(())
    }

    /// Grant up to one chunk at the application's confirmed offset.
    pub async fn receive(
        &mut self,
        offset: u64,
        credit: u32,
        deadline: Instant,
    ) -> Result<Vec<u8>> {
        let grant = Window {
            offset,
            bytes: credit,
        };
        grant.check(self.chunk_bytes)?;
        let mut stream = self.stream.take().ok_or(Refusal::Protocol)?;
        let chunk = timeout_at(deadline, async {
            grant
                .write(&mut stream)
                .await
                .map_err(|_| Refusal::Unavailable)?;
            stream.flush().await.map_err(|_| Refusal::Unavailable)?;
            let chunk = Window::read(&mut stream)
                .await
                .map_err(|_| Refusal::Unavailable)?;
            chunk.check(grant.bytes)?;
            if chunk.offset != grant.offset {
                return Err(Refusal::Protocol);
            }
            let mut data = vec![0; chunk.bytes as usize];
            stream
                .read_exact(&mut data)
                .await
                .map_err(|_| Refusal::Unavailable)?;
            Ok(data)
        })
        .await
        .map_err(|_| Refusal::Unavailable)??;
        self.stream = Some(stream);
        Ok(chunk)
    }

    /// Send only at the offset and within the bound the receiver granted.
    pub async fn send(&mut self, offset: u64, data: &[u8], deadline: Instant) -> Result<()> {
        let chunk = Window {
            offset,
            bytes: u32::try_from(data.len()).map_err(|_| Refusal::Protocol)?,
        };
        chunk.check(self.chunk_bytes)?;
        let mut stream = self.stream.take().ok_or(Refusal::Protocol)?;
        timeout_at(deadline, async {
            let grant = Window::read(&mut stream)
                .await
                .map_err(|_| Refusal::Unavailable)?;
            grant.check(self.chunk_bytes)?;
            if chunk.offset != grant.offset || chunk.bytes > grant.bytes {
                return Err(Refusal::Protocol);
            }
            chunk
                .write(&mut stream)
                .await
                .map_err(|_| Refusal::Unavailable)?;
            stream
                .write_all(data)
                .await
                .map_err(|_| Refusal::Unavailable)?;
            stream.flush().await.map_err(|_| Refusal::Unavailable)
        })
        .await
        .map_err(|_| Refusal::Unavailable)??;
        self.stream = Some(stream);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capability_host::remote::{read_frame, write_frame, Control};
    use std::time::Duration;
    use tokio::io::duplex;

    fn deadline() -> Instant {
        Instant::now() + Duration::from_secs(2)
    }

    #[tokio::test]
    async fn each_chunk_uses_fresh_credit_at_the_confirmed_offset() {
        let pool = DataAdmission::new(DataLimits {
            streams: 2,
            chunk_bytes: 8,
        })
        .unwrap();
        let (a, b) = duplex(32);
        let mut receiver = pool.open(a).unwrap();
        let mut sender = pool.open(b).unwrap();
        for (offset, credit, data) in [(0, 8, &b"first"[..]), (5, 6, &b"second"[..])] {
            let (received, sent) = tokio::join!(
                receiver.receive(offset, credit, deadline()),
                sender.send(offset, data, deadline()),
            );
            assert_eq!(received.unwrap(), data);
            assert_eq!(sent, Ok(()));
        }

        let (received, sent) = tokio::join!(
            receiver.receive(11, 1, deadline()),
            sender.send(11, b"too much", deadline()),
        );
        assert_eq!(sent, Err(Refusal::Protocol));
        assert_eq!(received, Err(Refusal::Unavailable));
    }

    #[tokio::test]
    async fn malformed_header_is_refused_before_payload_read() {
        let pool = DataAdmission::new(DataLimits::default()).unwrap();
        for header in [
            Window {
                offset: 1,
                bytes: 1,
            },
            Window {
                offset: 0,
                bytes: u32::MAX,
            },
        ] {
            let (stream, mut peer) = duplex(32);
            let mut receiver = pool.open(stream).unwrap();
            let sender = async {
                let grant = Window::read(&mut peer).await.unwrap();
                assert_eq!((grant.offset, grant.bytes), (0, 8));
                header.write(&mut peer).await.unwrap();
                // Do not close the transport to wake an incorrect payload read.
                let _ = peer.read_u8().await;
            };
            let (received, ()) = tokio::join!(receiver.receive(0, 8, deadline()), sender);
            assert_eq!(received, Err(Refusal::Protocol));
        }
    }

    #[tokio::test]
    async fn stalled_data_does_not_consume_control_credit_or_slots() {
        let pool = DataAdmission::new(DataLimits {
            streams: 1,
            chunk_bytes: 8,
        })
        .unwrap();
        let (wire, mut stalled_peer) = duplex(32);
        let mut lane = pool.open(wire).unwrap();
        let mut pending = Box::pin(lane.receive(0, 8, deadline()));
        let grant = tokio::select! {
            result = &mut pending => panic!("read completed without a chunk: {result:?}"),
            grant = Window::read(&mut stalled_peer) => grant.unwrap(),
        };
        assert_eq!(grant.bytes, 8);
        assert!(matches!(pool.open(duplex(32).0), Err(Refusal::NodeLimit)));

        let (mut control, mut host) = duplex(32);
        let (sent, received) = tokio::join!(
            write_frame(&mut control, &Control::Ping(7)),
            read_frame(&mut host)
        );
        assert_eq!(sent, Ok(()));
        assert!(matches!(received, Ok(Control::Ping(7))));

        drop(pending);
        assert!(stalled_peer.read_u8().await.is_err());
        assert_eq!(lane.receive(0, 8, deadline()).await, Err(Refusal::Protocol));
        drop(lane);
        assert!(pool.open(duplex(32).0).is_ok());
    }
}
