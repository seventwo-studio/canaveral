//! Independent deadline owner for one warm or leased Android emulator, or one leased iOS simulator.
//!
//! The host publishes `lease-authorization.json` with an absolute deadline on this
//! boot's continuous clock. This process owns the emulator's dedicated process
//! group and stops it when that deadline passes, the authorization is fenced,
//! missing or changed, or this process is asked to terminate. It keeps running
//! when the host runner or controller is lost. Only a confirmed absent process
//! group produces `lease-stopped.json`; nothing else is a stop proof.
//!
//! The owner of a launch is either a lease (`leaseId`) or a warm hold (`warmId`).
//! A warm hold is a pre-booted device that belongs to no lease: it has its own
//! fixed deadline and is never renewed. Exactly once, a warm hold may be adopted
//! by a lease: the host replaces the authorization with the lease's identity and
//! deadline, naming the hold in `adoptedFrom`. The supervisor accepts that only
//! while the hold is unfenced and unexpired, records the new owner durably and
//! from then on enforces the lease. Every other owner change is a fence.
//!
//! The supervisor holds an exclusive `flock` on `lease-supervisor.lock` for its whole
//! life, so the host can prove it is gone without trusting a PID. It exits with
//! `REFUSED` only when it spawned nothing; every path after spawn stops the group first.
//!
//! A leased iOS simulator adds a second owned thing. The supervised child is then the
//! lease's own device-control companion, in its process group as above. The simulator
//! itself is booted and shut down through `simctl --set <device set>`: CoreSimulator
//! starts it through launchd, so it is never this process's child, and killing the
//! `simctl` client does not cancel what CoreSimulator began.
//!
//! Its stop is therefore proven only by positive evidence, held across a settling
//! period: CoreSimulator itself reports the device shut down, and the process table
//! shows none of the simulator's tree (see `simulator_tree`). Until both hold, this
//! process keeps its lock, keeps asking for the shutdown and keeps recording and
//! stopping tree members, so a boot that completes late is still shut down here. The
//! result is recorded as `treeAbsent` beside `groupAbsent`. A tree that was never
//! observed is reported as unproven. Native acceptance of that proof is open.
use crate::simulator_tree::{
    bounded, inventory, is_root, signal, Halt, Process, Tree, INVENTORY_LIMIT,
};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::ffi::CString;
use std::fs::{File, OpenOptions};
use std::io::{self, BufRead, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, TryLockError};
use std::time::{Duration, Instant};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
static TERMINATE: AtomicBool = AtomicBool::new(false);
const AUTHORIZATION: &str = "lease-authorization.json";
const SUPERVISOR: &str = "lease-supervisor.json";
const FENCED: &str = "lease-fenced.json";
const STOPPED: &str = "lease-stopped.json";
const LOCK: &str = "lease-supervisor.lock";
/// Simulator tree members recorded while their parents were alive.
const TREE: &str = "lease-tree.json";
/// Until teardown proves absence, the last committed tree is incomplete for recovery.
const TREE_PENDING: &str = "lease-tree.pending";
const TREE_DIRTY: &str = "lease-tree.dirty";
const TREE_RECOVERY: &str = "lease-tree-recovery.json";
const STOP_OBSERVATION: &str = "lease-stop-observation.json";
/// The private device set is always this directory of the assignment's storage.
const DEVICE_SET: &str = "device-set";
/// How long `simctl boot`, `simctl shutdown` and `simctl list` may run before their
/// group is killed.
const BOOT_LIMIT: Duration = Duration::from_secs(120);
const SHUTDOWN_LIMIT: Duration = Duration::from_secs(30);
const STATE_LIMIT: Duration = Duration::from_secs(15);
/// After a shutdown attempt, surviving tree members get this long before they are killed.
const TREE_GRACE: Duration = Duration::from_secs(5);
/// While CoreSimulator does not report the device shut down, the shutdown is asked again.
const SHUTDOWN_RETRY: Duration = Duration::from_secs(5);
/// A stop is proven only after the device stayed shut down and its tree stayed absent
/// for this long, in at least this many consecutive samples. A boot that CoreSimulator
/// received before its client was killed shows up within this period. The length is a
/// judgement, not a measurement: no real boot has been interrupted to time it.
const SETTLE: Duration = Duration::from_secs(5);
const SETTLE_SAMPLES: u32 = 5;
const SETTLE_INTERVAL: Duration = Duration::from_millis(500);
/// A boot that CoreSimulator accepted but whose `launchd_sim` never appears in the
/// process table within this window ends the lease: its stop could not be proven.
const START_WINDOW: Duration = Duration::from_secs(30);
/// The sampling thread's interval, before and after the tree was first observed.
const FAST_SAMPLE_INTERVAL: Duration = Duration::from_millis(250);
const SAMPLE_INTERVAL: Duration = Duration::from_secs(2);
/// Allow one full inventory, its interval, and time to publish the result.
const SAMPLE_STALE: Duration = Duration::from_secs(15);
/// Teardown can briefly wait for an in-memory publication before proceeding unproven.
const TREE_SNAPSHOT_LIMIT: Duration = Duration::from_millis(500);
const TREE_SNAPSHOT_POLL: Duration = Duration::from_millis(10);
/// Inventories taken to stop every member before the kill, in one forced pass.
const FREEZE_PASSES: usize = 8;
/// Exit status that proves no emulator was spawned. Any other status is not that proof.
pub const REFUSED: i32 = 75;
/// The emulator log keeps at most this many bytes per launch.
const LOG_LIMIT: u64 = 16 << 20;

extern "C" fn terminate(_: libc::c_int) {
    TERMINATE.store(true, Ordering::SeqCst);
}

fn uuid(value: &Value, key: &str) -> Result<String> {
    let text = value[key].as_str().ok_or("Missing identity")?;
    let valid = text.len() == 36
        && text.char_indices().all(|(i, c)| {
            if [8, 13, 18, 23].contains(&i) {
                c == '-'
            } else {
                c.is_ascii_digit() || ('a'..='f').contains(&c)
            }
        });
    if !valid {
        return Err("Invalid identity".into());
    }
    Ok(text.to_owned())
}

/// Who a supervised launch belongs to. A warm hold is not a lease.
#[derive(Clone, Debug, PartialEq)]
pub enum Owner {
    Lease(String),
    Warm(String),
}
impl Owner {
    /// Exactly one of `leaseId` and `warmId` names the owner.
    fn parse(value: &Value) -> Result<Owner> {
        match (value.get("leaseId"), value.get("warmId")) {
            (Some(_), None) => Ok(Owner::Lease(uuid(value, "leaseId")?)),
            (None, Some(_)) => Ok(Owner::Warm(uuid(value, "warmId")?)),
            _ => Err("Expected exactly one owner identity".into()),
        }
    }
    fn key(&self) -> &'static str {
        match self {
            Owner::Lease(_) => "leaseId",
            Owner::Warm(_) => "warmId",
        }
    }
    fn id(&self) -> &str {
        match self {
            Owner::Lease(id) | Owner::Warm(id) => id,
        }
    }
}

/// The assignment, launch and current owner a supervisor enforces.
#[derive(Clone, Debug, PartialEq)]
pub struct Identity {
    pub machine: String,
    pub boot: String,
    pub owner: Owner,
    /// The warm hold this lease adopted, once adoption is recorded.
    pub adopted_from: Option<String>,
}
impl Identity {
    fn parse(value: &Value) -> Result<Identity> {
        Ok(Identity {
            machine: uuid(value, "machineId")?,
            boot: uuid(value, "bootId")?,
            owner: Owner::parse(value)?,
            adopted_from: None,
        })
    }
    /// Identity fields shared by every record this supervisor writes.
    fn record(&self) -> Value {
        let mut value = json!({"version": 1, "machineId": self.machine, "bootId": self.boot});
        value[self.owner.key()] = json!(self.owner.id());
        if let Some(hold) = &self.adopted_from {
            value["adoptedFrom"] = json!(hold);
        }
        value
    }
}

/// Boot session identity, read the same way as the host's native lease clock.
pub fn boot_session() -> Result<String> {
    #[cfg(target_os = "linux")]
    let raw = std::fs::read_to_string("/proc/sys/kernel/random/boot_id")?;
    #[cfg(target_os = "macos")]
    let raw = {
        let name = CString::new("kern.bootsessionuuid")?;
        let mut buffer = [0u8; 64];
        let mut size = buffer.len();
        if unsafe {
            libc::sysctlbyname(
                name.as_ptr(),
                buffer.as_mut_ptr().cast(),
                &mut size,
                std::ptr::null_mut(),
                0,
            )
        } != 0
        {
            return Err(io::Error::last_os_error().into());
        }
        String::from_utf8(
            buffer[..size]
                .iter()
                .copied()
                .take_while(|b| *b != 0)
                .collect(),
        )?
    };
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let raw: String = return Err("Boot session unsupported".into());
    let value = raw.trim().to_ascii_lowercase();
    uuid(&json!({ "id": value }), "id")?;
    if value == "00000000-0000-0000-0000-000000000000" {
        return Err("Invalid boot session".into());
    }
    Ok(value)
}

fn read_bounded(dir: &Path, name: &str) -> Result<Option<Value>> {
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(dir.join(name))
    {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let meta = file.metadata()?;
    if !meta.is_file() || meta.len() > 65536 {
        return Err("Expected a bounded regular record".into());
    }
    let mut data = Vec::new();
    file.take(65537).read_to_end(&mut data)?;
    if data.len() > 65536 {
        return Err("Record exceeds its envelope".into());
    }
    Ok(Some(serde_json::from_slice(&data)?))
}

fn save(dir: &Path, name: &str, value: &Value) -> Result<()> {
    let temporary = dir.join(format!(".{name}.{}.tmp", std::process::id()));
    let _ = std::fs::remove_file(&temporary);
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&temporary)?;
    file.write_all(serde_json::to_string(value)?.as_bytes())?;
    #[cfg(test)]
    if name == TREE {
        tests::before_tree_sync(dir);
    }
    #[cfg(test)]
    if name == FENCED {
        tests::before_fence_sync(dir);
    }
    file.sync_all()?;
    drop(file);
    std::fs::rename(&temporary, dir.join(name))?;
    File::open(dir)?.sync_all()?;
    Ok(())
}

#[derive(Clone, Debug, PartialEq)]
pub struct Authorization {
    pub revision: u64,
    pub deadline: f64,
    pub fenced: bool,
}

/// One published authorization: its owner, an optional adoption claim and its terms.
#[derive(Clone, Debug, PartialEq)]
pub struct Published {
    pub owner: Owner,
    /// Present only on a lease's authorization that claims a warm hold.
    pub adopted_from: Option<String>,
    pub terms: Authorization,
}

/// Reads an authorization for this machine, launch and boot. The caller decides whether
/// its owner is the current one, a valid adoption, or a fence.
pub fn published(value: &Value, identity: &Identity, session: &str) -> Result<Published> {
    if value["version"] != 1 {
        return Err("Unsupported authorization".into());
    }
    if uuid(value, "machineId")? != identity.machine || uuid(value, "bootId")? != identity.boot {
        return Err("Authorization belongs to another assignment".into());
    }
    if uuid(value, "bootSessionID")? != session {
        return Err("Authorization belongs to another boot".into());
    }
    let owner = Owner::parse(value)?;
    let adopted_from = match value.get("adoptedFrom") {
        None => None,
        Some(_) => Some(uuid(value, "adoptedFrom")?),
    };
    Ok(Published {
        owner,
        adopted_from,
        terms: terms(value)?,
    })
}

/// The current owner's authorization; any mismatch is a fence, never a pause.
pub fn authorization(value: &Value, identity: &Identity, session: &str) -> Result<Authorization> {
    let next = published(value, identity, session)?;
    if next.owner != identity.owner {
        return Err("Authorization belongs to another owner".into());
    }
    Ok(next.terms)
}

fn terms(value: &Value) -> Result<Authorization> {
    let revision = value["revision"]
        .as_u64()
        .filter(|r| *r >= 1)
        .ok_or("Invalid revision")?;
    let deadline = value["deadline"]
        .as_f64()
        .filter(|d| d.is_finite() && *d >= 0.0)
        .ok_or("Invalid deadline")?;
    let fenced = value["fenced"].as_bool().ok_or("Invalid fence")?;
    Ok(Authorization {
        revision,
        deadline,
        fenced,
    })
}

/// Whether a warm hold may pass to the lease named by `next`. The hold must still be
/// current (unfenced and unexpired) and the lease's own terms must be current too, so a
/// device is never handed over at or after either deadline. Only a warm hold is adopted,
/// only by a lease that names exactly this hold, and therefore at most once.
pub fn adoptable(identity: &Identity, current: &Authorization, next: &Published, now: f64) -> bool {
    let Owner::Warm(hold) = &identity.owner else {
        return false;
    };
    matches!(next.owner, Owner::Lease(_))
        && next.adopted_from.as_deref() == Some(hold.as_str())
        && !current.fenced
        && now < current.deadline
        && !next.terms.fenced
        && now < next.terms.deadline
}

/// Same or stale revisions never extend time; a renewal first seen after expiry is ignored.
pub fn advance(current: &Authorization, next: &Authorization, now: f64) -> Authorization {
    let fenced = current.fenced || next.fenced;
    if next.revision > current.revision && now < current.deadline {
        Authorization {
            revision: next.revision,
            deadline: next.deadline,
            fenced,
        }
    } else if next.revision == current.revision {
        Authorization {
            revision: current.revision,
            deadline: current.deadline.min(next.deadline),
            fenced,
        }
    } else {
        Authorization {
            fenced,
            ..current.clone()
        }
    }
}

/// A warm hold is never renewed: whatever is published for it, its deadline only ever
/// shortens and a fence is sticky. No revision extends a hold, so the lifetime a lost
/// runner depends on cannot be lengthened by anything written after the launch.
pub fn hold(current: &Authorization, next: &Authorization) -> Authorization {
    Authorization {
        revision: current.revision,
        deadline: current.deadline.min(next.deadline),
        fenced: current.fenced || next.fenced,
    }
}

fn private_directory(path: &str) -> Result<PathBuf> {
    let dir = PathBuf::from(path);
    let meta = std::fs::symlink_metadata(&dir)?;
    if !dir.is_absolute()
        || !meta.is_dir()
        || std::fs::canonicalize(&dir)? != dir
        || meta.uid() != unsafe { libc::geteuid() }
        || meta.mode() & 0o077 != 0
    {
        return Err("Supervisor storage must be a private real directory".into());
    }
    Ok(dir)
}

fn lock_file(dir: &Path, create: bool) -> io::Result<File> {
    // std opens with O_CLOEXEC, so the emulator never inherits the lock.
    let mut options = OpenOptions::new();
    options
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    if create {
        options.write(true).create(true).mode(0o600);
    }
    let file = options.open(dir.join(LOCK))?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::other("Supervisor lock must be regular"));
    }
    Ok(file)
}

fn try_lock(file: &File) -> io::Result<bool> {
    loop {
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
            return Ok(true);
        }
        let error = io::Error::last_os_error();
        match error.raw_os_error() {
            Some(libc::EINTR) => continue,
            Some(code) if code == libc::EWOULDBLOCK || code == libc::EAGAIN => return Ok(false),
            _ => return Err(error),
        }
    }
}

struct LifetimeLock(File);

impl Drop for LifetimeLock {
    fn drop(&mut self) {
        // A child between fork and exec can still share this open file description.
        // Unlock it explicitly so that child's descriptor cannot extend the lock.
        while unsafe { libc::flock(self.0.as_raw_fd(), libc::LOCK_UN) } != 0 {
            if io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
                break;
            }
        }
    }
}

/// Whether a live supervisor holds this storage's lifetime lock. The kernel drops the
/// lock when the last reference to its descriptor closes. A free lock is positive
/// proof that no supervisor for this storage is running; PIDs are never consulted.
pub fn status(path: &str) -> Result<&'static str> {
    let dir = PathBuf::from(path);
    if !dir.is_absolute() {
        return Err("Supervisor storage must be absolute".into());
    }
    let file = match lock_file(&dir, false) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok("absent"),
        Err(error) => return Err(error.into()),
    };
    if try_lock(&file)? {
        let _probe = LifetimeLock(file);
        Ok("free")
    } else {
        Ok("held")
    }
}

struct Group {
    child: Child,
    pgid: i32,
}
impl Group {
    fn exited(&self) -> Result<bool> {
        let mut info = std::mem::MaybeUninit::<libc::siginfo_t>::zeroed();
        if unsafe {
            libc::waitid(
                libc::P_PID,
                self.child.id() as libc::id_t,
                info.as_mut_ptr(),
                libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
            )
        } != 0
        {
            return Err(io::Error::last_os_error().into());
        }
        Ok(unsafe { info.assume_init().si_pid() } == self.child.id() as i32)
    }
    /// An error is "not yet exited": the stop loop keeps signalling rather than returning.
    fn exited_now(&self) -> bool {
        self.exited().unwrap_or(false)
    }
    fn absent(&self) -> bool {
        (unsafe { libc::kill(-self.pgid, 0) }) < 0
            && io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
    }
    /// Infallible: it returns only after the leader is reaped and the whole group is
    /// absent. The leader stays an unreaped child until every signal is sent, so the
    /// PGID cannot be recycled. After reaping, the group is only observed.
    fn stop(&mut self, grace: Duration) -> i32 {
        if !self.exited_now() {
            unsafe { libc::kill(-self.pgid, libc::SIGTERM) };
            let deadline = Instant::now() + grace;
            while Instant::now() < deadline && !self.exited_now() {
                std::thread::sleep(Duration::from_millis(20));
            }
        }
        loop {
            unsafe { libc::kill(-self.pgid, libc::SIGKILL) };
            if self.exited_now() {
                break;
            }
            std::thread::sleep(Duration::from_millis(250));
        }
        let status = loop {
            match self.child.wait() {
                Ok(status) => break status.code().unwrap_or(-1),
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                // waitid already observed the exit; nothing else can reap our own child.
                Err(_) => break -1,
            }
        };
        // Never exit while a group member may survive: a supervisor that returns has
        // nothing it launched left in the group.
        while !self.absent() {
            std::thread::sleep(Duration::from_millis(20));
        }
        status
    }
}

