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
use std::sync::atomic::{AtomicBool, Ordering};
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

const MANAGED_STAGES: &str = ".canaveral-transfer-staging";

struct PrivateStages(File);

impl PrivateStages {
    fn open(workspace: &OsPath, parent: &OsPath, root: &Root) -> Result<Self> {
        let workspace = std::fs::canonicalize(workspace).map_err(io_error)?;
        let canonical = std::fs::canonicalize(parent).map_err(io_error)?;
        if canonical.starts_with(&workspace)
            || workspace.starts_with(canonical.join(MANAGED_STAGES))
        {
            return Err(Error::InvalidPath);
        }
        let parent: File = fs::open(parent, DIRECTORY, Mode::empty())
            .map_err(os_error)?
            .into();
        let info = fs::fstat(&parent).map_err(os_error)?;
        if info.st_uid != rustix::process::geteuid().as_raw()
            || Mode::from_raw_mode(info.st_mode).intersects(Mode::WGRP | Mode::WOTH)
        {
            return Err(Error::PermissionDenied);
        }
        if info.st_dev != root.identity.st_dev {
            return Err(Error::InvalidPath);
        }
        if contains_directory(&root.identity, &parent)? {
            return Err(Error::InvalidPath);
        }
        match fs::mkdirat(&parent, MANAGED_STAGES, Mode::RWXU) {
            Ok(()) | Err(Errno::EXIST) => {}
            Err(error) => return Err(os_error(error)),
        }
        let stage: File = fs::openat(&parent, MANAGED_STAGES, DIRECTORY, Mode::empty())
            .map_err(os_error)?
            .into();
        let info = fs::fstat(&stage).map_err(os_error)?;
        if info.st_uid != rustix::process::geteuid().as_raw()
            || info.st_dev != root.identity.st_dev
            || Mode::from_raw_mode(info.st_mode) != Mode::RWXU
        {
            return Err(Error::PermissionDenied);
        }
        if contains_directory(&info, &root.file)? {
            return Err(Error::InvalidPath);
        }
        fs::flock(&stage, fs::FlockOperation::NonBlockingLockExclusive).map_err(os_error)?;
        let stages = Self(stage);
        stages.sweep()?;
        Ok(stages)
    }

    fn sweep(&self) -> Result<()> {
        for entry in Dir::read_from(&self.0).map_err(os_error)? {
            let item = entry.map_err(os_error)?;
            let name = item.file_name();
            if matches!(name.to_bytes(), b"." | b"..") {
                continue;
            }
            let info = fs::statat(&self.0, name, AtFlags::SYMLINK_NOFOLLOW).map_err(os_error)?;
            if FileType::from_raw_mode(info.st_mode) != FileType::RegularFile {
                return Err(Error::InvalidPath);
            }
            fs::unlinkat(&self.0, name, AtFlags::empty()).map_err(os_error)?;
        }
        self.0.sync_all().map_err(io_error)
    }

    fn stage(&self) -> Result<Staging> {
        Staging::named(self.0.try_clone().map_err(io_error)?)
    }
}

fn contains_directory(ancestor: &Stat, descendant: &File) -> Result<bool> {
    let mut directory = descendant.try_clone().map_err(io_error)?;
    for _ in 0..MAX_PATH_BYTES {
        let identity = fs::fstat(&directory).map_err(os_error)?;
        if same_inode(ancestor, &identity) {
            return Ok(true);
        }
        let parent: File = fs::openat(&directory, "..", DIRECTORY, Mode::empty())
            .map_err(os_error)?
            .into();
        if same_inode(&identity, &fs::fstat(&parent).map_err(os_error)?) {
            return Ok(false);
        }
        directory = parent;
    }
    Err(Error::InvalidPath)
}

impl Drop for PrivateStages {
    fn drop(&mut self) {
        // A fork can briefly retain this open description until exec.
        let _ = fs::flock(&self.0, fs::FlockOperation::Unlock);
    }
}

struct Staging {
    parent: File,
    name: Option<String>,
    file: File,
}

