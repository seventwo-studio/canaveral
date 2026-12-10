#![allow(unsafe_code)]

use super::{invalid, wire::MTU, OverlayPrefix};
use crate::Tick;
use std::ffi::{CStr, CString};
use std::fs::File;
use std::io::{self, Read, Write};
use std::mem::{offset_of, size_of};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::ptr;
use std::sync::atomic::{AtomicI32, Ordering};
use uuid::Uuid;

// Darwin sys/sockio.h and net/route.h.
const fn write_ioctl<T>(number: u8) -> libc::c_ulong {
    0x8000_0000
        | ((size_of::<T>() as libc::c_ulong) << 16)
        | (b'i' as libc::c_ulong) << 8
        | number as libc::c_ulong
}
const SIOCGIFFLAGS: libc::c_ulong = 0xc020_6911;
const SIOCGIFMTU: libc::c_ulong = 0xc020_6933;
const RTM_ADD: u8 = 1;
const RTM_DELETE: u8 = 2;
const RTM_GET: u8 = 4;
const RTF_UP: i32 = 1;
const RTF_GATEWAY: i32 = 2;
const RTF_HOST: i32 = 4;
const RTF_REJECT: i32 = 8;
const RTF_DYNAMIC: i32 = 0x10;
const RTF_LLINFO: i32 = 0x400;
const RTF_STATIC: i32 = 0x800;
const RTF_BLACKHOLE: i32 = 0x1000;
const RTF_WASCLONED: i32 = 0x2_0000;
const RTF_IFSCOPE: i32 = 0x100_0000;
const RTA_DST: i32 = 1;
const RTA_GATEWAY: i32 = 2;
#[cfg(test)]
const RTA_NETMASK: i32 = 4;
const RTA_IFP: i32 = 16;
const RTA_IFA: i32 = 32;

// Darwin broadcasts ordinary routing replies. PID and sequence must identify
// one request across all routing sockets in the process.
static ROUTE_SEQUENCE: AtomicI32 = AtomicI32::new(0);

#[repr(C)]
struct Timebase {
    numer: u32,
    denom: u32,
}

unsafe extern "C" {
    fn mach_continuous_time() -> u64;
    fn mach_timebase_info(info: *mut Timebase) -> i32;
}

pub(super) fn clock_parameters() -> io::Result<(Uuid, u32, u32)> {
    let mut timebase = Timebase { numer: 0, denom: 0 };
    // SAFETY: Mach writes to the initialized timebase struct.
    if unsafe { mach_timebase_info(&mut timebase) } != 0
        || timebase.numer == 0
        || timebase.denom == 0
    {
        return Err(io::Error::other("read mach continuous clock timebase"));
    }
    let mut bytes = [0u8; 64];
    let mut len = bytes.len();
    // SAFETY: This reads the boot UUID into the bounded writable buffer.
    result(unsafe {
        libc::sysctlbyname(
            c"kern.bootsessionuuid".as_ptr(),
            bytes.as_mut_ptr().cast(),
            &mut len,
            ptr::null_mut(),
            0,
        )
    })?;
    let uuid = CStr::from_bytes_until_nul(&bytes[..len.min(bytes.len())])
        .ok()
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<Uuid>().ok())
        .filter(|value| !value.is_nil())
        .ok_or_else(|| invalid("invalid macOS boot session UUID"))?;
    Ok((uuid, timebase.numer, timebase.denom))
}

pub(super) fn continuous(numer: u32, denom: u32) -> Tick {
    // SAFETY: This clock has no pointers or mutable state.
    let now = u128::from(unsafe { mach_continuous_time() });
    u64::try_from(now * u128::from(numer) / u128::from(denom)).map_or(Tick::MAX, Tick::from_nanos)
}

fn result(value: libc::c_int) -> io::Result<libc::c_int> {
    if value < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(value)
    }
}

fn socket(domain: libc::c_int, kind: libc::c_int, protocol: libc::c_int) -> io::Result<OwnedFd> {
    // SAFETY: The newly allocated descriptor is owned here, even on a later error.
    let fd = unsafe { OwnedFd::from_raw_fd(result(libc::socket(domain, kind, protocol))?) };
    result(unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) })?;
    Ok(fd)
}

fn ioctl<T>(fd: &impl AsRawFd, cmd: libc::c_ulong, object: &mut T) -> io::Result<()> {
    // SAFETY: Each private caller pairs the Darwin request with its ABI struct.
    result(unsafe { libc::ioctl(fd.as_raw_fd(), cmd, ptr::from_mut(object)) }).map(|_| ())
}

fn sockopt<T>(fd: &impl AsRawFd, level: i32, name: i32, value: &T) -> io::Result<()> {
    // SAFETY: The option receives the bytes of its ABI value during this call.
    result(unsafe {
        libc::setsockopt(
            fd.as_raw_fd(),
            level,
            name,
            ptr::from_ref(value).cast(),
            size_of::<T>() as _,
        )
    })
    .map(|_| ())
}

fn name_field<const N: usize>(name: &CStr) -> io::Result<[libc::c_char; N]> {
    let bytes = name.to_bytes_with_nul();
    if bytes.len() > N {
        return Err(invalid("macOS interface or control name is too long"));
    }
    let mut field = [0; N];
    for (out, byte) in field.iter_mut().zip(bytes) {
        *out = *byte as libc::c_char;
    }
    Ok(field)
}

pub(super) fn interface_index(name: &CStr) -> io::Result<u16> {
    // SAFETY: CStr is nul-terminated.
    let index = unsafe { libc::if_nametoindex(name.as_ptr()) };
    if index == 0 {
        return Err(io::Error::last_os_error());
    }
    u16::try_from(index).map_err(|_| invalid("macOS interface index is out of range"))
}

pub(super) fn network_step<T>(
    operation: &str,
    interface: &str,
    destination: impl std::fmt::Display,
    run: impl FnOnce() -> io::Result<T>,
) -> io::Result<T> {
    let result = run();
    #[cfg(all(test, feature = "macos-wire-tests"))]
    if std::env::var_os("MESH_MACOS_HOSTED").is_some() {
        match &result {
            Ok(_) => eprintln!("STEP {operation} interface={interface} destination={destination} errno=0"),
            Err(error) => eprintln!("STEP {operation} interface={interface} destination={destination} errno={:?} error={error}", error.raw_os_error()),
        }
    }
    result.map_err(|error| {
        let errno = error
            .raw_os_error()
            .map_or_else(|| "-".to_owned(), |value| value.to_string());
        let detail = format!(
            "{operation} interface={interface} destination={destination} errno={errno}: {error}"
        );
        io::Error::new(error.kind(), detail)
    })
}

/// The runtime directory, opened once. Owner, type and mode are checked on
/// the open descriptor, and every file in it is opened relative to that
/// descriptor, so a path swapped after the check cannot redirect the lock.
pub(super) struct RuntimeDirectory {
    directory: OwnedFd,
}

impl RuntimeDirectory {
    /// Trust the directory only if it is a real directory owned by `owner`
    /// (the service's effective user in production) with mode 0700.
    pub fn open(path: &std::path::Path, owner: libc::uid_t) -> io::Result<Self> {
        use std::os::unix::ffi::OsStrExt;
        let name = CString::new(path.as_os_str().as_bytes())
            .map_err(|_| invalid("runtime directory path contains a NUL byte"))?;
        // SAFETY: open reads a NUL-terminated path and returns a new descriptor.
        let fd = result(unsafe {
            libc::open(
                name.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        })?;
        // SAFETY: fd is new and owned only here.
        let directory = unsafe { OwnedFd::from_raw_fd(fd) };
        // SAFETY: fstat writes one stat struct for an open descriptor.
        let mut status = unsafe { std::mem::zeroed::<libc::stat>() };
        result(unsafe { libc::fstat(directory.as_raw_fd(), &mut status) })?;
        if status.st_mode & libc::S_IFMT != libc::S_IFDIR
            || status.st_uid != owner
            || status.st_mode & 0o777 != 0o700
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "mesh runtime directory {} must be owned by the service with mode 0700",
                    path.display()
                ),
            ));
        }
        Ok(Self { directory })
    }

    /// As [`Self::open`], creating the directory with mode 0700 first if it
    /// does not exist.
    pub fn create(path: &std::path::Path, owner: libc::uid_t) -> io::Result<Self> {
        use std::os::unix::fs::DirBuilderExt;
        match std::fs::DirBuilder::new().mode(0o700).create(path) {
            Err(error) if error.kind() != io::ErrorKind::AlreadyExists => return Err(error),
            _ => {}
        }
        Self::open(path, owner)
    }

    /// The contents of `name`, at most 4 KiB, or `None` if it does not exist.
    pub fn read(&self, name: &str) -> io::Result<Option<Vec<u8>>> {
        let file = match self.open_at(&Self::name(name)?, libc::O_RDONLY) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            other => other?,
        };
        let mut contents = Vec::new();
        file.take(4097).read_to_end(&mut contents)?;
        if contents.len() > 4096 {
            return Err(invalid("runtime record is too large"));
        }
        Ok(Some(contents))
    }

    fn name(name: &str) -> io::Result<CString> {
        if name.is_empty() || name.contains('/') || name.starts_with('.') {
            return Err(invalid("runtime file name must be one plain component"));
        }
        CString::new(name).map_err(|_| invalid("runtime file name contains a NUL byte"))
    }

    fn open_at(&self, name: &CStr, flags: libc::c_int) -> io::Result<File> {
        // SAFETY: openat reads a NUL-terminated name relative to an open directory.
        let fd = result(unsafe {
            libc::openat(
                self.directory.as_raw_fd(),
                name.as_ptr(),
                flags | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                0o600 as libc::c_uint,
            )
        })?;
        // SAFETY: fd is new and owned only here.
        Ok(File::from(unsafe { OwnedFd::from_raw_fd(fd) }))
    }

    /// Open or create a file for the owner lock.
    pub fn lock_file(&self, name: &str) -> io::Result<File> {
        self.open_at(&Self::name(name)?, libc::O_RDWR | libc::O_CREAT)
    }

    /// Replace `name` atomically with `contents`, synced before the rename.
    pub fn publish(&self, name: &str, contents: &[u8]) -> io::Result<()> {
        let target = Self::name(name)?;
        let temporary = CString::new(format!(".{name}.{}", std::process::id()))
            .map_err(|_| invalid("runtime file name contains a NUL byte"))?;
        let mut file = self.open_at(&temporary, libc::O_WRONLY | libc::O_CREAT | libc::O_TRUNC)?;
        let written = file.write_all(contents).and_then(|()| file.sync_all());
        // SAFETY: renameat reads two NUL-terminated names relative to one open directory.
        let renamed = written.and_then(|()| {
            result(unsafe {
                libc::renameat(
                    self.directory.as_raw_fd(),
                    temporary.as_ptr(),
                    self.directory.as_raw_fd(),
                    target.as_ptr(),
                )
            })
            .map(|_| ())
        });
        if renamed.is_err() {
            // SAFETY: unlinkat reads a NUL-terminated name relative to an open directory.
            unsafe { libc::unlinkat(self.directory.as_raw_fd(), temporary.as_ptr(), 0) };
        }
        renamed
    }

    /// Remove `name` if it exists.
    pub fn remove(&self, name: &str) -> io::Result<()> {
        let name = Self::name(name)?;
        // SAFETY: unlinkat reads a NUL-terminated name relative to an open directory.
        match result(unsafe { libc::unlinkat(self.directory.as_raw_fd(), name.as_ptr(), 0) }) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            other => other.map(|_| ()),
        }
    }
}

