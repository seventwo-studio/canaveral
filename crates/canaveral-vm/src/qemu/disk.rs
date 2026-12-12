use super::wire::BootInstant;
pub(super) use crate::qemu_owner::BaseStamp;
use rustix::{
    fs::{flock, FlockOperation, OFlags},
    process::geteuid,
};
use serde::{de::DeserializeOwned, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Seek},
    os::fd::AsRawFd,
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::Path,
};
use tempfile::NamedTempFile;
use uuid::Uuid;

pub(super) fn private_directory(path: &Path) -> io::Result<()> {
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.is_dir() || metadata.uid() != geteuid().as_raw() || metadata.mode() & 0o077 != 0 {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(())
}

/// A held instance or pool lock, released on drop.
#[derive(Debug)]
pub(super) struct Lock(File);

impl Drop for Lock {
    fn drop(&mut self) {
        // A spawn holds a copy of the open file description between fork and exec,
        // before close_range runs. Closing only this descriptor would leave the
        // flock held.
        let _ = flock(&self.0, FlockOperation::Unlock);
    }
}

pub(super) fn lock(root: &Path, id: Uuid, deadline: BootInstant) -> io::Result<Lock> {
    let path = root.join(format!(".lock-{:02x}", id.as_bytes()[0]));
    lock_path(&path, deadline)
}

pub(super) fn lock_path(path: &Path, deadline: BootInstant) -> io::Result<Lock> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(OFlags::NOFOLLOW.bits() as i32)
        .open(path)?;
    loop {
        match flock(&file, FlockOperation::NonBlockingLockExclusive) {
            Ok(()) => return Ok(Lock(file)),
            Err(rustix::io::Errno::AGAIN | rustix::io::Errno::INTR) if !deadline.expired() => {
                deadline.sleep_slice();
            }
            Err(rustix::io::Errno::AGAIN | rustix::io::Errno::INTR) => {
                return Err(io::ErrorKind::TimedOut.into());
            }
            Err(error) => return Err(error.into()),
        }
    }
}

pub(super) fn read<T: DeserializeOwned>(path: &Path) -> io::Result<T> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(OFlags::NOFOLLOW.bits() as i32)
        .open(path)?;
    Ok(serde_json::from_reader(file)?)
}

pub(super) fn write<T: Serialize>(path: &Path, value: &T) -> io::Result<()> {
    let dir = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
    let mut temporary = NamedTempFile::new_in(dir)?;
    serde_json::to_writer(&mut temporary, value)?;
    temporary.as_file().sync_all()?;
    temporary.persist(path)?;
    sync(dir)
}

pub(super) fn sync(path: &Path) -> io::Result<()> {
    File::open(path)?.sync_all()
}

impl BaseStamp {
    pub(super) fn read(file: &File) -> io::Result<Self> {
        let metadata = file.metadata()?;
        if !metadata.is_file() || metadata.mode() & 0o222 != 0 {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        Ok(Self {
            device: metadata.dev(),
            inode: metadata.ino(),
            size: metadata.size(),
            modified: (metadata.mtime(), metadata.mtime_nsec()),
            changed: (metadata.ctime(), metadata.ctime_nsec()),
        })
    }

    pub(super) fn verify(self, file: &File) -> io::Result<()> {
        if Self::read(file)? == self {
            Ok(())
        } else {
            Err(io::ErrorKind::InvalidData.into())
        }
    }
}

pub(super) fn open_base(
    path: &Path,
    sha256: &[u8; 32],
    cached: Option<BaseStamp>,
    instance_directory: &Path,
) -> io::Result<(File, BaseStamp)> {
    let mut file = File::open(path)?;
    if file.as_raw_fd() < 3 {
        file = rustix::io::fcntl_dupfd_cloexec(&file, 3)?.into();
    }
    let stamp = BaseStamp::read(&file)?;
    if cached != Some(stamp) {
        #[cfg(not(feature = "testing"))]
        let _ = instance_directory;
        #[cfg(feature = "testing")]
        {
            if instance_directory.join("fixture-deny-hash").exists() {
                return Err(io::ErrorKind::Other.into());
            }
            if instance_directory.join("fixture-block-hash").exists() {
                fs::write(instance_directory.join("fixture-hashing"), b"")?;
                let deadline = BootInstant::after(std::time::Duration::from_secs(8));
                while instance_directory.join("fixture-block-hash").exists() {
                    if deadline.expired() {
                        return Err(io::ErrorKind::TimedOut.into());
                    }
                    deadline.sleep_slice();
                }
            }
        }
        let mut hasher = Sha256::new();
        io::copy(&mut file, &mut hasher)?;
        let actual: [u8; 32] = hasher.finalize().into();
        if actual != *sha256 {
            return Err(io::ErrorKind::InvalidData.into());
        }
        stamp.verify(&file)?;
        file.rewind()?;
    }
    Ok((file, stamp))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dropping_a_lock_releases_an_inherited_description() {
        let root = tempfile::tempdir().unwrap();
        let id = Uuid::from_u128(7);
        let held = lock(root.path(), id, BootInstant::now()).unwrap();
        assert_eq!(
            lock(root.path(), id, BootInstant::now())
                .unwrap_err()
                .kind(),
            io::ErrorKind::TimedOut
        );
        // Like a spawn before exec, a duplicate keeps the same open file
        // description alive after the driver's descriptor is closed.
        let inherited = held.0.try_clone().unwrap();
        drop(held);
        lock(root.path(), id, BootInstant::now()).unwrap();
        drop(inherited);
    }
}
