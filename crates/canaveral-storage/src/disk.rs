use crate::local::{Boundary, MarkerState};
use crate::{Error, Refusal, Usage};
use rustix::fs::{self, FileType, FlockOperation, Mode, OFlags, XattrFlags};
use rustix::io::Errno;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::ffi::OsStr;
use std::fs::{File, Metadata};
use std::io::{Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use uuid::Uuid;

pub(super) const JOURNAL: &str = ".volumes";
pub(super) const LOCK: &str = ".volumes.lock";
pub(super) const RESERVE: &str = ".volumes.reserve";
/// Ownership and fencing record on each data file.
pub(super) const MARKER: &str = "user.canaveral.volume-v3";
/// Journal watermark on the private root directory.
pub(super) const ROOT_MARKER: &str = "user.canaveral.root-v2";
/// Proof that a staging file belongs to this root's publication.
pub(super) const STAGE_MARKER: &str = "user.canaveral.stage-v2";
pub(super) const STAGE_PREFIX: &str = ".pending-";
const ATTRIBUTE_BYTES: usize = 4096;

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

impl FileId {
    #[allow(clippy::unnecessary_cast)] // The field widths differ by platform.
    fn of(stat: &fs::Stat) -> Self {
        Self {
            device: stat.st_dev as u64,
            inode: stat.st_ino as u64,
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(super) struct Binding {
    pub(super) file: FileId,
    nonce: Uuid,
}

/// The root's durable record of the newest checkpoint, kept outside the
/// journal file so an older valid journal cannot be selected again.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
struct Watermark {
    root: Uuid,
    lock: FileId,
    checkpoint: [u8; 32],
    stage: Uuid,
}

#[derive(Debug, Deserialize, Eq, PartialEq, Serialize)]
struct StageOwner {
    root: Uuid,
    file: FileId,
}

#[derive(Deserialize, Serialize)]
struct VolumeMarker {
    nonce: Uuid,
    state: MarkerState,
}

/// Filesystem effects in the order the engine performs them. Tests use the
/// record to prove that each flush precedes the effect it protects.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum FsEvent {
    RecoverySync,
    StageRemove,
    StageCleanupSync,
    JournalSync,
    StageDirectorySync,
    WatermarkSync,
    JournalRename,
    JournalDirectorySync,
    VolumeCreate,
    DataSync,
    DataDirectorySync,
    Size,
    Hold,
    Release,
    Unlink,
    Export,
}

/// Test interception points.
#[cfg_attr(not(test), allow(dead_code))]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Hook {
    BeforeDataOpen,
    AfterRootFlock,
    BeforeUnlink,
    /// Before the staging marker write, which a queued fault fails.
    StageMarker,
    JournalWrite,
    VolumeMarker,
    ReserveAllocate,
    Sync(FsEvent),
    MarkerSync,
}

pub(super) fn no_space(error: &Error) -> bool {
    matches!(error, Error::Io(error) if error.raw_os_error() == Some(Errno::NOSPC.raw_os_error()))
}

/// Linux filesystems with local `flock` on open file descriptions, durable
/// renames and user extended attributes. Everything else is refused,
/// including network, FUSE, 9p, FAT, exFAT, tmpfs and overlay mounts.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(super) fn linux_filesystem(magic: u64) -> bool {
    const EXT: u64 = 0xef53; // ext2, ext3 and ext4 share the magic.
    const XFS: u64 = 0x5846_5342;
    const BTRFS: u64 = 0x9123_683e;
    matches!(magic, EXT | XFS | BTRFS)
}

/// Darwin requires a local APFS or HFS+ mount that enforces ownership.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(super) fn darwin_filesystem(name: &[u8], flags: u64) -> bool {
    const MNT_LOCAL: u64 = 0x0000_1000;
    const MNT_IGNORE_OWNERSHIP: u64 = 0x0020_0000;
    matches!(name, b"apfs" | b"hfs") && flags & MNT_LOCAL != 0 && flags & MNT_IGNORE_OWNERSHIP == 0
}