/// The service's effective user.
pub(super) fn service_user() -> libc::uid_t {
    // SAFETY: geteuid has no arguments or side effects.
    unsafe { libc::geteuid() }
}

/// Wait until one descriptor is readable or the timeout passes. Errors and
/// hang-ups also wake the caller, which then reads and handles them.
pub(super) fn wait(descriptors: &[i32], timeout: std::time::Duration) -> io::Result<()> {
    let mut polled: Vec<_> = descriptors
        .iter()
        .map(|&fd| libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        })
        .collect();
    let millis = libc::c_int::try_from(timeout.as_millis()).unwrap_or(libc::c_int::MAX);
    // SAFETY: poll reads and writes only the initialized pollfd array.
    match result(unsafe { libc::poll(polled.as_mut_ptr(), polled.len() as _, millis) }) {
        Err(error) if error.kind() == io::ErrorKind::Interrupted => Ok(()),
        other => other.map(|_| ()),
    }
}

/// Whether a descriptor has input queued now, without reading it.
#[cfg(all(test, feature = "macos-wire-tests"))]
pub(super) fn readable(descriptor: i32) -> io::Result<bool> {
    let mut polled = libc::pollfd {
        fd: descriptor,
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: poll reads and writes only this one pollfd.
    result(unsafe { libc::poll(&mut polled, 1, 0) })?;
    Ok(polled.revents & libc::POLLIN != 0)
}

/// A nonblocking close-on-exec pipe: the read end, then the write end.
pub(super) fn pipe() -> io::Result<(OwnedFd, OwnedFd)> {
    let mut ends = [0; 2];
    // SAFETY: pipe writes two new descriptors into the array.
    result(unsafe { libc::pipe(ends.as_mut_ptr()) })?;
    // SAFETY: Both descriptors are new and owned only here.
    let ends = unsafe { (OwnedFd::from_raw_fd(ends[0]), OwnedFd::from_raw_fd(ends[1])) };
    for end in [&ends.0, &ends.1] {
        // SAFETY: fcntl changes only the flags of an owned descriptor.
        result(unsafe { libc::fcntl(end.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) })?;
        result(unsafe { libc::fcntl(end.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) })?;
    }
    Ok(ends)
}

/// A child process started with `POSIX_SPAWN_CLOEXEC_DEFAULT`: it inherits
/// its three standard streams and no other descriptor of this process, not
/// even one another thread opened a moment before and has not yet marked
/// close-on-exec (Darwin has no `SOCK_CLOEXEC`). Killed and reaped on drop.
pub(super) struct Spawned {
    pid: libc::pid_t,
    reaped: bool,
    pub stdin: Option<File>,
    pub stdout: Option<File>,
    pub stderr: Option<File>,
}

/// A blocking pipe whose ends are close-on-exec here; the child gets its own
/// copy of one end through a `dup2` file action.
fn spawn_pipe() -> io::Result<(OwnedFd, OwnedFd)> {
    let mut ends = [0; 2];
    // SAFETY: pipe writes two new descriptors into the array.
    result(unsafe { libc::pipe(ends.as_mut_ptr()) })?;
    // SAFETY: Both descriptors are new and owned only here.
    let ends = unsafe { (OwnedFd::from_raw_fd(ends[0]), OwnedFd::from_raw_fd(ends[1])) };
    for end in [&ends.0, &ends.1] {
        // SAFETY: fcntl changes only the flags of an owned descriptor.
        result(unsafe { libc::fcntl(end.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) })?;
    }
    Ok(ends)
}

fn spawn_check(code: libc::c_int) -> io::Result<()> {
    if code == 0 {
        Ok(())
    } else {
        Err(io::Error::from_raw_os_error(code))
    }
}

/// Start `program` (an absolute path) with exactly `arguments` and
/// `environment`, no shell and no path search, in `/`, with default signal
/// dispositions for SIGPIPE and an empty signal mask. Standard input is a
/// pipe when `input` is set, else `/dev/null`.
pub(super) fn spawn(
    program: &CStr,
    arguments: &[CString],
    environment: &[CString],
    input: bool,
) -> io::Result<Spawned> {
    spawn_with(program, arguments, environment, input, &[], false)
}

/// As [`spawn`], with standard input always a pipe, standard output and
/// error on `/dev/null`, `held[i]` passed on as descriptor `3 + i`, and the
/// child in a process group of its own, so a signal to this process's group
/// does not reach it. Nothing else of this process is inherited.
pub(super) fn spawn_holding(
    program: &CStr,
    arguments: &[CString],
    environment: &[CString],
    held: &[std::os::fd::RawFd],
) -> io::Result<Spawned> {
    spawn_retaining(program, arguments, environment, true, held, true)
}

/// Start a child with explicit retained descriptors and optionally capture
/// its output. The retained descriptors survive a crash of the caller.
pub(super) fn spawn_retaining(
    program: &CStr,
    arguments: &[CString],
    environment: &[CString],
    input: bool,
    held: &[RawFd],
    quiet: bool,
) -> io::Result<Spawned> {
    // Close-on-exec copies above every target, dropped once the child has
    // its own.
    let copies = held
        .iter()
        .map(|&fd| {
            // SAFETY: F_DUPFD_CLOEXEC returns a new descriptor or fails.
            let copy = result(unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, HELD_FLOOR) })?;
            // SAFETY: copy is new and owned only here.
            Ok(unsafe { OwnedFd::from_raw_fd(copy) })
        })
        .collect::<io::Result<Vec<_>>>()?;
    let raw: Vec<_> = copies.iter().map(AsRawFd::as_raw_fd).collect();
    spawn_with(program, arguments, environment, input, &raw, quiet)
}

/// Descriptors a holder is given are first copied to at least this number,
/// above every descriptor number the child receives.
const HELD_FLOOR: libc::c_int = 16;

fn spawn_with(
    program: &CStr,
    arguments: &[CString],
    environment: &[CString],
    input: bool,
    held: &[RawFd],
    quiet: bool,
) -> io::Result<Spawned> {
    let holding = !held.is_empty();
    let stdin = if input { Some(spawn_pipe()?) } else { None };
    let (stdout, stdout_child) = spawn_pipe()?;
    let (stderr, stderr_child) = spawn_pipe()?;
    let mut argv: Vec<*mut libc::c_char> = std::iter::once(program)
        .chain(arguments.iter().map(CString::as_c_str))
        .map(|argument| argument.as_ptr().cast_mut())
        .collect();
    argv.push(ptr::null_mut());
    let mut envp: Vec<*mut libc::c_char> = environment
        .iter()
        .map(|variable| variable.as_ptr().cast_mut())
        .collect();
    envp.push(ptr::null_mut());
    let mut actions: libc::posix_spawn_file_actions_t = ptr::null_mut();
    let mut attributes: libc::posix_spawnattr_t = ptr::null_mut();
    let mut pid = 0;
    // SAFETY: Both objects are initialised before use and destroyed after;
    // every pointer handed to posix_spawn outlives the call, and argv and
    // envp are null-terminated arrays of NUL-terminated strings.
    let spawned = unsafe {
        spawn_check(libc::posix_spawn_file_actions_init(&mut actions))?;
        if let Err(error) = spawn_check(libc::posix_spawnattr_init(&mut attributes)) {
            libc::posix_spawn_file_actions_destroy(&mut actions);
            return Err(error);
        }
        let mut empty = std::mem::zeroed::<libc::sigset_t>();
        libc::sigemptyset(&mut empty);
        let mut defaults = std::mem::zeroed::<libc::sigset_t>();
        libc::sigemptyset(&mut defaults);
        libc::sigaddset(&mut defaults, libc::SIGPIPE);
        let mut flags = libc::POSIX_SPAWN_CLOEXEC_DEFAULT
            | libc::POSIX_SPAWN_SETSIGMASK
            | libc::POSIX_SPAWN_SETSIGDEF;
        if holding {
            flags |= libc::POSIX_SPAWN_SETPGROUP;
        }
        // The sentinel outlives this process and does not report output.
        let output = |fd, child: &OwnedFd, actions: &mut libc::posix_spawn_file_actions_t| {
            if quiet {
                libc::posix_spawn_file_actions_addopen(
                    actions,
                    fd,
                    c"/dev/null".as_ptr(),
                    libc::O_WRONLY,
                    0,
                )
            } else {
                libc::posix_spawn_file_actions_adddup2(actions, child.as_raw_fd(), fd)
            }
        };
        let steps = [
            match &stdin {
                Some((read, _)) => {
                    libc::posix_spawn_file_actions_adddup2(&mut actions, read.as_raw_fd(), 0)
                }
                None => libc::posix_spawn_file_actions_addopen(
                    &mut actions,
                    0,
                    c"/dev/null".as_ptr(),
                    libc::O_RDONLY,
                    0,
                ),
            },
            output(1, &stdout_child, &mut actions),
            output(2, &stderr_child, &mut actions),
            libc::posix_spawn_file_actions_addchdir_np(&mut actions, c"/".as_ptr()),
            libc::posix_spawnattr_setsigmask(&mut attributes, &empty),
            libc::posix_spawnattr_setsigdefault(&mut attributes, &defaults),
            libc::posix_spawnattr_setpgroup(&mut attributes, 0),
            libc::posix_spawnattr_setflags(&mut attributes, flags as libc::c_short),
        ];
        // After the standard streams, so a pipe end numbered 3 or 4 has
        // already been copied. Every source is at least `HELD_FLOOR`, so no
        // copy overwrites a source still to be copied.
        let held_steps = held
            .iter()
            .zip(3..)
            .map(|(&fd, target)| libc::posix_spawn_file_actions_adddup2(&mut actions, fd, target));
        let spawned = steps
            .into_iter()
            .try_for_each(spawn_check)
            .and_then(|()| held_steps.into_iter().try_for_each(spawn_check))
            .and_then(|()| {
                spawn_check(libc::posix_spawn(
                    &mut pid,
                    program.as_ptr(),
                    &actions,
                    &attributes,
                    argv.as_ptr(),
                    envp.as_ptr(),
                ))
            });
        libc::posix_spawn_file_actions_destroy(&mut actions);
        libc::posix_spawnattr_destroy(&mut attributes);
        spawned
    };
    spawned?;
    // The child holds its own copies; ours close here so end-of-file
    // arrives when the child exits.
    drop((stdout_child, stderr_child));
    Ok(Spawned {
        pid,
        reaped: false,
        stdin: stdin.map(|(_, write)| write.into()),
        stdout: Some(stdout.into()),
        stderr: Some(stderr.into()),
    })
}

