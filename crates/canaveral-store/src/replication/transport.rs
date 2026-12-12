use super::{Peer, PeerIdentity};
use std::{
    future::Future,
    io,
    pin::Pin,
    time::{Duration, Instant},
};

pub type Task<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// A monotonic timer. Tests can use Tokio's paused clock or inject a scheduler.
pub trait Clock: Send + Sync {
    fn now(&self) -> Instant;
    fn sleep(&self, duration: Duration) -> Task<'_, ()>;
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
/// An accept can wait indefinitely for an incoming connection, but the
/// transport must bound authentication after accepting it.
pub trait Transport: Send + Sync {
    fn identity(&self) -> PeerIdentity;
    fn active_leaf_pin(&self) -> Option<Vec<u8>> {
        None
    }
    /// Refresh the authenticated issuers after a committed state change.
    /// Injected transports which authenticate peers out of band may ignore it.
    fn apply_trust(&self, _trust: &super::AppliedTrust) -> io::Result<()> {
        Ok(())
    }
    fn open<'a>(&'a self, peer: &'a Peer) -> Task<'a, io::Result<Channel>>;
    fn accept(&self) -> Task<'_, io::Result<Channel>>;
}
