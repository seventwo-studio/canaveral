use crate::disk::{
    exclusive, no_space, owned_attachment, try_exclusive, usage, Binding, FileId, FsEvent, Root,
    RootLock,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io;
use std::num::NonZeroU64;
use std::os::fd::{AsFd, BorrowedFd};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use uuid::Uuid;

const BLOCK: u64 = 4096;
const JOURNAL_MAGIC: &[u8] = b"CNVOL03\0";
const CHECKSUM_LENGTH: usize = 32;

macro_rules! id {
    ($name:ident) => {
        #[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
        #[serde(try_from = "Uuid", into = "Uuid")]
        pub struct $name(Uuid);

        impl TryFrom<Uuid> for $name {
            type Error = Error;

            fn try_from(value: Uuid) -> Result<Self, Error> {
                if value.is_nil() {
                    Err(Error::InvalidId)
                } else {
                    Ok(Self(value))
                }
            }
        }

        impl From<$name> for Uuid {
            fn from(id: $name) -> Self {
                id.0
            }
        }

        impl std::str::FromStr for $name {
            type Err = Error;

            fn from_str(value: &str) -> Result<Self, Error> {
                if value.len() != 36 {
                    return Err(Error::InvalidId);
                }
                let uuid = Uuid::parse_str(value).map_err(|_| Error::InvalidId)?;
                if uuid.hyphenated().encode_lower(&mut Uuid::encode_buffer()) != value {
                    return Err(Error::InvalidId);
                }
                Self::try_from(uuid)
            }
        }
    };
}

id!(VolumeId);
id!(CopyId);
id!(ConsumerId);
id!(ProofId);

/// Caller-assigned sequence in the private root. Zero is reserved.
pub type OperationId = NonZeroU64;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Identity {
    pub volume: VolumeId,
    pub copy: CopyId,
    pub generation: NonZeroU64,
    pub epoch: NonZeroU64,
    pub consumer: ConsumerId,
}

impl Identity {
    fn key(self) -> (VolumeId, CopyId) {
        (self.volume, self.copy)
    }

    fn prefix(self) -> String {
        format!("volume-{}-{}-", self.volume.0, self.copy.0)
    }

    pub(super) fn name(self) -> String {
        format!("{}{}", self.prefix(), self.generation)
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Request {
    pub operation: OperationId,
    pub identity: Identity,
}

/// The state of one copy after a successful outcome. The engine issues it in
/// that outcome; the caller commits it unchanged with the outcome and passes
/// it back in `Floors`. Refusals and observations issue none. The caller
/// never derives a floor from a request.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct CopyFloor {
    volume: VolumeId,
    copy: CopyId,
    generation: NonZeroU64,
    epoch: NonZeroU64,
    deleted: bool,
}

impl CopyFloor {
    fn of(entry: &Entry) -> Self {
        let current = entry.current();
        Self {
            volume: current.volume,
            copy: current.copy,
            generation: current.generation,
            epoch: current.epoch,
            deleted: entry.deleted,
        }
    }

    fn key(self) -> (VolumeId, CopyId) {
        (self.volume, self.copy)
    }

    fn rank(self) -> (NonZeroU64, bool, NonZeroU64) {
        (self.generation, self.deleted, self.epoch)
    }

    pub fn volume(self) -> VolumeId {
        self.volume
    }

    pub fn copy(self) -> CopyId {
        self.copy
    }

    pub fn generation(self) -> NonZeroU64 {
        self.generation
    }

    /// The epoch of the last attachment, or of the provision before one.
    pub fn epoch(self) -> NonZeroU64 {
        self.epoch
    }

    pub fn deleted(self) -> bool {
        self.deleted
    }
}

/// Committed cluster state for the copies placed on this root. The engine
/// cannot detect a consistent restore of the whole root from local state;
/// these floors are the authority that refuses one. The engine keeps the
/// highest floors it has been given for the life of the value.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Floors {
    copies: BTreeMap<(VolumeId, CopyId), CopyFloor>,
    deleted_volumes: BTreeSet<VolumeId>,
}

impl Floors {
    /// The cluster has never placed a copy on this root and has deleted no
    /// volume. Any other root must be opened with `committed`.
    pub const fn unplaced() -> Self {
        Self {
            copies: BTreeMap::new(),
            deleted_volumes: BTreeSet::new(),
        }
    }

    /// The floors the cluster committed from this root's outcomes, and the
    /// volumes whose deletion it committed. No copy of those may live.
    pub fn committed(
        copies: impl IntoIterator<Item = CopyFloor>,
        deleted_volumes: impl IntoIterator<Item = VolumeId>,
    ) -> Self {
        let mut floors = Self::unplaced();
        for floor in copies {
            floors.raise(floor);
        }
        floors.deleted_volumes.extend(deleted_volumes);
        floors
    }

    fn raise(&mut self, floor: CopyFloor) {
        self.copies
            .entry(floor.key())
            .and_modify(|current| {
                if floor.rank() > current.rank() {
                    *current = floor;
                }
            })
            .or_insert(floor);
    }

    fn merge(&mut self, other: &Self) {
        for floor in other.copies.values() {
            self.raise(*floor);
        }
        self.deleted_volumes
            .extend(other.deleted_volumes.iter().copied());
    }

    fn admits(&self, id: Identity) -> bool {
        !self.deleted_volumes.contains(&id.volume)
            && self.copies.get(&id.key()).is_none_or(|floor| {
                id.generation > floor.generation
                    || (id.generation == floor.generation
                        && !floor.deleted
                        && id.epoch >= floor.epoch)
            })
    }

    /// True when the journal is older than committed state.
    fn behind(&self, journal: &Journal) -> bool {
        journal
            .entries
            .iter()
            .any(|entry| self.deleted_volumes.contains(&entry.identity.volume) && !entry.deleted)
            || self.copies.iter().any(|(key, floor)| {
                let Some(entry) = journal.entries.iter().find(|e| e.identity.key() == *key) else {
                    return true;
                };
                entry.identity.generation < floor.generation
                    || (entry.identity.generation == floor.generation
                        && !entry.deleted
                        && (floor.deleted || entry.current().epoch < floor.epoch))
            })
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Limits {
    /// Includes deleted copy identities whose generation floor is retained.
    pub max_volumes: usize,
    pub max_receipts: usize,
    pub max_logical_bytes: u64,
}

impl Limits {
    fn valid(self) -> bool {
        (1..=4096).contains(&self.max_volumes)
            && (1..=32768).contains(&self.max_receipts)
            && self.max_logical_bytes <= i64::MAX as u64
            && self.size(self.max_logical_bytes)
    }

    fn size(self, size: u64) -> bool {
        size > 0 && size <= self.max_logical_bytes && size.is_multiple_of(BLOCK)
    }

    fn journal_bytes(self) -> usize {
        65536 + self.max_volumes * 1024 + self.max_receipts * 2048
    }

    fn directory_entries(self) -> usize {
        self.max_volumes + 32
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Usage {
    pub logical: u64,
    pub allocated: u64,
}

/// Local classification of one copy. The engine fences writers on this
/// host only. Two copies of one volume accepting writers on different
/// hosts is placement's responsibility; no state here rules it out.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum VolumeState {
    Ready,
    AttachedLive,
    AttachedUncertain,
    /// The data file's fencing record disagrees with the journal. Held.
    JournalBehind,
    Missing,
    Unowned,
    OwnershipMismatch,
    Deleted,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Observation {
    /// The last recorded identity. An unowned directory entry has no identity.
    pub identity: Option<Identity>,
    pub state: VolumeState,
    pub usage: Option<Usage>,
    /// Returned only for unowned entries. This is diagnostic text.
    pub unowned_name: Option<Vec<u8>>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum Refusal {
    InvalidSize,
    Shrink,
    Existing,
    Missing,
    Stale,
    NotDetached,
    Ownership,
    JournalBehind,
    Busy,
    AttachmentRequired,
    InvalidProof,
    Interrupted,
    OperationConflict,
    OperationRetired,
    Capacity,
    InvalidCompaction,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
/// Each successful change carries the floor to commit with it.
pub enum Outcome {
    Provisioned(Usage, CopyFloor),
    Attached(CopyFloor),
    Detached(CopyFloor),
    Grown(Usage, CopyFloor),
    Deleted(CopyFloor),
    Observed(Observation),
    Resolved(CopyFloor),
    Compacted,
    Refused(Refusal),
}

#[derive(Debug)]
pub enum Error {
    InvalidId,
    InvalidLimits,
    PrivateRoot,
    UnsupportedFilesystem,
    /// The root's record is older than its watermark or committed floors.
    JournalBehind,
    Busy,
    DirectoryLimit,
    ReceiptLimit,
    Journal,
    Io(io::Error),
}

impl From<io::Error> for Error {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<rustix::io::Errno> for Error {
    fn from(error: rustix::io::Errno) -> Self {
        Self::Io(error.into())
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(error) => error.fmt(out),
            other => write!(out, "{other:?}"),
        }
    }
}

impl std::error::Error for Error {}

/// The caller attests that the exact execution has stopped and cannot retain
/// or reacquire a writable handle. Only a trusted supervisor/operator may
/// supply this value. The engine records its proof ID and checks its scope.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct StopAttestation {
    pub proof: ProofId,
    pub stopped: Identity,
}

/// How the consumer reaches the disk, declared by the caller at attach.
///
/// The descriptor itself names the file: `F_GETPATH` on macOS and
/// `/proc/self/fd` on Linux let its holder reopen the file without the
/// engine's lock. A plain detach is therefore safe only when the consumer
/// cannot reopen the file, and the caller states why. Every other consumer
/// uses `Path`, whose detach needs a stop attestation for the execution.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum Exposure {
    Descriptor(Confinement),
    Path,
}

/// Why a descriptor consumer cannot reopen the volume file.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum Confinement {
    /// The consumer runs as another user. The engine keeps the root 0700
    /// and the file 0600, so that user can neither reach nor reopen it.
    OtherUser,
    /// The consumer runs as the engine's user inside a sandbox that denies
    /// every path into the root, including `/proc/self/fd` on Linux.
    Sandbox,
}

/// The fencing record kept on the data file itself.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(super) struct MarkerState {
    identity: Identity,
    last_holder: Option<Identity>,
    attached: Option<Exposure>,
}

/// Owns the advisory lock on the disk's open file description.
#[derive(Debug)]
pub struct Attachment {
    identity: Identity,
    root: FileId,
    path: Option<PathBuf>,
    file: Option<File>,
}

impl Attachment {
    pub fn identity(&self) -> Identity {
        self.identity
    }

    /// Keep a duplicate of this open file description in the writing process.
    /// The regular-file descriptor carries `O_NONBLOCK`.
    pub fn disk(&self) -> Option<BorrowedFd<'_>> {
        self.file.as_ref().map(AsFd::as_fd)
    }

    /// The canonical path of a live path-exposed attachment. Absent for a
    /// descriptor-only attachment and after detach.
    pub fn path(&self) -> Option<&Path> {
        self.file.as_ref()?;
        self.path.as_deref()
    }
}

pub struct AttachReply {
    pub outcome: Outcome,
    /// Present only on the fresh successful attach. Replay yields the
    /// receipt without minting another writer handle.
    pub attachment: Option<Attachment>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
enum Action {
    Provision(u64),
    Attach(Exposure),
    Detach(Option<StopAttestation>),
    Grow(u64),
    Delete,
    // Retained to decode observe receipts written by earlier checkpoints.
    Observe,
    Resolve(StopAttestation),
    Compact(OperationId),
}

impl Action {
    fn uses_reserve(self) -> bool {
        matches!(
            self,
            Self::Detach(_) | Self::Resolve(_) | Self::Delete | Self::Compact(_)
        )
    }
}

#[derive(Clone, Copy, Deserialize, Serialize)]
struct Intent {
    request: Request,
    action: Action,
    binding: Option<Binding>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    provision_nonce: Option<Uuid>,
}

#[derive(Deserialize, Serialize)]
struct Receipt {
    identity: Identity,
    action: Action,
    outcome: Outcome,
}

#[derive(Clone, Copy, Deserialize, Serialize)]
struct Entry {
    identity: Identity,
    binding: Binding,
    logical: u64,
    last_holder: Option<Identity>,
    /// The latest attestation only. Earlier ones live in their receipts
    /// until compaction and in the caller's committed record.
    last_resolution: Option<StopAttestation>,
    attached: Option<Exposure>,
    deleted: bool,
}

impl Entry {
    fn current(self) -> Identity {
        self.last_holder.unwrap_or(self.identity)
    }

    fn marker(self) -> MarkerState {
        MarkerState {
            identity: self.identity,
            last_holder: self.last_holder,
            attached: self.attached,
        }
    }

    fn accepts(self, id: Identity) -> bool {
        let current = self.current();
        self.identity.generation == id.generation
            && (id.epoch > current.epoch
                || (id.epoch == current.epoch && id.consumer == current.consumer))
    }
}

#[derive(Default, Deserialize, Serialize)]
struct Journal {
    entries: Vec<Entry>,
    floor: Option<OperationId>,
    receipts: BTreeMap<OperationId, Receipt>,
    pending: Option<Intent>,
}

impl Journal {
    fn slot(&self, identity: Identity) -> Option<usize> {
        self.entries
            .iter()
            .position(|entry| entry.identity.key() == identity.key())
    }

    fn encode(&self) -> Result<Vec<u8>, Error> {
        let payload = serde_json::to_vec(self).map_err(|_| Error::Journal)?;
        let mut bytes = JOURNAL_MAGIC.to_vec();
        bytes.extend_from_slice(&Sha256::digest(&payload));
        bytes.extend(payload);
        Ok(bytes)
    }

    fn decode(bytes: &[u8], limits: Limits) -> Result<Self, Error> {
        let (checksum, payload) = bytes
            .strip_prefix(JOURNAL_MAGIC)
            .and_then(|body| body.split_at_checked(CHECKSUM_LENGTH))
            .ok_or(Error::Journal)?;
        if checksum != &Sha256::digest(payload)[..] {
            return Err(Error::Journal);
        }
        let journal: Self = serde_json::from_slice(payload).map_err(|_| Error::Journal)?;
        let mut keys = BTreeSet::new();
        if journal.entries.len() > limits.max_volumes
            || journal.receipts.len() > limits.max_receipts
            || journal.entries.iter().any(|entry| {
                !keys.insert(entry.identity.key())
                    || !limits.size(entry.logical)
                    || (entry.attached.is_some() && (entry.last_holder.is_none() || entry.deleted))
                    || entry.last_holder.is_some_and(|last| {
                        last.key() != entry.identity.key()
                            || last.generation != entry.identity.generation
                    })
                    || entry.last_resolution.is_some_and(|proof| {
                        proof.stopped.key() != entry.identity.key()
                            || proof.stopped.generation != entry.identity.generation
                    })
            })
            || journal
                .receipts
                .keys()
                .any(|id| journal.floor.is_some_and(|floor| *id <= floor))
            || journal.pending.is_some_and(|intent| {
                journal.receipts.contains_key(&intent.request.operation)
                    || journal
                        .floor
                        .is_some_and(|floor| intent.request.operation <= floor)
            })
        {
            return Err(Error::Journal);
        }
        Ok(journal)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Boundary {
    JournalStaged,
    JournalPinned,
    JournalRenamed,
    JournalDurable,
    Created,
    Effect,
}

pub struct LocalVolumes {
    root: Root,
    limits: Limits,
    floors: Mutex<Floors>,
    #[cfg(test)]
    cut: std::cell::Cell<Option<usize>>,
    #[cfg(test)]
    trace: std::cell::RefCell<Vec<Boundary>>,
}

impl LocalVolumes {
    /// Open an existing 0700 directory by absolute path on a supported local
    /// filesystem. Each ancestor must be owned by root or the engine user,
    /// without symlinks or group/other write permissions. Recovery runs
    /// under the same cross-process lock as writes and checks `floors`.
    pub fn open(path: &Path, limits: Limits, floors: &Floors) -> Result<Self, Error> {
        if !limits.valid() {
            return Err(Error::InvalidLimits);
        }
        let engine = Self {
            root: Root::open(path)?,
            limits,
            floors: Mutex::new(Floors::unplaced()),
            #[cfg(test)]
            cut: std::cell::Cell::new(None),
            #[cfg(test)]
            trace: std::cell::RefCell::new(Vec::new()),
        };
        engine.recover(floors)?;
        Ok(engine)
    }

    pub fn provision(
        &self,
        request: Request,
        logical_bytes: u64,
        floors: &Floors,
    ) -> Result<Outcome, Error> {
        self.mutate(request, Action::Provision(logical_bytes), floors)
    }

    /// The exposure is part of the request: a replay must repeat it.
    pub fn attach(
        &self,
        request: Request,
        exposure: Exposure,
        floors: &Floors,
    ) -> Result<AttachReply, Error> {
        self.run(request, Action::Attach(exposure), None, floors)
    }

    /// A fresh detach requires the capability. Pass None when replaying the
    /// same operation ID after the handle has already been consumed. Use
    /// `resolve_detach` with a stop attestation if detach closed the handle
    /// but could not confirm the release. A path
    /// exposure also requires the stop attestation for the exact holder,
    /// which the engine records.
    pub fn detach(
        &self,
        request: Request,
        attachment: Option<&mut Attachment>,
        proof: Option<StopAttestation>,
        floors: &Floors,
    ) -> Result<Outcome, Error> {
        Ok(self
            .run(request, Action::Detach(proof), attachment, floors)?
            .outcome)
    }

    /// Logical grow is supported on detached volumes. Running consumers need
    /// a later driver-specific resize handshake.
    pub fn grow(
        &self,
        request: Request,
        logical_bytes: u64,
        floors: &Floors,
    ) -> Result<Outcome, Error> {
        self.mutate(request, Action::Grow(logical_bytes), floors)
    }

    pub fn delete(&self, request: Request, floors: &Floors) -> Result<Outcome, Error> {
        self.mutate(request, Action::Delete, floors)
    }

    /// Sample the copy without using the operation ID or writing to disk.
    /// Returns `Error::Busy` if an interrupted operation needs recovery.
    pub fn observe(&self, request: Request, floors: &Floors) -> Result<Outcome, Error> {
        let _lock = self.root.lock_existing()?;
        let floors = self.raise(floors);
        let bytes = self.root.read_current(self.limits.journal_bytes())?;
        let journal = Journal::decode(&bytes, self.limits)?;
        if floors.behind(&journal) {
            return Err(Error::JournalBehind);
        }
        if journal.pending.is_some() {
            return Err(Error::Busy);
        }
        let id = request.identity;
        let Some(slot) = journal.slot(id) else {
            return Ok(Outcome::Refused(Refusal::Missing));
        };
        let entry = journal.entries[slot];
        if !entry.accepts(id) {
            return Ok(Outcome::Refused(Refusal::Stale));
        }
        Ok(Outcome::Observed(self.inspect(entry)?))
    }

    pub fn resolve_detach(
        &self,
        request: Request,
        proof: StopAttestation,
        floors: &Floors,
    ) -> Result<Outcome, Error> {
        self.mutate(request, Action::Resolve(proof), floors)
    }

    /// Retire the acknowledged prefix forever. A retired operation may never
    /// execute again. Allocate future IDs above the acknowledged watermark.
    pub fn compact(
        &self,
        request: Request,
        through: OperationId,
        floors: &Floors,
    ) -> Result<Outcome, Error> {
        self.mutate(request, Action::Compact(through), floors)
    }

    pub fn recover(&self, floors: &Floors) -> Result<Vec<Observation>, Error> {
        let lock = self.root.lock()?;
        let floors = self.raise(floors);
        let journal = self.read_recovered(&lock, &floors)?;
        let mut observations = Vec::new();
        let mut owned_names = BTreeSet::new();
        for entry in journal.entries {
            if !entry.deleted {
                owned_names.insert(entry.identity.name().into_bytes());
            }
            observations.push(self.inspect(entry)?);
        }
        for name in self.root.scan(self.limits.directory_entries())? {
            if !owned_names.contains(&name) {
                observations.push(Observation {
                    identity: None,
                    state: VolumeState::Unowned,
                    usage: None,
                    unowned_name: Some(name),
                });
            }
        }
        self.restore_reserve()?;
        Ok(observations)
    }

    fn restore_reserve(&self) -> Result<(), Error> {
        self.root
            .ensure_reserve(self.limits.journal_bytes())
            .or_else(|error| if no_space(&error) { Ok(()) } else { Err(error) })
    }

    fn raise(&self, floors: &Floors) -> Floors {
        let mut known = self.floors.lock().unwrap_or_else(PoisonError::into_inner);
        known.merge(floors);
        known.clone()
    }

    fn mutate(&self, request: Request, action: Action, floors: &Floors) -> Result<Outcome, Error> {
        Ok(self.run(request, action, None, floors)?.outcome)
    }

    fn boundary(&self, boundary: Boundary) -> Result<(), Error> {
        #[cfg(test)]
        {
            self.trace.borrow_mut().push(boundary);
            if let Some(remaining) = self.cut.get() {
                if remaining == 0 {
                    self.cut.set(None);
                    return Err(io::Error::from(io::ErrorKind::Interrupted).into());
                }
                self.cut.set(Some(remaining - 1));
            }
        }
        let _ = boundary;
        Ok(())
    }

    fn save(&self, journal: &Journal, use_reserve: bool) -> Result<(), Error> {
        let bytes = journal.encode()?;
        if bytes.len() > self.limits.journal_bytes() {
            return Err(Error::Journal);
        }
        self.root
            .publish(&bytes, use_reserve, |boundary| self.boundary(boundary))
    }

    fn read_recovered(&self, lock: &RootLock, floors: &Floors) -> Result<Journal, Error> {
        let bytes = self.root.read_journal(
            lock,
            self.limits.journal_bytes(),
            self.limits.directory_entries(),
            &Journal::default().encode()?,
        )?;
        let mut journal = Journal::decode(&bytes, self.limits)?;
        // Floors only name answered operations, so a pending intent cannot
        // explain a gap. Refuse before recovery repeats any disk effect.
        if floors.behind(&journal) {
            return Err(Error::JournalBehind);
        }
        if let Some(intent) = journal.pending {
            let outcome = match intent.action {
                Action::Attach(exposure) => {
                    let slot = journal
                        .slot(intent.request.identity)
                        .ok_or(Error::Journal)?;
                    let entry = &mut journal.entries[slot];
                    let before = entry.marker();
                    entry.attached = Some(exposure);
                    entry.last_holder = Some(intent.request.identity);
                    // The descriptor may have been handed out. Make the data
                    // file record the hold if the crash came before it did.
                    if let Ok((file, marker)) =
                        self.root.data(&entry.identity.name(), entry.binding)?
                    {
                        if marker == before {
                            self.root.retry_with_reserve(true, || {
                                self.root.set_marker(
                                    &file,
                                    entry.binding,
                                    entry.marker(),
                                    FsEvent::Hold,
                                )
                            })?;
                        }
                    }
                    Outcome::Refused(Refusal::Interrupted)
                }
                Action::Detach(_) | Action::Resolve(_) => {
                    let slot = journal
                        .slot(intent.request.identity)
                        .ok_or(Error::Journal)?;
                    let entry = journal.entries[slot];
                    // The release may be on disk without its receipt. The
                    // journal still says held, so the marker holds again.
                    if let Ok((file, marker)) =
                        self.root.data(&entry.identity.name(), entry.binding)?
                    {
                        let released = MarkerState {
                            attached: None,
                            ..entry.marker()
                        };
                        if entry.attached.is_some() && marker == released {
                            self.root.retry_with_reserve(true, || {
                                self.root.set_marker(
                                    &file,
                                    entry.binding,
                                    entry.marker(),
                                    FsEvent::Hold,
                                )
                            })?;
                        }
                    }
                    Outcome::Refused(Refusal::Interrupted)
                }
                Action::Provision(size) if intent.binding.is_none() => {
                    self.recover_provision(&mut journal, intent, size)?
                }
                Action::Provision(_) | Action::Grow(_) | Action::Delete => {
                    self.finish_disk_effect(&mut journal, intent, true)?
                }
                _ => return Err(Error::Journal),
            };
            self.record_outcome(&mut journal, intent, outcome, true)?;
        }
        Ok(journal)
    }

    fn record_outcome(
        &self,
        journal: &mut Journal,
        intent: Intent,
        outcome: Outcome,
        use_reserve: bool,
    ) -> Result<(), Error> {
        journal.pending = None;
        journal.receipts.insert(
            intent.request.operation,
            Receipt {
                identity: intent.request.identity,
                action: intent.action,
                outcome,
            },
        );
        self.save(journal, use_reserve)
    }

    fn run(
        &self,
        request: Request,
        action: Action,
        attachment: Option<&mut Attachment>,
        floors: &Floors,
    ) -> Result<AttachReply, Error> {
        let lock = self.root.lock()?;
        let floors = self.raise(floors);
        let journal = self.read_recovered(&lock, &floors)?;
        let reply = self.run_recovered(request, action, attachment, &floors, journal);
        // A durable outcome stays successful even when the filesystem still
        // lacks room for the reserve. New allocation and writer admission
        // require the reserve to be back in place.
        let _ = self.restore_reserve();
        reply
    }

    fn run_recovered(
        &self,
        request: Request,
        action: Action,
        attachment: Option<&mut Attachment>,
        floors: &Floors,
        mut journal: Journal,
    ) -> Result<AttachReply, Error> {
        let use_reserve = action.uses_reserve();
        let response = |outcome| AttachReply {
            outcome,
            attachment: None,
        };
        if let Some(receipt) = journal.receipts.get(&request.operation) {
            return Ok(response(
                if receipt.identity == request.identity && receipt.action == action {
                    receipt.outcome.clone()
                } else {
                    Outcome::Refused(Refusal::OperationConflict)
                },
            ));
        }
        if journal
            .floor
            .is_some_and(|floor| request.operation <= floor)
        {
            return Ok(response(Outcome::Refused(Refusal::OperationRetired)));
        }

        let mut intent = Intent {
            request,
            action,
            binding: None,
            provision_nonce: None,
        };
        if let Action::Compact(through) = action {
            if through >= request.operation || journal.floor.is_some_and(|old| through <= old) {
                if journal.receipts.len() == self.limits.max_receipts {
                    return Err(Error::ReceiptLimit);
                }
                let outcome = Outcome::Refused(Refusal::InvalidCompaction);
                self.record_outcome(&mut journal, intent, outcome.clone(), use_reserve)?;
                return Ok(response(outcome));
            }
            journal.receipts.retain(|id, _| *id > through);
            if journal.receipts.len() == self.limits.max_receipts {
                return Err(Error::ReceiptLimit);
            }
            journal.floor = Some(through);
            self.record_outcome(&mut journal, intent, Outcome::Compacted, use_reserve)?;
            return Ok(response(Outcome::Compacted));
        }
        if journal.receipts.len() == self.limits.max_receipts {
            return Err(Error::ReceiptLimit);
        }

        let slot = journal.slot(request.identity);
        if let Some(outcome) =
            self.preflight(&journal, &intent, slot, attachment.as_deref(), floors)?
        {
            self.record_outcome(&mut journal, intent, outcome.clone(), use_reserve)?;
            return Ok(response(outcome));
        }
        if !use_reserve {
            self.root.ensure_reserve(self.limits.journal_bytes())?;
        }
        if matches!(action, Action::Provision(_)) {
            intent.provision_nonce = Some(Uuid::new_v4());
        }
        journal.pending = Some(intent);
        self.save(&journal, use_reserve)?;
        let reply = match action {
            Action::Provision(logical) => {
                let nonce = intent.provision_nonce.ok_or(Error::Journal)?;
                let binding = self.root.create_volume(
                    &request.identity.name(),
                    nonce,
                    Self::provision_marker(request.identity),
                )?;
                intent.binding = Some(binding);
                self.boundary(Boundary::Created)?;
                Self::bind_provision(&mut journal, request.identity, logical, binding);
                journal.pending = Some(intent);
                self.save(&journal, use_reserve)?;
                response(self.finish_disk_effect(&mut journal, intent, false)?)
            }
            Action::Grow(_) | Action::Delete => {
                response(self.finish_disk_effect(&mut journal, intent, false)?)
            }
            Action::Attach(exposure) => self.attach_intent(
                &mut journal.entries[slot.ok_or(Error::Journal)?],
                request.identity,
                exposure,
            )?,
            Action::Detach(proof) => response(self.detach_intent(
                &mut journal.entries[slot.ok_or(Error::Journal)?],
                attachment,
                proof,
                Outcome::Detached,
            )?),
            Action::Resolve(proof) => response(self.detach_intent(
                &mut journal.entries[slot.ok_or(Error::Journal)?],
                None,
                Some(proof),
                Outcome::Resolved,
            )?),
            Action::Observe | Action::Compact(_) => return Err(Error::Journal),
        };
        self.boundary(Boundary::Effect)?;
        // A failed commit drops the local reply and thereby its writer handle.
        self.record_outcome(&mut journal, intent, reply.outcome.clone(), use_reserve)?;
        if reply.attachment.is_some() {
            self.root.record(FsEvent::Export);
        }
        Ok(reply)
    }

    fn preflight(
        &self,
        journal: &Journal,
        intent: &Intent,
        slot: Option<usize>,
        attachment: Option<&Attachment>,
        floors: &Floors,
    ) -> Result<Option<Outcome>, Error> {
        let id = intent.request.identity;
        let old = slot.map(|slot| journal.entries[slot]);
        let refused = |why| Ok(Some(Outcome::Refused(why)));
        if !floors.admits(id) {
            return refused(Refusal::Stale);
        }
        if let Action::Provision(size) = intent.action {
            if !self.limits.size(size) {
                return refused(Refusal::InvalidSize);
            }
            if let Some(entry) = old {
                if !entry.deleted {
                    return refused(Refusal::Existing);
                }
                if entry.identity.generation >= id.generation {
                    return refused(Refusal::Stale);
                }
            } else if journal.entries.len() == self.limits.max_volumes {
                return refused(Refusal::Capacity);
            }
            // An unowned older generation is still an unresolved copy.
            let prefix = id.prefix();
            let names = self.root.scan(self.limits.directory_entries())?;
            if names.iter().any(|name| name.starts_with(prefix.as_bytes())) {
                return refused(Refusal::Ownership);
            }
            // Reserve the new entry: the root must still scan afterwards.
            if names.len() >= self.limits.directory_entries() {
                return refused(Refusal::Capacity);
            }
            return Ok(None);
        }
        let Some(entry) = old else {
            return refused(Refusal::Missing);
        };
        if !entry.accepts(id) {
            return refused(Refusal::Stale);
        }
        if entry.deleted {
            return refused(Refusal::Missing);
        }
        match intent.action {
            Action::Attach(_) | Action::Grow(_) | Action::Delete if entry.attached.is_some() => {
                return refused(Refusal::NotDetached)
            }
            // Every attachment raises the epoch, so a committed attach always
            // raises the floor above the state before it.
            Action::Attach(_) if id.epoch <= entry.current().epoch => {
                return refused(Refusal::Stale)
            }
            Action::Detach(_)
                if entry.attached.is_none()
                    || entry.last_holder != Some(id)
                    || attachment.is_none_or(|handle| {
                        handle.identity != id
                            || handle.root != self.root.id
                            || handle.file.is_none()
                    }) =>
            {
                return refused(Refusal::AttachmentRequired)
            }
            Action::Detach(proof)
                if proof.is_some_and(|proof| proof.stopped != id)
                    || (entry.attached == Some(Exposure::Path) && proof.is_none()) =>
            {
                return refused(Refusal::InvalidProof)
            }
            Action::Resolve(proof)
                if entry.attached.is_none()
                    || entry.last_holder != Some(id)
                    || proof.stopped != id =>
            {
                return refused(Refusal::InvalidProof)
            }
            Action::Grow(size) if !self.limits.size(size) => return refused(Refusal::InvalidSize),
            Action::Grow(size) if size < entry.logical => return refused(Refusal::Shrink),
            _ => {}
        }
        let (file, marker) = match self.root.data(&entry.identity.name(), entry.binding)? {
            Ok(data) => data,
            Err(error) => return refused(error),
        };
        if marker != entry.marker() {
            return refused(Refusal::JournalBehind);
        }
        if usage(&file)?.logical != entry.logical {
            return refused(Refusal::Ownership);
        }
        Ok(None)
    }

    fn provision_marker(identity: Identity) -> MarkerState {
        MarkerState {
            identity,
            last_holder: None,
            attached: None,
        }
    }

    fn bind_provision(journal: &mut Journal, identity: Identity, logical: u64, binding: Binding) {
        let entry = Entry {
            identity,
            binding,
            logical,
            last_holder: None,
            last_resolution: None,
            attached: None,
            deleted: false,
        };
        if let Some(slot) = journal.slot(identity) {
            journal.entries[slot] = entry;
        } else {
            journal.entries.push(entry);
        }
    }

    fn recover_provision(
        &self,
        journal: &mut Journal,
        mut intent: Intent,
        size: u64,
    ) -> Result<Outcome, Error> {
        let Some(nonce) = intent.provision_nonce else {
            return Ok(Outcome::Refused(Refusal::Interrupted));
        };
        let id = intent.request.identity;
        let binding = match self.root.marked_data(&id.name(), nonce, None)? {
            Ok((_, binding, marker)) if marker == Self::provision_marker(id) => binding,
            Err(Refusal::Missing) => return Ok(Outcome::Refused(Refusal::Interrupted)),
            Ok(_) | Err(_) => return Ok(Outcome::Refused(Refusal::Ownership)),
        };
        Self::bind_provision(journal, id, size, binding);
        intent.binding = Some(binding);
        self.finish_disk_effect(journal, intent, true)
    }

    fn attach_intent(
        &self,
        entry: &mut Entry,
        identity: Identity,
        exposure: Exposure,
    ) -> Result<AttachReply, Error> {
        let denied = |why| {
            Ok(AttachReply {
                outcome: Outcome::Refused(why),
                attachment: None,
            })
        };
        let (file, marker) = match self.root.data(&identity.name(), entry.binding)? {
            Ok(data) => data,
            Err(error) => return denied(error),
        };
        if marker != entry.marker() {
            return denied(Refusal::JournalBehind);
        }
        if usage(&file)?.logical != entry.logical {
            return denied(Refusal::Ownership);
        }
        // This lock belongs to the attachment and lasts until its
        // descriptor and every duplicate of it are closed.
        if !try_exclusive(&file)? {
            return denied(Refusal::Busy);
        }
        entry.attached = Some(exposure);
        entry.last_holder = Some(identity);
        // Fence on the data file before the descriptor leaves the engine.
        self.root
            .set_marker(&file, entry.binding, entry.marker(), FsEvent::Hold)?;
        Ok(AttachReply {
            outcome: Outcome::Attached(CopyFloor::of(entry)),
            attachment: Some(Attachment {
                identity,
                root: self.root.id,
                path: (exposure == Exposure::Path).then(|| self.root.path.join(identity.name())),
                file: Some(file),
            }),
        })
    }

    fn detach_intent(
        &self,
        entry: &mut Entry,
        attachment: Option<&mut Attachment>,
        proof: Option<StopAttestation>,
        outcome: fn(CopyFloor) -> Outcome,
    ) -> Result<Outcome, Error> {
        if let Some(attachment) = attachment {
            let file = attachment.file.as_ref().ok_or(Error::Journal)?;
            if !owned_attachment(file, entry.binding)? {
                return Ok(Outcome::Refused(Refusal::Ownership));
            }
            self.root
                .retry_with_reserve(true, || self.root.sync_data(file))?;
            // Closing, rather than LOCK_UN, keeps inherited duplicate handles fenced.
            drop(attachment.file.take());
        }
        let (file, marker) = match self.root.data(&entry.identity.name(), entry.binding)? {
            Ok(data) => data,
            Err(error) => return Ok(Outcome::Refused(error)),
        };
        if marker != entry.marker() {
            return Ok(Outcome::Refused(Refusal::JournalBehind));
        }
        let Some(_held) = exclusive(&file)? else {
            return Ok(Outcome::Refused(Refusal::Busy));
        };
        entry.attached = None;
        if proof.is_some() {
            entry.last_resolution = proof;
        }
        // The flush after the release covers the data and the marker.
        self.root.retry_with_reserve(true, || {
            self.root
                .set_marker(&file, entry.binding, entry.marker(), FsEvent::Release)
        })?;
        Ok(outcome(CopyFloor::of(entry)))
    }

    fn finish_disk_effect(
        &self,
        journal: &mut Journal,
        intent: Intent,
        recovering: bool,
    ) -> Result<Outcome, Error> {
        let id = intent.request.identity;
        let slot = journal.slot(id);
        let name = id.name();
        let entry = slot.map(|slot| journal.entries[slot]);
        let binding = intent
            .binding
            .or_else(|| entry.map(|entry| entry.binding))
            .ok_or(Error::Journal)?;
        let data = self.root.data(&name, binding)?;
        if recovering && intent.action == Action::Delete && matches!(data, Err(Refusal::Missing)) {
            // Make the interrupted unlink durable before recording it.
            self.root
                .retry_with_reserve(true, || self.root.sync_names())?;
            let entry = &mut journal.entries[slot.ok_or(Error::Journal)?];
            entry.deleted = true;
            return Ok(Outcome::Deleted(CopyFloor::of(entry)));
        }
        let (file, marker) = match data {
            Ok(data) => data,
            Err(error) => return Ok(Outcome::Refused(error)),
        };
        let Some(_held) = exclusive(&file)? else {
            return Ok(Outcome::Refused(Refusal::Busy));
        };
        let Some(entry) = entry else {
            return Err(Error::Journal);
        };
        if entry.marker() != marker || entry.attached.is_some() {
            return Ok(Outcome::Refused(Refusal::JournalBehind));
        }
        let current = usage(&file)?.logical;
        match intent.action {
            Action::Provision(size) if current == 0 || current == size => {
                self.root
                    .retry_with_reserve(recovering, || self.root.set_len(&file, size))?;
                Ok(Outcome::Provisioned(usage(&file)?, CopyFloor::of(&entry)))
            }
            Action::Grow(size) if current == entry.logical || (recovering && current == size) => {
                self.root
                    .retry_with_reserve(recovering, || self.root.set_len(&file, size))?;
                let entry = &mut journal.entries[slot.ok_or(Error::Journal)?];
                entry.logical = size;
                Ok(Outcome::Grown(usage(&file)?, CopyFloor::of(entry)))
            }
            Action::Delete if current == entry.logical => {
                if !self.root.remove(&name, &file)? {
                    // The name was swapped after verification. The bound
                    // inode keeps its link elsewhere; nothing is recorded.
                    return Ok(Outcome::Refused(Refusal::Ownership));
                }
                let entry = &mut journal.entries[slot.ok_or(Error::Journal)?];
                entry.deleted = true;
                Ok(Outcome::Deleted(CopyFloor::of(entry)))
            }
            _ => Ok(Outcome::Refused(Refusal::Ownership)),
        }
    }

    fn inspect(&self, entry: Entry) -> Result<Observation, Error> {
        let mut observation = Observation {
            identity: Some(entry.current()),
            state: VolumeState::Deleted,
            usage: None,
            unowned_name: None,
        };
        if entry.deleted {
            return Ok(observation);
        }
        observation.state = match self.root.data(&entry.identity.name(), entry.binding)? {
            Ok((file, marker)) => {
                let current = usage(&file)?;
                observation.usage = Some(current);
                if marker != entry.marker() {
                    VolumeState::JournalBehind
                } else if current.logical != entry.logical {
                    VolumeState::OwnershipMismatch
                } else if exclusive(&file)?.is_none() {
                    VolumeState::AttachedLive
                } else if entry.attached.is_some() {
                    VolumeState::AttachedUncertain
                } else {
                    VolumeState::Ready
                }
            }
            Err(Refusal::Missing) => VolumeState::Missing,
            Err(_) => VolumeState::OwnershipMismatch,
        };
        Ok(observation)
    }
}

#[cfg(test)]
mod tests;
