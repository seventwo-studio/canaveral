#![cfg(any(target_os = "linux", target_os = "macos"))]

mod cache;
mod disk;
mod journal;
mod origin;
#[cfg(test)]
mod tests;

pub use cache::{Cache, Pin};
#[cfg(any(test, feature = "testing"))]
pub use origin::fixtures;
pub use origin::{Cancellation, Origin, OriginStream};

use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::num::NonZeroU64;
use std::time::Duration;
use uuid::Uuid;

pub type OperationId = NonZeroU64;

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
pub struct Digest(pub [u8; 32]);

impl Digest {
    pub fn of(bytes: &[u8]) -> Self {
        Self(Sha256::digest(bytes).into())
    }
}

impl std::fmt::Display for Digest {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        for byte in self.0 {
            write!(out, "{byte:02x}")?;
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum MediaKind {
    RawDisk,
    Kernel,
    Firmware,
    InstallMedia,
    Opaque,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Revision {
    pub digest: Digest,
    pub size: u64,
    pub media: MediaKind,
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ImageId {
    pub project: Uuid,
    pub digest: Digest,
}

impl ImageId {
    pub fn new(project: Uuid, digest: Digest) -> Result<Self, Error> {
        if project.is_nil() {
            return Err(Error::Invalid);
        }
        Ok(Self { project, digest })
    }

    pub(crate) fn name(self) -> String {
        format!("{}-{}.blob", self.project, self.digest)
    }
}

#[derive(Clone, Debug)]
pub struct Floors {
    /// Monotonic committed-state position shared by all collectors of this root.
    pub position: NonZeroU64,
    /// Full local set of image revisions still referenced at that position.
    pub referenced: BTreeSet<ImageId>,
}

#[derive(Clone, Copy, Debug)]
pub struct Limits {
    pub fetch_bytes: u64,
    pub total_bytes: u64,
    pub entries: usize,
    pub concurrent_fetches: usize,
    pub fetch_time: Duration,
    pub pins: usize,
    pub receipts: usize,
    pub retirement_floors: usize,
    pub per_project: ProjectLimits,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            fetch_bytes: 16 << 30,
            total_bytes: 64 << 30,
            entries: 1024,
            concurrent_fetches: 4,
            fetch_time: Duration::from_secs(30 * 60),
            pins: 4096,
            receipts: 4096,
            retirement_floors: 4096,
            per_project: ProjectLimits::default(),
        }
    }
}

impl Limits {
    fn valid(self) -> bool {
        self.fetch_bytes > 0
            && self.total_bytes > 0
            && (1..=4096).contains(&self.entries)
            && (1..=32).contains(&self.concurrent_fetches)
            && (Duration::ZERO..=Duration::from_secs(24 * 3600)).contains(&self.fetch_time)
            && !self.fetch_time.is_zero()
            && (1..=16384).contains(&self.pins)
            && (1..=16384).contains(&self.receipts)
            && (1..=16384).contains(&self.retirement_floors)
            && self.per_project.total_bytes > 0
            && (1..=4096).contains(&self.per_project.entries)
            && (1..=32).contains(&self.per_project.concurrent_fetches)
            && (1..=16384).contains(&self.per_project.pins)
            && (1..=16384).contains(&self.per_project.receipts)
    }
}

#[derive(Clone, Copy, Debug)]
pub struct ProjectLimits {
    pub total_bytes: u64,
    pub entries: usize,
    pub concurrent_fetches: usize,
    pub pins: usize,
    pub receipts: usize,
}

impl Default for ProjectLimits {
    fn default() -> Self {
        Self {
            total_bytes: 32 << 30,
            entries: 512,
            concurrent_fetches: 2,
            pins: 2048,
            receipts: 2048,
        }
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ProjectUsage {
    pub bytes: u64,
    pub entries: usize,
    pub transfers: usize,
    pub pins: usize,
    pub receipts: usize,
    pub pending_receipts: usize,
    pub retired_through: Option<OperationId>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum Exposure {
    Descriptor,
    Path,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Classification {
    Verified,
    Unverified,
    Staging,
    Missing,
    Unowned,
    Quarantined,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Observation {
    /// Unowned names are deliberately not interpreted as project identities.
    pub image: Option<ImageId>,
    pub name: OsString,
    pub state: Classification,
    /// Executions holding durable pins, including for unavailable bytes.
    pub pins: BTreeSet<Uuid>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Recovery {
    /// Host-operator inventory. Never return this directly to a tenant.
    pub observations: Vec<Observation>,
    pub projects: BTreeMap<Uuid, ProjectUsage>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum Error {
    Invalid,
    PrivateRoot,
    UnsupportedFilesystem,
    Busy,
    Io,
    DiskFull,
    RecoveryRequired,
    Journal,
    JournalBehind,
    DirectoryLimit,
    OperationConflict,
    Retired,
    Quota,
    Missing,
    Unowned,
    Corrupt,
    Pinned,
    Referenced,
    StaleFloor,
    Oversize,
    Truncated,
    BadDigest,
    Origin,
    Cancelled,
    TimedOut,
}

impl From<std::io::Error> for Error {
    fn from(error: std::io::Error) -> Self {
        if matches!(error.raw_os_error(), Some(raw) if raw == rustix::io::Errno::NOSPC.raw_os_error())
        {
            return Self::DiskFull;
        }
        Self::Io
    }
}

impl From<rustix::io::Errno> for Error {
    fn from(error: rustix::io::Errno) -> Self {
        if matches!(error, rustix::io::Errno::NOSPC | rustix::io::Errno::DQUOT) {
            return Self::DiskFull;
        }
        Self::Io
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(out, "image cache: {self:?}")
    }
}

impl std::error::Error for Error {}
