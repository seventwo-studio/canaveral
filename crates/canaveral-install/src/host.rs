use crate::{Error, Layout, Result, StateFormat};
use std::{
    path::PathBuf,
    time::{Duration, Instant},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    File,
    Directory,
    Symlink,
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Entry {
    pub kind: Kind,
    pub uid: u32,
    pub gid: u32,
    pub mode: u32,
}

pub const ROOT: (u32, u32) = (0, 0);
pub const MAX_BINARY: usize = 256 * 1024 * 1024;

pub struct Output {
    pub status: Option<i32>,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

impl Output {
    pub fn success(&self) -> bool {
        self.status == Some(0)
    }
}

/// All effects, including the operator prompt, run through this boundary.
/// Paths are absolute within the host's root. Mutators must be durable before
/// returning. A native host resolves every path from a pinned root descriptor,
/// one verified directory descriptor at a time, without following symlinks
/// (invariant I in the crate documentation).
pub trait Host {
    type Lock;

    fn preflight(&self, layout: Layout, install: bool) -> Result<()>;
    fn lock(&self, directory: &str) -> Result<Self::Lock>;
    fn entry(&self, path: &str) -> Result<Option<Entry>>;
    fn read(&self, path: &str, limit: usize) -> Result<Vec<u8>>;
    fn link_target(&self, path: &str) -> Result<PathBuf>;
    fn create_link(&self, path: &str, target: &str) -> Result<()>;
    fn atomic_write(&self, path: &str, bytes: &[u8], mode: u32) -> Result<()>;
    fn create_directory(&self, path: &str) -> Result<()>;
    fn set_directory(&self, path: &str, mode: u32, owner: (u32, u32)) -> Result<()>;
    fn remove_file(&self, path: &str) -> Result<()>;
    /// A recursive removal is one descriptor-relative walk that never follows
    /// symlinks and refuses to cross into another mount.
    fn remove_directory(&self, path: &str, recursive: bool) -> Result<()>;
    /// Copies a directory tree with the same walk as recursive removal,
    /// preserving owners and modes. Only the service account's regular files
    /// may have multiple links. The destination must not exist.
    fn copy_tree(&self, source: &str, destination: &str, service_uid: u32) -> Result<()>;
    fn children(&self, path: &str) -> Result<Vec<String>>;
    fn run(&self, program: &str, args: &[&str]) -> Result<Output>;
    fn run_with_timeout(&self, program: &str, args: &[&str], _timeout: Duration) -> Result<Output> {
        self.run(program, args)
    }
    fn run_as(
        &self,
        program: &str,
        args: &[&str],
        owner: (u32, u32),
        timeout: Duration,
    ) -> Result<Output>;
    fn plist_json(&self, bytes: &[u8]) -> Result<Vec<u8>>;
    /// `None` returns the candidate's compiled-in formats without executing
    /// anything. `Some` probes the installed binary as the service account.
    fn state_format(&self, installed: Option<(&str, (u32, u32))>) -> Option<StateFormat>;
    /// The running executable, read once from a descriptor verified to be the
    /// running image.
    fn source_image(&self) -> Result<Vec<u8>>;
    fn new_marker(&self) -> String;
    fn api_ready(&self, deadline: Instant) -> bool;
    fn pause(&self);
    fn confirm(&self, name: &str) -> Result<bool>;
    fn setup_file(&self, layout: Layout, owner: (u32, u32)) -> Result<bool>;
}

/// Every atomic write stages its bytes under this name in the target's directory.
pub(crate) const SCRATCH: &str = ".canaveral-core-write";

pub(crate) fn scratch_path(parent: &str) -> String {
    format!("{parent}/{SCRATCH}")
}

pub(crate) fn parent(path: &str) -> &str {
    path.rsplit_once('/').expect("absolute installer path").0
}

pub(crate) fn command(host: &impl Host, program: &str, args: &[&str]) -> Result<Output> {
    let output = host.run(program, args)?;
    if !output.success() {
        return Err(Error::Command(format!("{program} {}", args[0])));
    }
    Ok(output)
}

pub(crate) fn output_text(output: &Output) -> Result<&str> {
    std::str::from_utf8(&output.stdout)
        .map_err(|_| Error::Invalid("could not parse system command output"))
}

#[cfg(unix)]
pub(crate) mod native;
#[cfg(unix)]
pub use native::NativeHost;
