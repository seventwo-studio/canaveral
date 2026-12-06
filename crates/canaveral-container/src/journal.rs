use crate::Error;
use rustix::fs::{self, FlockOperation, Mode, OFlags, XattrFlags};
use rustix::io::Errno;
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs::File;
use std::io::{Read, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path};
use uuid::Uuid;

const MAGIC: &[u8] = b"CNVREPL2";
pub(crate) const NAME: &str = ".replicas";
const STAGING: &str = ".replicas-next";
const ANCHOR: &str = "user.canaveral.replica-v2";
const LIMIT: usize = 64 * 1024 * 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Boundary {
    FileFlushed,
    StageDirectoryFlushed,
    WatermarkFlushed,
    Renamed,
    PublicationFlushed,
    Dispatch,
}

#[derive(Deserialize, Serialize)]
struct Anchor {
    root: Uuid,
    device: u64,
    inode: u64,
    digest: [u8; 32],
    initializing: bool,
}

pub(crate) struct Journal {
    directory: File,
    lock: File,
    anchor: Option<Anchor>,
    failed: bool,
    #[cfg(test)]
    pub(crate) cut: Option<usize>,
    #[cfg(test)]
    pub(crate) trace: Vec<Boundary>,
}

fn private(file: &File, mask: u32) -> Result<bool, Error> {
    let attributes = file.metadata()?;
    Ok(attributes.uid() == rustix::process::geteuid().as_raw()
        && attributes.mode() & 0o7777 == mask
        && !extended_acl(file)?)
}

#[cfg(target_os = "linux")]
fn extended_acl(_: &File) -> Result<bool, Error> {
    // Owner-only mode masks POSIX ACL grants to other users.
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

    // Darwin extended ACLs can grant access despite 0700 or 0600 mode.
    // The File owns the live descriptor and acl_free releases the result.
    let acl = unsafe { acl_get_fd_np(file.as_raw_fd(), ACL_TYPE_EXTENDED) };
    if acl.is_null() {
        let error = std::io::Error::last_os_error();
        if error.kind() == std::io::ErrorKind::NotFound {
            Ok(false)
        } else {
            Err(error.into())
        }
    } else if unsafe { acl_free(acl) } == 0 {
        Ok(true)
    } else {
        Err(std::io::Error::last_os_error().into())
    }
}

#[cfg(target_os = "linux")]
fn local_directory(directory: &File) -> bool {
    fs::fstatfs(directory).is_ok_and(|stat| {
        // ext2/3/4, XFS and Btrfs.
        matches!(stat.f_type as u32, 0x0000_ef53 | 0x5846_5342 | 0x9123_683e)
    })
}

#[cfg(target_os = "macos")]
fn local_directory(directory: &File) -> bool {
    const LOCAL: u32 = 0x0000_1000;
    const IGNORE_OWNERSHIP: u32 = 0x0020_0000;
    fs::fstatfs(directory).is_ok_and(|stat| stat.f_flags & (LOCAL | IGNORE_OWNERSHIP) == LOCAL)
}

fn private_file(file: &File) -> Result<bool, Error> {
    let attributes = file.metadata()?;
    Ok(attributes.is_file() && attributes.nlink() == 1 && private(file, 0o600)?)
}

fn full_sync(file: &File) -> Result<(), Error> {
    #[cfg(target_os = "linux")]
    file.sync_all()?;
    #[cfg(target_os = "macos")]
    fs::fcntl_fullfsync(file)?;
    Ok(())
}

