//! Arguments and results shared by target adapters.

use crate::Bytes;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

macro_rules! records {
    ($($(#[$attr:meta])* $name:ident { $($field:ident: $type:ty),* $(,)? })+) => {
        $(
            $(#[$attr])*
            #[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
            #[serde(deny_unknown_fields)]
            pub struct $name { $(pub $field: $type,)* }
        )+
    };
}

records! {
    Empty {}
    Path { path: String }
    List { path: String, cursor: Option<String>, limit: u32 }
    FileInfo { name: String, kind: FileKind, bytes: u64 }
    Read { path: String, offset: u64, limit: u32 }
    Mkdir { path: String, mode: u16 }
    Write { path: String, data: Bytes, replace: bool, mode: u16 }
    UploadBegin { path: String, manifest: crate::Manifest, replace: bool, mode: u16 }
    UploadChunk { transfer: u64, offset: u64, data: Bytes }
    TransferId { transfer: u64 }
    TransferPosition { transfer: u64, offset: u64 }
    DownloadOpen { path: String }
    DownloadRead { transfer: u64, offset: u64, limit: u32 }
    DownloadReady { transfer: u64, manifest: crate::Manifest }
    ByteRange { offset: u64, data: Bytes, eof: bool }
    Process { program: String, args: Vec<String>, env: BTreeMap<String, String>, cwd: String, stdin: Bytes, timeout_ms: u32 }
    CommandId { command: u64 }
    Inspect { command: u64, stdout: u64, stderr: u64 }
    CommandStatus { state: ProcessState, code: Option<i32>, signal: Option<i32>, failure: Option<crate::Error>, stdout: ByteRange, stderr: ByteRange }
    TerminalOpen { process: Process, rows: u16, cols: u16 }
    TerminalId { session: u64 }
    TerminalRead { session: u64, cursor: u64 }
    TerminalResize { session: u64, rows: u16, cols: u16 }
    TerminalWrite { session: u64, data: Bytes }
    TerminalOutput { earliest: u64, output: ByteRange }
    Written { bytes: u32 }
    DisplayOpen { max_width: u32, max_height: u32 }
    ViewId { view: u64 }
    DisplayFrames { view: u64, cursor: u64, control: u64 }
    DisplayFrame { sequence: u64, width: u32, height: u32, mime: String, manifest: crate::Manifest }
    Pointer { x: i32, y: i32, buttons: u32 }
    Keys { codes: Vec<String>, pressed: bool }
    Text { text: String }
    Gestures { points: Vec<GesturePoint> }
    GesturePoint { touch: u32, x: i32, y: i32, time_ms: u32 }
    AccessibilityQuery { selector: String, cursor: Option<String>, limit: u32 }
    AccessibilityTree { cursor: Option<String>, limit: u32 }
    AccessibilityAct { node: String, action: String }
    AccessibilityNode { id: String, parent: Option<String>, role: String, name: String }
    AppInstall { path: String }
    AppId { app: String }
    AppList { cursor: Option<String>, limit: u32 }
    NetworkTunnel { port: u16, stream: u64 }
    NetworkForward { port: u16, control: u64 }
    Snapshot { name: String }
    SnapshotId { snapshot: String }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileKind {
    File,
    Directory,
    Other,
    #[serde(other)]
    Unknown,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProcessState {
    Running,
    Exited,
    Cancelled,
    TimedOut,
    Failed,
    #[serde(other)]
    Unknown,
}

macro_rules! transfer_steps {
    ($name:ident { $($step:ident($record:ty) => $wire:literal),+ $(,)? }) => {
        #[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
        #[serde(tag = "step", deny_unknown_fields)]
        pub enum $name {
            $(#[serde(rename = $wire)] $step($record),)+
            #[serde(other, rename = "unknown")]
            Unknown,
        }

        impl $name {
            pub const STEPS: &[&str] = &[$($wire,)+ "unknown"];
        }
    };
}

transfer_steps! {
    Upload {
        Begin(UploadBegin) => "begin",
        Chunk(UploadChunk) => "chunk",
        Status(TransferId) => "status",
        Finish(TransferId) => "finish",
        Abort(TransferId) => "abort",
    }
}

transfer_steps! {
    Download {
        Open(DownloadOpen) => "open",
        Read(DownloadRead) => "read",
        Close(TransferId) => "close",
    }
}
