#![forbid(unsafe_code)]

//! Framing and a direction-aware state machine for the node–guest byte stream.

mod codec;
mod driver;
pub use driver::*;
mod session;
pub use codec::*;
pub use session::*;

use canaveral_capability::{
    Advertisement, Bytes, DisplayFrame, Manifest, Reply, Request, TerminalRead,
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub const VERSION: u16 = 2;

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Binding {
    pub target: Uuid,
    pub generation: u64,
    pub session: Uuid,
}

impl Binding {
    pub fn valid(&self) -> bool {
        !self.target.is_nil() && self.generation != 0 && !self.session.is_nil()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Side {
    Node,
    Agent,
    #[serde(other)]
    Unknown,
}

impl Side {
    fn peer(self) -> Self {
        match self {
            Self::Node => Self::Agent,
            Self::Agent => Self::Node,
            Self::Unknown => Self::Unknown,
        }
    }

    fn index(self) -> Result<usize> {
        match self {
            Self::Node => Ok(0),
            Self::Agent => Ok(1),
            Self::Unknown => Err(Fault::Unexpected),
        }
    }
}

enum StreamKind {
    Transfer,
    Terminal,
    Display,
    Network,
    Unknown,
}

/// Purpose-specific authority for the node-selected ID in StreamOpen.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "purpose", rename_all = "snake_case", deny_unknown_fields)]
pub enum StreamBinding {
    Transfer {
        transfer: u64,
        source: Side,
        manifest: Option<Manifest>,
    },
    Terminal {
        terminal: TerminalRead,
    },
    Tunnel {
        request: u64,
        port: u16,
    },
    ForwardControl {
        request: u64,
        port: u16,
    },
    DisplayControl {
        request: u64,
        view: u64,
        cursor: u64,
    },
    ForwardConnection {
        control: u64,
        event: u64,
    },
    DisplayFrame {
        control: u64,
        event: u64,
    },
    #[serde(other)]
    Unknown,
}

impl StreamBinding {
    fn kind(&self) -> StreamKind {
        match self {
            Self::Transfer { .. } => StreamKind::Transfer,
            Self::Terminal { .. } => StreamKind::Terminal,
            Self::Tunnel { .. } | Self::ForwardControl { .. } | Self::ForwardConnection { .. } => {
                StreamKind::Network
            }
            Self::DisplayControl { .. } | Self::DisplayFrame { .. } => StreamKind::Display,
            Self::Unknown => StreamKind::Unknown,
        }
    }

    fn source(&self) -> Side {
        match self {
            Self::Transfer { source, .. } => *source,
            Self::Tunnel { .. } | Self::ForwardConnection { .. } => Side::Node,
            _ => Side::Agent,
        }
    }

    fn duplex(&self) -> bool {
        matches!(self, Self::Tunnel { .. } | Self::ForwardConnection { .. })
    }

    fn control(&self) -> bool {
        matches!(
            self,
            Self::ForwardControl { .. } | Self::DisplayControl { .. }
        )
    }
}

/// A notification ticket on a node-selected control stream. It carries no
/// stream ID. The node accepts it by opening a fresh data stream or rejects it.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "event",
    content = "details",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum StreamEvent {
    ForwardConnection,
    DisplayFrame(DisplayFrame),
    #[serde(other)]
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Message {
    Hello {
        versions: Vec<u16>,
        contract_versions: Vec<u16>,
        binding: Binding,
    },
    Ready {
        version: u16,
        binding: Binding,
        advertisement: Advertisement,
    },
    Request {
        id: u64,
        request: Request,
    },
    Reply {
        id: u64,
        reply: Reply,
    },
    Cancel {
        id: u64,
    },
    StreamOpen {
        id: u64,
        binding: StreamBinding,
    },
    StreamReady {
        id: u64,
    },
    StreamCredit {
        id: u64,
        bytes: u32,
    },
    StreamData {
        id: u64,
        offset: u64,
        data: Bytes,
    },
    StreamEvent {
        id: u64,
        event: u64,
        notification: StreamEvent,
    },
    StreamEventReject {
        id: u64,
        event: u64,
    },
    StreamEnd {
        id: u64,
    },
    /// The agent delivered the node's bytes and shut down the TCP write half.
    StreamWriteDrained {
        id: u64,
    },
    StreamAbort {
        id: u64,
        error: canaveral_capability::Error,
    },
    StreamAborted {
        id: u64,
    },
    Ping {
        nonce: u64,
    },
    Pong {
        nonce: u64,
    },
    #[serde(other)]
    Unknown,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Fault {
    Io,
    Disconnected,
    Deadline,
    Idle,
    FrameSize,
    InvalidJson,
    Version,
    Binding,
    Unexpected,
    Limit,
    Flow,
    Integrity,
    PeerReply,
    PeerDeadline(DeadlineKind),
}

pub type Result<T> = std::result::Result<T, Fault>;

impl std::fmt::Display for Fault {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "agent channel: {self:?}")
    }
}

impl std::error::Error for Fault {}