impl Spawned {
    /// `Some(true)` once the child has exited with status 0, `Some(false)`
    /// once it ended any other way, `None` while it runs.
    pub fn try_wait(&mut self) -> io::Result<Option<bool>> {
        if self.reaped {
            return Err(invalid("the child was already reaped"));
        }
        let mut status = 0;
        // SAFETY: waitpid writes the status of our own unreaped child.
        let waited = result(unsafe { libc::waitpid(self.pid, &mut status, libc::WNOHANG) })
            .inspect_err(|error| {
                // Someone else reaped it: the pid may already be another
                // process's, so it is never signalled again.
                if error.raw_os_error() == Some(libc::ECHILD) {
                    self.reaped = true;
                }
            })?;
        if waited == 0 {
            return Ok(None);
        }
        self.reaped = true;
        Ok(Some(
            libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0,
        ))
    }

    #[cfg(test)]
    pub fn id(&self) -> libc::pid_t {
        self.pid
    }

    /// Kill the child and reap it. Until it is reaped its pid cannot be
    /// reused, so the signal reaches only this child.
    pub fn kill(&mut self) {
        if self.reaped {
            return;
        }
        // SAFETY: The pid is our own unreaped child's.
        unsafe { libc::kill(self.pid, libc::SIGKILL) };
        let mut status = 0;
        // SAFETY: As above; this blocks only until the killed child exits.
        while unsafe { libc::waitpid(self.pid, &mut status, 0) } < 0
            && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted
        {}
        self.reaped = true;
    }
}

impl Spawned {
    /// Close the child's input and let it run on: a thread reaps it when it
    /// exits, and nothing kills it.
    pub fn detach(mut self) {
        if self.reaped {
            return;
        }
        drop(self.stdin.take());
        drop(self.stdout.take());
        drop(self.stderr.take());
        let pid = self.pid;
        self.reaped = true;
        let reap = move || {
            let mut status = 0;
            // SAFETY: The pid is our own unreaped child's; nothing else waits on it.
            while unsafe { libc::waitpid(pid, &mut status, 0) } < 0
                && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted
            {}
        };
        if std::thread::Builder::new()
            .name("canaveral-mesh-reap".into())
            .spawn(reap)
            .is_err()
        {
            // Without a thread the child stays a zombie until this process
            // exits; it still runs to completion.
        }
    }
}

impl Drop for Spawned {
    fn drop(&mut self) {
        self.kill();
    }
}

pub(super) fn bind_udp(address: SocketAddr, index: u16) -> io::Result<UdpSocket> {
    let interface = format!("ifindex {index}");
    let socket = network_step("UDP bind", &interface, address, || UdpSocket::bind(address))?;
    let (level, option) = if address.is_ipv4() {
        (libc::IPPROTO_IP, libc::IP_BOUND_IF)
    } else {
        (libc::IPPROTO_IPV6, libc::IPV6_BOUND_IF)
    };
    network_step("UDP bind to interface", &interface, address, || {
        sockopt(&socket, level, option, &u32::from(index))
    })?;
    socket.set_nonblocking(true)?;
    Ok(socket)
}

pub(super) struct Tunnel {
    file: File,
    name: CString,
    index: u16,
    local: Vec<IpAddr>,
}

impl Tunnel {
    pub fn open() -> io::Result<Self> {
        // A zero unit lets the kernel allocate a new device. Never reopen by name.
        Self::allocate(0)
    }

    /// Fixture only: take the utun with this name again, to show that what
    /// a previous owner left in the packet filter does not apply to it.
    #[cfg(all(test, feature = "macos-wire-tests"))]
    pub fn reopen_for_fixture(name: &CStr) -> io::Result<Self> {
        let unit = name
            .to_str()
            .ok()
            .and_then(|name| name.strip_prefix("utun"))
            .and_then(|number| number.parse::<u32>().ok())
            .ok_or_else(|| invalid("not a utun name"))?;
        Self::allocate(unit + 1)
    }

    fn allocate(unit: u32) -> io::Result<Self> {
        let fd = socket(libc::PF_SYSTEM, libc::SOCK_DGRAM, libc::SYSPROTO_CONTROL)?;
        // SAFETY: Zero initializes these C request structs, including reserved fields.
        let mut ctl = unsafe { std::mem::zeroed::<libc::ctl_info>() };
        ctl.ctl_name = name_field(c"com.apple.net.utun_control")?;
        ioctl(&fd, libc::CTLIOCGINFO, &mut ctl)?;
        let mut address = unsafe { std::mem::zeroed::<libc::sockaddr_ctl>() };
        address.sc_len = size_of::<libc::sockaddr_ctl>() as u8;
        address.sc_family = libc::AF_SYSTEM as u8;
        address.ss_sysaddr = libc::AF_SYS_CONTROL as u16;
        address.sc_id = ctl.ctl_id;
        address.sc_unit = unit;
        result(unsafe {
            libc::connect(
                fd.as_raw_fd(),
                ptr::from_ref(&address).cast(),
                u32::from(address.sc_len),
            )
        })?;
        let mut name = [0u8; libc::IFNAMSIZ];
        let mut len = name.len() as libc::socklen_t;
        result(unsafe {
            libc::getsockopt(
                fd.as_raw_fd(),
                libc::SYSPROTO_CONTROL,
                libc::UTUN_OPT_IFNAME,
                name.as_mut_ptr().cast(),
                &mut len,
            )
        })?;
        let name = CStr::from_bytes_until_nul(&name[..(len as usize).min(name.len())])
            .ok()
            .filter(|name| {
                name.to_bytes().strip_prefix(b"utun").is_some_and(|number| {
                    !number.is_empty() && number.iter().all(u8::is_ascii_digit)
                })
            })
            .ok_or_else(|| invalid("kernel returned an invalid utun name"))?
            .to_owned();
        let index = interface_index(&name)?;
        result(unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) })?;
        let tunnel = Self {
            file: fd.into(),
            name,
            index,
            local: Vec::new(),
        };
        let control = socket(libc::AF_INET, libc::SOCK_DGRAM, 0)?;
        let mut request = tunnel.ifreq()?;
        request.ifr_ifru.ifru_mtu = MTU as libc::c_int;
        // SIOCSIFMTU on a fresh utun; read-back checks it at every grant.
        ioctl(&control, write_ioctl::<libc::ifreq>(52), &mut request)?;
        Ok(tunnel)
    }

    fn ifreq(&self) -> io::Result<libc::ifreq> {
        if interface_index(&self.name)? != self.index {
            return Err(invalid("owned utun interface changed"));
        }
        let mut request = unsafe { std::mem::zeroed::<libc::ifreq>() };
        request.ifr_name = name_field(&self.name)?;
        Ok(request)
    }

    pub fn add_address(&mut self, address: IpAddr) -> io::Result<()> {
        network_step("SIOCAIFADDR", &self.name.to_string_lossy(), address, || {
            self.assign_address(address)
        })?;
        self.local.push(address);
        Ok(())
    }

    fn assign_address(&self, address: IpAddr) -> io::Result<()> {
        self.ifreq()?;
        match address {
            IpAddr::V4(address) => {
                let control = socket(libc::AF_INET, libc::SOCK_DGRAM, 0)?;
                let mut request = unsafe { std::mem::zeroed::<libc::ifaliasreq>() };
                request.ifra_name = name_field(&self.name)?;
                for (field, ip) in [
                    (&mut request.ifra_addr, address),
                    (&mut request.ifra_broadaddr, address),
                    (&mut request.ifra_mask, Ipv4Addr::BROADCAST),
                ] {
                    // SAFETY: Darwin sockaddr and sockaddr_in are both 16 bytes.
                    *field =
                        unsafe { std::mem::transmute::<libc::sockaddr_in, libc::sockaddr>(v4(ip)) };
                }
                ioctl(&control, write_ioctl::<libc::ifaliasreq>(26), &mut request)
            }
            IpAddr::V6(address) => {
                let control = socket(libc::AF_INET6, libc::SOCK_DGRAM, 0)?;
                let mut request = unsafe { std::mem::zeroed::<In6AliasReq>() };
                request.name = name_field(&self.name)?;
                request.address = v6(address);
                request.destination = v6(address);
                request.mask = v6(Ipv6Addr::from(u128::MAX));
                request.flags = 0x20; // IN6_IFF_NODAD for assigned point-to-point hosts.
                request.valid = u32::MAX;
                request.preferred = u32::MAX;
                ioctl(&control, write_ioctl::<In6AliasReq>(26), &mut request)
            }
        }
    }

    pub fn up(&self) -> io::Result<()> {
        network_step("SIOCSIFFLAGS up", &self.name.to_string_lossy(), "-", || {
            self.set_up()
        })
    }

    fn set_up(&self) -> io::Result<()> {
        let control = socket(libc::AF_INET, libc::SOCK_DGRAM, 0)?;
        let mut request = self.ifreq()?;
        ioctl(&control, SIOCGIFFLAGS, &mut request)?;
        // SAFETY: SIOCGIFFLAGS returns the flags field of the union.
        request.ifr_ifru.ifru_flags = unsafe { request.ifr_ifru.ifru_flags } | libc::IFF_UP as i16;
        ioctl(&control, write_ioctl::<libc::ifreq>(16), &mut request)
    }

    pub fn name(&self) -> &CStr {
        &self.name
    }

    pub fn index(&self) -> u16 {
        self.index
    }

    /// The utun control socket, for waiting on readable frames.
    pub fn descriptor(&self) -> std::os::fd::RawFd {
        self.file.as_raw_fd()
    }

    /// The MTU the kernel reports for the owned utun.
    pub fn mtu(&self) -> io::Result<usize> {
        let control = socket(libc::AF_INET, libc::SOCK_DGRAM, 0)?;
        let mut request = self.ifreq()?;
        ioctl(&control, SIOCGIFMTU, &mut request)?;
        // SAFETY: SIOCGIFMTU returns the MTU field of the union.
        usize::try_from(unsafe { request.ifr_ifru.ifru_mtu })
            .map_err(|_| io::Error::other("negative utun MTU"))
    }

    /// The interface flags the kernel reports for the owned utun.
    pub fn flags(&self) -> io::Result<i32> {
        let control = socket(libc::AF_INET, libc::SOCK_DGRAM, 0)?;
        let mut request = self.ifreq()?;
        ioctl(&control, SIOCGIFFLAGS, &mut request)?;
        // SAFETY: SIOCGIFFLAGS returns the flags field of the union.
        Ok(i32::from(unsafe { request.ifr_ifru.ifru_flags }) & 0xffff)
    }

    pub fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        self.file.read(bytes)
    }

    /// A stand-in utun for unprivileged tests: any nonblocking datagram
    /// file, named after an existing interface.
    #[cfg(test)]
    pub fn for_test(file: File, name: &CStr) -> io::Result<Self> {
        Ok(Self {
            file,
            name: name.to_owned(),
            index: interface_index(name)?,
            local: Vec::new(),
        })
    }

    pub fn write(&mut self, packet: &[u8]) -> io::Result<usize> {
        let version = packet.first().map(|byte| byte >> 4);
        let family = match version {
            Some(4) => libc::AF_INET,
            Some(6) => libc::AF_INET6,
            _ => return Err(invalid("invalid IP packet passed to utun")),
        };
        let mut frame = [0u8; MTU + 4];
        frame[..4].copy_from_slice(&family.to_be_bytes());
        frame[4..4 + packet.len()].copy_from_slice(packet);
        self.file.write(&frame[..4 + packet.len()])
    }
}