/// One leased iOS simulator in the lease's private device set. It is never a child of
/// this process: `simctl` asks CoreSimulator to boot and shut it down. That it is shut
/// down is CoreSimulator's own statement about the device, and that nothing of it still
/// runs is read from the process table.
pub struct Simulator {
    tool: Vec<String>,
    set: String,
    udid: String,
    environment: Vec<(String, String)>,
    cwd: PathBuf,
    log: Option<File>,
    /// Latest in-memory record. The sampler never holds this lock during disk I/O.
    tree: Arc<Mutex<RecordedTree>>,
    /// What the sampling thread last observed. The supervision loop only reads it.
    sampled: Arc<Mutex<Sampled>>,
    #[cfg(test)]
    watching: Option<mpsc::Sender<tests::WatchProgress>>,
    #[cfg(test)]
    startup_elapsed: Box<dyn Fn(Instant) -> Duration + Send>,
    #[cfg(test)]
    watch_tick: Option<Box<dyn Fn() + Send>>,
    #[cfg(test)]
    group_stopped: Option<Box<dyn Fn() + Send>>,
    #[cfg(test)]
    handoff_limit: Duration,
    /// Set when the stop begins so the sampler finishes without starting another inventory.
    halted: Arc<AtomicBool>,
    inventory: Arc<dyn Fn() -> Result<Vec<Process>> + Send + Sync>,
    /// The exit status of `simctl boot`, when it returned one.
    boot: Option<i32>,
    /// CoreSimulator accepted the boot, the boot result is uncertain, or the device appeared active.
    /// A process tree is then expected, and one that was never observed proves nothing.
    expected: bool,
}

#[derive(Clone, Copy, Default)]
struct Sampled {
    /// When the last inventory finished and its changes were saved.
    progress: Option<Instant>,
    /// A committed inventory no longer contained the previously observed root.
    root_disappeared: bool,
    /// The device's own `launchd_sim` was observed, even if that first save is pending.
    observed: bool,
    /// A tree persistence error ends the lease.
    failure: Option<&'static str>,
}

/// What the simulator stop established.
struct TreeStop {
    /// The proof holds: CoreSimulator reported the device shut down (or gone), and no tree
    /// member was seen, continuously for the settling period, and either the tree was
    /// observed while it ran or nothing indicates that the device ever left `Shutdown`.
    absent: bool,
    observed: bool,
    forced: bool,
    shutdown: Option<i32>,
    device: String,
    settled: f64,
}

#[derive(Clone)]
struct RecordedTree {
    tree: Tree,
    /// Keeps a failed save eligible for another write, even with an identical inventory.
    dirty: bool,
}

impl RecordedTree {
    fn observe(&mut self, processes: &[Process]) {
        let (_, changed) = self.tree.observe(processes, None);
        self.dirty |= changed;
    }

    fn detect_first_sighting(&mut self, processes: &[Process], _dir: &Path) -> bool {
        self.observe(processes);
        #[cfg(test)]
        if self.tree.observed {
            tests::after_sighting_detection(_dir);
        }
        self.tree.observed
    }

    /// Returns whether the on-disk tree reflects the latest inventory.
    fn persist(&mut self, dir: &Path, identity: &Value) -> bool {
        if self.dirty {
            self.dirty = save_tree(dir, identity, &self.tree).is_err();
        }
        !self.dirty
    }
}

fn mark_tree_pending(dir: &Path) -> Result<()> {
    #[cfg(test)]
    if tests::MARKER_WRITES_BLOCKED.lock().unwrap().contains(dir) {
        return Err("Fixture marker write failed".into());
    }
    let marker = dir.join(TREE_PENDING);
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&marker)?;
    let synced = (|| -> Result<()> {
        #[cfg(test)]
        if tests::MARKER_SYNCS_BLOCKED.lock().unwrap().contains(dir) {
            return Err("Fixture marker sync failed".into());
        }
        file.sync_all()?;
        File::open(dir)?.sync_all()?;
        Ok(())
    })();
    if synced.is_err() {
        rollback_tree_pending(dir);
    }
    synced
}

/// The lifetime lock is held, this attempt created the marker, and no boot was issued.
fn rollback_tree_pending(dir: &Path) {
    if std::fs::remove_file(dir.join(TREE_PENDING)).is_ok() {
        let _ = File::open(dir).and_then(|dir| dir.sync_all());
    }
}

fn begin_tree_update(dir: &Path) -> Result<()> {
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(dir.join(TREE_DIRTY))?
        .sync_all()?;
    File::open(dir)?.sync_all()?;
    Ok(())
}

fn finish_tree_update(dir: &Path) -> Result<()> {
    match std::fs::remove_file(dir.join(TREE_DIRTY)) {
        Ok(()) => File::open(dir)?.sync_all()?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => (),
        Err(error) => return Err(error.into()),
    }
    Ok(())
}

fn save_tree(dir: &Path, identity: &Value, tree: &Tree) -> Result<()> {
    let members: Vec<Value> = tree
        .seen
        .iter()
        .map(|(pid, started)| json!([pid, started]))
        .collect();
    let value = json!({"version": 1, "machineId": identity["machineId"], "leaseId": identity["leaseId"],
        "bootId": identity["bootId"], "members": members,
        "truncated": tree.truncated, "observed": tree.observed});
    save(dir, TREE, &value)
}

impl Simulator {
    /// Validated before anything is spawned. The device set is always the storage's own
    /// `device-set` directory, so this process can never act on another device set.
    fn parse(value: &Value, dir: &Path, environment: &[(String, String)]) -> Result<Self> {
        let tool = value["tool"].as_array().ok_or("Missing simulator tool")?;
        let tool = tool
            .iter()
            .map(|part| part.as_str().map(str::to_owned).ok_or("Invalid tool"))
            .collect::<std::result::Result<Vec<_>, _>>()?;
        if tool.is_empty()
            || tool.len() > 4
            || !Path::new(&tool[0]).is_absolute()
            || tool
                .iter()
                .any(|part| part.is_empty() || part.contains('\0') || part.len() > 4096)
        {
            return Err("Invalid simulator tool".into());
        }
        let set = value["deviceSet"].as_str().ok_or("Missing device set")?;
        let expected = dir.join(DEVICE_SET);
        if private_directory(set)? != expected {
            return Err("The device set must be this assignment's own".into());
        }
        let udid = value["udid"].as_str().ok_or("Missing simulator identity")?;
        let device = device_directory(set, udid)?;
        let log = OpenOptions::new()
            .append(true)
            .create(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(dir.join("simulator.log"))
            .ok()
            .filter(|file| file.metadata().is_ok_and(|meta| meta.is_file()));
        Ok(Simulator {
            tool,
            set: set.to_owned(),
            udid: udid.to_owned(),
            environment: environment.to_vec(),
            cwd: dir.to_owned(),
            log,
            tree: Arc::new(Mutex::new(RecordedTree {
                tree: Tree::new(&device),
                dirty: false,
            })),
            sampled: Arc::new(Mutex::new(Sampled::default())),
            #[cfg(test)]
            watching: None,
            #[cfg(test)]
            startup_elapsed: Box::new(|booted| booted.elapsed()),
            #[cfg(test)]
            watch_tick: None,
            #[cfg(test)]
            group_stopped: None,
            #[cfg(test)]
            handoff_limit: INVENTORY_LIMIT,
            halted: Arc::new(AtomicBool::new(false)),
            inventory: Arc::new(inventory),
            boot: None,
            expected: false,
        })
    }
    fn tree(&self) -> MutexGuard<'_, RecordedTree> {
        self.tree.lock().unwrap_or_else(PoisonError::into_inner)
    }
    fn sampled(&self) -> Option<Sampled> {
        match self.sampled.try_lock() {
            Ok(sampled) => Some(*sampled),
            Err(TryLockError::Poisoned(error)) => Some(*error.into_inner()),
            Err(TryLockError::WouldBlock) => None,
        }
    }
    /// Runs `simctl --set <set> <arguments>` in its own process group, never longer than
    /// `limit`, calling `check` while it waits. A stop reason or the limit kills that group.
    /// Killing it does not stop what CoreSimulator already began on its behalf.
    fn run(
        &self,
        arguments: &[&str],
        limit: Duration,
        capture: u64,
        check: impl FnMut() -> Option<&'static str>,
    ) -> std::result::Result<(Option<i32>, Vec<u8>), Halt> {
        let mut command = Command::new(&self.tool[0]);
        command
            .args(&self.tool[1..])
            .args(["--set", &self.set])
            .args(arguments)
            .env_clear()
            .envs(self.environment.iter().map(|(k, v)| (k, v)))
            .current_dir(&self.cwd);
        let log = || {
            self.log
                .as_ref()
                .and_then(|log| log.try_clone().ok())
                .map_or_else(Stdio::null, Stdio::from)
        };
        command.stderr(log());
        if capture == 0 {
            command.stdout(log());
        }
        bounded(command, limit, capture, check)
    }
    /// CoreSimulator's own state for this device in its own set: `Shutdown`, `Booting`,
    /// `Booted` and so on, or `absent` when the set no longer lists the device. `None`
    /// means CoreSimulator did not answer, which is never read as shut down.
    fn state(&self) -> Option<String> {
        let listing = self.run(&["list", "devices", "--json"], STATE_LIMIT, 4 << 20, || {
            None
        });
        let Ok((Some(0), data)) = listing else {
            return None;
        };
        let value: Value = serde_json::from_slice(&data).ok()?;
        let mut found: Option<String> = None;
        for entries in value["devices"].as_object()?.values() {
            for entry in entries.as_array()? {
                let same = entry["udid"]
                    .as_str()
                    .is_some_and(|udid| udid.eq_ignore_ascii_case(&self.udid));
                if same && found.replace(entry["state"].as_str()?.to_owned()).is_some() {
                    return None;
                }
            }
        }
        Some(found.unwrap_or_else(|| "absent".to_owned()))
    }
    /// Before the first boot the device must be shut down and nothing of it may run.
    fn idle(&self) -> bool {
        self.state().as_deref() == Some("Shutdown")
            && (self.inventory)()
                .is_ok_and(|processes| self.tree().tree.alive(&processes, None).is_empty())
    }
    /// Collects inventories and saves them without blocking the watch. Once halted,
    /// the sampler finishes any inventory it already started and transfers ownership.
    fn sample(&self, dir: &Path, identity: &Value) -> io::Result<mpsc::Receiver<bool>> {
        let (dir, identity) = (dir.to_owned(), identity.clone());
        let (sampled, halted) = (Arc::clone(&self.sampled), Arc::clone(&self.halted));
        let (tree, inventory) = (Arc::clone(&self.tree), Arc::clone(&self.inventory));
        let mut record = self.tree().clone();
        let (finished, handoff) = mpsc::channel();
        std::thread::Builder::new().spawn(move || {
            let mut complete = true;
            let mut updating = false;
            while !halted.load(Ordering::SeqCst) {
                if !updating && begin_tree_update(&dir).is_err() {
                    sampled
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .failure = Some("record");
                    break;
                }
                if let Ok(processes) = inventory() {
                    complete = true;
                    let observed = if record.tree.observed {
                        record.observe(&processes);
                        true
                    } else {
                        let mut sampled = sampled.lock().unwrap_or_else(PoisonError::into_inner);
                        sampled.observed = record.detect_first_sighting(&processes, &dir);
                        sampled.observed
                    };
                    let latest = record.clone();
                    *tree.lock().unwrap_or_else(PoisonError::into_inner) = latest;
                    let rooted = processes
                        .iter()
                        .any(|p| !p.zombie && is_root(&p.command, &record.tree.device));
                    let saved = record.persist(&dir, &identity);
                    tree.lock().unwrap_or_else(PoisonError::into_inner).dirty = record.dirty;
                    let saved = saved && finish_tree_update(&dir).is_ok();
                    {
                        let mut sampled = sampled.lock().unwrap_or_else(PoisonError::into_inner);
                        if !saved {
                            sampled.failure = Some("record");
                            break;
                        }
                        updating = false;
                        sampled.progress = Some(Instant::now());
                        sampled.root_disappeared = observed && !rooted;
                    }
                } else {
                    complete = false;
                    updating = true;
                }
                let pause = if record.tree.observed {
                    SAMPLE_INTERVAL
                } else {
                    FAST_SAMPLE_INTERVAL
                };
                let until = Instant::now() + pause;
                while Instant::now() < until && !halted.load(Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_millis(50));
                }
            }
            let _ = finished.send(complete);
        })?;
        Ok(handoff)
    }

    fn check_sampler(
        &self,
        last_progress: &mut Instant,
    ) -> std::result::Result<Option<Sampled>, &'static str> {
        let sampled = self.sampled();
        if let Some(sampled) = sampled {
            if let Some(reason) = sampled.failure {
                return Err(reason);
            }
            if let Some(progress) = sampled.progress {
                *last_progress = progress;
            }
        }
        if last_progress.elapsed() >= SAMPLE_STALE {
            return Err("inventory-stale");
        }
        Ok(sampled)
    }

    /// Wait for the in-flight inventory and any write to finish before taking over.
    /// On timeout the last in-memory members are still useful for stopping, but the
    /// sampler may know about other members or still write its record to disk.
    fn stop_record(&self, handoff: Option<mpsc::Receiver<bool>>) -> (RecordedTree, bool) {
        let limit = INVENTORY_LIMIT;
        #[cfg(test)]
        let limit = limit.min(self.handoff_limit);
        let complete = handoff.is_none_or(|handoff| handoff.recv_timeout(limit) == Ok(true));
        let (record, available) = self.tree_snapshot();
        (record, complete && available)
    }

    fn tree_snapshot(&self) -> (RecordedTree, bool) {
        let deadline = Instant::now() + TREE_SNAPSHOT_LIMIT;
        loop {
            match self.tree.try_lock() {
                Ok(tree) => return (tree.clone(), true),
                Err(TryLockError::Poisoned(tree)) => return (tree.into_inner().clone(), false),
                Err(TryLockError::WouldBlock) => {
                    #[cfg(test)]
                    tests::snapshot_contended(&self.cwd);
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        return (
                            RecordedTree {
                                tree: Tree::new(&format!("{}/{}", self.set, self.udid)),
                                dirty: false,
                            },
                            false,
                        );
                    }
                    std::thread::sleep(remaining.min(TREE_SNAPSHOT_POLL));
                }
            }
        }
    }

    /// Asks CoreSimulator to boot the device, checking the deadline throughout. Returns the
    /// reason to stop, if the boot did not succeed. An interrupted boot may still complete:
    /// only the stop below establishes that it did not, or shuts it down when it does.
    fn boot(
        &mut self,
        mut check: impl FnMut() -> Option<&'static str>,
        last_progress: &mut Instant,
    ) -> Option<&'static str> {
        match self.run(&["boot", &self.udid], BOOT_LIMIT, 0, || {
            check().or_else(|| self.check_sampler(last_progress).err())
        }) {
            Ok((Some(0), _)) => {
                self.boot = Some(0);
                self.expected = true;
                None
            }
            Ok((status, _)) => {
                self.boot = status;
                self.expected |= status.is_none();
                Some("boot")
            }
            Err(Halt::Reason(reason)) => {
                self.expected = true;
                Some(reason)
            }
            Err(Halt::Limit) => {
                self.expected = true;
                Some("boot")
            }
            Err(Halt::Failed) => Some("boot"),
        }
    }
    /// Stops every member before killing any, so none can start another process between an
    /// inventory and its signal: a stopped process cannot fork. It repeats until an inventory
    /// shows no member that is not already stopped, then kills them. Every signal is sent
    /// only after that PID's start time was re-read immediately before it.
    fn force(&self, tree: &mut RecordedTree, complete: &mut bool) {
        let mut frozen: BTreeMap<i32, String> = BTreeMap::new();
        for _ in 0..FREEZE_PASSES {
            let Ok(processes) = (self.inventory)() else {
                *complete = false;
                break;
            };
            tree.observe(&processes);
            let alive = tree.tree.alive(&processes, None);
            let fresh: Vec<(i32, String)> = alive
                .into_iter()
                .filter(|(pid, started)| frozen.get(pid) != Some(started))
                .collect();
            if fresh.is_empty() {
                break;
            }
            for (pid, started) in fresh {
                if signal(pid, &started, libc::SIGSTOP) {
                    frozen.insert(pid, started);
                }
            }
        }
        for (pid, started) in &frozen {
            signal(*pid, started, libc::SIGKILL);
        }
    }
    /// Infallible, and it does not return on absence of evidence. It returns only after
    /// CoreSimulator has reported the device `Shutdown` (or gone from its set) and no tree
    /// member was seen, in every sample of a settling period. Until then it keeps asking
    /// CoreSimulator to shut the device down, keeps recording the members it sees, and kills
    /// those that outlive the grace. A boot that was interrupted, or that completes late, is
    /// therefore still shut down by this process, which holds its lock until then.
    fn stop(
        &mut self,
        dir: &Path,
        identity: &Value,
        handoff: Option<mpsc::Receiver<bool>>,
    ) -> TreeStop {
        let began = Instant::now();
        let (mut forced, mut shutdown) = (false, None);
        // When the shutdown was first asked, and when it was last asked. The grace before
        // members are killed runs from the first: a retry must never postpone the kill.
        let (mut asked, mut retried) = (None::<Instant>, None::<Instant>);
        let mut settled: Option<(Instant, u32)> = None;
        let udid = self.udid.clone();
        // Capture members before querying CoreSimulator and again before shutdown.
        // The sampler may be stalled, so neither step waits for its handoff.
        let (earlier, snapshot_available) = self.tree_snapshot();
        let before_state = (self.inventory)().ok();
        let state = self.state();
        let down = matches!(state.as_deref(), Some("Shutdown" | "absent"));
        self.expected |= state.is_some() && !down;
        let mut before_shutdown = None;
        if !down {
            before_shutdown = (self.inventory)().ok();
            let result = self.run(&["shutdown", &udid], SHUTDOWN_LIMIT, 0, || None);
            shutdown = result.ok().and_then(|(status, _)| status);
            asked = Some(Instant::now());
            retried = asked;
        }
        let (mut recorded, mut complete) = self.stop_record(handoff);
        complete &=
            snapshot_available && before_state.is_some() && (down || before_shutdown.is_some());
        for processes in [before_state, before_shutdown].into_iter().flatten() {
            let (changed, identities_agree) = recorded.tree.remember(&processes, &earlier.tree);
            complete &= identities_agree;
            recorded.dirty |= changed;
        }
        let device = loop {
            // First the inventory, so the last look happens while launchd_sim still parents
            // its tree. Members are recorded on every pass of the stop, not only before it.
            let alive = (self.inventory)().ok().map(|processes| {
                recorded.observe(&processes);
                recorded.tree.alive(&processes, None)
            });
            complete &= alive.is_some();
            let state = self.state();
            let down = matches!(state.as_deref(), Some("Shutdown" | "absent"));
            self.expected |= state.is_some() && !down;
            if !down && retried.is_none_or(|at| at.elapsed() >= SHUTDOWN_RETRY) {
                // A late boot can become visible to CoreSimulator after the inventory above.
                // Record its tree before shutdown can remove the parent.
                if let Ok(processes) = (self.inventory)() {
                    recorded.observe(&processes);
                } else {
                    complete = false;
                }
                let result = self.run(&["shutdown", &udid], SHUTDOWN_LIMIT, 0, || None);
                shutdown = result.ok().and_then(|(status, _)| status);
                retried = Some(Instant::now());
                asked.get_or_insert(Instant::now());
            }
            let quiet = alive.as_ref().is_some_and(Vec::is_empty);
            if alive.is_some() && !quiet && asked.unwrap_or(began).elapsed() >= TREE_GRACE {
                forced = true;
                self.force(&mut recorded, &mut complete);
            }
            // `down` and `quiet` were read before any shutdown or kill of this pass, so a
            // pass that had to act never counts towards the settling period.
            if down && quiet {
                let (since, samples) = settled.get_or_insert((Instant::now(), 0));
                *samples += 1;
                if since.elapsed() >= SETTLE && *samples >= SETTLE_SAMPLES {
                    break (state.unwrap_or_default(), since.elapsed().as_secs_f64());
                }
            } else {
                settled = None;
            }
            std::thread::sleep(SETTLE_INTERVAL);
        };
        // An unaccounted sampler may still be writing. Leave its recovery hold intact.
        let committed = complete && recorded.persist(dir, identity);
        let absent = committed
            && !recorded.tree.truncated
            && (recorded.tree.observed || !self.expected)
            && finish_tree_update(dir).is_ok()
            && std::fs::remove_file(dir.join(TREE_PENDING)).is_ok();
        TreeStop {
            absent,
            observed: recorded.tree.observed,
            forced,
            shutdown,
            device: device.0,
            settled: device.1,
        }
    }
}