impl Staging {
    fn new(parent: File) -> Result<Self> {
        #[cfg(target_os = "linux")]
        let (file, name) = (
            fs::openat(
                &parent,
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
                &parent,
                name.as_str(),
                OFlags::RDWR | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC | OFlags::NOFOLLOW,
                Mode::RUSR | Mode::WUSR,
            )
            .map_err(os_error)?;
            (file, Some(name))
        };
        Ok(Self {
            parent,
            name,
            file: file.into(),
        })
    }

    fn named(parent: File) -> Result<Self> {
        let name = Uuid::new_v4().to_string();
        let file = fs::openat(
            &parent,
            name.as_str(),
            OFlags::RDWR | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC | OFlags::NOFOLLOW,
            Mode::RUSR | Mode::WUSR,
        )
        .map_err(os_error)?
        .into();
        Ok(Self {
            parent,
            name: Some(name),
            file,
        })
    }

    fn publish_private(&mut self, parent: &File, name: &str, replace: bool) -> Result<()> {
        let staging = self.check_private_stage()?;
        if replace {
            fs::renameat(&self.parent, staging, parent, name).map_err(os_error)?;
            self.name = None;
        } else {
            fs::linkat(&self.parent, staging, parent, name, AtFlags::empty()).map_err(os_error)?;
            self.unlink_staging().map_err(|_| Error::Io)?;
        }
        // After the rename or link, any cleanup or durability failure has
        // an uncertain publication outcome.
        parent.sync_all().map_err(|_| Error::Io)?;
        self.parent.sync_all().map_err(|_| Error::Io)
    }

    fn check_private_stage(&self) -> Result<&str> {
        let staging = self.name.as_deref().ok_or(Error::Io)?;
        let staged =
            fs::statat(&self.parent, staging, AtFlags::SYMLINK_NOFOLLOW).map_err(os_error)?;
        let opened = fs::fstat(&self.file).map_err(os_error)?;
        if !same_inode(&staged, &opened) || opened.st_nlink != 1 {
            return Err(Error::Conflict);
        }
        Ok(staging)
    }

    fn prepare_publish(&self, mode: Mode) -> Result<()> {
        self.check_private_stage()?;
        fs::fchmod(&self.file, mode).map_err(os_error)?;
        self.file.sync_all().map_err(io_error)
    }

    fn unlink_staging(&mut self) -> Result<()> {
        if let Some(name) = &self.name {
            fs::unlinkat(&self.parent, name.as_str(), AtFlags::empty()).map_err(os_error)?;
            self.name = None;
        }
        Ok(())
    }

    fn verify(&mut self, manifest: &Manifest, cancelled: Option<&AtomicBool>) -> Result<()> {
        let before = self.file.metadata().map_err(io_error)?;
        if before.len() != manifest.bytes {
            return Err(Error::IntegrityMismatch);
        }
        self.file.seek(SeekFrom::Start(0)).map_err(io_error)?;
        let mut digest = Sha256::new();
        let read = copy_digest(&mut self.file, &mut digest, manifest.bytes, cancelled)?;
        if let Some(cancelled) = cancelled {
            check_running(cancelled)?;
        }
        if read != manifest.bytes
            || self.file.metadata().map_err(io_error)?.len() != manifest.bytes
            || format!("{:x}", digest.finalize()) != manifest.sha256
        {
            return Err(Error::IntegrityMismatch);
        }
        Ok(())
    }

    fn publish(&mut self, name: &str, replace: bool, mode: Mode) -> Result<()> {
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
                &self.parent,
                destination.as_str(),
                AtFlags::SYMLINK_FOLLOW,
            )
            .map_err(os_error)?;
            if replace {
                self.name = Some(destination);
                fs::renameat(
                    &self.parent,
                    self.name.as_deref().ok_or(Error::Io)?,
                    &self.parent,
                    name,
                )
                .map_err(os_error)?;
                self.name = None;
            }
        }
        #[cfg(not(target_os = "linux"))]
        {
            let staging = self.name.as_deref().ok_or(Error::Io)?;
            let at_name =
                fs::statat(&self.parent, staging, AtFlags::SYMLINK_NOFOLLOW).map_err(os_error)?;
            let open = fs::fstat(&self.file).map_err(os_error)?;
            if !same_inode(&at_name, &open) || open.st_nlink != 1 {
                return Err(Error::Conflict);
            }
            if replace {
                fs::renameat(&self.parent, staging, &self.parent, name).map_err(os_error)?;
                self.name = None;
            } else {
                fs::linkat(&self.parent, staging, &self.parent, name, AtFlags::empty())
                    .map_err(os_error)?;
                self.unlink_staging()?;
            }
        }
        self.parent.sync_all().map_err(io_error)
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

