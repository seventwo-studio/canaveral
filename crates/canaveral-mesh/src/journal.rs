use crate::{NodeId, Scope};
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use tempfile::NamedTempFile;
use uuid::Uuid;

const JOURNAL: &str = "mesh-revision";
const LOCK: &str = "mesh-revision.lock";
const MAGIC: &[u8; 4] = b"CMR1";
const RECORD_LEN: usize = 62;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RevisionState {
    pub scope: Scope,
    pub node: NodeId,
    /// Highest revision reserved, including an apply with an uncertain outcome.
    pub floor: Option<u64>,
    /// Last revision confirmed by adapter read-back and recorded durably.
    pub applied: Option<u64>,
}

impl RevisionState {
    pub fn empty(scope: Scope, node: NodeId) -> Self {
        Self {
            scope,
            node,
            floor: None,
            applied: None,
        }
    }

    pub(crate) fn validate(self) -> io::Result<Self> {
        if self.applied > self.floor {
            return Err(io::Error::other("invalid mesh revision order"));
        }
        Ok(self)
    }
}

/// One exclusive writer. `save` returns success only after durable replacement.
/// After an uncertain error the mesh must remain fenced until it confirms a
/// newer plan. A store must never recover by discarding a durable record.
pub trait RevisionStore {
    fn load(&mut self) -> io::Result<RevisionState>;
    fn save(&mut self, state: RevisionState) -> io::Result<()>;
}

/// Fixed-size journal in a private, pre-provisioned, node-owned directory.
/// A separate stable lock file survives atomic journal replacement.
pub struct FileRevisionStore {
    directory: PathBuf,
    _lock: File,
}

impl FileRevisionStore {
    pub fn initialize(directory: &Path, scope: Scope, node: NodeId) -> io::Result<Self> {
        let lock = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(directory.join(LOCK))?;
        lock.try_lock().map_err(io::Error::from)?;
        let store = Self {
            directory: directory.to_owned(),
            _lock: lock,
        };
        let file = store.stage(RevisionState::empty(scope, node))?;
        file.persist_noclobber(directory.join(JOURNAL))?;
        File::open(directory)?.sync_all()?;
        Ok(store)
    }

    pub fn open(directory: &Path) -> io::Result<Self> {
        let lock = OpenOptions::new().write(true).open(directory.join(LOCK))?;
        lock.try_lock().map_err(io::Error::from)?;
        let mut store = Self {
            directory: directory.to_owned(),
            _lock: lock,
        };
        store.load()?;
        Ok(store)
    }

    fn stage(&self, state: RevisionState) -> io::Result<NamedTempFile> {
        let mut file = NamedTempFile::new_in(&self.directory)?;
        file.write_all(MAGIC)?;
        file.write_all(state.scope.installation.as_bytes())?;
        file.write_all(state.node.as_bytes())?;
        file.write_all(&state.scope.epoch.to_be_bytes())?;
        for revision in [state.floor, state.applied] {
            file.write_all(&[u8::from(revision.is_some())])?;
            file.write_all(&revision.unwrap_or_default().to_be_bytes())?;
        }
        file.as_file().sync_all()?;
        Ok(file)
    }
}

impl RevisionStore for FileRevisionStore {
    fn load(&mut self) -> io::Result<RevisionState> {
        let mut bytes = [0; RECORD_LEN];
        let mut file = File::open(self.directory.join(JOURNAL))?;
        file.read_exact(&mut bytes)?;
        if &bytes[..4] != MAGIC || file.read(&mut [0])? != 0 {
            return Err(io::Error::other("invalid mesh revision record"));
        }
        let number = |start| u64::from_be_bytes(bytes[start..start + 8].try_into().unwrap());
        let optional = |start| match (bytes[start], number(start + 1)) {
            (0, 0) => Ok(None),
            (1, value) => Ok(Some(value)),
            _ => Err(io::Error::other("invalid mesh revision field")),
        };
        RevisionState {
            scope: Scope {
                installation: Uuid::from_bytes(bytes[4..20].try_into().unwrap()),
                epoch: number(36),
            },
            node: Uuid::from_bytes(bytes[20..36].try_into().unwrap()),
            floor: optional(44)?,
            applied: optional(53)?,
        }
        .validate()
    }

    fn save(&mut self, state: RevisionState) -> io::Result<()> {
        let old = self.load()?;
        let state = state.validate()?;
        if state.scope.installation != old.scope.installation
            || state.node != old.node
            || state.scope.epoch < old.scope.epoch
            || (state.scope.epoch == old.scope.epoch
                && (state.floor < old.floor || state.applied < old.applied))
        {
            return Err(io::Error::other("mesh revision would roll back"));
        }
        self.stage(state)?.persist(self.directory.join(JOURNAL))?;
        File::open(&self.directory)?.sync_all()
    }
}
