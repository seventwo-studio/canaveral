#![forbid(unsafe_code)]

//! Target-independent capability wire types and validation.

use serde::{Deserialize, Serialize};
use serde_json::Value;

mod bounds;
mod results;
pub use results::*;
pub mod conformance;
pub mod types;
pub use bounds::*;
pub use types::*;

/// The newest contract version this crate implements.
pub const VERSION: u16 = ContractVersion::V1.wire();

/// A contract version this crate implements. Validation is selected by the
/// negotiated version through exhaustive matches, so adding a variant forces a
/// decision at every rule that depends on the version.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub enum ContractVersion {
    V1,
}

impl ContractVersion {
    /// Every implemented version. Only these may be offered or accepted.
    pub const IMPLEMENTED: &[Self] = &[Self::V1];

    pub const fn wire(self) -> u16 {
        match self {
            Self::V1 => 1,
        }
    }

    /// `None` for a version this crate does not implement.
    pub const fn from_wire(version: u16) -> Option<Self> {
        match version {
            1 => Some(Self::V1),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Capability {
    Files,
    Terminal,
    Commands,
    Display,
    Input,
    Accessibility,
    Apps,
    Network,
    Lifecycle,
    #[serde(other)]
    Unknown,
}

macro_rules! operations {
    ($($capability:ident { $($variant:ident => $wire:literal : $args:ty),+ }),+ $(,)?) => {
        #[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
        pub enum Operation {
            $($(#[serde(rename = $wire)] $variant,)+)+
            #[serde(other)]
            Unknown,
        }

        impl Operation {
            pub const ALL: &[Self] = &[$($(Self::$variant,)+)+];

            pub fn wire_name(self) -> Option<&'static str> {
                match self {
                    $($(Self::$variant => Some($wire),)+)+
                    Self::Unknown => None,
                }
            }

            pub fn capability(self) -> Capability {
                match self {
                    $($(Self::$variant)|+ => Capability::$capability,)+
                    Self::Unknown => Capability::Unknown,
                }
            }
        }

        impl Request {
            pub fn validate_arguments(&self) -> Result<()> {
                match ContractVersion::from_wire(self.version) {
                    Some(ContractVersion::V1) => match self.operation {
                        $($(Operation::$variant => self.args::<$args>().map(drop),)+)+
                        Operation::Unknown => Err(Error::CapabilityUnsupported),
                    },
                    None => Err(Error::InvalidRequest),
                }
            }
        }
    };
}

operations! {
    Files {
        FilesList => "files.list": List, FilesStat => "files.stat": Path, FilesRead => "files.read": Read,
        FilesWrite => "files.write": Write, FilesUpload => "files.upload": Upload,
        FilesDownload => "files.download": Download, FilesDelete => "files.delete": Path, FilesMkdir => "files.mkdir": Mkdir
    },
    Terminal {
        TerminalOpen => "terminal.open": TerminalOpen, TerminalAttach => "terminal.attach": TerminalRead,
        TerminalResize => "terminal.resize": TerminalResize, TerminalWrite => "terminal.write": TerminalWrite,
        TerminalReconnect => "terminal.reconnect": TerminalRead, TerminalClose => "terminal.close": TerminalId
    },
    Commands {
        CommandsRun => "commands.run": Process, CommandsInspect => "commands.inspect": Inspect,
        CommandsCancel => "commands.cancel": CommandId
    },
    Display { DisplayOpen => "display.open": DisplayOpen, DisplayFrames => "display.frames": DisplayFrames, DisplayClose => "display.close": ViewId },
    Input { InputPointer => "input.pointer": Pointer, InputKeys => "input.keys": Keys, InputText => "input.text": Text, InputGestures => "input.gestures": Gestures },
    Accessibility { AccessibilityTree => "accessibility.tree": AccessibilityTree, AccessibilityQuery => "accessibility.query": AccessibilityQuery, AccessibilityAct => "accessibility.act": AccessibilityAct },
    Apps { AppsInstall => "apps.install": AppInstall, AppsLaunch => "apps.launch": AppId, AppsTerminate => "apps.terminate": AppId, AppsList => "apps.list": AppList },
    Network { NetworkTunnel => "network.tunnel": NetworkTunnel, NetworkForward => "network.forward": NetworkForward },
    Lifecycle {
        LifecycleStart => "lifecycle.start": Empty, LifecycleStop => "lifecycle.stop": Empty,
        LifecycleRestart => "lifecycle.restart": Empty, LifecycleSnapshot => "lifecycle.snapshot": Snapshot,
        LifecycleRestore => "lifecycle.restore": SnapshotId
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StreamRole {
    Upload,
    Download,
    TerminalOutput,
    Tunnel,
    ForwardControl,
    DisplayControl,
}

impl Operation {
    pub fn stream_role(self) -> Option<StreamRole> {
        match self {
            Self::FilesUpload => Some(StreamRole::Upload),
            Self::FilesDownload => Some(StreamRole::Download),
            Self::TerminalAttach | Self::TerminalReconnect => Some(StreamRole::TerminalOutput),
            Self::NetworkTunnel => Some(StreamRole::Tunnel),
            Self::NetworkForward => Some(StreamRole::ForwardControl),
            Self::DisplayFrames => Some(StreamRole::DisplayControl),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Error {
    CapabilityUnsupported,
    InvalidRequest,
    InvalidPath,
    NotFound,
    PermissionDenied,
    Conflict,
    LimitExceeded,
    IntegrityMismatch,
    CursorExpired,
    Cancelled,
    DeadlineExceeded,
    Io,
    #[serde(other)]
    Unknown,
}

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Advertisement {
    /// Opt-in reported on the private guest channel only.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub managed_staging: bool,
    pub version: u16,
    pub operations: Vec<Operation>,
    pub limits: Limits,
}

impl Advertisement {
    pub fn supports(&self, operation: Operation) -> bool {
        ContractVersion::from_wire(self.version).is_some()
            && operation != Operation::Unknown
            && self.operations.contains(&operation)
    }
}

/// Additional operation fields are validated independently of this envelope.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    pub version: u16,
    pub operation: Operation,
    /// Ordered mutation identity in this agent generation. Reads omit it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mutation: Option<u64>,
    pub arguments: Value,
}

impl Request {
    pub fn new(operation: Operation, mutation: Option<u64>, args: impl Serialize) -> Result<Self> {
        Ok(Self {
            version: VERSION,
            operation,
            mutation,
            arguments: serde_json::to_value(args).map_err(|_| Error::InvalidRequest)?,
        })
    }

    pub fn managed_file_work(&self) -> bool {
        matches!(
            (
                self.operation,
                self.arguments.get("step").and_then(Value::as_str)
            ),
            (Operation::FilesUpload, Some("finish")) | (Operation::FilesDownload, Some("open"))
        )
    }

    pub fn requires_mutation(&self) -> Result<bool> {
        use Operation::*;
        Ok(match self.operation {
            FilesUpload => match self.args::<Upload>()? {
                Upload::Status(_) => false,
                Upload::Unknown => return Err(Error::CapabilityUnsupported),
                _ => true,
            },
            FilesDownload => match self.args::<Download>()? {
                Download::Read(_) => false,
                Download::Unknown => return Err(Error::CapabilityUnsupported),
                _ => true,
            },
            FilesWrite | FilesDelete | FilesMkdir | CommandsRun | CommandsCancel | TerminalOpen
            | TerminalResize | TerminalWrite | TerminalClose | TerminalReconnect | DisplayOpen
            | DisplayClose | InputPointer | InputKeys | InputText | InputGestures
            | AccessibilityAct | AppsInstall | AppsLaunch | AppsTerminate => true,
            _ => false,
        })
    }

    pub fn args<T: serde::de::DeserializeOwned>(&self) -> Result<T> {
        serde_json::from_value(self.arguments.clone()).map_err(|_| Error::InvalidRequest)
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "status", content = "value", rename_all = "snake_case")]
pub enum Reply {
    Ok(Value),
    Error(Error),
    #[serde(other)]
    Unknown,
}

impl Reply {
    pub fn from_result(result: Result<impl Serialize>) -> Self {
        match result.and_then(|value| serde_json::to_value(value).map_err(|_| Error::Io)) {
            Ok(value) => Self::Ok(value),
            Err(error) => Self::Error(error),
        }
    }

    pub fn decode<T: serde::de::DeserializeOwned>(self) -> Result<T> {
        match self {
            Self::Ok(value) => serde_json::from_value(value).map_err(|_| Error::Unknown),
            Self::Error(error) => Err(error),
            Self::Unknown => Err(Error::Unknown),
        }
    }
}

/// The target adapter interface. Transport, caller authorization and routing are owned by the node.
pub trait Target {
    fn advertisement(&self) -> &Advertisement;
    fn invoke(&mut self, request: Request) -> Reply;
}
