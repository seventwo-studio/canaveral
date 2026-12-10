#![deny(unsafe_op_in_unsafe_fn)]

//! A capability adapter for an already isolated guest. It opens no listener.

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod files;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod lifetime;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod processes;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod unix;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub use processes::{Resource, UnresolvedCleanup, MAX_UNRESOLVED};
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub use unix::Agent;
#[cfg(any(test, not(any(target_os = "linux", target_os = "macos"))))]
mod unsupported;
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub use unsupported::Agent;

#[cfg(unix)]
mod broker;
mod server;
#[cfg(unix)]
pub use broker::{broker_from_fd, serve_broker};
pub use server::{serve, serve_with_tick, ServedTarget, TICK};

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
        FilesMkdir,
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

/// Guest executables should call this before serving private descriptors.
#[cfg(target_os = "linux")]
pub fn protect_process() -> std::io::Result<()> {
    // SAFETY: PR_SET_DUMPABLE consumes an integer and three unused arguments.
    if unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0) } == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}
