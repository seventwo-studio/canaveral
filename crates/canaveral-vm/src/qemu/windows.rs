use super::{
    args::clean_path, disk, process, quiet_command, wait_tool_until, BootInstant, FIRMWARE_VARS,
    TOOL_TIMEOUT,
};
use crate::{
    qemu_owner::{OwnedDirectory, OwnedPath, Record, TpmState, WindowsOwner},
    Boot, DriverError, ErrorCode, InstanceHandle, PinnedWindowsMedia, Result, SupervisorToken,
    VmSpec, WindowsBoot, WindowsPhase,
};
use rustix::{
    fs::{self as fd_fs, AtFlags, Dir, FileType, Mode, OFlags, RenameFlags},
    process::geteuid,
};
use serde::{Deserialize, Serialize};

use sha2::{Digest, Sha256};
use std::{
    ffi::CStr,
    fs::{self, File, OpenOptions},
    io::{self, Read, Seek, Write},
    os::{
        fd::AsRawFd,
        unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    },
    path::{Path, PathBuf},
    process::Stdio,
};
use uuid::Uuid;

pub(super) const TPM_SOCKET: &str = "tpm.sock";
const TPM_DIRECTORY: &str = "tpm";
const TPM_PERMANENT: &str = "tpm2-00.permall";
const MAX_TPM_STATE: u64 = 32 * 1024 * 1024;
const DIRECTORY_OWNER: &CStr = c".directory-owner.json";
const DIRECTORY_FLAGS: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);
const FILE_FLAGS: OFlags = OFlags::RDONLY
    .union(OFlags::NOFOLLOW)
    .union(OFlags::NONBLOCK)
    .union(OFlags::CLOEXEC);
const FIRMWARE: &str = "windows-uefi.fd";
const INSTALLER: &str = "windows-install.iso";
const DRIVERS: &str = "windows-drivers.iso";
const ANSWER: &str = "windows-answer.iso";
const COMPLETION: &str = "windows-installed.json";
const INSTALL_EXECUTION: &str = "windows-install-executed.json";
pub(super) const LAUNCH_FENCE: &str = "windows-launch.json";

fn invalid() -> io::Error {
    io::ErrorKind::InvalidData.into()
}

fn inputs(boot: &WindowsBoot) -> impl Iterator<Item = (&'static str, &PinnedWindowsMedia)> {
    [
        (FIRMWARE, Some(&boot.firmware.code)),
        (FIRMWARE_VARS, Some(&boot.firmware.variables_template)),
        (INSTALLER, Some(&boot.installer)),
        (DRIVERS, boot.drivers.as_ref()),
        (ANSWER, boot.answer.as_ref()),
    ]
    .into_iter()
    .filter_map(|(name, media)| media.map(|media| (name, media)))
}

pub(super) fn validate(spec: &VmSpec, directory: &Path) -> io::Result<()> {
    spec.validate_windows().map_err(io::Error::other)?;
    let Boot::Windows(boot) = &spec.boot else {
        return Err(invalid());
    };
    for (_, media) in inputs(boot) {
        clean_path(&media.path)?;
        if media.path.starts_with(directory) {
            return Err(invalid());
        }
    }
    rustix::net::SocketAddrUnix::new(directory.join(TPM_SOCKET))?;
    Ok(())
}

fn open_regular(path: &Path) -> io::Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags((OFlags::NOFOLLOW | OFlags::NONBLOCK).bits() as i32)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(invalid());
    }
    Ok(file)
}

fn verify(mut file: &File, digest: &[u8; 32]) -> io::Result<()> {
    let mut sha = Sha256::new();
    io::copy(&mut file, &mut sha)?;
    let actual: [u8; 32] = sha.finalize().into();
    if &actual == digest {
        Ok(())
    } else {
        Err(invalid())
    }
}

fn open_source(name: &str, media: &PinnedWindowsMedia) -> io::Result<File> {
    let source = open_regular(&media.path)?;
    if name == FIRMWARE && source.metadata()?.mode() & 0o222 != 0 {
        return Err(invalid());
    }
    Ok(source)
}

pub(super) fn verify_sources(boot: &WindowsBoot) -> Result<()> {
    for (name, media) in inputs(boot) {
        open_source(name, media)
            .and_then(|file| verify(&file, &media.sha256))
            .map_err(|_| {
                DriverError::Refused(if matches!(name, FIRMWARE | FIRMWARE_VARS) {
                    ErrorCode::WindowsFirmwareUnavailable
                } else {
                    ErrorCode::WindowsMediaUnverified
                })
            })?;
    }
    Ok(())
}

