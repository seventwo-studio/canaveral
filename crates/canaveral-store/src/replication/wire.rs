use super::{
    invalid, refused, Peer, PeerIdentity, Replication, MAX_APPEND_BYTES, MAX_APPEND_ENTRIES,
    MAX_FRAME_BYTES, RPC_TIMEOUT, SNAPSHOT_CHUNK, SNAPSHOT_TIMEOUT,
};
use crate::{
    raft::{LogId, Types, Vote},
    snapshot::{self, Meta, Snapshot},
    SnapshotLimits, StoreMarker,
};
use canaveral_domain::{Command, Outcome};
use openraft::raft::{
    AppendEntriesRequest, SnapshotResponse, StreamAppendResult, VoteRequest, VoteResponse,
};
use serde::{Deserialize, Serialize};
use std::{io, time::Instant};
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};
use uuid::Uuid;

use crate::format::FRAME_MAGIC as MAGIC;
const HEADER_BYTES: usize = 4 + 1 + 8 + 48 * 2;
const REQUEST: u8 = 0;
const RESPONSE: u8 = 1;
const SNAPSHOT_BYTES: u8 = 2;
const KEEPALIVE: u8 = 3;

#[derive(Serialize, Deserialize)]
#[allow(clippy::large_enum_variant)]
pub(super) enum Request {
    Vote {
        request: VoteRequest<Types>,
        pre_vote: bool,
    },
    Append(AppendEntriesRequest<Types>, bool),
    Barrier,
    Progress,
    ActiveLeafPin,
    Propose(Command),
    /// The Raft voters of the responder's committed and effective
    /// configurations, asked of a voter the requester already trusts.
    Voters,
    SnapshotBegin {
        vote: Vote,
        meta: Meta,
        size: u64,
        admit_learner: bool,
    },
    #[serde(skip)]
    SnapshotChunk {
        offset: u64,
        bytes: Vec<u8>,
    },
    SnapshotFinish,
}

impl Request {
    pub fn is_snapshot(&self) -> bool {
        match self {
            Self::SnapshotBegin { .. } | Self::SnapshotChunk { .. } | Self::SnapshotFinish => true,
            Self::Vote { .. }
            | Self::Append(..)
            | Self::Barrier
            | Self::Progress
            | Self::ActiveLeafPin
            | Self::Propose(_)
            | Self::Voters => false,
        }
    }
}

#[derive(Serialize, Deserialize)]
#[allow(clippy::large_enum_variant)]
pub(super) enum Response {
    Vote(VoteResponse<Types>),
    Append(StreamAppendResult<Types>, Option<LogId>),
    Boundary(LogId),
    Progress(Option<LogId>),
    ActiveLeafPin(Option<Vec<u8>>),
    Outcome(Outcome),
    /// The responder's committed configuration's log ID and its Raft voters.
    /// Never an uncommitted proposal, which a later leader may abandon.
    Voters {
        basis: Option<LogId>,
        voters: Vec<Peer>,
    },
    Snapshot(SnapshotResponse<Types>),
    Unit,
    Refused,
    Deferred,
    MissingHistory,
    Failed,
}

pub(super) struct Envelope {
    pub id: u64,
    pub source: PeerIdentity,
    pub destination: PeerIdentity,
    kind: u8,
}

impl Envelope {
    fn new(id: u64, source: PeerIdentity, destination: PeerIdentity, kind: u8) -> Self {
        Self {
            id,
            source,
            destination,
            kind,
        }
    }

    pub fn parse(bytes: &[u8]) -> io::Result<Self> {
        if bytes.len() < HEADER_BYTES || bytes.len() > MAX_FRAME_BYTES || &bytes[..4] != MAGIC {
            return Err(invalid());
        }
        let kind = bytes[4];
        if !matches!(kind, REQUEST | RESPONSE | SNAPSHOT_BYTES | KEEPALIVE)
            || (kind == KEEPALIVE && bytes.len() != HEADER_BYTES)
        {
            return Err(invalid());
        }
        let id = number(&bytes[5..13]);
        Ok(Self::new(
            id,
            identity(&bytes[13..61]),
            identity(&bytes[61..HEADER_BYTES]),
            kind,
        ))
    }

    pub fn check(&self, source: PeerIdentity, destination: PeerIdentity) -> io::Result<()> {
        if self.source != source || self.destination != destination {
            return Err(refused());
        }
        Ok(())
    }

    pub fn is_keepalive(&self) -> bool {
        self.kind == KEEPALIVE
    }

    pub fn keepalive(local: PeerIdentity, peer: PeerIdentity) -> Vec<u8> {
        Self::new(0, local, peer, KEEPALIVE).header(0)
    }

    pub fn is_response(&self) -> bool {
        self.kind == RESPONSE
    }

    pub fn response(&self, frame: &[u8]) -> io::Result<Response> {
        decode(&frame[HEADER_BYTES..])
    }

