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
const INITIALIZING: &str = "user.canaveral.image-init-v2";
const RESERVE: &str = ".images.reserve";
const OWNER: &str = "user.canaveral.image-file-v1";
const STAGE: &str = ".image-stage-";
const MAX_NAMES: usize = 32768;
pub(crate) const CHECKPOINT_BYTES: usize = 16 << 20;
const PRIVATE: Mode = Mode::from_bits_truncate(0o600);

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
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
#[serde(deny_unknown_fields)]
pub(crate) struct Binding {
    root: Uuid,
    nonce: Uuid,
    file: FileId,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Mark {
    root: Uuid,
    directory: FileId,
    lock: FileId,
    pub(crate) digest: Digest,
    stage: Uuid,
}

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Initialization {
    directory: FileId,
    root: Uuid,
    completed: bool,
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
    let mut current = File::from(fs::open("/", flags, Mode::empty())?);
    for part in parts {
        let Component::Normal(name) = part else {
            return Err(Error::PrivateRoot);
        };
        safe_ancestor(&current)?;
        current = File::from(
            fs::openat(&current, name, flags, Mode::empty()).map_err(|_| Error::PrivateRoot)?,
        );
    }
    if !local_filesystem(&current) {
        return Err(Error::UnsupportedFilesystem);
    }
    if !private(&current.metadata()?, 0o700) || extended_acl(&current)? {
        return Err(Error::PrivateRoot);
    }
    Ok(current)
}

fn safe_ancestor(file: &File) -> Result<(), Error> {
    let owner = rustix::process::geteuid().as_raw();
    let meta = file.metadata()?;
    if (meta.uid() != 0 && meta.uid() != owner)
        || (meta.mode() & 0o022 != 0 && meta.mode() & 0o1000 == 0)
        || extended_acl(file)?
    {
        return Err(Error::PrivateRoot);
    }
    Ok(())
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
    #[cfg(test)]
    let _startup = crate::tests::CRASH_CHILD_STARTUP.read().unwrap();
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
        if create && attr::<Mark>(&directory, WATERMARK)?.is_some() {
            return Err(Error::PrivateRoot);
        }
        // Serialize initialization even before the lock file has been created.
        take_lock(&directory, FlockOperation::NonBlockingLockExclusive)?;
        let id = FileId::from(&directory.metadata()?);
        let mark: Option<Mark> = attr(&directory, WATERMARK)?;
        if create && mark.is_some() {
            return Err(Error::PrivateRoot);
        }
        let root = if let Some(mark) = mark {
            mark.root
        } else {
            match attr::<Initialization>(&directory, INITIALIZING)? {
                Some(initialization)
                    if initialization.directory == id && !initialization.completed =>
                {
                    if !matches!(
                        fs::statat(&directory, JOURNAL, AtFlags::SYMLINK_NOFOLLOW),
                        Err(Errno::NOENT)
                    ) {
                        return Err(Error::JournalBehind);
                    }
                    initialization.root
                }
                Some(initialization) if initialization.directory == id => {
                    return Err(Error::JournalBehind)
                }
                Some(_) => return Err(Error::PrivateRoot),
                None if !create => return Err(Error::JournalBehind),
                None => {
                    if !Self::scan_names(&directory, 1)?.is_empty()
                        || [LOCK, RESERVE].iter().any(|name| {
                            !matches!(
                                fs::statat(&directory, *name, AtFlags::SYMLINK_NOFOLLOW),
                                Err(Errno::NOENT)
                            )
                        })
                    {
                        return Err(Error::PrivateRoot);
                    }
                    let initialization = Initialization {
                        directory: id,
                        root: Uuid::new_v4(),
                        completed: false,
                    };
                    set_attr(&directory, INITIALIZING, initialization, XattrFlags::CREATE)?;
                    flush(&directory)?;
                    boundary("create-marked");
                    initialization.root
                }
            }
        };
        let lock = match file_at(&directory, OsStr::new(LOCK), OFlags::RDWR) {
            Ok(lock) => lock,
            Err(Errno::NOENT) if mark.is_none() => {
                let lock = file_at(
                    &directory,
                    OsStr::new(LOCK),
                    OFlags::RDWR | OFlags::CREATE | OFlags::EXCL,
                )?;
                fs::fchmod(&lock, PRIVATE)?;
                flush(&lock)?;
                flush(&directory)?;
                boundary("create-lock");
                lock
            }
            Err(_) => return Err(Error::PrivateRoot),
        };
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
            root,
        };
        disk.check(mark)?;

