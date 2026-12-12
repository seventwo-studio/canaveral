//! Versioned framing shared by the Apple adapter and portable fixtures.

use crate::{
    ContinuousInstant, DriverError, Observation, RunRef, StopOutcome, SupervisorToken, VmSpec,
};
use serde::{
    de::{DeserializeOwned, Error as _},
    Deserialize, Deserializer, Serialize,
};
use serde_json::Value;
use std::io::{self, Read, Write};

/// Version 2 adds supervisor ownership: the `owner` frame field and the
/// configured `supervisor_verifier`. A protected run requires it.
pub const VERSION: u16 = 2;
/// Ordinary runs still accept a helper that offers only version 1.
pub const LEGACY_VERSION: u16 = 1;
pub const MAX_FRAME: usize = 1024 * 1024;
/// Largest whole frame on the attach FIFOs, the four-byte length prefix
/// included. It is `PIPE_BUF` on macOS: a write of at most this many bytes to
/// a pipe or FIFO is atomic, so a frame reaches the FIFO whole or not at all
/// and a reader can skip stale replies frame by frame.
pub const FIFO_FRAME_LIMIT: usize = 512;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(bound(deserialize = "T: Message"))]
pub struct Frame<T> {
    pub id: u64,
    /// The session the helper issued in its attach acknowledgement. Every
    /// request over the attach FIFOs carries the current one; the helper
    /// refuses any other, so an accepted attach revokes the previous channel.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<uuid::Uuid>,
    /// The supervisor token on a request for a protected run, version 2 only.
    /// The helper compares its digest with the verifier set at configuration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<SupervisorToken>,
    #[serde(deserialize_with = "decode_message")]
    pub message: T,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "kind", content = "body", rename_all = "snake_case")]
pub enum Request {
    Hello {
        versions: Vec<u16>,
    },
    Attach {
        run: RunRef,
        ticket: uuid::Uuid,
        parent_pid: u32,
    },
    Configure {
        run: RunRef,
        spec: Box<VmSpec>,
        supervised: bool,
        /// SHA-256 of the supervisor token. Present only for a protected run.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        supervisor_verifier: Option<[u8; 32]>,
    },
    Arm {
        run: RunRef,
        instant: ContinuousInstant,
        epoch: u64,
    },
    Start {
        run: RunRef,
    },
    Install {
        run: RunRef,
    },
    Pause {
        run: RunRef,
    },
    Resume {
        run: RunRef,
    },
    Stop {
        run: RunRef,
    },
    Observe {
        run: RunRef,
    },
    #[serde(other)]
    Unknown,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "kind", content = "body", rename_all = "snake_case")]
pub enum Reply {
    Hello {
        version: u16,
    },
    Ack,
    /// Acknowledges an attach and names the session later requests carry.
    Attached {
        session: uuid::Uuid,
    },
    Observed(Observation),
    Stopped {
        generation: uuid::Uuid,
        outcome: StopOutcome,
    },
    Error(DriverError),
    #[serde(other)]
    Unknown,
}

pub trait Message: DeserializeOwned + Eq {
    fn unknown() -> Self;
}

impl Message for Request {
    fn unknown() -> Self {
        Self::Unknown
    }
}

impl Message for Reply {
    fn unknown() -> Self {
        Self::Unknown
    }
}

fn decode_message<'de, D: Deserializer<'de>, T: Message>(decoder: D) -> Result<T, D::Error> {
    let mut value = Value::deserialize(decoder)?;
    match T::deserialize(value.clone()) {
        Ok(message) => Ok(message),
        Err(original) => {
            // A future tagged variant may come with a body. Accept that as
            // Unknown without loosening validation of known message bodies.
            if let Some(fields) = value.as_object_mut() {
                if fields.remove("body").is_some()
                    && T::deserialize(value).is_ok_and(|message| message == T::unknown())
                {
                    return Ok(T::unknown());
                }
            }
            Err(D::Error::custom(original))
        }
    }
}

pub fn read<R: Read, T: Message>(input: R) -> io::Result<Frame<T>> {
    read_limited(input, 4 + MAX_FRAME)
}

/// Read one frame of at most `limit` bytes, the length prefix included.
pub fn read_limited<R: Read, T: Message>(mut input: R, limit: usize) -> io::Result<Frame<T>> {
    let mut length = [0; 4];
    input.read_exact(&mut length)?;
    let length = u32::from_be_bytes(length) as usize;
    if length == 0 || length > limit.saturating_sub(4) {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut body = vec![0; length];
    input.read_exact(&mut body)?;
    Ok(serde_json::from_slice(&body)?)
}

pub fn write<W: Write, T: Serialize>(output: W, frame: &Frame<T>) -> io::Result<()> {
    write_limited(output, frame, 4 + MAX_FRAME)
}

/// Write one frame of at most `limit` bytes, the length prefix included, in a
/// single write. A larger frame is refused before anything is written.
pub fn write_limited<W: Write, T: Serialize>(
    mut output: W,
    frame: &Frame<T>,
    limit: usize,
) -> io::Result<()> {
    let body = serde_json::to_vec(frame)?;
    if body.len() > limit.saturating_sub(4) {
        return Err(io::ErrorKind::InvalidData.into());
    }
    // One write per frame: within FIFO_FRAME_LIMIT a frame then reaches a
    // pipe or FIFO whole or not at all, so an abandoned exchange cannot leave
    // half a frame behind.
    let mut bytes = Vec::with_capacity(4 + body.len());
    bytes.extend_from_slice(&(body.len() as u32).to_be_bytes());
    bytes.extend_from_slice(&body);
    output.write_all(&bytes)?;
    output.flush()
}
