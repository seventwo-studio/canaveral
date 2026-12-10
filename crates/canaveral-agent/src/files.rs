//! Files beneath one workspace root.
//!
//! # Boundary and type-check invariants
//!
//! Precondition, checked at startup: the workspace root is the root of its
//! own mount (`Files::new` refuses another root unless the caller opts out
//! in a test build). The supervisor provides the rest of it: no other party
//! mounts anything inside the workspace, and none reaches the same
//! directories through another mount, such as the source of a bind mount.
//! A rename cannot cross a mount, so under the precondition no directory
//! can be moved out of the workspace while an operation holds it.
//!
//! Held under the precondition, under any concurrent change: the agent
//! never follows a symbolic link, never leaves the root or crosses a mount
//! at any component, and every mkdir, delete and publication acts on a
//! directory inside the workspace.
//!
//! Held only at the time of the call: the check that a leaf is a regular
//! file or a directory before it is read, removed or replaced. `unlinkat`,
//! `renameat` and `linkat` act on a name, not on the inode that was checked,
//! so the check holds only if no other party changes that directory entry
//! concurrently. The agent narrows the window as far as the platform allows:
//! immediately before it removes or replaces a name it looks the name up
//! again exactly as the first check did (on Linux, `openat2` refusing links
//! and mount crossings, compared with the inode it holds open with
//! `O_PATH`, so the number cannot be reused meanwhile) and refuses with
//! `conflict` otherwise, or with `invalid_path` for a mount at the leaf. A
//! window of a few system calls remains between that re-verification and
//! the mutation. In it, an entry swapped for another type, such as a
//! symbolic link, can be removed or replaced: the link itself, never its
//! target. The supervisor that exposes a tree to several writers is
//! responsible for excluding that. Reads are not affected: they open the
//! checked inode itself.

use crate::lifetime::Lifetime;
use canaveral_capability::*;
use rustix::fs::{self, AtFlags, Dir, FileType, Mode, OFlags, Stat};
use rustix::io::Errno;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{Read as _, Seek, SeekFrom, Write as _};
#[cfg(target_os = "linux")]
use std::os::fd::AsRawFd;
use std::path::Path as OsPath;
use tokio::time::Instant;
use uuid::Uuid;

const DIRECTORY: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::CLOEXEC)
    .union(OFlags::NOFOLLOW);
const DATA_FILE: OFlags = OFlags::RDONLY
    .union(OFlags::NONBLOCK)
    .union(OFlags::NOCTTY)
    .union(OFlags::CLOEXEC)
    .union(OFlags::NOFOLLOW);

pub(crate) fn io_error(error: std::io::Error) -> Error {
    match error.kind() {
        std::io::ErrorKind::NotFound => Error::NotFound,
        std::io::ErrorKind::PermissionDenied => Error::PermissionDenied,
        std::io::ErrorKind::AlreadyExists => Error::Conflict,
        std::io::ErrorKind::WouldBlock => Error::LimitExceeded,
        _ => Error::Io,
    }
}

pub(crate) fn os_error(error: Errno) -> Error {
    match error {
        Errno::LOOP | Errno::NOTDIR | Errno::XDEV => Error::InvalidPath,
        Errno::NAMETOOLONG => Error::InvalidPath,
        _ => io_error(error.into()),
    }
}

/// A file being written before publication. It lives in the workspace root,
/// never in a deeper directory, so no directory descriptor below the root
/// survives the operation that resolved it.
struct Staging {
    root: File,
    name: Option<String>,
    file: File,
}

impl Staging {
    fn new(root: &Root) -> Result<Self> {
        let root = root.file.try_clone().map_err(io_error)?;
        #[cfg(target_os = "linux")]
        let (file, name) = (
            fs::openat(
                &root,
                ".",
                OFlags::RDWR | OFlags::TMPFILE | OFlags::CLOEXEC,
                Mode::RUSR | Mode::WUSR,
            )
            .map_err(os_error)?,
            None,
        );

        #[cfg(not(target_os = "linux"))]
        let (file, name) = {
            let name = format!(".canaveral-{}", Uuid::new_v4());
            let file = fs::openat(
                &root,
                name.as_str(),
                OFlags::RDWR | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC | OFlags::NOFOLLOW,
                Mode::RUSR | Mode::WUSR,
            )
            .map_err(os_error)?;
            (file, Some(name))
        };
        Ok(Self {
            root,
            name,
            file: file.into(),
        })
    }

    fn unlink_staging(&mut self) -> Result<()> {
        if let Some(name) = &self.name {
            fs::unlinkat(&self.root, name.as_str(), AtFlags::empty()).map_err(os_error)?;
            self.name = None;
        }
        Ok(())
    }

    fn verify(&mut self, manifest: &Manifest) -> Result<()> {
        let before = self.file.metadata().map_err(io_error)?;
        if before.len() != manifest.bytes {
            return Err(Error::IntegrityMismatch);
        }
        self.file.seek(SeekFrom::Start(0)).map_err(io_error)?;
        let mut digest = Sha256::new();
        let read = std::io::copy(&mut (&mut self.file).take(manifest.bytes + 1), &mut digest)
            .map_err(io_error)?;
        if read != manifest.bytes
            || self.file.metadata().map_err(io_error)?.len() != manifest.bytes
            || format!("{:x}", digest.finalize()) != manifest.sha256
        {
            return Err(Error::IntegrityMismatch);
        }
        Ok(())
    }