#[repr(C)]
struct In6AliasReq {
    name: [libc::c_char; libc::IFNAMSIZ],
    address: libc::sockaddr_in6,
    destination: libc::sockaddr_in6,
    mask: libc::sockaddr_in6,
    flags: i32,
    expire: libc::time_t,
    preferred_until: libc::time_t,
    valid: u32,
    preferred: u32,
}

fn v4(address: Ipv4Addr) -> libc::sockaddr_in {
    libc::sockaddr_in {
        sin_len: size_of::<libc::sockaddr_in>() as u8,
        sin_family: libc::AF_INET as u8,
        sin_port: 0,
        sin_addr: libc::in_addr {
            s_addr: u32::from_ne_bytes(address.octets()),
        },
        sin_zero: [0; 8],
    }
}

fn v6(address: Ipv6Addr) -> libc::sockaddr_in6 {
    libc::sockaddr_in6 {
        sin6_len: size_of::<libc::sockaddr_in6>() as u8,
        sin6_family: libc::AF_INET6 as u8,
        sin6_port: 0,
        sin6_flowinfo: 0,
        sin6_addr: libc::in6_addr {
            s6_addr: address.octets(),
        },
        sin6_scope_id: 0,
    }
}

fn sockaddr(address: IpAddr) -> Vec<u8> {
    match address {
        IpAddr::V4(address) => {
            let mut out = vec![0; size_of::<libc::sockaddr_in>()];
            out[0] = out.len() as u8;
            out[1] = libc::AF_INET as u8;
            out[4..8].copy_from_slice(&address.octets());
            out
        }
        IpAddr::V6(address) => {
            let mut out = vec![0; size_of::<libc::sockaddr_in6>()];
            out[0] = out.len() as u8;
            out[1] = libc::AF_INET6 as u8;
            out[8..24].copy_from_slice(&address.octets());
            out
        }
    }
}

fn link_address(tunnel: &Tunnel) -> Vec<u8> {
    let name = tunnel.name.to_bytes();
    let mut address = vec![0; (8 + name.len()).max(size_of::<libc::sockaddr_dl>())];
    address[0] = address.len() as u8;
    address[1] = libc::AF_LINK as u8;
    address[2..4].copy_from_slice(&tunnel.index.to_ne_bytes());
    address[5] = name.len() as u8;
    address[8..8 + name.len()].copy_from_slice(name);
    address
}

const HEADER: usize = size_of::<libc::rt_msghdr>();
const VERSION: usize = offset_of!(libc::rt_msghdr, rtm_version);
const TYPE: usize = offset_of!(libc::rt_msghdr, rtm_type);
const INDEX: usize = offset_of!(libc::rt_msghdr, rtm_index);
const FLAGS: usize = offset_of!(libc::rt_msghdr, rtm_flags);
const ADDRS: usize = offset_of!(libc::rt_msghdr, rtm_addrs);
const PID: usize = offset_of!(libc::rt_msghdr, rtm_pid);
const SEQ: usize = offset_of!(libc::rt_msghdr, rtm_seq);
const ERRNO: usize = offset_of!(libc::rt_msghdr, rtm_errno);
const EXPIRE: usize =
    offset_of!(libc::rt_msghdr, rtm_rmx) + offset_of!(libc::rt_metrics, rmx_expire);

fn i32_at(bytes: &[u8], offset: usize) -> i32 {
    i32::from_ne_bytes(bytes[offset..offset + 4].try_into().unwrap())
}

fn aligned(length: usize) -> usize {
    // Darwin rounds routing sockaddrs to 32-bit boundaries, even on LP64.
    length.max(1).next_multiple_of(4)
}

#[derive(Debug)]
struct Route {
    flags: i32,
    index: u16,
    destination: IpAddr,
    mask: Option<u8>,
    expires: i32,
}

impl Route {
    fn reject_covers(&self, prefix: OverlayPrefix, loopback: u16) -> bool {
        self.flags & (RTF_REJECT | RTF_BLACKHOLE) != 0
            && self.flags & (RTF_UP | RTF_STATIC) == (RTF_UP | RTF_STATIC)
            && self.expires == 0
            && self.flags & (RTF_HOST | RTF_IFSCOPE) == 0
            && self.index == loopback
            && self.destination == prefix.network
            && self.mask == Some(prefix.length)
    }

    fn host_on(&self, address: IpAddr, tunnel: &Tunnel) -> bool {
        self.flags & RTF_HOST != 0
            && self.flags & (RTF_REJECT | RTF_BLACKHOLE | RTF_GATEWAY) == 0
            && self.index == tunnel.index
            && self.destination == address
    }
}

const RTAX_DST: usize = 0;
const RTAX_NETMASK: usize = 2;
const RTAX_IFA: usize = 5;
const RTAX_BRD: usize = 7;
const ADDRESS_SLOTS: usize = libc::RTAX_MAX as usize;

/// The sockaddrs that follow a routing message header, by RTAX slot.
/// Unknown address bits and trailing bytes are refused.
fn sockaddrs(mut addresses: &[u8], bits: i32) -> io::Result<[Option<&[u8]>; ADDRESS_SLOTS]> {
    if bits & !((1 << libc::RTAX_MAX) - 1) != 0 {
        return Err(invalid("unknown PF_ROUTE address bits"));
    }
    let mut fields = [None; ADDRESS_SLOTS];
    let mut last = 0;
    for (slot, field) in fields.iter_mut().enumerate() {
        if bits & (1 << slot) == 0 {
            continue;
        }
        let len = usize::from(
            *addresses
                .first()
                .ok_or_else(|| invalid("missing route sockaddr"))?,
        );
        *field = Some(
            addresses
                .get(..len)
                .ok_or_else(|| invalid("short route sockaddr"))?,
        );
        last = len;
        // XNU pads between addresses but may omit padding on the last one.
        if bits >> (slot + 1) != 0 {
            addresses = addresses
                .get(aligned(len)..)
                .ok_or_else(|| invalid("short route alignment"))?;
        }
    }
    // Only the last address's alignment padding may follow it.
    let rest = addresses.get(last..).unwrap_or_default();
    if rest.len() > aligned(last) - last || rest.iter().any(|&byte| byte != 0) {
        return Err(invalid("trailing bytes after PF_ROUTE addresses"));
    }
    Ok(fields)
}

/// The IPv4 or IPv6 address in a sockaddr, if it holds one.
fn sockaddr_ip(field: &[u8]) -> Option<IpAddr> {
    match field.get(1).copied().map(i32::from) {
        Some(libc::AF_INET) => field
            .get(4..8)
            .and_then(|bytes| <[u8; 4]>::try_from(bytes).ok())
            .map(IpAddr::from),
        Some(libc::AF_INET6) => field
            .get(8..24)
            .and_then(|bytes| <[u8; 16]>::try_from(bytes).ok())
            .map(IpAddr::from),
        _ => None,
    }
}

fn netmask(field: &[u8], ipv4: bool) -> io::Result<u8> {
    let (offset, width) = if ipv4 { (4, 4) } else { (8, 16) };
    let mut value = [0u8; 16];
    for (input, output) in field.iter().skip(offset).zip(&mut value[..width]) {
        *output = *input;
    }
    let value = u128::from_be_bytes(value);
    let length = value.leading_ones();
    if value.count_ones() != length {
        return Err(invalid("noncontiguous native route mask"));
    }
    Ok(length as u8)
}

fn parse_route(bytes: &[u8]) -> io::Result<Route> {
    let fields = sockaddrs(
        bytes
            .get(HEADER..)
            .ok_or_else(|| invalid("short PF_ROUTE message"))?,
        i32_at(bytes, ADDRS),
    )?;
    let destination = fields[RTAX_DST]
        .and_then(sockaddr_ip)
        .ok_or_else(|| invalid("missing IPv4 or IPv6 route destination"))?;
    Ok(Route {
        flags: i32_at(bytes, FLAGS),
        index: u16::from_ne_bytes(bytes[INDEX..INDEX + 2].try_into().unwrap()),
        destination,
        mask: fields[RTAX_NETMASK]
            .map(|field| netmask(field, destination.is_ipv4()))
            .transpose()?,
        expires: i32_at(bytes, EXPIRE),
    })
}

fn append_host_route_addresses(bytes: &mut Vec<u8>, link: &[u8], local: Option<IpAddr>) -> i32 {
    // XNU first resolves an ifaddr from the destination and gateway. It
    // applies RTA_IFP only after the scoped lookup has succeeded. An AF_LINK
    // gateway can resolve to the unscoped reject route instead of this utun.
    let local_address = local.map(sockaddr);
    let gateway = local_address.as_deref().unwrap_or(link);
    for address in [Some(gateway), Some(link), local_address.as_deref()]
        .into_iter()
        .flatten()
    {
        bytes.extend(address);
        bytes.resize(bytes.len() + aligned(address.len()) - address.len(), 0);
    }
    RTA_GATEWAY | RTA_IFP | if local.is_some() { RTA_IFA } else { 0 }
}

/// Routes inside an overlay prefix that are allowed besides the guard.
pub(super) struct Owned<'a> {
    /// Interface index of the owned utun.
    pub tunnel: u16,
    pub hosts: &'a std::collections::BTreeSet<IpAddr>,
    pub local: &'a std::collections::BTreeSet<IpAddr>,
}

/// How a route's destination range relates to an overlay prefix.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Relation {
    /// No address in common.
    Apart,
    /// Inside the prefix and at least as specific: the guard itself, a
    /// route equal to it, or a more specific one.
    Inside,
    /// Less specific than the prefix and covering it, but not a default.
    Covering,
    /// A default route (length 0), which covers every prefix.
    Default,
}

impl Route {
    fn relation(&self, prefix: OverlayPrefix) -> Relation {
        if self.destination.is_ipv4() != prefix.network.is_ipv4() {
            return Relation::Apart;
        }
        let bits = if self.destination.is_ipv4() { 32 } else { 128 };
        // XNU treats a route without a netmask as a host route.
        let length = match self.mask {
            Some(mask) if self.flags & RTF_HOST == 0 => mask,
            _ => bits,
        };
        if length >= prefix.length {
            if prefix.contains(self.destination) {
                Relation::Inside
            } else {
                Relation::Apart
            }
        } else if length == 0 {
            Relation::Default
        } else if super::mask(self.destination, length) == super::mask(prefix.network, length) {
            Relation::Covering
        } else {
            Relation::Apart
        }
    }

