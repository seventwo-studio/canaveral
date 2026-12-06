use super::{args::clean_path, disk, process, quiet_command, wait_tool, FIRMWARE_VARS};
use crate::{
    qemu_owner::{OwnedPath, WindowsOwner},
    Boot, DriverError, ErrorCode, PinnedWindowsMedia, Result, VmSpec, WindowsBoot, WindowsPhase,
};
use rustix::{fs::OFlags, process::geteuid};

use sha2::{Digest, Sha256};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read, Seek, Write},
    os::{
        fd::AsRawFd,
        unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    },
    path::Path,
    process::Stdio,
};
use uuid::Uuid;

pub(super) const TPM_SOCKET: &str = "tpm.sock";
const TPM_DIRECTORY: &str = "tpm";
const FIRMWARE: &str = "windows-uefi.fd";
const INSTALLER: &str = "windows-install.iso";
const DRIVERS: &str = "windows-drivers.iso";
const ANSWER: &str = "windows-answer.iso";
const COMPLETION: &str = "windows-installed.json";
const INSTALL_EXECUTION: &str = "windows-install-executed.json";
pub(super) const LAUNCH_FENCE: &str = "windows-launch.json";

impl From<fs::Metadata> for OwnedPath {
    fn from(metadata: fs::Metadata) -> Self {
        Self {
            device: metadata.dev(),
            inode: metadata.ino(),
        }
    }
}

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

pub(super) fn stage(boot: &WindowsBoot, directory: &Path) -> io::Result<WindowsOwner> {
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
        completed_install: None,
    })
}

pub(super) fn verify_assets(owner: &WindowsOwner, directory: &Path) -> io::Result<()> {
    open_assets(owner, directory)?;
    tpm_directory(&owner.tpm, directory)?;
    Ok(())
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
    if completion(directory)? != owner.completed_install {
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

pub(super) fn destroy(
    root: &Path,
    directory: &Path,
    handle: &crate::InstanceHandle,
    verifier: Option<[u8; 32]>,
    supervisor: Option<crate::SupervisorToken>,
) -> Result<()> {
    let detached = reap_path(root, handle.id);
    let intent = detached.with_extension("owner");
    if !matches!(fs::symlink_metadata(&detached), Err(error) if error.kind() == io::ErrorKind::NotFound)
    {
        return Err(DriverError::OutcomeUnknown(
            ErrorCode::CannotConfirmDurableInstanceDeletion,
        ));
    }
    // A prior intent may be present after an interrupted detach. It must
    // authorize cleanup for this exact instance before we reuse its path.
    if super::read_optional::<(crate::InstanceHandle, Option<[u8; 32]>)>(&intent)
        .map_err(|_| DriverError::OutcomeUnknown(ErrorCode::CannotReadOwnershipRecord))?
        .is_some_and(|(previous, saved)| previous != *handle || saved != verifier)
    {
        return Err(DriverError::Refused(ErrorCode::InstanceNotOwned));
    }
    disk::write(&intent, &(handle, verifier))
        .map_err(|_| DriverError::OutcomeUnknown(ErrorCode::CannotStageInstanceDeletion))?;
    #[cfg(feature = "testing")]
    if root.join("fixture-windows-destroy-intent").exists() {
        std::process::exit(86);
    }
    fs::rename(directory, &detached)
        .map_err(|_| DriverError::Failed(ErrorCode::CannotDetachInstanceDirectory))?;
    disk::sync(root).map_err(|_| {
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
    handle: &crate::InstanceHandle,
    supervisor: Option<crate::SupervisorToken>,
) -> Result<()> {
    let detached = reap_path(root, handle.id);
    let intent = detached.with_extension("owner");
    let (_, verifier) = super::read_optional::<(crate::InstanceHandle, Option<[u8; 32]>)>(&intent)
        .map_err(|_| DriverError::OutcomeUnknown(ErrorCode::CannotReadOwnershipRecord))?
        .filter(|(stored, _)| stored == handle)
        .ok_or(DriverError::Refused(ErrorCode::InstanceNotOwned))?;
    crate::authorize_supervisor(verifier, supervisor)?;
    let remove = || -> io::Result<()> {
        match disk::private_directory(&detached) {
            Ok(()) => fs::remove_dir_all(&detached)?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => (),
            Err(error) => return Err(error),
        }
        disk::sync(root)
    };
    remove()
        .map_err(|_| DriverError::OutcomeUnknown(ErrorCode::CannotRemoveDetachedInstanceFiles))?;
    #[cfg(feature = "testing")]
    if root.join("fixture-windows-reap-cut").exists() {
        std::process::exit(86);
    }
    fs::remove_file(intent)
        .and_then(|_| disk::sync(root))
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

pub(super) fn probe_qemu(path: &Path, boot: &WindowsBoot) -> Result<()> {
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
        let exited = wait_tool(child);
        sent.and(exited)
    };
    probe().map_err(|_| DriverError::Refused(ErrorCode::WindowsHardwareUnavailable))
}

pub fn probe_swtpm(path: &Path) -> Result<()> {
    let probe = || -> io::Result<()> {
        clean_path(path)?;
        let mut command = quiet_command(path);
        command
            .args(["socket", "--print-capabilities"])
            .stdout(Stdio::piped());
        process::configure_child(&mut command);
        let mut child = process::spawn_native(&mut command)?;
        let stdout = child.stdout.take().ok_or_else(invalid)?;
        wait_tool(child)?;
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
