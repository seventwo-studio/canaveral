use crate::{layout::BIND, Error, Layout, Result, SETUP_FILE};
use rustix::process::geteuid;
use std::{
    fs::{self, DirBuilder, File, OpenOptions},
    io::{self, BufRead, BufReader, IsTerminal, Read, Write},
    net::TcpStream,
    os::unix::{
        fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
        process::CommandExt,
    },
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    File,
    Directory,
    Symlink,
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Entry {
    pub kind: Kind,
    pub uid: u32,
    pub gid: u32,
    pub mode: u32,
}

pub const ROOT: (u32, u32) = (0, 0);
pub const MAX_BINARY: usize = 256 * 1024 * 1024;
const COMMAND_PATH: &str = "/usr/sbin:/usr/bin:/sbin:/bin";

pub struct Output {
    pub status: Option<i32>,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

impl Output {
    pub fn success(&self) -> bool {
        self.status == Some(0)
    }
}

/// All effects, including the operator prompt, run through this boundary.
/// Paths are absolute within the host's root. Mutators must be durable before
/// returning and must not follow symlinks in managed paths.
pub trait Host {
    type Lock;

    fn lock(&self, parent: &str) -> Result<Self::Lock>;
    fn entry(&self, path: &str) -> Result<Option<Entry>>;
    fn read(&self, path: &str, limit: usize) -> Result<Vec<u8>>;
    fn link_target(&self, path: &str) -> Result<PathBuf>;
    fn create_link(&self, path: &str, target: &str) -> Result<()>;
    fn atomic_write(&self, path: &str, bytes: &[u8], mode: u32) -> Result<()>;
    fn create_directory(&self, path: &str) -> Result<()>;
    fn set_directory(&self, path: &str, mode: u32, owner: (u32, u32)) -> Result<()>;
    fn remove_file(&self, path: &str) -> Result<()>;
    fn remove_directory(&self, path: &str, recursive: bool) -> Result<()>;
    fn children(&self, path: &str) -> Result<Vec<String>>;
    fn run(&self, program: &str, args: &[&str]) -> Result<Output>;
    fn source_image(&self) -> Result<Vec<u8>>;
    fn new_marker(&self) -> String;
    fn api_ready(&self) -> bool;
    fn pause(&self);
    fn confirm(&self, name: &str) -> Result<bool>;
    fn setup_file(&self, layout: Layout, owner: (u32, u32)) -> Result<bool>;
}

pub struct NativeHost {
    root: PathBuf,
}

impl NativeHost {
    /// Authorizes an operation against the actual machine.
    pub fn new() -> Result<Self> {
        if !geteuid().is_root() {
            return Err(Error::RootRequired);
        }
        Ok(Self { root: "/".into() })
    }

    fn path(&self, logical: &str) -> PathBuf {
        self.root.join(logical.trim_start_matches('/'))
    }

    fn parents(&self, path: &Path) -> Result<()> {
        for parent in path
            .ancestors()
            .skip(1)
            .take_while(|p| p.starts_with(&self.root))
        {
            match optional(fs::symlink_metadata(parent))? {
                Some(meta) if meta.is_dir() && meta.uid() == 0 && meta.mode() & 0o022 == 0 => {}
                None => {}
                _ => return Err(Error::Foreign(parent.display().to_string())),
            }
        }
        Ok(())
    }

    fn checked(&self, logical: &str) -> Result<PathBuf> {
        let path = self.path(logical);
        self.parents(&path)?;
        Ok(path)
    }
}

pub(crate) fn scratch_path(parent: &str) -> String {
    format!("{parent}/.canaveral-core-write")
}

pub(crate) fn parent(path: &str) -> &str {
    path.rsplit_once('/').expect("absolute installer path").0
}

fn sync_parent(path: &Path) -> Result<()> {
    File::open(path.parent().expect("absolute installer path"))?.sync_all()?;
    Ok(())
}

pub(crate) fn optional<T>(res: io::Result<T>) -> Result<Option<T>> {
    match res {
        Ok(value) => Ok(Some(value)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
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

impl Host for NativeHost {
    type Lock = File;

    fn lock(&self, logical: &str) -> Result<Self::Lock> {
        let path = self.checked(logical)?;
        self.parents(&path.join("unused"))?;
        let file = File::open(path)?;
        match file.try_lock() {
            Ok(()) => Ok(file),
            Err(fs::TryLockError::WouldBlock) => Err(Error::Busy),
            Err(fs::TryLockError::Error(error)) => Err(error.into()),
        }
    }

    fn entry(&self, path: &str) -> Result<Option<Entry>> {
        Ok(
            optional(fs::symlink_metadata(self.checked(path)?))?.map(|meta| {
                let kind = if meta.is_file() {
                    Kind::File
                } else if meta.is_dir() {
                    Kind::Directory
                } else if meta.is_symlink() {
                    Kind::Symlink
                } else {
                    Kind::Other
                };
                Entry {
                    kind,
                    uid: meta.uid(),
                    gid: meta.gid(),
                    mode: meta.mode() & 0o7777,
                }
            }),
        )
    }

    fn read(&self, path: &str, limit: usize) -> Result<Vec<u8>> {
        let options = rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK;
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(options.bits() as i32)
            .open(self.checked(path)?)?;
        if !file.metadata()?.is_file() {
            return Err(Error::Foreign(path.into()));
        }
        read_limited(file, limit)
    }

    fn link_target(&self, path: &str) -> Result<PathBuf> {
        Ok(fs::read_link(self.checked(path)?)?)
    }

    fn create_link(&self, logical: &str, target: &str) -> Result<()> {
        let path = self.checked(logical)?;
        std::os::unix::fs::symlink(target, &path)?;
        sync_parent(&path)
    }

    fn atomic_write(&self, logical: &str, bytes: &[u8], mode: u32) -> Result<()> {
        let path = self.checked(logical)?;
        let scratch = self.checked(&scratch_path(parent(logical)))?;
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&scratch)?;
        file.write_all(bytes)?;
        let (uid, gid) = (
            rustix::process::Uid::from_raw(0),
            rustix::process::Gid::from_raw(0),
        );
        rustix::fs::fchown(&file, Some(uid), Some(gid)).map_err(io::Error::from)?;
        file.set_permissions(fs::Permissions::from_mode(mode))?;
        file.sync_all()?;
        #[cfg(target_os = "macos")]
        rustix::fs::fcntl_fullfsync(&file).map_err(io::Error::from)?;
        fs::rename(&scratch, &path)?;
        sync_parent(&path)
    }

    fn create_directory(&self, logical: &str) -> Result<()> {
        let path = self.checked(logical)?;
        DirBuilder::new().mode(0o700).create(&path)?;
        sync_parent(&path)
    }

    fn set_directory(&self, logical: &str, mode: u32, owner: (u32, u32)) -> Result<()> {
        let path = self.checked(logical)?;
        let flags = rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::DIRECTORY;
        let directory = OpenOptions::new()
            .read(true)
            .custom_flags(flags.bits() as i32)
            .open(path)?;
        let uid = rustix::process::Uid::from_raw(owner.0);
        let gid = rustix::process::Gid::from_raw(owner.1);
        directory.set_permissions(fs::Permissions::from_mode(mode))?;
        rustix::fs::fchown(&directory, Some(uid), Some(gid)).map_err(io::Error::from)?;
        directory.sync_all()?;
        Ok(())
    }

    fn remove_file(&self, logical: &str) -> Result<()> {
        let path = self.checked(logical)?;
        if optional(fs::remove_file(&path))?.is_some() {
            sync_parent(&path)?;
        }
        Ok(())
    }

    fn remove_directory(&self, logical: &str, recursive: bool) -> Result<()> {
        let path = self.checked(logical)?;
        let result = if recursive {
            if optional(fs::symlink_metadata(&path))?.is_some() {
                #[cfg(target_os = "linux")]
                check_linux_mounts(&path)?;
                let parent = path.parent().expect("absolute installer path");
                check_purge_filesystem(&path, fs::metadata(parent)?.dev())?;
            }
            fs::remove_dir_all(&path)
        } else {
            fs::remove_dir(&path)
        };
        if optional(result)?.is_some() {
            sync_parent(&path)?;
        }
        Ok(())
    }

    fn children(&self, logical: &str) -> Result<Vec<String>> {
        let path = self.checked(logical)?;
        self.parents(&path.join("unused"))?;
        let Some(entries) = optional(fs::read_dir(path))? else {
            return Ok(Vec::new());
        };
        entries
            .map(|entry| {
                entry?
                    .file_name()
                    .into_string()
                    .map_err(|_| Error::Foreign(logical.into()))
            })
            .collect()
    }

    fn run(&self, program: &str, args: &[&str]) -> Result<Output> {
        let fail = || Error::Command(program.into());
        let mut child = Command::new(program)
            .args(args)
            .env_clear()
            .env("PATH", COMMAND_PATH)
            .env("LC_ALL", "C")
            .current_dir("/")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0)
            .spawn()
            .map_err(|_| fail())?;
        let stdout = child.stdout.take().expect("piped command output");
        let stderr = child.stderr.take().expect("piped command errors");
        let seconds = if matches!(program, "/usr/bin/sudo" | "/usr/sbin/runuser") {
            3
        } else {
            120
        };
        let deadline = Instant::now() + Duration::from_secs(seconds);
        std::thread::scope(|scope| {
            let stdout = scope.spawn(|| drain_output(stdout));
            let stderr = scope.spawn(|| drain_output(stderr));
            let status = loop {
                match child.try_wait() {
                    Ok(Some(status)) => break Ok(status.code()),
                    Ok(None) if Instant::now() < deadline => {
                        std::thread::sleep(Duration::from_millis(10))
                    }
                    _ => {
                        let group = rustix::process::Pid::from_raw(child.id() as i32)
                            .expect("positive child PID");
                        let _ = rustix::process::kill_process_group(
                            group,
                            rustix::process::Signal::KILL,
                        );
                        let _ = child.wait();
                        break Err(fail());
                    }
                }
            }?;
            Ok(Output {
                status,
                stdout: stdout.join().map_err(|_| fail())??,
                stderr: stderr.join().map_err(|_| fail())??,
            })
        })
    }

    fn source_image(&self) -> Result<Vec<u8>> {
        #[cfg(target_os = "linux")]
        let executable = PathBuf::from("/proc/self/exe");
        #[cfg(not(target_os = "linux"))]
        let executable = std::env::current_exe()?;
        read_limited(File::open(executable)?, MAX_BINARY)
    }

    fn new_marker(&self) -> String {
        uuid::Uuid::new_v4().to_string()
    }

    fn api_ready(&self) -> bool {
        let timeout = Duration::from_millis(300);
        let Ok(mut stream) = TcpStream::connect_timeout(&BIND.parse().expect("loopback"), timeout)
        else {
            return false;
        };
        let request = b"GET /api/v1/installation HTTP/1.1\r\nHost: 127.0.0.1:8080\r\nConnection: close\r\n\r\n";
        if stream.set_read_timeout(Some(timeout)).is_err()
            || stream.set_write_timeout(Some(timeout)).is_err()
            || stream.write_all(request).is_err()
        {
            return false;
        }
        let mut first_line = Vec::new();
        BufReader::new(stream)
            .take(256)
            .read_until(b'\n', &mut first_line)
            .is_ok()
            && first_line.starts_with(b"HTTP/1.1 401 ")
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
        let mut line = String::new();
        io::stdin().read_line(&mut line)?;
        Ok(line.trim_end_matches(['\n', '\r']) == name)
    }

    fn setup_file(&self, layout: Layout, (uid, gid): (u32, u32)) -> Result<bool> {
        let state = self.checked(layout.state)?;
        let dir = rustix::fs::open(
            state,
            rustix::fs::OFlags::RDONLY
                | rustix::fs::OFlags::DIRECTORY
                | rustix::fs::OFlags::NOFOLLOW,
            rustix::fs::Mode::empty(),
        )
        .map_err(io::Error::from)?;
        let meta = rustix::fs::statat(&dir, SETUP_FILE, rustix::fs::AtFlags::SYMLINK_NOFOLLOW)
            .map_err(io::Error::from);
        let Some(meta) = optional(meta)? else {
            return Ok(false);
        };
        if rustix::fs::FileType::from_raw_mode(meta.st_mode as _)
            != rustix::fs::FileType::RegularFile
            || meta.st_uid != uid
            || meta.st_gid != gid
            || meta.st_mode & 0o7777 != 0o600
            || meta.st_nlink != 1
        {
            return Err(Error::Foreign(format!("{}/{SETUP_FILE}", layout.state)));
        }
        Ok(true)
    }
}

fn drain_output(mut pipe: impl Read) -> Result<Vec<u8>> {
    let mut output = Vec::new();
    let mut buffer = [0; 4096];
    loop {
        let read = pipe.read(&mut buffer)?;
        if read == 0 {
            return Ok(output);
        }
        let remaining = (64 * 1024usize).saturating_sub(output.len());
        output.extend_from_slice(&buffer[..read.min(remaining)]);
    }
}

#[cfg(target_os = "linux")]
fn check_linux_mounts(path: &Path) -> Result<()> {
    // Managed Linux roots contain no whitespace, so their prefixes appear
    // unescaped even when a nested mount name contains an escaped character.
    let path = path
        .to_str()
        .ok_or(Error::Invalid("invalid managed path"))?;
    let mounts = fs::read_to_string("/proc/self/mountinfo")?;
    let scope = format!("{path}/");
    if mounts
        .lines()
        .filter_map(|line| line.split_whitespace().nth(4))
        .any(|mount| mount == path || mount.starts_with(&scope))
    {
        return Err(Error::Foreign(path.into()));
    }
    Ok(())
}

fn check_purge_filesystem(path: &Path, device: u64) -> Result<()> {
    let meta = fs::symlink_metadata(path)?;
    if meta.dev() != device {
        return Err(Error::Foreign(path.display().to_string()));
    }
    if meta.is_dir() {
        for entry in fs::read_dir(path)? {
            check_purge_filesystem(&entry?.path(), device)?;
        }
    }
    Ok(())
}

pub(crate) fn command(host: &impl Host, program: &str, args: &[&str]) -> Result<Output> {
    let output = host.run(program, args)?;
    if !output.success() {
        return Err(Error::Command(format!("{program} {}", args[0])));
    }
    Ok(output)
}

pub(crate) fn output_text(output: &Output) -> Result<&str> {
    std::str::from_utf8(&output.stdout)
        .map_err(|_| Error::Invalid("could not parse system command output"))
}