    pub fn request(&self, frame: Vec<u8>) -> io::Result<Request> {
        let body = &frame[HEADER_BYTES..];
        if self.kind == SNAPSHOT_BYTES {
            if !(9..=SNAPSHOT_CHUNK + 8).contains(&body.len()) {
                return Err(invalid());
            }
            return Ok(Request::SnapshotChunk {
                offset: number(&body[..8]),
                bytes: body[8..].to_vec(),
            });
        }
        let request = decode(body)?;
        if let Request::Append(request, _) = &request {
            if body.len() > MAX_APPEND_BYTES || request.entries.len() > MAX_APPEND_ENTRIES {
                return Err(invalid());
            }
        }
        Ok(request)
    }

    fn header(&self, extra: usize) -> Vec<u8> {
        let mut frame = Vec::with_capacity(HEADER_BYTES + extra);
        frame.extend_from_slice(MAGIC);
        frame.push(self.kind);
        frame.extend_from_slice(&self.id.to_be_bytes());
        put_identity(&mut frame, self.source);
        put_identity(&mut frame, self.destination);
        frame
    }

    pub fn encode_request(
        id: u64,
        local: PeerIdentity,
        peer: PeerIdentity,
        value: Request,
    ) -> io::Result<Vec<u8>> {
        let (kind, body) = match value {
            Request::SnapshotChunk { offset, bytes } => {
                if bytes.is_empty() || bytes.len() > SNAPSHOT_CHUNK {
                    return Err(invalid());
                }
                let mut payload = Vec::with_capacity(8 + bytes.len());
                payload.extend_from_slice(&offset.to_be_bytes());
                payload.extend_from_slice(&bytes);
                (SNAPSHOT_BYTES, payload)
            }
            other => {
                let bound = match &other {
                    Request::Append(request, _) if request.entries.len() > MAX_APPEND_ENTRIES => {
                        return Err(invalid())
                    }
                    Request::Append(..) => MAX_APPEND_BYTES,
                    _ => MAX_FRAME_BYTES - HEADER_BYTES,
                };
                (REQUEST, encode(&other, bound)?)
            }
        };
        let mut frame = Self::new(id, local, peer, kind).header(body.len());
        frame.extend_from_slice(&body);
        Ok(frame)
    }

    pub fn encode_response(
        id: u64,
        local: PeerIdentity,
        peer: PeerIdentity,
        value: Response,
    ) -> io::Result<Vec<u8>> {
        let body = encode(&value, MAX_FRAME_BYTES - HEADER_BYTES)?;
        let mut frame = Self::new(id, local, peer, RESPONSE).header(body.len());
        frame.extend_from_slice(&body);
        Ok(frame)
    }
}

pub(super) fn is_later_snapshot_chunk(frame: &[u8]) -> bool {
    frame.get(4) == Some(&SNAPSHOT_BYTES)
        && frame
            .get(HEADER_BYTES..HEADER_BYTES + 8)
            .is_some_and(|offset| number(offset) > 0)
}

pub(super) fn is_reply_to(frame: &[u8], name: &[u8]) -> bool {
    frame.get(4) == Some(&RESPONSE)
        && frame.get(HEADER_BYTES..).is_some_and(|body| {
            body.strip_prefix(b"{\"").is_some_and(|body| {
                body.strip_prefix(name)
                    .is_some_and(|tail| tail.starts_with(b"\":"))
            })
        })
}

fn number(bytes: &[u8]) -> u64 {
    u64::from_be_bytes(bytes.try_into().expect("fixed wire layout"))
}

fn identity(bytes: &[u8]) -> PeerIdentity {
    PeerIdentity {
        installation_id: Uuid::from_bytes(bytes[..16].try_into().expect("fixed wire layout")),
        node_id: Uuid::from_bytes(bytes[16..32].try_into().expect("fixed wire layout")),
        incarnation: number(&bytes[32..40]),
        epoch: number(&bytes[40..48]),
    }
}

fn put_identity(frame: &mut Vec<u8>, identity: PeerIdentity) {
    frame.extend_from_slice(identity.installation_id.as_bytes());
    frame.extend_from_slice(identity.node_id.as_bytes());
    frame.extend_from_slice(&identity.incarnation.to_be_bytes());
    frame.extend_from_slice(&identity.epoch.to_be_bytes());
}

struct BoundedBytes {
    bytes: Vec<u8>,
    bound: usize,
}