/// The lease's own device directory. The identity is used exactly as CoreSimulator printed
/// it, because that is the directory name.
fn device_directory(set: &str, udid: &str) -> Result<String> {
    uuid(&json!({ "id": udid.to_ascii_lowercase() }), "id")?;
    Ok(format!("{set}/{udid}"))
}

/// What the process table shows of a leased simulator, for a host whose supervisor is
/// gone or whose receipt it re-checks. `tree` is `absent` when no member is present,
/// `present` when one is, and `unknown` when the record lost members. `observed` says
/// whether the device's own `launchd_sim` was ever seen: an absent tree that was never
/// observed is not evidence that a booted simulator stopped. One bounded inventory; it
/// never signals anything.
pub fn simulator_status(path: &str, set: &str, udid: &str) -> Result<Value> {
    let dir = PathBuf::from(path);
    if !dir.is_absolute() || Path::new(set) != dir.join(DEVICE_SET) {
        return Err("The device set must be this assignment's own".into());
    }
    let device = device_directory(set, udid)?;
    for marker in [TREE_PENDING, TREE_DIRTY] {
        match std::fs::symlink_metadata(dir.join(marker)) {
            Ok(_) => return Ok(json!({"version": 1, "tree": "unknown", "observed": false})),
            Err(error) if error.kind() == io::ErrorKind::NotFound => (),
            Err(error) => return Err(error.into()),
        }
    }
    let tree = parse_tree(&device, read_bounded(&dir, TREE)?.as_ref())?;
    Ok(tree_status(&tree, &inventory()?, false))
}

fn parse_tree(device: &str, record: Option<&Value>) -> Result<Tree> {
    let mut tree = Tree::new(device);
    if let Some(record) = record {
        if record["version"] != 1 {
            return Err("Unsupported tree record".into());
        }
        tree.truncated = record["truncated"] != false;
        tree.observed = record["observed"] == true;
        for member in record["members"].as_array().ok_or("Invalid tree record")? {
            let pid = member[0]
                .as_i64()
                .filter(|pid| *pid > 1 && *pid <= i32::MAX as i64)
                .ok_or("Invalid tree member")?;
            let started = member[1].as_str().ok_or("Invalid tree member")?;
            tree.seen.insert(pid as i32, started.to_owned());
        }
    }
    Ok(tree)
}

fn tree_status(tree: &Tree, processes: &[Process], recovering: bool) -> Value {
    let alive = tree.alive(processes, None);
    let observed = tree.observed
        || processes
            .iter()
            .any(|p| !p.zombie && is_root(&p.command, &tree.device));
    let state = if tree.truncated {
        "unknown"
    } else if alive.is_empty() {
        "absent"
    } else {
        "present"
    };
    let mut result = json!({"version": 1, "tree": state, "observed": observed});
    if recovering {
        result["recovering"] = json!(true);
    }
    result
}

/// The runner supplies CoreSimulator state and the settling period. This helper
/// holds the supervisor lock across recovery observations and marker changes.
pub fn simulator_recovery(
    path: &str,
    set: &str,
    udid: &str,
    finish: bool,
    elapsed: fn() -> Result<f64>,
) -> Result<Value> {
    recover_tree(path, set, udid, finish, boot_session, inventory, elapsed)
}

fn recover_tree(
    path: &str,
    set: &str,
    udid: &str,
    finish: bool,
    session: impl FnOnce() -> Result<String>,
    inventory: impl FnOnce() -> Result<Vec<Process>>,
    elapsed: impl FnOnce() -> Result<f64>,
) -> Result<Value> {
    let dir = private_directory(path)?;
    if Path::new(set) != dir.join(DEVICE_SET) {
        return Err("The device set must be this assignment's own".into());
    }
    let device = device_directory(set, udid)?;
    let unknown = || json!({"version": 1, "tree": "unknown", "observed": false});
    if !finish
        && dir
            .join(TREE_PENDING)
            .symlink_metadata()
            .is_err_and(|e| e.kind() == io::ErrorKind::NotFound)
    {
        return simulator_status(path, set, udid);
    }
    let Some(supervisor) = read_bounded(&dir, SUPERVISOR)? else {
        return Ok(unknown());
    };
    let identity = Identity::parse(&supervisor)?;
    let session = session()?;
    let Some(auth) = read_bounded(&dir, AUTHORIZATION)? else {
        return Ok(unknown());
    };
    if !authorization(&auth, &identity, &session)?.fenced {
        return Ok(unknown());
    }
    let file = lock_file(&dir, false)?;
    if !try_lock(&file)? {
        return Ok(unknown());
    }
    let _lock = LifetimeLock(file);
    if dir
        .join(TREE_PENDING)
        .symlink_metadata()
        .is_err_and(|error| error.kind() == io::ErrorKind::NotFound)
    {
        if finish {
            return Err("Recovery marker is missing".into());
        }
        let tree = parse_tree(&device, read_bounded(&dir, TREE)?.as_ref())?;
        return Ok(tree_status(&tree, &inventory()?, false));
    }
    if !dir
        .join(TREE_DIRTY)
        .symlink_metadata()
        .is_err_and(|error| error.kind() == io::ErrorKind::NotFound)
        || read_bounded(&dir, STOPPED)?.is_some()
    {
        return Ok(unknown());
    }
    if supervisor["bootSessionID"] != session
        || supervisor["simulator"]["deviceSet"] != set
        || supervisor["simulator"]["udid"] != udid
    {
        return Ok(unknown());
    }
    let Some(pgid) = supervisor["childPid"]
        .as_i64()
        .and_then(|pid| i32::try_from(pid).ok())
        .filter(|pid| *pid > 1)
    else {
        return Ok(unknown());
    };
    let Some(record) = read_bounded(&dir, TREE)? else {
        return Ok(unknown());
    };
    if Identity::parse(&record)? != identity {
        return Ok(unknown());
    }
    let mut tree = parse_tree(&device, Some(&record))?;
    if tree.truncated || !tree.observed {
        return Ok(unknown());
    }
    let witness = read_bounded(&dir, TREE_RECOVERY)?;
    let identity = identity.record();
    if let Some(witness) = &witness {
        if witness != &identity {
            return Ok(unknown());
        }
    }
    // This observation may discover a descendant that will be unidentifiable
    // if a later sample sees it reparented. Leave the guard on interruption.
    begin_tree_update(&dir)?;
    let processes = inventory()?;
    if witness.is_none() {
        // Teardown can discard an uncommitted snapshot after the companion stops.
        // Establish that this supervisor was lost before that point while the
        // companion and an identifiable root are still visible.
        let binding =
            format!(" --udid {udid} --device-set-path {set} --grpc-domain-sock {path}/idb.sock ");
        let companion_live = processes.iter().any(|p| {
            p.pid == pgid
                && p.pgid == pgid
                && !p.zombie
                && format!("{} ", p.command).contains(&binding)
        });
        let root_live = processes
            .iter()
            .any(|p| !p.zombie && is_root(&p.command, &device));
        if finish || !companion_live || !root_live {
            finish_tree_update(&dir)?;
            return Ok(unknown());
        }
    }
    let (_, changed) = tree.observe(&processes, None);
    if changed {
        save_tree(&dir, &identity, &tree)?;
    }
    if witness.is_none() {
        save(&dir, TREE_RECOVERY, &identity)?;
    }
    finish_tree_update(&dir)?;
    let result = tree_status(&tree, &processes, !finish);
    if finish {
        let observation = read_bounded(&dir, STOP_OBSERVATION)?.unwrap_or(Value::Null);
        let now = elapsed()?;
        let settled = observation["version"] == 1
            && observation["bootSessionID"] == supervisor["bootSessionID"]
            && observation["bootId"] == supervisor["bootId"]
            && observation["samples"]
                .as_u64()
                .is_some_and(|samples| samples >= 3)
            && observation["since"]
                .as_f64()
                .is_some_and(|since| since >= 0.0 && now - since >= SETTLE.as_secs_f64());
        let group_absent = (unsafe { libc::kill(-pgid, 0) }) < 0
            && io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH);
        if !settled || result["tree"] != "absent" || !group_absent {
            return Ok(unknown());
        }
        std::fs::remove_file(dir.join(TREE_PENDING))?;
        File::open(&dir)?.sync_all()?;
    }
    Ok(result)
}

/// Everything validated before anything is spawned. Holding it holds the lifetime lock.
pub struct Prepared {
    dir: PathBuf,
    identity: Identity,
    session: String,
    current: Authorization,
    command: Command,
    log: File,
    started: f64,
    simulator: Option<Simulator>,
    _lock: LifetimeLock,
}

/// Validates one launch request and takes the storage's lifetime lock. Any error here
/// means nothing was spawned; the caller reports it with the dedicated `REFUSED` code.
pub fn prepare(path: &str, request: &Value, elapsed: fn() -> Result<f64>) -> Result<Prepared> {
    let dir = private_directory(path)?;
    if request["version"] != 1 {
        return Err("Unsupported launch request".into());
    }
    let identity = Identity::parse(request)?;
    let lock = lock_file(&dir, true)?;
    // A runner's status probe holds the lock only for an instant; a live supervisor never lets go.
    let deadline = Instant::now() + Duration::from_secs(2);
    while !try_lock(&lock)? {
        if Instant::now() >= deadline {
            return Err("Another supervisor owns this assignment".into());
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let lock = LifetimeLock(lock);
    for name in [
        SUPERVISOR,
        FENCED,
        STOPPED,
        TREE,
        TREE_PENDING,
        TREE_DIRTY,
        TREE_RECOVERY,
    ] {
        if std::fs::symlink_metadata(dir.join(name)).is_ok() {
            return Err("A supervised launch already used this assignment".into());
        }
    }
    let executable = request["executable"].as_str().ok_or("Missing executable")?;
    let cwd = request["cwd"].as_str().ok_or("Missing working directory")?;
    if !Path::new(executable).is_absolute() || !Path::new(cwd).is_absolute() {
        return Err("Launch paths must be absolute".into());
    }
    let args = request["args"].as_array().ok_or("Missing args")?;
    let env = request["env"].as_object().ok_or("Missing environment")?;
    if args.len() > 100 || env.len() > 256 {
        return Err("Launch request exceeds its envelope".into());
    }
    let session = boot_session()?;
    let current = authorization(
        &read_bounded(&dir, AUTHORIZATION)?.ok_or("Authorization is missing")?,
        &identity,
        &session,
    )?;
    // The only clock sample before spawn: nothing after spawn may fail early.
    let started = elapsed()?;
    if current.fenced || started >= current.deadline {
        return Err("Authorization has already ended".into());
    }
    let mut command = Command::new(executable);
    for arg in args {
        let arg = arg.as_str().ok_or("Invalid argument")?;
        if arg.contains('\0') || arg.len() > 16384 {
            return Err("Invalid argument".into());
        }
        command.arg(arg);
    }
    command.env_clear();
    let mut environment = Vec::with_capacity(env.len());
    for (key, value) in env {
        let value = value.as_str().ok_or("Invalid environment")?;
        if key.is_empty() || key.contains(['=', '\0']) || value.contains('\0') {
            return Err("Invalid environment".into());
        }
        command.env(key, value);
        environment.push((key.to_owned(), value.to_owned()));
    }
    command
        .current_dir(cwd)
        .stdin(Stdio::null())
        .process_group(0);
    let simulator = match request.get("simulator") {
        Some(value) => Some(Simulator::parse(value, &dir, &environment)?),
        None => None,
    };
    if simulator.is_some() && matches!(identity.owner, Owner::Warm(_)) {
        return Err("Only Android emulators can run under a warm hold".into());
    }
    // The supervised child is the emulator, or a leased simulator's control companion.
    let log = OpenOptions::new()
        .append(true)
        .create(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(dir.join(if simulator.is_some() {
            "companion.log"
        } else {
            "emulator.log"
        }))?;
    if !log.metadata()?.is_file() {
        return Err("Emulator log must be regular".into());
    }
    Ok(Prepared {
        dir,
        identity,
        session,
        current,
        command,
        log,
        started,
        simulator,
        _lock: lock,
    })
}

/// Copies the emulator's output into its log up to `LOG_LIMIT`, then drains and drops it.
fn copy_capped(mut reader: io::PipeReader, mut log: File) {
    let mut written = log.metadata().map(|m| m.len()).unwrap_or(LOG_LIMIT);
    let mut buffer = [0u8; 16384];
    let mut truncated = false;
    loop {
        let count = match reader.read(&mut buffer) {
            Ok(0) => return,
            Ok(count) => count,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => return,
        };
        if written < LOG_LIMIT {
            let take = count.min((LOG_LIMIT - written) as usize);
            if log.write_all(&buffer[..take]).is_ok() {
                written += take as u64;
            }
        } else if !truncated {
            truncated = true;
            let _ = log.write_all(b"\n[canaveral: emulator log truncated at its size limit]\n");
        }
    }
}

/// Spawns the prepared emulator and owns it until the whole group is gone. Returns the
/// process exit code: `REFUSED` only when nothing was spawned, 0 after a written stop
/// receipt, 1 when the group was stopped but its receipt could not be written. Every
/// path after spawn ends in the infallible group stop.
pub fn run(prepared: Prepared, elapsed: fn() -> Result<f64>, announce: impl FnOnce(&Value)) -> i32 {
    let Prepared {
        dir,
        identity,
        session,
        current,
        mut command,
        log,
        started,
        mut simulator,
        _lock,
    } = prepared;
    if TERMINATE.load(Ordering::SeqCst) {
        return REFUSED;
    }
    // A device that CoreSimulator does not report as shut down, or that already has
    // processes, was not left by this launch: refuse it. This also refuses a host whose
    // CoreSimulator does not answer, which could never prove a stop later.
    if simulator.as_ref().is_some_and(|sim| !sim.idle()) {
        return REFUSED;
    }
    let Ok((reader, writer)) = io::pipe() else {
        return REFUSED;
    };
    let Ok(stderr) = writer.try_clone() else {
        return REFUSED;
    };
    if simulator.is_some() && mark_tree_pending(&dir).is_err() {
        return REFUSED;
    }
    let child = match command.stdout(writer).stderr(stderr).spawn() {
        Ok(child) => child,
        // std reaps a child whose exec failed before returning the error.
        Err(_) => {
            if simulator.is_some() {
                rollback_tree_pending(&dir);
            }
            return REFUSED;
        }
    };
    // Drop the parent's pipe writers so the copier ends with the group.
    drop(command);
    // Thread creation can fail after the child exists; a failed copier must not skip the group stop,
    // so it only loses the log (the reader is dropped and the child sees a closed pipe on write).
    let _ = std::thread::Builder::new().spawn(move || copy_capped(reader, log));
    let pid = child.id();
    let mut group = Group {
        child,
        pgid: pid as i32,
    };
    let launch = Launch {
        session: &session,
        pid,
        started,
        simulator: simulator
            .as_ref()
            .map(|sim| json!({"deviceSet": sim.set, "udid": sim.udid})),
    };
    let mut state = Watch {
        dir: &dir,
        identity,
        launch: &launch,
        current,
        elapsed,
    };
    let mut handoff = None;
    let reason = match save(&dir, SUPERVISOR, &launch.record(&state.identity)) {
        Ok(()) => {
            announce(&json!({"supervisorPid": std::process::id(), "childPid": pid}));
            // The simulator boots only after the record exists, so a host that lost this
            // process always finds the device set it has to prove stopped. Sampling starts
            // before the boot, so a tree that appears during a slow boot is recorded.
            match simulator.as_mut() {
                Some(sim) => {
                    let mut last_progress = Instant::now();
                    match sim.sample(&dir, &state.identity.record()) {
                        Ok(sampler) => {
                            handoff = Some(sampler);
                            match sim.boot(|| state.check(&group), &mut last_progress) {
                                Some(reason) => reason,
                                None => watch(&mut state, &group, Some((sim, last_progress))),
                            }
                        }
                        Err(_) => "inventory",
                    }
                }
                None => watch(&mut state, &group, None),
            }
        }
        Err(_) => "record",
    };
    if reason != "exited" || simulator.is_some() {
        let mut fence = state.identity.record();
        fence["reason"] = json!(reason);
        if let Some(sim) = &simulator {
            sim.halted.store(true, Ordering::SeqCst);
            let dir = dir.clone();
            // Close admission at the runner without making the native stop wait for disk.
            let _ = std::thread::Builder::new().spawn(move || {
                let _ = save(&dir, FENCED, &fence);
            });
        } else {
            let _ = save(&dir, FENCED, &fence);
        }
    }
    let status = group.stop(Duration::from_secs(5));
    #[cfg(test)]
    if let Some(acknowledge) = simulator
        .as_ref()
        .and_then(|sim| sim.group_stopped.as_ref())
    {
        acknowledge();
    }
    // The receipt names the owner at the stop: the lease after an adoption, the hold before it.
    let mut receipt = launch.record(&state.identity);
    receipt["reason"] = json!(reason);
    receipt["groupAbsent"] = json!(true);
    receipt["exitStatus"] = json!(status);
    if let Some(sim) = simulator.as_mut() {
        // Never exits while the device may still boot or a member of its tree may survive.
        let stopped = sim.stop(&dir, &state.identity.record(), handoff);
        receipt["simulator"] = json!({"deviceSet": sim.set, "udid": sim.udid});
        receipt["deviceState"] = json!(stopped.device);
        receipt["settledSeconds"] = json!(stopped.settled);
        receipt["treeAbsent"] = json!(stopped.absent);
        receipt["treeObserved"] = json!(stopped.observed);
        receipt["treeForced"] = json!(stopped.forced);
        receipt["bootStatus"] = json!(sim.boot);
        receipt["shutdownStatus"] = json!(stopped.shutdown);
    }
    // The lifetime lock is released only after the receipt, when `_lock` drops.
    if save(&dir, STOPPED, &receipt).is_ok() {
        0
    } else {
        1
    }
}

/// `lease-supervise <dir>` with one JSON launch request on stdin. Returns the exit code.
pub fn supervise(path: &str, elapsed: fn() -> Result<f64>) -> i32 {
    let read = || -> Result<Value> {
        let mut line = Vec::new();
        io::stdin()
            .lock()
            .take(1_048_577)
            .read_until(b'\n', &mut line)?;
        if line.len() > 1_048_576 || line.last() != Some(&b'\n') {
            return Err("Launch request exceeds its envelope".into());
        }
        Ok(serde_json::from_slice(&line)?)
    };
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_IGN);
        libc::signal(libc::SIGHUP, libc::SIG_IGN);
        libc::signal(libc::SIGTERM, terminate as *const () as libc::sighandler_t);
        libc::signal(libc::SIGINT, terminate as *const () as libc::sighandler_t);
    }
    let prepared = match read().and_then(|request| prepare(path, &request, elapsed)) {
        Ok(prepared) => prepared,
        Err(_) => return REFUSED,
    };
    run(prepared, elapsed, |line| {
        // The host reads this one line; afterwards nothing is written to its pipe.
        let mut out = io::stdout().lock();
        let _ = writeln!(out, "{line}");
        let _ = out.flush();
        drop(out);
        if let Ok(null) = CString::new("/dev/null") {
            let fd = unsafe { libc::open(null.as_ptr(), libc::O_RDWR) };
            if fd >= 0 {
                unsafe {
                    libc::dup2(fd, 0);
                    libc::dup2(fd, 1);
                    libc::dup2(fd, 2);
                    libc::close(fd);
                }
            }
        }
    })
}

/// The launch facts that never change, for the supervisor record and the stop receipt.
struct Launch<'a> {
    session: &'a str,
    pid: u32,
    started: f64,
    simulator: Option<Value>,
}
impl Launch<'_> {
    fn record(&self, identity: &Identity) -> Value {
        let mut value = identity.record();
        value["bootSessionID"] = json!(self.session);
        value["supervisorPid"] = json!(std::process::id());
        value["childPid"] = json!(self.pid);
        value["startedAt"] = json!(self.started);
        if let Some(simulator) = &self.simulator {
            value["simulator"] = simulator.clone();
        }
        value
    }
}

