//! A byte-stream adapter can run these checks without exposing its framing.

use sha2::{Digest, Sha256};
use std::future::Future;

pub trait Duplex {
    fn send(&mut self, data: &[u8]) -> impl Future<Output = ()>;
    /// Return the next nonempty data segment, or None after the peer half-closes.
    fn receive(&mut self) -> impl Future<Output = Option<Vec<u8>>>;
    fn half_close(&mut self) -> impl Future<Output = ()>;
}

pub const BYTES: usize = 1024 * 1024;
pub const BLOCK: usize = 8 * 1024;
pub const TAIL: &[u8] = b"bytes after peer half-close";

pub fn payload(seed: usize) -> Vec<u8> {
    (0..BYTES)
        .map(|offset| ((offset.wrapping_mul(31) ^ (offset >> 9) ^ seed) % 253) as u8)
        .collect()
}

pub fn digest(data: &[u8]) -> [u8; 32] {
    Sha256::digest(data).into()
}

/// The endpoint sends payload(7) and reads payload(17) concurrently. Whichever
/// side receives EOF first then sends TAIL and closes its own write direction.
pub async fn duplex(stream: &mut impl Duplex, client_closes_first: bool) {
    let outbound = payload(17);
    let mut inbound = Vec::with_capacity(BYTES);
    for (index, chunk) in outbound.chunks(BLOCK).enumerate() {
        stream.send(chunk).await;
        while inbound.len() < (index + 1) * BLOCK {
            let data = stream.receive().await.expect("peer ended before payload");
            assert!(!data.is_empty());
            inbound.extend(data);
        }
    }
    assert_eq!(digest(&inbound), digest(&payload(7)));
    if client_closes_first {
        stream.half_close().await;
        let mut tail = Vec::new();
        while let Some(data) = stream.receive().await {
            tail.extend(data);
            assert!(tail.len() <= TAIL.len());
        }
        assert_eq!(tail, TAIL);
    } else {
        assert_eq!(stream.receive().await, None);
        stream.send(TAIL).await;
        stream.half_close().await;
    }
}