fn check_running(cancelled: &AtomicBool) -> Result<()> {
    if cancelled.load(Ordering::Acquire) {
        return Err(Error::Cancelled);
    }
    Ok(())
}

fn copy_digest(
    source: &mut File,
    destination: &mut impl std::io::Write,
    maximum: u64,
    cancelled: Option<&AtomicBool>,
) -> Result<u64> {
    let mut source = source.take(maximum + 1);
    let mut bytes = 0;
    let mut buffer = vec![0; CHUNK_BYTES];
    loop {
        if let Some(cancelled) = cancelled {
            check_running(cancelled)?;
        }
        let count = match source.read(&mut buffer) {
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            count => count.map_err(io_error)?,
        };
        if count == 0 {
            return Ok(bytes);
        }
        bytes += count as u64;
        if bytes > maximum {
            return Ok(bytes);
        }
        destination.write_all(&buffer[..count]).map_err(io_error)?;
    }
}

struct Snapshot {
    source: File,
    file: File,
    maximum: u64,
    lifetime: Lifetime,
}

impl Snapshot {
    fn copy(mut self, cancelled: Option<&AtomicBool>) -> Result<Transfer<PendingDownload>> {
        let mut digest = Sha256::new();
        let mut writer = HashWriter {
            file: &mut self.file,
            digest: &mut digest,
        };
        let bytes = copy_digest(&mut self.source, &mut writer, self.maximum, cancelled)?;
        if bytes > self.maximum {
            return Err(Error::LimitExceeded);
        }
        let manifest = Manifest {
            bytes,
            sha256: format!("{:x}", digest.finalize()),
        };
        Ok(Transfer {
            lifetime: self.lifetime,
            value: PendingDownload {
                file: self.file,
                manifest,
            },
        })
    }
}

struct HashWriter<'a> {
    file: &'a mut File,
    digest: &'a mut Sha256,
}

impl std::io::Write for HashWriter<'_> {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        let count = self.file.write(data)?;
        self.digest.update(&data[..count]);
        Ok(count)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.file.flush()
    }
}

pub(crate) type FileCompletion = Box<dyn FnOnce(&mut Files) -> Result<serde_json::Value> + Send>;
pub(crate) type FileWork = Box<dyn FnOnce(&AtomicBool) -> Result<FileCompletion> + Send>;

struct PendingUpload {
    destination: Option<File>,
    path: String,
    replace: bool,
    mode: Mode,
    stage: Staging,
    check: Verifier,
}

impl PendingUpload {
    fn verify(&mut self, cancelled: Option<&AtomicBool>) -> Result<()> {
        self.stage.verify(self.check.manifest(), cancelled)?;
        if self.destination.is_some() {
            self.stage.prepare_publish(self.mode)?;
        }
        Ok(())
    }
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

fn same_inode(a: &Stat, b: &Stat) -> bool {
    a.st_dev == b.st_dev && a.st_ino == b.st_ino
}

impl Root {
    fn open(path: &OsPath) -> Result<Self> {
        let file: File = fs::open(path, DIRECTORY, Mode::empty())
            .map_err(os_error)?
            .into();
        let identity = fs::fstat(&file).map_err(os_error)?;
        Ok(Self { file, identity })
    }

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
            fs::openat2(&self.file, path, flags, Mode::empty(), resolve)
                .map(File::from)
                .map_err(os_error)
        }
        #[cfg(not(target_os = "linux"))]
        {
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
            fs::openat(&fd, *last, flags, Mode::empty())
                .map(File::from)
                .map_err(os_error)
        }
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

    fn allow_destination(&self, parent: &File, name: &str) -> Result<()> {
        match fs::statat(parent, name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(stat) if self.info(name, &stat)?.kind == FileKind::File => Ok(()),
            Ok(_) => Err(Error::InvalidPath),
            Err(Errno::NOENT) => Ok(()),
            Err(error) => Err(os_error(error)),
        }
    }
}

