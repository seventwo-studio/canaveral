//! Directories this driver created, identified by device, inode and an
//! ownership marker. Recovery removes such a directory only while it still
//! matches its recorded identity, opened without following links, and
//! removes its contents relative to that descriptor. A mismatch is refused
//! and left in place.
use crate::{
    qemu_owner::{OwnedDirectory, OwnedPath},
    DriverError, ErrorCode, Result,
};
use rustix::{
    fs::{self as fd_fs, AtFlags, Dir, FileType, Mode, OFlags, RenameFlags, StatxFlags},
    process::geteuid,
};
use serde::{Deserialize, Serialize};
use std::{
    ffi::{CStr, OsStr},
    fs::{self, File},
    io::{self, Read, Write},
    os::unix::fs::MetadataExt,
    path::Path,
};
use uuid::Uuid;

pub(super) const DIRECTORY_OWNER: &CStr = c".directory-owner.json";
pub(super) const DIRECTORY_FLAGS: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);
const FILE_FLAGS: OFlags = OFlags::RDONLY
    .union(OFlags::NOFOLLOW)
    .union(OFlags::NONBLOCK)
    .union(OFlags::CLOEXEC);

impl From<fs::Metadata> for OwnedPath {
    fn from(metadata: fs::Metadata) -> Self {
        Self {
            device: metadata.dev(),
            inode: metadata.ino(),
        }
    }
}

/// The stage receipt, written outside the directory before any content.
#[derive(Deserialize, PartialEq, Serialize)]
pub(super) struct StageIntent {
    pub(super) installation: Uuid,
    pub(super) verifier: Option<[u8; 32]>,
    pub(super) directory: OwnedDirectory,
}

fn invalid() -> io::Error {
    io::ErrorKind::InvalidData.into()
}

pub(super) fn directory_mismatch() -> DriverError {
    DriverError::Refused(ErrorCode::InstanceNotOwned)
}

pub(super) fn open_root(root: &Path) -> io::Result<File> {
    Ok(File::from(fd_fs::open(
        root,
        DIRECTORY_FLAGS,
        Mode::empty(),
    )?))
}

