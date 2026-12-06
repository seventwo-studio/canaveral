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

pub const VERSION: u16 = 2;
pub const LEGACY_VERSION: u16 = 1;
pub const MAX_FRAME: usize = 1024 * 1024;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(bound(deserialize = "T: Message"))]
pub struct Frame<T> {
    pub id: u64,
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

pub fn read<R: Read, T: Message>(mut input: R) -> io::Result<Frame<T>> {
    let mut length = [0; 4];
    input.read_exact(&mut length)?;
    let length = u32::from_be_bytes(length) as usize;
    if length == 0 || length > MAX_FRAME {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut body = vec![0; length];
    input.read_exact(&mut body)?;
    Ok(serde_json::from_slice(&body)?)
}

pub fn write<W: Write, T: Serialize>(mut output: W, frame: &Frame<T>) -> io::Result<()> {
    let body = serde_json::to_vec(frame)?;
    if body.len() > MAX_FRAME {
        return Err(io::ErrorKind::InvalidData.into());
    }
    output.write_all(&(body.len() as u32).to_be_bytes())?;
    output.write_all(&body)?;
    output.flush()
}
