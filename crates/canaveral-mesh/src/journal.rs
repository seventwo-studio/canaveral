use crate::file_lock::FileLock;
use crate::{NodeId, PeerIdentity, PublicKey, Scope, Tick, MAX_ADDRESSES, MAX_PEERS};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::net::IpAddr;
use std::path::Path;
use uuid::Uuid;
#[cfg(not(windows))]
use {std::path::PathBuf, tempfile::NamedTempFile};

const JOURNAL: &str = "mesh-revision";
const LOCK: &str = "mesh-revision.lock";
const MAGIC: &[u8; 4] = b"CMR2";
const MAX_RECORD_BYTES: u64 = 4 * 1024 * 1024;

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct RotationRecord {
    pub id: u64,
    pub boot_id: Uuid,
    pub accepted_at: Tick,
    pub deadline: Tick,
    pub peer: PeerIdentity,
    pub previous_key: PublicKey,
    pub addresses: BTreeSet<IpAddr>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct RevisionState {
    pub scope: Scope,
    pub node: NodeId,
    /// Highest revision reserved, including an apply with an uncertain outcome.
    pub floor: Option<u64>,
    /// Last revision confirmed by adapter read-back and recorded durably.
    pub applied: Option<u64>,
    pub rotations: BTreeMap<NodeId, RotationRecord>,
}

impl RevisionState {
    pub fn empty(scope: Scope, node: NodeId) -> Self {
        Self {
            scope,
            node,
            floor: None,
            applied: None,
            rotations: BTreeMap::new(),
        }
    }

    pub(crate) fn validate(&self) -> io::Result<()> {
        if self.applied > self.floor
            || self.rotations.len() > MAX_PEERS
            || self.rotations.iter().any(|(node, record)| {
                *node != record.peer.node
                    || record.addresses.len() > MAX_ADDRESSES
                    || Some(record.id) > self.floor
            })
        {
            return Err(io::Error::other("invalid mesh revision record"));
        }
        Ok(())
    }
}

/// One exclusive writer. `save` returns success only after durable replacement.
/// After an uncertain error the mesh must remain fenced until it confirms a
/// newer plan. A store must never recover by discarding a durable record.
pub trait RevisionStore {
    fn load(&mut self) -> io::Result<RevisionState>;
    fn save(&mut self, state: RevisionState) -> io::Result<()>;
}

/// Bounded journal in a private, pre-provisioned, node-owned directory.
pub struct FileRevisionStore {
    #[cfg(not(windows))]
    directory: PathBuf,
    #[cfg(windows)]
    journal: File,
    _lock: FileLock,
}

impl FileRevisionStore {
    pub fn initialize(directory: &Path, scope: Scope, node: NodeId) -> io::Result<Self> {
        Self::initialize_state(directory, RevisionState::empty(scope, node))
    }

    /// Create a replacement journal only after fenced control-plane reconciliation.
    /// The caller must establish the authoritative scope, floor and retired-key
    /// history before using this operation. No grace or attestation is restored.
    pub fn initialize_reconciled(
        directory: &Path,
        scope: Scope,
        node: NodeId,
        floor: u64,
    ) -> io::Result<Self> {
        let mut state = RevisionState::empty(scope, node);
        state.floor = Some(floor);
        Self::initialize_state(directory, state)
    }

    fn initialize_state(directory: &Path, state: RevisionState) -> io::Result<Self> {
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(directory.join(LOCK))?;
        let lock = FileLock::try_lock(lock)?;
        let mut store = Self {
            #[cfg(not(windows))]
            directory: directory.to_owned(),
            #[cfg(windows)]
            journal: OpenOptions::new()
                .read(true)
                .write(true)
                .create_new(true)
                .open(directory.join(JOURNAL))?,
            _lock: lock,
        };
        store.write(&state, false)?;
        Ok(store)
    }

    pub fn open(directory: &Path) -> io::Result<Self> {
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .open(directory.join(LOCK))?;
        let lock = FileLock::try_lock(lock)?;
        let mut store = Self {
            #[cfg(not(windows))]
            directory: directory.to_owned(),
            #[cfg(windows)]
            journal: OpenOptions::new()
                .read(true)
                .write(true)
                .open(directory.join(JOURNAL))?,
            _lock: lock,
        };
        store.load()?;
        Ok(store)
    }

    #[cfg(not(windows))]
    fn write(&mut self, state: &RevisionState, replace: bool) -> io::Result<()> {
        let mut file = NamedTempFile::new_in(&self.directory)?;
        file.write_all(&encode(state)?)?;
        file.as_file().sync_all()?;
        let path = self.directory.join(JOURNAL);
        if replace {
            file.persist(path)?;
        } else {
            file.persist_noclobber(path)?;
        }
        File::open(&self.directory)?.sync_all()
    }

    #[cfg(windows)]
    fn write(&mut self, state: &RevisionState, _replace: bool) -> io::Result<()> {
        use std::io::Seek;
        let bytes = encode(state)?;
        // Keep the existing file identity: Windows cannot fsync the parent
        // directory using std. A torn image fails closed on its checksum.
        self.journal.rewind()?;
        self.journal.write_all(&bytes)?;
        self.journal.set_len(bytes.len() as u64)?;
        self.journal.sync_all()
    }
}

impl RevisionStore for FileRevisionStore {
    fn load(&mut self) -> io::Result<RevisionState> {
        #[cfg(not(windows))]
        let file = File::open(self.directory.join(JOURNAL))?;
        #[cfg(windows)]
        let file = {
            use std::io::Seek;
            self.journal.rewind()?;
            &mut self.journal
        };
        let mut bytes = Vec::new();
        file.take(MAX_RECORD_BYTES + 1).read_to_end(&mut bytes)?;
        decode(&bytes)
    }

    fn save(&mut self, state: RevisionState) -> io::Result<()> {
        let old = self.load()?;
        state.validate()?;
        if state.scope.installation != old.scope.installation
            || state.node != old.node
            || state.scope.epoch < old.scope.epoch
            || (state.scope.epoch == old.scope.epoch
                && (state.floor < old.floor || state.applied < old.applied))
        {
            return Err(io::Error::other("mesh revision would roll back"));
        }
        self.write(&state, true)
    }
}

fn encode(state: &RevisionState) -> io::Result<Vec<u8>> {
    let mut bytes = MAGIC.to_vec();
    serde_json::to_writer(&mut bytes, state)?;
    bytes.extend(crc32fast::hash(&bytes).to_be_bytes());
    if bytes.len() as u64 > MAX_RECORD_BYTES {
        return Err(io::Error::other("mesh revision record exceeds limit"));
    }
    Ok(bytes)
}

fn decode(bytes: &[u8]) -> io::Result<RevisionState> {
    if bytes.len() < 8 || bytes.len() as u64 > MAX_RECORD_BYTES || !bytes.starts_with(MAGIC) {
        return Err(io::Error::other("invalid mesh revision header"));
    }
    let (payload, checksum) = bytes.split_at(bytes.len() - 4);
    if checksum != crc32fast::hash(payload).to_be_bytes() {
        return Err(io::Error::other("invalid mesh revision checksum"));
    }
    let state: RevisionState = serde_json::from_slice(&payload[MAGIC.len()..])?;
    state.validate()?;
    Ok(state)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dropping_the_store_releases_an_inherited_lock() {
        let directory = tempfile::tempdir().unwrap();
        let scope = Scope {
            installation: Uuid::from_u128(9),
            epoch: 1,
        };
        let store =
            FileRevisionStore::initialize(directory.path(), scope, Uuid::from_u128(2)).unwrap();
        assert!(FileRevisionStore::open(directory.path()).is_err());
        // Like a spawn before exec, a duplicate keeps the same open file
        // description alive after the store's descriptor is closed.
        let inherited = store._lock.inherited();
        drop(store);
        FileRevisionStore::open(directory.path()).unwrap();
        drop(inherited);
    }

    #[test]
    fn checksums_cover_each_bit_of_every_field() {
        let node = Uuid::from_u128(2);
        let mut state = RevisionState::empty(
            Scope {
                installation: Uuid::from_u128(9),
                epoch: 5,
            },
            node,
        );
        state.floor = Some(8);
        state.applied = Some(7);
        state.rotations.insert(
            node,
            RotationRecord {
                id: 8,
                boot_id: Uuid::from_u128(42),
                accepted_at: Tick::from_secs(10),
                deadline: Tick::from_secs(20),
                peer: PeerIdentity {
                    node,
                    incarnation: 4,
                    public_key: [2; 32],
                },
                previous_key: [3; 32],
                addresses: BTreeSet::from(["192.0.2.1".parse().unwrap()]),
            },
        );
        let mut record = encode(&state).unwrap();
        assert_eq!(decode(&record).unwrap(), state);
        for offset in 0..record.len() {
            for bit in 0..8 {
                record[offset] ^= 1 << bit;
                assert!(decode(&record).is_err(), "byte {offset}, bit {bit}");
                record[offset] ^= 1 << bit;
            }
        }
    }
}