fn private_dir(dir: &File) -> io::Result<OwnedPath> {
    let metadata = dir.metadata()?;
    if metadata.uid() != geteuid().as_raw() || metadata.mode() & 0o777 != 0o700 {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(metadata.into())
}

/// Creates `<prefix>-<marker>` under `root` with its ownership marker.
pub(super) fn create_stage(root: &File, prefix: &str) -> io::Result<(String, OwnedDirectory)> {
    let marker = Uuid::new_v4();
    let name = pending_name(prefix, marker);
    fd_fs::mkdirat(root, &name, Mode::RWXU)?;
    let dir = File::from(fd_fs::openat(root, &name, DIRECTORY_FLAGS, Mode::empty())?);
    let path = private_dir(&dir)?;
    let file = fd_fs::openat(
        &dir,
        DIRECTORY_OWNER,
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC,
        Mode::RUSR | Mode::WUSR,
    )?;
    let mut file = File::from(file);
    serde_json::to_writer(&mut file, &marker)?;
    file.flush()?;
    file.sync_all()?;
    dir.sync_all()?;
    root.sync_all()?;
    Ok((name, OwnedDirectory { path, marker }))
}

pub(super) fn pending_name(prefix: &str, marker: Uuid) -> String {
    format!("{prefix}-{marker}")
}

/// Renames an entry of `root`, never replacing an existing one. The caller
/// syncs `root` to make the rename durable.
pub(super) fn rename_new(
    root: &File,
    from: impl rustix::path::Arg,
    to: impl rustix::path::Arg,
) -> io::Result<()> {
    Ok(fd_fs::renameat_with(
        root,
        from,
        root,
        to,
        RenameFlags::NOREPLACE,
    )?)
}

fn marker_matches(directory: &File, expected: Uuid) -> io::Result<bool> {
    let marker = match fd_fs::openat(directory, DIRECTORY_OWNER, FILE_FLAGS, Mode::empty()) {
        Ok(fd) => File::from(fd),
        Err(rustix::io::Errno::NOENT) => return Ok(false),
        Err(error) => return Err(error.into()),
    };
    let info = marker.metadata()?;
    if !info.is_file()
        || info.uid() != geteuid().as_raw()
        || info.len() > 64
        || serde_json::from_reader::<_, Uuid>(marker.take(65)).ok() != Some(expected)
    {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(true)
}

/// Checks device, inode, ownership and mode. Returns whether the marker is
/// still present; a mismatch of either is refused.
pub(super) fn verify_directory(dir: &File, expected: &OwnedDirectory) -> Result<bool> {
    if private_dir(dir).ok().as_ref() != Some(&expected.path) {
        return Err(directory_mismatch());
    }
    marker_matches(dir, expected.marker).map_err(|_| directory_mismatch())
}

/// Opens `name` under `root` and requires the recorded identity and marker.
pub(super) fn open_verified(
    root: &File,
    name: impl rustix::path::Arg,
    expected: &OwnedDirectory,
) -> Result<File> {
    let dir = File::from(
        fd_fs::openat(root, name, DIRECTORY_FLAGS, Mode::empty())
            .map_err(|_| directory_mismatch())?,
    );
    if !verify_directory(&dir, expected)? {
        return Err(directory_mismatch());
    }
    Ok(dir)
}

fn mount_id(dir: &File) -> io::Result<u64> {
    let info = fd_fs::statx(dir, c"", AtFlags::EMPTY_PATH, StatxFlags::MNT_ID)?;
    if !StatxFlags::from_bits_retain(info.stx_mask).contains(StatxFlags::MNT_ID) {
        return Err(io::ErrorKind::Unsupported.into());
    }
    Ok(info.stx_mnt_id)
}

/// Opens a child directory of `parent` for removal. It must be the entry
/// just observed and on the same mount, so removal never crosses a mount,
/// bind mount or swapped link into something outside the verified tree.
fn open_child(parent: &File, name: &CStr, info: &fd_fs::Stat) -> io::Result<File> {
    let child = File::from(fd_fs::openat(parent, name, DIRECTORY_FLAGS, Mode::empty())?);
    let actual = child.metadata()?;
    if (actual.dev(), actual.ino()) != (info.st_dev, info.st_ino)
        || actual.dev() != parent.metadata()?.dev()
        || mount_id(&child)? != mount_id(parent)?
    {
        return Err(invalid());
    }
    Ok(child)
}

pub(super) fn remove_contents(dir: &File, keep_marker: bool) -> io::Result<()> {
    for entry in Dir::read_from(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        if matches!(name.to_bytes(), b"." | b"..") || (keep_marker && name == DIRECTORY_OWNER) {
            continue;
        }
        let info = fd_fs::statat(dir, name, AtFlags::SYMLINK_NOFOLLOW)?;
        if FileType::from_raw_mode(info.st_mode) == FileType::Directory {
            let child = open_child(dir, name, &info)?;
            remove_contents(&child, false)?;
            remove_dir_entry(dir, name, &child.metadata()?.into())?;
        } else {
            // unlinkat removes links and device nodes themselves, never
            // their targets.
            fd_fs::unlinkat(dir, name, AtFlags::empty())?;
        }
    }
    dir.sync_all()
}

/// Removes the entry `name` of a verified directory, whatever its type,
/// without following links or leaving the mount.
pub(super) fn remove_entry(parent: &File, name: &CStr) -> io::Result<()> {
    let info = match fd_fs::statat(parent, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(info) => info,
        Err(rustix::io::Errno::NOENT) => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    if FileType::from_raw_mode(info.st_mode) == FileType::Directory {
        let child = open_child(parent, name, &info)?;
        remove_contents(&child, false)?;
        remove_dir_entry(parent, name, &child.metadata()?.into())
    } else {
        fd_fs::unlinkat(parent, name, AtFlags::empty())?;
        parent.sync_all()
    }
}

fn remove_dir_entry(
    parent: &File,
    name: impl rustix::path::Arg + Copy,
    expected: &OwnedPath,
) -> io::Result<()> {
    let info = fd_fs::statat(parent, name, AtFlags::SYMLINK_NOFOLLOW)?;
    if (info.st_dev, info.st_ino) != (expected.device, expected.inode) {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    fd_fs::unlinkat(parent, name, AtFlags::REMOVEDIR)?;
    parent.sync_all()
}

/// Removes `name` under `root` only if it is the recorded directory. An
/// absent entry is already removed. `after_contents` runs once everything
/// but the marker is gone.
pub(super) fn remove_owned(
    root: &File,
    name: &OsStr,
    expected: &OwnedDirectory,
    after_contents: impl FnOnce(),
) -> Result<()> {
    let dir = match fd_fs::openat(root, name, DIRECTORY_FLAGS, Mode::empty()) {
        Ok(fd) => File::from(fd),
        Err(rustix::io::Errno::NOENT) => return Ok(()),
        Err(_) => return Err(directory_mismatch()),
    };
    let uncertain = |_| DriverError::OutcomeUnknown(ErrorCode::CannotRemoveDetachedInstanceFiles);
    if verify_directory(&dir, expected)? {
        remove_contents(&dir, true).map_err(uncertain)?;
        after_contents();
        fd_fs::unlinkat(&dir, DIRECTORY_OWNER, AtFlags::empty())
            .map_err(|error| uncertain(error.into()))?;
        dir.sync_all().map_err(uncertain)?;
    } else {
        // A crash after unlinking the marker can leave the authenticated
        // inode empty. With no marker, permit only removal of the empty inode.
        for entry in Dir::read_from(&dir).map_err(|_| directory_mismatch())? {
            let entry = entry.map_err(|_| directory_mismatch())?;
            if !matches!(entry.file_name().to_bytes(), b"." | b"..") {
                return Err(directory_mismatch());
            }
        }
    }
    remove_dir_entry(root, name, &expected.path).map_err(|error| {
        if error.kind() == io::ErrorKind::PermissionDenied {
            directory_mismatch()
        } else {
            uncertain(error)
        }
    })
}