pub(crate) struct Files {
    root: Root,
    uploads: BTreeMap<u64, Transfer<PendingUpload>>,
    downloads: BTreeMap<u64, Transfer<PendingDownload>>,
    // Unlock the staging directory only after dropping its transfer files.
    managed: Option<PrivateStages>,
}

impl Files {
    pub fn new(path: &OsPath) -> Result<Self> {
        let root = Root::open(path)?;
        Ok(Self {
            root,
            managed: None,
            uploads: BTreeMap::new(),
            downloads: BTreeMap::new(),
        })
    }

    pub fn with_managed_staging(workspace: &OsPath, parent: &OsPath) -> Result<Self> {
        let mut files = Self::new(workspace)?;
        files.managed = Some(PrivateStages::open(workspace, parent, &files.root)?);
        Ok(files)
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

    pub fn clear_transfers(&mut self) {
        self.uploads.clear();
        self.downloads.clear();
        if let Some(stages) = &self.managed {
            let _ = stages.sweep();
        }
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
            let metadata = match fs::statat(&fd, name, AtFlags::SYMLINK_NOFOLLOW) {
                Ok(metadata) => metadata,
                Err(Errno::NOENT) => continue,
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
        let stat = fs::statat(&parent, name, AtFlags::SYMLINK_NOFOLLOW).map_err(os_error)?;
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
        let (parent, name) = self.root.parent(&args.path)?;
        self.root.allow_destination(&parent, name)?;
        let mut stage = Staging::new(parent)?;
        stage.file.write_all(bytes).map_err(io_error)?;
        self.publish(&args.path, None, &mut stage, args.replace, mode)?;
        Ok(Written {
            bytes: bytes.len() as u32,
        })
    }

    fn publish(
        &self,
        path: &str,
        destination: Option<&File>,
        stage: &mut Staging,
        replace: bool,
        mode: Mode,
    ) -> Result<()> {
        let (parent, name) = self.root.parent(path)?;
        let current = fs::fstat(&parent).map_err(os_error)?;
        let pinned = fs::fstat(destination.unwrap_or(&stage.parent)).map_err(os_error)?;
        if !same_inode(&current, &pinned) {
            return Err(Error::Conflict);
        }
        self.root.allow_destination(&parent, name)?;
        if destination.is_some() {
            stage.publish_private(&parent, name, replace)
        } else {
            stage.publish(name, replace, mode)
        }
    }

    pub fn mkdir(&self, args: Mkdir) -> Result<Empty> {
        let (parent, name) = self.root.parent(&args.path)?;
        fs::mkdirat(&parent, name, file_mode(args.mode)?).map_err(os_error)?;
        parent.sync_all().map_err(io_error)?;
        Ok(Empty {})
    }

    pub fn delete(&self, path: &str) -> Result<Empty> {
        let (parent, name) = self.root.parent(path)?;
        let stat = fs::statat(&parent, name, AtFlags::SYMLINK_NOFOLLOW).map_err(os_error)?;
        let flags = match self.root.info(name, &stat)?.kind {
            FileKind::File => AtFlags::empty(),
            FileKind::Directory => AtFlags::REMOVEDIR,
            FileKind::Other | FileKind::Unknown => return Err(Error::InvalidPath),
        };
        fs::unlinkat(&parent, name, flags).map_err(os_error)?;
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
                let (parent, name) = self.root.parent(&args.path)?;
                self.root.allow_destination(&parent, name)?;
                let (stage, destination) = match &self.managed {
                    Some(stages) => (stages.stage()?, Some(parent)),
                    None => (Staging::new(parent)?, None),
                };
                self.uploads.insert(
                    identity,
                    Transfer {
                        lifetime,
                        value: PendingUpload {
                            destination,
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
                let mut upload = self.take_upload(args.transfer)?;
                upload.value.verify(None)?;
                return self.finish_upload(args.transfer, upload);
            }
            Upload::Abort(args) => {
                self.uploads.remove(&args.transfer).ok_or(Error::NotFound)?;
                return json(Empty {});
            }
            Upload::Unknown => return Err(Error::CapabilityUnsupported),
        };
        json(TransferPosition { transfer, offset })
    }

    fn take_upload(&mut self, transfer: u64) -> Result<Transfer<PendingUpload>> {
        let upload = self.uploads.remove(&transfer).ok_or(Error::NotFound)?;
        upload.value.check.finish()?;
        Ok(upload)
    }

    fn finish_upload(
        &self,
        transfer: u64,
        pending: Transfer<PendingUpload>,
    ) -> Result<serde_json::Value> {
        let mut upload = pending.value;
        self.publish(
            &upload.path,
            upload.destination.as_ref(),
            &mut upload.stage,
            upload.replace,
            upload.mode,
        )?;
        json(TransferPosition {
            transfer,
            offset: upload.check.offset(),
        })
    }

    fn snapshot(&self, args: DownloadOpen, limits: &Limits) -> Result<Snapshot> {
        let lifetime = self.admit(limits)?;
        let source = self.root.regular(&args.path)?;
        let maximum = limits.file_bytes.min(limits.transfer_bytes);
        if source.metadata().map_err(io_error)?.len() > maximum {
            return Err(Error::LimitExceeded);
        }
        let mut stage = match &self.managed {
            Some(stages) => stages.stage()?,
            None => Staging::new(self.directory("")?)?,
        };
        stage.unlink_staging()?;
        Ok(Snapshot {
            source,
            file: stage.file.try_clone().map_err(io_error)?,
            maximum,
            lifetime,
        })
    }

    fn finish_download(
        &mut self,
        identity: u64,
        snapshot: Transfer<PendingDownload>,
    ) -> Result<serde_json::Value> {
        let manifest = snapshot.value.manifest.clone();
        self.downloads.insert(identity, snapshot);
        json(DownloadReady {
            transfer: identity,
            manifest,
        })
    }

    pub(crate) fn verify_upload(&mut self, transfer: TransferId) -> Result<FileWork> {
        let mut upload = self.take_upload(transfer.transfer)?;
        Ok(Box::new(move |cancelled| {
            upload.value.verify(Some(cancelled))?;
            Ok(Box::new(move |files: &mut Files| {
                upload.lifetime.check_absolute()?;
                files.finish_upload(transfer.transfer, upload)
            }))
        }))
    }

    pub(crate) fn copy_download(
        &self,
        args: DownloadOpen,
        identity: u64,
        limits: &Limits,
    ) -> Result<FileWork> {
        let snapshot = self.snapshot(args, limits)?;
        Ok(Box::new(move |cancelled| {
            let mut snapshot = snapshot.copy(Some(cancelled))?;
            Ok(Box::new(move |files: &mut Files| {
                snapshot.lifetime.check_absolute()?;
                snapshot.lifetime.touch();
                files.finish_download(identity, snapshot)
            }))
        }))
    }

    pub fn download(
        &mut self,
        args: Download,
        identity: u64,
        limits: &Limits,
    ) -> Result<serde_json::Value> {
        match args {
            Download::Open(args) => {
                let snapshot = self.snapshot(args, limits)?.copy(None)?;
                self.finish_download(identity, snapshot)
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
    fn upload_finish_checks_staged_digest_and_length_after_last_chunk() {
        let root = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        let mut files = Files::new(root.path()).unwrap();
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

#[cfg(test)]
mod managed_stage_tests {
    use super::*;

    #[test]
    fn managed_stage_refuses_symlinks_and_writable_parents_before_sweeping() {
        use std::os::unix::fs::{symlink, PermissionsExt};

        let workspace = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        let private = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        let unrelated = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        let user_file = unrelated.path().join("keep");
        std::fs::write(&user_file, b"user data").unwrap();
        let entry = private.path().join(MANAGED_STAGES);
        symlink(unrelated.path(), &entry).unwrap();
        assert!(matches!(
            Files::with_managed_staging(workspace.path(), private.path()),
            Err(Error::InvalidPath | Error::PermissionDenied)
        ));
        assert_eq!(std::fs::read(&user_file).unwrap(), b"user data");
        std::fs::remove_file(&entry).unwrap();

        for mode in [0o720, 0o702] {
            std::fs::set_permissions(private.path(), PermissionsExt::from_mode(mode)).unwrap();
            assert!(matches!(
                Files::with_managed_staging(workspace.path(), private.path()),
                Err(Error::PermissionDenied)
            ));
            assert!(!entry.exists());
        }
        assert_eq!(os_error(Errno::XDEV), Error::InvalidPath);
    }

    #[tokio::test(start_paused = true)]
    async fn managed_stage_expiry_removes_only_the_idle_transfer() {
        let workspace = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        let private = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        let mut files = Files::with_managed_staging(workspace.path(), private.path()).unwrap();
        let limits = Limits {
            idle_ms: 100,
            absolute_ms: 300,
            ..Limits::default()
        };
        for (id, path) in [(1, "idle"), (2, "active")] {
            files
                .upload(
                    Upload::Begin(UploadBegin {
                        path: path.into(),
                        manifest: Manifest::of(b"data"),
                        replace: false,
                        mode: 0o600,
                    }),
                    id,
                    &limits,
                )
                .unwrap();
        }
        tokio::time::advance(std::time::Duration::from_millis(75)).await;
        files
            .upload(
                Upload::Chunk(UploadChunk {
                    transfer: 2,
                    offset: 0,
                    data: Bytes::new(b"data".to_vec()).unwrap(),
                }),
                3,
                &limits,
            )
            .unwrap();
        tokio::time::advance(std::time::Duration::from_millis(26)).await;
        files.tick(Instant::now());
        assert_eq!(
            files.upload(Upload::Status(TransferId { transfer: 1 }), 0, &limits),
            Err(Error::NotFound)
        );
        assert_eq!(
            std::fs::read_dir(private.path().join(MANAGED_STAGES))
                .unwrap()
                .count(),
            1
        );
        files
            .upload(Upload::Finish(TransferId { transfer: 2 }), 4, &limits)
            .unwrap();
        assert_eq!(
            std::fs::read(workspace.path().join("active")).unwrap(),
            b"data"
        );
    }

    #[test]
    fn managed_stage_sweeps_only_private_files_and_publishes_verified_uploads() {
        let root = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        let private = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        let workspace = root.path();
        let managed = private.path().join(MANAGED_STAGES);
        let user_file = workspace.join("published");
        std::fs::write(&user_file, b"old").unwrap();
        let agent = Files::with_managed_staging(workspace, private.path()).unwrap();
        std::fs::write(managed.join("orphan"), b"abandoned").unwrap();
        assert!(Files::with_managed_staging(workspace, private.path()).is_err());
        assert!(managed.join("orphan").exists());
        drop(agent);
        let mut files = Files::with_managed_staging(workspace, private.path()).unwrap();
        assert_eq!(std::fs::read_dir(&managed).unwrap().count(), 0);
        assert_eq!(std::fs::read(&user_file).unwrap(), b"old");
        assert!(matches!(
            files.stat(MANAGED_STAGES),
            Err(Error::InvalidPath)
        ));
        assert!(matches!(
            Files::with_managed_staging(workspace, workspace),
            Err(Error::InvalidPath)
        ));

        let limits = Limits::default();
        for (id, bytes, expected) in [(1, &b"bad"[..], b"old"), (2, &b"new"[..], b"new")] {
            files
                .upload(
                    Upload::Begin(UploadBegin {
                        path: "published".into(),
                        manifest: Manifest::of(b"new"),
                        replace: true,
                        mode: 0o600,
                    }),
                    id,
                    &limits,
                )
                .unwrap();
            assert_eq!(std::fs::read_dir(&managed).unwrap().count(), 1);
            files
                .upload(
                    Upload::Chunk(UploadChunk {
                        transfer: id,
                        offset: 0,
                        data: Bytes::new(bytes.to_vec()).unwrap(),
                    }),
                    id,
                    &limits,
                )
                .unwrap();
            let finish = files.upload(Upload::Finish(TransferId { transfer: id }), id, &limits);
            if id == 1 {
                assert_eq!(finish, Err(Error::IntegrityMismatch));
            } else {
                assert!(finish.is_ok());
            }
            assert_eq!(&std::fs::read(&user_file).unwrap(), expected);
            assert_eq!(std::fs::read_dir(&managed).unwrap().count(), 0);
        }
    }
}