        Ok((disk, mark))
    }

    pub(crate) fn finish_initialization(&self) -> Result<(), Error> {
        let mut initialization: Initialization =
            attr(&self.directory, INITIALIZING)?.ok_or(Error::JournalBehind)?;
        if initialization.directory != self.id || initialization.root != self.root {
            return Err(Error::JournalBehind);
        }
        if !initialization.completed {
            initialization.completed = true;
            set_attr(
                &self.directory,
                INITIALIZING,
                initialization,
                XattrFlags::REPLACE,
            )?;
            self.sync()?;
            boundary("create-completed");
        }
        Ok(())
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
        directory(&self.path)?;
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
        let (file, binding) = self.create_stage(nonce)?;
        flush(&file)?;
        self.sync()?;
        Ok((file, binding))
    }

    fn create_stage(&self, nonce: Uuid) -> Result<(File, Binding), Error> {
        let name = stage_name(nonce);
        let file = file_at(
            &self.directory,
            OsStr::new(&name),
            OFlags::CREATE | OFlags::EXCL | OFlags::RDWR,
        )?;
        if nonce == self.root {
            boundary("reserve-created");
        }
        let result = (|| {
            fs::fchmod(&file, PRIVATE)?;
            let binding = Binding {
                root: self.root,
                nonce,
                file: FileId::from(&file.metadata()?),
            };
            set_attr(&file, OWNER, binding, XattrFlags::CREATE)?;
            Ok(binding)
        })();
        match result {
            Ok(binding) => Ok((file, binding)),
            Err(error) => {
                self.discard_stage(&name, &file)?;
                Err(error)
            }
        }
    }

    fn discard_stage(&self, name: &str, file: &File) -> Result<(), Error> {
        // The marker write itself can fail. Check the inode before removing
        // a stage created by this call, even if it has no marker yet.
        let current = self.regular(OsStr::new(name))?.ok_or(Error::Missing)?;
        if FileId::from(&current.metadata()?) != FileId::from(&file.metadata()?) {
            return Err(Error::Unowned);
        }
        fs::unlinkat(&self.directory, name, AtFlags::empty()).map_err(|_| Error::RecoveryRequired)
    }

    pub(crate) fn sync(&self) -> Result<(), Error> {
        flush(&self.directory)
    }

    pub(crate) fn rename_blob(&self, stage: Uuid, name: &str) -> Result<(), Error> {
        self.rename_noreplace(&stage_name(stage), name)?;
        boundary("blob-renamed");
        self.sync()?;
        boundary("blob-directory-synced");
        Ok(())
    }

    fn rename_noreplace(&self, source: &str, destination: &str) -> Result<(), Error> {
        fs::renameat_with(
            &self.directory,
            source,
            &self.directory,
            destination,
            RenameFlags::NOREPLACE,
        )
        .map_err(|error| {
            if error == Errno::EXIST {
                Error::Unowned
            } else {
                error.into()
            }
        })
    }

    pub(crate) fn quarantine(
        &self,
        source: &str,
        target: &str,
        binding: Binding,
    ) -> Result<(), Error> {
        if self.owned(target, binding)?.is_some() {
            return Ok(());
        }
        match self.owned(source, binding) {
            Ok(Some(_)) => {
                #[cfg(test)]
                crate::tests::disk_fault("quarantine-before-rename")?;
                self.rename_noreplace(source, target)?;
                boundary("quarantine-renamed");
                self.sync()?;
                boundary("quarantine-directory-synced");
            }
            Ok(None) | Err(Error::Unowned) => {}
            Err(error) => return Err(error),
        }
        Ok(())
    }

    pub(crate) fn ensure_reserve(&self, mark: Mark) -> Result<(), Error> {
        if let Some(file) = self.regular(OsStr::new(RESERVE))? {
            if self.owner(&file)?.nonce != self.root
                || file.metadata()?.len() != CHECKPOINT_BYTES as u64
            {
                return Err(Error::Unowned);
            }
            return Ok(());
        }
        let stage = self.root;
        let name = stage_name(stage);
        self.check(Some(mark))?;
        if let Some(file) = self.regular(OsStr::new(&name))? {
            // Only the reserve uses the root UUID as its stage name.
            // Creation can stop before the owner marker is installed.
            if !valid_file(&file)? {
                return Err(Error::Unowned);
            }
            let expected = Binding {
                root: self.root,
                nonce: stage,
                file: FileId::from(&file.metadata()?),
            };
            if attr::<Binding>(&file, OWNER)?.is_some_and(|binding| binding != expected) {
                return Err(Error::Unowned);
            }
            self.discard_stage(&name, &file)?;
        }
        let (mut file, _) = self.create_stage(stage)?;
        let allocation = (|| {
            #[cfg(test)]
            crate::tests::disk_fault("reserve-allocate")?;
            match fs::fallocate(
                &file,
                fs::FallocateFlags::empty(),
                0,
                CHECKPOINT_BYTES as u64,
            ) {
                Ok(()) => {}
                Err(Errno::OPNOTSUPP | Errno::NOSYS) => {
                    std::io::copy(
                        &mut std::io::repeat(0).take(CHECKPOINT_BYTES as u64),
                        &mut file,
                    )?;
                }
                Err(error) => return Err(error.into()),
            }
            Ok(())
        })();
        if let Err(error) = allocation {
            self.discard_stage(&name, &file)?;
            return Err(error);
        }
        if flush(&file).is_err() {
            self.discard_stage(&name, &file)?;
            return Err(Error::RecoveryRequired);
        }
        boundary("reserve-staged");
        if let Err(error) = self.rename_noreplace(&name, RESERVE) {
            self.discard_stage(&name, &file)?;
            return Err(error);
        }
        boundary("reserve-renamed");
        self.sync().map_err(|_| Error::RecoveryRequired)
    }

    pub(crate) fn restore_reserve(&self, mark: Mark) -> Result<(), Error> {
        match self.ensure_reserve(mark) {
            Err(Error::DiskFull) => Ok(()),
            result => result,
        }
    }

    pub(crate) fn has_reserve(&self) -> Result<bool, Error> {
        self.exists(RESERVE)
    }

    fn retry_with_reserve<T>(
        &self,
        use_reserve: bool,
        mut write: impl FnMut() -> Result<T, Error>,
    ) -> Result<T, Error> {
        match write() {
            Err(Error::DiskFull) if use_reserve && self.release_reserve()? => write(),
            result => result,
        }
    }

    fn release_reserve(&self) -> Result<bool, Error> {
        let Some(file) = self.regular(OsStr::new(RESERVE))? else {
            return Ok(false);
        };
        if self.owner(&file)?.nonce != self.root {
            return Err(Error::Unowned);
        }
        self.remove(RESERVE, file)?;
        boundary("reserve-released");
        Ok(true)
    }

    pub(crate) fn remove(&self, name: &str, file: File) -> Result<(), Error> {
        let binding = self.owner(&file)?;
        if self.owned(name, binding)?.is_none() {
            return Err(Error::Missing);
        }
        fs::unlinkat(&self.directory, name, AtFlags::empty())?;
        boundary("owned-unlinked");
        if file.metadata()?.nlink() != 0 {
            return Err(Error::Unowned);
        }
        // Closing the unlinked inode returns its space before directory writeback.
        drop(file);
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
            if matches!(name, b"." | b"..")
                || matches!(name, n if n == LOCK.as_bytes() || n == RESERVE.as_bytes())
            {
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

    pub(crate) fn checkpoint(&self, mark: Mark, use_reserve: bool) -> Result<Vec<u8>, Error> {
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
        self.retry_with_reserve(use_reserve, || {
            #[cfg(test)]
            crate::tests::disk_fault("restore-checkpoint")?;
            fs::renameat(
                &self.directory,
                stage_name(mark.stage),
                &self.directory,
                JOURNAL,
            )?;
            Ok(())
        })?;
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

    fn flush_watermark(&self) -> Result<(), Error> {
        #[cfg(test)]
        crate::tests::disk_fault("watermark-flush")?;
        self.sync()
    }

    pub(crate) fn publish(
        &self,
        old: Option<Mark>,
        bytes: &[u8],
        use_reserve: bool,
        claim: impl FnOnce() -> bool,
    ) -> Result<Mark, Error> {
        self.check(old)?;
        if let Some(old) = old {
            // Validate the name before a checkpoint can replace it.
            self.checkpoint(old, use_reserve)?;
        }
        if bytes.len() > CHECKPOINT_BYTES {
            return Err(Error::Quota);
        }
        let (stage, file) = self.retry_with_reserve(use_reserve, || {
            #[cfg(test)]
            crate::tests::disk_fault("checkpoint-before-stage")?;
            let stage = Uuid::new_v4();
            let (mut file, _) = self.create_stage(stage)?;
            let mut write = || {
                #[cfg(test)]
                crate::tests::disk_fault("checkpoint-write")?;
                file.write_all(bytes)?;
                Ok(())
            };
            if let Err(error) = write() {
                self.discard_stage(&stage_name(stage), &file)?;
                return Err(error);
            }
            Ok((stage, file))
        })?;
        let sync = || {
            #[cfg(test)]
            crate::tests::disk_fault("checkpoint-stage-flush")?;
            flush(&file)?;
            self.sync()
        };
        if let Err(error) = sync() {
            self.discard_stage(&stage_name(stage), &file)?;
            return Err(error);
        }
        boundary("journal-staged");
        if !claim() {
            self.remove(&stage_name(stage), file)?;
            return Err(Error::Cancelled);
        }
        let mark = Mark {
            root: self.root,
            directory: self.id,
            lock: self.lock_id,
            digest: Digest::of(bytes),
            stage,
        };
        self.retry_with_reserve(use_reserve, || {
            set_attr(&self.directory, WATERMARK, mark, XattrFlags::empty())
        })
        .map_err(|_| Error::RecoveryRequired)?;
        boundary("journal-watermark-set");
        self.flush_watermark()
            .map_err(|_| Error::RecoveryRequired)?;
        boundary("journal-pinned");
        self.retry_with_reserve(use_reserve, || {
            fs::renameat(&self.directory, stage_name(stage), &self.directory, JOURNAL)?;
            Ok(())
        })
        .map_err(|_| Error::RecoveryRequired)?;
        boundary("journal-renamed");
        self.sync().map_err(|_| Error::RecoveryRequired)?;
        boundary("journal-durable");
        Ok(mark)
    }
}

impl Drop for Disk {
    fn drop(&mut self) {
        let _ = fs::flock(&self.lock, FlockOperation::Unlock);
        // A fork can retain the open descriptions until exec even with
        // CLOEXEC. Release both root claims before closing the descriptors.
        let _ = fs::flock(&self.directory, FlockOperation::Unlock);
    }
}

pub(crate) fn boundary(point: &str) {
    #[cfg(test)]
    crate::tests::boundary(point);
    let _ = point;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Cache, Limits};

    #[test]
    fn dropping_root_releases_locks_with_inherited_descriptions() {
        let (_temp, path) = crate::tests::fixture();
        drop(Cache::create(&path, Limits::default()).unwrap());
        let (disk, _) = Disk::acquire(&path, false).unwrap();
        let inherited_directory = disk.directory.try_clone().unwrap();
        let inherited_lock = disk.lock.try_clone().unwrap();
        drop(disk);

        assert!(Cache::open(&path, Limits::default()).is_ok());
        drop((inherited_directory, inherited_lock));
    }
}