/// The authorization this process enforces, re-read on every supervision tick.
struct Watch<'a> {
    dir: &'a Path,
    identity: Identity,
    launch: &'a Launch<'a>,
    current: Authorization,
    elapsed: fn() -> Result<f64>,
}

impl Watch<'_> {
    /// One tick: the reason to stop now, if any.
    fn check(&mut self, group: &Group) -> Option<&'static str> {
        match group.exited() {
            Ok(true) => return Some("exited"),
            Ok(false) => {}
            Err(_) => return Some("process"),
        }
        if TERMINATE.load(Ordering::SeqCst) {
            return Some("signal");
        }
        let Ok(now) = (self.elapsed)() else {
            return Some("clock");
        };
        let next = match read_bounded(self.dir, AUTHORIZATION) {
            Ok(Some(value)) => match published(&value, &self.identity, self.launch.session) {
                Ok(next) => next,
                Err(_) => return Some("authorization"),
            },
            _ => return Some("authorization"),
        };
        if next.owner != self.identity.owner {
            // The only accepted owner change: a lease adopting this still-current warm hold.
            if !adoptable(&self.identity, &self.current, &next, now) {
                return Some("authorization");
            }
            let Owner::Warm(hold) = self.identity.owner.clone() else {
                return Some("authorization");
            };
            let adopted = Identity {
                owner: next.owner.clone(),
                adopted_from: Some(hold),
                ..self.identity.clone()
            };
            // The durable record is the adoption's commit point and the host's only proof of
            // it. If it cannot be written the device is stopped, never handed to the lease.
            if save(self.dir, SUPERVISOR, &self.launch.record(&adopted)).is_err() {
                return Some("record");
            }
            self.identity = adopted;
            self.current = next.terms;
            return None;
        }
        self.current = match self.identity.owner {
            Owner::Lease(_) => advance(&self.current, &next.terms, now),
            Owner::Warm(_) => hold(&self.current, &next.terms),
        };
        if self.current.fenced {
            return Some("fenced");
        }
        if now >= self.current.deadline {
            return Some("expired");
        }
        None
    }
}

