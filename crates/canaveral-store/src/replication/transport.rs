use super::{Peer, PeerIdentity};
use std::{
    future::Future,
    io,
    pin::Pin,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

pub type Task<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// A monotonic timer. Tests can use Tokio's paused clock or inject a scheduler.
pub trait Clock: Send + Sync {
    fn now(&self) -> Instant;
    fn sleep(&self, duration: Duration) -> Task<'_, ()>;

    /// Wall-clock seconds since the Unix epoch. Only the leader reads it,
    /// to bound the time of a forwarded command before proposing it; apply
    /// never does.
    fn unix_seconds(&self) -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_secs())
    }
}

#[derive(Default)]
pub struct TokioClock;

impl Clock for TokioClock {
    fn now(&self) -> Instant {
        tokio::time::Instant::now().into_std()
    }

    fn sleep(&self, duration: Duration) -> Task<'_, ()> {
        Box::pin(tokio::time::sleep(duration))
    }
}

/// Timeout using the lane's clock. Cancellation of a partial frame requires
/// discarding the channel. The session owns that decision.
pub(super) async fn deadline<T>(
    clock: &dyn Clock,
    duration: Duration,
    operation: impl Future<Output = io::Result<T>>,
) -> io::Result<T> {
    tokio::select! {
        biased;
        result = operation => result,
        _ = clock.sleep(duration) => Err(io::ErrorKind::TimedOut.into()),
    }
}

pub trait SendFrames: Send {
    fn send(&mut self, frame: Vec<u8>) -> Task<'_, io::Result<()>>;
}

pub trait ReceiveFrames: Send {
    fn receive(&mut self) -> Task<'_, io::Result<Vec<u8>>>;

    /// An idle reader must wait for the first byte before timing a frame.
    fn receive_frame<'a>(
        &'a mut self,
        _clock: &'a dyn Clock,
        _timeout: Duration,
    ) -> Task<'a, io::Result<Vec<u8>>> {
        self.receive()
    }
}

/// Both halves belong to one ordered, authenticated channel. Implementations
/// enforce `MAX_FRAME_BYTES` before allocating or transmitting a frame.
pub struct Channel {
    pub peer: PeerIdentity,
    pub send: Box<dyn SendFrames>,
    pub receive: Box<dyn ReceiveFrames>,
}

/// Channel peers must be verified by the transport before either method
/// returns. The lane independently checks the active Raft membership.
pub trait Transport: Send + Sync {
    fn identity(&self) -> PeerIdentity;
    fn open<'a>(&'a self, peer: &'a Peer) -> Task<'a, io::Result<Channel>>;
    fn accept(&self) -> Task<'_, io::Result<Channel>>;
}