fn supported_filesystem(directory: &File) -> bool {
    let Ok(stat) = fs::fstatfs(directory) else {
        return false;
    };
    #[cfg(target_os = "linux")]
    #[allow(clippy::unnecessary_cast)] // f_type is signed on some targets.
    return linux_filesystem(stat.f_type as u64);
    #[cfg(target_os = "macos")]
    {
        let name: Vec<u8> = stat
            .f_fstypename
            .iter()
            .take_while(|byte| **byte != 0)
            .map(|byte| *byte as u8)
            .collect();
        darwin_filesystem(&name, u64::from(stat.f_flags))
    }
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

fn missing_attribute(error: Errno) -> bool {
    #[cfg(target_os = "macos")]
    return error == Errno::NOATTR;
    #[cfg(target_os = "linux")]
    return error == Errno::NODATA;
}

/// Ok(None) when the attribute is absent, Err(Journal) when it is malformed.
fn read_attribute<T: DeserializeOwned>(file: &File, name: &str) -> Result<Option<T>, Error> {
    let mut buffer = [0; ATTRIBUTE_BYTES];
    match fs::fgetxattr(file, name, &mut buffer[..]) {
        Ok(length) => serde_json::from_slice(&buffer[..length])
            .map(Some)
            .map_err(|_| Error::Journal),
        Err(Errno::RANGE) => Err(Error::Journal),
        Err(error) if missing_attribute(error) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn write_attribute(
    file: &File,
    name: &str,
    value: &impl Serialize,
    flags: XattrFlags,
) -> Result<(), Error> {
    let bytes = serde_json::to_vec(value).map_err(|_| Error::Journal)?;
    if bytes.len() > ATTRIBUTE_BYTES {
        return Err(Error::Journal);
    }
    fs::fsetxattr(file, name, &bytes, flags)?;
    Ok(())
}

/// The root transaction lock. Dropping it unlocks the open file description
/// explicitly, so a descriptor that a concurrent fork inherited before its
/// exec cannot keep the next transaction out.
pub(super) struct RootLock {
    file: File,
    id: FileId,
}

impl Drop for RootLock {
    fn drop(&mut self) {
        let _ = fs::flock(&self.file, FlockOperation::Unlock);
    }
}

#[cfg(test)]
impl RootLock {
    pub(super) fn descriptor(&self) -> &File {
        &self.file
    }
}

/// A probe or effect lock on a data file the engine opened for itself.
/// Attachments keep their lock until the descriptor closes instead.
pub(super) struct Exclusive<'a>(&'a File);

impl Drop for Exclusive<'_> {
    fn drop(&mut self) {
        let _ = fs::flock(self.0, FlockOperation::Unlock);
    }
}

pub(super) fn exclusive(file: &File) -> Result<Option<Exclusive<'_>>, Error> {
    Ok(try_exclusive(file)?.then_some(Exclusive(file)))
}

pub(super) struct Root {
    pub(super) directory: File,
    pub(super) path: PathBuf,
    pub(super) id: FileId,
    // Accessed under the root transaction lock. A failed post-watermark
    // flush requires a fresh publication before this root can act again.
    rewrite_checkpoint: AtomicBool,
    #[cfg(test)]
    pub(super) events: std::cell::RefCell<Vec<FsEvent>>,
    #[cfg(test)]
    #[allow(clippy::type_complexity)]
    pub(super) hooks: std::cell::RefCell<Vec<(Hook, Box<dyn FnOnce()>)>>,
    #[cfg(test)]
    pub(super) faults: std::cell::RefCell<Vec<Hook>>,
}