    /// True when this route can carry traffic for an address in `prefix`
    /// on a path other than the guard or the owned utun.
    ///
    /// Unscoped lookups pick the longest match, so an unscoped route that is
    /// less specific than the guard never wins. A scoped lookup (a socket
    /// bound to an interface, or to an address on it) prefers that
    /// interface's scoped route, so a scoped route that overlaps the prefix
    /// can bypass the guard however wide it is.
    ///
    /// Two kinds of route are left to the packet filter rather than
    /// refused, because every Mac has them and the route table cannot say
    /// more about them: an interface's scoped default route, and the host
    /// route the kernel clones from one when a socket bound to that
    /// interface sends into the prefix. The hosted fixture showed that a
    /// scoped default does carry such a send past the guard; the packet
    /// filter anchor drops it.
    fn shadows(&self, prefix: OverlayPrefix, loopback: u16, owned: Option<&Owned<'_>>) -> bool {
        let relation = self.relation(prefix);
        if matches!(relation, Relation::Apart | Relation::Default) {
            return false;
        }
        // A reject or blackhole route never carries a packet.
        if self.flags & (RTF_REJECT | RTF_BLACKHOLE) != 0 {
            return false;
        }
        if self.scoped_clone() {
            return false;
        }
        if relation == Relation::Covering {
            return self.flags & RTF_IFSCOPE != 0
                && owned.is_none_or(|owned| self.index != owned.tunnel);
        }
        let Some(owned) = owned else {
            return true;
        };
        // Exactly what the adapter and XNU install for the owned utun: a
        // direct host route per peer, the point-to-point route to each local
        // address, and XNU's own-address loopback route.
        let direct_host = self.flags & (RTF_HOST | RTF_GATEWAY) == RTF_HOST;
        let owned_host = direct_host
            && self.index == owned.tunnel
            && (owned.hosts.contains(&self.destination) || owned.local.contains(&self.destination));
        let local_loopback =
            direct_host && self.index == loopback && owned.local.contains(&self.destination);
        !(owned_host || local_loopback)
    }
}

fn route_table(family: libc::c_int) -> io::Result<Vec<u8>> {
    let mut mib = [
        libc::CTL_NET,
        libc::PF_ROUTE,
        0,
        family,
        libc::NET_RT_DUMP,
        0,
    ];
    for _ in 0..8 {
        let mut size = 0;
        // SAFETY: A null buffer asks only for the required size.
        result(unsafe {
            libc::sysctl(
                mib.as_mut_ptr(),
                mib.len() as u32,
                ptr::null_mut(),
                &mut size,
                ptr::null_mut(),
                0,
            )
        })?;
        // The table can grow between the two calls.
        size += size / 4 + 1024;
        let mut buffer = vec![0u8; size];
        // SAFETY: The kernel writes at most `size` bytes into the buffer.
        let status = unsafe {
            libc::sysctl(
                mib.as_mut_ptr(),
                mib.len() as u32,
                buffer.as_mut_ptr().cast(),
                &mut size,
                ptr::null_mut(),
                0,
            )
        };
        if status == 0 {
            buffer.truncate(size);
            return Ok(buffer);
        }
        let error = io::Error::last_os_error();
        if error.raw_os_error() != Some(libc::ENOMEM) {
            return Err(error);
        }
    }
    Err(io::Error::other(
        "macOS routing table kept growing during the dump",
    ))
}

/// Every route in a NET_RT_DUMP buffer. A message that cannot be parsed is
/// an error, never skipped, so an unreadable route cannot hide a shadow.
fn dumped_routes(mut table: &[u8]) -> io::Result<Vec<Route>> {
    let mut routes = Vec::new();
    while !table.is_empty() {
        let length = usize::from(u16::from_ne_bytes(
            table
                .get(..2)
                .ok_or_else(|| invalid("short routing table entry"))?
                .try_into()
                .unwrap(),
        ));
        let message = table
            .get(..length)
            .filter(|message| message.len() >= HEADER)
            .ok_or_else(|| invalid("truncated routing table entry"))?;
        if message[VERSION] != libc::RTM_VERSION as u8 {
            return Err(invalid("unexpected routing message version"));
        }
        routes.push(parse_route(message)?);
        table = &table[length..];
    }
    Ok(routes)
}

/// A routing socket the packet driver reads between full scans. XNU sends
/// every route add, change and delete to every routing socket.
pub(super) struct RouteMonitor {
    file: File,
}

impl RouteMonitor {
    pub fn open() -> io::Result<Self> {
        let fd = socket(libc::PF_ROUTE, libc::SOCK_RAW, 0)?;
        // A larger queue makes overflow, which is treated as a change, rarer.
        sockopt(&fd, libc::SOL_SOCKET, libc::SO_RCVBUF, &(256 * 1024i32))?;
        // SAFETY: fcntl changes only the flags of an owned descriptor.
        result(unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) })?;
        Ok(Self { file: fd.into() })
    }

    pub fn descriptor(&self) -> std::os::fd::RawFd {
        self.file.as_raw_fd()
    }

    /// Read every pending message. True when one can alter forwarding for
    /// `prefixes` (see `message_touches`), when the owned utun, if any,
    /// stops forwarding, when a message cannot be parsed, or when messages
    /// may have been lost (a read error or a queue that does not empty).
    pub fn touched(&self, prefixes: &[OverlayPrefix], owned: Option<u16>) -> bool {
        let mut buffer = [0u8; 4096];
        let mut touched = false;
        for _ in 0..4096 {
            match (&self.file).read(&mut buffer) {
                Ok(size) => touched |= message_touches(&buffer[..size], prefixes, owned),
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => return touched,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(_) => return true,
            }
        }
        true
    }
}

const RTM_CHANGE: u8 = 3;
const RTM_LOSING: u8 = 5;
const RTM_REDIRECT: u8 = 6;
const RTM_MISS: u8 = 7;
const RTM_LOCK: u8 = 8;
const RTM_OLDADD: u8 = 9;
const RTM_OLDDEL: u8 = 0xa;
const RTM_RESOLVE: u8 = 0xb;
const RTM_NEWADDR: u8 = 0xc;
const RTM_DELADDR: u8 = 0xd;
const RTM_IFINFO: u8 = 0xe;
const RTM_NEWMADDR: u8 = 0xf;
const RTM_DELMADDR: u8 = 0x10;
const RTM_GET_SILENT: u8 = 0x11;
const RTM_IFINFO2: u8 = 0x12;
const RTM_NEWMADDR2: u8 = 0x13;
const RTM_GET2: u8 = 0x14;
const RTM_GET_EXT: u8 = 0x15;
const IFM_FLAGS: usize = offset_of!(libc::if_msghdr, ifm_flags);
const IFM_INDEX: usize = offset_of!(libc::if_msghdr, ifm_index);
/// What the owned utun needs to forward: up, and running (its control
/// socket still attached).
pub(super) const FORWARDING: i32 = libc::IFF_UP | libc::IFF_RUNNING;
const IFA_HEADER: usize = size_of::<libc::ifa_msghdr>();
const IFA_ADDRS: usize = offset_of!(libc::ifa_msghdr, ifam_addrs);

impl Route {
    /// A host route the kernel cloned for one interface-scoped send: scoped,
    /// so no unscoped lookup uses it, and neither configured (static),
    /// learned from a redirect (dynamic) nor a link-layer entry. It follows
    /// its scoped parent, which is judged on its own and takes the clone
    /// with it when it goes. On the hosted runner a send bound to a utun
    /// with a scoped default left exactly this: UP|HOST|WASCLONED|IFSCOPE
    /// plus the kernel's IFREF and GLOBAL bits (0x45020005).
    fn scoped_clone(&self) -> bool {
        let clone = RTF_HOST | RTF_IFSCOPE | RTF_WASCLONED;
        self.flags & clone == clone && self.flags & (RTF_STATIC | RTF_DYNAMIC | RTF_LLINFO) == 0
    }

    /// Whether a change to this route can alter forwarding for `prefix`:
    /// anything inside it except a scoped clone, and a scoped route that
    /// covers it. An unscoped covering route or a default route cannot
    /// while the guard exists, and a change to the guard is inside the
    /// prefix.
    fn alters(&self, prefix: OverlayPrefix) -> bool {
        match self.relation(prefix) {
            Relation::Inside => !self.scoped_clone(),
            Relation::Covering => self.flags & RTF_IFSCOPE != 0,
            Relation::Apart | Relation::Default => false,
        }
    }
}

#[cfg(test)]
fn route_message_touches(message: &[u8], prefixes: &[OverlayPrefix]) -> bool {
    message_touches(message, prefixes, None)
}

/// Whether one routing socket message can alter forwarding for a prefix.
/// Route changes, redirects, losing and resolve notices, and interface
/// address changes count when they concern a prefix. Interface state counts
/// when the owned utun (`owned`, its index) is no longer up and running;
/// other interfaces' state does not. Lookups, misses, metric locks and
/// multicast membership do not. A damaged or unknown message counts.
fn message_touches(message: &[u8], prefixes: &[OverlayPrefix], owned: Option<u16>) -> bool {
    if message.len() < 4
        || message[VERSION] != libc::RTM_VERSION as u8
        || usize::from(u16::from_ne_bytes([message[0], message[1]])) != message.len()
    {
        return true;
    }
    match message[TYPE] {
        RTM_ADD | RTM_DELETE | RTM_CHANGE | RTM_LOSING | RTM_REDIRECT | RTM_OLDADD | RTM_OLDDEL
        | RTM_RESOLVE => parse_route(message).map_or(true, |route| {
            prefixes.iter().any(|&prefix| route.alters(prefix))
        }),
        RTM_NEWADDR | RTM_DELADDR => message
            .get(IFA_HEADER..)
            .ok_or_else(|| invalid("short interface address message"))
            .and_then(|addresses| sockaddrs(addresses, i32_at(message, IFA_ADDRS)))
            .map_or(true, |fields| {
                [fields[RTAX_IFA], fields[RTAX_BRD]]
                    .into_iter()
                    .flatten()
                    .filter_map(sockaddr_ip)
                    .any(|address| prefixes.iter().any(|prefix| prefix.contains(address)))
            }),
        RTM_IFINFO | RTM_IFINFO2 => {
            let Some(index) = message.get(IFM_INDEX..IFM_INDEX + 2) else {
                return true;
            };
            let index = u16::from_ne_bytes([index[0], index[1]]);
            owned == Some(index)
                && message
                    .get(IFM_FLAGS..IFM_FLAGS + 4)
                    .is_none_or(|_| i32_at(message, IFM_FLAGS) & FORWARDING != FORWARDING)
        }
        RTM_GET | RTM_GET2 | RTM_GET_SILENT | RTM_GET_EXT | RTM_MISS | RTM_LOCK | RTM_NEWMADDR
        | RTM_DELMADDR | RTM_NEWMADDR2 => false,
        _ => true,
    }
}

pub(super) struct RoutingSocket {
    file: File,
    scoped: bool,
    #[cfg(all(test, feature = "macos-wire-tests"))]
    fixture: Fixture,
}

/// What a fixture node on a shared host tolerates of the other fixture
/// node: routes on that node's utun, and loopback host routes to its
/// address.
#[cfg(all(test, feature = "macos-wire-tests"))]
#[derive(Default)]
struct Fixture {
    addresses: Vec<IpAddr>,
    interfaces: Vec<u16>,
}

