#![deny(unsafe_op_in_unsafe_fn)]

//! A capability adapter for an already isolated guest. The private transport is provided by its supervisor.

// The opt-out from the mount check exists for tests only.
#[cfg(all(feature = "unverified-workspace", not(debug_assertions)))]
compile_error!(
    "the unverified-workspace feature is for test builds only and needs debug assertions"
);

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod files;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod lifetime;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod processes;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod unix;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub use processes::{
    establish_child_reaping, sigchld_leaves_children_waitable, Resource, UnresolvedCleanup,
    MAX_UNRESOLVED,
};
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub use unix::Agent;
#[cfg(any(test, not(any(target_os = "linux", target_os = "macos"))))]
mod unsupported;
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub use unsupported::Agent;

#[cfg(unix)]
mod broker;
pub mod executable;
mod network;
mod server;
#[cfg(unix)]
pub mod stdio;
mod transport;
#[cfg(unix)]
pub use broker::{broker_from_fd, serve_broker};
pub use server::{
    serve, serve_with_tick, DeferredReply, ServedTarget, Shared, Transport, MAX_WRITE_BYTES, TICK,
};

/// Why an agent refused to start.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StartError {
    /// The process does not run as the configured unprivileged user and
    /// group.
    Identity,
    /// A nil target, a zero generation, or limits outside the defaults.
    Arguments,
    /// The workspace root could not be opened or examined.
    Workspace(canaveral_capability::Error),
    /// The workspace root is not the root of its own mount. File
    /// confinement rests on that precondition, so the agent serves nothing.
    WorkspaceNotMountRoot,
    /// The kernel gave no positive answer whether the workspace root is the
    /// root of its own mount (an old kernel, a filtered call, an
    /// unsupported attribute or an error). The agent infers nothing and
    /// serves nothing.
    WorkspaceMountUnverified,
}

impl std::fmt::Display for StartError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Identity => {
                f.write_str("the agent must run as the configured unprivileged user and group")
            }
            Self::Arguments => f.write_str("invalid target, generation or limits"),
            Self::Workspace(error) => write!(f, "cannot open the workspace root: {error:?}"),
            Self::WorkspaceNotMountRoot => {
                f.write_str("the workspace root is not the root of its own mount")
            }
            Self::WorkspaceMountUnverified => {
                f.write_str("the workspace root could not be verified as the root of its own mount")
            }
        }
    }
}

impl std::error::Error for StartError {}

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