impl Root {
    pub(super) fn open(path: &Path) -> Result<Self, Error> {
        let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let mut components = path.components();
        if components.next() != Some(Component::RootDir) {
            return Err(Error::PrivateRoot);
        }
        let mut directory = File::from(fs::open("/", flags, Mode::empty())?);
        let mut path = PathBuf::from("/");
        for component in components {
            let ancestor = directory.metadata()?;
            if (ancestor.uid() != 0 && ancestor.uid() != rustix::process::geteuid().as_raw())
                || ancestor.mode() & 0o022 != 0
            {
                return Err(Error::PrivateRoot);
            }
            let Component::Normal(name) = component else {
                return Err(Error::PrivateRoot);
            };
            directory = File::from(fs::openat(&directory, name, flags, Mode::empty()).map_err(
                |error| match error {
                    Errno::LOOP | Errno::NOTDIR => Error::PrivateRoot,
                    _ => error.into(),
                },
            )?);
            path.push(name);
        }
        if !supported_filesystem(&directory) {
            return Err(Error::UnsupportedFilesystem);
        }
        let attributes = directory.metadata()?;
        if path == Path::new("/") || !private(&attributes, 0o700) || extended_acl(&directory)? {
            return Err(Error::PrivateRoot);
        }
        Ok(Self {
            directory,
            path,
            id: FileId::from(&attributes),
            rewrite_checkpoint: AtomicBool::new(false),
            #[cfg(test)]
            events: Default::default(),
            #[cfg(test)]
            hooks: Default::default(),
            #[cfg(test)]
            faults: Default::default(),
        })
    }

    #[cfg(test)]
    pub(super) fn hook(&self, point: Hook) {
        let mut hooks = self.hooks.borrow_mut();
        if let Some(index) = hooks.iter().position(|(at, _)| *at == point) {
            let (_, hook) = hooks.remove(index);
            drop(hooks);
            hook();
        }
    }

    /// Run a test hook at `point`, then fail once if a test queued a fault there.
    fn fault(&self, point: Hook) -> Result<(), Error> {
        #[cfg(test)]
        {
            self.hook(point);
            let mut faults = self.faults.borrow_mut();
            if let Some(index) = faults.iter().position(|at| *at == point) {
                faults.remove(index);
                return Err(Errno::NOSPC.into());
            }
        }
        let _ = point;
        Ok(())
    }

    /// Remove `name` only while it still leads to the inode we created.
    fn discard(&self, name: &str, created: FileId) {
        if fs::statat(&self.directory, name, fs::AtFlags::SYMLINK_NOFOLLOW)
            .is_ok_and(|stat| FileId::of(&stat) == created)
        {
            let _ = fs::unlinkat(&self.directory, name, fs::AtFlags::empty());
        }
    }

    /// True when any regular file in `names` carries a volume record.
    fn holds_volume_records(&self, names: &[Vec<u8>]) -> Result<bool, Error> {
        for name in names {
            let name = OsStr::from_bytes(name);
            match fs::statat(&self.directory, name, fs::AtFlags::SYMLINK_NOFOLLOW) {
                Ok(stat) if FileType::from_raw_mode(stat.st_mode) == FileType::RegularFile => {}
                Ok(_) | Err(Errno::NOENT) => continue,
                Err(error) => return Err(error.into()),
            }
            let file = match fs::openat(
                &self.directory,
                name,
                OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
                Mode::empty(),
            ) {
                Ok(file) => File::from(file),
                Err(Errno::NOENT | Errno::LOOP | Errno::ACCESS) => continue,
                Err(error) => return Err(error.into()),
            };
            match fs::fgetxattr(&file, MARKER, &mut [0; 0][..]) {
                Ok(_) | Err(Errno::RANGE) => return Ok(true),
                Err(error) if missing_attribute(error) => {}
                Err(error) => return Err(error.into()),
            }
        }
        Ok(false)
    }

    pub(super) fn record(&self, event: FsEvent) {
        #[cfg(test)]
        self.events.borrow_mut().push(event);
        let _ = event;
    }

    /// Take the root transaction lock. The lock file must be the one this
    /// root pinned when it was initialised, under its name, with one link.
    pub(super) fn lock(&self) -> Result<RootLock, Error> {
        self.lock_root(true)
    }

    pub(super) fn lock_existing(&self) -> Result<RootLock, Error> {
        self.lock_root(false)
    }