impl RoutingSocket {
    pub fn open() -> io::Result<Self> {
        let fd = socket(libc::PF_ROUTE, libc::SOCK_RAW, 0)?;
        let timeout = libc::timeval {
            tv_sec: 1,
            tv_usec: 0,
        };
        sockopt(&fd, libc::SOL_SOCKET, libc::SO_RCVTIMEO, &timeout)?;
        sockopt(&fd, libc::SOL_SOCKET, libc::SO_SNDTIMEO, &timeout)?;
        Ok(Self {
            file: fd.into(),
            scoped: false,
            #[cfg(all(test, feature = "macos-wire-tests"))]
            fixture: Fixture::default(),
        })
    }

    /// Two fixture adapters share one host and use scoped routes. Each
    /// tolerates only what `tolerate_fixture_peer` names.
    #[cfg(all(test, feature = "macos-wire-tests"))]
    pub fn scope_for_fixture(&mut self) {
        self.scoped = true;
    }

    /// Tolerate the other fixture node: every route on its utun, and a
    /// loopback host route to its local address.
    #[cfg(all(test, feature = "macos-wire-tests"))]
    pub fn tolerate_fixture_peer(&mut self, address: Option<IpAddr>, interface: Option<u16>) {
        self.fixture.addresses.extend(address);
        self.fixture.interfaces.extend(interface);
    }

    /// Refuse any route inside `prefix` that could carry traffic for an
    /// overlay address other than through the guard or the owned utun. Without
    /// this, a more specific route anywhere in the prefix would bypass the
    /// guard once the daemon died and could carry plaintext.
    pub fn verify_no_shadow(
        &mut self,
        prefix: OverlayPrefix,
        owned: Option<&Owned<'_>>,
    ) -> io::Result<()> {
        let family = if prefix.network.is_ipv4() {
            libc::AF_INET
        } else {
            libc::AF_INET6
        };
        network_step(
            "scan routing table inside overlay prefix",
            "-",
            prefix.network,
            || {
                let loopback = interface_index(c"lo0")?;
                for route in dumped_routes(&route_table(family)?)? {
                    #[cfg(all(test, feature = "macos-wire-tests"))]
                    if self.fixture.interfaces.contains(&route.index)
                        || (route.index == loopback
                            && route.flags & RTF_HOST != 0
                            && self.fixture.addresses.contains(&route.destination))
                    {
                        continue;
                    }
                    if route.shadows(prefix, loopback, owned) {
                        return Err(io::Error::other(format!(
                            "route inside overlay prefix {prefix:?} bypasses the guard: {route:?}"
                        )));
                    }
                }
                Ok(())
            },
        )
    }

    pub fn verify_guard(&mut self, address: IpAddr, prefix: OverlayPrefix) -> io::Result<()> {
        // On the shared runner another fixture instance can hold the address
        // locally. Its interface scope keeps the host routes separate.
        let target = if self.scoped { prefix.network } else { address };
        let response = self.request(RTM_GET, target, None)?;
        let route = parse_route(&response)?;
        network_step(
            "verify persistent overlay reject route",
            "lo0",
            target,
            || {
                let loopback = interface_index(c"lo0")?;
                if !route.reject_covers(prefix, loopback) {
                    return Err(io::Error::other(format!(
                    "expected unscoped static reject or blackhole on lo0 (index {loopback}) for {prefix:?}; got {route:?}"
                )));
                }
                Ok(())
            },
        )
    }

    pub fn verify_host(&mut self, tunnel: &Tunnel, address: IpAddr) -> io::Result<()> {
        tunnel.ifreq()?;
        let route = self.request(RTM_GET, address, self.scoped.then_some(tunnel))?;
        network_step(
            "verify host route",
            &tunnel.name.to_string_lossy(),
            address,
            || {
                let route = parse_route(&route)?;
                if !route.host_on(address, tunnel)
                    || self.scoped != (route.flags & RTF_IFSCOPE != 0)
                {
                    return Err(io::Error::other(format!(
                        "owned overlay host route differs at read-back: {route:?}"
                    )));
                }
                Ok(())
            },
        )
    }

    pub fn add(&mut self, tunnel: &Tunnel, address: IpAddr) -> io::Result<()> {
        tunnel.ifreq()?;
        self.request(RTM_ADD, address, Some(tunnel)).map(|_| ())
    }

    pub fn delete(&mut self, tunnel: &Tunnel, address: IpAddr) -> io::Result<()> {
        self.verify_host(tunnel, address)?;
        self.request(RTM_DELETE, address, Some(tunnel)).map(|_| ())
    }

    fn request(
        &mut self,
        kind: u8,
        address: IpAddr,
        tunnel: Option<&Tunnel>,
    ) -> io::Result<Vec<u8>> {
        let operation = match (kind, self.scoped && tunnel.is_some()) {
            (RTM_ADD, true) => "PF_ROUTE RTM_ADD scoped",
            (RTM_DELETE, true) => "PF_ROUTE RTM_DELETE scoped",
            (RTM_GET, true) => "PF_ROUTE RTM_GET scoped",
            (RTM_ADD, false) => "PF_ROUTE RTM_ADD",
            (RTM_DELETE, false) => "PF_ROUTE RTM_DELETE",
            _ => "PF_ROUTE RTM_GET",
        };
        let interface = tunnel
            .map(|tunnel| tunnel.name.to_string_lossy())
            .unwrap_or_else(|| "(unscoped lookup)".into());
        network_step(operation, &interface, address, || {
            self.exchange(kind, address, tunnel)
        })
    }