pub(super) fn stage(
    boot: &WindowsBoot,
    directory: &Path,
    identity: &OwnedDirectory,
) -> io::Result<WindowsOwner> {
    let mut immutable = Vec::new();
    let mut variable_stamp = None;
    for (name, media) in inputs(boot) {
        let mut source = open_source(name, media)?;
        let mut copy = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(directory.join(name))?;
        io::copy(&mut source, &mut copy)?;
        copy.rewind()?;
        verify(&copy, &media.sha256)?;
        if name == FIRMWARE_VARS {
            variable_stamp = Some(OwnedPath::from(copy.metadata()?));
        } else {
            copy.set_permissions(fs::Permissions::from_mode(0o400))?;
            immutable.push((name.to_owned(), disk::BaseStamp::read(&copy)?));
        }
        copy.sync_all()?;
    }
    let tpm = directory.join(TPM_DIRECTORY);
    fs::create_dir(&tpm)?;
    fs::set_permissions(&tpm, fs::Permissions::from_mode(0o700))?;
    disk::write(&directory.join(LAUNCH_FENCE), &Option::<super::Run>::None)?;
    Ok(WindowsOwner {
        immutable,
        variables: variable_stamp.ok_or_else(invalid)?,
        tpm: fs::metadata(tpm)?.into(),
        directory: identity.clone(),
        tpm_state: TpmState::Fresh,
        completed_install: None,
    })
}

pub(super) fn verify_assets(owner: &WindowsOwner, directory: &Path) -> io::Result<()> {
    open_assets(owner, directory).map(|_| ())
}

pub(super) fn tpm_directory(expected: &OwnedPath, path: &Path) -> io::Result<File> {
    let dir = OpenOptions::new()
        .read(true)
        .custom_flags((OFlags::NOFOLLOW | OFlags::DIRECTORY).bits() as i32)
        .open(path.join(TPM_DIRECTORY))?;
    let info = dir.metadata()?;
    if info.uid() != geteuid().as_raw()
        || info.mode() & 0o077 != 0
        || OwnedPath::from(info) != *expected
    {
        return Err(invalid());
    }
    Ok(dir)
}