    fn lock_root(&self, initialize: bool) -> Result<RootLock, Error> {
        if Self::open(&self.path)?.id != self.id {
            return Err(Error::PrivateRoot);
        }
        let file = match self.open_file(LOCK, OFlags::RDWR) {
            Ok(file) => file,
            // Only a root that has never published may create its lock.
            Err(Errno::NOENT) if initialize && self.watermark()?.is_none() => {
                match self.open_file(LOCK, OFlags::RDWR | OFlags::CREATE | OFlags::EXCL) {
                    Ok(file) => {
                        fs::fchmod(&file, Mode::RUSR | Mode::WUSR)?;
                        file
                    }
                    Err(Errno::EXIST) => self.open_file(LOCK, OFlags::RDWR)?,
                    Err(error) => return Err(error.into()),
                }
            }
            Err(Errno::NOENT | Errno::LOOP) => return Err(Error::PrivateRoot),
            Err(error) => return Err(error.into()),
        };
        let metadata = file.metadata()?;
        if !valid_file(&file, &metadata)? {
            return Err(Error::PrivateRoot);
        }
        if !try_exclusive(&file)? {
            return Err(Error::Busy);
        }
        let lock = RootLock {
            file,
            id: FileId::from(&metadata),
        };
        #[cfg(test)]
        self.hook(Hook::AfterRootFlock);
        // The name may have been replaced between open and flock.
        let named = fs::statat(&self.directory, LOCK, fs::AtFlags::SYMLINK_NOFOLLOW)
            .map_err(|_| Error::PrivateRoot)?;
        #[allow(clippy::unnecessary_cast)] // st_nlink differs by platform.
        let links = named.st_nlink as u64;
        if FileId::of(&named) != lock.id
            || links != 1
            || self
                .watermark()?
                .is_some_and(|watermark| watermark.lock != lock.id)
        {
            return Err(Error::PrivateRoot);
        }
        Ok(lock)
    }

    fn sync_file(&self, file: &File, event: FsEvent) -> Result<(), Error> {
        self.fault(Hook::Sync(event))?;
        full_sync(file)?;
        self.record(event);
        Ok(())
    }

    fn sync_directory(&self, event: FsEvent) -> Result<(), Error> {
        self.sync_file(&self.directory, event)
    }

    pub(super) fn sync_data(&self, file: &File) -> Result<(), Error> {
        self.sync_file(file, FsEvent::DataSync)
    }