    /// Publish into `parent`, which the caller resolved from the root in this
    /// same operation. `unchanged` runs immediately before a replacement
    /// acts on `name`; publication without replacement never removes an
    /// entry, because `linkat` refuses an existing name.
    fn publish(
        &mut self,
        parent: &File,
        name: &str,
        replace: bool,
        mode: Mode,
        unchanged: impl Fn() -> Result<()>,
    ) -> Result<()> {
        fs::fchmod(&self.file, mode).map_err(os_error)?;
        self.file.sync_all().map_err(io_error)?;
        #[cfg(target_os = "linux")]
        {
            let proc_path = format!("/proc/self/fd/{}", self.file.as_raw_fd());
            let destination = if replace {
                format!(".canaveral-{}", Uuid::new_v4())
            } else {
                name.to_owned()
            };
            fs::linkat(
                fs::CWD,
                proc_path.as_str(),
                parent,
                destination.as_str(),
                AtFlags::SYMLINK_FOLLOW,
            )
            .map_err(os_error)?;
            if replace {
                let result = unchanged().and_then(|()| {
                    fs::renameat(parent, destination.as_str(), parent, name).map_err(os_error)
                });
                if let Err(error) = result {
                    let _ = fs::unlinkat(parent, destination.as_str(), AtFlags::empty());
                    return Err(error);
                }
            }
        }
        #[cfg(not(target_os = "linux"))]
        {
            let staging = self.name.as_deref().ok_or(Error::Io)?;
            let at_name =
                fs::statat(&self.root, staging, AtFlags::SYMLINK_NOFOLLOW).map_err(os_error)?;
            let open = fs::fstat(&self.file).map_err(os_error)?;
            if !same_inode(&at_name, &open) || open.st_nlink != 1 {
                return Err(Error::Conflict);
            }
            if replace {
                unchanged()?;
                fs::renameat(&self.root, staging, parent, name).map_err(os_error)?;
                self.name = None;
            } else {
                fs::linkat(&self.root, staging, parent, name, AtFlags::empty())
                    .map_err(os_error)?;
                self.unlink_staging()?;
            }
        }
        parent.sync_all().map_err(io_error)
    }
}

impl Drop for Staging {
    fn drop(&mut self) {
        let _ = self.unlink_staging();
    }
}

fn file_mode(value: u16) -> Result<Mode> {
    if value & !0o777 != 0 {
        return Err(Error::InvalidRequest);
    }
    #[cfg(target_os = "linux")]
    let value = u32::from(value);
    Ok(Mode::from_bits_truncate(value))
}

struct PendingUpload {
    path: String,
    replace: bool,
    mode: Mode,
    stage: Staging,
    check: Verifier,
}

struct PendingDownload {
    file: File,
    manifest: Manifest,
}

struct Transfer<T> {
    lifetime: Lifetime,
    value: T,
}

struct Root {
    file: File,
    identity: Stat,
}

/// The kernel's answer to whether the workspace root is a mount root.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum MountRoot {
    /// The kernel reports that a filesystem is mounted on this directory.
    Yes,
    /// The kernel reports that it is not a mount root.
    No,
    /// The kernel gave no answer: an old kernel, a filtered call, an
    /// unsupported attribute or any error.
    Unverified,
}

/// Linux: only `statx` reporting `STATX_ATTR_MOUNT_ROOT` as supported in
/// the attributes mask counts, set or clear. A kernel before 5.8, a
/// sandbox that filters `statx`, and every error leave the root unverified.
#[cfg(target_os = "linux")]
fn statx_mount_root(
    answer: std::result::Result<(rustix::fs::StatxAttributes, rustix::fs::StatxAttributes), Errno>,
) -> MountRoot {
    use rustix::fs::StatxAttributes;
    match answer {
        Ok((mask, attributes)) if mask.contains(StatxAttributes::MOUNT_ROOT) => {
            if attributes.contains(StatxAttributes::MOUNT_ROOT) {
                MountRoot::Yes
            } else {
                MountRoot::No
            }
        }
        Ok(_) | Err(_) => MountRoot::Unverified,
    }
}

/// macOS: `fgetattrlist` with `ATTR_CMN_RETURNED_ATTRS` and
/// `ATTR_DIR_MOUNTSTATUS`. `Ok(None)` when the kernel did not return the
/// mount status.
#[cfg(target_os = "macos")]
fn dir_mount_status(fd: &File) -> std::result::Result<Option<u32>, Errno> {
    #[repr(C, packed(4))]
    struct Reply {
        length: u32,
        returned: libc::attribute_set_t,
        status: u32,
    }
    let mut list = libc::attrlist {
        bitmapcount: libc::ATTR_BIT_MAP_COUNT,
        reserved: 0,
        commonattr: libc::ATTR_CMN_RETURNED_ATTRS,
        volattr: 0,
        dirattr: libc::ATTR_DIR_MOUNTSTATUS,
        fileattr: 0,
        forkattr: 0,
    };
    let mut reply = Reply {
        length: 0,
        returned: libc::attribute_set_t {
            commonattr: 0,
            volattr: 0,
            dirattr: 0,
            fileattr: 0,
            forkattr: 0,
        },
        status: 0,
    };
    // SAFETY: both pointers refer to live, initialized values of the sizes
    // passed; the kernel writes at most `size_of::<Reply>()` bytes.
    let result = unsafe {
        libc::fgetattrlist(
            std::os::fd::AsRawFd::as_raw_fd(fd),
            (&raw mut list).cast(),
            (&raw mut reply).cast(),
            std::mem::size_of::<Reply>(),
            0,
        )
    };
    if result != 0 {
        return Err(Errno::from_io_error(&std::io::Error::last_os_error()).unwrap_or(Errno::IO));
    }
    let returned = reply.returned.dirattr;
    let length = reply.length;
    if returned & libc::ATTR_DIR_MOUNTSTATUS == 0
        || (length as usize) < std::mem::size_of::<Reply>()
    {
        return Ok(None);
    }
    Ok(Some(reply.status))
}

/// macOS: only a returned mount status with `DIR_MNTSTATUS_MNTPOINT` set
/// counts. The kernel sets it for the root directory of every mounted
/// filesystem, including `/`, and not for a firmlink or an ordinary
/// directory. An unreturned status and every error leave the root
/// unverified.
#[cfg(target_os = "macos")]
fn mount_status_mount_root(answer: std::result::Result<Option<u32>, Errno>) -> MountRoot {
    match answer {
        Ok(Some(status)) if status & libc::DIR_MNTSTATUS_MNTPOINT != 0 => MountRoot::Yes,
        Ok(Some(_)) => MountRoot::No,
        Ok(None) | Err(_) => MountRoot::Unverified,
    }
}

/// A leaf whose type was checked. On Linux with `openat2` it holds the
/// inode open with `O_PATH`, so no other file can take its inode number
/// before the re-verification.
struct Checked {
    stat: Stat,
    #[cfg(target_os = "linux")]
    _pin: Option<File>,
}

