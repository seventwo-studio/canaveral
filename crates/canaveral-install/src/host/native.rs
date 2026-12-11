//! The native host runs as root and upholds invariant I: root never resolves
//! a path that a less privileged party can influence.
//!
//! Every filesystem action opens the host root once and then walks one
//! component at a time with `openat(O_NOFOLLOW | O_DIRECTORY)`. Each
//! directory descriptor is verified before it is used: owned by root, not
//! writable by group or others and, on macOS, carrying no ACL entry that
//! grants write access. The final action (`statat`, `openat`, `mkdirat`,
//! `renameat`, `unlinkat`, `symlinkat`, `readlinkat`, `fchown`, `fchmod`) is
//! relative to that verified parent descriptor, and nothing is reopened by
//! name after it was checked. On Linux, POSIX ACLs need no separate check:
//! the group mode bits of a file with an ACL report its mask, so any named
//! entry granting write sets them.
//!
//! Recursive removal and the state backup copy use one walk that opens each
//! child with `O_NOFOLLOW` (`openat2` with `RESOLVE_BENEATH`,
//! `RESOLVE_NO_SYMLINKS` and `RESOLVE_NO_XDEV` on Linux where available) and
//! checks the mount of every descriptor it traverses against the mount of
//! the starting directory.

use super::{Entry, Host, Kind, Output, MAX_BINARY, ROOT, SCRATCH};
use crate::{layout::BIND, Error, Layout, Platform, Result, StateFormat, SETUP_FILE};
use rustix::{
    fd::{AsFd, OwnedFd},
    fs::{self as sys, AtFlags, FileType, Mode, OFlags},
    io::Errno,
    process::{geteuid, Gid, Uid},
};
use std::{
    ffi::{CStr, CString, OsStr},
    fs::{self, File},
    io::{self, IsTerminal, Read, Write},
    net::{SocketAddr, TcpStream},
    os::unix::{ffi::OsStrExt, process::CommandExt},
    path::PathBuf,
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

#[cfg(target_os = "macos")]
mod macos;

const COMMAND_PATH: &str = "/usr/sbin:/usr/bin:/sbin:/bin";
/// Deeper trees are refused rather than walked. The daemon's state is a few
/// levels deep, and the limit bounds descriptors held by one walk.
const MAX_DEPTH: usize = 64;
/// Passes over a directory before removal gives up on entries that keep
/// appearing. The service is stopped, so one pass normally suffices.
const MAX_PASSES: usize = 16;

pub struct NativeHost {
    root: PathBuf,
    owner: (u32, u32),
    candidate: Option<StateFormat>,
}

fn errno(error: Errno) -> Error {
    Error::Io(error.into())
}

fn open_flags() -> OFlags {
    OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC
}

fn open_dir_at(parent: impl AsFd, name: impl rustix::path::Arg) -> rustix::io::Result<OwnedFd> {
    sys::openat(
        parent,
        name,
        open_flags() | OFlags::DIRECTORY,
        Mode::empty(),
    )
}

// Stat field widths differ between Linux and macOS.
#[allow(clippy::unnecessary_cast)]
fn mode_of(stat: &sys::Stat) -> u32 {
    stat.st_mode as u32
}

#[allow(clippy::unnecessary_cast)]
fn device_of(stat: &sys::Stat) -> u64 {
    stat.st_dev as u64
}

#[allow(clippy::unnecessary_cast)]
fn inode_of(stat: &sys::Stat) -> u64 {
    stat.st_ino as u64
}

fn entry_of(stat: &sys::Stat) -> Entry {
    let kind = match FileType::from_raw_mode(stat.st_mode as _) {
        FileType::RegularFile => Kind::File,
        FileType::Directory => Kind::Directory,
        FileType::Symlink => Kind::Symlink,
        _ => Kind::Other,
    };
    Entry {
        kind,
        uid: stat.st_uid,
        gid: stat.st_gid,
        mode: mode_of(stat) & 0o7777,
    }
}

/// Splits an absolute logical path into its ancestors and final component.
fn split(logical: &str) -> Result<(Vec<&str>, &str)> {
    let foreign = || Error::Foreign(logical.into());
    let parts: Vec<&str> = logical
        .strip_prefix('/')
        .ok_or_else(foreign)?
        .split('/')
        .collect();
    if parts
        .iter()
        .any(|part| part.is_empty() || *part == "." || *part == "..")
    {
        return Err(foreign());
    }
    let (leaf, ancestors) = parts.split_last().ok_or_else(foreign)?;
    Ok((ancestors.to_vec(), leaf))
}

/// Whether an ACL lets anyone change the descriptor's contents, owner, mode
/// or ACL. Linux reports ACL grants through the group mode bits.
fn acl_grants_write(_fd: &OwnedFd) -> Result<bool> {
    #[cfg(target_os = "macos")]
    return Ok(macos::acl_grants_write(_fd)?);
    #[cfg(not(target_os = "macos"))]
    Ok(false)
}

impl NativeHost {
    /// Authorizes an operation against the actual machine.
    pub fn new() -> Result<Self> {
        Self::authorize(geteuid().as_raw())
    }

    /// The state formats compiled into the candidate build. The installer
    /// compares them with the installed release instead of executing the image.
    pub fn with_state_format(mut self, format: StateFormat) -> Self {
        self.candidate = Some(format);
        self
    }

    fn authorize(uid: u32) -> Result<Self> {
        if uid != ROOT.0 {
            return Err(Error::RootRequired);
        }
        Ok(Self {
            root: "/".into(),
            owner: ROOT,
            candidate: None,
        })
    }

    #[cfg(test)]
    fn for_test(root: PathBuf) -> Self {
        Self {
            root,
            owner: (geteuid().as_raw(), rustix::process::getegid().as_raw()),
            candidate: None,
        }
    }

    #[cfg(test)]
    fn path(&self, logical: &str) -> PathBuf {
        self.root.join(logical.trim_start_matches('/'))
    }

    /// A directory root may resolve through: owned by root and writable by
    /// no one else, through either its mode or an ACL.
    fn verify_directory(&self, directory: &OwnedFd, shown: &str) -> Result<()> {
        let stat = sys::fstat(directory).map_err(errno)?;
        if FileType::from_raw_mode(stat.st_mode as _) != FileType::Directory
            || stat.st_uid != self.owner.0
            || mode_of(&stat) & 0o022 != 0
            || acl_grants_write(directory)?
        {
            return Err(Error::Foreign(shown.into()));
        }
        Ok(())
    }

    fn root_directory(&self) -> Result<OwnedFd> {
        let root = sys::open(
            &self.root,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(errno)?;
        self.verify_directory(&root, "/")?;
        Ok(root)
    }

    /// Opens the verified parent of `logical`. `None` means an ancestor is absent.
    fn parent<'a>(&self, logical: &'a str) -> Result<Option<(OwnedFd, &'a str)>> {
        let (ancestors, leaf) = split(logical)?;
        let mut directory = self.root_directory()?;
        let mut shown = String::new();
        for name in ancestors {
            shown.push('/');
            shown.push_str(name);
            directory = match open_dir_at(&directory, name) {
                Ok(next) => next,
                Err(Errno::NOENT) => return Ok(None),
                Err(Errno::NOTDIR | Errno::LOOP) => return Err(Error::Foreign(shown)),
                Err(error) => return Err(errno(error)),
            };
            self.verify_directory(&directory, &shown)?;
        }
        Ok(Some((directory, leaf)))
    }

    fn required_parent<'a>(&self, logical: &'a str) -> Result<(OwnedFd, &'a str)> {
        self.parent(logical)?
            .ok_or_else(|| Error::Io(io::ErrorKind::NotFound.into()))
    }

    /// Opens a root-controlled directory and verifies it like an ancestor.
    fn verified_directory(&self, logical: &str) -> Result<Option<OwnedFd>> {
        let Some((parent, leaf)) = self.parent(logical)? else {
            return Ok(None);
        };
        let directory = match open_dir_at(&parent, leaf) {
            Ok(directory) => directory,
            Err(Errno::NOENT) => return Ok(None),
            Err(Errno::NOTDIR | Errno::LOOP) => return Err(Error::Foreign(logical.into())),
            Err(error) => return Err(errno(error)),
        };
        self.verify_directory(&directory, logical)?;
        Ok(Some(directory))
    }
}