impl Journal {
    pub(crate) fn open(path: &Path) -> Result<Self, Error> {
        let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let mut components = path.components();
        if path == Path::new("/") || components.next() != Some(Component::RootDir) {
            return Err(Error::PrivateDirectory);
        }
        let mut directory = fs::open("/", flags, Mode::empty())?;
        for component in components {
            let Component::Normal(name) = component else {
                return Err(Error::PrivateDirectory);
            };
            directory = fs::openat(directory, name, flags, Mode::empty())?;
        }
        let directory = File::from(directory);
        if !private(&directory, 0o700)? || !local_directory(&directory) {
            return Err(Error::PrivateDirectory);
        }
        let flags = OFlags::RDWR | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
        let lock = match fs::openat(
            &directory,
            ".lock",
            flags | OFlags::CREATE | OFlags::EXCL,
            Mode::RUSR | Mode::WUSR,
        ) {
            Ok(lock) => {
                fs::fchmod(&lock, Mode::RUSR | Mode::WUSR)?;
                lock
            }
            Err(Errno::EXIST) => fs::openat(&directory, ".lock", flags, Mode::empty())?,
            Err(error) => return Err(error.into()),
        };
        let lock = File::from(lock);
        if !private_file(&lock)? {
            return Err(Error::PrivateDirectory);
        }
        fs::flock(&lock, FlockOperation::NonBlockingLockExclusive)?;
        let named = File::from(fs::openat(&directory, ".lock", flags, Mode::empty())?);
        let attributes = lock.metadata()?;
        let named_attributes = named.metadata()?;
        if !private_file(&named)?
            || (attributes.dev(), attributes.ino())
                != (named_attributes.dev(), named_attributes.ino())
        {
            return Err(Error::PrivateDirectory);
        }
        let mut buffer = [0; 1024];
        let anchor: Option<Anchor> = match fs::fgetxattr(&directory, ANCHOR, &mut buffer[..]) {
            Ok(length) => {
                Some(serde_json::from_slice(&buffer[..length]).map_err(|_| Error::Journal)?)
            }
            #[cfg(target_os = "macos")]
            Err(Errno::NOATTR) => None,
            #[cfg(target_os = "linux")]
            Err(Errno::NODATA) => None,
            Err(error) => return Err(error.into()),
        };
        if anchor.as_ref().is_some_and(|anchor| {
            (anchor.device, anchor.inode) != (attributes.dev(), attributes.ino())
        }) {
            return Err(Error::Journal);
        }
        Ok(Self {
            directory,
            lock,
            anchor,
            failed: false,
            #[cfg(test)]
            cut: None,
            #[cfg(test)]
            trace: Vec::new(),
        })
    }

    pub(crate) fn root(&self) -> Result<Uuid, Error> {
        Ok(self.anchor.as_ref().ok_or(Error::Journal)?.root)
    }

