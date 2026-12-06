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
use std::time::{Duration, Instant};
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

struct Staging {
    parent: File,
    name: String,
    file: File,
}

impl Staging {
    fn new(parent: File) -> Result<Self> {
        let name = format!(".canaveral-{}", Uuid::new_v4());
        let file = fs::openat(
            &parent,
            name.as_str(),
            OFlags::RDWR | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC | OFlags::NOFOLLOW,
            Mode::RUSR | Mode::WUSR,
        )
        .map_err(os_error)?
        .into();
        Ok(Self { parent, name, file })
    }

    fn publish(&self, name: &str, replace: bool) -> Result<()> {
        self.file.sync_all().map_err(io_error)?;
        let at_name = fs::statat(&self.parent, self.name.as_str(), AtFlags::SYMLINK_NOFOLLOW)
            .map_err(os_error)?;
        let open = fs::fstat(&self.file).map_err(os_error)?;
        if !same_inode(&at_name, &open) || open.st_nlink != 1 {
            return Err(Error::Conflict);
        }
        if replace {
            fs::renameat(&self.parent, self.name.as_str(), &self.parent, name).map_err(os_error)?;
        } else {
            fs::linkat(
                &self.parent,
                self.name.as_str(),
                &self.parent,
                name,
                AtFlags::empty(),
            )
            .map_err(os_error)?;
            fs::unlinkat(&self.parent, self.name.as_str(), AtFlags::empty()).map_err(os_error)?;
        }
        self.parent.sync_all().map_err(io_error)
    }
}

impl Drop for Staging {
    fn drop(&mut self) {
        let _ = fs::unlinkat(&self.parent, self.name.as_str(), AtFlags::empty());
    }
}

struct PendingUpload {
    path: String,
    replace: bool,
    stage: Staging,
    check: Verifier,
}

struct PendingDownload {
    file: File,
    manifest: Manifest,
}

struct Transfer<T> {
    expires: Instant,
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
            _ => return Err(Error::InvalidPath),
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
}

impl Files {
    pub fn new(path: &OsPath) -> Result<Self> {
        let root = Root::open(path)?;
        Ok(Self {
            root,
            uploads: BTreeMap::new(),
            downloads: BTreeMap::new(),
        })
    }

    pub fn directory(&self) -> Result<File> {
        self.root.file.try_clone().map_err(io_error)
    }

    pub fn tick(&mut self, now: Instant) {
        self.uploads.retain(|_, transfer| transfer.expires > now);
        self.downloads.retain(|_, transfer| transfer.expires > now);
    }

    fn admit(&self, limits: &Limits) -> Result<Instant> {
        if self.uploads.len() + self.downloads.len() >= limits.concurrent_transfers as usize {
            return Err(Error::LimitExceeded);
        }
        Ok(Instant::now() + Duration::from_millis(limits.timeout_ms.into()))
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
        for (index, item) in Dir::read_from(&fd).map_err(os_error)?.enumerate() {
            if index >= limits.directory_scan_entries as usize {
                return Err(Error::LimitExceeded);
            }
            let item = item.map_err(os_error)?;
            let Ok(name) = item.file_name().to_str() else {
                continue;
            };
            if name <= after || path_parts(name, false).is_err() {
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
        let bytes = args.data.as_slice();
        if bytes.len() > limits.chunk_bytes as usize || bytes.len() as u64 > limits.file_bytes {
            return Err(Error::LimitExceeded);
        }
        let (parent, name) = self.root.parent(&args.path)?;
        self.root.allow_destination(&parent, name)?;
        let mut stage = Staging::new(parent)?;
        stage.file.write_all(bytes).map_err(io_error)?;
        self.publish(&args.path, &stage, args.replace)?;
        Ok(Written {
            bytes: bytes.len() as u32,
        })
    }

    fn publish(&self, path: &str, stage: &Staging, replace: bool) -> Result<()> {
        let (parent, name) = self.root.parent(path)?;
        let current = fs::fstat(&parent).map_err(os_error)?;
        let pinned = fs::fstat(&stage.parent).map_err(os_error)?;
        if !same_inode(&current, &pinned) {
            return Err(Error::Conflict);
        }
        self.root.allow_destination(&parent, name)?;
        stage.publish(name, replace)
    }

    pub fn delete(&self, path: &str) -> Result<Empty> {
        let (parent, name) = self.root.parent(path)?;
        let stat = fs::statat(&parent, name, AtFlags::SYMLINK_NOFOLLOW).map_err(os_error)?;
        let flags = match self.root.info(name, &stat)?.kind {
            FileKind::File => AtFlags::empty(),
            FileKind::Directory => AtFlags::REMOVEDIR,
            FileKind::Unknown => return Err(Error::InvalidPath),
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
                let expires = self.admit(limits)?;
                let check =
                    Verifier::new(args.manifest, limits.transfer_bytes.min(limits.file_bytes))?;
                let (parent, name) = self.root.parent(&args.path)?;
                self.root.allow_destination(&parent, name)?;
                let stage = Staging::new(parent)?;
                self.uploads.insert(
                    identity,
                    Transfer {
                        expires,
                        value: PendingUpload {
                            path: args.path,
                            replace: args.replace,
                            stage,
                            check,
                        },
                    },
                );
                (identity, 0)
            }
            Upload::Chunk(args) => {
                let upload = &mut self
                    .uploads
                    .get_mut(&args.transfer)
                    .ok_or(Error::NotFound)?
                    .value;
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
                let upload = self
                    .uploads
                    .remove(&args.transfer)
                    .ok_or(Error::NotFound)?
                    .value;
                upload.check.finish()?;
                self.publish(&upload.path, &upload.stage, upload.replace)?;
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
                let expires = self.admit(limits)?;
                let source = self.root.regular(&args.path)?;
                let max = limits.file_bytes.min(limits.transfer_bytes);
                if source.metadata().map_err(io_error)?.len() > max {
                    return Err(Error::LimitExceeded);
                }
                let stage = Staging::new(self.directory()?)?;
                // Remove the staging name before copying. The snapshot lives only as a descriptor.
                fs::unlinkat(&stage.parent, stage.name.as_str(), AtFlags::empty())
                    .map_err(os_error)?;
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
                        expires,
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
                let download = &mut self
                    .downloads
                    .get_mut(&args.transfer)
                    .ok_or(Error::NotFound)?
                    .value;
                json(read_file(
                    &mut download.file,
                    download.manifest.bytes,
                    args.offset,
                    args.limit,
                    limits,
                )?)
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