fn read_limited(file: File, limit: usize) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    file.take(limit as u64 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > limit {
        return Err(Error::Invalid("installer file exceeds the size limit"));
    }
    Ok(bytes)
}

fn readonly(directory: &OwnedFd) -> Result<bool> {
    let stats = sys::fstatvfs(directory).map_err(errno)?;
    Ok(stats.f_flag.contains(sys::StatVfsMountFlags::RDONLY))
}

/// The filesystem a descriptor lives on. Linux also compares mount IDs, so
/// a bind mount of the same filesystem is a different mount.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Mount {
    device: u64,
    id: u64,
}

fn mount_of(directory: &OwnedFd) -> Result<Mount> {
    let stat = sys::fstat(directory).map_err(errno)?;
    Ok(Mount {
        device: device_of(&stat),
        id: mount_id(directory)?,
    })
}

#[cfg(target_os = "linux")]
fn mount_id(directory: &OwnedFd) -> Result<u64> {
    use std::os::fd::AsRawFd;
    match sys::statx(directory, "", AtFlags::EMPTY_PATH, sys::StatxFlags::MNT_ID) {
        Ok(stat) if stat.stx_mask & sys::StatxFlags::MNT_ID.bits() != 0 => {
            return Ok(stat.stx_mnt_id)
        }
        Ok(_) | Err(Errno::NOSYS | Errno::INVAL) => {}
        Err(error) => return Err(errno(error)),
    }
    // Kernels before 5.8 report the mount of a descriptor in procfs.
    let info = fs::read_to_string(format!("/proc/self/fdinfo/{}", directory.as_raw_fd()))?;
    info.lines()
        .find_map(|line| line.strip_prefix("mnt_id:"))
        .and_then(|id| id.trim().parse().ok())
        .ok_or(Error::Invalid(
            "could not determine the mount of a directory",
        ))
}

#[cfg(not(target_os = "linux"))]
fn mount_id(_directory: &OwnedFd) -> Result<u64> {
    Ok(0)
}

enum Node {
    Directory(OwnedFd),
    Other,
    Missing,
}

/// Opens `name` in `parent` as a directory on `mount`, never following a
/// symlink or crossing into another mount.
fn open_child(parent: &OwnedFd, name: &CStr, mount: Mount) -> Result<Node> {
    let flags = open_flags() | OFlags::DIRECTORY;
    #[cfg(target_os = "linux")]
    let opened = {
        use sys::ResolveFlags;
        let resolve = ResolveFlags::BENEATH
            | ResolveFlags::NO_SYMLINKS
            | ResolveFlags::NO_MAGICLINKS
            | ResolveFlags::NO_XDEV;
        match sys::openat2(parent, name, flags, Mode::empty(), resolve) {
            // Older kernels and some sandboxes lack openat2. The mount check
            // below still applies to the descriptor.
            Err(Errno::NOSYS | Errno::PERM) => sys::openat(parent, name, flags, Mode::empty()),
            other => other,
        }
    };
    #[cfg(not(target_os = "linux"))]
    let opened = sys::openat(parent, name, flags, Mode::empty());
    let shown = || Error::Foreign(name.to_string_lossy().into_owned());
    match opened {
        Ok(child) if mount_of(&child)? == mount => Ok(Node::Directory(child)),
        Ok(_) | Err(Errno::XDEV) => Err(shown()),
        Err(Errno::NOTDIR | Errno::LOOP) => Ok(Node::Other),
        Err(Errno::NOENT) => Ok(Node::Missing),
        Err(error) => Err(errno(error)),
    }
}

fn names(directory: &OwnedFd) -> Result<Vec<CString>> {
    let mut names = Vec::new();
    for entry in sys::Dir::read_from(directory).map_err(errno)? {
        let entry = entry.map_err(errno)?;
        let name = entry.file_name();
        if name != c"." && name != c".." {
            names.push(name.to_owned());
        }
    }
    Ok(names)
}

/// Removes everything below `directory` in one descriptor-relative walk.
fn remove_contents(directory: &OwnedFd, mount: Mount, depth: usize) -> Result<()> {
    if depth > MAX_DEPTH {
        return Err(Error::Invalid("managed directory tree is too deep"));
    }
    for _ in 0..MAX_PASSES {
        let entries = names(directory)?;
        if entries.is_empty() {
            return sys::fsync(directory).map_err(errno);
        }
        for name in entries {
            match open_child(directory, &name, mount)? {
                Node::Directory(child) => {
                    remove_contents(&child, mount, depth + 1)?;
                    drop(child);
                    match sys::unlinkat(directory, &name, AtFlags::REMOVEDIR) {
                        // Refilled since it was emptied: the next pass sees it.
                        Ok(()) | Err(Errno::NOENT | Errno::NOTEMPTY | Errno::EXIST) => {}
                        Err(error) => return Err(errno(error)),
                    }
                }
                Node::Other => match sys::unlinkat(directory, &name, AtFlags::empty()) {
                    // Retry known races. EPERM can mean the entry is immutable.
                    Ok(()) | Err(Errno::NOENT | Errno::ISDIR) => {}
                    Err(error) => return Err(errno(error)),
                },
                Node::Missing => {}
            }
        }
    }
    Err(Error::Invalid(
        "a managed directory kept changing during removal",
    ))
}

fn preserve(target: &impl AsFd, stat: &sys::Stat) -> Result<()> {
    sys::fchown(
        target,
        Some(Uid::from_raw(stat.st_uid)),
        Some(Gid::from_raw(stat.st_gid)),
    )
    .map_err(errno)?;
    sys::fchmod(target, Mode::from_raw_mode((stat.st_mode & 0o7777) as _)).map_err(errno)
}

