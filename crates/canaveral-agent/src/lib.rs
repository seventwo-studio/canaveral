#![deny(unsafe_op_in_unsafe_fn)]

//! A capability adapter for an already isolated guest. It opens no listener.

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod files;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod processes;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod unix;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub use unix::Agent;
#[cfg(any(test, not(any(target_os = "linux", target_os = "macos"))))]
mod unsupported;
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub use unsupported::Agent;

mod server;
pub use server::{serve, ServedTarget};

pub const OPERATIONS: &[canaveral_capability::Operation] = &{
    use canaveral_capability::Operation::*;
    [
        FilesList,
        FilesStat,
        FilesRead,
        FilesWrite,
        FilesUpload,
        FilesDownload,
        FilesDelete,
        CommandsRun,
        CommandsInspect,
        CommandsCancel,
        TerminalOpen,
        TerminalAttach,
        TerminalResize,
        TerminalWrite,
        TerminalReconnect,
        TerminalClose,
    ]
};