fn same_inode(a: &Stat, b: &Stat) -> bool {
    a.st_dev == b.st_dev && a.st_ino == b.st_ino
}

/// Whether `Files::new` checks the mount precondition.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Precondition {
    /// Refuse a root that is not the root of its own mount.
    Verify,
    /// Test builds only: serve a temporary directory that is not a mount
    /// root. Nothing else in the test can rename directories out of it.
    #[cfg(any(test, feature = "unverified-workspace"))]
    Unverified,
}

impl Root {
    fn open(path: &OsPath) -> Result<Self> {
        let file: File = fs::open(path, DIRECTORY, Mode::empty())
            .map_err(os_error)?
            .into();
        let identity = fs::fstat(&file).map_err(os_error)?;
        Ok(Self { file, identity })
    }

    /// The kernel's own answer to whether the root directory is the root
    /// of a mount. Nothing is inferred: anything but a positive answer from
    /// the kernel is a refusal.
    fn mount_root(&self) -> MountRoot {
        #[cfg(target_os = "linux")]
        {
            use rustix::fs::StatxFlags;
            statx_mount_root(
                fs::statx(&self.file, "", AtFlags::EMPTY_PATH, StatxFlags::BASIC_STATS)
                    .map(|status| (status.stx_attributes_mask, status.stx_attributes)),
            )
        }
        #[cfg(target_os = "macos")]
        {
            mount_status_mount_root(dir_mount_status(&self.file))
        }
    }

    /// Resolve `path` beneath the root descriptor. Every operation resolves
    /// afresh from the root and keeps no deeper descriptor afterwards.
    fn lookup(&self, path: &str, flags: OFlags) -> Result<File> {
        let parts = path_parts(path, true)?;
        if parts.is_empty() {
            return fs::openat(&self.file, ".", flags, Mode::empty())
                .map(File::from)
                .map_err(os_error);
        }
        #[cfg(target_os = "linux")]
        {
            use rustix::fs::ResolveFlags;
            let resolve = ResolveFlags::BENEATH | ResolveFlags::NO_XDEV | ResolveFlags::NO_SYMLINKS;
            match fs::openat2(&self.file, path, flags, Mode::empty(), resolve) {
                // Kernels before 5.6, or a sandbox that filters openat2,
                // use the component walk below.
                Err(Errno::NOSYS | Errno::PERM) => {}
                result => return result.map(File::from).map_err(os_error),
            }
        }
        self.walk(&parts, flags)
    }

    /// One no-follow open per component, each relative to the previous
    /// directory descriptor and checked to stay on the root's device.
    fn walk(&self, parts: &[&str], flags: OFlags) -> Result<File> {
        let mut fd = self.file.try_clone().map_err(io_error)?;
        let (last, ancestors) = parts.split_last().ok_or(Error::InvalidPath)?;
        for part in ancestors {
            fd = fs::openat(&fd, *part, DIRECTORY, Mode::empty())
                .map_err(os_error)?
                .into();
            if fs::fstat(&fd).map_err(os_error)?.st_dev != self.identity.st_dev {
                return Err(Error::InvalidPath);
            }
        }
        fs::openat(&fd, *last, flags | OFlags::NOFOLLOW, Mode::empty())
            .map(File::from)
            .map_err(os_error)
    }

