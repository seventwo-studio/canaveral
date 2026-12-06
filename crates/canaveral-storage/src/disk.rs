use crate::{Error, Refusal, Usage};
use rustix::fs::{self, FileType, FlockOperation, Mode, OFlags, XattrFlags};
use rustix::io::Errno;
use serde::{Deserialize, Serialize};
use std::fs::{File, Metadata};
use std::io::{Read, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};
use uuid::Uuid;

pub(super) const JOURNAL: &str = ".volumes";
const LOCK: &str = ".volumes.lock";
pub(super) const MARKER: &str = "user.canaveral.volume-v1";

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(super) struct FileId {
    device: u64,
    inode: u64,
}

impl From<&Metadata> for FileId {
    fn from(metadata: &Metadata) -> Self {
        Self {
            device: metadata.dev(),
            inode: metadata.ino(),
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(super) struct Binding {
    pub(super) file: FileId,
    nonce: Uuid,
}

fn private(metadata: &Metadata, mode: u32) -> bool {
    metadata.uid() == rustix::process::geteuid().as_raw() && metadata.mode() & 0o7777 == mode
}

fn valid_file(file: &File, metadata: &Metadata) -> Result<bool, Error> {
    Ok(metadata.is_file()
        && private(metadata, 0o600)
        && metadata.nlink() == 1
        && !extended_acl(file)?)
}

#[cfg(target_os = "linux")]
fn extended_acl(_: &File) -> Result<bool, Error> {
    // The zero group class masks named users and groups in a POSIX ACL.
    Ok(false)
}

#[cfg(target_os = "macos")]
fn extended_acl(file: &File) -> Result<bool, Error> {
    use std::ffi::{c_int, c_void};
    use std::os::fd::AsRawFd;

    const ACL_TYPE_EXTENDED: c_int = 0x100;
    extern "C" {
        fn acl_get_fd_np(fd: c_int, kind: c_int) -> *mut c_void;
        fn acl_free(acl: *mut c_void) -> c_int;
    }

    // Darwin ACL grants can bypass Unix mode bits. There is no rustix
    // wrapper for this descriptor-relative check. The File keeps fd valid.
    let acl = unsafe { acl_get_fd_np(file.as_raw_fd(), ACL_TYPE_EXTENDED) };
    if acl.is_null() {
        let error = std::io::Error::last_os_error();
        return match error.kind() {
            std::io::ErrorKind::NotFound => Ok(false), // No extended ACL.
            _ => Err(error.into()),
        };
    }
    // The nonnull ACL is allocated by acl_get_fd_np and released once.
    if unsafe { acl_free(acl) } == 0 {
        Ok(true)
    } else {
        Err(std::io::Error::last_os_error().into())
    }
}

pub(super) struct Root {
    pub(super) directory: File,
    pub(super) path: PathBuf,
    pub(super) id: FileId,
}

impl Root {
    pub(super) fn open(path: &Path) -> Result<Self, Error> {
        let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let mut components = path.components();
        if components.next() != Some(Component::RootDir) {
            return Err(Error::PrivateRoot);
        }
        let mut directory = fs::open("/", flags, Mode::empty())?;
        let mut path = PathBuf::from("/");
        for component in components {
            let Component::Normal(name) = component else {
                return Err(Error::PrivateRoot);
            };
            directory =
                fs::openat(&directory, name, flags, Mode::empty()).map_err(
                    |error| match error {
                        Errno::LOOP | Errno::NOTDIR => Error::PrivateRoot,
                        _ => error.into(),
                    },
                )?;
            path.push(name);
        }
        let directory = File::from(directory);
        let attributes = directory.metadata()?;
        if path == Path::new("/") || !private(&attributes, 0o700) || extended_acl(&directory)? {
            return Err(Error::PrivateRoot);
        }
        Ok(Self {
            directory,
            path,
            id: FileId::from(&attributes),
        })
    }

    pub(super) fn lock(&self) -> Result<File, Error> {
        if Self::open(&self.path)?.id != self.id {
            return Err(Error::PrivateRoot);
        }
        let lock = match self.open_file(LOCK, OFlags::RDWR | OFlags::CREATE | OFlags::EXCL) {
            Ok(lock) => {
                fs::fchmod(&lock, Mode::RUSR | Mode::WUSR)?;
                lock
            }
            Err(Errno::EXIST) => self.open_file(LOCK, OFlags::RDWR)?,
            Err(error) => return Err(error.into()),
        };
        if !valid_file(&lock, &lock.metadata()?)? {
            return Err(Error::PrivateRoot);
        }
        if !try_exclusive(&lock)? {
            return Err(Error::Busy);
        }
        Ok(lock)
    }

    fn open_file(&self, name: &str, flags: OFlags) -> Result<File, Errno> {
        fs::openat(
            &self.directory,
            name,
            flags | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
            Mode::RUSR | Mode::WUSR,
        )
        .map(File::from)
    }

    pub(super) fn data(
        &self,
        name: &str,
        binding: Binding,
    ) -> Result<Result<File, Refusal>, Error> {
        // Inspect the directory entry without opening devices or FIFOs. The
        // subsequent descriptor checks also cover replacement after this read.
        match fs::statat(&self.directory, name, fs::AtFlags::SYMLINK_NOFOLLOW) {
            Ok(stat) if FileType::from_raw_mode(stat.st_mode) == FileType::RegularFile => {}
            Ok(_) => return Ok(Err(Refusal::Ownership)),
            Err(Errno::NOENT) => return Ok(Err(Refusal::Missing)),
            Err(error) => return Err(error.into()),
        }
        let file = match self.open_file(name, OFlags::RDWR) {
            Ok(file) => file,
            Err(Errno::NOENT) => return Ok(Err(Refusal::Missing)),
            Err(Errno::LOOP | Errno::ACCESS) => return Ok(Err(Refusal::Ownership)),
            Err(error) => return Err(error.into()),
        };
        let metadata = file.metadata()?;
        if !valid_file(&file, &metadata)? || FileId::from(&metadata) != binding.file {
            return Ok(Err(Refusal::Ownership));
        }
        let mut marker = [0; 16];
        match fs::fgetxattr(&file, MARKER, &mut marker[..]) {
            Ok(16) if &marker == binding.nonce.as_bytes() => Ok(Ok(file)),
            Ok(_) | Err(Errno::RANGE) => Ok(Err(Refusal::Ownership)),
            #[cfg(target_os = "macos")]
            Err(Errno::NOATTR) => Ok(Err(Refusal::Ownership)),
            #[cfg(target_os = "linux")]
            Err(Errno::NODATA) => Ok(Err(Refusal::Ownership)),
            Err(error) => Err(error.into()),
        }
    }

    pub(super) fn create_volume(&self, name: &str) -> Result<Binding, Error> {
        let file = self.open_file(name, OFlags::RDWR | OFlags::CREATE | OFlags::EXCL)?;
        fs::fchmod(&file, Mode::RUSR | Mode::WUSR)?;
        let metadata = file.metadata()?;
        let nonce = Uuid::new_v4();
        fs::fsetxattr(&file, MARKER, nonce.as_bytes(), XattrFlags::CREATE)?;
        full_sync(&file)?;
        self.directory.sync_all()?;
        Ok(Binding {
            file: FileId::from(&metadata),
            nonce,
        })
    }

    pub(super) fn remove(&self, name: &str) -> Result<(), Error> {
        fs::unlinkat(&self.directory, name, fs::AtFlags::empty())?;
        Ok(())
    }

    pub(super) fn read_journal(&self, cap: usize) -> Result<Option<Vec<u8>>, Error> {
        let file = match self.open_file(JOURNAL, OFlags::RDONLY) {
            Ok(file) => file,
            Err(Errno::NOENT) => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        if !valid_file(&file, &file.metadata()?)? {
            return Err(Error::Journal);
        }
        let mut bytes = Vec::new();
        file.take(cap as u64 + 1).read_to_end(&mut bytes)?;
        if bytes.len() > cap {
            return Err(Error::Journal);
        }
        Ok(Some(bytes))
    }

    pub(super) fn publish(
        &self,
        bytes: &[u8],
        mut boundary: impl FnMut(super::local::Boundary) -> Result<(), Error>,
    ) -> Result<(), Error> {
        use super::local::Boundary;
        let staging = format!(".pending-{}", Uuid::new_v4());
        let mut file = self.open_file(&staging, OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL)?;
        fs::fchmod(&file, Mode::RUSR | Mode::WUSR)?;
        file.write_all(bytes)?;
        full_sync(&file)?;
        boundary(Boundary::JournalStaged)?;
        fs::renameat(&self.directory, &staging, &self.directory, JOURNAL)?;
        boundary(Boundary::JournalRenamed)?;
        self.directory.sync_all()?;
        boundary(Boundary::JournalDurable)
    }

    pub(super) fn scan(&self, max_entries: usize) -> Result<Vec<Vec<u8>>, Error> {
        let mut names = Vec::new();
        for entry in fs::Dir::read_from(&self.directory)? {
            let entry = entry?;
            let name = entry.file_name().to_bytes();
            if name == b"."
                || name == b".."
                || name == JOURNAL.as_bytes()
                || name == LOCK.as_bytes()
            {
                continue;
            }
            if names.len() == max_entries {
                return Err(Error::DirectoryLimit);
            }
            names.push(name.to_vec());
        }
        names.sort_unstable();
        Ok(names)
    }
}

pub(super) fn full_sync(file: &File) -> Result<(), Error> {
    #[cfg(target_os = "macos")]
    fs::fcntl_fullfsync(file)?;
    #[cfg(target_os = "linux")]
    file.sync_all()?;
    Ok(())
}

pub(super) fn try_exclusive(file: &File) -> Result<bool, Error> {
    match fs::flock(file, FlockOperation::NonBlockingLockExclusive) {
        Ok(()) => Ok(true),
        Err(Errno::WOULDBLOCK) => Ok(false),
        Err(error) => Err(error.into()),
    }
}

pub(super) fn usage(file: &File) -> Result<Usage, Error> {
    let attributes = file.metadata()?;
    Ok(Usage {
        logical: attributes.len(),
        allocated: attributes.blocks().checked_mul(512).ok_or(Error::Journal)?,
    })
}

pub(super) fn owned_attachment(file: &File, binding: Binding) -> Result<bool, Error> {
    let attributes = file.metadata()?;
    Ok(valid_file(file, &attributes)? && FileId::from(&attributes) == binding.file)
}
