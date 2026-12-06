use crate::disk::{full_sync, owned_attachment, try_exclusive, usage, Binding, FileId, Root};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io;
use std::num::NonZeroU64;
use std::os::fd::{AsFd, BorrowedFd};
use std::path::{Path, PathBuf};
use uuid::Uuid;

const BLOCK: u64 = 4096;
const JOURNAL_MAGIC: &[u8] = b"CNVOL01\0";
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

    fn name(self) -> String {
        format!("{}{}", self.prefix(), self.generation)
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Request {
    pub operation: OperationId,
    pub identity: Identity,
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

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum VolumeState {
    Ready,
    AttachedLive,
    AttachedUncertain,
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
pub enum Outcome {
    Provisioned(Usage),
    Attached,
    Detached,
    Grown(Usage),
    Deleted,
    Observed(Observation),
    Resolved,
    Compacted,
    Refused(Refusal),
}

#[derive(Debug)]
pub enum Error {
    InvalidId,
    InvalidLimits,
    PrivateRoot,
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

/// Owns the advisory lock on the disk's open file description.
#[derive(Debug)]
pub struct Attachment {
    identity: Identity,
    root: FileId,
    path: PathBuf,
    file: Option<File>,
}

impl Attachment {
    pub fn identity(&self) -> Identity {
        self.identity
    }

    /// Keep a duplicate of this open file description in the writing process.
    /// The path is for integration that independently verifies file identity
    /// and keeps this lease alive until all path-opened writers are closed.
    pub fn disk(&self) -> Option<(BorrowedFd<'_>, &Path)> {
        self.file
            .as_ref()
            .map(|file| (file.as_fd(), self.path.as_path()))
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
    Attach,
    Detach,
    Grow(u64),
    Delete,
    Observe,
    Resolve(StopAttestation),
    Compact(OperationId),
}

#[derive(Clone, Copy, Deserialize, Serialize)]
struct Intent {
    request: Request,
    action: Action,
    binding: Option<Binding>,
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
    last_resolution: Option<StopAttestation>,
    attached: bool,
    deleted: bool,
}

impl Entry {
    fn current(self) -> Identity {
        self.last_holder.unwrap_or(self.identity)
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
                    || (entry.attached && (entry.last_holder.is_none() || entry.deleted))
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
    JournalRenamed,
    JournalDurable,
    Created,
    Effect,
}

pub struct LocalVolumes {
    root: Root,
    limits: Limits,
    #[cfg(test)]
    cut: std::cell::Cell<Option<usize>>,
    #[cfg(test)]
    trace: std::cell::RefCell<Vec<Boundary>>,
}

impl LocalVolumes {
    /// Open an existing 0700 directory by absolute path, without symlink
    /// components. Recovery runs under the same cross-process lock as writes.
    pub fn open(path: &Path, limits: Limits) -> Result<Self, Error> {
        if !limits.valid() {
            return Err(Error::InvalidLimits);
        }
        let engine = Self {
            root: Root::open(path)?,
            limits,
            #[cfg(test)]
            cut: std::cell::Cell::new(None),
            #[cfg(test)]
            trace: std::cell::RefCell::new(Vec::new()),
        };
        engine.recover()?;
        Ok(engine)
    }

    pub fn provision(&self, request: Request, logical_bytes: u64) -> Result<Outcome, Error> {
        self.mutate(request, Action::Provision(logical_bytes))
    }

    pub fn attach(&self, request: Request) -> Result<AttachReply, Error> {
        self.run(request, Action::Attach, None)
    }

    /// A fresh detach requires the capability. Pass None when retrying after
    /// the original attachment handle has already been consumed.
    pub fn detach(
        &self,
        request: Request,
        attachment: Option<&mut Attachment>,
    ) -> Result<Outcome, Error> {
        Ok(self.run(request, Action::Detach, attachment)?.outcome)
    }

    /// Logical grow is supported on detached volumes. Running consumers need
    /// a later driver-specific resize handshake.
    pub fn grow(&self, request: Request, logical_bytes: u64) -> Result<Outcome, Error> {
        self.mutate(request, Action::Grow(logical_bytes))
    }

    pub fn delete(&self, request: Request) -> Result<Outcome, Error> {
        self.mutate(request, Action::Delete)
    }

    pub fn observe(&self, request: Request) -> Result<Outcome, Error> {
        self.mutate(request, Action::Observe)
    }

    pub fn resolve_detach(
        &self,
        request: Request,
        proof: StopAttestation,
    ) -> Result<Outcome, Error> {
        self.mutate(request, Action::Resolve(proof))
    }

    /// Retire the acknowledged prefix forever. A retired operation may never
    /// execute again. Allocate future IDs above the acknowledged watermark.
    pub fn compact(&self, request: Request, through: OperationId) -> Result<Outcome, Error> {
        self.mutate(request, Action::Compact(through))
    }

    pub fn recover(&self) -> Result<Vec<Observation>, Error> {
        let _lock = self.root.lock()?;
        let journal = self.read_recovered()?;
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
        Ok(observations)
    }

    fn mutate(&self, request: Request, action: Action) -> Result<Outcome, Error> {
        Ok(self.run(request, action, None)?.outcome)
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

    fn save(&self, journal: &Journal) -> Result<(), Error> {
        let bytes = journal.encode()?;
        if bytes.len() > self.limits.journal_bytes() {
            return Err(Error::Journal);
        }
        self.root
            .publish(&bytes, |boundary| self.boundary(boundary))
    }

    fn read_recovered(&self) -> Result<Journal, Error> {
        // Bound journal staging debris even when every checkpoint attempt
        // fails before publishing its new name.
        self.root.scan(self.limits.directory_entries())?;
        let mut journal = match self.root.read_journal(self.limits.journal_bytes())? {
            Some(bytes) => {
                self.root.directory.sync_all()?;
                Journal::decode(&bytes, self.limits)?
            }
            None => Journal::default(),
        };
        if let Some(intent) = journal.pending {
            let outcome = match intent.action {
                Action::Attach => {
                    let slot = journal
                        .slot(intent.request.identity)
                        .ok_or(Error::Journal)?;
                    let entry = &mut journal.entries[slot];
                    entry.attached = true;
                    entry.last_holder = Some(intent.request.identity);
                    Outcome::Refused(Refusal::Interrupted)
                }
                Action::Detach | Action::Resolve(_) | Action::Provision(_)
                    if intent.binding.is_none() =>
                {
                    Outcome::Refused(Refusal::Interrupted)
                }
                Action::Provision(_) | Action::Grow(_) | Action::Delete => {
                    self.finish_disk_effect(&mut journal, intent, true)?
                }
                _ => return Err(Error::Journal),
            };
            self.record_outcome(&mut journal, intent, outcome)?;
        }
        Ok(journal)
    }

    fn record_outcome(
        &self,
        journal: &mut Journal,
        intent: Intent,
        outcome: Outcome,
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
        self.save(journal)
    }

    fn run(
        &self,
        request: Request,
        action: Action,
        attachment: Option<&mut Attachment>,
    ) -> Result<AttachReply, Error> {
        let _lock = self.root.lock()?;
        let mut journal = self.read_recovered()?;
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
        };
        if let Action::Compact(through) = action {
            if through >= request.operation || journal.floor.is_some_and(|old| through <= old) {
                if journal.receipts.len() == self.limits.max_receipts {
                    return Err(Error::ReceiptLimit);
                }
                let outcome = Outcome::Refused(Refusal::InvalidCompaction);
                self.record_outcome(&mut journal, intent, outcome.clone())?;
                return Ok(response(outcome));
            }
            journal.receipts.retain(|id, _| *id > through);
            if journal.receipts.len() == self.limits.max_receipts {
                return Err(Error::ReceiptLimit);
            }
            journal.floor = Some(through);
            self.record_outcome(&mut journal, intent, Outcome::Compacted)?;
            return Ok(response(Outcome::Compacted));
        }
        if journal.receipts.len() == self.limits.max_receipts {
            return Err(Error::ReceiptLimit);
        }

        let slot = journal.slot(request.identity);
        if let Some(outcome) = self.preflight(&journal, &intent, slot, attachment.as_deref())? {
            self.record_outcome(&mut journal, intent, outcome.clone())?;
            return Ok(response(outcome));
        }
        journal.pending = Some(intent);
        self.save(&journal)?;
        let reply = match action {
            Action::Provision(logical) => {
                intent.binding = Some(self.root.create_volume(&request.identity.name())?);
                self.boundary(Boundary::Created)?;
                let entry = Entry {
                    identity: request.identity,
                    binding: intent.binding.ok_or(Error::Journal)?,
                    logical,
                    last_holder: None,
                    last_resolution: None,
                    attached: false,
                    deleted: false,
                };
                if let Some(slot) = slot {
                    journal.entries[slot] = entry;
                } else {
                    journal.entries.push(entry);
                }
                journal.pending = Some(intent);
                self.save(&journal)?;
                response(self.finish_disk_effect(&mut journal, intent, false)?)
            }
            Action::Grow(_) | Action::Delete => {
                response(self.finish_disk_effect(&mut journal, intent, false)?)
            }
            Action::Attach => self.attach_intent(
                &mut journal.entries[slot.ok_or(Error::Journal)?],
                request.identity,
            )?,
            Action::Detach | Action::Resolve(_) => {
                let entry = &mut journal.entries[slot.ok_or(Error::Journal)?];
                let proof = match action {
                    Action::Resolve(proof) => Some(proof),
                    _ => None,
                };
                response(self.detach_intent(entry, attachment, proof)?)
            }
            Action::Observe | Action::Compact(_) => return Err(Error::Journal),
        };
        self.boundary(Boundary::Effect)?;
        // A failed commit drops the local reply and thereby its writer handle.
        self.record_outcome(&mut journal, intent, reply.outcome.clone())?;
        Ok(reply)
    }

    fn preflight(
        &self,
        journal: &Journal,
        intent: &Intent,
        slot: Option<usize>,
        attachment: Option<&Attachment>,
    ) -> Result<Option<Outcome>, Error> {
        let id = intent.request.identity;
        let old = slot.map(|slot| journal.entries[slot]);
        let refused = |why| Ok(Some(Outcome::Refused(why)));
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
            if self
                .root
                .scan(self.limits.directory_entries())?
                .iter()
                .any(|name| name.starts_with(prefix.as_bytes()))
            {
                return refused(Refusal::Ownership);
            }
            return Ok(None);
        }
        let Some(entry) = old else {
            return refused(Refusal::Missing);
        };
        if !entry.accepts(id) {
            return refused(Refusal::Stale);
        }
        if intent.action == Action::Observe {
            return Ok(Some(Outcome::Observed(self.inspect(entry)?)));
        }
        if entry.deleted {
            return refused(Refusal::Missing);
        }
        match intent.action {
            Action::Attach | Action::Grow(_) | Action::Delete if entry.attached => {
                return refused(Refusal::NotDetached)
            }
            Action::Attach if entry.last_holder.is_some_and(|last| id.epoch <= last.epoch) => {
                return refused(Refusal::Stale)
            }
            Action::Detach
                if !entry.attached
                    || entry.last_holder != Some(id)
                    || attachment.is_none_or(|handle| {
                        handle.identity != id
                            || handle.root != self.root.id
                            || handle.file.is_none()
                    }) =>
            {
                return refused(Refusal::AttachmentRequired)
            }
            Action::Resolve(proof)
                if !entry.attached || entry.last_holder != Some(id) || proof.stopped != id =>
            {
                return refused(Refusal::InvalidProof)
            }
            Action::Grow(size) if !self.limits.size(size) => return refused(Refusal::InvalidSize),
            Action::Grow(size) if size < entry.logical => return refused(Refusal::Shrink),
            _ => {}
        }
        let file = match self.root.data(&entry.identity.name(), entry.binding)? {
            Ok(file) => file,
            Err(error) => return refused(error),
        };
        if usage(&file)?.logical != entry.logical {
            return refused(Refusal::Ownership);
        }
        Ok(None)
    }

    fn attach_intent(&self, entry: &mut Entry, identity: Identity) -> Result<AttachReply, Error> {
        let denied = |why| {
            Ok(AttachReply {
                outcome: Outcome::Refused(why),
                attachment: None,
            })
        };
        let file = match self.root.data(&identity.name(), entry.binding)? {
            Ok(file) => file,
            Err(error) => return denied(error),
        };
        if usage(&file)?.logical != entry.logical {
            return denied(Refusal::Ownership);
        }
        if !try_exclusive(&file)? {
            return denied(Refusal::Busy);
        }
        entry.attached = true;
        entry.last_holder = Some(identity);
        Ok(AttachReply {
            outcome: Outcome::Attached,
            attachment: Some(Attachment {
                identity,
                root: self.root.id,
                path: self.root.path.join(identity.name()),
                file: Some(file),
            }),
        })
    }

    fn detach_intent(
        &self,
        entry: &mut Entry,
        attachment: Option<&mut Attachment>,
        proof: Option<StopAttestation>,
    ) -> Result<Outcome, Error> {
        if let Some(attachment) = attachment {
            let file = attachment.file.as_ref().ok_or(Error::Journal)?;
            if !owned_attachment(file, entry.binding)? {
                return Ok(Outcome::Refused(Refusal::Ownership));
            }
            full_sync(file)?;
            // Closing, rather than LOCK_UN, keeps inherited duplicate handles fenced.
            drop(attachment.file.take());
        }
        let file = match self.root.data(&entry.identity.name(), entry.binding)? {
            Ok(file) => file,
            Err(error) => return Ok(Outcome::Refused(error)),
        };
        if !try_exclusive(&file)? {
            return Ok(Outcome::Refused(Refusal::Busy));
        }
        full_sync(&file)?;
        entry.attached = false;
        if let Some(proof) = proof {
            entry.last_resolution = Some(proof);
            return Ok(Outcome::Resolved);
        }
        Ok(Outcome::Detached)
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
            self.root.directory.sync_all()?;
            journal.entries[slot.ok_or(Error::Journal)?].deleted = true;
            return Ok(Outcome::Deleted);
        }
        let file = match data {
            Ok(file) => file,
            Err(error) => return Ok(Outcome::Refused(error)),
        };
        if !try_exclusive(&file)? {
            return Ok(Outcome::Refused(Refusal::Busy));
        }
        let current = usage(&file)?.logical;
        match intent.action {
            Action::Provision(size) if current == 0 || current == size => {
                file.set_len(size)?;
                full_sync(&file)?;
                Ok(Outcome::Provisioned(usage(&file)?))
            }
            Action::Grow(size)
                if entry.is_some_and(|entry| {
                    current == entry.logical || (recovering && current == size)
                }) =>
            {
                file.set_len(size)?;
                full_sync(&file)?;
                journal.entries[slot.ok_or(Error::Journal)?].logical = size;
                Ok(Outcome::Grown(usage(&file)?))
            }
            Action::Delete
                if entry.is_some_and(|entry| !entry.attached && current == entry.logical) =>
            {
                self.root.remove(&name)?;
                self.root.directory.sync_all()?;
                journal.entries[slot.ok_or(Error::Journal)?].deleted = true;
                Ok(Outcome::Deleted)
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
            Ok(file) => {
                let current = usage(&file)?;
                observation.usage = Some(current);
                if current.logical != entry.logical {
                    VolumeState::OwnershipMismatch
                } else if !try_exclusive(&file)? {
                    VolumeState::AttachedLive
                } else if entry.attached {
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