fn permanent_digest(dir: &File, sync: bool) -> io::Result<Option<[u8; 32]>> {
    let file = match fd_fs::openat(dir, TPM_PERMANENT, FILE_FLAGS, Mode::empty()) {
        Ok(fd) => File::from(fd),
        Err(rustix::io::Errno::NOENT) => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let info = file.metadata()?;
    if !info.is_file()
        || info.uid() != geteuid().as_raw()
        || info.mode() & 0o077 != 0
        || info.len() == 0
        || info.len() > MAX_TPM_STATE
        || info.nlink() != 1
    {
        return Err(invalid());
    }
    if sync {
        file.sync_all()?;
        dir.sync_all()?;
    }
    let mut sha = Sha256::new();
    if io::copy(&mut file.take(MAX_TPM_STATE + 1), &mut sha)? != info.len() {
        return Err(invalid());
    }
    Ok(Some(sha.finalize().into()))
}

/// Checks the TPM directory against the recorded state and returns the
/// state the next launch must start from: `Fresh` (no guest has used a TPM
/// yet) or `Sealed`. Lost or substituted permanent state is refused, so a
/// lost TPM never silently becomes a new one.
pub(super) fn verify_tpm(
    owner: &WindowsOwner,
    path: &Path,
    phase: WindowsPhase,
) -> io::Result<(File, TpmState)> {
    let dir = tpm_directory(&owner.tpm, path)?;
    let present = permanent_digest(&dir, false)?;
    let install = phase == WindowsPhase::Install;
    let state = match (owner.tpm_state, present) {
        // No guest has executed with a TPM of this instance.
        (
            TpmState::Fresh
            | TpmState::InUse {
                initialised: false, ..
            },
            None,
        ) if install => TpmState::Fresh,
        // Initialisation may have finished before its record; no guest ran.
        (
            TpmState::InUse {
                generation,
                initialised: false,
            },
            Some(sha256),
        ) if install => TpmState::Sealed { generation, sha256 },
        // The writer ended without a seal (for example after launcher loss).
        // Only present, private permanent state from that writer is kept.
        (
            TpmState::InUse {
                generation,
                initialised: true,
            },
            Some(sha256),
        ) => TpmState::Sealed { generation, sha256 },
        (TpmState::Sealed { generation, sha256 }, Some(actual)) if actual == sha256 => {
            TpmState::Sealed { generation, sha256 }
        }
        _ => return Err(invalid()),
    };
    Ok((dir, state))
}

pub(super) fn initialize_tpm(directory: &Path, deadline: BootInstant) -> io::Result<()> {
    let mut stream = super::wire::connect(&directory.join(TPM_SOCKET), deadline)?;
    // swtpm control protocol uses big-endian u32 values. INIT (2, flags 0)
    // creates permanent state. STOP (14) leaves the emulator ready for the
    // normal QEMU initialization on its own control connection.
    for command in [&[0, 0, 0, 2, 0, 0, 0, 0][..], &[0, 0, 0, 14][..]] {
        super::wire::write_all(&mut stream, command, deadline)?;
        let mut reply = [0; 4];
        super::wire::read_exact(&mut stream, &mut reply, deadline)?;
        if reply != [0; 4] {
            return Err(invalid());
        }
    }
    let state = OpenOptions::new()
        .read(true)
        .custom_flags((OFlags::NOFOLLOW | OFlags::DIRECTORY).bits() as i32)
        .open(directory.join(TPM_DIRECTORY))?;
    permanent_digest(&state, true)?.ok_or_else(invalid)?;
    Ok(())
}

/// Records the stopped writer's permanent state. Call only after both
/// processes of `run` are confirmed gone, under the instance lock.
pub(super) fn seal_tpm(directory: &Path, run: &super::Run) -> io::Result<()> {
    if run.windows.is_none() {
        return Ok(());
    }
    let mut owner = super::read_owner(&directory.join(super::RECORD))?;
    let windows = owner.windows.as_mut().ok_or_else(invalid)?;
    match windows.tpm_state {
        TpmState::InUse {
            generation,
            initialised: true,
        } if generation == run.generation => {
            let state = tpm_directory(&windows.tpm, directory)?;
            let sha256 = permanent_digest(&state, true)?.ok_or_else(invalid)?;
            windows.tpm_state = TpmState::Sealed { generation, sha256 };
            super::write_owner(&directory.join(super::RECORD), &owner)
        }
        // No guest used it; the next start reconciles this state.
        TpmState::InUse { generation, .. } | TpmState::Sealed { generation, .. }
            if generation == run.generation =>
        {
            Ok(())
        }
        _ => Err(invalid()),
    }
}

/// Persists that `generation` may write the TPM state before swtpm starts.
pub(super) fn reserve_tpm(
    dir: &Path,
    owner: &mut Record,
    generation: Uuid,
    initialised: bool,
) -> io::Result<()> {
    owner.windows.as_mut().ok_or_else(invalid)?.tpm_state = TpmState::InUse {
        generation,
        initialised,
    };
    super::write_owner(&dir.join(super::RECORD), owner)
}

/// Persists a normalised TPM state found by [`verify_tpm`] before launch.
pub(super) fn record_tpm_state(dir: &Path, owner: &mut Record, state: TpmState) -> io::Result<()> {
    let windows = owner.windows.as_mut().ok_or_else(invalid)?;
    if windows.tpm_state != state {
        windows.tpm_state = state;
        super::write_owner(&dir.join(super::RECORD), owner)?;
    }
    Ok(())
}

fn fdset(name: &str) -> io::Result<u8> {
    match name {
        FIRMWARE => Ok(2),
        FIRMWARE_VARS => Ok(3),
        INSTALLER => Ok(4),
        DRIVERS => Ok(5),
        ANSWER => Ok(6),
        _ => Err(invalid()),
    }
}

fn open_assets(owner: &WindowsOwner, directory: &Path) -> io::Result<Vec<(u8, File)>> {
    let mut files = Vec::new();
    for (name, stamp) in &owner.immutable {
        let file = open_regular(&directory.join(name))?;
        stamp.verify(&file)?;
        files.push((fdset(name)?, file));
    }
    let variables = OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags((OFlags::NOFOLLOW | OFlags::NONBLOCK).bits() as i32)
        .open(directory.join(FIRMWARE_VARS))?;
    let info = variables.metadata()?;
    if !info.is_file()
        || info.uid() != geteuid().as_raw()
        || info.mode() & 0o077 != 0
        || OwnedPath::from(info) != owner.variables
    {
        return Err(invalid());
    }
    files.push((fdset(FIRMWARE_VARS)?, variables));
    Ok(files)
}

pub(super) fn add_media_descriptors(
    owner: &WindowsOwner,
    phase: WindowsPhase,
    command: &mut std::process::Command,
) -> io::Result<Vec<File>> {
    let mut inherited = Vec::new();
    for (set, file) in open_assets(owner, Path::new("."))? {
        if phase == WindowsPhase::Run && set >= fdset(INSTALLER)? {
            continue;
        }
        let file: File = if file.as_raw_fd() < 3 {
            rustix::io::fcntl_dupfd_cloexec(&file, 3)?.into()
        } else {
            file
        };
        rustix::io::fcntl_setfd(&file, rustix::io::FdFlags::empty())?;
        command.args(["-add-fd", &format!("fd={},set={set}", file.as_raw_fd())]);
        inherited.push(file);
    }
    Ok(inherited)
}

pub(super) fn completion(directory: &Path) -> io::Result<Option<Uuid>> {
    super::read_optional(&directory.join(COMPLETION))
}

pub(super) fn phase(owner: &WindowsOwner, directory: &Path) -> io::Result<WindowsPhase> {
    phase_from_receipt(owner, completion(directory)?)
}

pub(super) fn phase_from_receipt(
    owner: &WindowsOwner,
    receipt: Option<Uuid>,
) -> io::Result<WindowsPhase> {
    if receipt != owner.completed_install {
        return Err(invalid());
    }
    Ok(if owner.completed_install.is_some() {
        WindowsPhase::Run
    } else {
        WindowsPhase::Install
    })
}

pub(super) fn stage_path(root: &Path, id: Uuid) -> std::path::PathBuf {
    root.join(format!(".windows-stage-{id}"))
}

fn reap_path(root: &Path, id: Uuid) -> std::path::PathBuf {
    root.join(format!(".windows-reap-{id}"))
}

fn lifecycle_pending(path: &Path) -> Result<bool> {
    let present = |path: &Path| match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(_) => Err(DriverError::OutcomeUnknown(
            ErrorCode::CannotReadOwnershipRecord,
        )),
    };
    Ok(present(path)? || present(&path.with_extension("owner"))?)
}

