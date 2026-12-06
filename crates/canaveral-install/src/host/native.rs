use super::{parent, scratch_path, Entry, Host, Kind, Output, MAX_BINARY, ROOT};
use crate::{layout::BIND, Error, Layout, Platform, Result, SETUP_FILE};
use rustix::process::geteuid;
use std::{
    fs::{self, DirBuilder, File, OpenOptions},
    io::{self, IsTerminal, Read, Write},
    net::{SocketAddr, TcpStream},
    os::unix::{
        fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
        process::CommandExt,
    },
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

const COMMAND_PATH: &str = "/usr/sbin:/usr/bin:/sbin:/bin";

fn readonly(path: &Path) -> Result<bool> {
    let stats = rustix::fs::statvfs(path).map_err(io::Error::from)?;
    Ok(stats.f_flag.contains(rustix::fs::StatVfsMountFlags::RDONLY))
}

pub struct NativeHost {
    root: PathBuf,
    owner: (u32, u32),
}

impl NativeHost {
    /// Authorizes an operation against the actual machine.
    pub fn new() -> Result<Self> {
        if !geteuid().is_root() {
            return Err(Error::RootRequired);
        }
        Ok(Self {
            root: "/".into(),
            owner: ROOT,
        })
    }

    #[cfg(test)]
    fn for_test(root: PathBuf) -> Self {
        Self {
            root,
            owner: (geteuid().as_raw(), rustix::process::getegid().as_raw()),
        }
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
                Some(meta)
                    if meta.is_dir() && meta.uid() == self.owner.0 && meta.mode() & 0o022 == 0 => {}
                None => {}
                _ => return Err(Error::Foreign(parent.display().to_string())),
            }
        }
        Ok(())
    }

    fn checked(&self, logical: &str) -> Result<PathBuf> {
        let logical_path = Path::new(logical);
        if !logical_path.is_absolute()
            || logical_path
                .components()
                .any(|component| component == std::path::Component::ParentDir)
        {
            return Err(Error::Foreign(logical.into()));
        }
        let path = self.path(logical);
        self.parents(&path)?;
        Ok(path)
    }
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

    fn preflight(&self, layout: Layout, install: bool) -> Result<()> {
        if layout.platform == Platform::Linux {
            if !self.path("/run/systemd/system").is_dir()
                || !self
                    .run(
                        "/usr/bin/systemctl",
                        &["show", "--property=Version", "--value"],
                    )
                    .is_ok_and(|output| output.success() && !output.stdout.is_empty())
            {
                return Err(Error::Unsupported);
            }
            if install
                && (readonly(&self.checked("/usr")?)? || readonly(&self.checked("/usr/lib")?)?)
            {
                return Err(Error::Unsupported);
            }
        }
        Ok(())
    }

    fn lock(&self, logical: &str) -> Result<Self::Lock> {
        let path = self.checked(logical)?;
        match DirBuilder::new().mode(0o700).create(&path) {
            Ok(()) => sync_parent(&path)?,
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error.into()),
        }
        let directory = fs::symlink_metadata(&path)?;
        if !directory.is_dir()
            || directory.uid() != self.owner.0
            || directory.mode() & 0o7777 != 0o700
        {
            return Err(Error::Foreign(logical.into()));
        }
        let flags = rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK;
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .mode(0o600)
            .custom_flags(flags.bits() as i32)
            .open(path.join("lock"))?;
        let meta = file.metadata()?;
        if !meta.is_file()
            || meta.uid() != self.owner.0
            || meta.mode() & 0o7777 != 0o600
            || meta.nlink() != 1
        {
            return Err(Error::Foreign(format!("{logical}/lock")));
        }
        File::open(path)?.sync_all()?;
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
            rustix::process::Uid::from_raw(self.owner.0),
            rustix::process::Gid::from_raw(self.owner.1),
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

    fn plist_json(&self, bytes: &[u8], attributes: &[&str]) -> Result<Vec<u8>> {
        let plutil = |args: &[&str]| {
            run_command(
                "/usr/bin/plutil",
                args,
                None,
                Duration::from_secs(5),
                Some(bytes),
            )
        };
        let output = plutil(&["-convert", "json", "-o", "-", "--", "-"])?;
        if output.success() {
            return Ok(output.stdout);
        }
        // Directory Services may include binary policy attributes. Decode the
        // fields the ownership check uses even when unrelated values are opaque.
        if !plutil(&["-lint", "--", "-"])?.success() {
            return Err(Error::Invalid(
                "could not decode the Directory Services plist",
            ));
        }
        let mut record = serde_json::Map::new();
        for attribute in attributes {
            for prefix in ["dsAttrTypeStandard:", "dsAttrTypeNative:", ""] {
                let key = format!("{prefix}{attribute}");
                let result = plutil(&["-extract", &key, "json", "-o", "-", "--", "-"])?;
                if result.success() {
                    let value = serde_json::from_slice(&result.stdout).map_err(|_| {
                        Error::Invalid("could not decode the Directory Services attribute")
                    })?;
                    record.insert(key, value);
                } else if ![&result.stdout, &result.stderr].into_iter().any(|message| {
                    String::from_utf8_lossy(message).contains("No value at that key path")
                }) {
                    record.insert(key, serde_json::Value::Null);
                }
            }
        }
        serde_json::to_vec(&record)
            .map_err(|_| Error::Invalid("could not encode the Directory Services record"))
    }

    fn state_format(&self, installed: Option<(&str, (u32, u32))>) -> Option<u32> {
        let executable;
        let (program, owner) = match installed {
            Some((program, owner)) => (program, Some(owner)),
            None => {
                executable = std::env::current_exe().ok()?;
                (executable.to_str()?, None)
            }
        };
        probe_state_format(program, owner, Duration::from_secs(8))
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
) -> Option<u32> {
    let output = run_command(program, &["--state-format-version"], owner, timeout, None).ok()?;
    output.success().then_some(())?;
    let line = std::str::from_utf8(&output.stdout)
        .ok()?
        .strip_suffix('\n')?;
    if line.is_empty() || line.len() > 10 || !line.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    line.parse().ok().filter(|value| *value > 0)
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

#[cfg(target_os = "linux")]
fn check_linux_mounts(path: &Path) -> Result<()> {
    reject_mounted_scope(path, &fs::read_to_string("/proc/self/mountinfo")?)
}

#[cfg(any(target_os = "linux", test))]
fn reject_mounted_scope(path: &Path, mounts: &str) -> Result<()> {
    // Managed Linux roots contain no whitespace, so their prefixes appear
    // unescaped even when a nested mount name contains an escaped character.
    let path = path
        .to_str()
        .ok_or(Error::Invalid("invalid managed path"))?;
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

    fn fixture() -> (tempfile::TempDir, NativeHost) {
        let temp = tempfile::tempdir().unwrap();
        let host = NativeHost::for_test(temp.path().canonicalize().unwrap());
        (temp, host)
    }

    #[test]
    fn native_atomic_writes_check_ancestors_and_do_not_reuse_scratch() {
        let (_temp, host) = fixture();
        host.create_directory("/managed").unwrap();
        host.atomic_write("/managed/file", b"first", 0o644).unwrap();
        assert_eq!(host.read("/managed/file", 16).unwrap(), b"first");
        assert_eq!(host.entry("/managed/file").unwrap().unwrap().mode, 0o644);
        let scratch = scratch_path("/managed");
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
    fn native_setup_file_rejects_hardlinks_and_symlinks() {
        let (_temp, host) = fixture();
        let layout = Platform::Linux.layout();
        fs::create_dir_all(host.path(layout.state)).unwrap();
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
    fn native_purge_checks_devices_and_preserves_symlink_targets() {
        let (_temp, host) = fixture();
        host.create_directory("/managed").unwrap();
        host.atomic_write("/outside", b"preserve", 0o600).unwrap();
        host.create_link("/managed/link", host.path("/outside").to_str().unwrap())
            .unwrap();
        let directory = host.path("/managed");
        let device = fs::symlink_metadata(&directory).unwrap().dev();
        assert!(matches!(
            check_purge_filesystem(&directory, device.wrapping_add(1)),
            Err(Error::Foreign(_))
        ));
        let mount = "7 6 8:2 / /managed/volume rw - ext4 /dev/example rw\n";
        assert!(matches!(
            reject_mounted_scope(Path::new("/managed"), mount),
            Err(Error::Foreign(_))
        ));
        assert!(reject_mounted_scope(Path::new("/other"), mount).is_ok());
        host.remove_directory("/managed", true).unwrap();
        assert_eq!(host.read("/outside", 16).unwrap(), b"preserve");
    }

    #[test]
    fn native_spawn_enforces_command_timeout() {
        let result = run_command("/bin/sleep", &["5"], None, Duration::from_millis(30), None);
        assert!(matches!(result, Err(Error::Command(_))));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn captured_format_directory_services_plist_preserves_values() {
        let (_temp, host) = fixture();
        let mut attributes = crate::account::MAC_ATTRIBUTES.to_vec();
        attributes.push("recordtype");
        let bytes = host
            .plist_json(
                include_bytes!("../../fixtures/dscl-user.plist"),
                &attributes,
            )
            .unwrap();
        let parsed: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            parsed["dsAttrTypeStandard:RealName"][0],
            "Canaveral Core 1e1394fc-1558-478a-939c-457a9c5e0cb9"
        );
        assert_eq!(
            parsed["dsAttrTypeStandard:GeneratedUID"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            parsed["dsAttrTypeNative:recordtype"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
        assert!(parsed
            .get("dsAttrTypeStandard:AuthenticationAuthority")
            .is_none());
    }
}

#[cfg(test)]
mod probe_tests {
    use super::*;
    use std::{net::TcpListener, sync::mpsc, thread};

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
        let (address, server) = loopback(|mut stream| {
            stream.set_nodelay(true).unwrap();
            for byte in b"HTTP/1.1 401 Unauthorized\r\n" {
                if stream.write_all(&[*byte]).is_err() {
                    break;
                }
                thread::sleep(Duration::from_millis(20));
            }
        });
        let start = Instant::now();
        let ready = probe_api(address, start + Duration::from_millis(120));
        let elapsed = start.elapsed();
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
    fn fake_binary_reports_only_a_positive_state_format_number() {
        let temp = tempfile::tempdir().unwrap();
        let executable = temp.path().join("candidate");
        for (response, expected) in [
            ("42\\n", Some(42)),
            ("0\\n", None),
            ("42\\nextra\\n", None),
            ("42", None),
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
