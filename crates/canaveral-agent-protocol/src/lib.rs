#![forbid(unsafe_code)]

//! Framing and a direction-aware state machine for the node–guest byte stream.

mod codec;
mod driver;
pub use driver::*;
mod session;
pub use codec::*;
pub use session::*;

use canaveral_capability::{Advertisement, Bytes, Manifest, Reply, Request, TerminalRead};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub const VERSION: u16 = 1;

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

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StreamKind {
    Transfer,
    Terminal,
    Display,
    Network,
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
        source: Side,
        kind: StreamKind,
        manifest: Option<Manifest>,
        terminal: Option<TerminalRead>,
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
    StreamEnd {
        id: u64,
    },
    StreamAbort {
        id: u64,
        error: canaveral_capability::Error,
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