    fn exchange(
        &mut self,
        kind: u8,
        address: IpAddr,
        tunnel: Option<&Tunnel>,
    ) -> io::Result<Vec<u8>> {
        let sequence = ROUTE_SEQUENCE
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |last| {
                last.checked_add(1)
            })
            .map_err(|_| io::Error::other("PF_ROUTE sequence exhausted"))?
            + 1;
        let pid = std::process::id() as i32;
        let mut bytes = vec![0; HEADER];
        bytes[VERSION] = libc::RTM_VERSION as u8;
        bytes[TYPE] = kind;
        bytes[SEQ..SEQ + 4].copy_from_slice(&sequence.to_ne_bytes());
        bytes[PID..PID + 4].copy_from_slice(&pid.to_ne_bytes());
        let destination = sockaddr(address);
        bytes.extend(&destination);
        bytes.resize(HEADER + aligned(destination.len()), 0);
        let mut address_bits = RTA_DST;
        if let Some(tunnel) = tunnel {
            let mut flags = if self.scoped { RTF_IFSCOPE } else { 0 };
            if kind != RTM_GET {
                let local = if self.scoped {
                    Some(
                        tunnel
                            .local
                            .iter()
                            .copied()
                            .find(|local| local.is_ipv4() == address.is_ipv4())
                            .ok_or_else(|| {
                                invalid(
                                    "scoped route has no local address of its destination family",
                                )
                            })?,
                    )
                } else {
                    None
                };
                address_bits |=
                    append_host_route_addresses(&mut bytes, &link_address(tunnel), local);
                flags |= RTF_UP | RTF_HOST | RTF_STATIC;
            }
            bytes[INDEX..INDEX + 2].copy_from_slice(&tunnel.index.to_ne_bytes());
            bytes[FLAGS..FLAGS + 4].copy_from_slice(&flags.to_ne_bytes());
        }
        bytes[ADDRS..ADDRS + 4].copy_from_slice(&address_bits.to_ne_bytes());
        let length = bytes.len() as u16;
        bytes[..2].copy_from_slice(&length.to_ne_bytes());
        let mut response = [0u8; 2048];
        // An idle observer can accumulate unrelated broadcasts. Empty its
        // receive queue before asking the kernel to enqueue our reply.
        for attempt in 0..=256 {
            // SAFETY: The buffer is writable, and MSG_DONTWAIT applies only to this receive.
            let size = unsafe {
                libc::recv(
                    self.file.as_raw_fd(),
                    response.as_mut_ptr().cast(),
                    response.len(),
                    libc::MSG_DONTWAIT,
                )
            };
            if size < 0 {
                let error = io::Error::last_os_error();
                if error.kind() == io::ErrorKind::WouldBlock {
                    break;
                }
                return Err(error);
            }
            if attempt == 256 {
                return Err(io::Error::other("PF_ROUTE broadcast queue did not drain"));
            }
        }
        if self.file.write(&bytes)? != bytes.len() {
            return Err(io::Error::other("truncated PF_ROUTE write"));
        }
        for _ in 0..64 {
            let size = self.file.read(&mut response)?;
            if size < HEADER
                || response[VERSION] != libc::RTM_VERSION as u8
                || response[TYPE] != kind
                || i32_at(&response, PID) != pid
                || i32_at(&response, SEQ) != sequence
            {
                continue;
            }
            let length = usize::from(u16::from_ne_bytes(response[..2].try_into().unwrap()));
            if length != size {
                return Err(invalid("truncated macOS routing acknowledgement"));
            }
            let error = i32_at(&response, ERRNO);
            if error != 0 {
                return Err(io::Error::from_raw_os_error(error));
            }
            return Ok(response[..size].to_vec());
        }
        Err(io::Error::other(
            "no matching macOS routing acknowledgement",
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_spawned_child_inherits_no_descriptor_but_its_three_pipes() {
        // A descriptor without close-on-exec, as a socket is on Darwin
        // between its creation and the fcntl that marks it.
        let (read, _write) = spawn_pipe().unwrap();
        // SAFETY: F_DUPFD returns a new descriptor without close-on-exec.
        let open = result(unsafe { libc::fcntl(read.as_raw_fd(), libc::F_DUPFD, 900) }).unwrap();
        // SAFETY: The duplicate is new and owned only here.
        let open = unsafe { OwnedFd::from_raw_fd(open) };
        let number = open.as_raw_fd().to_string();
        let listed = |stdout: &str| stdout.split_whitespace().any(|name| name == number);
        // The control: it is open and an ordinary exec would pass it on. (No
        // ordinary spawn here: it would also pass on whatever a concurrent
        // test has just opened.)
        // SAFETY: F_GETFD only reads the flags of an owned descriptor.
        let flags = result(unsafe { libc::fcntl(open.as_raw_fd(), libc::F_GETFD) }).unwrap();
        assert_eq!(flags & libc::FD_CLOEXEC, 0);
        let run = super::super::filter::bounded(
            "/bin/ls",
            &["/dev/fd"],
            Some(""),
            super::super::filter::PFCTL_LIMIT,
        )
        .unwrap();
        assert!(run.success);
        assert!(!listed(&run.stdout), "{}", run.stdout);
        // Exactly the three standard streams, plus the two ls opens itself
        // to list the directory (it lists 0 to 4 when started with nothing
        // else open).
        assert_eq!(
            run.stdout.split_whitespace().collect::<Vec<_>>(),
            ["0", "1", "2", "3", "4"]
        );
    }

    #[test]
    fn persistent_guard_requires_an_unscoped_loopback_prefix() {
        let network = IpAddr::from([198, 18, 221, 0]);
        let prefix = OverlayPrefix::new(network, 24).unwrap();
        let mut route = Route {
            flags: RTF_UP | RTF_STATIC | RTF_REJECT | RTF_GATEWAY,
            index: 1,
            destination: network,
            mask: Some(24),
            expires: 0,
        };
        assert!(route.reject_covers(prefix, 1));
        assert!(!route.reject_covers(prefix, 14));
        route.flags |= RTF_IFSCOPE;
        assert!(!route.reject_covers(prefix, 1));
        route.flags &= !RTF_IFSCOPE;
        route.mask = Some(25);
        assert!(!route.reject_covers(prefix, 1));
        route.mask = Some(24);
        route.expires = 1;
        assert!(!route.reject_covers(prefix, 1));
    }

    #[test]
    fn scoped_host_route_uses_a_local_ip_gateway_and_explicit_interface_address() {
        let link = [8, libc::AF_LINK as u8, 6, 0, 0, 0, 0, 0];
        for local in [IpAddr::from([198, 18, 221, 1]), "fd42::1".parse().unwrap()] {
            let mut fields = Vec::new();
            let bits = append_host_route_addresses(&mut fields, &link, Some(local));
            let address = sockaddr(local);
            assert_eq!(bits, RTA_GATEWAY | RTA_IFP | RTA_IFA);
            assert_eq!(fields, [&address[..], &link, &address].concat());
        }
        let mut fields = Vec::new();
        let bits = append_host_route_addresses(&mut fields, &link, None);
        assert_eq!(bits, RTA_GATEWAY | RTA_IFP);
        assert_eq!(fields, [&link[..], &link].concat());
    }

    #[test]
    fn shadow_scan_allows_only_the_guard_owned_hosts_and_inert_routes() {
        let network = IpAddr::from([198, 18, 221, 0]);
        let prefix = OverlayPrefix::new(network, 24).unwrap();
        let (loopback, tunnel, other) = (1, 9, 4);
        let peer = IpAddr::from([198, 18, 221, 2]);
        let local = IpAddr::from([198, 18, 221, 1]);
        let hosts = [peer].into();
        let locals = [local].into();
        let owned = Owned {
            tunnel,
            hosts: &hosts,
            local: &locals,
        };
        let route = |flags, index, destination: IpAddr, mask| Route {
            flags,
            index,
            destination,
            mask,
            expires: 0,
        };
        let host = RTF_UP | RTF_HOST | RTF_STATIC;
        let allowed = [
            route(
                RTF_UP | RTF_STATIC | RTF_REJECT,
                loopback,
                network,
                Some(24),
            ),
            route(host, tunnel, peer, None),
            route(host, tunnel, local, None),
            route(host, loopback, local, None),
            route(host | RTF_IFSCOPE, tunnel, peer, None),
            route(host | RTF_IFSCOPE, loopback, local, None),
            route(host | RTF_REJECT, loopback, [198, 18, 221, 7].into(), None),
            route(host | RTF_IFSCOPE | RTF_BLACKHOLE, other, peer, None),
            route(RTF_UP | RTF_GATEWAY, other, [0, 0, 0, 0].into(), Some(0)),
            route(RTF_UP, other, [198, 18, 0, 0].into(), Some(16)),
            route(host, other, [198, 18, 222, 1].into(), None),
        ];
        for route in &allowed {
            assert!(!route.shadows(prefix, loopback, Some(&owned)), "{route:?}");
        }
        let planted = [
            route(host, other, [198, 18, 221, 79].into(), None),
            route(host, tunnel, [198, 18, 221, 79].into(), None),
            route(host | RTF_GATEWAY, tunnel, peer, None),
            route(host, loopback, peer, None),
            route(RTF_UP, other, [198, 18, 221, 128].into(), Some(25)),
            route(RTF_UP, other, network, Some(24)),
            // XNU can pick a foreign scoped route for a socket bound there.
            route(host | RTF_IFSCOPE, other, peer, None),
            route(RTF_UP | RTF_IFSCOPE, other, network, Some(24)),
            route(host | RTF_IFSCOPE, loopback, peer, None),
            route(
                RTF_UP | RTF_STATIC | RTF_REJECT,
                loopback,
                network,
                Some(24),
            ),
        ];
        for route in &planted[..9] {
            assert!(route.shadows(prefix, loopback, Some(&owned)), "{route:?}");
        }
        // Without an owned utun every unscoped live route inside counts.
        assert!(route(host, tunnel, peer, None).shadows(prefix, loopback, None));
        assert!(!planted[9].shadows(prefix, loopback, None));

        // Less specific routes: a scoped one that covers the prefix is
        // refused. A scoped default is tolerated: it does carry a bound
        // send past the guard, and the packet filter drops that send.
        let wide = IpAddr::from([198, 18, 0, 0]);
        let scoped = RTF_UP | RTF_IFSCOPE;
        let tolerated = [
            route(scoped | RTF_GATEWAY, other, [0, 0, 0, 0].into(), Some(0)),
            route(scoped | RTF_GATEWAY, loopback, [0, 0, 0, 0].into(), Some(0)),
            route(RTF_UP | RTF_GATEWAY, other, wide, Some(16)),
            route(scoped | RTF_REJECT, other, wide, Some(16)),
            route(scoped | RTF_BLACKHOLE, loopback, wide, Some(15)),
            route(scoped, tunnel, wide, Some(16)),
            route(scoped, other, [198, 19, 0, 0].into(), Some(16)),
            route(scoped, other, "fd42::".parse().unwrap(), Some(16)),
        ];
        for route in &tolerated {
            assert!(!route.shadows(prefix, loopback, Some(&owned)), "{route:?}");
        }
        let covering = [
            route(scoped, other, wide, Some(16)),
            route(scoped | RTF_GATEWAY, other, [192, 0, 0, 0].into(), Some(3)),
            route(scoped, loopback, [198, 18, 220, 0].into(), Some(23)),
        ];
        for route in &covering {
            assert!(route.shadows(prefix, loopback, Some(&owned)), "{route:?}");
            assert!(route.shadows(prefix, loopback, None), "{route:?}");
        }
        assert!(route(scoped, tunnel, wide, Some(16)).shadows(prefix, loopback, None));
    }

    #[test]
    fn a_kernel_clone_for_a_bound_send_is_left_to_the_packet_filter() {
        let prefix = OverlayPrefix::new([198, 18, 221, 0].into(), 24).unwrap();
        let (loopback, tunnel, other) = (1, 9, 12);
        let hosts = [IpAddr::from([198, 18, 221, 2])].into();
        let locals = [IpAddr::from([198, 18, 221, 1])].into();
        let owned = Owned {
            tunnel,
            hosts: &hosts,
            local: &locals,
        };
        let target = IpAddr::from([198, 18, 221, 78]);
        let route = |flags| Route {
            flags,
            index: other,
            destination: target,
            mask: None,
            expires: 0,
        };
        // Recorded on the hosted runner after a send bound to a foreign
        // utun with a scoped default, and the two configured routes the
        // same fixture planted.
        let hosted_clone = 0x4502_0005;
        let planted_host = 0x805;
        let scoped_covering = 0x0101_0801;
        let clone = RTF_UP | RTF_HOST | RTF_IFSCOPE | RTF_WASCLONED;
        assert_eq!(hosted_clone & clone, clone);
        for flags in [hosted_clone, clone, clone | RTF_GATEWAY] {
            assert!(!route(flags).shadows(prefix, loopback, Some(&owned)));
            assert!(!route(flags).shadows(prefix, loopback, None));
            assert!(!route_message_touches(
                &masked_message(RTM_ADD, target, 32, flags),
                &[prefix]
            ));
        }
        // Configured, learned or link-layer, or not scoped: refused and
        // watched as before.
        for flags in [
            planted_host,
            hosted_clone | RTF_STATIC,
            hosted_clone | RTF_DYNAMIC,
            hosted_clone | RTF_LLINFO,
            hosted_clone & !RTF_IFSCOPE,
            hosted_clone & !RTF_WASCLONED,
        ] {
            assert!(
                route(flags).shadows(prefix, loopback, Some(&owned)),
                "{flags:#x}"
            );
            assert!(route_message_touches(
                &masked_message(RTM_ADD, target, 32, flags),
                &[prefix]
            ));
        }
        // The scoped parent that covers the prefix is still refused.
        let covering = Route {
            flags: scoped_covering,
            index: other,
            destination: [198, 18, 0, 0].into(),
            mask: Some(16),
            expires: 0,
        };
        assert!(covering.shadows(prefix, loopback, Some(&owned)));
    }

    /// A route message with a netmask and flags.
    fn masked_message(kind: u8, destination: IpAddr, mask: u8, flags: i32) -> Vec<u8> {
        let mut bytes = vec![0u8; HEADER];
        bytes[VERSION] = libc::RTM_VERSION as u8;
        bytes[TYPE] = kind;
        bytes[FLAGS..FLAGS + 4].copy_from_slice(&flags.to_ne_bytes());
        bytes[ADDRS..ADDRS + 4].copy_from_slice(&(RTA_DST | RTA_NETMASK).to_ne_bytes());
        let netmask = match destination {
            IpAddr::V4(_) => IpAddr::from(
                (u32::MAX.checked_shl(32 - u32::from(mask)).unwrap_or(0)).to_be_bytes(),
            ),
            IpAddr::V6(_) => IpAddr::from(
                (u128::MAX.checked_shl(128 - u32::from(mask)).unwrap_or(0)).to_be_bytes(),
            ),
        };
        for address in [destination, netmask] {
            let address = sockaddr(address);
            let start = bytes.len();
            bytes.extend(&address);
            bytes.resize(start + aligned(address.len()), 0);
        }
        let length = bytes.len() as u16;
        bytes[..2].copy_from_slice(&length.to_ne_bytes());
        bytes
    }

    /// An interface address message carrying one address.
    fn address_message(kind: u8, address: IpAddr) -> Vec<u8> {
        let mut bytes = vec![0u8; IFA_HEADER];
        bytes[VERSION] = libc::RTM_VERSION as u8;
        bytes[TYPE] = kind;
        bytes[IFA_ADDRS..IFA_ADDRS + 4].copy_from_slice(&RTA_IFA.to_ne_bytes());
        let address = sockaddr(address);
        bytes.extend(&address);
        bytes.resize(IFA_HEADER + aligned(address.len()), 0);
        let length = bytes.len() as u16;
        bytes[..2].copy_from_slice(&length.to_ne_bytes());
        bytes
    }

    /// An interface state message for `index` with `flags`.
    fn interface_message(kind: u8, index: u16, flags: i32) -> Vec<u8> {
        let length = if kind == RTM_IFINFO2 {
            size_of::<libc::if_msghdr2>()
        } else {
            size_of::<libc::if_msghdr>()
        };
        let mut bytes = vec![0; length];
        bytes[..2].copy_from_slice(&(length as u16).to_ne_bytes());
        bytes[VERSION] = libc::RTM_VERSION as u8;
        bytes[TYPE] = kind;
        bytes[IFM_FLAGS..IFM_FLAGS + 4].copy_from_slice(&flags.to_ne_bytes());
        bytes[IFM_INDEX..IFM_INDEX + 2].copy_from_slice(&index.to_ne_bytes());
        bytes
    }

    #[test]
    fn route_monitor_closes_when_the_owned_utun_stops_forwarding() {
        let prefixes = [OverlayPrefix::new([198, 18, 221, 0].into(), 24).unwrap()];
        let (owned, other) = (41, 42);
        let running = FORWARDING | libc::IFF_POINTOPOINT | libc::IFF_MULTICAST;
        for kind in [RTM_IFINFO, RTM_IFINFO2] {
            // The owned utun still up and running: no change.
            assert!(!message_touches(
                &interface_message(kind, owned, running),
                &prefixes,
                Some(owned)
            ));
            // Down, or no longer running: the gate closes.
            for flags in [running & !libc::IFF_UP, running & !libc::IFF_RUNNING, 0] {
                assert!(message_touches(
                    &interface_message(kind, owned, flags),
                    &prefixes,
                    Some(owned)
                ));
                // Another interface going down, or no owned utun: ignored.
                assert!(!message_touches(
                    &interface_message(kind, other, flags),
                    &prefixes,
                    Some(owned)
                ));
                assert!(!message_touches(
                    &interface_message(kind, owned, flags),
                    &prefixes,
                    None
                ));
            }
            // A message too short to name its interface counts.
            let mut short = interface_message(kind, owned, running);
            short.truncate(IFM_INDEX);
            short[..2].copy_from_slice(&(IFM_INDEX as u16).to_ne_bytes());
            assert!(message_touches(&short, &prefixes, Some(other)));
        }
    }

    #[test]
    fn route_monitor_closes_on_every_message_that_can_alter_prefix_forwarding() {
        let prefixes = [
            OverlayPrefix::new([198, 18, 221, 0].into(), 24).unwrap(),
            OverlayPrefix::new("fd42::".parse().unwrap(), 64).unwrap(),
        ];
        let inside = IpAddr::from([198, 18, 221, 9]);
        let outside = IpAddr::from([198, 18, 222, 9]);
        // Redirects, losing and resolve notices and the old forms change
        // forwarding as an add or delete does.
        for kind in [
            RTM_LOSING,
            RTM_REDIRECT,
            RTM_OLDADD,
            RTM_OLDDEL,
            RTM_RESOLVE,
        ] {
            assert!(
                route_message_touches(&route_message(kind, inside, &[]), &prefixes),
                "{kind}"
            );
            assert!(
                !route_message_touches(&route_message(kind, outside, &[]), &prefixes),
                "{kind}"
            );
        }
        // Lookups, misses, locks, interface state and multicast do not.
        for kind in [
            RTM_GET,
            RTM_GET2,
            RTM_GET_SILENT,
            RTM_GET_EXT,
            RTM_MISS,
            RTM_LOCK,
            RTM_NEWMADDR,
            RTM_DELMADDR,
            RTM_NEWMADDR2,
        ] {
            assert!(
                !route_message_touches(&route_message(kind, inside, &[]), &prefixes),
                "{kind}"
            );
        }
        // An unknown message type counts.
        assert!(route_message_touches(
            &route_message(0x30, outside, &[]),
            &prefixes
        ));

        // Less specific routes: a scoped covering route counts, an unscoped
        // one or a default does not.
        let wide = IpAddr::from([198, 18, 0, 0]);
        for kind in [RTM_ADD, RTM_DELETE, RTM_CHANGE] {
            assert!(route_message_touches(
                &masked_message(kind, wide, 16, RTF_IFSCOPE),
                &prefixes
            ));
            assert!(route_message_touches(
                &masked_message(kind, "fd42::".parse().unwrap(), 48, RTF_IFSCOPE),
                &prefixes
            ));
            assert!(!route_message_touches(
                &masked_message(kind, wide, 16, 0),
                &prefixes
            ));
            assert!(!route_message_touches(
                &masked_message(kind, [0, 0, 0, 0].into(), 0, RTF_IFSCOPE),
                &prefixes
            ));
            assert!(!route_message_touches(
                &masked_message(kind, [198, 19, 0, 0].into(), 16, RTF_IFSCOPE),
                &prefixes
            ));
            assert!(route_message_touches(
                &masked_message(kind, network(), 24, 0),
                &prefixes
            ));
        }

        // Interface addresses inside a prefix count; others do not.
        for kind in [RTM_NEWADDR, RTM_DELADDR] {
            assert!(route_message_touches(
                &address_message(kind, inside),
                &prefixes
            ));
            assert!(route_message_touches(
                &address_message(kind, "fd42::5".parse().unwrap()),
                &prefixes
            ));
            assert!(!route_message_touches(
                &address_message(kind, outside),
                &prefixes
            ));
            let mut damaged = address_message(kind, outside);
            damaged.push(1);
            let length = damaged.len() as u16;
            damaged[..2].copy_from_slice(&length.to_ne_bytes());
            assert!(route_message_touches(&damaged, &prefixes));
        }
    }

    fn network() -> IpAddr {
        [198, 18, 221, 0].into()
    }

    fn route_message(kind: u8, destination: IpAddr, extra: &[u8]) -> Vec<u8> {
        let mut bytes = vec![0u8; HEADER];
        bytes[VERSION] = libc::RTM_VERSION as u8;
        bytes[TYPE] = kind;
        bytes[ADDRS..ADDRS + 4].copy_from_slice(&RTA_DST.to_ne_bytes());
        let address = sockaddr(destination);
        bytes.extend(&address);
        bytes.resize(HEADER + aligned(address.len()), 0);
        bytes.extend(extra);
        let length = bytes.len() as u16;
        bytes[..2].copy_from_slice(&length.to_ne_bytes());
        bytes
    }

    #[test]
    fn route_parser_refuses_unknown_address_bits_and_trailing_bytes() {
        let inside = IpAddr::from([198, 18, 221, 9]);
        let message = route_message(RTM_ADD, inside, &[]);
        assert_eq!(parse_route(&message).unwrap().destination, inside);
        let mut unknown = message.clone();
        unknown[ADDRS..ADDRS + 4].copy_from_slice(&(RTA_DST | 1 << 8).to_ne_bytes());
        assert!(parse_route(&unknown).is_err());
        assert!(parse_route(&route_message(RTM_ADD, inside, &[0; 4])).is_err());
        assert!(parse_route(&route_message(RTM_ADD, inside, &[1])).is_err());
        let ipv6 = route_message(RTM_ADD, "fd42::9".parse().unwrap(), &[]);
        assert!(parse_route(&ipv6).is_ok());
    }

    #[test]
    fn route_monitor_closes_on_any_change_inside_a_prefix() {
        let prefixes = [
            OverlayPrefix::new([198, 18, 221, 0].into(), 24).unwrap(),
            OverlayPrefix::new("fd42::".parse().unwrap(), 64).unwrap(),
        ];
        let inside = IpAddr::from([198, 18, 221, 9]);
        for kind in [RTM_ADD, RTM_DELETE, RTM_CHANGE] {
            assert!(route_message_touches(
                &route_message(kind, inside, &[]),
                &prefixes
            ));
            // Including the guard itself.
            assert!(route_message_touches(
                &route_message(kind, [198, 18, 221, 0].into(), &[]),
                &prefixes
            ));
            assert!(route_message_touches(
                &route_message(kind, "fd42::7".parse().unwrap(), &[]),
                &prefixes
            ));
            assert!(!route_message_touches(
                &route_message(kind, [198, 18, 222, 9].into(), &[]),
                &prefixes
            ));
        }
        // Lookups and unrelated messages are ignored; damaged ones are not.
        assert!(!route_message_touches(
            &route_message(RTM_GET, inside, &[]),
            &prefixes
        ));
        let mut truncated = route_message(RTM_ADD, [198, 18, 222, 9].into(), &[]);
        truncated.pop();
        assert!(route_message_touches(&truncated, &prefixes));
        let mut version = route_message(RTM_ADD, [198, 18, 222, 9].into(), &[]);
        version[VERSION] += 1;
        assert!(route_message_touches(&version, &prefixes));
        let unparsable = route_message(RTM_ADD, [198, 18, 222, 9].into(), &[7]);
        assert!(route_message_touches(&unparsable, &prefixes));
        // An idle live monitor reports nothing.
        let monitor = RouteMonitor::open().unwrap();
        assert!(!monitor.touched(&prefixes, None));
    }

    #[test]
    fn routing_table_dump_parses_every_live_entry() {
        // Reading the table needs no privilege. Every message must parse.
        let routes = dumped_routes(&route_table(libc::AF_INET).unwrap()).unwrap();
        assert!(routes
            .iter()
            .any(|route| route.destination == IpAddr::from([127, 0, 0, 1])));
        assert!(routes.iter().all(|route| route.destination.is_ipv4()));
        let routes = dumped_routes(&route_table(libc::AF_INET6).unwrap()).unwrap();
        assert!(routes.iter().all(|route| route.destination.is_ipv6()));
        assert!(dumped_routes(&[4, 0, 0, 0]).is_err());
    }

    #[test]
    fn runtime_directory_must_be_private_to_the_service() {
        use std::os::unix::fs::PermissionsExt;
        let parent = tempfile::tempdir().unwrap();
        let runtime = parent.path().join("runtime");
        std::fs::create_dir(&runtime).unwrap();
        std::fs::set_permissions(&runtime, std::fs::Permissions::from_mode(0o700)).unwrap();
        let owner = service_user();
        let directory = RuntimeDirectory::open(&runtime, owner).unwrap();
        // Another owner is refused even with the right mode.
        assert_eq!(
            RuntimeDirectory::open(&runtime, owner + 1)
                .err()
                .unwrap()
                .kind(),
            io::ErrorKind::PermissionDenied
        );
        std::fs::set_permissions(&runtime, std::fs::Permissions::from_mode(0o750)).unwrap();
        assert_eq!(
            RuntimeDirectory::open(&runtime, owner)
                .err()
                .unwrap()
                .kind(),
            io::ErrorKind::PermissionDenied
        );
        // Files are opened through the checked descriptor, not the path: a
        // directory swapped in at the path afterwards is never written.
        let moved = parent.path().join("moved");
        std::fs::rename(&runtime, &moved).unwrap();
        std::fs::create_dir(&runtime).unwrap();
        drop(directory.lock_file("node.lock").unwrap());
        directory.publish("node.utun", b"utun9 boot\n").unwrap();
        assert_eq!(
            std::fs::read(moved.join("node.utun")).unwrap(),
            b"utun9 boot\n"
        );
        assert!(moved.join("node.lock").exists());
        assert!(std::fs::read_dir(&runtime).unwrap().next().is_none());
        directory.remove("node.utun").unwrap();
        directory.remove("node.utun").unwrap();
        assert!(directory.lock_file("../escape").is_err());
        std::fs::remove_dir(&runtime).unwrap();
        std::fs::rename(&moved, &runtime).unwrap();
        std::fs::set_permissions(&runtime, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::set_permissions(&runtime, std::fs::Permissions::from_mode(0o700)).unwrap();
        let link = parent.path().join("link");
        std::os::unix::fs::symlink(&runtime, &link).unwrap();
        assert!(RuntimeDirectory::open(&link, owner).is_err());
        let file = parent.path().join("file");
        std::fs::write(&file, b"").unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(RuntimeDirectory::open(&file, owner).is_err());
    }
}