    fn read(&self, name: &str) -> Result<Option<Vec<u8>>, Error> {
        let flags = OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK;
        let file = match fs::openat(&self.directory, name, flags, Mode::empty()) {
            Ok(file) => File::from(file),
            Err(Errno::NOENT) => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        if !private_file(&file)? {
            return Err(Error::Journal);
        }
        let mut bytes = Vec::new();
        file.take(LIMIT as u64 + 1).read_to_end(&mut bytes)?;
        if bytes.len() > LIMIT {
            return Err(Error::Journal);
        }
        Ok(Some(bytes))
    }

    pub(crate) fn load<T: Default + DeserializeOwned + Serialize>(&mut self) -> Result<T, Error> {
        let current = self.read(NAME)?;
        let Some(anchor) = &self.anchor else {
            if current.is_some() {
                return Err(Error::Journal);
            }
            let initial = T::default();
            self.store(&initial)?;
            return Ok(initial);
        };
        if current.is_none() && !anchor.initializing {
            return Err(Error::Journal);
        }
        let bytes = match current {
            Some(bytes) if digest(&bytes) == anchor.digest => bytes,
            _ => {
                let staged = self.read(STAGING)?.ok_or(Error::Journal)?;
                if digest(&staged) != anchor.digest {
                    return Err(Error::Journal);
                }
                self.rename()?;
                staged
            }
        };
        self.sync_directory(Boundary::PublicationFlushed)?;
        if self
            .anchor
            .as_ref()
            .is_some_and(|anchor| anchor.initializing)
        {
            self.anchor.as_mut().ok_or(Error::Journal)?.initializing = false;
            self.pin()?;
        }
        let payload = bytes
            .strip_prefix(MAGIC)
            .and_then(|bytes| bytes.split_at_checked(32))
            .ok_or(Error::Journal)?;
        if payload.0 != digest(payload.1) {
            return Err(Error::Journal);
        }
        serde_json::from_slice(payload.1).map_err(|_| Error::Journal)
    }

    pub(crate) fn healthy(&self) -> Result<(), Error> {
        if self.failed {
            Err(Error::Journal)
        } else {
            Ok(())
        }
    }

    pub(crate) fn store(&mut self, data: &impl Serialize) -> Result<(), Error> {
        self.healthy()?;
        let result = self.publish(data);
        self.failed = result.is_err();
        result
    }

    fn publish(&mut self, data: &impl Serialize) -> Result<(), Error> {
        let payload = serde_json::to_vec(data).map_err(|_| Error::Journal)?;
        if payload.len() + MAGIC.len() + 32 > LIMIT || !private(&self.directory, 0o700)? {
            return Err(Error::Journal);
        }
        let flags = OFlags::WRONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK;
        let mut staged = match fs::openat(
            &self.directory,
            STAGING,
            flags | OFlags::CREATE | OFlags::EXCL,
            Mode::RUSR | Mode::WUSR,
        ) {
            Ok(file) => {
                fs::fchmod(&file, Mode::RUSR | Mode::WUSR)?;
                File::from(file)
            }
            Err(Errno::EXIST) => {
                File::from(fs::openat(&self.directory, STAGING, flags, Mode::empty())?)
            }
            Err(error) => return Err(error.into()),
        };
        if !private_file(&staged)? {
            return Err(Error::Journal);
        }
        let mut bytes = Vec::with_capacity(MAGIC.len() + 32 + payload.len());
        bytes.extend(MAGIC);
        bytes.extend(digest(&payload));
        bytes.extend(payload);
        staged.set_len(0)?;
        staged.write_all(&bytes)?;
        self.sync_file(&staged)?;
        self.sync_directory(Boundary::StageDirectoryFlushed)?;
        let attributes = self.lock.metadata()?;
        let initializing = self.anchor.is_none();
        let root = self
            .anchor
            .as_ref()
            .map_or_else(Uuid::new_v4, |anchor| anchor.root);
        self.anchor = Some(Anchor {
            root,
            device: attributes.dev(),
            inode: attributes.ino(),
            digest: digest(&bytes),
            initializing,
        });
        self.pin()?;
        self.rename()?;
        self.sync_directory(Boundary::PublicationFlushed)?;
        if initializing {
            self.anchor.as_mut().ok_or(Error::Journal)?.initializing = false;
            self.pin()?;
        }
        Ok(())
    }

    fn pin(&mut self) -> Result<(), Error> {
        let anchor = serde_json::to_vec(self.anchor.as_ref().ok_or(Error::Journal)?)
            .map_err(|_| Error::Journal)?;
        fs::fsetxattr(&self.directory, ANCHOR, &anchor, XattrFlags::empty())?;
        self.sync_directory(Boundary::WatermarkFlushed)
    }

    fn rename(&mut self) -> Result<(), Error> {
        fs::renameat(&self.directory, STAGING, &self.directory, NAME)?;
        self.boundary(Boundary::Renamed)
    }

    fn sync_file(&mut self, file: &File) -> Result<(), Error> {
        full_sync(file)?;
        self.boundary(Boundary::FileFlushed)
    }

    fn sync_directory(&mut self, boundary: Boundary) -> Result<(), Error> {
        self.directory.sync_all()?;
        self.boundary(boundary)
    }

    pub(crate) fn boundary(&mut self, boundary: Boundary) -> Result<(), Error> {
        #[cfg(test)]
        {
            self.trace.push(boundary);
            if let Some(next) = self.cut.as_mut() {
                if *next == 0 {
                    self.cut = None;
                    self.failed = true;
                    return Err(std::io::Error::from(std::io::ErrorKind::Interrupted).into());
                }
                *next -= 1;
            }
        }
        let _ = boundary;
        Ok(())
    }
}

impl Drop for Journal {
    fn drop(&mut self) {
        let _ = fs::flock(&self.lock, FlockOperation::Unlock);
    }
}

fn digest(bytes: &[u8]) -> [u8; 32] {
    Sha256::digest(bytes).into()
}