    fn parent<'a>(&self, path: &'a str) -> Result<(File, &'a str)> {
        path_parts(path, false)?;
        let (parent, name) = path.rsplit_once('/').unwrap_or(("", path));
        let fd = self.lookup(parent, DIRECTORY)?;
        if fs::fstat(&fd).map_err(os_error)?.st_dev != self.identity.st_dev {
            return Err(Error::InvalidPath);
        }
        Ok((fd, name))
    }

    fn info(&self, name: &str, stat: &Stat) -> Result<FileInfo> {
        if stat.st_dev != self.identity.st_dev {
            return Err(Error::InvalidPath);
        }
        let (kind, bytes) = match FileType::from_raw_mode(stat.st_mode) {
            FileType::RegularFile if stat.st_nlink == 1 => (FileKind::File, stat.st_size as u64),
            FileType::Directory => (FileKind::Directory, 0),
            _ => (FileKind::Other, 0),
        };
        Ok(FileInfo {
            name: name.into(),
            kind,
            bytes,
        })
    }

    fn regular(&self, path: &str) -> Result<File> {
        #[cfg(target_os = "linux")]
        {
            path_parts(path, false)?;
            // O_PATH acquires a reference without opening a device or FIFO.
            // Reopen that exact inode via procfs only after checking its type.
            let pinned = self.lookup(path, OFlags::PATH | OFlags::CLOEXEC)?;
            let stat = fs::fstat(&pinned).map_err(os_error)?;
            if self.info(path, &stat)?.kind != FileKind::File {
                return Err(Error::InvalidPath);
            }
            let proc_path = format!("/proc/self/fd/{}", pinned.as_raw_fd());
            let file = fs::open(
                proc_path.as_str(),
                DATA_FILE - OFlags::NOFOLLOW,
                Mode::empty(),
            )
            .map(File::from)
            .map_err(os_error)?;
            let reopened = fs::fstat(&file).map_err(os_error)?;
            if !same_inode(&stat, &reopened) || self.info(path, &reopened)?.kind != FileKind::File {
                return Err(Error::InvalidPath);
            }
            Ok(file)
        }
        #[cfg(not(target_os = "linux"))]
        self.regular_portable(path)
    }

    #[cfg(not(target_os = "linux"))]
    fn regular_portable(&self, path: &str) -> Result<File> {
        let (parent, name) = self.parent(path)?;
        let before = fs::statat(&parent, name, AtFlags::SYMLINK_NOFOLLOW).map_err(os_error)?;
        if self.info(name, &before)?.kind != FileKind::File {
            return Err(Error::InvalidPath);
        }
        let file = self.lookup(path, DATA_FILE)?;
        let after = fs::fstat(&file).map_err(os_error)?;
        if !same_inode(&before, &after) || self.info(name, &after)?.kind != FileKind::File {
            return Err(Error::InvalidPath);
        }
        Ok(file)
    }

    /// Metadata of `name` in a directory already resolved beneath the root,
    /// without following a link or crossing a mount at the leaf. On Linux the
    /// leaf is opened `O_PATH | O_NOFOLLOW` with the same resolution flags as
    /// every other lookup, so a mount point fails with `EXDEV` even when it
    /// is a bind mount of the same filesystem. A trailing symbolic link
    /// yields the link itself. Without `openat2`, and on macOS, `statat`
    /// with a device check is used, which cannot see a same-device bind
    /// mount.
    fn leaf(&self, parent: &File, name: &str) -> std::result::Result<Stat, Errno> {
        self.checked_leaf(parent, name).map(|checked| checked.stat)
    }

    /// `leaf`, keeping the `O_PATH` descriptor where there is one.
    fn checked_leaf(&self, parent: &File, name: &str) -> std::result::Result<Checked, Errno> {
        #[cfg(target_os = "linux")]
        {
            use rustix::fs::ResolveFlags;
            let resolve = ResolveFlags::BENEATH | ResolveFlags::NO_XDEV | ResolveFlags::NO_SYMLINKS;
            let flags = OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC;
            match fs::openat2(parent, name, flags, Mode::empty(), resolve) {
                Err(Errno::NOSYS | Errno::PERM) => {}
                result => {
                    let pin = File::from(result?);
                    return Ok(Checked {
                        stat: fs::fstat(&pin)?,
                        _pin: Some(pin),
                    });
                }
            }
        }
        Ok(Checked {
            stat: fs::statat(parent, name, AtFlags::SYMLINK_NOFOLLOW)?,
            #[cfg(target_os = "linux")]
            _pin: None,
        })
    }

    /// The destination of a write or upload: absent, or a regular file.
    fn allow_destination(&self, parent: &File, name: &str) -> Result<Option<Checked>> {
        match self.checked_leaf(parent, name) {
            Ok(checked) if self.info(name, &checked.stat)?.kind == FileKind::File => {
                Ok(Some(checked))
            }
            Ok(_) => Err(Error::InvalidPath),
            Err(Errno::NOENT) => Ok(None),
            Err(error) => Err(os_error(error)),
        }
    }

    /// Re-verify, immediately before a mutation by name, that `name` still
    /// refers to the checked inode, or is still absent. The lookup is the
    /// one the first check used, so a mount installed at the leaf since then
    /// is refused rather than traversed. Narrows the window described in the
    /// module documentation; it cannot close it.
    fn unchanged(&self, parent: &File, name: &str, expected: Option<&Checked>) -> Result<()> {
        match (self.checked_leaf(parent, name), expected) {
            (Ok(now), _) if now.stat.st_dev != self.identity.st_dev => Err(Error::InvalidPath),
            (Err(Errno::NOENT), None) => Ok(()),
            (Ok(now), Some(checked)) if same_inode(&now.stat, &checked.stat) => Ok(()),
            (Err(error), _) if error != Errno::NOENT => Err(os_error(error)),
            _ => Err(Error::Conflict),
        }
    }

    /// Remove a checked leaf by name after re-verifying it.
    fn remove(&self, parent: &File, name: &str, checked: &Checked) -> Result<()> {
        let flags = match self.info(name, &checked.stat)?.kind {
            FileKind::File => AtFlags::empty(),
            FileKind::Directory => AtFlags::REMOVEDIR,
            FileKind::Other | FileKind::Unknown => return Err(Error::InvalidPath),
        };
        self.unchanged(parent, name, Some(checked))?;
        fs::unlinkat(parent, name, flags).map_err(os_error)
    }
}

pub(crate) struct Files {
    root: Root,
    uploads: BTreeMap<u64, Transfer<PendingUpload>>,
    downloads: BTreeMap<u64, Transfer<PendingDownload>>,
}

/// Why `Files::new` refused a workspace root.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Refusal {
    /// The root could not be opened or examined.
    Open(Error),
    /// The root is not the root of its own mount.
    NotMountRoot,
    /// The kernel gave no answer whether the root is a mount root.
    MountUnverified,
}

impl Files {
    pub fn new(path: &OsPath, precondition: Precondition) -> std::result::Result<Self, Refusal> {
        let root = Root::open(path).map_err(Refusal::Open)?;
        match precondition {
            Precondition::Verify => match root.mount_root() {
                MountRoot::Yes => {}
                MountRoot::No => return Err(Refusal::NotMountRoot),
                MountRoot::Unverified => return Err(Refusal::MountUnverified),
            },
            #[cfg(any(test, feature = "unverified-workspace"))]
            Precondition::Unverified => {}
        }
        Ok(Self {
            root,
            uploads: BTreeMap::new(),
            downloads: BTreeMap::new(),
        })
    }

    pub fn directory(&self, path: &str) -> Result<File> {
        let file = self.root.lookup(path, DIRECTORY)?;
        if fs::fstat(&file).map_err(os_error)?.st_dev != self.root.identity.st_dev {
            return Err(Error::InvalidPath);
        }
        Ok(file)
    }

    pub fn tick(&mut self, now: Instant) {
        self.uploads
            .retain(|_, transfer| transfer.lifetime.live(now));
        self.downloads
            .retain(|_, transfer| transfer.lifetime.live(now));
    }

    fn admit(&self, limits: &Limits) -> Result<Lifetime> {
        if self.uploads.len() + self.downloads.len() >= limits.concurrent_transfers as usize {
            return Err(Error::LimitExceeded);
        }
        Ok(Lifetime::new(limits.idle_ms, limits.absolute_ms))
    }