    pub(super) fn sync_names(&self) -> Result<(), Error> {
        self.sync_directory(FsEvent::DataDirectorySync)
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

    /// Open a bound data file and return its fencing record.
    pub(super) fn data(
        &self,
        name: &str,
        binding: Binding,
    ) -> Result<Result<(File, MarkerState), Refusal>, Error> {
        self.marked_data(name, binding.nonce, Some(binding.file))
            .map(|result| result.map(|(file, _, marker)| (file, marker)))
    }

    pub(super) fn marked_data(
        &self,
        name: &str,
        nonce: Uuid,
        expected: Option<FileId>,
    ) -> Result<Result<(File, Binding, MarkerState), Refusal>, Error> {
        // Inspect the directory entry without opening devices or FIFOs. The
        // subsequent descriptor checks also cover replacement after this read.
        match fs::statat(&self.directory, name, fs::AtFlags::SYMLINK_NOFOLLOW) {
            Ok(stat) if FileType::from_raw_mode(stat.st_mode) == FileType::RegularFile => {}
            Ok(_) => return Ok(Err(Refusal::Ownership)),
            Err(Errno::NOENT) => return Ok(Err(Refusal::Missing)),
            Err(error) => return Err(error.into()),
        }
        #[cfg(test)]
        self.hook(Hook::BeforeDataOpen);
        let file = match self.open_file(name, OFlags::RDWR) {
            Ok(file) => file,
            Err(Errno::NOENT) => return Ok(Err(Refusal::Missing)),
            Err(Errno::LOOP | Errno::ACCESS) => return Ok(Err(Refusal::Ownership)),
            Err(error) => return Err(error.into()),
        };
        let metadata = file.metadata()?;
        let id = FileId::from(&metadata);
        if !valid_file(&file, &metadata)? || expected.is_some_and(|expected| id != expected) {
            return Ok(Err(Refusal::Ownership));
        }
        match read_attribute::<VolumeMarker>(&file, MARKER) {
            Ok(Some(marker)) if marker.nonce == nonce => {
                Ok(Ok((file, Binding { file: id, nonce }, marker.state)))
            }
            Ok(_) | Err(Error::Journal) => Ok(Err(Refusal::Ownership)),
            Err(error) => Err(error),
        }
    }

    /// Durably replace a data file's fencing record.
    pub(super) fn set_marker(
        &self,
        file: &File,
        binding: Binding,
        state: MarkerState,
        event: FsEvent,
        use_reserve: bool,
    ) -> Result<(), Error> {
        let marker = VolumeMarker {
            nonce: binding.nonce,
            state,
        };
        self.retry_with_reserve(use_reserve, || {
            write_attribute(file, MARKER, &marker, XattrFlags::REPLACE)
        })?;
        self.record(event);
        self.fault(Hook::MarkerSync)?;
        self.sync_data(file)
    }

    /// Keep a file with no durable volume marker away from the copy's name.
    pub(super) fn create_volume(
        &self,
        name: &str,
        nonce: Uuid,
        state: MarkerState,
    ) -> Result<Binding, Error> {
        let staging = staging_name(nonce);
        let root = self.watermark()?.ok_or(Error::JournalBehind)?.root;
        let (_, file) = self.create_private(&staging, |file, id| {
            write_attribute(
                file,
                STAGE_MARKER,
                &StageOwner { root, file: id },
                XattrFlags::CREATE,
            )?;
            self.fault(Hook::VolumeMarker)?;
            write_attribute(
                file,
                MARKER,
                &VolumeMarker { nonce, state },
                XattrFlags::CREATE,
            )?;
            self.record(FsEvent::VolumeCreate);
            self.sync_data(file)?;
            self.rename_new(&staging, name)?;
            if let Err(error) = self.sync_names() {
                self.discard(name, id);
                return Err(error);
            }
            Ok(())
        })?;
        Ok(Binding { file, nonce })
    }

    fn create_private(
        &self,
        name: &str,
        prepare: impl FnOnce(&mut File, FileId) -> Result<(), Error>,
    ) -> Result<(File, FileId), Error> {
        let mut file = self.open_file(name, OFlags::RDWR | OFlags::CREATE | OFlags::EXCL)?;
        let id = FileId::of(&fs::fstat(&file)?);
        if let Err(error) = fs::fchmod(&file, Mode::RUSR | Mode::WUSR)
            .map_err(Error::from)
            .and_then(|()| prepare(&mut file, id))
        {
            self.discard(name, id);
            return Err(error);
        }
        Ok((file, id))
    }

    fn rename_new(&self, from: &str, to: &str) -> Result<(), Error> {
        fs::renameat_with(
            &self.directory,
            from,
            &self.directory,
            to,
            fs::RenameFlags::NOREPLACE,
        )?;
        Ok(())
    }

    pub(super) fn set_len(&self, file: &File, size: u64, use_reserve: bool) -> Result<(), Error> {
        self.retry_with_reserve(use_reserve, || Ok(file.set_len(size)?))?;
        self.record(FsEvent::Size);
        self.sync_data(file)
    }

    /// Unlink a verified data file by name. Returns false when the name no
    /// longer led to the verified inode, which then keeps its link.
    pub(super) fn remove(&self, name: &str, verified: &File) -> Result<bool, Error> {
        #[cfg(test)]
        self.hook(Hook::BeforeUnlink);
        self.retry_with_reserve(true, || {
            fs::unlinkat(&self.directory, name, fs::AtFlags::empty())?;
            Ok(())
        })?;
        self.record(FsEvent::Unlink);
        let unlinked = verified.metadata()?.nlink() == 0;
        self.sync_names()?;
        Ok(unlinked)
    }

    fn read_checkpoint(&self, name: &str, cap: usize) -> Result<Option<Vec<u8>>, Error> {
        let file = match self.open_file(name, OFlags::RDONLY) {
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

    fn watermark(&self) -> Result<Option<Watermark>, Error> {
        read_attribute(&self.directory, ROOT_MARKER)
    }

    /// Keep a full replacement checkpoint plus room for filesystem metadata.
    /// Publish the reserve only after the allocation and its owner are durable.
    pub(super) fn ensure_reserve(&self, cap: usize) -> Result<(), Error> {
        let size = cap as u64 + 64 * 1024;
        let root = self.watermark()?.ok_or(Error::JournalBehind)?.root;
        let replace = match fs::statat(&self.directory, RESERVE, fs::AtFlags::SYMLINK_NOFOLLOW) {
            Ok(stat) if self.owns_stage(RESERVE.as_bytes(), root)? => {
                if stat.st_size as u64 >= size && stat.st_blocks as u64 * 512 >= size {
                    return Ok(());
                }
                true
            }
            Ok(_) => return Err(Error::PrivateRoot),
            Err(Errno::NOENT) => false,
            Err(error) => return Err(error.into()),
        };
        let staging = staging_name(Uuid::new_v4());
        self.create_private(&staging, |file, id| {
            write_attribute(
                file,
                STAGE_MARKER,
                &StageOwner { root, file: id },
                XattrFlags::CREATE,
            )?;
            self.fault(Hook::ReserveAllocate)?;
            match fs::fallocate(&*file, fs::FallocateFlags::empty(), 0, size) {
                Ok(()) => {}
                #[cfg(target_os = "linux")]
                Err(Errno::OPNOTSUPP | Errno::NOSYS) => {
                    // Some local filesystems lack fallocate. Write the
                    // blocks instead and verify the allocation below.
                    std::io::copy(&mut std::io::repeat(0).take(size), file)?;
                }
                Err(error) => return Err(error.into()),
            }
            full_sync(file)?;
            if file.metadata()?.blocks() * 512 < size {
                return Err(Error::UnsupportedFilesystem);
            }
            if replace {
                fs::renameat(&self.directory, &staging, &self.directory, RESERVE)?;
            } else {
                self.rename_new(&staging, RESERVE)?;
            }
            full_sync(&self.directory)
        })?;
        Ok(())
    }

    /// Retry an individual allocation or write step. Never put a flush in
    /// this closure: a later successful fsync can hide a writeback failure.
    fn retry_with_reserve<T>(
        &self,
        enabled: bool,
        mut step: impl FnMut() -> Result<T, Error>,
    ) -> Result<T, Error> {
        let result = step();
        if enabled && result.as_ref().is_err_and(no_space) {
            if let Some(watermark) = self.watermark()? {
                if self.owns_stage(RESERVE.as_bytes(), watermark.root)? {
                    fs::unlinkat(&self.directory, RESERVE, fs::AtFlags::empty())?;
                    return step();
                }
            }
        }
        result
    }

    /// Read only the published checkpoint. Repairing a pinned stage requires
    /// a recovery call under the same root lock.
    pub(super) fn read_current(&self, cap: usize) -> Result<Vec<u8>, Error> {
        if self.rewrite_checkpoint.load(Ordering::Relaxed) {
            return Err(Error::Busy);
        }
        let watermark = self.watermark()?.ok_or(Error::JournalBehind)?;
        if let Some(bytes) = self.read_checkpoint(JOURNAL, cap)? {
            if digest(&bytes) == watermark.checkpoint {
                return Ok(bytes);
            }
        }
        let stage = staging_name(watermark.stage);
        if self.owns_stage(stage.as_bytes(), watermark.root)? {
            if let Some(bytes) = self.read_checkpoint(&stage, cap)? {
                if digest(&bytes) == watermark.checkpoint {
                    return Err(Error::Busy);
                }
            }
        }
        Err(Error::JournalBehind)
    }

    /// Return the newest committed checkpoint. A new root is initialised
    /// with `empty`. A root that has published never starts empty again: a
    /// missing or older journal is refused unless the pinned staging file
    /// that the watermark names can complete its publication.
    pub(super) fn read_journal(
        &self,
        lock: &RootLock,
        cap: usize,
        max_entries: usize,
        empty: &[u8],
    ) -> Result<Vec<u8>, Error> {
        let current = self.read_checkpoint(JOURNAL, cap)?;
        let Some(watermark) = self.watermark()? else {
            if current.is_some() {
                return Err(Error::Journal);
            }
            // A new root has no authority to adopt or clean existing names.
            let names = self.scan(max_entries)?;
            // A data file with an engine record means this root lost both its
            // journal and its watermark. It is not new.
            if self.holds_volume_records(&names)? {
                return Err(Error::JournalBehind);
            }
            self.publish_checkpoint(empty, lock.id, None, false, |_| Ok(()))?;
            return Ok(empty.to_vec());
        };
        let rewrite = self.rewrite_checkpoint.load(Ordering::Relaxed);
        let bytes = match current {
            Some(bytes) if digest(&bytes) == watermark.checkpoint => bytes,
            _ => {
                let name = staging_name(watermark.stage);
                if !self.owns_stage(name.as_bytes(), watermark.root)? {
                    return Err(Error::JournalBehind);
                }
                let bytes = self
                    .read_checkpoint(&name, cap)?
                    .ok_or(Error::JournalBehind)?;
                if digest(&bytes) != watermark.checkpoint {
                    return Err(Error::JournalBehind);
                }
                if !rewrite {
                    self.retry_with_reserve(true, || self.rename_checkpoint(&name))?;
                }
                bytes
            }
        };
        // After a reported publication flush failure, stage and write a new
        // checkpoint before trusting the surviving bytes for any effect.
        if rewrite {
            let pinned = staging_name(watermark.stage);
            self.clean_stages(max_entries, watermark.root, Some(&pinned))?;
            self.publish_checkpoint(&bytes, lock.id, Some(watermark.root), true, |_| Ok(()))?;
        } else {
            self.sync_directory(FsEvent::RecoverySync)?;
        }
        self.clean_stages(max_entries, watermark.root, None)?;
        Ok(bytes)
    }

    pub(super) fn publish(
        &self,
        bytes: &[u8],
        use_reserve: bool,
        boundary: impl FnMut(Boundary) -> Result<(), Error>,
    ) -> Result<(), Error> {
        let watermark = self.watermark()?.ok_or(Error::JournalBehind)?;
        self.publish_checkpoint(
            bytes,
            watermark.lock,
            Some(watermark.root),
            use_reserve,
            boundary,
        )
    }

    fn publish_checkpoint(
        &self,
        bytes: &[u8],
        lock: FileId,
        root: Option<Uuid>,
        use_reserve: bool,
        mut boundary: impl FnMut(Boundary) -> Result<(), Error>,
    ) -> Result<(), Error> {
        let root = root.unwrap_or_else(Uuid::new_v4);
        let stage = Uuid::new_v4();
        let staging = staging_name(stage);
        let (file, id) = self.retry_with_reserve(use_reserve, || {
            self.create_private(&staging, |file, id| {
                self.fault(Hook::StageMarker)?;
                write_attribute(
                    file,
                    STAGE_MARKER,
                    &StageOwner { root, file: id },
                    XattrFlags::CREATE,
                )?;
                self.fault(Hook::JournalWrite)?;
                file.write_all(bytes)?;
                Ok(())
            })
        })?;
        if let Err(error) = self
            .sync_file(&file, FsEvent::JournalSync)
            .and_then(|()| self.sync_directory(FsEvent::StageDirectorySync))
        {
            self.discard(&staging, id);
            return Err(error);
        }
        boundary(Boundary::JournalStaged)?;
        // Pin the successor before renaming it. From here recovery can only
        // complete this publication; it can never select the former journal.
        let watermark = Watermark {
            root,
            lock,
            checkpoint: digest(bytes),
            stage,
        };
        self.retry_with_reserve(use_reserve, || {
            write_attribute(
                &self.directory,
                ROOT_MARKER,
                &watermark,
                XattrFlags::empty(),
            )
        })?;
        if let Err(error) = self.sync_directory(FsEvent::WatermarkSync) {
            self.rewrite_checkpoint.store(true, Ordering::Relaxed);
            return Err(error);
        }
        boundary(Boundary::JournalPinned)?;
        self.retry_with_reserve(use_reserve, || self.rename_checkpoint(&staging))?;
        boundary(Boundary::JournalRenamed)?;
        if let Err(error) = self.sync_directory(FsEvent::JournalDirectorySync) {
            self.rewrite_checkpoint.store(true, Ordering::Relaxed);
            return Err(error);
        }
        self.rewrite_checkpoint.store(false, Ordering::Relaxed);
        boundary(Boundary::JournalDurable)
    }

    fn rename_checkpoint(&self, name: &str) -> Result<(), Error> {
        fs::renameat(&self.directory, name, &self.directory, JOURNAL)?;
        self.record(FsEvent::JournalRename);
        Ok(())
    }

    /// A staging file is ours only when it is a private regular file whose
    /// marker names this root and its own inode.
    fn owns_stage(&self, name: &[u8], root: Uuid) -> Result<bool, Error> {
        let name = OsStr::from_bytes(name);
        match fs::statat(&self.directory, name, fs::AtFlags::SYMLINK_NOFOLLOW) {
            Ok(stat) if FileType::from_raw_mode(stat.st_mode) == FileType::RegularFile => {}
            Ok(_) | Err(Errno::NOENT) => return Ok(false),
            Err(error) => return Err(error.into()),
        }
        let file = match fs::openat(
            &self.directory,
            name,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        ) {
            Ok(file) => File::from(file),
            Err(Errno::NOENT | Errno::LOOP | Errno::ACCESS) => return Ok(false),
            Err(error) => return Err(error.into()),
        };
        let metadata = file.metadata()?;
        if !valid_file(&file, &metadata)? {
            return Ok(false);
        }
        let expected = StageOwner {
            root,
            file: FileId::from(&metadata),
        };
        match read_attribute::<StageOwner>(&file, STAGE_MARKER) {
            Ok(owner) => Ok(owner == Some(expected)),
            Err(Error::Journal) => Ok(false),
            Err(error) => Err(error),
        }
    }

    /// Remove interrupted publications that this root provably staged.
    /// Anything else stays and is reported as unowned.
    fn clean_stages(
        &self,
        max_entries: usize,
        root: Uuid,
        pinned: Option<&str>,
    ) -> Result<(), Error> {
        let max_entries = max_entries + usize::from(pinned.is_some());
        // One interrupted publication may exceed the entry budget by one.
        let mut removed = false;
        for name in self.scan(max_entries + 1)? {
            if name.starts_with(STAGE_PREFIX.as_bytes())
                && pinned.is_none_or(|pinned| name != pinned.as_bytes())
                && self.owns_stage(&name, root)?
            {
                self.retry_with_reserve(true, || {
                    fs::unlinkat(
                        &self.directory,
                        OsStr::from_bytes(&name),
                        fs::AtFlags::empty(),
                    )?;
                    Ok(())
                })?;
                self.record(FsEvent::StageRemove);
                removed = true;
            }
        }
        if removed {
            self.sync_directory(FsEvent::StageCleanupSync)?;
        }
        self.scan(max_entries)?;
        Ok(())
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
                || name == RESERVE.as_bytes()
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

fn staging_name(stage: Uuid) -> String {
    format!("{STAGE_PREFIX}{stage}")
}

fn digest(bytes: &[u8]) -> [u8; 32] {
    Sha256::digest(bytes).into()
}

/// The platform's full-durability flush. Every caller goes through the
/// recording wrappers on `Root`.
fn full_sync(file: &File) -> Result<(), Error> {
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