fn watch(
    state: &mut Watch,
    group: &Group,
    mut simulator: Option<(&Simulator, Instant)>,
) -> &'static str {
    let booted = Instant::now();
    #[cfg(test)]
    let mut pause_after_empty = simulator.and_then(|(sim, _)| sim.watching.as_ref());
    loop {
        std::thread::sleep(Duration::from_millis(100));
        if let Some(reason) = state.check(group) {
            return reason;
        }
        let Some((sim, last_progress)) = simulator.as_mut() else {
            continue;
        };
        // Read the clock first. An empty snapshot taken before the cutoff cannot decide
        // that the startup window expired.
        #[cfg(not(test))]
        let startup_elapsed = booted.elapsed() >= START_WINDOW;
        #[cfg(test)]
        let startup_elapsed = (sim.startup_elapsed)(booted) >= START_WINDOW;
        // A sighting under publication can postpone the startup decision, never a fence
        // check. A sampler that stops making progress also ends the lease.
        let sampled = match sim.check_sampler(last_progress) {
            Ok(sampled) => sampled,
            Err(reason) => return reason,
        };
        let Some(sampled) = sampled else {
            #[cfg(test)]
            if startup_elapsed {
                if let Some(watching) = &sim.watching {
                    let _ = watching.send(tests::WatchProgress::StartupObservationPending);
                }
            }
            continue;
        };
        if sampled.root_disappeared {
            return "exited";
        }
        #[cfg(test)]
        if let Some(acknowledge) = &sim.watch_tick {
            acknowledge();
        }
        #[cfg(test)]
        if !sampled.observed {
            if let Some(watching) = pause_after_empty.take() {
                let (resume, paused) = mpsc::channel();
                let _ = watching.send(tests::WatchProgress::AfterUnobservedSnapshot { resume });
                let _ = paused.recv();
            }
        }
        if startup_elapsed && !sampled.observed {
            // CoreSimulator accepted the boot, yet its launchd_sim never appeared in the
            // process table. The stop of such a simulator cannot be proven, so the lease ends.
            #[cfg(test)]
            if let Some(watching) = &sim.watching {
                let _ = watching.send(tests::WatchProgress::StartupUnobserved);
            }
            return "unobserved";
        }
        #[cfg(test)]
        if startup_elapsed {
            if let Some(watching) = &sim.watching {
                let _ = watching.send(tests::WatchProgress::PastStartupWindow);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use std::sync::mpsc;
    use std::sync::OnceLock;

    #[derive(Debug)]
    pub(super) enum WatchProgress {
        AfterUnobservedSnapshot { resume: mpsc::Sender<()> },
        PastStartupWindow,
        StartupObservationPending,
        StartupUnobserved,
    }

    type SavePause = (mpsc::Sender<()>, mpsc::Receiver<()>);
    pub(super) static MARKER_WRITES_BLOCKED: Mutex<std::collections::BTreeSet<PathBuf>> =
        Mutex::new(std::collections::BTreeSet::new());
    pub(super) static MARKER_SYNCS_BLOCKED: Mutex<std::collections::BTreeSet<PathBuf>> =
        Mutex::new(std::collections::BTreeSet::new());
    static TREE_SAVE_PAUSES: Mutex<BTreeMap<PathBuf, SavePause>> = Mutex::new(BTreeMap::new());
    static FENCE_SAVE_PAUSES: Mutex<BTreeMap<PathBuf, SavePause>> = Mutex::new(BTreeMap::new());
    static SIGHTING_PAUSES: Mutex<BTreeMap<PathBuf, SavePause>> = Mutex::new(BTreeMap::new());
    static SNAPSHOT_CONTENTIONS: Mutex<BTreeMap<PathBuf, mpsc::Sender<()>>> =
        Mutex::new(BTreeMap::new());

    pub(super) fn before_tree_sync(dir: &Path) {
        let pause = TREE_SAVE_PAUSES.lock().unwrap().remove(dir);
        if let Some((entered, release)) = pause {
            let _ = entered.send(());
            let _ = release.recv();
        }
    }

    pub(super) fn after_sighting_detection(dir: &Path) {
        let pause = SIGHTING_PAUSES.lock().unwrap().remove(dir);
        if let Some((entered, release)) = pause {
            let _ = entered.send(());
            let _ = release.recv();
        }
    }

    pub(super) fn snapshot_contended(dir: &Path) {
        if let Some(entered) = SNAPSHOT_CONTENTIONS.lock().unwrap().remove(dir) {
            let _ = entered.send(());
        }
    }

    pub(super) fn before_fence_sync(dir: &Path) {
        let pause = FENCE_SAVE_PAUSES.lock().unwrap().remove(dir);
        if let Some((entered, release)) = pause {
            let _ = entered.send(());
            let _ = release.recv();
        }
    }
    const MACHINE: &str = "11111111-1111-4111-8111-111111111111";
    const LEASE: &str = "22222222-2222-4222-8222-222222222222";
    const BOOT: &str = "33333333-3333-4333-8333-333333333333";
    const HOLD: &str = "77777777-7777-4777-8777-777777777777";
    fn auth(revision: u64, deadline: f64, fenced: bool) -> Authorization {
        Authorization {
            revision,
            deadline,
            fenced,
        }
    }
    fn identity(owner: Owner) -> Identity {
        Identity {
            machine: MACHINE.into(),
            boot: BOOT.into(),
            owner,
            adopted_from: None,
        }
    }
    #[test]
    fn renewal_needs_a_newer_revision_before_expiry() {
        let current = auth(2, 100.0, false);
        assert_eq!(
            advance(&current, &auth(3, 200.0, false), 50.0).deadline,
            200.0
        );
        assert_eq!(
            advance(&current, &auth(2, 200.0, false), 50.0).deadline,
            100.0
        );
        assert_eq!(
            advance(&current, &auth(2, 80.0, false), 50.0).deadline,
            80.0
        );
        assert_eq!(
            advance(&current, &auth(1, 300.0, false), 50.0).deadline,
            100.0
        );
        assert_eq!(
            advance(&current, &auth(3, 300.0, false), 100.0).deadline,
            100.0
        );
        assert!(advance(&current, &auth(1, 300.0, true), 50.0).fenced);
        assert!(advance(&auth(2, 100.0, true), &auth(3, 300.0, false), 50.0).fenced);
    }
    #[test]
    fn a_warm_hold_is_never_extended_by_any_revision() {
        let current = auth(1, 100.0, false);
        // A lease would accept this renewal; a hold does not.
        assert_eq!(
            advance(&current, &auth(2, 500.0, false), 50.0).deadline,
            500.0
        );
        assert_eq!(
            hold(&current, &auth(2, 500.0, false)),
            auth(1, 100.0, false)
        );
        assert_eq!(hold(&current, &auth(1, 500.0, false)).deadline, 100.0);
        // It can only be shortened or fenced, and a fence stays.
        assert_eq!(hold(&current, &auth(9, 40.0, false)).deadline, 40.0);
        assert!(hold(&current, &auth(1, 100.0, true)).fenced);
        assert!(hold(&auth(1, 100.0, true), &auth(2, 500.0, false)).fenced);
    }
    #[test]
    fn authorization_binds_assignment_owner_and_boot() {
        let owner = identity(Owner::Lease(LEASE.into()));
        let session = "44444444-4444-4444-8444-444444444444";
        let value = json!({"version": 1, "machineId": MACHINE, "leaseId": LEASE, "bootId": BOOT,
            "bootSessionID": session, "revision": 1, "deadline": 10.5, "fenced": false});
        assert_eq!(
            authorization(&value, &owner, session).unwrap(),
            auth(1, 10.5, false)
        );
        assert!(authorization(&value, &owner, "55555555-5555-4555-8555-555555555555").is_err());
        let mut other = value.clone();
        other["leaseId"] = json!("66666666-6666-4666-8666-666666666666");
        assert!(authorization(&other, &owner, session).is_err());
        other = value.clone();
        other["deadline"] = json!(-1.0);
        assert!(authorization(&other, &owner, session).is_err());
        // A warm hold is not a lease: neither owner accepts the other's authorization, and a
        // record that names both, or neither, is refused outright.
        let mut warm = value.clone();
        warm.as_object_mut().unwrap().remove("leaseId");
        warm["warmId"] = json!(HOLD);
        assert!(authorization(&warm, &owner, session).is_err());
        let hold = identity(Owner::Warm(HOLD.into()));
        assert_eq!(
            authorization(&warm, &hold, session).unwrap(),
            auth(1, 10.5, false)
        );
        assert!(authorization(&value, &hold, session).is_err());
        let mut both = value.clone();
        both["warmId"] = json!(HOLD);
        assert!(published(&both, &hold, session).is_err());
        let mut neither = value.clone();
        neither.as_object_mut().unwrap().remove("leaseId");
        assert!(published(&neither, &hold, session).is_err());
    }
    #[test]
    fn only_a_current_warm_hold_is_adopted_and_only_by_a_lease_that_names_it() {
        let hold = identity(Owner::Warm(HOLD.into()));
        let current = auth(1, 100.0, false);
        let claim = |from: Option<&str>, deadline: f64, fenced: bool| Published {
            owner: Owner::Lease(LEASE.into()),
            adopted_from: from.map(str::to_owned),
            terms: auth(3, deadline, fenced),
        };
        assert!(adoptable(
            &hold,
            &current,
            &claim(Some(HOLD), 500.0, false),
            50.0
        ));
        // First seen at or after the hold's deadline, or on a fenced hold: refused.
        assert!(!adoptable(
            &hold,
            &current,
            &claim(Some(HOLD), 500.0, false),
            100.0
        ));
        assert!(!adoptable(
            &hold,
            &auth(1, 100.0, true),
            &claim(Some(HOLD), 500.0, false),
            50.0
        ));
        // The lease's own terms must be current too.
        assert!(!adoptable(
            &hold,
            &current,
            &claim(Some(HOLD), 40.0, false),
            50.0
        ));
        assert!(!adoptable(
            &hold,
            &current,
            &claim(Some(HOLD), 500.0, true),
            50.0
        ));
        // A lease that names another hold, or none, never takes this device.
        assert!(!adoptable(
            &hold,
            &current,
            &claim(Some(LEASE), 500.0, false),
            50.0
        ));
        assert!(!adoptable(
            &hold,
            &current,
            &claim(None, 500.0, false),
            50.0
        ));
        // A warm hold never passes to another warm hold, and a lease is never adopted.
        let other_hold = Published {
            owner: Owner::Warm(LEASE.into()),
            adopted_from: Some(HOLD.into()),
            terms: auth(3, 500.0, false),
        };
        assert!(!adoptable(&hold, &current, &other_hold, 50.0));
        let leased = identity(Owner::Lease(MACHINE.into()));
        assert!(!adoptable(
            &leased,
            &current,
            &claim(Some(HOLD), 500.0, false),
            50.0
        ));
    }
    #[test]
    fn boot_session_is_a_uuid() {
        assert_eq!(boot_session().unwrap().len(), 36);
    }

    // Test clocks: a fixed origin, one that fails on every call after the first, and real
    // elapsed time for deadlines that must pass.
    fn clock() -> Result<f64> {
        Ok(1000.0)
    }
    static FAILING_CALLS: AtomicUsize = AtomicUsize::new(0);
    fn failing_clock() -> Result<f64> {
        if FAILING_CALLS.fetch_add(1, Ordering::SeqCst) == 0 {
            Ok(1000.0)
        } else {
            Err("clock lost".into())
        }
    }
    fn real_clock() -> Result<f64> {
        static START: OnceLock<Instant> = OnceLock::new();
        Ok(1000.0 + START.get_or_init(Instant::now).elapsed().as_secs_f64())
    }

    /// Drive authorization time at the supervisor's clock reads. At the next read, the
    /// previous tick has processed its authorization and finished any durable write.
    struct ClockSteps {
        reads: mpsc::Receiver<()>,
        times: mpsc::Sender<f64>,
    }

    impl ClockSteps {
        fn start(prepared: Prepared) -> (std::thread::JoinHandle<i32>, Self) {
            type Clock = (mpsc::Sender<()>, mpsc::Receiver<f64>);
            thread_local! {
                static CLOCK: std::cell::OnceCell<Clock> = const { std::cell::OnceCell::new() };
            }
            fn next_time() -> Result<f64> {
                CLOCK.with(|state| {
                    let (reads, times) = state.get().unwrap();
                    reads.send(())?;
                    Ok(times.recv()?)
                })
            }
            let (request, reads) = mpsc::channel();
            let (times, response) = mpsc::channel();
            let worker = std::thread::spawn(move || {
                CLOCK.with(|state| state.set((request, response)).unwrap());
                run(prepared, next_time, |_| {})
            });
            let clock = Self { reads, times };
            clock.wait_for_read();
            (worker, clock)
        }

        fn wait_for_read(&self) {
            self.reads
                .recv_timeout(Duration::from_secs(20))
                .expect("the running supervisor requested a clock sample");
        }

        fn step(&self, now: f64) {
            self.times.send(now).unwrap();
            self.wait_for_read();
        }

        // Closing the channel also stops a broken supervisor via the error path if it
        // unexpectedly asks for another sample instead of stopping on this tick.
        fn finish(self, now: f64) {
            self.times.send(now).unwrap();
        }
    }
    fn storage(name: &str) -> PathBuf {
        // The clock alone can repeat between parallel tests (microsecond
        // resolution on macOS), so a per-process counter keeps names unique.
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "lease-supervisor-{name}-{}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&dir).unwrap();
        std::fs::set_permissions(&dir, std::os::unix::fs::PermissionsExt::from_mode(0o700))
            .unwrap();
        std::fs::canonicalize(dir).unwrap()
    }
    /// Publishes an authorization for `owner` and returns the matching launch request.
    fn publish(dir: &Path, owner: (&str, &str), revision: u64, deadline: f64, fenced: bool) {
        let mut value = json!({"version": 1, "machineId": MACHINE, "bootId": BOOT,
            "bootSessionID": boot_session().unwrap(), "revision": revision, "deadline": deadline, "fenced": fenced});
        value[owner.0] = json!(owner.1);
        save(dir, AUTHORIZATION, &value).unwrap();
    }
    fn launch(dir: &Path, owner: (&str, &str)) -> Value {
        let mut value = json!({"version": 1, "machineId": MACHINE, "bootId": BOOT, "executable": "/bin/sh",
            "args": ["-c", "sleep 30 & sleep 30"], "env": {}, "cwd": dir.to_str().unwrap()});
        value[owner.0] = json!(owner.1);
        value
    }
    fn request(dir: &Path, deadline: f64, fenced: bool) -> Value {
        publish(dir, ("leaseId", LEASE), 1, deadline, fenced);
        launch(dir, ("leaseId", LEASE))
    }
    fn group_alive(pgid: i32) -> bool {
        unsafe { libc::kill(-pgid, 0) == 0 }
    }
    fn wait_for(what: &str, check: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(20);
        while !check() {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    fn record(dir: &Path, name: &str) -> Value {
        read_bounded(dir, name).unwrap().unwrap()
    }

    #[test]
    fn a_clock_failure_after_spawn_still_stops_the_whole_group() {
        let dir = storage("clock");
        let launch = request(&dir, 5000.0, false);
        let prepared = prepare(dir.to_str().unwrap(), &launch, failing_clock).unwrap();
        let mut spawned = None;
        let code = run(prepared, failing_clock, |line| {
            spawned = line["childPid"].as_i64();
        });
        let pid = spawned.expect("the emulator was spawned") as i32;
        assert_eq!(code, 0);
        assert!(!group_alive(pid));
        let stopped = read_bounded(&dir, STOPPED).unwrap().unwrap();
        assert_eq!(stopped["reason"], "clock");
        assert_eq!(stopped["groupAbsent"], true);
        assert_eq!(
            read_bounded(&dir, FENCED).unwrap().unwrap()["reason"],
            "clock"
        );
        assert_eq!(status(dir.to_str().unwrap()).unwrap(), "free");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn ended_authorization_is_refused_before_anything_spawns() {
        let dir = storage("refused");
        for (deadline, fenced) in [(999.0, false), (5000.0, true)] {
            let launch = request(&dir, deadline, fenced);
            assert!(prepare(dir.to_str().unwrap(), &launch, clock).is_err());
            assert!(!dir.join(SUPERVISOR).exists());
        }
        // A launch must name exactly one owner, and its authorization must be that owner's.
        publish(&dir, ("leaseId", LEASE), 1, 5000.0, false);
        let mut both = launch(&dir, ("leaseId", LEASE));
        both["warmId"] = json!(HOLD);
        assert!(prepare(dir.to_str().unwrap(), &both, clock).is_err());
        assert!(prepare(
            dir.to_str().unwrap(),
            &launch(&dir, ("warmId", HOLD)),
            clock
        )
        .is_err());
        assert!(!dir.join(SUPERVISOR).exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn the_lifetime_lock_is_held_until_the_stop_receipt_and_excludes_a_second_supervisor() {
        let dir = storage("lock");
        let path = dir.to_str().unwrap().to_owned();
        assert_eq!(status(&path).unwrap(), "absent");
        let launch = request(&dir, 5000.0, false);
        let prepared = prepare(&path, &launch, clock).unwrap();
        assert_eq!(status(&path).unwrap(), "held");
        let worker = std::thread::spawn(move || run(prepared, clock, |_| {}));
        while !dir.join(SUPERVISOR).exists() {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(status(&path).unwrap(), "held");
        // A second supervisor for the same storage is refused while the first lives.
        assert!(prepare(&path, &launch, clock).is_err());
        request(&dir, 5000.0, true);
        assert_eq!(worker.join().unwrap(), 0);
        assert!(dir.join(STOPPED).exists());
        assert_eq!(status(&path).unwrap(), "free");
        // Even with the lock free, a used assignment is never launched again.
        request(&dir, 5000.0, false);
        assert!(prepare(&path, &launch, clock).is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }

    // A stand-in CoreSimulator for one device. `simctl list` reports the device's state,
    // `boot` starts a stand-in `launchd_sim` that is named and argued like the real one,
    // with one child that names nothing, and `shutdown` stops it. Neither process is a
    // child of the supervisor. Like CoreSimulator, `list` reports a device whose
    // launchd_sim is gone as shut down, and `shutdown` fails for a device that is not booted.
    const UDID: &str = "5A0E2F31-5B7C-4D8E-9F01-23456789ABCD";
    const IOS_BOOT: &str = r#""$dir/launchd_sim" "$set/$udid/data/launchd_bootstrap.plist" >/dev/null 2>&1 & echo $! > "$pid"; echo Booted > "$state""#;
    // The client blocks, as it does while CoreSimulator boots; the test plays the service.
    const BLOCKED_BOOT: &str = r#"echo requested > "$set/$udid.requested"; sleep 600"#;
    // A simulator whose processes do not name their device: the premise does not hold.
    const UNNAMED_BOOT: &str =
        r#""$dir/quiet_sim" >/dev/null 2>&1 & echo $! > "$pid"; echo Booted > "$state""#;
    const GRACEFUL: &str = r#"running || exit 1; p=$(cat "$pid"); kill -TERM "$p"; while kill -0 "$p" 2>/dev/null; do sleep 0.1; done; echo Shutdown > "$state""#;
    struct Stand {
        dir: PathBuf,
        set: PathBuf,
        path: String,
        launch: Value,
    }
    impl Stand {
        fn set(&self) -> &str {
            self.set.to_str().unwrap()
        }
        fn device(&self) -> PathBuf {
            self.set.join(UDID)
        }
        fn state(&self, state: &str) {
            let temporary = self.set.join(format!("{UDID}.state.tmp"));
            std::fs::write(&temporary, format!("{state}\n")).unwrap();
            std::fs::rename(temporary, self.set.join(format!("{UDID}.state"))).unwrap();
        }
        fn stopped(&self) -> Value {
            read_bounded(&self.dir, STOPPED).unwrap().unwrap()
        }
        fn status(&self) -> Value {
            simulator_status(&self.path, self.set(), UDID).unwrap()
        }
        /// Plays CoreSimulator completing a boot: the device's launchd_sim appears, started
        /// by this process and not by the supervisor or its `simctl` client.
        fn appear(&self) -> i32 {
            let mut root = Command::new(self.dir.join("launchd_sim"))
                .arg(self.device().join("data/launchd_bootstrap.plist"))
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap();
            let pid = root.id() as i32;
            std::fs::write(self.set.join(format!("{UDID}.pid")), pid.to_string()).unwrap();
            // Collected as soon as it exits, as launchd collects a real launchd_sim.
            std::thread::spawn(move || root.wait());
            self.state("Booted");
            pid
        }
        fn remove(self) {
            std::fs::remove_dir_all(self.dir).unwrap();
        }
    }
    fn simulated(name: &str, boot: &str, shutdown: &str) -> Stand {
        let dir = storage(name);
        let set = dir.join(DEVICE_SET);
        std::fs::create_dir_all(set.join(UDID).join("data")).unwrap();
        let mode = std::os::unix::fs::PermissionsExt::from_mode;
        std::fs::set_permissions(&set, mode(0o700)).unwrap();
        let script = |name: &str, body: String| {
            std::fs::write(dir.join(name), body).unwrap();
            std::fs::set_permissions(dir.join(name), mode(0o755)).unwrap();
        };
        script(
            "launchd_sim",
            "#!/bin/sh\ntrap 'kill $child; exit 0' TERM\nsleep 300 & child=$!\necho $child > \"$1.child\"\nwait\n".into(),
        );
        script(
            "quiet_sim",
            "#!/bin/sh\ntrap 'kill $child; exit 0' TERM\nsleep 300 & child=$!\nwait\n".into(),
        );
        script(
            "simctl",
            format!(
                r#"#!/bin/sh
dir='{dir}'; set="$2"; verb="$3"; udid={UDID}; state="$set/$udid.state"; pid="$set/$udid.pid"
running() {{ [ -s "$pid" ] && kill -0 "$(cat "$pid")" 2>/dev/null; }}
case "$verb" in
  list)
    s=$(cat "$state")
    if [ "$s" = Booted ] && ! running; then s=Shutdown; fi
    printf '{{"devices":{{"com.apple.CoreSimulator.SimRuntime.iOS-27-0":[{{"udid":"%s","state":"%s"}}]}}}}' "$udid" "$s" ;;
  boot) {boot} ;;
  shutdown) {shutdown} ;;
  *) exit 2 ;;
esac
"#,
                dir = dir.to_str().unwrap()
            ),
        );
        let mut launch = request(&dir, 5000.0, false);
        launch["simulator"] = json!({"tool": [dir.join("simctl").to_str().unwrap()], "deviceSet": set.to_str().unwrap(), "udid": UDID});
        let stand = Stand {
            path: dir.to_str().unwrap().to_owned(),
            dir,
            set,
            launch,
        };
        stand.state("Shutdown");
        stand
    }
    fn until(what: &str, seconds: u64, mut done: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(seconds);
        while !done() {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    fn number(path: PathBuf) -> i32 {
        let mut value = None;
        until("a recorded process", 10, || {
            value = std::fs::read_to_string(&path)
                .ok()
                .and_then(|text| text.trim().parse().ok());
            value.is_some()
        });
        value.unwrap()
    }
    fn process_alive(pid: i32) -> bool {
        inventory()
            .unwrap()
            .iter()
            .any(|p| p.pid == pid && !p.zombie)
    }
    /// A process that only mentions the device, as an operator's `tail` or a shell would.
    /// It waits on its own input, so it has no child and keeps its command line.
    fn mention(stand: &Stand) -> std::process::Child {
        Command::new("/bin/sh")
            .args(["-c", "read line; :"])
            .arg(stand.device().join("data/system.log"))
            .stdin(Stdio::piped())
            .spawn()
            .unwrap()
    }
    /// Boots under the real supervisor loop and returns the stand-in root and its child,
    /// once the tree record holds both.
    fn booted(
        stand: &Stand,
        announced: std::sync::mpsc::Sender<i64>,
    ) -> (std::thread::JoinHandle<i32>, i32, i32) {
        let mut prepared = prepare(&stand.path, &stand.launch, clock).unwrap();
        let (ready, observed) = mpsc::sync_channel(1);
        let dir = stand.dir.clone();
        let root_pid = stand.set.join(format!("{UDID}.pid"));
        let child_pid = stand.device().join("data/launchd_bootstrap.plist.child");
        prepared.simulator.as_mut().unwrap().watch_tick = Some(Box::new(move || {
            let pid = |file: &Path| {
                std::fs::read_to_string(file)
                    .ok()?
                    .trim()
                    .parse::<i32>()
                    .ok()
            };
            let Some((root, child)) = pid(&root_pid).zip(pid(&child_pid)) else {
                return;
            };
            let Ok(Some(tree)) = read_bounded(&dir, TREE) else {
                return;
            };
            if tree["observed"] == true
                && tree["members"].as_array().is_some_and(|members| {
                    members.len() == 2
                        && [root, child]
                            .iter()
                            .all(|pid| members.iter().any(|entry| entry[0] == *pid))
                })
            {
                let _ = ready.try_send((root, child));
            }
        }));
        let worker = std::thread::spawn(move || {
            run(prepared, clock, |line| {
                let _ = announced.send(line["childPid"].as_i64().unwrap());
            })
        });
        match observed.recv_timeout(Duration::from_secs(20)) {
            Ok((root, child)) => (worker, root, child),
            Err(error) => {
                request(&stand.dir, 5000.0, true);
                worker.join().unwrap();
                panic!("the supervisor did not observe the booted simulator tree: {error}; stop receipt: {:?}", read_bounded(&stand.dir, STOPPED));
            }
        }
    }

    #[test]
    fn a_leased_simulator_is_booted_then_shut_down_and_its_stop_rests_on_settled_evidence() {
        let stand = simulated("simulator", IOS_BOOT, GRACEFUL);
        assert_eq!(
            stand.status(),
            json!({"version": 1, "tree": "absent", "observed": false})
        );
        let mut bystander = mention(&stand);
        let (sender, receiver) = std::sync::mpsc::channel();
        let (worker, root, child) = booted(&stand, sender);
        let companion = receiver.recv().unwrap() as i32;
        assert!(process_alive(root) && process_alive(child) && group_alive(companion));
        let record = read_bounded(&stand.dir, SUPERVISOR).unwrap().unwrap();
        assert_eq!(record["simulator"]["udid"], UDID);
        assert_eq!(record["childPid"], companion);
        assert_eq!(
            stand.status(),
            json!({"version": 1, "tree": "unknown", "observed": false})
        );
        assert_eq!(status(&stand.path).unwrap(), "held");
        // The fence: the companion's group and the simulator's tree both stop.
        let fenced = Instant::now();
        request(&stand.dir, 5000.0, true);
        assert_eq!(worker.join().unwrap(), 0);
        let stopped = stand.stopped();
        assert_eq!(stopped["reason"], "fenced");
        assert_eq!(stopped["groupAbsent"], true);
        assert_eq!(stopped["treeAbsent"], true);
        assert_eq!(stopped["treeObserved"], true);
        assert_eq!(stopped["treeForced"], false);
        assert_eq!(stopped["deviceState"], "Shutdown");
        assert_eq!(stopped["bootStatus"], 0);
        assert_eq!(stopped["shutdownStatus"], 0);
        assert_eq!(stopped["simulator"]["deviceSet"], stand.set());
        // The receipt waited for the device to stay shut down, not for one empty inventory.
        assert!(stopped["settledSeconds"].as_f64().unwrap() >= SETTLE.as_secs_f64());
        assert!(fenced.elapsed() >= SETTLE);
        assert!(!process_alive(root) && !process_alive(child) && !group_alive(companion));
        assert_eq!(status(&stand.path).unwrap(), "free");
        assert_eq!(
            stand.status(),
            json!({"version": 1, "tree": "absent", "observed": true})
        );
        // A process that only mentioned the device was never a member and never signalled.
        assert!(bystander.try_wait().unwrap().is_none());
        bystander.kill().unwrap();
        bystander.wait().unwrap();
        // A used assignment is never booted again.
        request(&stand.dir, 5000.0, false);
        assert!(prepare(&stand.path, &stand.launch, clock).is_err());
        stand.remove();
    }

    #[test]
    fn a_tree_member_that_outlives_the_simulator_is_still_found_and_stopped() {
        // The shutdown kills only the root: its child is reparented and names nothing.
        let stand = simulated(
            "orphan",
            IOS_BOOT,
            r#"kill -KILL "$(cat "$pid")"; echo Shutdown > "$state""#,
        );
        let (sender, _receiver) = std::sync::mpsc::channel();
        let (worker, root, child) = booted(&stand, sender);
        request(&stand.dir, 5000.0, true);
        assert_eq!(worker.join().unwrap(), 0);
        let stopped = stand.stopped();
        assert_eq!(stopped["treeAbsent"], true);
        assert_eq!(stopped["treeForced"], true);
        assert_eq!(stopped["deviceState"], "Shutdown");
        assert!(!process_alive(root) && !process_alive(child));
        stand.remove();
    }

    #[test]
    fn a_failed_shutdown_command_never_leaves_the_tree_running_and_spares_bystanders() {
        let stand = simulated("stuck", IOS_BOOT, "exit 1");
        let mut bystander = mention(&stand);
        let (sender, _receiver) = std::sync::mpsc::channel();
        let (worker, root, child) = booted(&stand, sender);
        request(&stand.dir, 5000.0, true);
        assert_eq!(worker.join().unwrap(), 0);
        let stopped = stand.stopped();
        assert_eq!(stopped["shutdownStatus"], 1);
        assert_eq!(stopped["treeForced"], true);
        assert_eq!(stopped["treeAbsent"], true);
        assert_eq!(stopped["deviceState"], "Shutdown");
        assert!(!process_alive(root) && !process_alive(child));
        // The forced path signalled the simulator's own tree only.
        assert!(bystander.try_wait().unwrap().is_none());
        bystander.kill().unwrap();
        bystander.wait().unwrap();
        stand.remove();
    }

    #[test]
    fn a_simulator_that_stops_by_itself_ends_the_lease_with_a_receipt() {
        let stand = simulated("gone", IOS_BOOT, GRACEFUL);
        let (sender, receiver) = std::sync::mpsc::channel();
        let (worker, root, _child) = booted(&stand, sender);
        let companion = receiver.recv().unwrap() as i32;
        unsafe { libc::kill(root, libc::SIGTERM) };
        assert_eq!(worker.join().unwrap(), 0);
        let stopped = stand.stopped();
        assert_eq!(stopped["reason"], "exited");
        assert_eq!(stopped["treeAbsent"], true);
        assert_eq!(stopped["deviceState"], "Shutdown");
        // Access ends while the shutdown is still being proven.
        assert_eq!(
            read_bounded(&stand.dir, FENCED).unwrap().unwrap()["reason"],
            "exited"
        );
        assert!(!group_alive(companion));
        stand.remove();
    }

    #[test]
    fn a_boot_that_coresimulator_refuses_ends_in_the_stop_and_its_receipt() {
        let stand = simulated("boot", "exit 1", GRACEFUL);
        let prepared = prepare(&stand.path, &stand.launch, clock).unwrap();
        let mut spawned = None;
        assert_eq!(
            run(prepared, clock, |line| spawned = line["childPid"].as_i64()),
            0
        );
        let stopped = stand.stopped();
        assert_eq!(stopped["reason"], "boot");
        assert_eq!(stopped["bootStatus"], 1);
        // The device never left Shutdown, so no tree was expected and none was seen.
        assert_eq!(stopped["deviceState"], "Shutdown");
        assert_eq!(stopped["treeObserved"], false);
        assert_eq!(stopped["treeAbsent"], true);
        assert!(stopped["settledSeconds"].as_f64().unwrap() >= SETTLE.as_secs_f64());
        assert!(!group_alive(
            spawned.expect("the companion was spawned") as i32
        ));
        assert_eq!(status(&stand.path).unwrap(), "free");
        stand.remove();
    }

    /// Runs the supervisor against a boot whose client blocks, fences it while the boot is
    /// in flight and returns once the supervisor has killed that client.
    fn interrupted(stand: &Stand) -> std::thread::JoinHandle<i32> {
        let prepared = prepare(&stand.path, &stand.launch, clock).unwrap();
        run_interrupted(stand, prepared)
    }

    fn run_interrupted(stand: &Stand, prepared: Prepared) -> std::thread::JoinHandle<i32> {
        let worker = std::thread::spawn(move || run(prepared, clock, |_| {}));
        until("the boot request", 10, || {
            stand.set.join(format!("{UDID}.requested")).exists()
        });
        request(&stand.dir, 5000.0, true);
        until("the fence", 10, || stand.dir.join(FENCED).exists());
        worker
    }

    #[test]
    fn an_interrupted_boot_that_completes_late_is_shut_down_before_any_receipt() {
        // CoreSimulator still reports Shutdown and the process table is empty for a while
        // after the client was killed. Only the settling period covers this window.
        let stand = simulated("late", BLOCKED_BOOT, GRACEFUL);
        let worker = interrupted(&stand);
        std::thread::sleep(Duration::from_millis(2500));
        assert!(!stand.dir.join(STOPPED).exists(), "no receipt on absence");
        assert_eq!(status(&stand.path).unwrap(), "held");
        let root = stand.appear();
        let child = number(stand.device().join("data/launchd_bootstrap.plist.child"));
        assert_eq!(worker.join().unwrap(), 0);
        let stopped = stand.stopped();
        assert_eq!(stopped["reason"], "fenced");
        assert_eq!(stopped["bootStatus"], Value::Null);
        // The late simulator was observed, shut down by this supervisor and proven gone.
        assert_eq!(stopped["treeObserved"], true);
        assert_eq!(stopped["shutdownStatus"], 0);
        assert_eq!(stopped["deviceState"], "Shutdown");
        assert_eq!(stopped["treeAbsent"], true);
        assert!(!process_alive(root) && !process_alive(child));
        assert_eq!(status(&stand.path).unwrap(), "free");
        stand.remove();
    }

    #[test]
    fn an_interrupted_boot_without_an_observed_tree_keeps_cleanup_unproven() {
        let stand = simulated("interrupted", BLOCKED_BOOT, GRACEFUL);
        let worker = interrupted(&stand);
        assert_eq!(worker.join().unwrap(), 0);
        let stopped = stand.stopped();
        assert_eq!(stopped["reason"], "fenced");
        assert_eq!(stopped["bootStatus"], Value::Null);
        assert_eq!(stopped["deviceState"], "Shutdown");
        assert_eq!(stopped["treeObserved"], false);
        assert_eq!(stopped["treeAbsent"], false);
        stand.remove();
    }

    #[test]
    fn a_device_that_is_still_booting_holds_the_supervisor_however_long_its_tree_is_absent() {
        // CoreSimulator reports Booting with no process yet, for longer than the settling
        // period. An empty process table is not evidence while the device is not shut down.
        let stand = simulated(
            "booting",
            BLOCKED_BOOT,
            &format!(r#"[ -e "$dir/root-observed" ] || exit 1; {GRACEFUL}"#),
        );
        let mut prepared = prepare(&stand.path, &stand.launch, clock).unwrap();
        let device = stand.device().to_str().unwrap().to_owned();
        let observed = stand.dir.join("root-observed");
        // A shutdown request already in flight can otherwise catch the root as it
        // appears, before any inventory has had a chance to record it.
        prepared.simulator.as_mut().unwrap().inventory = Arc::new(move || {
            let processes = inventory()?;
            if processes
                .iter()
                .any(|p| !p.zombie && is_root(&p.command, &device))
            {
                std::fs::write(&observed, [])?;
            }
            Ok(processes)
        });
        let worker = run_interrupted(&stand, prepared);
        stand.state("Booting");
        std::thread::sleep(SETTLE + Duration::from_millis(1500));
        assert!(
            !stand.dir.join(STOPPED).exists(),
            "no receipt while booting"
        );
        assert_eq!(status(&stand.path).unwrap(), "held");
        let root = stand.appear();
        assert_eq!(worker.join().unwrap(), 0);
        let stopped = stand.stopped();
        assert_eq!(stopped["treeObserved"], true);
        assert_eq!(stopped["deviceState"], "Shutdown");
        assert_eq!(stopped["treeAbsent"], true);
        assert!(!process_alive(root));
        stand.remove();
    }

    #[test]
    fn a_booted_simulator_whose_tree_is_never_observed_is_reported_unproven_not_absent() {
        // CoreSimulator accepts the boot and reports Booted, but nothing in the process
        // table is the device's launchd_sim: the premise of the proof does not hold.
        let stand = simulated("unnamed", UNNAMED_BOOT, GRACEFUL);
        let mut prepared = prepare(&stand.path, &stand.launch, clock).unwrap();
        prepared.simulator.as_mut().unwrap().startup_elapsed = Box::new(|_| START_WINDOW);
        let worker = std::thread::spawn(move || run(prepared, clock, |_| {}));
        let quiet = number(stand.set.join(format!("{UDID}.pid")));
        assert_eq!(worker.join().unwrap(), 0);
        let stopped = stand.stopped();
        // The lease ends by itself: a simulator whose stop cannot be proven does not run on.
        assert_eq!(stopped["reason"], "unobserved");
        assert_eq!(stopped["bootStatus"], 0);
        assert_eq!(stopped["deviceState"], "Shutdown");
        assert_eq!(stopped["treeObserved"], false);
        assert_eq!(stopped["treeAbsent"], false);
        assert_eq!(
            stand.status(),
            json!({"version": 1, "tree": "unknown", "observed": false})
        );
        assert!(!process_alive(quiet), "the graceful shutdown still ran");
        stand.remove();
    }

    fn wait_for_recorded_tree(stand: &Stand) {
        until("the recorded tree", 10, || {
            read_bounded(&stand.dir, TREE)
                .is_ok_and(|tree| tree.is_some_and(|tree| tree["observed"] == true))
        });
    }

    const WATCHDOG: Duration = Duration::from_secs(10);

    type StopPause = (mpsc::Receiver<()>, mpsc::Sender<()>);

    fn pause_after_group_stop(sim: &mut Simulator) -> StopPause {
        let (stopped, wait) = mpsc::channel();
        let (resume, paused) = mpsc::channel();
        sim.group_stopped = Some(Box::new(move || {
            let _ = stopped.send(());
            let _ = paused.recv_timeout(WATCHDOG);
        }));
        (wait, resume)
    }

    fn await_group_stop(stand: &Stand, (stopped, resume): StopPause) -> mpsc::Sender<()> {
        stopped
            .recv_timeout(WATCHDOG)
            .expect("companion group did not stop");
        let companion = record(&stand.dir, SUPERVISOR)["childPid"].as_i64().unwrap() as i32;
        assert!(!group_alive(companion));
        assert_eq!(status(&stand.path).unwrap(), "held");
        assert!(stand.dir.join(TREE_PENDING).exists());
        assert!(!stand.dir.join(STOPPED).exists());
        resume
    }

    fn startup_clock(sim: &mut Simulator) -> Arc<AtomicBool> {
        let past_cutoff = Arc::new(AtomicBool::new(false));
        let clock = Arc::clone(&past_cutoff);
        sim.startup_elapsed = Box::new(move |_| {
            if clock.load(Ordering::SeqCst) {
                START_WINDOW
            } else {
                Duration::ZERO
            }
        });
        past_cutoff
    }

    fn pause_tree_save(dir: &Path) -> (mpsc::Receiver<()>, mpsc::Sender<()>) {
        let (entered, waiting) = mpsc::channel();
        let (release, paused) = mpsc::channel();
        TREE_SAVE_PAUSES
            .lock()
            .unwrap()
            .insert(dir.to_owned(), (entered, paused));
        (waiting, release)
    }

    #[test]
    fn a_fence_accounts_for_an_inventory_captured_before_the_parent_exited() {
        stop_with_inventory_in_flight(false);
    }

    #[test]
    fn an_unaccounted_inventory_keeps_the_stop_unproven() {
        stop_with_inventory_in_flight(true);
    }

    fn stop_with_inventory_in_flight(timeout: bool) {
        let stand = simulated("inventory-handoff", "touch boot-ran", GRACEFUL);
        let mut prepared = prepare(&stand.path, &stand.launch, clock).unwrap();
        let sim = prepared.simulator.as_mut().unwrap();
        let (entered, waiting) = mpsc::channel();
        let (release, paused) = mpsc::channel();
        let (teardown_sampled, teardown_waiting) = mpsc::sync_channel(1);
        let capture = Arc::new(AtomicBool::new(false));
        let group_gone = pause_after_group_stop(sim);
        if timeout {
            sim.handoff_limit = Duration::ZERO;
        }
        sim.inventory = {
            let capture = Arc::clone(&capture);
            let dir = stand.dir.clone();
            let supervisor = OnceLock::new();
            let paused = Mutex::new(Some(paused));
            Arc::new(move || {
                let current = std::thread::current().id();
                supervisor.get_or_init(|| current);
                let mut processes = inventory()?;
                if supervisor.get() == Some(&current) {
                    if capture.load(Ordering::SeqCst) {
                        let _ = teardown_sampled.try_send(());
                    }
                } else {
                    let device = dir.join(DEVICE_SET).join(UDID);
                    let root = processes
                        .iter()
                        .find(|p| !p.zombie && is_root(&p.command, device.to_str().unwrap()))
                        .map(|p| p.pid);
                    if capture.load(Ordering::SeqCst) {
                        let child = std::fs::read_to_string(
                            device.join("data/launchd_bootstrap.plist.child"),
                        )
                        .ok()
                        .and_then(|value| value.trim().parse::<i32>().ok());
                        if let (Some(child), Some(paused)) = (child, paused.lock().unwrap().take())
                        {
                            assert!(processes
                                .iter()
                                .any(|p| { p.pid == child && !p.zombie && Some(p.ppid) == root }));
                            entered.send(())?;
                            paused.recv_timeout(WATCHDOG)?;
                        }
                    } else {
                        processes.retain(|p| Some(p.ppid) != root);
                    }
                }
                Ok(processes)
            })
        };
        let worker = std::thread::spawn(move || run(prepared, clock, |_| {}));
        until("the boot client to run", 10, || {
            stand.dir.join("boot-ran").exists()
        });
        // Wait for preflight to finish before introducing a tree into the device set.
        let root = stand.appear();
        let child = number(stand.device().join("data/launchd_bootstrap.plist.child"));
        wait_for_recorded_tree(&stand);
        assert_eq!(
            record(&stand.dir, TREE)["members"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        capture.store(true, Ordering::SeqCst);
        waiting.recv_timeout(WATCHDOG).unwrap();
        request(&stand.dir, 5000.0, true);
        let continue_stop = await_group_stop(&stand, group_gone);
        assert_eq!(unsafe { libc::kill(root, libc::SIGKILL) }, 0);
        until(
            "the parent to be reaped and the orphan to be reparented",
            10,
            || {
                let processes = inventory().unwrap();
                !processes.iter().any(|p| p.pid == root)
                    && processes
                        .iter()
                        .any(|p| p.pid == child && !p.zombie && p.ppid != root)
            },
        );
        continue_stop.send(()).unwrap();
        if !timeout {
            // Hold the sampler until teardown has taken its initial tree snapshot
            // and inventoried the now-parentless tree. Publication can then finish
            // within the handoff, without racing the initial snapshot.
            teardown_waiting.recv_timeout(WATCHDOG).unwrap();
            release.send(()).unwrap();
        }
        if timeout {
            until("the unproven receipt", 10, || {
                stand.dir.join(STOPPED).exists()
            });
            let _ = release.send(());
        }
        assert_eq!(worker.join().unwrap(), 0);
        let stopped = stand.stopped();
        let orphan_alive = process_alive(child);
        if orphan_alive {
            unsafe { libc::kill(child, libc::SIGKILL) };
        }
        assert_eq!(stopped["reason"], "fenced");
        assert_eq!(stopped["treeObserved"], true);
        assert_eq!(stopped["treeAbsent"], !timeout, "stop receipt: {stopped}");
        assert_eq!(orphan_alive, timeout);
        assert_eq!(stand.dir.join(TREE_PENDING).exists(), timeout);
        if timeout {
            assert_eq!(stand.status()["tree"], "unknown");
        } else {
            assert_eq!(stopped["treeForced"], true);
        }
        stand.remove();
    }

    #[test]
    fn a_stalled_tree_save_never_delays_companion_revocation() {
        let stand = simulated("stalled-record", ":", GRACEFUL);
        let (worker, release, _progress, group_gone) =
            pause_first_tree_save(&stand, false, Duration::ZERO);
        request(&stand.dir, 5000.0, true);
        await_group_stop(&stand, group_gone).send(()).unwrap();
        until("the unproven receipt with a stalled save", 10, || {
            stand.dir.join(STOPPED).exists()
        });
        assert_eq!(worker.join().unwrap(), 0);
        let stopped = stand.stopped();
        assert_eq!(stopped["reason"], "fenced");
        assert_eq!(stopped["deviceState"], "Shutdown");
        assert_eq!(stopped["treeObserved"], true);
        assert_eq!(stopped["treeAbsent"], false);
        assert_eq!(stand.status()["tree"], "unknown");
        stand.remove();
        drop(release);
    }

    #[test]
    fn a_tree_observed_before_the_startup_cutoff_counts_while_its_save_is_stalled() {
        let stand = simulated("stalled-startup-record", ":", GRACEFUL);
        let (worker, release, progress, group_gone) =
            pause_first_tree_save(&stand, true, INVENTORY_LIMIT);
        assert!(matches!(
            progress.recv_timeout(WATCHDOG),
            Ok(WatchProgress::PastStartupWindow)
        ));
        request(&stand.dir, 5000.0, true);
        await_group_stop(&stand, group_gone).send(()).unwrap();
        release.send(()).unwrap();
        assert_eq!(worker.join().unwrap(), 0);
        assert_eq!(stand.stopped()["reason"], "fenced");
        assert_eq!(stand.stopped()["treeAbsent"], true);
        stand.remove();
    }

    #[test]
    fn a_root_sighting_in_progress_prevents_a_startup_timeout() {
        let stand = simulated("startup-sighting", ":", GRACEFUL);
        let mut prepared = prepare(&stand.path, &stand.launch, clock).unwrap();
        let sim = prepared.simulator.as_mut().unwrap();
        let (watching, progress) = mpsc::channel();
        sim.watching = Some(watching);
        let past_cutoff = startup_clock(sim);
        let group_gone = pause_after_group_stop(sim);
        let (entered, waiting) = mpsc::channel();
        let (release, paused) = mpsc::channel();
        SIGHTING_PAUSES
            .lock()
            .unwrap()
            .insert(stand.dir.clone(), (entered, paused));
        let worker = std::thread::spawn(move || run(prepared, clock, |_| {}));
        let WatchProgress::AfterUnobservedSnapshot { resume } =
            progress.recv_timeout(WATCHDOG).unwrap()
        else {
            panic!("expected the watch to start");
        };
        stand.appear();
        waiting.recv_timeout(WATCHDOG).unwrap();
        past_cutoff.store(true, Ordering::SeqCst);
        resume.send(()).unwrap();
        let decision = progress.recv_timeout(WATCHDOG).unwrap();
        let deferred = matches!(decision, WatchProgress::StartupObservationPending);
        release.send(()).unwrap();
        if deferred {
            loop {
                match progress.recv_timeout(WATCHDOG).unwrap() {
                    WatchProgress::StartupObservationPending => continue,
                    WatchProgress::PastStartupWindow => break,
                    _ => panic!("unexpected watch progress"),
                }
            }
            assert!(!stand.dir.join(FENCED).exists());
            request(&stand.dir, 5000.0, true);
        }
        await_group_stop(&stand, group_gone).send(()).unwrap();
        assert_eq!(worker.join().unwrap(), 0);
        let stopped = stand.stopped();
        stand.remove();
        assert!(
            deferred,
            "expected the watch to defer the startup decision, got {decision:?}, stop reason {}",
            stopped["reason"]
        );
        assert_eq!(stopped["reason"], "fenced");
        assert_eq!(stopped["treeAbsent"], true);
    }

    #[test]
    fn a_contended_teardown_snapshot_still_allows_a_proven_stop() {
        let stand = simulated("contended-teardown", IOS_BOOT, GRACEFUL);
        let mut prepared = prepare(&stand.path, &stand.launch, clock).unwrap();
        let sim = prepared.simulator.as_mut().unwrap();
        let tree = Arc::clone(&sim.tree);
        let group_gone = pause_after_group_stop(sim);
        let (entered, waiting) = mpsc::channel();
        SNAPSHOT_CONTENTIONS
            .lock()
            .unwrap()
            .insert(stand.dir.clone(), entered);
        let worker = std::thread::spawn(move || run(prepared, clock, |_| {}));
        wait_for_recorded_tree(&stand);
        request(&stand.dir, 5000.0, true);
        let resume = await_group_stop(&stand, group_gone);
        let publishing = tree.lock().unwrap();
        resume.send(()).unwrap();
        waiting.recv_timeout(WATCHDOG).unwrap();
        drop(publishing);
        assert_eq!(worker.join().unwrap(), 0);
        let stopped = stand.stopped();
        let pending = stand.dir.join(TREE_PENDING).exists();
        stand.remove();
        assert_eq!(stopped["treeAbsent"], true);
        assert!(!pending);
    }

    #[test]
    fn a_stalled_teardown_snapshot_allows_shutdown_but_leaves_the_receipt_unproven() {
        let stand = simulated(
            "stalled-teardown",
            IOS_BOOT,
            &format!("touch shutdown-requested; {GRACEFUL}"),
        );
        let mut prepared = prepare(&stand.path, &stand.launch, clock).unwrap();
        let sim = prepared.simulator.as_mut().unwrap();
        let tree = Arc::clone(&sim.tree);
        sim.handoff_limit = Duration::ZERO;
        let group_gone = pause_after_group_stop(sim);
        let worker = std::thread::spawn(move || run(prepared, clock, |_| {}));
        wait_for_recorded_tree(&stand);
        request(&stand.dir, 5000.0, true);
        let resume = await_group_stop(&stand, group_gone);
        let publishing = tree.lock().unwrap();
        resume.send(()).unwrap();
        until("shutdown during the stalled tree snapshot", 10, || {
            stand.dir.join("shutdown-requested").exists()
        });
        until("the receipt while the snapshot remains stalled", 10, || {
            stand.dir.join(STOPPED).exists()
        });
        let stopped = stand.stopped();
        assert_eq!(stopped["deviceState"], "Shutdown");
        assert_eq!(stopped["treeAbsent"], false);
        assert_eq!(stand.status()["tree"], "unknown");
        drop(publishing);
        assert_eq!(worker.join().unwrap(), 0);
        stand.remove();
    }

    #[test]
    fn a_failed_recovery_hold_refuses_launch_before_spawn() {
        let stand = simulated("marker-preflight", "touch boot-ran", GRACEFUL);
        let prepared = prepare(&stand.path, &stand.launch, clock).unwrap();
        MARKER_WRITES_BLOCKED
            .lock()
            .unwrap()
            .insert(stand.dir.clone());
        assert_eq!(
            run(prepared, clock, |_| panic!("companion spawned")),
            REFUSED
        );
        MARKER_WRITES_BLOCKED.lock().unwrap().remove(&stand.dir);
        assert!(!stand.dir.join("boot-ran").exists());
        assert!(!stand.dir.join(STOPPED).exists());
        stand.remove();
    }

    #[test]
    fn a_failed_companion_exec_rolls_back_the_recovery_marker() {
        let mut stand = simulated("failed-exec", "touch boot-ran", GRACEFUL);
        stand.launch["executable"] = json!(stand.dir.join("missing-companion"));
        assert_refused_launch_is_idle(stand);
    }

    #[test]
    fn a_failed_marker_sync_rolls_back_the_recovery_marker() {
        let stand = simulated("failed-marker-sync", "touch boot-ran", GRACEFUL);
        let dir = stand.dir.clone();
        MARKER_SYNCS_BLOCKED.lock().unwrap().insert(dir.clone());
        assert_refused_launch_is_idle(stand);
        MARKER_SYNCS_BLOCKED.lock().unwrap().remove(&dir);
    }

    fn assert_refused_launch_is_idle(stand: Stand) {
        let prepared = prepare(&stand.path, &stand.launch, clock).unwrap();
        assert_eq!(
            run(prepared, clock, |_| panic!("companion spawned")),
            REFUSED
        );
        assert!(!stand.dir.join("boot-ran").exists());
        assert!(!stand.dir.join(SUPERVISOR).exists());
        assert!(!stand.dir.join(TREE_PENDING).exists());
        assert_eq!(stand.status()["tree"], "absent");
        assert_eq!(status(&stand.path).unwrap(), "free");
        stand.remove();
    }

    #[test]
    fn a_stalled_fence_save_never_delays_the_stop_receipt() {
        let stand = simulated("stalled-fence-save", ":", GRACEFUL);
        let mut prepared = prepare(&stand.path, &stand.launch, clock).unwrap();
        let group_gone = pause_after_group_stop(prepared.simulator.as_mut().unwrap());
        let (entered, waiting) = mpsc::channel();
        let (release, paused) = mpsc::channel();
        FENCE_SAVE_PAUSES
            .lock()
            .unwrap()
            .insert(stand.dir.clone(), (entered, paused));
        let worker = std::thread::spawn(move || run(prepared, clock, |_| {}));
        until("the supervisor record", 10, || {
            stand.dir.join(SUPERVISOR).exists()
        });
        request(&stand.dir, 5000.0, true);
        waiting.recv_timeout(WATCHDOG).unwrap();
        await_group_stop(&stand, group_gone).send(()).unwrap();
        until("the receipt while the fence write is paused", 10, || {
            stand.dir.join(STOPPED).exists()
        });
        assert_eq!(worker.join().unwrap(), 0);
        assert_eq!(stand.stopped()["groupAbsent"], true);
        assert!(!stand.dir.join(FENCED).exists());
        stand.remove();
        drop(release);
    }

    #[test]
    fn repeated_inventory_errors_revoke_access_when_progress_expires() {
        let stand = simulated("failed-inventory", ":", GRACEFUL);
        let mut prepared = prepare(&stand.path, &stand.launch, clock).unwrap();
        let sim = prepared.simulator.as_mut().unwrap();
        let group_gone = pause_after_group_stop(sim);
        let fail = Arc::new(AtomicBool::new(false));
        let sampled = Arc::clone(&sim.sampled);
        let (failed, errors) = mpsc::channel();
        sim.inventory = {
            let fail = Arc::clone(&fail);
            let supervisor = OnceLock::new();
            Arc::new(move || {
                let current = std::thread::current().id();
                if supervisor.get_or_init(|| current) != &current && fail.load(Ordering::SeqCst) {
                    let _ = failed.send(());
                    return Err("Fixture inventory failed".into());
                }
                Ok(Vec::new())
            })
        };
        let (in_watch, watching) = mpsc::channel();
        sim.watch_tick = Some(Box::new(move || {
            let _ = in_watch.send(());
        }));
        let worker = std::thread::spawn(move || run(prepared, clock, |_| {}));
        watching.recv_timeout(WATCHDOG).unwrap();
        until("the sampler's initial progress", 10, || {
            sampled.lock().unwrap().progress.is_some()
        });
        MARKER_WRITES_BLOCKED
            .lock()
            .unwrap()
            .insert(stand.dir.clone());
        std::fs::create_dir(
            stand
                .dir
                .join(format!(".{FENCED}.{}.tmp", std::process::id())),
        )
        .unwrap();
        fail.store(true, Ordering::SeqCst);
        errors.recv_timeout(WATCHDOG).unwrap();
        errors.recv_timeout(WATCHDOG).unwrap();
        assert_eq!(status(&stand.path).unwrap(), "held");
        assert!(!stand.dir.join(STOPPED).exists());
        let mut snapshot = sampled.lock().unwrap();
        assert!(snapshot.failure.is_none());
        assert!(snapshot
            .progress
            .is_some_and(|progress| progress.elapsed() < SAMPLE_STALE));
        snapshot.progress = Some(Instant::now() - SAMPLE_STALE);
        drop(snapshot);
        await_group_stop(&stand, group_gone).send(()).unwrap();
        assert_eq!(worker.join().unwrap(), 0);
        MARKER_WRITES_BLOCKED.lock().unwrap().remove(&stand.dir);
        assert!(!stand.dir.join(FENCED).exists());
        assert_eq!(stand.stopped()["reason"], "inventory-stale");
        assert_eq!(stand.stopped()["treeAbsent"], false);
        assert_eq!(stand.status()["tree"], "unknown");
        stand.remove();
    }

    #[test]
    fn a_single_inventory_error_allows_the_next_sample_to_keep_the_lease_live() {
        let stand = simulated("transient-inventory", ":", GRACEFUL);
        let mut prepared = prepare(&stand.path, &stand.launch, clock).unwrap();
        let sim = prepared.simulator.as_mut().unwrap();
        let group_gone = pause_after_group_stop(sim);
        let sample_count = Arc::new(AtomicUsize::new(0));
        sim.inventory = {
            let supervisor = OnceLock::new();
            let sample_count = Arc::clone(&sample_count);
            let root = fixture_tree(&stand, 1);
            Arc::new(move || {
                let current = std::thread::current().id();
                if supervisor.get_or_init(|| current) == &current {
                    return Ok(Vec::new());
                }
                if sample_count.fetch_add(1, Ordering::SeqCst) == 0 {
                    return Err("Fixture transient inventory error".into());
                }
                Ok(root.clone())
            })
        };
        let worker = std::thread::spawn(move || run(prepared, clock, |_| {}));
        wait_for_recorded_tree(&stand);
        assert!(sample_count.load(Ordering::SeqCst) >= 2);
        assert!(!stand.dir.join(FENCED).exists());
        request(&stand.dir, 5000.0, true);
        await_group_stop(&stand, group_gone).send(()).unwrap();
        assert_eq!(worker.join().unwrap(), 0);
        assert_eq!(stand.stopped()["reason"], "fenced");
        assert_eq!(stand.stopped()["treeAbsent"], true);
        stand.remove();
    }

    #[test]
    fn a_failed_teardown_inventory_leaves_the_receipt_unproven() {
        let stand = simulated("failed-teardown-inventory", ":", GRACEFUL);
        let mut prepared = prepare(&stand.path, &stand.launch, clock).unwrap();
        let sim = prepared.simulator.as_mut().unwrap();
        let group_gone = pause_after_group_stop(sim);
        sim.inventory = {
            let supervisor = OnceLock::new();
            let supervisor_calls = AtomicUsize::new(0);
            let root = fixture_tree(&stand, 1);
            Arc::new(move || {
                let current = std::thread::current().id();
                if supervisor.get_or_init(|| current) != &current {
                    return Ok(root.clone());
                }
                if supervisor_calls.fetch_add(1, Ordering::SeqCst) == 1 {
                    return Err("Fixture teardown inventory failed".into());
                }
                Ok(Vec::new())
            })
        };
        let worker = std::thread::spawn(move || run(prepared, clock, |_| {}));
        wait_for_recorded_tree(&stand);
        request(&stand.dir, 5000.0, true);
        await_group_stop(&stand, group_gone).send(()).unwrap();
        assert_eq!(worker.join().unwrap(), 0);
        let stopped = stand.stopped();
        assert_eq!(stopped["reason"], "fenced");
        assert_eq!(stopped["treeObserved"], true);
        assert_eq!(stopped["treeAbsent"], false);
        assert_eq!(stand.status()["tree"], "unknown");
        stand.remove();
    }

    #[test]
    fn shutdown_starts_before_sampler_handoff_when_fence_write_fails() {
        let stand = simulated(
            "early-shutdown",
            IOS_BOOT,
            &format!("touch shutdown-requested; {GRACEFUL}"),
        );
        let mut prepared = prepare(&stand.path, &stand.launch, clock).unwrap();
        let sim = prepared.simulator.as_mut().unwrap();
        let group_gone = pause_after_group_stop(sim);
        let sampled = Arc::clone(&sim.sampled);
        let (entered, waiting) = mpsc::channel();
        let (release, paused) = mpsc::channel();
        sim.inventory = {
            let supervisor = OnceLock::new();
            let paused = Mutex::new(Some(paused));
            Arc::new(move || {
                let current = std::thread::current().id();
                if supervisor.get_or_init(|| current) != &current {
                    if let Some(paused) = paused.lock().unwrap().take() {
                        entered.send(())?;
                        paused.recv()?;
                        return Ok(Vec::new());
                    }
                }
                inventory()
            })
        };
        let (in_watch, watching) = mpsc::channel();
        sim.watch_tick = Some(Box::new(move || {
            let _ = in_watch.send(());
        }));
        let worker = std::thread::spawn(move || run(prepared, clock, |_| {}));
        waiting.recv_timeout(WATCHDOG).unwrap();
        watching.recv_timeout(WATCHDOG).unwrap();
        std::fs::create_dir(
            stand
                .dir
                .join(format!(".{FENCED}.{}.tmp", std::process::id())),
        )
        .unwrap();
        sampled.lock().unwrap().progress = Some(Instant::now() - SAMPLE_STALE);
        await_group_stop(&stand, group_gone).send(()).unwrap();
        until("shutdown before the sampler handoff", 10, || {
            stand.dir.join("shutdown-requested").exists()
        });
        assert!(!stand.dir.join(FENCED).exists());
        assert!(!stand.dir.join(STOPPED).exists());
        release.send(()).unwrap();
        assert_eq!(worker.join().unwrap(), 0);
        assert_eq!(stand.stopped()["reason"], "inventory-stale");
        assert_eq!(stand.stopped()["treeAbsent"], true);
        stand.remove();
    }

    fn fixture_tree(stand: &Stand, members: usize) -> Vec<Process> {
        let root = 2_000_000;
        (0..members)
            .map(|index| Process {
                pid: root + index as i32,
                ppid: if index == 0 { 1 } else { root },
                pgid: root,
                zombie: false,
                started: "Sat Nov 21 10:15:30 2026".into(),
                command: if index == 0 {
                    format!(
                        "launchd_sim {}/data/launchd_bootstrap.plist",
                        stand.device().display()
                    )
                } else {
                    "fixture-child".into()
                },
            })
            .collect()
    }

    #[test]
    fn lost_supervisor_recovery_clears_only_a_settled_marker_with_no_surviving_member() {
        let stand = simulated("recover-marker", ":", GRACEFUL);
        request(&stand.dir, 5000.0, true);
        let identity = Identity::parse(&stand.launch).unwrap().record();
        let session = boot_session().unwrap();
        let pgid = i32::MAX;
        let mut supervisor = identity.clone();
        supervisor["bootSessionID"] = json!(session);
        supervisor["childPid"] = json!(pgid);
        supervisor["simulator"] = json!({"deviceSet": stand.set(), "udid": UDID});
        let mut processes = fixture_tree(&stand, 2);
        let mut tree = Tree::new(stand.device().to_str().unwrap());
        tree.observe(&processes, None);
        save_tree(&stand.dir, &identity, &tree).unwrap();
        save(&stand.dir, SUPERVISOR, &supervisor).unwrap();
        mark_tree_pending(&stand.dir).unwrap();
        let lock = lock_file(&stand.dir, true).unwrap();
        assert!(try_lock(&lock).unwrap());
        let lock = LifetimeLock(lock);
        processes.push(Process {
            pid: pgid,
            ppid: 1,
            pgid,
            zombie: false,
            started: processes[0].started.clone(),
            command: format!("companion --udid {UDID} --device-set-path {} --grpc-domain-sock {}/idb.sock --only simulator", stand.set(), stand.path),
        });
        let recover = |finish, processes: &[Process]| {
            recover_tree(
                &stand.path,
                stand.set(),
                UDID,
                finish,
                || Ok(session.clone()),
                || Ok(processes.to_vec()),
                || Ok(10.0),
            )
            .unwrap()
        };
        assert_eq!(recover(false, &processes)["tree"], "unknown");
        drop(lock);
        begin_tree_update(&stand.dir).unwrap();
        assert_eq!(recover(false, &processes)["tree"], "unknown");
        finish_tree_update(&stand.dir).unwrap();
        assert_eq!(recover(false, &[])["tree"], "unknown");
        assert_eq!(recover(false, &processes)["recovering"], true);
        let observation = json!({
                "version": 1, "bootSessionID": session, "bootId": BOOT, "since": 1, "samples": 3
        });
        save(&stand.dir, STOP_OBSERVATION, &observation).unwrap();

        let mut orphan = processes[1].clone();
        orphan.ppid = 1;
        assert_eq!(
            recover(false, std::slice::from_ref(&orphan))["tree"],
            "present"
        );
        assert_eq!(recover(true, &[orphan])["tree"], "unknown");
        assert!(stand.dir.join(TREE_PENDING).exists());
        std::fs::remove_file(stand.dir.join(STOP_OBSERVATION)).unwrap();
        assert_eq!(recover(true, &[])["tree"], "unknown");
        save(&stand.dir, STOP_OBSERVATION, &observation).unwrap();
        assert_eq!(recover(true, &[])["tree"], "absent");
        assert!(!stand.dir.join(TREE_PENDING).exists());
        stand.remove();
    }

    fn block_tree_save(dir: &Path) -> PathBuf {
        let obstacle = dir.join(format!(".{TREE}.{}.tmp", std::process::id()));
        std::fs::create_dir(&obstacle).unwrap();
        obstacle
    }

    #[test]
    fn a_failed_save_is_retried_with_an_identical_inventory() {
        let stand = simulated("retry-record", ":", GRACEFUL);
        let prepared = prepare(&stand.path, &stand.launch, clock).unwrap();
        let mut tree = prepared.simulator.as_ref().unwrap().tree();
        let identity = prepared.identity.record();
        let processes = fixture_tree(&stand, 2);
        let obstacle = block_tree_save(&stand.dir);
        tree.observe(&processes);
        tree.persist(&stand.dir, &identity);
        assert!(!stand.dir.join(TREE).exists());
        std::fs::remove_dir(obstacle).unwrap();
        tree.observe(&processes);
        tree.persist(&stand.dir, &identity);
        let saved = read_bounded(&stand.dir, TREE).unwrap();
        stand.remove();
        let saved = saved.expect("the identical inventory was not saved");
        assert_eq!(saved["observed"], true);
        assert_eq!(saved["members"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn a_failed_stop_save_leaves_the_receipt_unproven() {
        let (stopped, _) = stop_with_failed_save("failed-stop-save", 2);
        assert_eq!(stopped["treeObserved"], true);
        assert_eq!(stopped["treeAbsent"], false);
    }

    #[test]
    fn a_failed_truncation_save_blocks_recovery_from_the_old_record() {
        let members = crate::simulator_tree::MEMBER_LIMIT + 1;
        let (stopped, recovered) = stop_with_failed_save("failed-truncation-save", members);
        assert_eq!(recovered["tree"], "unknown");
        assert_eq!(stopped["treeAbsent"], false);
    }

    fn stop_with_failed_save(name: &str, members: usize) -> (Value, Value) {
        let stand = simulated(name, ":", GRACEFUL);
        let mut prepared = prepare(&stand.path, &stand.launch, clock).unwrap();
        prepared.simulator.as_mut().unwrap().inventory = {
            let supervisor = OnceLock::new();
            let stopping = AtomicBool::new(true);
            let expanded = fixture_tree(&stand, members);
            Arc::new(move || {
                let current = std::thread::current().id();
                if supervisor.set(current).is_ok() {
                    return Ok(Vec::new()); // Preflight on the supervisor thread.
                }
                if supervisor.get() != Some(&current) {
                    return Ok(expanded[..1].to_vec());
                }
                if stopping.swap(false, Ordering::SeqCst) {
                    return Ok(expanded.clone());
                }
                Ok(Vec::new())
            })
        };
        let worker = std::thread::spawn(move || run(prepared, clock, |_| {}));
        wait_for_recorded_tree(&stand);
        let prior = record(&stand.dir, TREE);
        assert_eq!(prior["truncated"], false);
        block_tree_save(&stand.dir);
        request(&stand.dir, 5000.0, true);
        assert_eq!(worker.join().unwrap(), 0);
        assert_eq!(record(&stand.dir, TREE), prior);
        let stopped = stand.stopped();
        let recovered = stand.status();
        stand.remove();
        (stopped, recovered)
    }

    /// Boot succeeds before the root appears. Leave an empty post-boot sample, then hold
    /// the first changed-tree write before it is synced.
    fn pause_first_tree_save(
        stand: &Stand,
        cross_cutoff: bool,
        handoff_limit: Duration,
    ) -> (
        std::thread::JoinHandle<i32>,
        mpsc::Sender<()>,
        mpsc::Receiver<WatchProgress>,
        StopPause,
    ) {
        let mut prepared = prepare(&stand.path, &stand.launch, clock).unwrap();
        let sim = prepared.simulator.as_mut().unwrap();
        sim.handoff_limit = handoff_limit;
        let (watching, progress) = mpsc::channel();
        sim.watching = Some(watching);
        let past_cutoff = startup_clock(sim);
        let group_gone = pause_after_group_stop(sim);
        let (waiting, release) = pause_tree_save(&stand.dir);
        let worker = std::thread::spawn(move || run(prepared, clock, |_| {}));
        let WatchProgress::AfterUnobservedSnapshot { resume } =
            progress.recv_timeout(WATCHDOG).unwrap()
        else {
            panic!("expected the watch to start");
        };
        stand.appear();
        waiting.recv_timeout(Duration::from_secs(10)).unwrap();
        assert!(!stand.dir.join(TREE).exists(), "the save is still pending");
        past_cutoff.store(cross_cutoff, Ordering::SeqCst);
        // The watch resumes with its earlier empty copy. The save is still pending.
        resume.send(()).unwrap();
        (worker, release, progress, group_gone)
    }

    #[test]
    fn a_pending_root_disappearance_cannot_enable_cleanup_after_a_crash() {
        crash_during_tree_update(false);
    }

    #[test]
    fn a_fenced_companion_stops_even_if_the_tree_save_stalls() {
        crash_during_tree_update(true);
    }

    fn crash_during_tree_update(fence_requested: bool) {
        // Run the supervisor in a separate test process so SIGKILL discards its pending save
        // and releases its lock without running either the stop path or a test cleanup hook.
        const CHILD_LAUNCH: &str = "CANAVERAL_FIXTURE_CRASH_LAUNCH";
        let test = if fence_requested {
            "lease_supervisor::tests::a_fenced_companion_stops_even_if_the_tree_save_stalls"
        } else {
            "lease_supervisor::tests::a_pending_root_disappearance_cannot_enable_cleanup_after_a_crash"
        };
        if let Ok(launch) = std::env::var(CHILD_LAUNCH) {
            run_until_crash(serde_json::from_str(&launch).unwrap());
            return;
        }

        let name = if fence_requested {
            "crash-after-companion-stop"
        } else {
            "crash-before-tree-save"
        };
        let stand = simulated(name, IOS_BOOT, GRACEFUL);
        std::fs::write(
            stand.dir.join("launchd_sim"),
            "#!/bin/sh\n\"$0-parent\" &\nwait\n",
        )
        .unwrap();
        let parent_script = stand.dir.join("launchd_sim-parent");
        std::fs::write(
            &parent_script,
            r#"#!/bin/sh
cd "${0%/*}"
echo $$ > parent-pid
while [ ! -e spawn-orphan ]; do sleep 0.05; done
sleep 300 &
echo $! > orphan-pid
wait
"#,
        )
        .unwrap();
        std::fs::set_permissions(
            &parent_script,
            std::os::unix::fs::PermissionsExt::from_mode(0o700),
        )
        .unwrap();
        let mut supervisor = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", test, "--nocapture"])
            .env(CHILD_LAUNCH, stand.launch.to_string())
            .spawn()
            .unwrap();
        let root = number(stand.set.join(format!("{UDID}.pid")));
        let parent = number(stand.dir.join("parent-pid"));
        until("the next save to be armed", 10, || {
            stand.dir.join("armed").exists()
        });
        let prior = record(&stand.dir, TREE);
        let companion = record(&stand.dir, SUPERVISOR)["childPid"].as_i64().unwrap() as i32;
        assert_eq!(prior["observed"], true);
        assert!(prior["members"]
            .as_array()
            .unwrap()
            .iter()
            .any(|member| member[0] == parent));

        std::fs::write(stand.dir.join("spawn-orphan"), []).unwrap();
        let orphan = number(stand.dir.join("orphan-pid"));
        unsafe { libc::kill(root, libc::SIGKILL) };
        until("the root to exit", 10, || !process_alive(root));
        std::fs::write(stand.dir.join("sample-later"), []).unwrap();
        until("the later save to pause", 10, || {
            stand.dir.join("save-paused").exists()
        });
        let candidate = record(&stand.dir, &format!(".{TREE}.{}.tmp", supervisor.id()));
        let members = candidate["members"].as_array().unwrap();
        assert!(members.iter().any(|member| member[0] == orphan));
        assert!(members.iter().all(|member| member[0] != root));
        if fence_requested {
            request(&stand.dir, 5000.0, true);
            until("the requested fence", 10, || {
                stand.dir.join(FENCED).exists()
            });
            until("the companion group to stop", 10, || {
                stand.dir.join("group-stopped").exists()
            });
        } else {
            until("a watch tick during the pending save", 10, || {
                stand.dir.join("watch-checked").exists()
            });
        }
        supervisor.kill().unwrap();
        supervisor.wait().unwrap();
        unsafe { libc::kill(parent, libc::SIGKILL) };
        until("the recorded parent to exit", 10, || !process_alive(parent));

        let supervisor_status = status(&stand.path).unwrap();
        let recovered_tree = stand.status();
        let saved_tree = record(&stand.dir, TREE);
        let orphan_alive = process_alive(orphan);
        let companion_alive = process_alive(companion);
        let fenced = stand.dir.join(FENCED).exists();
        let stopped = stand.dir.join(STOPPED).exists();
        unsafe {
            libc::kill(orphan, libc::SIGKILL);
            libc::kill(-companion, libc::SIGKILL);
        }
        stand.remove();

        assert_eq!(supervisor_status, "free");
        assert!(orphan_alive);
        assert!(!stopped);
        assert_eq!(saved_tree, prior);
        if fence_requested {
            assert!(fenced);
            assert!(!companion_alive);
        } else {
            assert!(
                companion_alive && !fenced,
                "the watch acted on an uncommitted disappearance"
            );
        }
        assert_eq!(recovered_tree["tree"], "unknown");
    }

    fn run_until_crash(launch: Value) {
        let path = launch["cwd"].as_str().unwrap();
        let dir = PathBuf::from(path);
        let mut prepared = prepare(path, &launch, clock).unwrap();
        let sim = prepared.simulator.as_mut().unwrap();
        sim.watch_tick = Some(Box::new({
            let dir = dir.clone();
            move || {
                if dir.join("save-paused").exists() {
                    std::fs::write(dir.join("watch-checked"), []).unwrap();
                }
            }
        }));
        sim.group_stopped = Some(Box::new({
            let dir = dir.clone();
            move || std::fs::write(dir.join("group-stopped"), []).unwrap()
        }));
        sim.inventory = {
            let dir = dir.clone();
            let preflight = AtomicBool::new(true);
            Arc::new(move || {
                if !preflight.swap(false, Ordering::SeqCst) {
                    until("the simulator parent to spawn", 10, || {
                        dir.join("parent-pid").exists()
                    });
                    if dir.join(TREE).exists() {
                        until("the later inventory to start", 10, || {
                            dir.join("sample-later").exists()
                        });
                    }
                }
                inventory()
            })
        };
        std::thread::spawn(move || {
            until("the first tree record", 10, || dir.join(TREE).exists());
            let (waiting, release) = pause_tree_save(&dir);
            std::fs::write(dir.join("armed"), []).unwrap();
            waiting.recv_timeout(Duration::from_secs(10)).unwrap();
            std::fs::write(dir.join("save-paused"), []).unwrap();
            // Keep the save paused until the parent kills this process.
            std::thread::park_timeout(WATCHDOG);
            drop(release);
        });
        panic!(
            "fixture supervisor exited before the crash: {}",
            run(prepared, clock, |_| {})
        );
    }

    #[test]
    fn a_foreign_occupied_or_unreported_device_is_refused_before_anything_spawns() {
        let stand = simulated("refuse", IOS_BOOT, GRACEFUL);
        // Another directory, however private, is not this assignment's device set.
        let other = stand.dir.join("other-set");
        std::fs::create_dir(&other).unwrap();
        std::fs::set_permissions(&other, std::os::unix::fs::PermissionsExt::from_mode(0o700))
            .unwrap();
        for (key, value) in [
            ("deviceSet", json!(other.to_str().unwrap())),
            ("deviceSet", json!(std::env::temp_dir().to_str().unwrap())),
            ("udid", json!("not-a-device")),
            ("udid", json!("../outside")),
            ("tool", json!(["simctl"])),
            ("tool", json!([])),
        ] {
            let mut changed = stand.launch.clone();
            changed["simulator"][key] = value;
            assert!(prepare(&stand.path, &changed, clock).is_err(), "{key}");
        }
        let refused = |launch: &Value| {
            let prepared = prepare(&stand.path, launch, clock).unwrap();
            let code = run(prepared, clock, |_| {});
            assert!(!stand.dir.join(SUPERVISOR).exists() && !stand.dir.join(STOPPED).exists());
            code
        };
        // A device that CoreSimulator does not report as shut down was not left by this launch.
        for state in ["Booting", "ShuttingDown"] {
            stand.state(state);
            assert_eq!(refused(&stand.launch), REFUSED, "{state}");
        }
        stand.state("Shutdown");
        // A CoreSimulator that does not answer could never prove a stop later.
        let mut silent = stand.launch.clone();
        silent["simulator"]["tool"] = json!(["/usr/bin/false"]);
        assert_eq!(refused(&silent), REFUSED);
        // A device whose launchd_sim already runs is occupied.
        let mut occupant = Command::new(stand.dir.join("launchd_sim"))
            .arg(stand.device().join("data/launchd_bootstrap.plist"))
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        until("the occupant", 10, || stand.status()["tree"] == "present");
        assert_eq!(refused(&stand.launch), REFUSED);
        assert!(
            process_alive(occupant.id() as i32),
            "an occupant is only observed"
        );
        unsafe { libc::kill(occupant.id() as i32, libc::SIGTERM) };
        occupant.wait().unwrap();
        until("an empty device", 10, || stand.status()["tree"] == "absent");
        assert!(simulator_status(&stand.path, other.to_str().unwrap(), UDID).is_err());
        assert!(simulator_status(&stand.path, stand.set(), "../outside").is_err());
        stand.remove();
    }

    #[test]
    fn a_lost_supervisors_recorded_members_keep_the_tree_present_until_they_are_gone() {
        let stand = simulated("lost", IOS_BOOT, GRACEFUL);
        // A member that names nothing: only the record left by the supervisor finds it.
        let mut member = Command::new("/bin/sleep").arg("30").spawn().unwrap();
        let pid = member.id() as i32;
        let started = inventory()
            .unwrap()
            .into_iter()
            .find(|p| p.pid == pid)
            .unwrap()
            .started;
        let record = |members: Value, truncated: bool, observed: bool| {
            save(
                &stand.dir,
                TREE,
                &json!({"version": 1, "members": members, "truncated": truncated, "observed": observed}),
            )
            .unwrap()
        };
        record(json!([[pid, started]]), false, true);
        assert_eq!(
            stand.status(),
            json!({"version": 1, "tree": "present", "observed": true})
        );
        // The same PID with another start time is another process.
        record(json!([[pid, "Thu Jan 1 00:00:00 1970"]]), false, true);
        assert_eq!(stand.status()["tree"], "absent");
        // A record that lost members can never prove absence.
        record(json!([]), true, true);
        assert_eq!(stand.status()["tree"], "unknown");
        // An empty tree that was never observed says so.
        record(json!([]), false, false);
        assert_eq!(
            stand.status(),
            json!({"version": 1, "tree": "absent", "observed": false})
        );
        record(json!([[pid, started]]), false, true);
        member.kill().unwrap();
        member.wait().unwrap();
        assert_eq!(stand.status()["tree"], "absent");
        stand.remove();
    }

    #[test]
    fn a_warm_hold_is_stopped_at_its_own_deadline_with_no_host_update() {
        let dir = storage("warm-expiry");
        let path = dir.to_str().unwrap().to_owned();
        publish(
            &dir,
            ("warmId", HOLD),
            1,
            real_clock().unwrap() + 0.6,
            false,
        );
        let prepared = prepare(&path, &launch(&dir, ("warmId", HOLD)), real_clock).unwrap();
        let lock = &prepared._lock.0;
        let flags = unsafe { libc::fcntl(lock.as_raw_fd(), libc::F_GETFD) };
        assert!(flags >= 0 && flags & libc::FD_CLOEXEC != 0);
        // Keep a reference to the same open file description, as a helper between
        // fork and exec would. Supervisor return must release the lock while it is open.
        let inherited = lock.try_clone().unwrap();
        assert_eq!(status(&path).unwrap(), "held");
        let mut spawned = None;
        // Nothing rewrites the authorization: the supervisor alone enforces the hold.
        let code = run(prepared, real_clock, |line| {
            spawned = line["childPid"].as_i64();
        });
        assert_eq!(code, 0);
        assert!(!group_alive(spawned.unwrap() as i32));
        let stopped = record(&dir, STOPPED);
        assert_eq!(stopped["reason"], "expired");
        assert_eq!(stopped["warmId"], HOLD);
        assert!(stopped.get("leaseId").is_none());
        assert_eq!(stopped["groupAbsent"], true);
        assert_eq!(record(&dir, FENCED)["warmId"], HOLD);
        assert_eq!(status(&path).unwrap(), "free");
        drop(inherited);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_later_deadline_published_for_a_warm_hold_does_not_keep_the_device_alive() {
        let dir = storage("warm-extend");
        let path = dir.to_str().unwrap().to_owned();
        let start = clock().unwrap();
        publish(&dir, ("warmId", HOLD), 1, start + 0.8, false);
        let prepared = prepare(&path, &launch(&dir, ("warmId", HOLD)), clock).unwrap();
        let (worker, ticks) = ClockSteps::start(prepared);
        let pid = record(&dir, SUPERVISOR)["childPid"].as_i64().unwrap() as i32;
        // Something rewrites the hold with a newer revision and a deadline a minute away.
        publish(&dir, ("warmId", HOLD), 7, start + 60.0, false);
        ticks.step(start + 0.4);
        assert!(
            group_alive(pid),
            "the update was processed before the original expiry"
        );
        ticks.finish(start + 0.8);
        assert_eq!(worker.join().unwrap(), 0);
        assert!(!group_alive(pid));
        let stopped = record(&dir, STOPPED);
        assert_eq!(stopped["reason"], "expired");
        assert_eq!(stopped["warmId"], HOLD);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_lease_adopts_a_warm_hold_once_and_then_only_the_lease_is_enforced() {
        let dir = storage("adopt");
        let path = dir.to_str().unwrap().to_owned();
        let start = clock().unwrap();
        publish(&dir, ("warmId", HOLD), 1, start + 1.2, false);
        let prepared = prepare(&path, &launch(&dir, ("warmId", HOLD)), clock).unwrap();
        let (worker, ticks) = ClockSteps::start(prepared);
        let warm = record(&dir, SUPERVISOR);
        assert_eq!(warm["warmId"], HOLD);
        assert!(warm.get("leaseId").is_none());
        let pid = warm["childPid"].as_i64().unwrap() as i32;
        // The lease's authorization replaces the hold's, naming the hold it adopts.
        let mut adoption = json!({"version": 1, "machineId": MACHINE, "bootId": BOOT, "leaseId": LEASE,
            "adoptedFrom": HOLD, "bootSessionID": boot_session().unwrap(), "revision": 4,
            "deadline": start + 60.0, "fenced": false});
        save(&dir, AUTHORIZATION, &adoption).unwrap();
        ticks.step(start + 0.5);
        let adopted = record(&dir, SUPERVISOR);
        assert_eq!(adopted["leaseId"], LEASE);
        assert_eq!(adopted["adoptedFrom"], HOLD);
        assert!(adopted.get("warmId").is_none());
        // Same boot, same emulator, same supervisor: nothing was relaunched.
        assert_eq!(adopted["childPid"], warm["childPid"]);
        assert_eq!(adopted["supervisorPid"], warm["supervisorPid"]);
        assert_eq!(adopted["bootId"], BOOT);
        // The hold's deadline no longer applies; the lease's does.
        ticks.step(start + 1.8);
        assert!(
            group_alive(pid),
            "the adopted device outlives the hold's deadline"
        );
        assert!(!dir.join(STOPPED).exists());
        // An ordinary renewal of the adopting lease is accepted.
        adoption.as_object_mut().unwrap().remove("adoptedFrom");
        adoption["revision"] = json!(5);
        adoption["deadline"] = json!(start + 120.0);
        save(&dir, AUTHORIZATION, &adoption).unwrap();
        ticks.step(start + 2.0);
        ticks.step(start + 61.0);
        assert!(
            group_alive(pid),
            "the renewed lease outlives its original deadline"
        );
        // A second lease can never take the device: any further owner change is a fence.
        let mut second = adoption.clone();
        second["leaseId"] = json!("66666666-6666-4666-8666-666666666666");
        second["adoptedFrom"] = json!(HOLD);
        save(&dir, AUTHORIZATION, &second).unwrap();
        ticks.finish(start + 62.0);
        assert_eq!(worker.join().unwrap(), 0);
        assert!(!group_alive(pid));
        let stopped = record(&dir, STOPPED);
        assert_eq!(stopped["reason"], "authorization");
        assert_eq!(stopped["leaseId"], LEASE);
        assert_eq!(stopped["adoptedFrom"], HOLD);
        assert_eq!(stopped["groupAbsent"], true);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_refused_adoption_stops_the_warm_device_and_never_hands_it_over() {
        for (name, from, lease_deadline) in [
            ("another-hold", "66666666-6666-4666-8666-666666666666", 60.0),
            ("ended-lease", HOLD, -1.0),
        ] {
            let dir = storage(name);
            let path = dir.to_str().unwrap().to_owned();
            let start = real_clock().unwrap();
            publish(&dir, ("warmId", HOLD), 1, start + 30.0, false);
            let prepared = prepare(&path, &launch(&dir, ("warmId", HOLD)), real_clock).unwrap();
            let worker = std::thread::spawn(move || run(prepared, real_clock, |_| {}));
            wait_for("the supervisor record", || dir.join(SUPERVISOR).exists());
            let pid = record(&dir, SUPERVISOR)["childPid"].as_i64().unwrap() as i32;
            let claim = json!({"version": 1, "machineId": MACHINE, "bootId": BOOT, "leaseId": LEASE,
                "adoptedFrom": from, "bootSessionID": boot_session().unwrap(), "revision": 2,
                "deadline": (start + lease_deadline).max(0.0), "fenced": false});
            save(&dir, AUTHORIZATION, &claim).unwrap();
            assert_eq!(worker.join().unwrap(), 0);
            assert!(!group_alive(pid));
            // The device ended as the warm hold it always was: the lease never owned it.
            let stopped = record(&dir, STOPPED);
            assert_eq!(stopped["reason"], "authorization");
            assert_eq!(stopped["warmId"], HOLD);
            assert!(stopped.get("leaseId").is_none());
            assert_eq!(record(&dir, SUPERVISOR)["warmId"], HOLD);
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn the_emulator_log_is_capped() {
        let dir = storage("log");
        let path = dir.join("emulator.log");
        let log = OpenOptions::new()
            .append(true)
            .create(true)
            .open(&path)
            .unwrap();
        let (reader, mut writer) = io::pipe().unwrap();
        let copier = std::thread::spawn(move || copy_capped(reader, log));
        let chunk = vec![b'x'; 1 << 20];
        for _ in 0..(LOG_LIMIT >> 20) + 2 {
            writer.write_all(&chunk).unwrap();
        }
        drop(writer);
        copier.join().unwrap();
        let size = std::fs::metadata(&path).unwrap().len();
        assert!(size > LOG_LIMIT && size < LOG_LIMIT + 4096, "{size}");
        std::fs::remove_dir_all(dir).unwrap();
    }
}