/// Copies `source` into a new directory `name` in `parent` with the same
/// walk as removal. Regular files, directories and symlinks are copied with
/// their owners and modes. Sockets, FIFOs and devices are not state.
fn copy_directory(
    source: &OwnedFd,
    parent: &OwnedFd,
    name: &CStr,
    mount: Mount,
    service_uid: u32,
    depth: usize,
) -> Result<()> {
    if depth > MAX_DEPTH {
        return Err(Error::Invalid("managed directory tree is too deep"));
    }
    let stat = sys::fstat(source).map_err(errno)?;
    sys::mkdirat(parent, name, Mode::RWXU).map_err(errno)?;
    let target = open_dir_at(parent, name).map_err(errno)?;
    for entry in names(source)? {
        match open_child(source, &entry, mount)? {
            Node::Directory(child) => {
                copy_directory(&child, &target, &entry, mount, service_uid, depth + 1)?;
            }
            Node::Other => copy_entry(source, &target, &entry, service_uid)?,
            Node::Missing => {}
        }
    }
    preserve(&target, &stat)?;
    sys::fsync(&target).map_err(errno)
}

fn copy_entry(source: &OwnedFd, target: &OwnedFd, name: &CStr, service_uid: u32) -> Result<()> {
    let stat = match sys::statat(source, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(stat) => stat,
        Err(Errno::NOENT) => return Ok(()),
        Err(error) => return Err(errno(error)),
    };
    match FileType::from_raw_mode(stat.st_mode as _) {
        FileType::RegularFile => {
            let input = sys::openat(source, name, open_flags(), Mode::empty()).map_err(errno)?;
            let stat = sys::fstat(&input).map_err(errno)?;
            if FileType::from_raw_mode(stat.st_mode as _) != FileType::RegularFile
                || (stat.st_nlink > 1 && stat.st_uid != service_uid)
            {
                return Err(Error::Foreign(name.to_string_lossy().into_owned()));
            }
            let output = sys::openat(
                target,
                name,
                OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::RUSR | Mode::WUSR,
            )
            .map_err(errno)?;
            let mut output = File::from(output);
            io::copy(&mut File::from(input), &mut output)?;
            preserve(&output, &stat)?;
            output.sync_all()?;
        }
        FileType::Symlink => {
            let link = sys::readlinkat(source, name, Vec::new()).map_err(errno)?;
            sys::symlinkat(link.as_c_str(), target, name).map_err(errno)?;
            sys::chownat(
                target,
                name,
                Some(Uid::from_raw(stat.st_uid)),
                Some(Gid::from_raw(stat.st_gid)),
                AtFlags::SYMLINK_NOFOLLOW,
            )
            .map_err(errno)?;
        }
        _ => {}
    }
    Ok(())
}