    pub fn list(&self, args: List, limits: &Limits) -> Result<Page<FileInfo>> {
        let cap = chunk_limit(args.limit, limits.list_entries)?;
        let fd = self.root.lookup(&args.path, DIRECTORY)?;
        let stat = fs::fstat(&fd).map_err(os_error)?;
        if stat.st_dev != self.root.identity.st_dev {
            return Err(Error::InvalidPath);
        }
        let scope =
            Manifest::of(format!("{}:{}:{}", args.path, stat.st_dev, stat.st_ino).as_bytes())
                .sha256;
        let after = match args.cursor.as_deref() {
            None => "",
            Some(value) => {
                let (prefix, name) = value.split_once(':').ok_or(Error::CursorExpired)?;
                if prefix != scope
                    || name.is_empty()
                    || name.contains('/')
                    || path_parts(name, false).is_err()
                {
                    return Err(Error::CursorExpired);
                }
                name
            }
        };
        let mut entries = BTreeMap::new();
        let mut more = false;
        let mut skipped = 0;
        for (index, item) in Dir::read_from(&fd).map_err(os_error)?.enumerate() {
            if index >= limits.directory_scan_entries as usize {
                return Err(Error::LimitExceeded);
            }
            let item = item.map_err(os_error)?;
            let Ok(name) = item.file_name().to_str() else {
                skipped += 1;
                continue;
            };
            if matches!(name, "." | "..") || name.starts_with(".canaveral-") {
                continue;
            }
            if path_parts(name, false).is_err() {
                skipped += 1;
                continue;
            }
            if name <= after {
                continue;
            }
            let metadata = match self.root.leaf(&fd, name) {
                Ok(metadata) => metadata,
                // Gone since the scan, or a mount point: not listed.
                Err(Errno::NOENT | Errno::XDEV) => continue,
                Err(error) => return Err(os_error(error)),
            };
            let Ok(info) = self.root.info(name, &metadata) else {
                continue;
            };
            entries.insert(name.to_owned(), info);
            if entries.len() > cap {
                entries.pop_last();
                more = true;
            }
        }
        Page::fit(
            entries.into_values().collect(),
            more,
            limits.list_bytes as usize,
            skipped,
            |info| format!("{scope}:{}", info.name),
        )
    }

    pub fn stat(&self, path: &str) -> Result<FileInfo> {
        if path.is_empty() {
            return self.root.info("", &self.root.identity);
        }
        let (parent, name) = self.root.parent(path)?;
        let stat = self.root.leaf(&parent, name).map_err(os_error)?;
        self.root.info(name, &stat)
    }

    pub fn read(&self, args: Read, limits: &Limits) -> Result<ByteRange> {
        let mut file = self.root.regular(&args.path)?;
        let length = file.metadata().map_err(io_error)?.len();
        if length > limits.file_bytes {
            return Err(Error::LimitExceeded);
        }
        read_file(&mut file, length, args.offset, args.limit, limits)
    }

    pub fn write(&self, args: Write, limits: &Limits) -> Result<Written> {
        let mode = file_mode(args.mode)?;
        let bytes = args.data.as_slice();
        if bytes.len() > limits.chunk_bytes as usize || bytes.len() as u64 > limits.file_bytes {
            return Err(Error::LimitExceeded);
        }
        let mut stage = Staging::new(&self.root)?;
        stage.file.write_all(bytes).map_err(io_error)?;
        self.publish(&args.path, &mut stage, args.replace, mode)?;
        Ok(Written {
            bytes: bytes.len() as u32,
        })
    }

    /// Resolve the destination's parent afresh and publish into it.
    fn publish(&self, path: &str, stage: &mut Staging, replace: bool, mode: Mode) -> Result<()> {
        let (parent, name) = self.root.parent(path)?;
        let expected = self.root.allow_destination(&parent, name)?;
        stage.publish(&parent, name, replace, mode, || {
            self.root.unchanged(&parent, name, expected.as_ref())
        })
    }

    pub fn mkdir(&self, args: Mkdir) -> Result<Empty> {
        let (parent, name) = self.root.parent(&args.path)?;
        fs::mkdirat(&parent, name, file_mode(args.mode)?).map_err(os_error)?;
        parent.sync_all().map_err(io_error)?;
        Ok(Empty {})
    }

    pub fn delete(&self, path: &str) -> Result<Empty> {
        let (parent, name) = self.root.parent(path)?;
        let checked = self.root.checked_leaf(&parent, name).map_err(os_error)?;
        self.root.remove(&parent, name, &checked)?;
        parent.sync_all().map_err(io_error)?;
        Ok(Empty {})
    }

    pub fn upload(
        &mut self,
        args: Upload,
        identity: u64,
        limits: &Limits,
    ) -> Result<serde_json::Value> {
        let (transfer, offset) = match args {
            Upload::Begin(args) => {
                let lifetime = self.admit(limits)?;
                let check =
                    Verifier::new(args.manifest, limits.transfer_bytes.min(limits.file_bytes))?;
                // Fail early on a bad destination. Finish resolves it again.
                let (parent, name) = self.root.parent(&args.path)?;
                self.root.allow_destination(&parent, name)?;
                drop(parent);
                let stage = Staging::new(&self.root)?;
                self.uploads.insert(
                    identity,
                    Transfer {
                        lifetime,
                        value: PendingUpload {
                            path: args.path,
                            replace: args.replace,
                            mode: file_mode(args.mode)?,
                            stage,
                            check,
                        },
                    },
                );
                (identity, 0)
            }
            Upload::Chunk(args) => {
                let pending = self
                    .uploads
                    .get_mut(&args.transfer)
                    .ok_or(Error::NotFound)?;
                let upload = &mut pending.value;
                if args.data.as_slice().len() > limits.chunk_bytes as usize {
                    return Err(Error::LimitExceeded);
                }
                upload.check.check(args.offset, &args.data)?;
                // Offset-based writes can retry after a partial error without appending.
                upload
                    .stage
                    .file
                    .seek(SeekFrom::Start(args.offset))
                    .map_err(io_error)?;
                upload
                    .stage
                    .file
                    .write_all(args.data.as_slice())
                    .map_err(io_error)?;
                upload.check.chunk(args.offset, &args.data)?;
                pending.lifetime.touch();
                (args.transfer, upload.check.offset())
            }
            Upload::Status(args) => (
                args.transfer,
                self.uploads
                    .get(&args.transfer)
                    .ok_or(Error::NotFound)?
                    .value
                    .check
                    .offset(),
            ),
            Upload::Finish(args) => {
                let mut upload = self
                    .uploads
                    .remove(&args.transfer)
                    .ok_or(Error::NotFound)?
                    .value;
                upload.check.finish()?;
                upload.stage.verify(upload.check.manifest())?;
                self.publish(&upload.path, &mut upload.stage, upload.replace, upload.mode)?;
                (args.transfer, upload.check.offset())
            }
            Upload::Abort(args) => {
                self.uploads.remove(&args.transfer).ok_or(Error::NotFound)?;
                return json(Empty {});
            }
            Upload::Unknown => return Err(Error::CapabilityUnsupported),
        };
        json(TransferPosition { transfer, offset })
    }

