use crate::{Digest, Error};
use rustix::fs::{self, AtFlags, FileType, FlockOperation, Mode, OFlags, RenameFlags, XattrFlags};
use rustix::io::Errno;
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::ffi::{OsStr, OsString};
use std::fs::{File, Metadata};
use std::io::{Read, Write};
use std::os::unix::{ffi::OsStrExt, fs::MetadataExt};
use std::path::{Component, Path, PathBuf};
use uuid::Uuid;

pub(crate) const JOURNAL: &str = ".images";
const LOCK: &str = ".images.lock";
const WATERMARK: &str = "user.canaveral.image-root-v1";
const OWNER: &str = "user.canaveral.image-file-v1";
const STAGE: &str = ".image-stage-";
const MAX_NAMES: usize = 32768;
pub(crate) const CHECKPOINT_BYTES: usize = 16 << 20;
const PRIVATE: Mode = Mode::from_bits_truncate(0o600);

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
struct FileId {
    device: u64,
    inode: u64,
}

impl From<&Metadata> for FileId {
    fn from(meta: &Metadata) -> Self {
        Self {
            device: meta.dev(),
            inode: meta.ino(),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(crate) struct Binding {
    root: Uuid,
    nonce: Uuid,
    file: FileId,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(crate) struct Mark {
    root: Uuid,
    directory: FileId,
    lock: FileId,
    pub(crate) digest: Digest,
    stage: Uuid,
}

pub(crate) struct Disk {
    pub(crate) path: PathBuf,
    directory: File,
    id: FileId,
    lock: File,
    lock_id: FileId,
    pub(crate) root: Uuid,
}

fn private(meta: &Metadata, mode: u32) -> bool {
    meta.uid() == rustix::process::geteuid().as_raw() && meta.mode() & 0o7777 == mode
}

#[cfg(target_os = "linux")]
fn extended_acl(_: &File) -> Result<bool, Error> {
    // The zero group bits mask access granted by POSIX ACLs.
    Ok(false)
}

#[cfg(target_os = "macos")]
fn extended_acl(file: &File) -> Result<bool, Error> {
    use std::ffi::{c_int, c_void};
    use std::os::fd::AsRawFd;

    extern "C" {
        fn acl_get_fd_np(fd: c_int, kind: c_int) -> *mut c_void;
        fn acl_free(acl: *mut c_void) -> c_int;
    }

    // Darwin ACLs can grant access despite 0600/0700. The open File owns
    // this descriptor throughout the call. Free any allocated ACL once.
    let acl = unsafe { acl_get_fd_np(file.as_raw_fd(), 0x100) };
    if acl.is_null() {
        return match std::io::Error::last_os_error().kind() {
            std::io::ErrorKind::NotFound => Ok(false),
            _ => Err(Error::Io),
        };
    }
    if unsafe { acl_free(acl) } == 0 {
        Ok(true)
    } else {
        Err(Error::Io)
    }
}

fn local_filesystem(file: &File) -> bool {
    let Ok(stat) = fs::fstatfs(file) else {
        return false;
    };
    #[cfg(target_os = "linux")]
    #[allow(clippy::unnecessary_cast)] // f_type is signed on some targets.
    {
        matches!(stat.f_type as u64, 0xef53 | 0x5846_5342 | 0x9123_683e)
    }
    #[cfg(target_os = "macos")]
    {
        let kind: Vec<_> = stat
            .f_fstypename
            .iter()
            .take_while(|byte| **byte != 0)
            .map(|byte| *byte as u8)
            .collect();
        matches!(kind.as_slice(), b"apfs" | b"hfs")
            && stat.f_flags & 0x1000 != 0
            && stat.f_flags & 0x0020_0000 == 0
    }
}

fn directory(path: &Path) -> Result<File, Error> {
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let mut parts = path.components();
    if parts.next() != Some(Component::RootDir) || path == Path::new("/") {
        return Err(Error::PrivateRoot);
    }
    let mut current = fs::open("/", flags, Mode::empty())?;
    for part in parts {
        let Component::Normal(name) = part else {
            return Err(Error::PrivateRoot);
        };
        current =
            fs::openat(&current, name, flags, Mode::empty()).map_err(|_| Error::PrivateRoot)?;
    }
    let current = File::from(current);
    if !local_filesystem(&current) {
        return Err(Error::UnsupportedFilesystem);
    }
    if !private(&current.metadata()?, 0o700) || extended_acl(&current)? {
        return Err(Error::PrivateRoot);
    }
    Ok(current)
}

fn valid_file(file: &File) -> Result<bool, Error> {
    let meta = file.metadata()?;
    Ok(meta.is_file() && private(&meta, 0o600) && meta.nlink() == 1 && !extended_acl(file)?)
}

fn attr<T: DeserializeOwned>(file: &File, name: &str) -> Result<Option<T>, Error> {
    let mut bytes = [0; 4096];
    match fs::fgetxattr(file, name, &mut bytes[..]) {
        Ok(len) => serde_json::from_slice(&bytes[..len])
            .map(Some)
            .map_err(|_| Error::Journal),
        #[cfg(target_os = "macos")]
        Err(Errno::NOATTR) => Ok(None),
        #[cfg(target_os = "linux")]
        Err(Errno::NODATA) => Ok(None),
        Err(Errno::RANGE) => Err(Error::Journal),
        Err(error) => Err(error.into()),
    }
}

fn set_attr<T: Serialize>(
    file: &File,
    name: &str,
    value: T,
    flags: XattrFlags,
) -> Result<(), Error> {
    let bytes = serde_json::to_vec(&value).map_err(|_| Error::Journal)?;
    fs::fsetxattr(file, name, &bytes, flags)?;
    Ok(())
}

pub(crate) fn flush(file: &File) -> Result<(), Error> {
    #[cfg(target_os = "macos")]
    fs::fcntl_fullfsync(file)?;
    #[cfg(target_os = "linux")]
    file.sync_all()?;
    Ok(())
}

pub(crate) fn take_lock(file: &File, kind: FlockOperation) -> Result<(), Error> {
    fs::flock(file, kind).map_err(|error| {
        if error == Errno::WOULDBLOCK {
            Error::Busy
        } else {
            error.into()
        }
    })
}

pub(crate) fn stage_name(nonce: Uuid) -> String {
    format!("{STAGE}{nonce}")
}

fn file_at(dir: &File, name: &OsStr, flags: OFlags) -> Result<File, Errno> {
    fs::openat(
        dir,
        name,
        flags | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        PRIVATE,
    )
    .map(File::from)
}

impl Disk {
    pub(crate) fn acquire(path: &Path, create: bool) -> Result<(Self, Option<Mark>), Error> {
        let directory = directory(path)?;
        let id = FileId::from(&directory.metadata()?);
        let mark: Option<Mark> = attr(&directory, WATERMARK)?;
        if create == mark.is_some() {
            return Err(if create {
                Error::PrivateRoot
            } else {
                Error::JournalBehind
            });
        }
        if create && !Self::scan_names(&directory, 1)?.is_empty() {
            return Err(Error::PrivateRoot);
        }
        let lock_flags = if create {
            OFlags::RDWR | OFlags::CREATE | OFlags::EXCL
        } else {
            OFlags::RDWR
        };
        let lock =
            file_at(&directory, OsStr::new(LOCK), lock_flags).map_err(|_| Error::PrivateRoot)?;
        if create {
            fs::fchmod(&lock, PRIVATE)?;
        }
        if !valid_file(&lock)? {
            return Err(Error::PrivateRoot);
        }
        take_lock(&lock, FlockOperation::NonBlockingLockExclusive)?;
        let lock_id = FileId::from(&lock.metadata()?);
        let disk = Self {
            path: path.to_path_buf(),
            directory,
            id,
            lock,
            lock_id,
            root: mark.map_or_else(Uuid::new_v4, |mark| mark.root),
        };
        disk.check(mark)?;
        if create && !disk.scan()?.is_empty() {
            return Err(Error::PrivateRoot);
        }
        Ok((disk, mark))
    }

    pub(crate) fn check(&self, current: Option<Mark>) -> Result<(), Error> {
        if FileId::from(&directory(&self.path)?.metadata()?) != self.id {
            return Err(Error::PrivateRoot);
        }
        let lock = self.regular(OsStr::new(LOCK))?.ok_or(Error::PrivateRoot)?;
        if !valid_file(&lock)? || FileId::from(&lock.metadata()?) != self.lock_id {
            return Err(Error::PrivateRoot);
        }
        if attr::<Mark>(&self.directory, WATERMARK)? != current
            || current.is_some_and(|mark| {
                mark.root != self.root || mark.directory != self.id || mark.lock != self.lock_id
            })
        {
            return Err(Error::JournalBehind);
        }
        Ok(())
    }

    pub(crate) fn exists(&self, name: &str) -> Result<bool, Error> {
        match fs::statat(&self.directory, name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(_) => Ok(true),
            Err(Errno::NOENT) => Ok(false),
            Err(error) => Err(error.into()),
        }
    }

    pub(crate) fn expose(&self, name: &str) -> Result<PathBuf, Error> {
        let owner = rustix::process::geteuid().as_raw();
        for ancestor in self.path.ancestors().skip(1) {
            let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
            let file = File::from(fs::open(ancestor, flags, Mode::empty())?);
            let meta = file.metadata()?;
            if !matches!(meta.uid(), 0) && meta.uid() != owner
                || (meta.mode() & 0o022 != 0 && meta.mode() & 0o1000 == 0)
                || extended_acl(&file)?
            {
                return Err(Error::PrivateRoot);
            }
        }
        Ok(self.path.join(name))
    }

    fn regular(&self, name: &OsStr) -> Result<Option<File>, Error> {
        match fs::statat(&self.directory, name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(stat) if FileType::from_raw_mode(stat.st_mode) == FileType::RegularFile => {}
            Ok(_) => return Err(Error::Unowned),
            Err(Errno::NOENT) => return Ok(None),
            Err(error) => return Err(error.into()),
        }
        match file_at(&self.directory, name, OFlags::RDONLY) {
            Ok(file) => Ok(Some(file)),
            Err(Errno::NOENT) => Ok(None),
            Err(Errno::LOOP | Errno::ACCESS) => Err(Error::Unowned),
            Err(error) => Err(error.into()),
        }
    }

    fn owner(&self, file: &File) -> Result<Binding, Error> {
        if !valid_file(file)? {
            return Err(Error::Unowned);
        }
        let binding = attr::<Binding>(file, OWNER)
            .map_err(|error| match error {
                Error::Journal => Error::Unowned,
                error => error,
            })?
            .ok_or(Error::Unowned)?;
        if binding.root != self.root || binding.file != FileId::from(&file.metadata()?) {
            return Err(Error::Unowned);
        }
        Ok(binding)
    }

    pub(crate) fn owned(&self, name: &str, binding: Binding) -> Result<Option<File>, Error> {
        let Some(file) = self.regular(OsStr::new(name))? else {
            return Ok(None);
        };
        if self.owner(&file)? != binding {
            return Err(Error::Unowned);
        }
        Ok(Some(file))
    }

    pub(crate) fn staging(&self, nonce: Uuid) -> Result<Option<File>, Error> {
        let Some(file) = self.regular(OsStr::new(&stage_name(nonce)))? else {
            return Ok(None);
        };
        if self.owner(&file)?.nonce != nonce {
            return Err(Error::Unowned);
        }
        Ok(Some(file))
    }

    pub(crate) fn make_stage(&self, nonce: Uuid) -> Result<(File, Binding), Error> {
        let file = file_at(
            &self.directory,
            OsStr::new(&stage_name(nonce)),
            OFlags::CREATE | OFlags::EXCL | OFlags::RDWR,
        )?;
        fs::fchmod(&file, PRIVATE)?;
        let binding = Binding {
            root: self.root,
            nonce,
            file: FileId::from(&file.metadata()?),
        };
        set_attr(&file, OWNER, binding, XattrFlags::CREATE)?;
        flush(&file)?;
        self.sync()?;
        Ok((file, binding))
    }

    pub(crate) fn sync(&self) -> Result<(), Error> {
        flush(&self.directory)
    }

    pub(crate) fn rename_blob(&self, stage: Uuid, name: &str) -> Result<(), Error> {
        fs::renameat_with(
            &self.directory,
            stage_name(stage),
            &self.directory,
            name,
            RenameFlags::NOREPLACE,
        )
        .map_err(|error| {
            if error == Errno::EXIST {
                Error::Unowned
            } else {
                error.into()
            }
        })?;
        boundary("blob-renamed");
        self.sync()?;
        boundary("blob-directory-synced");
        Ok(())
    }

    pub(crate) fn remove(&self, name: &str, file: &File) -> Result<(), Error> {
        let binding = self.owner(file)?;
        if self.owned(name, binding)?.is_none() {
            return Err(Error::Missing);
        }
        fs::unlinkat(&self.directory, name, AtFlags::empty())?;
        boundary("owned-unlinked");
        if file.metadata()?.nlink() != 0 {
            return Err(Error::Unowned);
        }
        self.sync()
    }

    pub(crate) fn scan(&self) -> Result<Vec<OsString>, Error> {
        Self::scan_names(&self.directory, MAX_NAMES)
    }

    pub(crate) fn scan_names(directory: &File, limit: usize) -> Result<Vec<OsString>, Error> {
        let mut names = Vec::new();
        for entry in fs::Dir::read_from(directory)? {
            let entry = entry?;
            let name = entry.file_name().to_bytes();
            if matches!(name, b"." | b"..") || name == LOCK.as_bytes() {
                continue;
            }
            if names.len() == limit {
                return Err(Error::DirectoryLimit);
            }
            names.push(OsStr::from_bytes(name).to_os_string());
        }
        names.sort_unstable();
        Ok(names)
    }

    pub(crate) fn stage_nonce(name: &OsStr) -> Option<Uuid> {
        let text = name.to_str()?.strip_prefix(STAGE)?;
        let nonce = Uuid::parse_str(text).ok()?;
        (nonce.to_string() == text).then_some(nonce)
    }

    pub(crate) fn checkpoint(&self, mark: Mark) -> Result<Vec<u8>, Error> {
        if let Some(file) = self.regular(OsStr::new(JOURNAL)).map_err(|error| {
            if error == Error::Unowned {
                Error::JournalBehind
            } else {
                error
            }
        })? {
            let bytes = self.read_checkpoint(file)?;
            if Digest::of(&bytes) == mark.digest {
                return Ok(bytes);
            }
        }
        let staged = self
            .staging(mark.stage)
            .map_err(|error| {
                if error == Error::Unowned {
                    Error::JournalBehind
                } else {
                    error
                }
            })?
            .ok_or(Error::JournalBehind)?;
        let bytes = self.read_checkpoint(staged)?;
        if Digest::of(&bytes) != mark.digest {
            return Err(Error::JournalBehind);
        }
        fs::renameat(
            &self.directory,
            stage_name(mark.stage),
            &self.directory,
            JOURNAL,
        )?;
        self.sync()?;
        Ok(bytes)
    }

    fn read_checkpoint(&self, file: File) -> Result<Vec<u8>, Error> {
        self.owner(&file).map_err(|_| Error::JournalBehind)?;
        let mut bytes = Vec::new();
        file.take((CHECKPOINT_BYTES + 1) as u64)
            .read_to_end(&mut bytes)?;
        if bytes.len() > CHECKPOINT_BYTES {
            return Err(Error::Journal);
        }
        Ok(bytes)
    }

    pub(crate) fn publish(&self, old: Option<Mark>, bytes: &[u8]) -> Result<Mark, Error> {
        self.check(old)?;
        if let Some(old) = old {
            // Validate the name before a checkpoint can replace it.
            self.checkpoint(old)?;
        }
        if bytes.len() > CHECKPOINT_BYTES {
            return Err(Error::Quota);
        }
        let stage = Uuid::new_v4();
        let (mut file, _) = self.make_stage(stage)?;
        file.write_all(bytes)?;
        flush(&file)?;
        self.sync()?;
        boundary("journal-staged");
        let mark = Mark {
            root: self.root,
            directory: self.id,
            lock: self.lock_id,
            digest: Digest::of(bytes),
            stage,
        };
        set_attr(&self.directory, WATERMARK, mark, XattrFlags::empty())?;
        self.sync()?;
        boundary("journal-pinned");
        fs::renameat(&self.directory, stage_name(stage), &self.directory, JOURNAL)?;
        boundary("journal-renamed");
        self.sync()?;
        boundary("journal-durable");
        Ok(mark)
    }
}

impl Drop for Disk {
    fn drop(&mut self) {
        let _ = fs::flock(&self.lock, FlockOperation::Unlock);
    }
}

pub(crate) fn boundary(point: &str) {
    #[cfg(test)]
    crate::tests::boundary(point);
    let _ = point;
}