pub(super) fn stage_pending(root: &Path, id: Uuid) -> Result<bool> {
    lifecycle_pending(&stage_path(root, id))
}

pub(super) fn reap_pending(root: &Path, id: Uuid) -> Result<bool> {
    lifecycle_pending(&reap_path(root, id))
}

#[derive(Deserialize, PartialEq, Serialize)]
struct StageIntent {
    installation: Uuid,
    verifier: Option<[u8; 32]>,
    directory: OwnedDirectory,
}

#[derive(Deserialize, PartialEq, Serialize)]
struct ReapIntent {
    handle: InstanceHandle,
    verifier: Option<[u8; 32]>,
    directory: OwnedDirectory,
}

fn private_dir(dir: &File) -> io::Result<OwnedPath> {
    let metadata = dir.metadata()?;
    if metadata.uid() != geteuid().as_raw() || metadata.mode() & 0o777 != 0o700 {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(metadata.into())
}

fn directory_mismatch() -> DriverError {
    DriverError::Refused(ErrorCode::InstanceNotOwned)
}

fn create_stage(root: &File) -> io::Result<(String, OwnedDirectory)> {
    let marker = Uuid::new_v4();
    let name = format!(".windows-pending-{marker}");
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
    file.sync_all()?;
    dir.sync_all()?;
    root.sync_all()?;
    Ok((name, OwnedDirectory { path, marker }))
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

fn verify_directory(dir: &File, expected: &OwnedDirectory) -> Result<bool> {
    if private_dir(dir).ok().as_ref() != Some(&expected.path) {
        return Err(directory_mismatch());
    }
    marker_matches(dir, expected.marker).map_err(|_| directory_mismatch())
}

pub(super) fn verify_completion_directory(owner: &WindowsOwner, directory: &Path) -> Result<()> {
    let dir = fd_fs::open(directory, DIRECTORY_FLAGS, Mode::empty())
        .map(File::from)
        .map_err(|_| directory_mismatch())?;
    if !verify_directory(&dir, &owner.directory)? {
        return Err(directory_mismatch());
    }
    Ok(())
}

fn remove_contents(dir: &File, keep_marker: bool) -> io::Result<()> {
    for entry in Dir::read_from(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        if matches!(name.to_bytes(), b"." | b"..") || (keep_marker && name == DIRECTORY_OWNER) {
            continue;
        }
        let info = fd_fs::statat(dir, name, AtFlags::SYMLINK_NOFOLLOW)?;
        if FileType::from_raw_mode(info.st_mode) == FileType::Directory {
            let child = File::from(fd_fs::openat(dir, name, DIRECTORY_FLAGS, Mode::empty())?);
            let actual = child.metadata()?;
            if (actual.dev(), actual.ino()) != (info.st_dev, info.st_ino)
                || actual.dev() != dir.metadata()?.dev()
            {
                return Err(invalid());
            }
            remove_contents(&child, false)?;
            remove_dir_entry(dir, name, &actual.into())?;
        } else {
            // unlinkat removes symlinks themselves, never their targets.
            fd_fs::unlinkat(dir, name, AtFlags::empty())?;
        }
    }
    dir.sync_all()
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

fn remove_owned(root: &File, name: &std::ffi::OsStr, expected: &OwnedDirectory) -> Result<()> {
    let dir = match fd_fs::openat(root, name, DIRECTORY_FLAGS, Mode::empty()) {
        Ok(fd) => File::from(fd),
        Err(rustix::io::Errno::NOENT) => return Ok(()),
        Err(_) => return Err(directory_mismatch()),
    };
    let uncertain = |_| DriverError::OutcomeUnknown(ErrorCode::CannotRemoveDetachedInstanceFiles);
    if verify_directory(&dir, expected)? {
        remove_contents(&dir, true).map_err(uncertain)?;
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

pub(super) fn prepare_stage(
    root: &Path,
    handle: &InstanceHandle,
    supervisor: Option<SupervisorToken>,
) -> Result<(PathBuf, OwnedDirectory)> {
    let path = stage_path(root, handle.id);
    let name = path.file_name().expect("stage name");
    let receipt = path.with_extension("owner");
    let failed = |_| DriverError::Failed(ErrorCode::CannotStageInstanceDiskOrBootFiles);
    let parent = File::from(
        fd_fs::open(root, DIRECTORY_FLAGS, Mode::empty()).map_err(|error| failed(error.into()))?,
    );
    if let Some(intent) =
        super::read_optional::<StageIntent>(&receipt).map_err(|_| directory_mismatch())?
    {
        if intent.installation != handle.installation {
            return Err(directory_mismatch());
        }
        crate::authorize_supervisor(intent.verifier, supervisor)?;
        remove_owned(&parent, name, &intent.directory)?;
        // The receipt may have reached disk before the staging rename.
        let pending = format!(".windows-pending-{}", intent.directory.marker);
        remove_owned(&parent, pending.as_ref(), &intent.directory)?;
    } else if lifecycle_pending(&path)? {
        return Err(directory_mismatch());
    }
    let (pending, directory) = create_stage(&parent).map_err(failed)?;
    let intent = StageIntent {
        installation: handle.installation,
        verifier: supervisor.as_ref().map(SupervisorToken::verifier),
        directory,
    };
    disk::write(&receipt, &intent).map_err(failed)?;
    fd_fs::renameat_with(&parent, pending, &parent, name, RenameFlags::NOREPLACE)
        .map_err(|_| directory_mismatch())?;
    parent.sync_all().map_err(failed)?;
    Ok((path, intent.directory))
}

pub(super) fn destroy(
    root: &Path,
    directory: &Path,
    handle: &InstanceHandle,
    owner: &Record,
    supervisor: Option<SupervisorToken>,
) -> Result<()> {
    let detached = reap_path(root, handle.id);
    let receipt = detached.with_extension("owner");
    let expected = ReapIntent {
        handle: handle.clone(),
        verifier: owner.supervisor_verifier,
        directory: owner
            .windows
            .as_ref()
            .map(|windows| windows.directory.clone())
            .ok_or_else(directory_mismatch)?,
    };
    let parent = File::from(
        fd_fs::open(root, DIRECTORY_FLAGS, Mode::empty()).map_err(|_| directory_mismatch())?,
    );
    let name = directory.file_name().ok_or_else(directory_mismatch)?;
    let dir = File::from(
        fd_fs::openat(&parent, name, DIRECTORY_FLAGS, Mode::empty())
            .map_err(|_| directory_mismatch())?,
    );
    if !verify_directory(&dir, &expected.directory)?
        || super::read_optional::<ReapIntent>(&receipt)
            .map_err(|_| directory_mismatch())?
            .is_some_and(|previous| previous != expected)
    {
        return Err(directory_mismatch());
    }
    disk::write(&receipt, &expected)
        .map_err(|_| DriverError::OutcomeUnknown(ErrorCode::CannotStageInstanceDeletion))?;
    #[cfg(feature = "testing")]
    if root.join("fixture-windows-destroy-intent").exists() {
        std::process::exit(86);
    }
    fd_fs::renameat_with(
        &parent,
        name,
        &parent,
        detached.file_name().expect("reap name"),
        RenameFlags::NOREPLACE,
    )
    .map_err(|_| DriverError::Failed(ErrorCode::CannotDetachInstanceDirectory))?;
    parent.sync_all().map_err(|_| {
        DriverError::OutcomeUnknown(ErrorCode::CannotConfirmDurableInstanceDeletion)
    })?;
    #[cfg(feature = "testing")]
    if root.join("fixture-windows-destroy-cut").exists() {
        std::process::exit(86);
    }
    finish_reap(root, handle, supervisor)
}

pub(super) fn finish_reap(
    root: &Path,
    handle: &InstanceHandle,
    supervisor: Option<SupervisorToken>,
) -> Result<()> {
    let detached = reap_path(root, handle.id);
    let receipt = detached.with_extension("owner");
    let intent = super::read_optional::<ReapIntent>(&receipt)
        .map_err(|_| directory_mismatch())?
        .filter(|stored| stored.handle == *handle)
        .ok_or_else(directory_mismatch)?;
    crate::authorize_supervisor(intent.verifier, supervisor)?;
    let parent = File::from(
        fd_fs::open(root, DIRECTORY_FLAGS, Mode::empty()).map_err(|_| directory_mismatch())?,
    );
    remove_owned(
        &parent,
        detached.file_name().expect("reap name"),
        &intent.directory,
    )?;
    #[cfg(feature = "testing")]
    if root.join("fixture-windows-reap-cut").exists() {
        std::process::exit(86);
    }
    fs::remove_file(receipt)
        .and_then(|_| parent.sync_all())
        .map_err(|_| DriverError::OutcomeUnknown(ErrorCode::CannotConfirmDurableInstanceDeletion))
}

pub(super) fn record_execution(directory: &Path, generation: Uuid) -> io::Result<()> {
    disk::write(&directory.join(INSTALL_EXECUTION), &generation)
}

pub(super) fn executed(directory: &Path, generation: Uuid) -> io::Result<bool> {
    Ok(super::read_optional::<Uuid>(&directory.join(INSTALL_EXECUTION))? == Some(generation))
}

pub(super) fn complete(directory: &Path, generation: Uuid) -> io::Result<()> {
    disk::write(&directory.join(COMPLETION), &generation)
}

pub(super) const CPU: &str = "Skylake-Client-noTSX-IBRS,enforce";

pub(super) fn machine(boot: &WindowsBoot) -> &'static str {
    if boot.firmware.secure_boot {
        "pc-q35-8.2,smm=on"
    } else {
        "pc-q35-8.2"
    }
}

pub(super) fn probe_qemu(path: &Path, boot: &WindowsBoot, deadline: BootInstant) -> Result<()> {
    let probe = || -> io::Result<()> {
        let mut command = quiet_command(path);
        command
            .args([
                "-nodefaults",
                "-no-user-config",
                "-display",
                "none",
                "-monitor",
                "none",
                "-S",
                "-accel",
                "kvm",
                "-machine",
                machine(boot),
                "-cpu",
                CPU,
                "-m",
                "128",
                "-qmp",
                "stdio",
            ])
            .stdin(Stdio::piped());
        process::configure_child(&mut command);
        let mut child = process::spawn_native(&mut command)?;
        let sent = child.stdin.take().ok_or_else(invalid).and_then(|mut pipe| {
            pipe.write_all(b"{\"execute\":\"qmp_capabilities\"}\n{\"execute\":\"quit\"}\n")
        });
        let exited = wait_tool_until(child, deadline);
        sent.and(exited)
    };
    probe().map_err(|_| DriverError::Refused(ErrorCode::WindowsHardwareUnavailable))
}

pub fn probe_swtpm(path: &Path) -> Result<()> {
    probe_swtpm_until(path, BootInstant::after(TOOL_TIMEOUT))
}

pub(super) fn probe_swtpm_until(path: &Path, deadline: BootInstant) -> Result<()> {
    let probe = || -> io::Result<()> {
        clean_path(path)?;
        let mut command = quiet_command(path);
        command
            .args(["socket", "--print-capabilities"])
            .stdout(Stdio::piped());
        process::configure_child(&mut command);
        let mut child = process::spawn_native(&mut command)?;
        let stdout = child.stdout.take().ok_or_else(invalid)?;
        wait_tool_until(child, deadline)?;
        let response: serde_json::Value = serde_json::from_reader(stdout.take(65536))?;
        if response["features"]
            .as_array()
            .is_some_and(|features| features.iter().any(|entry| entry == "tpm-2.0"))
        {
            Ok(())
        } else {
            Err(invalid())
        }
    };
    probe().map_err(|_| DriverError::Refused(ErrorCode::SwtpmUnavailable))
}

pub(super) fn tpm_args(state: &Path) -> io::Result<Vec<String>> {
    Ok(vec![
        "socket".into(),
        "--tpm2".into(),
        "--tpmstate".into(),
        format!("dir={},mode=0600", clean_path(state)?),
        "--ctrl".into(),
        format!("type=unixio,path={TPM_SOCKET},mode=0600"),
    ])
}

pub(super) fn socket_ready(directory: &Path, deadline: super::BootInstant) -> io::Result<bool> {
    let path = directory.join(TPM_SOCKET);
    match fs::symlink_metadata(&path) {
        Ok(info)
            if info.file_type().is_socket()
                && info.uid() == geteuid().as_raw()
                && info.mode() & 0o077 == 0 =>
        {
            // bind(2) publishes the file before listen(2) can accept QEMU.
            match super::wire::connect(&path, deadline) {
                Ok(_) => Ok(true),
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::ConnectionRefused | io::ErrorKind::NotFound
                    ) =>
                {
                    Ok(false)
                }
                Err(error) => Err(error),
            }
        }
        Ok(_) => Err(invalid()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

pub(super) fn extend_qemu_args(
    arguments: &mut Vec<String>,
    boot: &WindowsBoot,
    directory: &Path,
    phase: WindowsPhase,
    id: Uuid,
) -> io::Result<()> {
    arguments.extend([
        // Keep QMP available for a positive halt after Windows shuts down.
        "-no-shutdown".into(),
        "-uuid".into(),
        id.to_string(),
        "-device".into(),
        "VGA".into(),
        "-drive".into(),
        "if=pflash,unit=0,format=raw,readonly=on,file=/dev/fdset/2".into(),
        "-drive".into(),
        "if=pflash,unit=1,format=raw,file=/dev/fdset/3".into(),
        "-chardev".into(),
        format!(
            "socket,id=chrtpm,path={}",
            clean_path(&directory.join(TPM_SOCKET))?
        ),
        "-tpmdev".into(),
        "emulator,id=tpm0,chardev=chrtpm".into(),
        "-device".into(),
        "tpm-tis,tpmdev=tpm0".into(),
    ]);
    if boot.firmware.secure_boot {
        arguments.extend(["-global".into(), "cfi.pflash01.secure=on".into()]);
    }
    if phase == WindowsPhase::Install {
        for (port, id, name, attach) in [
            (1, "wininstall", INSTALLER, true),
            (2, "windrivers", DRIVERS, boot.drivers.is_some()),
            (3, "winanswer", ANSWER, boot.answer.is_some()),
        ] {
            if attach {
                arguments.extend([
                    "-drive".into(),
                    format!(
                        "if=none,id={id},format=raw,media=cdrom,readonly=on,file=/dev/fdset/{}",
                        fdset(name)?
                    ),
                    "-device".into(),
                    format!(
                        "ide-cd,bus=ide.{port},drive={id}{}",
                        if port == 1 { ",bootindex=0" } else { "" }
                    ),
                ]);
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tpm_socket_requires_a_listener() {
        use rustix::net::{AddressFamily, SocketAddrUnix, SocketFlags, SocketType};
        use std::time::Duration;
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let path = dir.path().join(TPM_SOCKET);
        let socket = rustix::net::socket_with(
            AddressFamily::UNIX,
            SocketType::STREAM,
            SocketFlags::CLOEXEC,
            None,
        )
        .unwrap();
        rustix::net::bind(&socket, &SocketAddrUnix::new(&path).unwrap()).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
        let deadline = || super::super::BootInstant::after(Duration::from_secs(2));
        assert!(!socket_ready(dir.path(), deadline()).unwrap());
        rustix::net::listen(&socket, 4).unwrap();
        assert!(socket_ready(dir.path(), deadline()).unwrap());
    }

    #[test]
    fn exact_windows_boot_arguments() {
        let mut spec: VmSpec =
            serde_json::from_str(include_str!("../../tests/windows-boot-spec.json")).unwrap();
        let state = Path::new("/state/instance");
        let id = Uuid::from_u128(42);
        let emit = |spec: &VmSpec, phase| {
            super::super::args::build(spec, state, false, None, 9, Some((phase, id))).unwrap()
        };
        let expected = [
            "-nodefaults",
            "-no-user-config",
            "-display",
            "none",
            "-monitor",
            "none",
            "-S",
            "-accel",
            "kvm",
            "-machine",
            "pc-q35-8.2,smm=on",
            "-cpu",
            "Skylake-Client-noTSX-IBRS,enforce",
            "-smp",
            "2",
            "-m",
            "4096",
            "-qmp",
            "unix:/state/instance/qmp.sock,server=on,wait=off",
            "-add-fd",
            "fd=9,set=1",
            "-blockdev",
            r#"{"driver":"raw","file":{"driver":"file","filename":"/dev/fdset/1","read-only":true},"node-name":"base","read-only":true}"#,
            "-blockdev",
            r#"{"backing":"base","driver":"qcow2","file":{"driver":"file","filename":"/state/instance/boot.qcow2"},"node-name":"boot"}"#,
            "-device",
            "ide-hd,bus=ide.0,drive=boot,bootindex=1",
            "-nic",
            "none",
            "-netdev",
            "tap,id=link,ifname=fixture-tap,script=no,downscript=no",
            "-device",
            "e1000e,netdev=link",
            "-no-shutdown",
            "-uuid",
            "00000000-0000-0000-0000-00000000002a",
            "-device",
            "VGA",
            "-drive",
            "if=pflash,unit=0,format=raw,readonly=on,file=/dev/fdset/2",
            "-drive",
            "if=pflash,unit=1,format=raw,file=/dev/fdset/3",
            "-chardev",
            "socket,id=chrtpm,path=/state/instance/tpm.sock",
            "-tpmdev",
            "emulator,id=tpm0,chardev=chrtpm",
            "-device",
            "tpm-tis,tpmdev=tpm0",
            "-global",
            "cfi.pflash01.secure=on",
            "-drive",
            "if=none,id=wininstall,format=raw,media=cdrom,readonly=on,file=/dev/fdset/4",
            "-device",
            "ide-cd,bus=ide.1,drive=wininstall,bootindex=0",
            "-drive",
            "if=none,id=windrivers,format=raw,media=cdrom,readonly=on,file=/dev/fdset/5",
            "-device",
            "ide-cd,bus=ide.2,drive=windrivers",
            "-drive",
            "if=none,id=winanswer,format=raw,media=cdrom,readonly=on,file=/dev/fdset/6",
            "-device",
            "ide-cd,bus=ide.3,drive=winanswer",
        ];
        assert_eq!(emit(&spec, WindowsPhase::Install), expected);
        let mut run: Vec<_> = expected[..expected.len() - 12].to_vec();
        let disk = run
            .iter_mut()
            .find(|arg| arg.starts_with("ide-hd,"))
            .unwrap();
        *disk = "ide-hd,bus=ide.0,drive=boot,bootindex=0";
        assert_eq!(emit(&spec, WindowsPhase::Run), run);
        let Boot::Windows(boot) = &mut spec.boot else {
            unreachable!()
        };
        boot.firmware.secure_boot = false;
        assert!(emit(&spec, WindowsPhase::Run).contains(&"pc-q35-8.2".into()));
        assert!(!emit(&spec, WindowsPhase::Run).contains(&"cfi.pflash01.secure=on".into()));
        assert_eq!(
            tpm_args(Path::new("/proc/self/fd/13")).unwrap(),
            [
                "socket",
                "--tpm2",
                "--tpmstate",
                "dir=/proc/self/fd/13,mode=0600",
                "--ctrl",
                "type=unixio,path=tpm.sock,mode=0600"
            ]
        );
    }
}