    pub fn download(
        &mut self,
        args: Download,
        identity: u64,
        limits: &Limits,
    ) -> Result<serde_json::Value> {
        match args {
            Download::Open(args) => {
                let lifetime = self.admit(limits)?;
                let source = self.root.regular(&args.path)?;
                let max = limits.file_bytes.min(limits.transfer_bytes);
                if source.metadata().map_err(io_error)?.len() > max {
                    return Err(Error::LimitExceeded);
                }
                let mut stage = Staging::new(&self.root)?;
                stage.unlink_staging()?;
                let mut file = stage.file.try_clone().map_err(io_error)?;
                let mut digest = Sha256::new();
                let mut source = source.take(max + 1);
                let mut bytes = 0;
                let mut buffer = vec![0; CHUNK_BYTES];
                loop {
                    let count = source.read(&mut buffer).map_err(io_error)?;
                    if count == 0 {
                        break;
                    }
                    bytes += count as u64;
                    if bytes > max {
                        return Err(Error::LimitExceeded);
                    }
                    digest.update(&buffer[..count]);
                    file.write_all(&buffer[..count]).map_err(io_error)?;
                }
                let manifest = Manifest {
                    bytes,
                    sha256: format!("{:x}", digest.finalize()),
                };
                self.downloads.insert(
                    identity,
                    Transfer {
                        lifetime,
                        value: PendingDownload {
                            file,
                            manifest: manifest.clone(),
                        },
                    },
                );
                json(DownloadReady {
                    transfer: identity,
                    manifest,
                })
            }
            Download::Read(args) => {
                let pending = self
                    .downloads
                    .get_mut(&args.transfer)
                    .ok_or(Error::NotFound)?;
                let download = &mut pending.value;
                let range = read_file(
                    &mut download.file,
                    download.manifest.bytes,
                    args.offset,
                    args.limit,
                    limits,
                )?;
                pending.lifetime.touch();
                json(range)
            }
            Download::Close(args) => {
                self.downloads
                    .remove(&args.transfer)
                    .ok_or(Error::NotFound)?;
                json(Empty {})
            }
            Download::Unknown => Err(Error::CapabilityUnsupported),
        }
    }
}

fn read_file(
    file: &mut File,
    length: u64,
    offset: u64,
    limit: u32,
    limits: &Limits,
) -> Result<ByteRange> {
    let count = chunk_limit(limit, limits.chunk_bytes)?;
    if offset > length {
        return Err(Error::InvalidRequest);
    }
    file.seek(SeekFrom::Start(offset)).map_err(io_error)?;
    let mut buffer = vec![0; count.min((length - offset) as usize)];
    file.read_exact(&mut buffer).map_err(io_error)?;
    let eof = offset + buffer.len() as u64 == length;
    Ok(ByteRange {
        offset,
        data: Bytes::new(buffer)?,
        eof,
    })
}

fn chunk_limit(requested: u32, max: u32) -> Result<usize> {
    if requested == 0 || requested > max {
        return Err(Error::LimitExceeded);
    }
    Ok(requested as usize)
}

