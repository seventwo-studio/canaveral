use super::CapabilityResult;
use canaveral_domain::ErrorCode;
use rustix::fs::{openat, statat, unlinkat, AtFlags, Mode, OFlags};
use rustix::io::Errno;
use std::{
    fs::File,
    io::{self, Read, Write},
    sync::{Arc, Mutex},
};
use uuid::Uuid;

pub(super) struct Pending<const N: usize> {
    directory: Arc<File>,
    names: [String; N],
    live: Mutex<[bool; N]>,
}

impl<const N: usize> Pending<N> {
    pub fn new(directory: Arc<File>, execution: Uuid, kind: &str) -> Arc<Self> {
        Arc::new(Self {
            directory,
            names: std::array::from_fn(|slot| name(execution, kind, slot)),
            live: Mutex::new([false; N]),
        })
    }

    pub fn check(&self) -> CapabilityResult<()> {
        let live = self.live.lock().map_err(|_| ErrorCode::Internal)?;
        self.free_slot(&live).map(|_| ())
    }

    fn free_slot(&self, live: &[bool; N]) -> CapabilityResult<usize> {
        let mut available = None;
        for (slot, name) in self.names.iter().enumerate() {
            match statat(&*self.directory, name.as_str(), AtFlags::SYMLINK_NOFOLLOW) {
                Ok(_) if live[slot] => {}
                Err(Errno::NOENT) if !live[slot] => {
                    available.get_or_insert(slot);
                }
                // A marker with no matching running attempt is an unresolved effect.
                _ => return Err(ErrorCode::CapabilityUnavailable),
            }
        }
        available.ok_or(ErrorCode::CapabilityLimitExceeded)
    }

    pub fn begin(self: &Arc<Self>, record: &[u8]) -> CapabilityResult<Attempt<N>> {
        let mut live = self.live.lock().map_err(|_| ErrorCode::Internal)?;
        let slot = self.free_slot(&live)?;
        let fd = openat(
            &*self.directory,
            self.names[slot].as_str(),
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::RUSR | Mode::WUSR,
        )
        .map_err(|_| ErrorCode::CapabilityUnavailable)?;
        let mut file = File::from(fd);
        file.write_all(record)
            .and_then(|_| file.sync_all())
            .and_then(|_| self.directory.sync_all())
            .map_err(|_| ErrorCode::CapabilityUnavailable)?;
        live[slot] = true;
        Ok(Attempt {
            pending: self.clone(),
            slot,
        })
    }
}

pub(super) struct Attempt<const N: usize> {
    pending: Arc<Pending<N>>,
    slot: usize,
}

impl<const N: usize> Attempt<N> {
    pub fn settle(self) -> CapabilityResult<()> {
        unlinkat(
            &*self.pending.directory,
            self.pending.names[self.slot].as_str(),
            AtFlags::empty(),
        )
        .map_err(|_| ErrorCode::CapabilityUnavailable)?;
        self.pending
            .directory
            .sync_all()
            .map_err(|_| ErrorCode::CapabilityUnavailable)
    }
}

impl<const N: usize> Drop for Attempt<N> {
    fn drop(&mut self) {
        if let Ok(mut live) = self.pending.live.lock() {
            live[self.slot] = false;
        }
    }
}

const MAX_RECORD: u64 = 64 * 1024;

fn name(execution: Uuid, kind: &str, slot: usize) -> String {
    format!("ssh-{execution}.{kind}-{slot}.pending")
}

/// Read every pending record of one kind without changing anything.
pub(super) fn read_all(
    directory: &File,
    execution: Uuid,
    kind: &str,
    slots: usize,
) -> io::Result<Vec<Vec<u8>>> {
    let mut records = Vec::new();
    for slot in 0..slots {
        let name = name(execution, kind, slot);
        let fd = match openat(
            directory,
            name.as_str(),
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        ) {
            Ok(fd) => fd,
            Err(Errno::NOENT) => continue,
            Err(error) => return Err(error.into()),
        };
        let file = File::from(fd);
        let metadata = file.metadata()?;
        if !metadata.is_file() || metadata.len() > MAX_RECORD {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let mut record = Vec::new();
        file.take(MAX_RECORD).read_to_end(&mut record)?;
        records.push(record);
    }
    Ok(records)
}

/// Remove every pending record of one kind. The caller syncs the directory.
pub(super) fn remove_all(
    directory: &File,
    execution: Uuid,
    kind: &str,
    slots: usize,
) -> io::Result<()> {
    for slot in 0..slots {
        match unlinkat(
            directory,
            name(execution, kind, slot).as_str(),
            AtFlags::empty(),
        ) {
            Ok(()) | Err(Errno::NOENT) => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}