/// Opens the running executable once. On Linux, procfs resolves
/// `/proc/self/exe` to the mapped image itself rather than to a name.
#[cfg(target_os = "linux")]
fn running_image() -> Result<File> {
    let image = sys::open(
        "/proc/self/exe",
        OFlags::RDONLY | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(errno)?;
    verified_image(image, None)
}

/// On macOS the kernel reports the vnode mapped at this function's address.
/// The named file is opened without following a final symlink and accepted
/// only if it is that vnode.
#[cfg(target_os = "macos")]
fn running_image() -> Result<File> {
    let running = macos::running_image()?;
    let image = sys::open(&running.path, open_flags(), Mode::empty()).map_err(errno)?;
    verified_image(image, Some((running.device, running.inode)))
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn running_image() -> Result<File> {
    Err(Error::Unsupported)
}

/// Accepts a source image descriptor that is the expected vnode, a regular
/// file, and writable by no one but its owner.
fn verified_image(image: OwnedFd, identity: Option<(u32, u64)>) -> Result<File> {
    let stat = sys::fstat(&image).map_err(errno)?;
    // macOS reports the vnode's device as 32 bits.
    let replaced = identity.is_some_and(|(device, inode)| {
        device_of(&stat) as u32 != device || inode_of(&stat) != inode
    });
    if replaced
        || FileType::from_raw_mode(stat.st_mode as _) != FileType::RegularFile
        || mode_of(&stat) & 0o022 != 0
        || acl_grants_write(&image)?
    {
        return Err(Error::Foreign("the running daemon executable".into()));
    }
    Ok(File::from(image))
}

/// A held private lock file, released on drop.
pub struct NativeLock(File);

impl Drop for NativeLock {
    fn drop(&mut self) {
        // A spawned command holds a copy of the open file description between fork
        // and exec. Closing only this descriptor would leave the flock held.
        let _ = self.0.unlock();
    }
}

impl Host for NativeHost {
    type Lock = NativeLock;

    fn preflight(&self, layout: Layout, install: bool) -> Result<()> {
        if layout.platform == Platform::Linux {
            if self.entry("/run/systemd/system")?.map(|entry| entry.kind) != Some(Kind::Directory)
                || !self
                    .run(
                        "/usr/bin/systemctl",
                        &["show", "--property=Version", "--value"],
                    )
                    .is_ok_and(|output| output.success() && !output.stdout.is_empty())
            {
                return Err(Error::Unsupported);
            }
            if install {
                for path in ["/usr", "/usr/lib"] {
                    let directory = self.verified_directory(path)?.ok_or(Error::Unsupported)?;
                    if readonly(&directory)? {
                        return Err(Error::Unsupported);
                    }
                }
            }
        }
        Ok(())
    }

    fn lock(&self, logical: &str) -> Result<Self::Lock> {
        let (parent, leaf) = self.required_parent(logical)?;
        match sys::mkdirat(&parent, leaf, Mode::RWXU) {
            Ok(()) => sys::fsync(&parent).map_err(errno)?,
            Err(Errno::EXIST) => {}
            Err(error) => return Err(errno(error)),
        }
        let foreign = || Error::Foreign(logical.into());
        let directory = open_dir_at(&parent, leaf).map_err(|error| match error {
            Errno::NOTDIR | Errno::LOOP => foreign(),
            error => errno(error),
        })?;
        let stat = sys::fstat(&directory).map_err(errno)?;
        if FileType::from_raw_mode(stat.st_mode as _) != FileType::Directory
            || stat.st_uid != self.owner.0
            || mode_of(&stat) & 0o7777 != 0o700
            || acl_grants_write(&directory)?
        {
            return Err(foreign());
        }
        let file = sys::openat(
            &directory,
            "lock",
            OFlags::RDWR | OFlags::CREATE | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::RUSR | Mode::WUSR,
        )
        .map_err(|error| match error {
            Errno::LOOP => Error::Foreign(format!("{logical}/lock")),
            error => errno(error),
        })?;
        let stat = sys::fstat(&file).map_err(errno)?;
        if FileType::from_raw_mode(stat.st_mode as _) != FileType::RegularFile
            || stat.st_uid != self.owner.0
            || mode_of(&stat) & 0o7777 != 0o600
            || stat.st_nlink != 1
        {
            return Err(Error::Foreign(format!("{logical}/lock")));
        }
        sys::fsync(&directory).map_err(errno)?;
        let file = File::from(file);
        match file.try_lock() {
            Ok(()) => Ok(NativeLock(file)),
            Err(fs::TryLockError::WouldBlock) => Err(Error::Busy),
            Err(fs::TryLockError::Error(error)) => Err(error.into()),
        }
    }

    fn entry(&self, path: &str) -> Result<Option<Entry>> {
        let Some((parent, leaf)) = self.parent(path)? else {
            return Ok(None);
        };
        match sys::statat(&parent, leaf, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(stat) => Ok(Some(entry_of(&stat))),
            Err(Errno::NOENT) => Ok(None),
            Err(error) => Err(errno(error)),
        }
    }

    fn read(&self, path: &str, limit: usize) -> Result<Vec<u8>> {
        let (parent, leaf) = self.required_parent(path)?;
        let file =
            sys::openat(&parent, leaf, open_flags(), Mode::empty()).map_err(
                |error| match error {
                    Errno::LOOP => Error::Foreign(path.into()),
                    error => errno(error),
                },
            )?;
        if FileType::from_raw_mode(sys::fstat(&file).map_err(errno)?.st_mode as _)
            != FileType::RegularFile
        {
            return Err(Error::Foreign(path.into()));
        }
        read_limited(File::from(file), limit)
    }

    fn link_target(&self, path: &str) -> Result<PathBuf> {
        let (parent, leaf) = self.required_parent(path)?;
        let target = sys::readlinkat(&parent, leaf, Vec::new()).map_err(errno)?;
        Ok(PathBuf::from(OsStr::from_bytes(target.as_bytes())))
    }

    fn create_link(&self, logical: &str, target: &str) -> Result<()> {
        let (parent, leaf) = self.required_parent(logical)?;
        sys::symlinkat(target, &parent, leaf).map_err(errno)?;
        sys::fsync(&parent).map_err(errno)
    }

    fn atomic_write(&self, logical: &str, bytes: &[u8], mode: u32) -> Result<()> {
        let (parent, leaf) = self.required_parent(logical)?;
        let scratch = sys::openat(
            &parent,
            SCRATCH,
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::RUSR | Mode::WUSR,
        )
        .map_err(errno)?;
        let mut file = File::from(scratch);
        file.write_all(bytes)?;
        sys::fchown(
            &file,
            Some(Uid::from_raw(self.owner.0)),
            Some(Gid::from_raw(self.owner.1)),
        )
        .map_err(errno)?;
        sys::fchmod(&file, Mode::from_raw_mode(mode as _)).map_err(errno)?;
        file.sync_all()?;
        #[cfg(target_os = "macos")]
        sys::fcntl_fullfsync(&file).map_err(errno)?;
        sys::renameat(&parent, SCRATCH, &parent, leaf).map_err(errno)?;
        sys::fsync(&parent).map_err(errno)
    }

    fn create_directory(&self, logical: &str) -> Result<()> {
        let (parent, leaf) = self.required_parent(logical)?;
        sys::mkdirat(&parent, leaf, Mode::RWXU).map_err(errno)?;
        sys::fsync(&parent).map_err(errno)
    }

    fn set_directory(&self, logical: &str, mode: u32, owner: (u32, u32)) -> Result<()> {
        let (parent, leaf) = self.required_parent(logical)?;
        let directory = open_dir_at(&parent, leaf).map_err(|error| match error {
            Errno::NOTDIR | Errno::LOOP => Error::Foreign(logical.into()),
            error => errno(error),
        })?;
        sys::fchmod(&directory, Mode::from_raw_mode(mode as _)).map_err(errno)?;
        sys::fchown(
            &directory,
            Some(Uid::from_raw(owner.0)),
            Some(Gid::from_raw(owner.1)),
        )
        .map_err(errno)?;
        sys::fsync(&directory).map_err(errno)
    }

    fn remove_file(&self, logical: &str) -> Result<()> {
        let Some((parent, leaf)) = self.parent(logical)? else {
            return Ok(());
        };
        match sys::unlinkat(&parent, leaf, AtFlags::empty()) {
            Ok(()) => sys::fsync(&parent).map_err(errno),
            Err(Errno::NOENT) => Ok(()),
            Err(error) => Err(errno(error)),
        }
    }

    fn remove_directory(&self, logical: &str, recursive: bool) -> Result<()> {
        let Some((parent, leaf)) = self.parent(logical)? else {
            return Ok(());
        };
        if recursive {
            let name = CString::new(leaf).map_err(|_| Error::Foreign(logical.into()))?;
            match open_child(&parent, &name, mount_of(&parent)?)? {
                Node::Directory(top) => {
                    remove_contents(&top, mount_of(&top)?, 0)?;
                }
                Node::Other => return Err(Error::Foreign(logical.into())),
                Node::Missing => return Ok(()),
            }
        }
        match sys::unlinkat(&parent, leaf, AtFlags::REMOVEDIR) {
            Ok(()) => sys::fsync(&parent).map_err(errno),
            Err(Errno::NOENT) => Ok(()),
            Err(error) => Err(errno(error)),
        }
    }

    fn copy_tree(&self, source: &str, destination: &str, service_uid: u32) -> Result<()> {
        let (from, leaf) = self.required_parent(source)?;
        let name = CString::new(leaf).map_err(|_| Error::Foreign(source.into()))?;
        let Node::Directory(tree) = open_child(&from, &name, mount_of(&from)?)? else {
            return Err(Error::Foreign(source.into()));
        };
        let (to, leaf) = self.required_parent(destination)?;
        let name = CString::new(leaf).map_err(|_| Error::Foreign(destination.into()))?;
        copy_directory(&tree, &to, &name, mount_of(&tree)?, service_uid, 0)?;
        sys::fsync(&to).map_err(errno)
    }

    fn children(&self, logical: &str) -> Result<Vec<String>> {
        let Some(directory) = self.verified_directory(logical)? else {
            return Ok(Vec::new());
        };
        names(&directory)?
            .into_iter()
            .map(|name| {
                name.into_string()
                    .map_err(|_| Error::Foreign(logical.into()))
            })
            .collect()
    }

    fn run(&self, program: &str, args: &[&str]) -> Result<Output> {
        let seconds = if matches!(
            args.first().copied(),
            Some("show" | "print" | "print-disabled")
        ) {
            5
        } else {
            120
        };
        run_command(program, args, None, Duration::from_secs(seconds), None)
    }

    fn run_with_timeout(&self, program: &str, args: &[&str], timeout: Duration) -> Result<Output> {
        run_command(program, args, None, timeout, None)
    }

    fn run_as(
        &self,
        program: &str,
        args: &[&str],
        owner: (u32, u32),
        timeout: Duration,
    ) -> Result<Output> {
        run_command(program, args, Some(owner), timeout, None)
    }

    fn plist_json(&self, bytes: &[u8]) -> Result<Vec<u8>> {
        // dscl normally emits XML. Normalize binary plists with one whole-file
        // conversion rather than relying on plutil's key extraction or JSON
        // handling of opaque Directory Services attributes.
        let record = if bytes.starts_with(b"bplist00") {
            let output = run_command(
                "/usr/bin/plutil",
                &["-convert", "xml1", "-o", "-", "--", "-"],
                None,
                Duration::from_secs(5),
                Some(bytes),
            )?;
            if !output.success() {
                return Err(Error::Invalid(
                    "could not decode the Directory Services plist",
                ));
            }
            crate::directory_plist::parse(&output.stdout)?
        } else {
            crate::directory_plist::parse(bytes)?
        };
        serde_json::to_vec(&record)
            .map_err(|_| Error::Invalid("could not encode the Directory Services record"))
    }

    fn state_format(&self, installed: Option<(&str, (u32, u32))>) -> Option<StateFormat> {
        match installed {
            None => self.candidate.clone(),
            // The child drops to the service account before resolving the
            // root-owned installed path.
            Some((program, owner)) => {
                probe_state_format(program, Some(owner), Duration::from_secs(8))
            }
        }
    }

    fn source_image(&self) -> Result<Vec<u8>> {
        read_limited(running_image()?, MAX_BINARY)
    }

    fn new_marker(&self) -> String {
        uuid::Uuid::new_v4().to_string()
    }

    fn api_ready(&self, deadline: Instant) -> bool {
        probe_api(BIND.parse().expect("loopback"), deadline)
    }

    fn pause(&self) {
        std::thread::sleep(Duration::from_millis(250));
    }

    fn confirm(&self, name: &str) -> Result<bool> {
        if !io::stdin().is_terminal() {
            return Ok(false);
        }
        // Debug formatting escapes control characters in an API-controlled name.
        eprint!("Type the installation name ({name:?}) to delete all state: ");
        io::stderr().flush()?;
        confirm_name(io::stdin().lock(), name)
    }

    fn setup_file(&self, layout: Layout, (uid, gid): (u32, u32)) -> Result<bool> {
        let (parent, leaf) = self.required_parent(layout.state)?;
        let state = open_dir_at(&parent, leaf).map_err(|error| match error {
            Errno::NOTDIR | Errno::LOOP => Error::Foreign(layout.state.into()),
            error => errno(error),
        })?;
        let stat = match sys::statat(&state, SETUP_FILE, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(stat) => stat,
            Err(Errno::NOENT) => return Ok(false),
            Err(error) => return Err(errno(error)),
        };
        if FileType::from_raw_mode(stat.st_mode as _) != FileType::RegularFile
            || stat.st_uid != uid
            || stat.st_gid != gid
            || mode_of(&stat) & 0o7777 != 0o600
            || stat.st_nlink != 1
        {
            return Err(Error::Foreign(format!("{}/{SETUP_FILE}", layout.state)));
        }
        Ok(true)
    }
}

fn remaining(deadline: Instant) -> io::Result<Duration> {
    let time_left = deadline.saturating_duration_since(Instant::now());
    if time_left.is_zero() {
        return Err(io::Error::from(io::ErrorKind::TimedOut));
    }
    Ok(time_left)
}

pub(crate) fn confirm_name(mut stdin: impl io::BufRead, name: &str) -> Result<bool> {
    let mut line = String::new();
    stdin.read_line(&mut line)?;
    Ok(line.trim_end_matches(['\n', '\r']) == name)
}

pub(crate) fn probe_api(address: SocketAddr, deadline: Instant) -> bool {
    // Limit a silent peer to one short attempt while preserving the overall deadline.
    let deadline = deadline.min(Instant::now() + Duration::from_millis(300));
    check_api_response(address, deadline).unwrap_or(false)
}

fn check_api_response(address: SocketAddr, deadline: Instant) -> io::Result<bool> {
    let mut stream = TcpStream::connect_timeout(&address, remaining(deadline)?)?;
    let mut request =
        b"GET /api/v1/installation HTTP/1.1\r\nHost: 127.0.0.1:8080\r\nConnection: close\r\n\r\n"
            .as_slice();
    while !request.is_empty() {
        stream.set_write_timeout(Some(remaining(deadline)?))?;
        let written = stream.write(request)?;
        if written == 0 {
            return Ok(false);
        }
        request = &request[written..];
    }

    let mut response = [0; 256];
    let mut received = 0;
    while received < response.len() {
        stream.set_read_timeout(Some(remaining(deadline)?))?;
        let read = stream.read(&mut response[received..])?;
        if read == 0 {
            return Ok(false);
        }
        received += read;
        if let Some(end) = response[..received].iter().position(|byte| *byte == b'\n') {
            let line = &response[..=end];
            return Ok(line.starts_with(b"HTTP/1.1 401 ")
                && line.ends_with(b"\r\n")
                && Instant::now() < deadline);
        }
    }
    Ok(false)
}

pub(crate) fn probe_state_format(
    program: &str,
    owner: Option<(u32, u32)>,
    timeout: Duration,
) -> Option<StateFormat> {
    let output = run_command(program, &["--state-format-version"], owner, timeout, None).ok()?;
    output.success().then_some(())?;
    let line = std::str::from_utf8(&output.stdout)
        .ok()?
        .strip_suffix('\n')?;
    StateFormat::parse(line)
}

fn nonblocking(fd: impl std::os::fd::AsFd) -> io::Result<()> {
    use rustix::fs::{fcntl_getfl, fcntl_setfl, OFlags};
    let flags = fcntl_getfl(&fd)?;
    fcntl_setfl(fd, flags | OFlags::NONBLOCK)?;
    Ok(())
}

fn capture(pipe: &mut impl Read, output: &mut Vec<u8>) -> io::Result<()> {
    let mut buffer = [0; 4096];
    for _ in 0..16 {
        match pipe.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => {
                let remaining = (64 * 1024usize).saturating_sub(output.len());
                output.extend_from_slice(&buffer[..read.min(remaining)]);
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

fn complete_command(child: &mut Child, mut input: &[u8], deadline: Instant) -> io::Result<Output> {
    let mut stdout = child.stdout.take().expect("piped command output");
    let mut stderr = child.stderr.take().expect("piped command errors");
    let mut stdin = child.stdin.take();
    nonblocking(&stdout)?;
    nonblocking(&stderr)?;
    if let Some(stdin) = &stdin {
        nonblocking(stdin)?;
    }
    let mut result = Output {
        status: None,
        stdout: Vec::new(),
        stderr: Vec::new(),
    };
    loop {
        if let Some(pipe) = &mut stdin {
            match pipe.write(input) {
                Ok(written) => input = &input[written..],
                Err(error) if error.kind() == io::ErrorKind::BrokenPipe => input = &[],
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                    ) => {}
                Err(error) => return Err(error),
            }
            if input.is_empty() {
                stdin = None;
            }
        }
        let status = child.try_wait()?;
        capture(&mut stdout, &mut result.stdout)?;
        capture(&mut stderr, &mut result.stderr)?;
        if let Some(status) = status {
            result.status = status.code();
            return Ok(result);
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(io::Error::from(io::ErrorKind::TimedOut));
        }
        std::thread::sleep(remaining.min(Duration::from_millis(10)));
    }
}

fn run_command(
    program: &str,
    args: &[&str],
    owner: Option<(u32, u32)>,
    timeout: Duration,
    input: Option<&[u8]>,
) -> Result<Output> {
    let fail = || Error::Command(program.into());
    let mut command = Command::new(program);
    command
        .args(args)
        .env_clear()
        .env("PATH", COMMAND_PATH)
        .env("LC_ALL", "C")
        .current_dir("/")
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0);
    if let Some((uid, gid)) = owner {
        // Stable CommandExt::uid also clears supplementary groups when none are specified.
        command.uid(uid).gid(gid);
    }
    let mut child = command.spawn().map_err(|_| fail())?;
    let result = complete_command(
        &mut child,
        input.unwrap_or_default(),
        Instant::now() + timeout,
    );
    if result.is_err() {
        let group = rustix::process::Pid::from_raw(child.id() as i32).expect("positive child PID");
        let _ = rustix::process::kill_process_group(group, rustix::process::Signal::KILL);
        let _ = child.wait();
    }
    result.map_err(|_| fail())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    fn fixture() -> (tempfile::TempDir, NativeHost) {
        let temp = tempfile::tempdir().unwrap();
        let host = NativeHost::for_test(temp.path().canonicalize().unwrap());
        (temp, host)
    }

    fn mode(host: &NativeHost, logical: &str, mode: u32) {
        fs::set_permissions(host.path(logical), fs::Permissions::from_mode(mode)).unwrap();
    }

    #[test]
    fn native_atomic_writes_check_ancestors_and_do_not_reuse_scratch() {
        let (_temp, host) = fixture();
        host.create_directory("/managed").unwrap();
        host.atomic_write("/managed/file", b"first", 0o644).unwrap();
        assert_eq!(host.read("/managed/file", 16).unwrap(), b"first");
        assert_eq!(host.entry("/managed/file").unwrap().unwrap().mode, 0o644);
        let scratch = super::super::scratch_path("/managed");
        host.create_link(&scratch, "/elsewhere").unwrap();
        assert!(host
            .atomic_write("/managed/file", b"second", 0o644)
            .is_err());
        assert_eq!(host.read("/managed/file", 16).unwrap(), b"first");
        host.remove_file(&scratch).unwrap();
        host.atomic_write("/managed/file", b"second", 0o600)
            .unwrap();
        assert_eq!(host.read("/managed/file", 16).unwrap(), b"second");
        host.create_link("/alias", host.path("/managed").to_str().unwrap())
            .unwrap();
        assert!(matches!(
            host.atomic_write("/alias/file", b"foreign", 0o600),
            Err(Error::Foreign(_))
        ));
        host.set_directory("/managed", 0o777, host.owner).unwrap();
        assert!(matches!(
            host.entry("/managed/file"),
            Err(Error::Foreign(_))
        ));
    }

    #[test]
    fn native_operations_never_resolve_through_a_symlinked_or_writable_ancestor() {
        let (_temp, host) = fixture();
        host.create_directory("/managed").unwrap();
        host.atomic_write("/managed/file", b"kept", 0o600).unwrap();
        host.create_directory("/outside").unwrap();
        host.atomic_write("/outside/target", b"outside", 0o600)
            .unwrap();
        // A directory replaced by a symlink is refused by every operation.
        host.create_link("/alias", host.path("/outside").to_str().unwrap())
            .unwrap();
        for result in [
            host.entry("/alias/target").map(drop),
            host.read("/alias/target", 16).map(drop),
            host.link_target("/alias/target").map(drop),
            host.atomic_write("/alias/new", b"new", 0o600),
            host.create_directory("/alias/new"),
            host.create_link("/alias/new", "/elsewhere"),
            host.set_directory("/alias", 0o700, host.owner),
            host.remove_file("/alias/target"),
            host.remove_directory("/alias/target", false),
            host.remove_directory("/alias", true),
            host.copy_tree("/alias", "/copy", host.owner.0),
            host.copy_tree("/managed", "/alias/copy", host.owner.0),
            host.children("/alias").map(drop),
        ] {
            assert!(matches!(result, Err(Error::Foreign(_))), "{result:?}");
        }
        assert_eq!(fs::read(host.path("/outside/target")).unwrap(), b"outside");

        // A directory others can write is not trusted as an ancestor.
        for unsafe_mode in [0o775, 0o757] {
            mode(&host, "/managed", unsafe_mode);
            assert!(matches!(
                host.read("/managed/file", 16),
                Err(Error::Foreign(_))
            ));
        }
        mode(&host, "/managed", 0o755);
        assert_eq!(host.read("/managed/file", 16).unwrap(), b"kept");

        // An ACL that grants write access is refused like a writable mode.
        // Deny entries only remove access. Linux reports a granting ACL
        // through the group mode bits.
        let acl = |args: &[&str]| {
            let program = if cfg!(target_os = "macos") {
                "/bin/chmod"
            } else {
                "setfacl"
            };
            Command::new(program)
                .args(args)
                .arg(host.path("/managed"))
                .status()
                .map(|status| assert!(status.success(), "{program} {args:?}"))
        };
        if cfg!(target_os = "macos") {
            acl(&["+a", "everyone deny delete"]).unwrap();
            assert_eq!(host.read("/managed/file", 16).unwrap(), b"kept");
            acl(&["+a", "everyone allow add_file"]).unwrap();
            assert!(matches!(
                host.read("/managed/file", 16),
                Err(Error::Foreign(_))
            ));
            acl(&["-N"]).unwrap();
        } else if acl(&["-m", "u:nobody:rwx"]).is_ok() {
            assert!(matches!(
                host.read("/managed/file", 16),
                Err(Error::Foreign(_))
            ));
            acl(&["-b"]).unwrap();
            mode(&host, "/managed", 0o755);
        }
        assert_eq!(host.read("/managed/file", 16).unwrap(), b"kept");
    }

    #[test]
    fn private_file_lock_survives_parent_contention_and_rejects_symlink() {
        let (_temp, host) = fixture();
        let parent = File::open(&host.root).unwrap();
        parent.try_lock().unwrap();
        let lock = host.lock("/private-lock").unwrap();
        assert_eq!(host.entry("/private-lock").unwrap().unwrap().mode, 0o700);
        assert_eq!(
            host.entry("/private-lock/lock").unwrap().unwrap().mode,
            0o600
        );
        assert!(matches!(host.lock("/private-lock"), Err(Error::Busy)));
        drop(lock);
        host.lock("/private-lock").unwrap();
        host.remove_file("/private-lock/lock").unwrap();
        host.create_link("/private-lock/lock", "/elsewhere")
            .unwrap();
        assert!(host.lock("/private-lock").is_err());
    }

    #[test]
    fn dropping_the_lock_releases_an_inherited_description() {
        let (_temp, host) = fixture();
        let lock = host.lock("/private-lock").unwrap();
        // Like a spawned command before exec, a duplicate keeps the same open
        // file description alive after the installer's descriptor is closed.
        let inherited = lock.0.try_clone().unwrap();
        drop(lock);
        host.lock("/private-lock").unwrap();
        drop(inherited);
    }

    #[test]
    fn native_setup_file_rejects_hardlinks_and_symlinks() {
        let (_temp, host) = fixture();
        let layout = Platform::Linux.layout();
        let mut logical = String::new();
        for part in layout.state.trim_start_matches('/').split('/') {
            logical = format!("{logical}/{part}");
            host.create_directory(&logical).unwrap();
            mode(&host, &logical, 0o755);
        }
        let path = format!("{}/{SETUP_FILE}", layout.state);
        host.atomic_write(&path, b"fixture", 0o600).unwrap();
        assert!(host.setup_file(layout, host.owner).unwrap());
        let alias = host.path("/alias");
        fs::hard_link(host.path(&path), &alias).unwrap();
        assert!(matches!(
            host.setup_file(layout, host.owner),
            Err(Error::Foreign(_))
        ));
        fs::remove_file(alias).unwrap();
        host.remove_file(&path).unwrap();
        host.create_link(&path, "/elsewhere").unwrap();
        assert!(matches!(
            host.setup_file(layout, host.owner),
            Err(Error::Foreign(_))
        ));
    }

    #[test]
    fn native_purge_is_one_descriptor_walk_that_stays_on_its_mount() {
        let (_temp, host) = fixture();
        host.create_directory("/outside").unwrap();
        host.atomic_write("/outside/target", b"preserve", 0o600)
            .unwrap();
        let outside = host.path("/outside");
        let outside = outside.to_str().unwrap();
        for directory in ["/managed", "/managed/store", "/managed/store/nested"] {
            host.create_directory(directory).unwrap();
        }
        host.atomic_write("/managed/store/nested/rows", b"rows", 0o600)
            .unwrap();
        host.create_link("/managed/link", outside).unwrap();
        host.create_link("/managed/store/file-link", &format!("{outside}/target"))
            .unwrap();
        host.remove_directory("/managed", true).unwrap();
        assert!(host.entry("/managed").unwrap().is_none());
        assert_eq!(host.read("/outside/target", 16).unwrap(), b"preserve");

        #[cfg(target_os = "macos")]
        {
            host.create_directory("/immutable").unwrap();
            host.atomic_write("/immutable/file", b"fixture", 0o600)
                .unwrap();
            let file = host.path("/immutable/file");
            let set_flag = |flag| {
                assert!(Command::new("/usr/bin/chflags")
                    .arg(flag)
                    .arg(&file)
                    .status()
                    .unwrap()
                    .success());
            };
            set_flag("uchg");
            let result = host.remove_directory("/immutable", true);
            set_flag("nouchg");
            assert!(
                matches!(result, Err(Error::Io(error)) if error.raw_os_error() == Some(Errno::PERM.raw_os_error()))
            );
            host.remove_directory("/immutable", true).unwrap();
        }

        // The walk opens each child from its parent's descriptor and refuses
        // one on another mount before reading anything below it.
        let root = sys::open("/", OFlags::RDONLY | OFlags::DIRECTORY, Mode::empty()).unwrap();
        let mount = mount_of(&root).unwrap();
        let other = if cfg!(target_os = "linux") {
            c"proc"
        } else {
            c"dev"
        };
        assert!(matches!(
            open_child(&root, other, mount),
            Err(Error::Foreign(_))
        ));
        let temp = sys::open(
            &host.root,
            OFlags::RDONLY | OFlags::DIRECTORY,
            Mode::empty(),
        )
        .unwrap();
        assert!(matches!(
            open_child(&temp, c"outside", mount_of(&temp).unwrap()),
            Ok(Node::Directory(_))
        ));

        // A tree deeper than the walk's bound is refused, not recursed.
        let mut deep = String::from("/deep");
        host.create_directory(&deep).unwrap();
        for _ in 0..=MAX_DEPTH {
            deep.push_str("/d");
            host.create_directory(&deep).unwrap();
        }
        assert!(matches!(
            host.remove_directory("/deep", true),
            Err(Error::Invalid(_))
        ));
    }

    #[test]
    fn native_copy_tree_preserves_modes_and_copies_links_as_links() {
        let (_temp, host) = fixture();
        for directory in ["/state", "/state/store", "/backup"] {
            host.create_directory(directory).unwrap();
        }
        host.atomic_write("/state/store/rows", b"rows", 0o600)
            .unwrap();
        host.atomic_write("/state/token", b"token", 0o640).unwrap();
        host.atomic_write("/outside", b"outside", 0o600).unwrap();
        host.create_link("/state/link", host.path("/outside").to_str().unwrap())
            .unwrap();
        mode(&host, "/state/store", 0o750);
        let socket = std::os::unix::net::UnixListener::bind(host.path("/state/socket")).unwrap();
        host.copy_tree("/state", "/backup/state", host.owner.0)
            .unwrap();
        drop(socket);
        for (path, bytes) in [("store/rows", &b"rows"[..]), ("token", b"token")] {
            let copy = format!("/backup/state/{path}");
            assert_eq!(host.read(&copy, 16).unwrap(), bytes);
            assert_eq!(
                host.entry(&copy).unwrap(),
                host.entry(&format!("/state/{path}")).unwrap()
            );
        }
        for path in ["", "/store", "/link"] {
            assert_eq!(
                host.entry(&format!("/backup/state{path}")).unwrap(),
                host.entry(&format!("/state{path}")).unwrap()
            );
        }
        assert_eq!(
            host.link_target("/backup/state/link").unwrap(),
            host.path("/outside")
        );
        assert!(host.entry("/backup/state/socket").unwrap().is_none());
        assert!(host
            .copy_tree("/state", "/backup/state", host.owner.0)
            .is_err());
    }

    #[test]
    fn native_copy_tree_refuses_hardlinks_to_foreign_files() {
        let (_temp, host) = fixture();
        host.create_directory("/state").unwrap();
        host.atomic_write("/outside", b"outside", 0o600).unwrap();
        fs::hard_link(host.path("/outside"), host.path("/state/link")).unwrap();
        let other_uid = host.owner.0.wrapping_add(1);
        assert!(matches!(
            host.copy_tree("/state", "/refused", other_uid),
            Err(Error::Foreign(_))
        ));
        assert!(host.entry("/refused/link").unwrap().is_none());
        assert_eq!(host.read("/outside", 16).unwrap(), b"outside");
        host.copy_tree("/state", "/copied", host.owner.0).unwrap();
        assert_eq!(host.read("/copied/link", 16).unwrap(), b"outside");
    }

    #[test]
    fn native_source_image_is_the_verified_running_executable() {
        let (_temp, host) = fixture();
        let executable = std::env::current_exe().unwrap();
        assert!(host.source_image().unwrap() == fs::read(&executable).unwrap());
        let running = fs::metadata(&executable).unwrap();
        let identity = Some((running.dev() as u32, running.ino()));
        #[cfg(target_os = "macos")]
        {
            let image = macos::running_image().unwrap();
            assert_eq!(Some((image.device, image.inode)), identity);
        }
        // A file at the executable's name that is not the running image,
        // for example one swapped in after launch, is refused.
        let temp = tempfile::tempdir().unwrap();
        let copy = temp.path().join("canaverald");
        fs::copy(&executable, &copy).unwrap();
        fs::set_permissions(&copy, fs::Permissions::from_mode(0o755)).unwrap();
        let open = || sys::open(&copy, open_flags(), Mode::empty()).unwrap();
        assert!(matches!(
            verified_image(open(), identity),
            Err(Error::Foreign(_))
        ));
        assert!(verified_image(open(), None).is_ok());
        // An image others can write could change after it is verified.
        fs::set_permissions(&copy, fs::Permissions::from_mode(0o775)).unwrap();
        assert!(matches!(
            verified_image(open(), None),
            Err(Error::Foreign(_))
        ));
    }

    #[test]
    fn native_spawn_enforces_command_timeout() {
        let result = run_command("/bin/sleep", &["5"], None, Duration::from_millis(30), None);
        assert!(matches!(result, Err(Error::Command(_))));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn binary_directory_services_plist_matches_captured_xml() {
        let (_temp, host) = fixture();
        let xml = include_bytes!("../../fixtures/dscl-user.plist");
        // The same captured record encoded by plutil -convert binary1.
        let binary = include_bytes!("../../fixtures/dscl-user.binary.plist");
        let expected = crate::directory_plist::parse(xml).unwrap();
        let result = host.plist_json(binary).unwrap();
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&result).unwrap(),
            expected
        );
    }
}

#[cfg(test)]
mod probe_tests {
    use super::*;
    use std::{net::TcpListener, os::unix::fs::PermissionsExt, sync::mpsc, thread};

    #[test]
    fn native_constructor_refuses_non_root() {
        assert!(matches!(
            NativeHost::authorize(1000),
            Err(Error::RootRequired)
        ));
    }

    fn loopback(
        response: impl FnOnce(TcpStream) + Send + 'static,
    ) -> (SocketAddr, thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let mut request = Vec::new();
            let mut byte = [0];
            while !request.ends_with(b"\r\n\r\n") {
                stream.read_exact(&mut byte).unwrap();
                request.push(byte[0]);
            }
            response(stream);
        });
        (address, server)
    }

    #[test]
    fn api_probe_rejects_trickling_response_after_deadline() {
        let (release, wait) = mpsc::channel();
        let (address, server) = loopback(move |mut stream| {
            stream.set_nodelay(true).unwrap();
            for byte in b"HTTP/1.1 401 Unauthorized\r\n" {
                if stream.write_all(&[*byte]).is_err()
                    || wait.recv_timeout(Duration::from_millis(20)).is_ok()
                {
                    break;
                }
            }
        });
        let start = Instant::now();
        let ready = probe_api(address, start + Duration::from_millis(120));
        let elapsed = start.elapsed();
        let _ = release.send(());
        server.join().unwrap();
        assert!(!ready);
        assert!(
            elapsed < Duration::from_millis(450),
            "probe took {elapsed:?}"
        );
    }

    #[test]
    fn api_probe_honors_deadline_when_peer_never_replies() {
        let (release, wait) = mpsc::channel();
        let (address, server) = loopback(move |_stream| {
            let _ = wait.recv_timeout(Duration::from_secs(2));
        });
        let start = Instant::now();
        let ready = probe_api(address, start + Duration::from_millis(35));
        let elapsed = start.elapsed();
        let _ = release.send(());
        server.join().unwrap();
        assert!(!ready);
        assert!(
            elapsed < Duration::from_millis(250),
            "probe took {elapsed:?}"
        );
    }

    #[test]
    fn api_probe_requires_a_complete_status_line_within_the_byte_limit() {
        for (line, expected) in [
            ("HTTP/1.1 401 Unauthorized\r\n".to_owned(), true),
            ("HTTP/1.1 401 Unauthorized".to_owned(), false),
            (format!("HTTP/1.1 401 {}\r\n", "a".repeat(256)), false),
        ] {
            let (address, server) = loopback(move |mut stream| {
                let _ = stream.write_all(line.as_bytes());
            });
            let ready = probe_api(address, Instant::now() + Duration::from_secs(1));
            server.join().unwrap();
            assert_eq!(ready, expected);
        }
    }

    #[test]
    fn fake_binary_reports_its_schema_raft_and_snapshot_formats() {
        let temp = tempfile::tempdir().unwrap();
        let executable = temp.path().join("candidate");
        let expected = StateFormat {
            schema: 8,
            raft: 5,
            snapshot: "CNVSNP03".into(),
        };
        for (response, expected) in [
            ("schema=8 raft=5 snapshot=CNVSNP03\\n", Some(expected)),
            ("8\\n", None),
            ("schema=8 raft=5\\n", None),
            ("schema=8 raft=0 snapshot=CNVSNP03\\n", None),
            ("schema=8 raft=5 snapshot=CNVSNP03\\nextra\\n", None),
            ("schema=8 raft=5 snapshot=CNVSNP03", None),
        ] {
            fs::write(&executable, format!("#!/bin/sh\n[ \"$1\" = --state-format-version ] || exit 5\nprintf '{response}'\n")).unwrap();
            fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
            assert_eq!(
                probe_state_format(executable.to_str().unwrap(), None, Duration::from_secs(2)),
                expected
            );
        }
    }

    #[test]
    fn state_format_command_caps_both_output_streams_and_times_out() {
        let temp = tempfile::tempdir().unwrap();
        let executable = temp.path().join("candidate with spaces; one program");
        let program = executable.to_str().unwrap();
        fs::write(&executable, "#!/bin/sh\n[ \"$1\" = --state-format-version ] && [ \"$PWD\" = / ] || exit 5\nhead -c 131072 /dev/zero\nhead -c 131072 /dev/zero >&2\n").unwrap();
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
        let output = run_command(
            program,
            &["--state-format-version"],
            None,
            Duration::from_secs(2),
            None,
        )
        .unwrap();
        assert!(output.success());
        assert_eq!(output.stdout.len(), 64 * 1024);
        assert_eq!(output.stderr.len(), 64 * 1024);
        assert_eq!(
            probe_state_format(program, None, Duration::from_secs(2)),
            None
        );

        fs::write(&executable, "#!/bin/sh\nexec /bin/sleep 5\n").unwrap();
        let start = Instant::now();
        assert_eq!(
            probe_state_format(program, None, Duration::from_millis(50)),
            None
        );
        assert!(start.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn native_linux_preflight_without_systemd_is_read_only() {
        let temp = tempfile::tempdir().unwrap();
        let host = NativeHost::for_test(temp.path().canonicalize().unwrap());
        assert!(matches!(
            host.preflight(Platform::Linux.layout(), true),
            Err(Error::Unsupported)
        ));
        assert_eq!(fs::read_dir(temp.path()).unwrap().count(), 0);
    }
}