impl io::Write for BoundedBytes {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        if data.len() > self.bound - self.bytes.len() {
            return Err(invalid());
        }
        self.bytes.extend_from_slice(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub(super) fn encode(value: &impl Serialize, bound: usize) -> io::Result<Vec<u8>> {
    let mut buffer = BoundedBytes {
        bytes: Vec::new(),
        bound,
    };
    serde_json::to_writer(&mut buffer, value).map_err(|_| invalid())?;
    Ok(buffer.bytes)
}

fn decode<T: serde::de::DeserializeOwned>(data: &[u8]) -> io::Result<T> {
    serde_json::from_slice(data).map_err(|_| invalid())
}

pub(super) struct ReceiveSnapshot {
    vote: Vote,
    meta: Meta,
    file: tokio::fs::File,
    started: Instant,
    size: u64,
    written: u64,
}

impl ReceiveSnapshot {
    pub async fn begin(
        directory: std::path::PathBuf,
        vote: Vote,
        meta: Meta,
        size: u64,
        started: Instant,
    ) -> io::Result<Self> {
        let file = tokio::task::spawn_blocking(move || {
            tempfile::Builder::new()
                .prefix(".snapshot-receive-")
                .tempfile_in(directory)
                .map(tempfile::NamedTempFile::into_file)
        })
        .await
        .map_err(io::Error::other)??;
        Ok(Self {
            vote,
            meta,
            file: tokio::fs::File::from_std(file),
            started,
            size,
            written: 0,
        })
    }

    pub async fn write(&mut self, offset: u64, bytes: &[u8], now: Instant) -> io::Result<()> {
        if now.duration_since(self.started) >= SNAPSHOT_TIMEOUT
            || offset != self.written
            || bytes.len() as u64 > self.size - self.written
        {
            return Err(invalid());
        }
        self.file.write_all(bytes).await?;
        self.written += bytes.len() as u64;
        Ok(())
    }

    pub async fn finish(
        mut self,
        marker: StoreMarker,
        limits: SnapshotLimits,
        now: Instant,
    ) -> io::Result<(Vote, Snapshot)> {
        if now.duration_since(self.started) >= SNAPSHOT_TIMEOUT || self.written != self.size {
            return Err(invalid());
        }
        self.file.flush().await?;
        let mut file = self.file.into_std().await;
        tokio::task::spawn_blocking(move || {
            use std::io::Seek;
            let (header, body) = snapshot::validate(&mut file, marker, limits)?;
            if self.meta != header.meta
                || !super::valid_members(header.meta.last_membership.nodes())
            {
                return Err(invalid());
            }
            file.rewind()?;
            Ok((
                self.vote,
                Snapshot {
                    meta: self.meta,
                    snapshot: snapshot::SnapshotFile::verified(file, header, body, limits),
                },
            ))
        })
        .await
        .map_err(io::Error::other)?
    }
}

pub(super) async fn send_snapshot(
    lane: &std::sync::Arc<Replication>,
    peer: &Peer,
    vote: Vote,
    snapshot: Snapshot,
) -> io::Result<SnapshotResponse<Types>> {
    let session = lane.sessions.connect(lane, peer).await?;
    let size = snapshot.snapshot.metadata()?.len();
    let mut input = tokio::fs::File::from_std(snapshot.snapshot.into_file());
    input.rewind().await?;
    let begin = Request::SnapshotBegin {
        vote,
        meta: snapshot.meta,
        size,
        admit_learner: lane.admits_learner(peer.identity, vote).await?,
    };
    unit(session.call(lane, begin, RPC_TIMEOUT).await?)?;
    let mut offset = 0;
    while offset < size {
        let mut bytes = vec![0; (size - offset).min(SNAPSHOT_CHUNK as u64) as usize];
        input.read_exact(&mut bytes).await?;
        let len = bytes.len() as u64;
        unit(
            session
                .call(lane, Request::SnapshotChunk { offset, bytes }, RPC_TIMEOUT)
                .await?,
        )?;
        offset += len;
    }
    match session
        .call(lane, Request::SnapshotFinish, SNAPSHOT_TIMEOUT)
        .await?
    {
        Response::Snapshot(response) => {
            #[cfg(test)]
            super::tests::pause(&lane.pause_snapshot_reply).await;
            lane.authorize(peer.identity).await?;
            Ok(response)
        }
        Response::Deferred => Err(io::ErrorKind::WouldBlock.into()),
        _ => Err(invalid()),
    }
}

fn unit(response: Response) -> io::Result<()> {
    match response {
        Response::Unit => Ok(()),
        Response::Deferred => Err(io::ErrorKind::WouldBlock.into()),
        _ => Err(invalid()),
    }
}

#[test]
fn frame_parser_refuses_predecessor_magic_with_valid_header() {
    let local = PeerIdentity {
        installation_id: Uuid::from_u128(1),
        node_id: Uuid::from_u128(2),
        incarnation: 1,
        epoch: 1,
    };
    let peer = PeerIdentity {
        node_id: Uuid::from_u128(3),
        ..local
    };
    let current = Envelope::keepalive(local, peer);
    assert_eq!(&current[..4], b"CNVV");
    assert!(Envelope::parse(&current).unwrap().is_keepalive());
    for magic in [
        b"CNV1", b"CNV2", b"CNV3", b"CNV5", b"CNVE", b"CNV4", b"CNV6", b"CNV7", b"CNV8", b"CNV9",
        b"CNVA", b"CNVB", b"CNVC", b"CNVD", b"CNVF", b"CNVG", b"CNVH", b"CNVI", b"CNVJ", b"CNVK",
        b"CNVL", b"CNVM", b"CNVN", b"CNVP", b"CNVQ", b"CNVR", b"CNVS", b"CNVT", b"CNVU",
    ] {
        let mut obsolete = current.clone();
        obsolete[..4].copy_from_slice(magic);
        assert!(Envelope::parse(&obsolete).is_err());
    }
}