pub(crate) fn json(value: impl serde::Serialize) -> Result<serde_json::Value> {
    serde_json::to_value(value).map_err(|_| Error::Io)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::FileExt;

    #[test]
    fn component_walk_refuses_links_and_resolves_afresh() {
        // The walk is the macOS resolver and the Linux fallback when openat2
        // is unavailable, so it runs on every platform here.
        let root = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        let outside = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        std::fs::create_dir_all(root.path().join("a/b")).unwrap();
        std::fs::write(root.path().join("a/b/f"), b"inside").unwrap();
        std::fs::write(outside.path().join("f"), b"outside").unwrap();
        std::os::unix::fs::symlink(outside.path(), root.path().join("a/link")).unwrap();
        std::os::unix::fs::symlink(outside.path().join("f"), root.path().join("a/b/leaf")).unwrap();
        let resolver = Root::open(root.path()).unwrap();
        assert!(resolver.walk(&["a", "b"], DIRECTORY).is_ok());
        assert!(resolver.walk(&["a", "b", "f"], DATA_FILE).is_ok());
        for parts in [&["a", "link"][..], &["a", "link", "f"]] {
            assert!(matches!(
                resolver.walk(parts, DATA_FILE),
                Err(Error::InvalidPath)
            ));
        }
        assert!(matches!(
            resolver.walk(&["a", "b", "leaf"], DATA_FILE),
            Err(Error::InvalidPath)
        ));
        // A directory moved out between two resolutions is not found again.
        std::fs::rename(root.path().join("a/b"), outside.path().join("b")).unwrap();
        assert!(matches!(
            resolver.walk(&["a", "b", "f"], DATA_FILE),
            Err(Error::NotFound)
        ));
    }

    #[test]
    fn leaf_metadata_follows_no_link() {
        let root = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        std::fs::write(root.path().join("f"), b"inside").unwrap();
        std::os::unix::fs::symlink("/", root.path().join("link")).unwrap();
        let resolver = Root::open(root.path()).unwrap();
        let file = resolver.leaf(&resolver.file, "f").unwrap();
        assert_eq!(resolver.info("f", &file).unwrap().kind, FileKind::File);
        let link = resolver.leaf(&resolver.file, "link").unwrap();
        assert_eq!(FileType::from_raw_mode(link.st_mode), FileType::Symlink);
        assert_eq!(resolver.info("link", &link).unwrap().kind, FileKind::Other);
        assert_eq!(
            resolver.leaf(&resolver.file, "gone").err(),
            Some(Errno::NOENT)
        );
    }

    /// A mount point at the leaf is refused. On Linux resolution itself
    /// refuses it, not only the device check, so a same-filesystem bind
    /// mount is refused too; `/proc` stands in for a mount below the root,
    /// since a same-device bind mount needs privileges this suite lacks.
    /// Elsewhere the device check refuses `/dev`.
    #[test]
    fn leaf_metadata_does_not_cross_a_mount() {
        let mount = if cfg!(target_os = "linux") {
            "proc"
        } else {
            "dev"
        };
        #[cfg(target_os = "linux")]
        {
            use rustix::fs::ResolveFlags;
            let resolver = Root::open(OsPath::new("/")).unwrap();
            let probe = fs::openat2(
                &resolver.file,
                ".",
                DIRECTORY,
                Mode::empty(),
                ResolveFlags::BENEATH,
            );
            if let Err(Errno::NOSYS | Errno::PERM) = probe {
                eprintln!("openat2 unavailable: the documented fallback applies");
            } else {
                assert_eq!(
                    resolver.leaf(&resolver.file, mount).err(),
                    Some(Errno::XDEV)
                );
            }
        }
        let files = Files::new(OsPath::new("/"), Precondition::Verify).unwrap();
        assert!(matches!(files.stat(mount), Err(Error::InvalidPath)));
        let page = files
            .list(
                List {
                    path: String::new(),
                    cursor: None,
                    limit: 128,
                },
                &Limits::default(),
            )
            .unwrap();
        assert!(page.entries.iter().all(|info| info.name != mount));
    }

    /// The leaf type check holds at the time of the call. The agent narrows
    /// the window by re-verifying the name immediately before it removes or
    /// replaces it: an entry swapped after the check, for a symbolic link or
    /// for another regular file, is refused with `conflict` and left alone.
    /// The window between that re-verification and the mutation remains and
    /// is the supervisor's to exclude.
    #[test]
    fn mutations_by_name_reverify_the_checked_leaf() {
        let root = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        let outside = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        std::fs::write(outside.path().join("sentinel"), b"outside").unwrap();
        let files = Files::new(root.path(), Precondition::Unverified).unwrap();
        type Swap = fn(&OsPath, &OsPath);
        let swaps: [(&str, Swap); 2] = [
            ("link", |victim, outside| {
                std::fs::remove_file(victim).unwrap();
                std::os::unix::fs::symlink(outside.join("sentinel"), victim).unwrap();
            }),
            ("other", |victim, _| {
                std::fs::remove_file(victim).unwrap();
                std::fs::write(victim, b"another file").unwrap();
            }),
        ];
        for (label, swap) in swaps {
            let victim = root.path().join("victim");
            std::fs::write(&victim, b"inside").unwrap();
            let (parent, name) = files.root.parent("victim").unwrap();
            let checked = files.root.checked_leaf(&parent, name).unwrap();
            assert_eq!(
                files.root.info(name, &checked.stat).unwrap().kind,
                FileKind::File
            );
            swap(&victim, outside.path());
            assert_eq!(
                files.root.remove(&parent, name, &checked),
                Err(Error::Conflict),
                "delete after a swap for {label}"
            );
            assert!(std::fs::symlink_metadata(&victim).is_ok(), "{label} kept");

            // Replacement publication re-verifies the destination too.
            std::fs::remove_file(&victim).unwrap();
            std::fs::write(&victim, b"inside").unwrap();
            let expected = files.root.allow_destination(&parent, name).unwrap();
            assert!(expected.is_some());
            swap(&victim, outside.path());
            let mut stage = Staging::new(&files.root).unwrap();
            stage.file.write_all(b"published").unwrap();
            let result = stage.publish(&parent, name, true, file_mode(0o600).unwrap(), || {
                files.root.unchanged(&parent, name, expected.as_ref())
            });
            assert_eq!(
                result,
                Err(Error::Conflict),
                "replace after a swap for {label}"
            );
            assert_ne!(
                std::fs::read(&victim).ok().as_deref(),
                Some(&b"published"[..])
            );
            drop(stage);
            std::fs::remove_file(&victim).unwrap();
        }
        // An absent destination that appears before publication is refused.
        let (parent, name) = files.root.parent("late").unwrap();
        let expected = files.root.allow_destination(&parent, name).unwrap();
        assert!(expected.is_none());
        std::os::unix::fs::symlink(outside.path().join("sentinel"), root.path().join("late"))
            .unwrap();
        let mut stage = Staging::new(&files.root).unwrap();
        let result = stage.publish(&parent, name, true, file_mode(0o600).unwrap(), || {
            files.root.unchanged(&parent, name, expected.as_ref())
        });
        assert_eq!(result, Err(Error::Conflict));
        drop(stage);
        assert_eq!(
            std::fs::read(outside.path().join("sentinel")).unwrap(),
            b"outside"
        );
        // No staging name is left behind.
        let left: Vec<_> = std::fs::read_dir(root.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(left, vec![std::ffi::OsString::from("late")]);
    }

    /// The mount precondition is checked when the workspace is opened. A
    /// temporary directory is not the root of a mount and is refused; the
    /// filesystem root and `/dev` (and the data volume on macOS) are mount
    /// roots on Linux and macOS and are accepted. This needs no privileges.
    #[test]
    fn workspace_must_be_a_mount_root() {
        let root = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        assert!(matches!(
            Files::new(root.path(), Precondition::Verify),
            Err(Refusal::NotMountRoot)
        ));
        std::fs::create_dir(root.path().join("nested")).unwrap();
        assert!(matches!(
            Files::new(&root.path().join("nested"), Precondition::Verify),
            Err(Refusal::NotMountRoot)
        ));
        let mut mounts = vec!["/", "/dev"];
        if cfg!(target_os = "macos") {
            // The data volume has the same `st_dev` as `/` and its `..` is
            // on that device: only the kernel's answer recognizes it.
            mounts.push("/System/Volumes/Data");
        }
        for mount in mounts {
            assert!(
                Files::new(OsPath::new(mount), Precondition::Verify).is_ok(),
                "{mount} is a mount root"
            );
        }
        assert!(Files::new(root.path(), Precondition::Unverified).is_ok());
    }

    /// A `chroot` directory on an ordinary mount has `..` resolving to
    /// itself, which an inference from `..` accepted. The kernel's answer
    /// is the only evidence: nothing in the check reads `..` or compares
    /// devices.
    #[test]
    fn mount_root_check_infers_nothing_from_the_parent() {
        let source = include_str!("files.rs");
        let check = &source[source.find("fn mount_root(&self)").unwrap()..];
        let check = &check[..check.find("\n    }\n").unwrap()];
        assert!(!check.contains("\"..\""), "{check}");
        assert!(!check.contains("st_dev"), "{check}");
        assert!(!check.contains("same_inode"), "{check}");
    }

    /// Linux: only `STATX_ATTR_MOUNT_ROOT` reported as supported and set
    /// accepts. An old kernel without the attribute in the mask, a sandbox
    /// that filters `statx`, and every error refuse as unverified.
    #[cfg(target_os = "linux")]
    #[test]
    fn mount_root_accepts_only_a_positive_kernel_answer() {
        use rustix::fs::StatxAttributes as A;
        let mount = A::MOUNT_ROOT;
        let other = A::IMMUTABLE;
        assert_eq!(statx_mount_root(Ok((mount, mount))), MountRoot::Yes);
        assert_eq!(statx_mount_root(Ok((mount | other, mount))), MountRoot::Yes);
        assert_eq!(statx_mount_root(Ok((mount, A::empty()))), MountRoot::No);
        assert_eq!(statx_mount_root(Ok((mount, other))), MountRoot::No);
        // Not in the mask: the kernel does not report the attribute, even
        // if the bit happens to be set.
        assert_eq!(
            statx_mount_root(Ok((A::empty(), A::empty()))),
            MountRoot::Unverified
        );
        assert_eq!(
            statx_mount_root(Ok((A::empty(), mount))),
            MountRoot::Unverified
        );
        assert_eq!(statx_mount_root(Ok((other, mount))), MountRoot::Unverified);
        for error in [
            Errno::NOSYS,
            Errno::PERM,
            Errno::ACCESS,
            Errno::INVAL,
            Errno::IO,
        ] {
            assert_eq!(
                statx_mount_root(Err(error)),
                MountRoot::Unverified,
                "{error:?}"
            );
        }
    }

    /// macOS: only a returned mount status with `DIR_MNTSTATUS_MNTPOINT`
    /// accepts. A status the kernel did not return and every error refuse
    /// as unverified; a trigger flag alone is not a mount point.
    #[cfg(target_os = "macos")]
    #[test]
    fn mount_root_accepts_only_a_positive_kernel_answer() {
        const TRIGGER: u32 = 0x2;
        assert_eq!(
            mount_status_mount_root(Ok(Some(libc::DIR_MNTSTATUS_MNTPOINT))),
            MountRoot::Yes
        );
        assert_eq!(
            mount_status_mount_root(Ok(Some(libc::DIR_MNTSTATUS_MNTPOINT | TRIGGER))),
            MountRoot::Yes
        );
        assert_eq!(mount_status_mount_root(Ok(Some(0))), MountRoot::No);
        assert_eq!(mount_status_mount_root(Ok(Some(TRIGGER))), MountRoot::No);
        assert_eq!(mount_status_mount_root(Ok(None)), MountRoot::Unverified);
        for error in [
            Errno::NOSYS,
            Errno::PERM,
            Errno::ACCESS,
            Errno::INVAL,
            Errno::IO,
        ] {
            assert_eq!(
                mount_status_mount_root(Err(error)),
                MountRoot::Unverified,
                "{error:?}"
            );
        }
        // The live kernel answer for a firmlink and an ordinary directory.
        for directory in ["/Users", "/Applications", "/private/tmp"] {
            let file = File::open(directory).unwrap();
            assert_eq!(dir_mount_status(&file), Ok(Some(0)), "{directory}");
        }
        for mount in ["/", "/dev", "/System/Volumes/Data"] {
            let file = File::open(mount).unwrap();
            assert_eq!(
                mount_status_mount_root(dir_mount_status(&file)),
                MountRoot::Yes,
                "{mount}"
            );
        }
    }

    /// The re-verification before a mutation uses the same lookup as the
    /// first check, so it does not traverse a mount at the leaf. Installing
    /// a mount needs privileges, so a leaf that is already a mount point
    /// stands in for one installed after the check: `/proc` on Linux, `/dev`
    /// on macOS, with the expectation taken from the mounted filesystem's
    /// root. A lookup that traversed the mount (`fstatat`) would match it
    /// and let the mutation proceed; this one refuses with `invalid_path`.
    #[test]
    fn reverification_does_not_traverse_a_leaf_mount() {
        let mount = if cfg!(target_os = "linux") {
            "proc"
        } else {
            "dev"
        };
        let files = Files::new(OsPath::new("/"), Precondition::Verify).unwrap();
        let root = &files.root;
        let traversed = Checked {
            stat: fs::statat(&root.file, mount, AtFlags::SYMLINK_NOFOLLOW).unwrap(),
            #[cfg(target_os = "linux")]
            _pin: Some(
                fs::openat(
                    &root.file,
                    mount,
                    OFlags::PATH | OFlags::CLOEXEC,
                    Mode::empty(),
                )
                .unwrap()
                .into(),
            ),
        };
        assert_eq!(
            root.unchanged(&root.file, mount, Some(&traversed)),
            Err(Error::InvalidPath)
        );
        assert_eq!(
            root.unchanged(&root.file, mount, None),
            Err(Error::InvalidPath)
        );
    }

    #[test]
    fn upload_finish_checks_staged_digest_and_length_after_last_chunk() {
        let root = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        let mut files = Files::new(root.path(), Precondition::Unverified).unwrap();
        let limits = Limits::default();
        for (id, tamper) in [
            (1, b"XYZ".as_slice()),
            (2, b"several extra bytes".as_slice()),
        ] {
            files
                .upload(
                    Upload::Begin(UploadBegin {
                        path: "upload".to_owned(),
                        manifest: Manifest::of(b"abc"),
                        replace: false,
                        mode: 0o640,
                    }),
                    id,
                    &limits,
                )
                .unwrap();
            files
                .upload(
                    Upload::Chunk(UploadChunk {
                        transfer: id,
                        offset: 0,
                        data: Bytes::new(b"abc".to_vec()).unwrap(),
                    }),
                    id + 2,
                    &limits,
                )
                .unwrap();
            // The test owns a duplicate of the staging descriptor. In a
            // named-staging adapter this models an independent writer.
            let stage = &files.uploads.get(&id).unwrap().value.stage.file;
            stage.write_all_at(tamper, 0).unwrap();
            assert_eq!(
                files.upload(Upload::Finish(TransferId { transfer: id }), id + 4, &limits),
                Err(Error::IntegrityMismatch)
            );
            assert!(!root.path().join("upload").exists());
        }
    }
}
