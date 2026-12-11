use super::{
    filter::{
        EnforcementState, PacketFilter, PacketFilterStatus, Pfctl, ProvisionedFile, Provisioning,
        Sentinel, SystemPfctl,
    },
    invalid, read_back, routes,
    system::{self, Owned, RouteMonitor, RoutingSocket, RuntimeDirectory, Tunnel},
    wire::{Output, Wire, MTU, TIMER_PERIOD, WIRE_LIMIT},
    Admission, OverlayPrefix,
};
use crate::file_lock::FileLock;
use crate::{
    Adapter, AdapterCapabilities, ContinuousClock, Enforcement, Gate, InterfaceConfig, NodeId,
    PacketDriver, Pair, Path, PeerIdentity, PeerStats, PublicKey, RelayDatagram, Scope, Tick,
    MAX_DATAGRAM_BYTES, MAX_REGISTRATIONS,
};
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::CString;
use std::fs::File;
use std::io::{self, Read, Write};
use std::net::{IpAddr, SocketAddr, UdpSocket};
use std::os::fd::AsRawFd;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::Instant;
use uuid::Uuid;

#[derive(Clone, Copy)]
pub struct MacosClock {
    boot: Uuid,
    numer: u32,
    denom: u32,
}

impl MacosClock {
    pub fn open() -> io::Result<Self> {
        let (boot, numer, denom) = system::clock_parameters()?;
        Ok(Self { boot, numer, denom })
    }
}

impl ContinuousClock for MacosClock {
    fn now(&self) -> Tick {
        system::continuous(self.numer, self.denom)
    }

    fn boot_id(&self) -> Uuid {
        self.boot
    }
}

pub struct MacosConfig {
    pub scope: Scope,
    pub node: NodeId,
    /// Dedicated prefixes covered by administrator-provisioned reject routes.
    pub overlay_prefixes: Vec<OverlayPrefix>,
    pub underlay: String,
    /// Private daemon-owned directory, reserved for this installation.
    pub runtime: PathBuf,
    /// The block rules file installation provisioning loads into the block
    /// anchor at boot: owned by the service's user (root), writable by no
    /// one else, holding exactly `block_rules(overlay_prefixes)`, one rule
    /// per line. The adapter opens only while it holds this configuration
    /// and repairs the block anchor only from it.
    pub provisioning: PathBuf,
    /// Hosted fixture only: the other fixture nodes sharing this runner,
    /// whose pass anchors pf may list before the block anchor. The field
    /// exists only in the fixture build (`test` with `macos-wire-tests`),
    /// so a production configuration cannot name any; there the adapter
    /// exempts its own pass anchor alone.
    #[cfg(all(test, feature = "macos-wire-tests"))]
    pub fixture_peers: Vec<NodeId>,
}

/// Frames read per descriptor per wakeup, so one busy direction cannot
/// starve the other or the timers.
const BATCH: usize = 64;
/// Consecutive failed sends after which the driver closes admission and
/// ends with the last error. Congestion (a full queue) is not a failure.
const SEND_FAILURE_LIMIT: u32 = 32;
/// Consecutive sends in one direction that fail because the path is
/// unavailable before that direction backs off.
const UNAVAILABLE_BEFORE_BACKOFF: u32 = 8;
/// The first backoff, doubled after each further failed attempt, up to
/// `BACKOFF_LIMIT`.
const BACKOFF_FIRST: std::time::Duration = std::time::Duration::from_millis(10);
const BACKOFF_LIMIT: std::time::Duration = std::time::Duration::from_secs(1);
/// Reads that a fresh admission's fence may discard before the grant fails.
const FENCE_BUDGET: usize = 4096;

/// How often the packet filter is verified while a utun is configured or a
/// grant is open, and the longest a lapsed grant keeps its utun pass rules.
/// Each verification runs pfctl five times, each bounded by
/// `filter::PFCTL_LIMIT`.
const WATCH_PERIOD: std::time::Duration = std::time::Duration::from_secs(1);

/// Admission holds only while the watcher's heartbeat is younger than this.
/// The watcher stamps it each time it finishes a pass, so its age is at most
/// `WATCH_PERIOD` plus one pass, normally tens of milliseconds. A watcher
/// that dies, hangs or runs slower closes admission at this age, whatever
/// pfctl is doing, and after such a stall it revokes every grant before it
/// stamps again.
const WATCH_DEADLINE: std::time::Duration = std::time::Duration::from_secs(5);

/// The system-wide directory of pass anchor locks and owner records. A pass
/// anchor is system-wide, so its lock cannot live in a runtime directory a
/// second opener may choose differently.
const ANCHOR_LOCKS: &str = "/var/run/canaveral-mesh";

/// The state of one output direction: to the network (UDP) or to the
/// utun. An operator reads it through `MacosAdapter::output_health`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct OutputHealth {
    /// Consecutive sends that failed with an error that counts toward
    /// closing the adapter.
    pub errors: u32,
    /// Consecutive sends that failed because the path is unavailable (a
    /// full queue or an unreachable underlay).
    pub unavailable: u32,
    /// The current backoff interval, zero while the direction is healthy.
    pub backoff: std::time::Duration,
    /// Until this tick, outputs in this direction are dropped without a
    /// send attempt, and utun input for the network is dropped unencrypted.
    pub backoff_until: Option<Tick>,
    /// Outputs dropped without a send attempt during backoff, in total.
    pub skipped: u64,
}

/// Both output directions of the macOS data plane.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DataPlaneHealth {
    pub network: OutputHealth,
    pub tunnel: OutputHealth,
}

impl OutputHealth {
    fn backing_off(&self, now: Tick) -> bool {
        self.backoff_until.is_some_and(|until| now < until)
    }

    /// Record one send. Success resets this direction only. A path error
    /// drops the datagram and, once it persists, backs the direction off
    /// for a growing, capped interval. Any other error counts toward
    /// `SEND_FAILURE_LIMIT`, which fails the adapter closed.
    fn record(&mut self, now: Tick, sent: io::Result<()>) -> io::Result<()> {
        match sent {
            Ok(()) => {
                *self = Self {
                    skipped: self.skipped,
                    ..Self::default()
                };
                Ok(())
            }
            Err(error) if transient(&error) => {
                self.unavailable = self.unavailable.saturating_add(1);
                if !self.backoff.is_zero() || self.unavailable >= UNAVAILABLE_BEFORE_BACKOFF {
                    self.backoff = if self.backoff.is_zero() {
                        BACKOFF_FIRST
                    } else {
                        (self.backoff * 2).min(BACKOFF_LIMIT)
                    };
                    self.backoff_until = Some(now + self.backoff);
                }
                Ok(())
            }
            Err(error) => {
                self.errors += 1;
                if self.errors < SEND_FAILURE_LIMIT {
                    return Ok(());
                }
                Err(io::Error::new(
                    error.kind(),
                    format!(
                        "macOS overlay output failed {} times in a row: {error}",
                        self.errors
                    ),
                ))
            }
        }
    }
}

struct Devices {
    tunnel: Tunnel,
    /// Holds the utun and the anchor lock past this process until the pass
    /// anchor is empty. `None` only for the unprivileged test stand-in.
    sentinel: Option<Box<dyn Sentinel>>,
    udp: UdpSocket,
    wire: Wire,
    local: BTreeSet<IpAddr>,
    hosts: BTreeSet<IpAddr>,
    next_timer: Instant,
    health: DataPlaneHealth,
}

/// The data plane that the adapter methods and the packet driver share.
/// Locks are taken in the order devices, relay, monitor, admission. A relay
/// send holds the monitor lock through its admission check and syscall;
/// elsewhere it is released before anything else is taken. A poisoned lock
/// fails closed: nothing is admitted until the devices are configured again.
struct Shared {
    clock: MacosClock,
    prefixes: Vec<OverlayPrefix>,
    devices: Mutex<Option<Devices>>,
    relay: Mutex<BTreeMap<SocketAddr, UdpSocket>>,
    admission: Mutex<Admission>,
    /// Route changes between full scans close admission. Whoever reads a
    /// change bumps `routes` before releasing this lock.
    monitor: Mutex<RouteMonitor>,
    monitor_descriptor: std::os::fd::RawFd,
    /// The owned utun's interface index while one is configured, else zero.
    /// The monitor closes the gate when that interface stops forwarding.
    owned_tunnel: std::sync::atomic::AtomicU32,
    /// The route generation: bumped on every change the monitor reports. A
    /// grant admits only under the generation its full scan was taken at,
    /// so a caller thread sees a change with one atomic read once anyone
    /// has read it from the monitor.
    routes: AtomicU64,
    /// The admission generation (`Adapter::admission`): bumped on every
    /// revoke and every fresh admission, never on an in-place renewal.
    admissions: AtomicU64,
    /// The pf anchors. A grant admits only at the filter epoch it was
    /// verified at; a withdrawal or a failed verification moves it. pfctl
    /// never runs with the devices lock held.
    filter: PacketFilter,
    /// Wakes the packet filter watcher before its period ends: set on every
    /// revoke, so a closed grant's utun passes go promptly, and on drop.
    watch: (Mutex<bool>, Condvar),
    /// A grant is between loading its utun passes and admission; the
    /// watcher leaves them in place.
    granting: AtomicBool,
    /// Nonblocking pipe: the read end, then the write end.
    wake: (File, File),
    /// The adapter has been dropped; every driver and the watcher end.
    closed: AtomicBool,
    driving: AtomicBool,
    failed: AtomicBool,
    #[cfg(test)]
    test: TestHooks,
}

/// Test-only controls: a clock offset, a panic and pause points.
#[cfg(test)]
#[derive(Default)]
struct TestHooks {
    skew_nanos: std::sync::atomic::AtomicU64,
    /// When not zero, the clock stands at this reading (plus the skew).
    frozen_nanos: std::sync::atomic::AtomicU64,
    inject_panic: AtomicBool,
    /// Driver loop passes, to observe that a driver still runs.
    passes: std::sync::atomic::AtomicU64,
    /// Frames and datagrams the data plane has read.
    observed: std::sync::atomic::AtomicU64,
    /// Runs between the renewal decision and the assignment.
    renewal: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    /// Runs inside the fresh-admission drain, after the utun queue.
    drain: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    /// Runs in a relay send between the admission check and the syscall.
    relay_send: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    /// Runs while a driver handle that is stopping holds the shared state.
    stopping: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    /// The next route monitor read reports a change.
    route_change: AtomicBool,
    /// An errno each send in that direction fails with instead of sending,
    /// zero for none: the network, then the utun.
    send_errno: [std::sync::atomic::AtomicI32; 2],
    /// Send attempts per direction, injected failures included.
    attempts: [std::sync::atomic::AtomicU64; 2],
    /// Added to the watcher's clock, for heartbeat and stall checks only.
    watch_skew_nanos: std::sync::atomic::AtomicU64,
    /// Runs on the watcher thread before each pass.
    watch_pass: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    /// Runs after verification, before the heartbeat transition.
    watch_publish: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

#[cfg(test)]
impl TestHooks {
    fn run(slot: &Mutex<Option<Box<dyn FnOnce() + Send>>>) {
        let hook = slot.lock().unwrap().take();
        if let Some(hook) = hook {
            hook();
        }
    }

    /// Count one send attempt and return the injected failure, if any.
    fn send(&self, direction: Direction) -> Option<io::Result<()>> {
        self.attempts[direction as usize].fetch_add(1, Ordering::SeqCst);
        match self.send_errno[direction as usize].load(Ordering::SeqCst) {
            0 => None,
            errno => Some(Err(io::Error::from_raw_os_error(errno))),
        }
    }

    fn skew(&self, by: std::time::Duration) {
        self.skew_nanos
            .fetch_add(by.as_nanos() as u64, Ordering::SeqCst);
    }
}

impl Shared {
    fn new(
        clock: MacosClock,
        prefixes: Vec<OverlayPrefix>,
        filter: PacketFilter,
    ) -> io::Result<Self> {
        let monitor = RouteMonitor::open()?;
        Ok(Self {
            clock,
            prefixes,
            devices: Mutex::new(None),
            relay: Mutex::new(BTreeMap::new()),
            admission: Mutex::new(Admission::default()),
            monitor_descriptor: monitor.descriptor(),
            monitor: Mutex::new(monitor),
            owned_tunnel: std::sync::atomic::AtomicU32::new(0),
            routes: AtomicU64::new(0),
            admissions: AtomicU64::new(0),
            filter,
            watch: (Mutex::new(false), Condvar::new()),
            granting: AtomicBool::new(false),
            wake: system::pipe().map(|(read, write)| (read.into(), write.into()))?,
            closed: AtomicBool::new(false),
            driving: AtomicBool::new(false),
            failed: AtomicBool::new(false),
            #[cfg(test)]
            test: TestHooks::default(),
        })
    }

    fn now(&self) -> Tick {
        let now = self.clock.now();
        #[cfg(test)]
        let now = match self.test.frozen_nanos.load(Ordering::SeqCst) {
            0 => now,
            frozen => std::time::Duration::from_nanos(frozen),
        } + std::time::Duration::from_nanos(self.test.skew_nanos.load(Ordering::SeqCst));
        now
    }

    /// Evaluate admission at the moment of the call. Release calls this
    /// immediately before each send syscall.
    fn admits(&self) -> bool {
        !self.failed.load(Ordering::SeqCst)
            && self
                .admission
                .lock()
                .is_ok_and(|admission| self.current(&admission) && admission.admits(self.now()))
    }

    /// The grant was decided under the current route generation and
    /// packet filter epoch, and the watcher is alive.
    fn current(&self, admission: &Admission) -> bool {
        admission.routes == self.routes.load(Ordering::SeqCst)
            && self.watched_epoch() == Some(admission.filter)
    }

    /// The watcher's clock: continuous, so it counts sleep, and unaffected
    /// by the test hooks that move the admission clock.
    fn watch_now(&self) -> u64 {
        let now = self.clock.now();
        #[cfg(test)]
        let now = now
            + std::time::Duration::from_nanos(self.test.watch_skew_nanos.load(Ordering::SeqCst));
        u64::try_from(now.as_nanos()).unwrap_or(u64::MAX)
    }

    /// Expire the epoch at the first observation of a stale heartbeat.
    /// Readers and the watcher use the same transition under the same lock.
    fn expire_watch(state: &mut EnforcementState, now: u64) {
        if state
            .watch_started
            .is_some_and(|start| now.saturating_sub(start) >= WATCH_DEADLINE.as_nanos() as u64)
        {
            state.watch_started = None;
            state.epoch += 1;
        }
    }

    fn watched_epoch(&self) -> Option<u64> {
        let mut state = self.filter.enforcement();
        Self::expire_watch(&mut state, self.watch_now());
        Self::live_epoch(&state)
    }

    fn live_epoch(state: &EnforcementState) -> Option<u64> {
        (state.watch_started.is_some()
            && !state.watcher_lost
            && !state.sentinel_lost
            && state.withdrawal_failed.is_none())
        .then_some(state.epoch)
    }

    fn watch_start(&self) -> (u64, u64, bool) {
        let mut state = self.filter.enforcement();
        let now = self.watch_now();
        Self::expire_watch(&mut state, now);
        (now, state.epoch, state.watch_started.is_none())
    }

    fn watch_verified(&self, started: u64, epoch: u64) {
        #[cfg(test)]
        TestHooks::run(&self.test.watch_publish);
        let mut state = self.filter.enforcement();
        let now = self.watch_now();
        Self::expire_watch(&mut state, now);
        if state.epoch == epoch
            && !state.watcher_lost
            && !state.sentinel_lost
            && now.saturating_sub(started) < WATCH_DEADLINE.as_nanos() as u64
        {
            // Credit only the pass that actually verified pf. A pause
            // after this decision cannot move the timestamp forward.
            state.watch_started = Some(started);
        }
    }

    fn filter_status(&self) -> PacketFilterStatus {
        let mut state = self.filter.enforcement();
        Self::expire_watch(&mut state, self.watch_now());
        self.filter
            .status_at(&state, !state.watcher_lost && state.watch_started.is_none())
    }

    /// With the devices lock held: whether the sentinel has ended on its
    /// own. If so, it is dropped (nothing is left to release), the loss is
    /// recorded, and the adapter fails closed until it is configured again.
    /// The watcher attempts withdrawal before any further verification.
    fn sentinel_ended(&self, devices: &mut Option<Devices>) -> bool {
        let Some(devices) = devices.as_mut() else {
            return false;
        };
        if !devices
            .sentinel
            .as_mut()
            .is_some_and(|sentinel| sentinel.ended())
        {
            return false;
        }
        {
            let mut state = self.filter.enforcement();
            state.epoch += 1;
            state.sentinel_lost = true;
        }
        devices.sentinel = None;
        self.notify_watcher();
        true
    }

    /// Read every pending route message. A change bumps the route
    /// generation before the monitor lock is released, so any thread that
    /// reads the generation afterwards sees it, and closes admission. Returns
    /// the generation that includes every message read so far.
    fn sync_routes(&self) -> u64 {
        let changed = match self.monitor.lock() {
            Ok(monitor) => self.read_routes(&monitor),
            // Fails closed until configure clears the poison.
            Err(_) => {
                self.routes.fetch_add(1, Ordering::SeqCst);
                true
            }
        };
        if changed {
            self.revoke();
        }
        self.routes.load(Ordering::SeqCst)
    }

    /// With the monitor lock held: read every pending message and bump the
    /// generation on a change. The caller closes admission after releasing
    /// the lock when this returns true.
    fn read_routes(&self, monitor: &RouteMonitor) -> bool {
        #[cfg(test)]
        let injected = self.test.route_change.swap(false, Ordering::SeqCst);
        #[cfg(not(test))]
        let injected = false;
        let owned = u16::try_from(self.owned_tunnel.load(Ordering::SeqCst))
            .ok()
            .filter(|&index| index != 0);
        let changed = monitor.touched(&self.prefixes, owned) | injected;
        if changed {
            self.routes.fetch_add(1, Ordering::SeqCst);
        }
        changed
    }

    /// Time left on an admitting grant, or `None` while closed.
    fn open_for(&self) -> Option<std::time::Duration> {
        if self.failed.load(Ordering::SeqCst) {
            return None;
        }
        let admission = self.admission.lock().ok()?;
        let now = self.now();
        (self.current(&admission) && admission.admits(now))
            .then(|| {
                admission
                    .grant
                    .map(|gate| gate.deadline.saturating_sub(now))
            })
            .flatten()
    }

    fn devices(&self) -> io::Result<MutexGuard<'_, Option<Devices>>> {
        self.devices.lock().map_err(|_| {
            self.revoke();
            io::Error::other("macOS packet state is poisoned; uninstall and configure again")
        })
    }

    fn relay(&self) -> io::Result<MutexGuard<'_, BTreeMap<SocketAddr, UdpSocket>>> {
        self.relay.lock().map_err(|_| {
            self.revoke();
            io::Error::other("macOS relay state is poisoned")
        })
    }

    fn admission(&self) -> io::Result<MutexGuard<'_, Admission>> {
        self.admission
            .lock()
            .map_err(|_| io::Error::other("macOS admission state is poisoned"))
    }

    /// Close admission. The caller either holds the devices lock or does not
    /// need to wait for an in-flight release.
    fn revoke(&self) {
        let mut admission = self
            .admission
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        admission.grant = None;
        self.admissions.fetch_add(1, Ordering::SeqCst);
        drop(admission);
        self.notify_watcher();
    }

    /// Run the packet filter watcher now rather than at its next period.
    fn notify_watcher(&self) {
        let (pending, wake) = &self.watch;
        *pending.lock().unwrap_or_else(PoisonError::into_inner) = true;
        wake.notify_one();
    }

    /// Close admission after any release that is in flight on the driver.
    /// The caller must not hold the devices lock.
    fn close(&self) {
        self.filter.enforcement().epoch += 1;
        let _fence = self.devices.lock().unwrap_or_else(PoisonError::into_inner);
        self.revoke();
    }

    /// A batch failed or panicked: close admission and relay release until
    /// the adapter is uninstalled and configured again.
    fn fail(&self) {
        self.failed.store(true, Ordering::SeqCst);
        self.revoke();
    }

    /// Install fresh devices (or none), ending any earlier failure.
    fn reset(&self, devices: Option<Devices>) {
        let owned = devices.as_ref().map_or(0, |devices| devices.tunnel.index());
        self.owned_tunnel.store(owned.into(), Ordering::SeqCst);
        if devices.is_some() {
            // New devices come with a new sentinel.
            self.filter.enforcement().sentinel_lost = false;
        }
        *self.devices.lock().unwrap_or_else(PoisonError::into_inner) = devices;
        self.devices.clear_poison();
        self.relay.clear_poison();
        self.admission.clear_poison();
        self.monitor.clear_poison();
        self.failed.store(false, Ordering::SeqCst);
        self.wake();
    }

    fn wake(&self) {
        // A full pipe already holds a pending wakeup.
        let _ = (&self.wake.1).write(&[1]);
    }

    fn drain_wake(&self) {
        let mut buffer = [0u8; 64];
        while (&self.wake.0).read(&mut buffer).is_ok_and(|size| size > 0) {}
    }

    fn observe(&self) {
        #[cfg(test)]
        self.test.observed.fetch_add(1, Ordering::SeqCst);
    }
}

pub struct MacosAdapter {
    config: MacosConfig,
    clock: MacosClock,
    underlay: u16,
    runtime: RuntimeDirectory,
    record: String,
    shared: Arc<Shared>,
    /// One per driver thread started, disconnected once that thread has
    /// let go of the shared state. Drop waits on each.
    workers: Vec<mpsc::Receiver<()>>,
    /// What every driver handle uses to wake its thread. A stopping handle
    /// holds this lock while it holds the shared state; drop empties it
    /// first, so no handle reaches the shared state afterwards.
    stoppers: Arc<Mutex<Option<std::sync::Weak<Shared>>>>,
    routing: RefCell<RoutingSocket>,
    _lock: FileLock,
    /// The system-wide lock on this node's pass anchor. The sentinel holds
    /// a copy, so the lock outlives this process until the anchor is empty.
    anchor_lock: File,
    /// The directory of anchor locks and owner records.
    anchors: RuntimeDirectory,
    /// The owner record's file name and contents. The record exists from
    /// before this owner first loads rules into its pass anchor until a
    /// clean teardown has emptied the anchor again.
    owner_name: String,
    owner_record: String,
}

/// What the owner record says: the pass anchor was last loaded by this
/// installation's node in this boot.
fn owner_record(scope: Scope, node: NodeId, boot: Uuid) -> String {
    format!("{} {} {}\n", scope.installation, node, boot)
}

fn lock_owner(runtime: &RuntimeDirectory, name: &str, underlay: &str) -> io::Result<File> {
    let lock = system::network_step("open mesh owner lock", underlay, name, || {
        runtime.lock_file(name)
    })?;
    system::network_step("acquire mesh owner lock", underlay, name, || {
        lock.try_lock().map_err(io::Error::from)
    })?;
    Ok(lock)
}

impl MacosAdapter {
    /// Acquire ownership until drop, without enabling the gate or touching
    /// any tunnel. Refuses unless installation provisioning has left pf
    /// enabled with the block anchor in place (see `PacketFilterStatus`).
    pub fn open(config: MacosConfig, clock: MacosClock) -> io::Result<Self> {
        let provisioning = Arc::new(ProvisionedFile {
            path: config.provisioning.clone(),
            locks: ANCHOR_LOCKS.into(),
            owner: system::service_user(),
        });
        Self::open_with(
            config,
            clock,
            Arc::new(SystemPfctl),
            provisioning,
            std::path::Path::new(ANCHOR_LOCKS),
        )
    }

    fn open_with(
        config: MacosConfig,
        clock: MacosClock,
        pfctl: Arc<dyn Pfctl>,
        provisioning: Arc<dyn Provisioning>,
        anchors: &std::path::Path,
    ) -> io::Result<Self> {
        if config.overlay_prefixes.is_empty()
            || config.overlay_prefixes.len() > 2
            || (config.overlay_prefixes.len() == 2
                && config.overlay_prefixes[0].network.is_ipv4()
                    == config.overlay_prefixes[1].network.is_ipv4())
        {
            return Err(invalid(
                "provision one macOS overlay prefix per address family",
            ));
        }
        let underlay = CString::new(config.underlay.as_str())
            .map_err(|_| invalid("invalid underlay interface name"))?;
        if config.underlay.starts_with("utun") {
            return Err(invalid("the mesh underlay cannot be a utun interface"));
        }
        let underlay = system::network_step("if_nametoindex", &config.underlay, "-", || {
            system::interface_index(&underlay)
        })?;
        // The lock is authority only inside a directory no one else can
        // write, as on Linux. Everything in it is opened through this
        // checked descriptor.
        let runtime = RuntimeDirectory::open(&config.runtime, system::service_user())?;
        let owner = format!("{}-{}", config.scope.installation, config.node);
        let lock = FileLock::held(lock_owner(
            &runtime,
            &format!("{owner}.lock"),
            &config.underlay,
        )?);
        let routing = RefCell::new(system::network_step(
            "open PF_ROUTE",
            &config.underlay,
            "-",
            RoutingSocket::open,
        )?);
        let filter = PacketFilter::new(
            pfctl,
            provisioning,
            config.overlay_prefixes.clone(),
            config.node,
        );
        #[cfg(all(test, feature = "macos-wire-tests"))]
        let filter = filter.with_fixture_peers(&config.fixture_peers);
        // The pass anchor is system-wide, so it is locked system-wide: an
        // opener with another runtime directory, or a sentinel still
        // emptying the anchor for a run that died, holds it and this open
        // is refused without touching pf.
        let anchors = RuntimeDirectory::create(anchors, system::service_user())?;
        let leaf = filter.pass_leaf().to_owned();
        let anchor_lock = lock_owner(&anchors, &format!("{leaf}.lock"), &config.underlay)
            .map_err(|error| match error.kind() {
                io::ErrorKind::WouldBlock => io::Error::new(
                    error.kind(),
                    format!("{error}: a live adapter, or a sentinel still emptying the pass anchor, holds it"),
                ),
                _ => error,
            })?;
        // Rules left in the anchor are flushed only on evidence that this
        // installation's node loaded them in this boot.
        let owner_record = owner_record(config.scope, config.node, clock.boot_id());
        let owner_name = format!("{leaf}.owner");
        let owned = anchors.read(&owner_name)?.as_deref() == Some(owner_record.as_bytes());
        let started = clock.now();
        system::network_step(
            "verify provisioned packet filter",
            &config.underlay,
            "-",
            || filter.start(owned).map_err(io::Error::from),
        )?;
        // The anchor is empty and verified so: a record left by an earlier
        // run attests to nothing any more. Configure writes a fresh one
        // before it loads anything.
        anchors.remove(&owner_name)?;
        let shared = Arc::new(Shared::new(clock, config.overlay_prefixes.clone(), filter)?);
        let stoppers = Arc::new(Mutex::new(Some(Arc::downgrade(&shared))));
        let watcher = Arc::clone(&shared);
        let (done, finished) = mpsc::channel::<()>();
        // The successful opening check supplies the first proof. Its age
        // includes the time spent in that check.
        shared.filter.enforcement().watch_started =
            Some(u64::try_from(started.as_nanos()).unwrap_or(u64::MAX));
        std::thread::Builder::new()
            .name("canaveral-mesh-pf".into())
            .spawn(move || {
                watch(&watcher);
                drop(watcher);
                drop(done);
            })?;
        Ok(Self {
            config,
            clock,
            underlay,
            runtime,
            record: format!("{owner}.utun"),
            shared,
            workers: vec![finished],
            stoppers,
            routing,
            _lock: lock,
            anchor_lock,
            anchors,
            owner_name,
            owner_record,
        })
    }

    /// The packet filter anchors: what is loaded, whether this adapter
    /// holds a pf enable reference, and the last verification's outcome.
    pub fn packet_filter(&self) -> PacketFilterStatus {
        self.shared.filter_status()
    }

    /// Write the owner record, then take the enable reference and load the
    /// lo0 passes: the record exists before anything is loaded.
    fn prepare_filter(&self, local: &BTreeSet<IpAddr>) -> io::Result<()> {
        self.anchors
            .publish(&self.owner_name, self.owner_record.as_bytes())?;
        self.shared.filter.prepare(local).map_err(io::Error::from)
    }

    pub fn interface_name(&self) -> Option<String> {
        let devices = self.shared.devices().ok()?;
        Some(devices.as_ref()?.tunnel.name().to_str().ok()?.to_owned())
    }

    /// Send health per output direction, or `None` while no utun is
    /// configured. A direction that keeps failing because its path is
    /// unavailable backs off and drops outputs without a send attempt.
    pub fn output_health(&self) -> io::Result<Option<DataPlaneHealth>> {
        Ok(self
            .shared
            .devices()?
            .as_ref()
            .map(|devices| devices.health))
    }

    pub fn kernel_endpoints(&self) -> io::Result<BTreeMap<PublicKey, Option<SocketAddr>>> {
        Ok(self
            .shared
            .devices()?
            .as_ref()
            .map(|devices| devices.wire.endpoints().collect())
            .unwrap_or_default())
    }

    pub fn uninstall(&mut self) -> io::Result<()> {
        self.shared.close();
        // Before the utun can go to anyone else: once released, its name may
        // be the next allocation's, and a pass rule naming it would apply to
        // that owner. If pf cannot be changed, the utun stays ours.
        self.shared.filter.clear()?;
        // Emptied: nothing is left for the record to attest to. Configure
        // writes it again before it loads anything.
        let unrecorded = self.anchors.remove(&self.owner_name);
        // Closing the last fd tears down the utun and interface-scoped routes.
        // Explicit deletion occurs while this instance still owns its fd.
        let devices = self
            .shared
            .devices
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        self.shared.owned_tunnel.store(0, Ordering::SeqCst);
        self.shared.wake();
        let result = if let Some(mut devices) = devices {
            let deleted = devices
                .hosts
                .iter()
                .try_for_each(|&host| self.routing.get_mut().delete(&devices.tunnel, host));
            // The anchor is empty: the sentinel ends without touching it.
            let released = devices.sentinel.take().map_or(Ok(()), |s| s.release());
            deleted.and(released)
        } else {
            Ok(())
        };
        self.runtime.remove(&self.record)?;
        // pf stays enabled while provisioning or anyone else holds a
        // reference; the block anchor stays loaded either way.
        result
            .and(unrecorded)
            .and(self.shared.filter.release().map_err(io::Error::from))
    }

    /// Move one batch of frames in each direction and run due timers,
    /// without waiting. `packet_driver` runs the same batch on its own
    /// thread. An error or a panic in the batch fails the adapter closed,
    /// exactly as on the driver thread.
    pub fn drive(&mut self) -> io::Result<()> {
        let shared = &*self.shared;
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let mut devices = shared.devices()?;
            batch(shared, devices.as_mut())
        }))
        .unwrap_or_else(|_| Err(io::Error::other("macOS mesh drive panicked")));
        if result.is_err() {
            shared.fail();
        }
        result
    }

    pub fn bind_relay(&mut self, listener: SocketAddr) -> io::Result<()> {
        let mut relay = self.shared.relay()?;
        if relay.contains_key(&listener) {
            return Ok(());
        }
        if relay.len() >= MAX_REGISTRATIONS
            || listener.port() == 0
            || listener.ip().is_unspecified()
            || self.prefix_for(listener.ip()).is_some()
        {
            return Err(invalid("invalid or excessive macOS relay listeners"));
        }
        relay.insert(listener, system::bind_udp(listener, self.underlay)?);
        drop(relay);
        // A closed gate also discards this listener's input.
        self.shared.wake();
        Ok(())
    }

    pub fn receive_relay(
        &self,
        listener: SocketAddr,
        buffer: &mut [u8],
    ) -> io::Result<Option<(usize, SocketAddr)>> {
        if buffer.len() <= MAX_DATAGRAM_BYTES {
            return Err(invalid("relay buffer must include a truncation sentinel"));
        }
        let relay = self.shared.relay()?;
        let socket = relay
            .get(&listener)
            .ok_or_else(|| invalid("unknown macOS relay listener"))?;
        let read = nonblocking(socket.recv_from(buffer))?;
        Ok(
            read.filter(|(size, _)| {
                (1..=MAX_DATAGRAM_BYTES).contains(size) && self.shared.admits()
            }),
        )
    }

    fn prefix_for(&self, address: IpAddr) -> Option<OverlayPrefix> {
        self.config
            .overlay_prefixes
            .iter()
            .copied()
            .find(|prefix| prefix.contains(address))
    }

    /// Address, raise and check a fresh utun, and publish its record.
    fn open_tunnel(&mut self, mut tunnel: Tunnel, config: &InterfaceConfig) -> io::Result<Tunnel> {
        for &address in &config.overlay_addresses {
            tunnel.add_address(address)?;
        }
        tunnel.up()?;
        let mtu = tunnel.mtu()?;
        if mtu != MTU {
            return Err(io::Error::other(format!(
                "new utun MTU is {mtu}, expected the mesh MTU {MTU}"
            )));
        }
        let hosts = BTreeSet::new();
        let owned = Owned {
            tunnel: tunnel.index(),
            hosts: &hosts,
            local: &config.overlay_addresses,
        };
        for &prefix in &self.config.overlay_prefixes {
            self.routing
                .get_mut()
                .verify_no_shadow(prefix, Some(&owned))?;
        }
        // A stale record is evidence for diagnostics, never authority over a
        // name a foreign socket may now own. Publish only our fresh allocation.
        let record = format!(
            "{} {}\n",
            tunnel.name().to_string_lossy(),
            self.clock.boot_id()
        );
        self.runtime.publish(&self.record, record.as_bytes())?;
        Ok(tunnel)
    }

    /// Everything a grant rests on: the exact host routes, the guard, no
    /// route that shadows the guard anywhere in a prefix, and the mesh MTU.
    fn verify_routes(&self, devices: &Devices) -> io::Result<()> {
        let mut routing = self.routing.borrow_mut();
        if !devices.hosts.iter().eq(devices.wire.routes().keys()) {
            return Err(io::Error::other(
                "macOS installed host routes differ from the WireGuard table",
            ));
        }
        let mtu = devices.tunnel.mtu()?;
        if mtu != MTU {
            return Err(io::Error::other(format!(
                "owned utun MTU is {mtu}, expected the mesh MTU {MTU}"
            )));
        }
        // The monitor closes the gate when this stops holding.
        let flags = devices.tunnel.flags()?;
        if flags & system::FORWARDING != system::FORWARDING {
            return Err(io::Error::other(format!(
                "owned utun is not up and running (flags {flags:#x})"
            )));
        }
        for &address in &devices.hosts {
            routing.verify_host(&devices.tunnel, address)?;
        }
        let owned = Owned {
            tunnel: devices.tunnel.index(),
            hosts: &devices.hosts,
            local: &devices.local,
        };
        for &prefix in &self.config.overlay_prefixes {
            routing.verify_guard(prefix.network, prefix)?;
            routing.verify_no_shadow(prefix, Some(&owned))?;
        }
        Ok(())
    }
}

impl Drop for MacosAdapter {
    fn drop(&mut self) {
        // Waits for a handle that is stopping its driver right now.
        *self.stoppers.lock().unwrap_or_else(PoisonError::into_inner) = None;
        self.shared.closed.store(true, Ordering::SeqCst);
        self.shared.close();
        // As at uninstall, before the utun goes. Each pfctl run is bounded.
        let cleared = self.shared.filter.clear();
        // Close the utun, the UDP socket and the relay listeners now rather
        // than when the driver thread lets go of the shared state.
        let devices = self
            .shared
            .devices
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(mut devices) = devices {
            let sentinel = devices.sentinel.take();
            if cleared.is_ok() {
                if let Some(sentinel) = sentinel {
                    drop(sentinel.release());
                }
            } else {
                // The pass anchor may still name the utun: the sentinel
                // keeps the utun and the anchor lock until it has emptied
                // the anchor, so this drop cannot hand the name on. If it
                // ended first, a fresh one holding the same two descriptors
                // is abandoned in its place. Should even that fail to
                // start, the name is released with the passes still naming
                // it.
                match sentinel.and_then(|mut sentinel| (!sentinel.ended()).then_some(sentinel)) {
                    Some(sentinel) => sentinel.abandon(),
                    None => {
                        let held = [devices.tunnel.descriptor(), self.anchor_lock.as_raw_fd()];
                        if let Ok(fresh) = self.shared.filter.sentinel(&held) {
                            fresh.abandon();
                        }
                    }
                }
            }
        }
        if cleared.is_ok() {
            // A clean teardown: the anchor is empty, so the record goes.
            let _ = self.anchors.remove(&self.owner_name);
        }
        self.shared
            .relay
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
        self.shared.wake();
        // Wait until every driver thread has returned and released the
        // shared state, so the route monitor and the wake pipe close when
        // this drop does. No lock is held here, every socket is
        // nonblocking and the wakeup ends the driver's wait.
        for worker in self.workers.drain(..) {
            let _ = worker.recv();
        }
        let _ = self.shared.filter.release();
    }
}

#[derive(Debug, PartialEq)]
enum Admitted {
    Closed,
    Renewed,
    Fresh,
}

/// Decide and install a grant. The caller holds the devices lock, so the
/// driver releases nothing between the decision and the assignment.
fn admit(
    shared: &Shared,
    devices: &mut Devices,
    relay: &BTreeMap<SocketAddr, UdpSocket>,
    admission: &mut Admission,
    gate: Gate,
    routes: u64,
    filter: u64,
) -> io::Result<Admitted> {
    // Keep the enforcement lock through the assignment. A newer refusal
    // either precedes this commit or invalidates it after publication.
    let commit = || {
        let mut state = shared.filter.enforcement();
        let now = shared.now();
        Shared::expire_watch(&mut state, shared.watch_now());
        if Shared::live_epoch(&state) == Some(filter)
            && shared.routes.load(Ordering::SeqCst) == routes
            && !shared.failed.load(Ordering::SeqCst)
        {
            Ok((state, now))
        } else {
            Err(io::Error::other(
                "macOS enforcement changed during the grant",
            ))
        }
    };
    let previous = admission.grant;
    let now = shared.now();
    if now >= gate.deadline {
        admission.grant = None;
        return Ok(Admitted::Closed);
    }
    if admission.stamp.is_none() {
        admission.grant = None;
        return Err(invalid("no macOS WireGuard revision is installed"));
    }
    // A grant from before a route change or a packet filter change admits
    // nothing, so nothing continues from it.
    if admission.routes == routes
        && admission.filter == filter
        && crate::continuous_grant(now, admission.stamp, previous, Some(gate))
    {
        #[cfg(test)]
        TestHooks::run(&shared.test.renewal);
        // If a stall before commitment crossed the old deadline, this is a
        // fresh admission and inherits nothing from the lapsed grant.
        let lapsed = Admission {
            stamp: admission.stamp,
            grant: previous,
            routes,
            filter,
        };
        // Stage the renewal while readers are excluded by the admission
        // lock. Sample after staging so an expired old lease cannot
        // carry its queued input into the renewal.
        admission.grant = Some(gate);
        let (_commit, now) = commit().inspect_err(|_| admission.grant = None)?;
        if lapsed.admits(now) && now < gate.deadline {
            return Ok(Admitted::Renewed);
        }
    }
    admission.grant = None;
    // Relay receipts read under any earlier grant are refused from here.
    shared.admissions.fetch_add(1, Ordering::SeqCst);
    devices.wire.clear_sessions();
    // Discard everything queued before committing. The devices and relay
    // locks prevent releases while the queues are fenced.
    fence(shared, devices, relay)?;
    let (_commit, now) = commit()?;
    if now >= gate.deadline {
        return Ok(Admitted::Closed);
    }
    admission.routes = routes;
    admission.filter = filter;
    admission.grant = Some(gate);
    Ok(Admitted::Fresh)
}

/// Discard every queued input in full passes until one pass reads nothing.
fn fence(
    #[cfg_attr(not(test), allow(unused_variables))] shared: &Shared,
    devices: &mut Devices,
    relay: &BTreeMap<SocketAddr, UdpSocket>,
) -> io::Result<()> {
    let mut budget = FENCE_BUDGET;
    loop {
        let mut read = discard(&mut budget, |buffer| devices.tunnel.read(buffer))?;
        #[cfg(test)]
        TestHooks::run(&shared.test.drain);
        read += discard(&mut budget, |buffer| {
            devices.udp.recv_from(buffer).map(|(size, _)| size)
        })?;
        for socket in relay.values() {
            read += discard(&mut budget, |buffer| {
                socket.recv_from(buffer).map(|(size, _)| size)
            })?;
        }
        if read == 0 {
            return Ok(());
        }
    }
}

fn discard(
    budget: &mut usize,
    mut read: impl FnMut(&mut [u8]) -> io::Result<usize>,
) -> io::Result<usize> {
    let mut buffer = [0; WIRE_LIMIT + 1];
    let mut count = 0;
    while nonblocking(read(&mut buffer))?.is_some() {
        count += 1;
        *budget = budget
            .checked_sub(1)
            .ok_or_else(|| io::Error::other("macOS input queue remained busy while fencing"))?;
    }
    Ok(count)
}

/// The packet filter watcher's loop: one pass per `WATCH_PERIOD`, and one
/// as soon as admission is revoked, until the adapter is dropped.
fn watch(shared: &Shared) {
    loop {
        {
            let (pending, wake) = &shared.watch;
            let mut pending = pending.lock().unwrap_or_else(PoisonError::into_inner);
            if !*pending && !shared.closed.load(Ordering::SeqCst) {
                pending = wake
                    .wait_timeout(pending, WATCH_PERIOD)
                    .unwrap_or_else(PoisonError::into_inner)
                    .0;
            }
            *pending = false;
        }
        if shared.closed.load(Ordering::SeqCst) {
            return;
        }
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let (started, epoch, stalled) = shared.watch_start();
            #[cfg(test)]
            TestHooks::run(&shared.test.watch_pass);
            if watch_pass_inner(shared, stalled) {
                shared.watch_verified(started, epoch);
            }
        }));
        if result.is_err() {
            let mut state = shared.filter.enforcement();
            if !state.watcher_lost {
                state.epoch += 1;
                state.watcher_lost = true;
                drop(state);
                // Keep the worker alive for withdrawal retries only.
                shared.notify_watcher();
            }
        }
    }
}

#[cfg(test)]
fn watch_pass(shared: &Shared) {
    let (_, _, stalled) = shared.watch_start();
    watch_pass_inner(shared, stalled);
}

/// A supervised pass verifies pf and can repair drift. On a terminal
/// supervision failure, only withdrawal is attempted, including retries.
fn watch_pass_inner(shared: &Shared, stalled: bool) -> bool {
    if shared.filter.enforcement().watcher_lost {
        let _ = shared.filter.withdraw();
        return false;
    }
    shared.sentinel_ended(
        &mut shared
            .devices
            .lock()
            .unwrap_or_else(PoisonError::into_inner),
    );
    if shared.filter.enforcement().sentinel_lost {
        let _ = shared.filter.withdraw();
        return false;
    }
    // A resumed watcher first tries to remove any passes left by its old
    // epoch. Then it needs a full check to certify a new one.
    if stalled && shared.filter.withdraw().is_err() {
        return false;
    }
    let configured = shared.owned_tunnel.load(Ordering::SeqCst) != 0;
    let was_open = shared.open_for().is_some();
    let verified = shared.filter.verify().is_ok();
    if !verified && (configured || was_open) {
        let _ = shared.filter.restore();
    }
    let withdrawn = shared
        .filter
        .withdraw_if(|| shared.open_for().is_none() && !shared.granting.load(Ordering::SeqCst));
    verified && withdrawn.is_ok()
}

/// Marks a grant in progress until dropped, then lets the watcher withdraw
/// what a refused grant left loaded.
struct Granting<'a>(&'a Shared);

impl<'a> Granting<'a> {
    fn start(shared: &'a Shared) -> Self {
        shared.granting.store(true, Ordering::SeqCst);
        Self(shared)
    }
}

impl Drop for Granting<'_> {
    fn drop(&mut self) {
        self.0.granting.store(false, Ordering::SeqCst);
        if self.0.open_for().is_none() {
            self.0.notify_watcher();
        }
    }
}

/// The packet driver's loop: wait for a frame, a datagram, a route
/// message, a due timer, the grant deadline or a wakeup, then move one
/// batch. `stop` belongs to this driver alone.
fn run(shared: &Shared, stop: &AtomicBool) -> io::Result<()> {
    loop {
        if stop.load(Ordering::SeqCst) || shared.closed.load(Ordering::SeqCst) {
            return Ok(());
        }
        let (descriptors, timeout) = {
            let devices = shared.devices()?;
            let relay = shared.relay()?;
            let mut descriptors = vec![shared.wake.0.as_raw_fd(), shared.monitor_descriptor];
            let mut timeout = TIMER_PERIOD;
            if let Some(devices) = devices.as_ref() {
                descriptors.extend([devices.tunnel.descriptor(), devices.udp.as_raw_fd()]);
                timeout = devices.next_timer.saturating_duration_since(Instant::now());
            }
            match shared.open_for() {
                // Wake at the deadline, so closed-gate discarding starts then.
                Some(left) => timeout = timeout.min(left),
                // While closed, relay input is discarded as it arrives.
                None => descriptors.extend(relay.values().map(AsRawFd::as_raw_fd)),
            }
            (descriptors, timeout)
        };
        // Configure, uninstall and new relay listeners wake the driver, so it
        // never waits long on a descriptor set that has changed.
        system::wait(&descriptors, timeout)?;
        shared.drain_wake();
        if stop.load(Ordering::SeqCst) || shared.closed.load(Ordering::SeqCst) {
            return Ok(());
        }
        #[cfg(test)]
        shared.test.passes.fetch_add(1, Ordering::SeqCst);
        let mut devices = shared.devices()?;
        batch(shared, devices.as_mut())?;
    }
}

/// One pass of the data plane, with the devices lock held.
fn batch(shared: &Shared, devices: Option<&mut Devices>) -> io::Result<()> {
    #[cfg(test)]
    if shared.test.inject_panic.swap(false, Ordering::SeqCst) {
        panic!("injected macOS packet driver panic");
    }
    // Route messages first: a change since the last full scan closes the
    // gate before anything else is released.
    shared.sync_routes();
    if let Some(devices) = devices {
        drive_devices(shared, devices)?;
    }
    if !shared.admits() {
        let relay = shared.relay()?;
        let mut budget = BATCH * (relay.len() + 1);
        for socket in relay.values() {
            // Closed-gate relay input is discarded, never queued.
            let _ = discard(&mut budget, |buffer| {
                socket.recv_from(buffer).map(|(size, _)| size)
            });
        }
    }
    Ok(())
}

fn drive_devices(shared: &Shared, devices: &mut Devices) -> io::Result<()> {
    let mut plain = [0; MTU + 5];
    let mut encrypted = [0; WIRE_LIMIT + 1];
    // Reads continue while the gate is closed so that closed-gate input is
    // discarded, never queued. Each output is released at once, on this thread.
    for _ in 0..BATCH {
        let Some(size) = nonblocking(devices.tunnel.read(&mut plain))? else {
            break;
        };
        shared.observe();
        if !shared.admits() {
            continue;
        }
        // While the network direction backs off, frames are dropped
        // before they are encrypted.
        let network = &mut devices.health.network;
        if network.backing_off(shared.now()) {
            network.skipped += 1;
            continue;
        }
        if let Some(output) =
            utun_payload(&plain[..size]).and_then(|frame| devices.wire.outgoing(frame))
        {
            release(shared, devices, output)?;
        }
    }
    for _ in 0..BATCH {
        let Some((size, source)) = nonblocking(devices.udp.recv_from(&mut encrypted))? else {
            break;
        };
        shared.observe();
        if size > WIRE_LIMIT || !shared.admits() {
            continue;
        }
        if let Some(output) = devices.wire.incoming(source, &encrypted[..size]) {
            release(shared, devices, output)?;
        }
    }
    let now = Instant::now();
    if now >= devices.next_timer {
        devices.next_timer = now + TIMER_PERIOD;
        for output in devices.wire.timers() {
            release(shared, devices, output)?;
        }
    }
    Ok(())
}

fn utun_payload(frame: &[u8]) -> Option<&[u8]> {
    let payload = frame.get(4..)?;
    let family = match payload.first()? >> 4 {
        4 => libc::AF_INET,
        6 => libc::AF_INET6,
        _ => return None,
    };
    (frame[..4] == family.to_be_bytes()).then_some(payload)
}

#[derive(Clone, Copy)]
enum Direction {
    Network = 0,
    Tunnel = 1,
}

impl DataPlaneHealth {
    fn direction(&mut self, direction: Direction) -> &mut OutputHealth {
        match direction {
            Direction::Network => &mut self.network,
            Direction::Tunnel => &mut self.tunnel,
        }
    }
}

/// Send one output if admission holds at this instant. A stall between this
/// check and the syscall can let at most this one datagram leave late. A
/// direction that backs off drops the output without a send attempt.
fn release(shared: &Shared, devices: &mut Devices, output: Output) -> io::Result<()> {
    let direction = match output {
        Output::Network(..) => Direction::Network,
        Output::Tunnel(_) => Direction::Tunnel,
    };
    let now = shared.now();
    let health = devices.health.direction(direction);
    if health.backing_off(now) {
        health.skipped += 1;
        return Ok(());
    }
    if !shared.admits() {
        return Ok(());
    }
    let sent = match injected(shared, direction) {
        Some(sent) => sent,
        None => match output {
            Output::Network(destination, packet) => {
                devices.udp.send_to(packet.as_ref(), destination).map(drop)
            }
            Output::Tunnel(packet) => devices.tunnel.write(packet.as_ref()).map(drop),
        },
    };
    devices.health.direction(direction).record(now, sent)
}

/// Test-only: count the attempt and fail it with an injected errno.
#[cfg(test)]
fn injected(shared: &Shared, direction: Direction) -> Option<io::Result<()>> {
    shared.test.send(direction)
}

#[cfg(not(test))]
fn injected(_: &Shared, _: Direction) -> Option<io::Result<()>> {
    None
}

/// Send errors that describe one datagram's path, not the adapter: a full
/// queue, or an underlay that cannot reach the destination now. The datagram
/// is dropped, as a full or broken link would drop it, and WireGuard retries.
fn transient(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::WouldBlock
        || matches!(
            error.raw_os_error(),
            Some(
                libc::ENOBUFS
                    | libc::EHOSTUNREACH
                    | libc::ENETUNREACH
                    | libc::EHOSTDOWN
                    | libc::ENETDOWN
            )
        )
}

fn nonblocking<T>(result: io::Result<T>) -> io::Result<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => Ok(None),
        Err(error) => Err(error),
    }
}

impl Adapter for MacosAdapter {
    /// `deadline_in_kernel` is false: release is a userspace check before
    /// each send. See the field's documentation for what callers must do.
    fn capabilities(&self) -> AdapterCapabilities {
        AdapterCapabilities {
            receive_only_key_overlap: false,
            deadline_in_kernel: false,
        }
    }

    fn bind_relay(&mut self, listener: SocketAddr) -> io::Result<()> {
        MacosAdapter::bind_relay(self, listener)
    }

    fn receive_relay(
        &self,
        listener: SocketAddr,
        buffer: &mut [u8],
    ) -> io::Result<Option<(usize, SocketAddr)>> {
        MacosAdapter::receive_relay(self, listener, buffer)
    }

    fn kernel_endpoints(&self) -> io::Result<BTreeMap<PublicKey, Option<SocketAddr>>> {
        MacosAdapter::kernel_endpoints(self)
    }

    fn uninstall(&mut self) -> io::Result<()> {
        MacosAdapter::uninstall(self)
    }

    fn configure(&mut self, config: &InterfaceConfig) -> io::Result<()> {
        self.shared.close();
        if config.node != self.config.node
            || config.scope != self.config.scope
            || config.listen.port() == 0
            || self.prefix_for(config.listen.ip()).is_some()
        {
            return Err(invalid(
                "macOS mesh interface configuration differs from provisioning",
            ));
        }
        if self
            .shared
            .devices
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_some()
        {
            return Err(invalid("macOS mesh interface is already configured"));
        }
        for &local in &config.overlay_addresses {
            let prefix = self
                .prefix_for(local)
                .ok_or_else(|| invalid("local address outside the overlay prefix"))?;
            self.routing.get_mut().verify_guard(local, prefix)?;
        }
        for &prefix in &self.config.overlay_prefixes {
            let routing = self.routing.get_mut();
            routing.verify_guard(prefix.network, prefix)?;
            routing.verify_no_shadow(prefix, None)?;
        }
        // The block anchor holds before the utun exists: this adapter's
        // enable reference, the lo0 passes for its own addresses and no
        // utun pass until a grant. The owner record is written first.
        self.prepare_filter(&config.overlay_addresses)?;
        let udp = system::bind_udp(config.listen, self.underlay)?;
        let tunnel = Tunnel::open()?;
        // Before any pass can name the utun: from here on its name is held
        // until the pass anchor is empty, whatever ends this process.
        let sentinel = self
            .shared
            .filter
            .sentinel(&[tunnel.descriptor(), self.anchor_lock.as_raw_fd()])?;
        let tunnel = match self.open_tunnel(tunnel, config) {
            Ok(tunnel) => tunnel,
            Err(error) => {
                // No utun pass was loaded for it, so the anchor names it not.
                let _ = sentinel.release();
                return Err(error);
            }
        };
        // Fresh devices end a failure: no state survives from before.
        self.shared.reset(Some(Devices {
            tunnel,
            sentinel: Some(sentinel),
            udp,
            wire: Wire::new(&config.private_key, config.overlay_addresses.clone()),
            local: config.overlay_addresses.clone(),
            hosts: BTreeSet::new(),
            next_timer: Instant::now(),
            health: DataPlaneHealth::default(),
        }));
        Ok(())
    }

    fn set_gate(&mut self, gate: Option<Gate>) -> io::Result<()> {
        // Closing always succeeds, also with poisoned packet state.
        let Some(gate) = gate.filter(|gate| self.shared.now() < gate.deadline) else {
            self.shared.close();
            // Closed first, in process and without waiting on pfctl; then
            // the utun passes go, each pfctl run bounded. A failure here is
            // in the status and the watcher retries.
            let _ = self.shared.filter.withdraw();
            return Ok(());
        };
        let shared = Arc::clone(&self.shared);
        let _granting = Granting::start(&shared);
        let failed = || {
            shared.revoke();
            io::Error::other("macOS packet driver failed; uninstall and configure again")
        };
        if shared.failed.load(Ordering::SeqCst) {
            return Err(failed());
        }
        let unwatched = || {
            io::Error::other(
            "the macOS packet filter watcher is not running or has not verified pf since a stall",
        )
        };
        let (filter, utun, held) = {
            let mut devices = shared.devices()?;
            if shared.sentinel_ended(&mut devices) || shared.filter.enforcement().sentinel_lost {
                return Err(io::Error::other(
                    "the macOS pass anchor sentinel ended; uninstall and configure again",
                ));
            }
            let filter = shared.watched_epoch().ok_or_else(unwatched)?;
            let devices = devices
                .as_ref()
                .ok_or_else(|| invalid("no macOS utun is configured"))?;
            let held = match &devices.sentinel {
                Some(sentinel) => sentinel.cleanup_fence()?,
                None => None,
            };
            (
                filter,
                devices.tunnel.name().to_string_lossy().into_owned(),
                held,
            )
        };
        // Do not hold the devices lock across pfctl. The child retains a
        // copy of the cleanup pipe so the sentinel cannot flush before
        // this load has finished, even if the adapter dies.
        shared.filter.grant(&utun, held.as_ref())?;
        drop(held);
        let mut devices = shared.devices()?;
        if shared.failed.load(Ordering::SeqCst) {
            return Err(failed());
        }
        // Route messages so far are covered by the full scan below; the
        // driver reacts to any later one.
        let routes = shared.sync_routes();
        let verified = devices
            .as_ref()
            .ok_or_else(|| invalid("no macOS utun is configured"))
            .and_then(|devices| self.verify_routes(devices));
        // Without a live sentinel, a crash from here on would release the
        // utun name while a pass names it.
        if shared.sentinel_ended(&mut devices) {
            return Err(io::Error::other(
                "the macOS pass anchor sentinel ended; uninstall and configure again",
            ));
        }
        let relay = shared.relay()?;
        let mut admission = shared.admission()?;
        if let Err(error) = verified {
            admission.grant = None;
            return Err(error);
        }
        admit(
            &shared,
            devices.as_mut().unwrap(),
            &relay,
            &mut admission,
            gate,
            routes,
            filter,
        )
        .map(drop)
    }

    fn install(&mut self, enforcement: &Enforcement) -> io::Result<()> {
        let shared = Arc::clone(&self.shared);
        let mut devices = shared.devices()?;
        {
            let mut admission = shared.admission()?;
            admission.grant = None;
            admission.stamp = None;
        }
        let devices = devices
            .as_mut()
            .ok_or_else(|| invalid("no macOS utun is configured"))?;
        let desired = routes(enforcement, &self.config.overlay_prefixes, &devices.local)?;
        devices
            .wire
            .replace(enforcement.peers.keys().copied(), desired)?;
        let routing = self.routing.get_mut();
        let removed: Vec<_> = devices
            .hosts
            .iter()
            .copied()
            .filter(|address| !devices.wire.routes().contains_key(address))
            .collect();
        for address in removed {
            routing.delete(&devices.tunnel, address)?;
            devices.hosts.remove(&address);
        }
        for &address in devices.wire.routes().keys() {
            if !devices.hosts.contains(&address) {
                let prefix = self
                    .config
                    .overlay_prefixes
                    .iter()
                    .copied()
                    .find(|prefix| prefix.contains(address))
                    .unwrap();
                routing.verify_guard(address, prefix)?;
                routing.add(&devices.tunnel, address)?;
                devices.hosts.insert(address);
            }
            routing.verify_host(&devices.tunnel, address)?;
        }
        let owned = Owned {
            tunnel: devices.tunnel.index(),
            hosts: &devices.hosts,
            local: &devices.local,
        };
        for &prefix in &self.config.overlay_prefixes {
            routing.verify_no_shadow(prefix, Some(&owned))?;
        }
        shared.admission()?.stamp = Some(enforcement.stamp);
        Ok(())
    }

    fn read_back(&self) -> io::Result<Option<Enforcement>> {
        // Before the devices lock, so the driver never waits on pfctl. A
        // failure moves the filter epoch and so closes admission.
        self.shared.filter.verify()?;
        let devices = self.shared.devices()?;
        let Some(stamp) = self.shared.admission()?.stamp else {
            return Ok(None);
        };
        let devices = devices
            .as_ref()
            .ok_or_else(|| invalid("no macOS utun is configured"))?;
        self.verify_routes(devices)?;
        read_back(
            stamp,
            devices.wire.endpoints().map(|(key, _)| key),
            devices.wire.routes(),
        )
        .map(Some)
    }

    fn peer_stats(&self, peer: PeerIdentity) -> io::Result<Option<PeerStats>> {
        Ok(self
            .shared
            .devices()?
            .as_ref()
            .and_then(|devices| devices.wire.stats(peer.public_key, self.shared.now())))
    }

    fn set_path(&mut self, peer: PeerIdentity, path: Option<Path>) -> io::Result<()> {
        let endpoint = path.map(|path| match path {
            Path::Direct(endpoint) | Path::Relay { endpoint, .. } => endpoint,
        });
        if endpoint.is_some_and(|endpoint| self.prefix_for(endpoint.ip()).is_some()) {
            self.shared.close();
            return Err(invalid("WireGuard endpoint is inside the overlay"));
        }
        let mut devices = self.shared.devices()?;
        let result = devices
            .as_mut()
            .ok_or_else(|| invalid("no macOS utun is configured"))
            .and_then(|devices| devices.wire.set_endpoint(peer.public_key, endpoint));
        if result.is_err() {
            self.shared.revoke();
        }
        result
    }

    fn revoke_relay(&mut self, _pair: Pair) -> io::Result<()> {
        // This adapter holds no cached relay permits or pending send queue.
        Ok(())
    }

    fn admission(&self) -> u64 {
        let mut state = self.shared.filter.enforcement();
        Shared::expire_watch(&mut state, self.shared.watch_now());
        self.shared
            .admissions
            .load(Ordering::SeqCst)
            .wrapping_add(state.epoch)
    }

    fn send_relay(&mut self, packet: RelayDatagram<'_>) -> io::Result<bool> {
        let destination = match packet.direction {
            crate::Direction::FirstToSecond => packet.registration.endpoints[1],
            crate::Direction::SecondToFirst => packet.registration.endpoints[0],
        };
        if packet.registration.scope != self.config.scope
            || packet.registration.relay != self.config.node
            || packet.destination != destination
            || self.prefix_for(packet.destination.ip()).is_some()
            || !(1..=MAX_DATAGRAM_BYTES).contains(&packet.payload.len())
        {
            return Ok(false);
        }
        let relay = self.shared.relay()?;
        let socket = relay
            .get(&packet.registration.listener)
            .ok_or_else(|| invalid("unknown macOS relay listener"))?;
        // The monitor lock is held from reading the route messages through
        // the send. Any thread that reads a change bumps the generation
        // under this lock, so each change is ordered wholly before this
        // check, which then refuses, or wholly after the send.
        let Ok(monitor) = self.shared.monitor.lock() else {
            self.shared.revoke();
            return Ok(false);
        };
        let changed = self.shared.read_routes(&monitor);
        // Checked immediately before the syscall, as for overlay release:
        // the route generation and the packet filter epoch both. A refused
        // verification moves the epoch before the grant is revoked, so the
        // epoch is what refuses a send in between.
        let admitted = !changed
            && !self.shared.failed.load(Ordering::SeqCst)
            && self.shared.admission.lock().is_ok_and(|admission| {
                self.shared.current(&admission)
                    && admission.relay(
                        self.shared.now(),
                        packet.enforced,
                        packet.gate,
                        packet.registration.deadline,
                    )
            });
        let sent = if admitted {
            #[cfg(test)]
            TestHooks::run(&self.shared.test.relay_send);
            nonblocking(socket.send_to(packet.payload, packet.destination))
        } else {
            Ok(None)
        };
        drop(monitor);
        if changed {
            self.shared.revoke();
        }
        Ok(sent? == Some(packet.payload.len()))
    }

    /// Start the one thread that encrypts, decrypts and releases overlay
    /// packets. A second driver is refused while one runs. Each driver has
    /// its own stop state, so an old handle can stop only its own thread.
    /// When the driver fails or panics it closes admission and the adapter
    /// stays closed until it is uninstalled and configured again.
    fn packet_driver(&mut self) -> io::Result<Option<PacketDriver>> {
        if self.shared.driving.swap(true, Ordering::SeqCst) {
            return Err(invalid("a macOS packet driver is already running"));
        }
        if self.shared.failed.load(Ordering::SeqCst) {
            self.shared.driving.store(false, Ordering::SeqCst);
            return Err(io::Error::other(
                "macOS packet driver failed; uninstall and configure again",
            ));
        }
        let stop = Arc::new(AtomicBool::new(false));
        let shared = Arc::clone(&self.shared);
        let (done, finished) = mpsc::channel::<()>();
        // The handle holds only its own stop flag, the join handle and the
        // adapter's stopper slot: an old handle keeps no descriptor alive.
        // Once the adapter is dropped the slot is empty, and so is the thread.
        let stopper = Arc::clone(&self.stoppers);
        let own = Arc::clone(&stop);
        let driver = PacketDriver::spawn(
            "canaveral-mesh-macos",
            move || {
                stop.store(true, Ordering::SeqCst);
                let slot = stopper.lock().unwrap_or_else(PoisonError::into_inner);
                // The strong reference ends before the slot lock is released.
                if let Some(shared) = slot.as_ref().and_then(std::sync::Weak::upgrade) {
                    #[cfg(test)]
                    TestHooks::run(&shared.test.stopping);
                    shared.wake();
                }
            },
            move || {
                let result =
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run(&shared, &own)))
                        .unwrap_or_else(|_| Err(io::Error::other("macOS packet driver panicked")));
                if result.is_err() {
                    shared.fail();
                }
                shared.driving.store(false, Ordering::SeqCst);
                drop(shared);
                drop(done);
                result
            },
        );
        if driver.is_err() {
            self.shared.driving.store(false, Ordering::SeqCst);
        }
        self.workers
            .retain(|worker| matches!(worker.try_recv(), Err(mpsc::TryRecvError::Empty)));
        self.workers.push(finished);
        driver.map(Some)
    }
}

#[cfg(all(test, feature = "macos-wire-tests"))]
mod qualification;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::macos::filter::tests::{Model, ModelPf};
    use crate::macos::filter::{block_rules, pass_rules, FilterRefusal, BLOCK_ANCHOR};

    fn modelled_filter(model: &Arc<Model>) -> PacketFilter {
        PacketFilter::new(
            Arc::clone(model) as Arc<dyn Pfctl>,
            Arc::clone(model) as Arc<dyn Provisioning>,
            vec![prefix()],
            Uuid::from_u128(1),
        )
    }

    #[test]
    fn owner_lock_excludes_a_second_open_until_drop() {
        let runtime = private_runtime();
        let directory = RuntimeDirectory::open(runtime.path(), system::service_user()).unwrap();
        let owner = lock_owner(&directory, "node.lock", "lo0").unwrap();
        let held = lock_owner(&directory, "node.lock", "lo0").unwrap_err();
        assert_eq!(held.kind(), io::ErrorKind::WouldBlock);
        assert!(held.to_string().contains("acquire mesh owner lock"));

        drop(owner);
        let mut replacement = None;
        released("the owner lock after drop", || {
            replacement = lock_owner(&directory, "node.lock", "lo0").ok();
            replacement.is_some()
        });
    }

    pub(super) fn private_runtime() -> tempfile::TempDir {
        use std::os::unix::fs::PermissionsExt;
        let runtime = tempfile::tempdir().unwrap();
        std::fs::set_permissions(runtime.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        runtime
    }

    /// An adapter on a Mac as provisioning leaves it, with pf modelled.
    fn unprivileged(runtime: &std::path::Path) -> MacosAdapter {
        unprivileged_with(runtime, Model::provisioned(&[prefix()]))
    }

    fn unprivileged_with(runtime: &std::path::Path, pf: Arc<Model>) -> MacosAdapter {
        MacosAdapter::open_with(
            MacosConfig {
                scope: scope(),
                node: Uuid::from_u128(2),
                overlay_prefixes: vec![prefix()],
                underlay: "lo0".into(),
                runtime: runtime.into(),
                provisioning: "/nonexistent/modelled".into(),
                #[cfg(feature = "macos-wire-tests")]
                fixture_peers: Vec::new(),
            },
            MacosClock::open().unwrap(),
            Arc::clone(&pf) as Arc<dyn Pfctl>,
            pf,
            &anchors(runtime),
        )
        .unwrap()
    }

    /// The anchor lock directory for one test: a private one beside its
    /// runtime directory, so tests never share a lock.
    fn anchors(runtime: &std::path::Path) -> std::path::PathBuf {
        runtime.join("anchors")
    }

    fn scope() -> Scope {
        Scope {
            installation: Uuid::from_u128(17),
            epoch: 1,
        }
    }

    fn until(what: &str, mut done: impl FnMut() -> bool) {
        let deadline = Instant::now() + std::time::Duration::from_secs(5);
        while !done() {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    /// Wait at most 100 ms for a descriptor the adapter closed to be gone.
    /// A process another test spawns at that moment briefly holds a copy of
    /// every descriptor of this one until its exec closes them, which is
    /// microseconds; a descriptor the adapter really kept stays held.
    fn released(what: &str, mut gone: impl FnMut() -> bool) {
        let deadline = Instant::now() + std::time::Duration::from_millis(100);
        while !gone() {
            assert!(Instant::now() < deadline, "{what} is still held");
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    }

    #[test]
    fn runtime_directory_is_checked_before_its_lock_is_trusted() {
        use std::os::unix::fs::PermissionsExt;
        let runtime = tempfile::tempdir().unwrap();
        std::fs::set_permissions(runtime.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
        let config = MacosConfig {
            scope: scope(),
            node: Uuid::from_u128(2),
            overlay_prefixes: vec![OverlayPrefix::new([198, 18, 221, 0].into(), 24).unwrap()],
            underlay: "lo0".into(),
            runtime: runtime.path().into(),
            provisioning: "/nonexistent".into(),
            #[cfg(feature = "macos-wire-tests")]
            fixture_peers: Vec::new(),
        };
        let error = MacosAdapter::open(config, MacosClock::open().unwrap())
            .err()
            .expect("a group-readable runtime directory is refused");
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert!(std::fs::read_dir(runtime.path()).unwrap().next().is_none());
    }

    #[test]
    fn one_packet_driver_runs_until_stopped_or_the_adapter_drops() {
        let runtime = private_runtime();
        let mut adapter = unprivileged(runtime.path());
        let driver = adapter
            .packet_driver()
            .unwrap()
            .expect("macOS moves packets in userspace");
        let second = adapter
            .packet_driver()
            .err()
            .expect("a second driver is refused");
        assert!(second.to_string().contains("already running"));
        driver.stop().unwrap();
        let driver = adapter.packet_driver().unwrap().unwrap();
        assert!(!driver.is_finished());
        drop(adapter);
        until("driver exit after adapter drop", || driver.is_finished());
        driver.stop().unwrap();
    }

    #[test]
    fn packet_driver_panic_closes_admission_and_relay_release() {
        let runtime = private_runtime();
        let mut adapter = unprivileged(runtime.path());
        let (first, second) = (
            UdpSocket::bind("127.0.0.1:0").unwrap(),
            UdpSocket::bind("127.0.0.1:0").unwrap(),
        );
        second
            .set_read_timeout(Some(std::time::Duration::from_secs(2)))
            .unwrap();
        let listener = (0..16)
            .find_map(|_| {
                let free = UdpSocket::bind("127.0.0.1:0")
                    .unwrap()
                    .local_addr()
                    .unwrap();
                adapter.bind_relay(free).ok().map(|()| free)
            })
            .expect("bind a loopback relay listener");
        let now = adapter.shared.now();
        let stamp = crate::AppliedRevision {
            epoch: 1,
            revision: 1,
        };
        let gate = Gate {
            deadline: now + std::time::Duration::from_secs(60),
            required_revision: 1,
            epoch: 1,
        };
        {
            let mut admission = adapter.shared.admission.lock().unwrap();
            admission.stamp = Some(stamp);
            admission.grant = Some(gate);
            admission.filter = adapter.shared.filter.epoch();
        }
        let identity = |node: u128, key: u8| PeerIdentity {
            node: Uuid::from_u128(node),
            incarnation: 1,
            public_key: [key; 32],
        };
        let endpoints = [first.local_addr().unwrap(), second.local_addr().unwrap()];
        let registration = crate::Registration {
            scope: scope(),
            relay: Uuid::from_u128(2),
            revision: 1,
            pair: Pair::new(identity(1, 1), identity(3, 3)).unwrap(),
            sequence: 1,
            listener,
            endpoints,
            deadline: gate.deadline,
        };
        let payload = b"relay release after a driver panic";
        let datagram = || RelayDatagram {
            registration,
            enforced: stamp,
            gate,
            direction: crate::Direction::FirstToSecond,
            destination: endpoints[1],
            payload,
        };

        let driver = adapter.packet_driver().unwrap().unwrap();
        assert!(adapter.send_relay(datagram()).unwrap());
        let mut buffer = [0; 64];
        let (size, from) = second.recv_from(&mut buffer).unwrap();
        assert_eq!((&buffer[..size], from), (&payload[..], listener));

        adapter
            .shared
            .test
            .inject_panic
            .store(true, Ordering::SeqCst);
        adapter.shared.wake();
        until("driver exit after an injected panic", || {
            driver.is_finished()
        });
        assert_eq!(adapter.shared.admission.lock().unwrap().grant, None);
        assert!(!adapter.send_relay(datagram()).unwrap());
        assert!(adapter.set_gate(Some(gate)).is_err());
        assert!(adapter.set_gate(None).is_ok());
        assert!(adapter
            .packet_driver()
            .err()
            .expect("no driver after a failure")
            .to_string()
            .contains("uninstall and configure"));
        let ended = driver.stop().unwrap_err();
        assert!(ended.to_string().contains("panicked"), "{ended}");
        // The panic poisoned the packet state. Teardown still completes.
        adapter.uninstall().unwrap();
        second.set_nonblocking(true).unwrap();
        assert!(nonblocking(second.recv_from(&mut buffer))
            .unwrap()
            .is_none());
    }

    use crate::PrivateKey;
    use gotatun::x25519;
    use std::os::fd::OwnedFd;
    use std::os::unix::net::UnixDatagram;
    use std::time::Duration;

    fn key(private: u8) -> PublicKey {
        *x25519::PublicKey::from(&x25519::StaticSecret::from([private; 32])).as_bytes()
    }

    fn ip(node: u8) -> IpAddr {
        [198, 18, 221, node].into()
    }

    fn prefix() -> OverlayPrefix {
        OverlayPrefix::new(ip(0), 24).unwrap()
    }

    fn packet(source: u8, destination: u8) -> [u8; 21] {
        let mut bytes = [0; 21];
        bytes[0] = 0x45;
        bytes[3] = 21;
        bytes[8] = 64;
        bytes[9] = 253;
        bytes[12..16].copy_from_slice(&[198, 18, 221, source]);
        bytes[16..20].copy_from_slice(&[198, 18, 221, destination]);
        bytes[20] = 27;
        bytes
    }

    fn frame(packet: &[u8]) -> Vec<u8> {
        [&libc::AF_INET.to_be_bytes()[..], packet].concat()
    }

    fn network(output: Option<Output>) -> (SocketAddr, Vec<u8>) {
        match output {
            Some(Output::Network(destination, packet)) => (destination, packet.as_ref().to_vec()),
            _ => panic!("expected a datagram for the network"),
        }
    }

    /// The adapter's data plane with a socketpair standing in for the utun,
    /// and a peer `Wire` on its own loopback socket, with a session up.
    struct Plane {
        shared: Arc<Shared>,
        devices: Devices,
        utun: UnixDatagram,
        peer: Wire,
        peer_udp: UdpSocket,
        stamp: crate::AppliedRevision,
    }

    impl Plane {
        fn new() -> Self {
            Self::with_filter(&Model::provisioned(&[prefix()]))
        }

        /// A plane whose packet filter is node 1's pass anchor on `model`.
        fn with_filter(model: &Arc<Model>) -> Self {
            let shared = Arc::new(
                Shared::new(
                    MacosClock::open().unwrap(),
                    vec![prefix()],
                    modelled_filter(model),
                )
                .unwrap(),
            );
            // No watcher thread runs here: the plane stands in for a live
            // one whose heartbeat never ages.
            shared.filter.enforcement().watch_started = Some(u64::MAX);
            let (ours, utun) = UnixDatagram::pair().unwrap();
            ours.set_nonblocking(true).unwrap();
            utun.set_nonblocking(true).unwrap();
            let tunnel = Tunnel::for_test(File::from(OwnedFd::from(ours)), c"lo0").unwrap();
            let udp = UdpSocket::bind("127.0.0.1:0").unwrap();
            udp.set_nonblocking(true).unwrap();
            let peer_udp = UdpSocket::bind("127.0.0.1:0").unwrap();
            peer_udp.set_nonblocking(true).unwrap();
            let mut wire = Wire::new(&PrivateKey::new([11; 32]), [ip(1)].into());
            wire.replace([key(22)], [(ip(2), key(22))].into()).unwrap();
            wire.set_endpoint(key(22), Some(peer_udp.local_addr().unwrap()))
                .unwrap();
            let mut peer = Wire::new(&PrivateKey::new([22; 32]), [ip(2)].into());
            peer.replace([key(11)], [(ip(1), key(11))].into()).unwrap();
            peer.set_endpoint(key(11), Some(udp.local_addr().unwrap()))
                .unwrap();
            let mut plane = Self {
                shared,
                devices: Devices {
                    tunnel,
                    udp,
                    wire,
                    local: [ip(1)].into(),
                    hosts: [ip(2)].into(),
                    // Timers stay out of these single-batch tests.
                    next_timer: Instant::now() + Duration::from_secs(3600),
                    health: DataPlaneHealth::default(),
                    sentinel: None,
                },
                utun,
                peer,
                peer_udp,
                stamp: crate::AppliedRevision {
                    epoch: 1,
                    revision: 1,
                },
            };
            // Handshake directly between the two wires.
            let (_, init) = network(plane.devices.wire.outgoing(&packet(1, 2)));
            let ours = plane.devices.udp.local_addr().unwrap();
            let (_, response) = network(plane.peer.incoming(ours, &init));
            let theirs = plane.peer_udp.local_addr().unwrap();
            let _ = plane.devices.wire.incoming(theirs, &response);
            assert!(plane.handshake().is_some());
            plane
        }

        fn gate(&self, millis: u64) -> Gate {
            Gate {
                deadline: self.shared.now() + Duration::from_millis(millis),
                required_revision: 1,
                epoch: 1,
            }
        }

        fn open(&self, millis: u64) {
            let mut admission = self.shared.admission.lock().unwrap();
            admission.routes = self.shared.routes.load(Ordering::SeqCst);
            admission.filter = self.shared.filter.epoch();
            admission.stamp = Some(self.stamp);
            admission.grant = Some(self.gate(millis));
        }

        fn handshake(&self) -> Option<Tick> {
            self.devices
                .wire
                .stats(key(22), self.shared.now())?
                .last_handshake
        }

        /// Queue a plaintext frame in the utun and an encrypted datagram
        /// from the peer at the adapter's socket, and wait until both are
        /// readable.
        fn queue(&mut self) {
            queue_inputs(
                &self.utun,
                &mut self.peer,
                &self.peer_udp,
                &self.devices.udp,
            );
        }

        fn admit(&mut self, gate: Gate) -> Admitted {
            self.admit_with(gate, &BTreeMap::new()).unwrap()
        }

        /// What set_gate does once the route scan has passed.
        fn admit_with(
            &mut self,
            gate: Gate,
            relay: &BTreeMap<SocketAddr, UdpSocket>,
        ) -> io::Result<Admitted> {
            let routes = self.shared.sync_routes();
            let mut admission = self.shared.admission.lock().unwrap();
            admit(
                &self.shared,
                &mut self.devices,
                relay,
                &mut admission,
                gate,
                routes,
                self.shared.filter.epoch(),
            )
        }

        /// Queue one encrypted datagram from the peer and wait until the
        /// adapter's socket can read it.
        fn queue_from_peer(&mut self) {
            let (destination, data) = network(self.peer.outgoing(&packet(2, 1)));
            self.peer_udp.send_to(&data, destination).unwrap();
            let mut buffer = [0; 1];
            until("the datagram from the peer", || {
                nonblocking(self.devices.udp.peek_from(&mut buffer))
                    .unwrap()
                    .is_some()
            });
        }

        fn health(&self) -> DataPlaneHealth {
            self.devices.health
        }

        fn attempts(&self, direction: Direction) -> u64 {
            self.shared.test.attempts[direction as usize].load(Ordering::SeqCst)
        }

        /// What one driver batch releases: datagrams to the peer and frames
        /// written to the utun. Loopback UDP delivery is asynchronous, so
        /// the count ends at a marker sent on the same path after the batch.
        fn released(&mut self) -> (usize, usize) {
            drive_devices(&self.shared, &mut self.devices).unwrap();
            const MARKER: &[u8] = b"end of batch";
            self.devices
                .udp
                .send_to(MARKER, self.peer_udp.local_addr().unwrap())
                .unwrap();
            let mut buffer = [0; 2048];
            let mut network = 0;
            let mut ended = false;
            until("the end-of-batch marker", || {
                while let Some((size, _)) =
                    nonblocking(self.peer_udp.recv_from(&mut buffer)).unwrap()
                {
                    if &buffer[..size] == MARKER {
                        ended = true;
                        break;
                    }
                    network += 1;
                }
                ended
            });
            let mut tunnel = 0;
            while nonblocking(self.utun.recv(&mut buffer)).unwrap().is_some() {
                tunnel += 1;
            }
            (network, tunnel)
        }
    }

    fn queue_inputs(utun: &UnixDatagram, peer: &mut Wire, peer_udp: &UdpSocket, udp: &UdpSocket) {
        utun.send(&frame(&packet(1, 2))).unwrap();
        let (destination, data) = network(peer.outgoing(&packet(2, 1)));
        assert_eq!(destination, udp.local_addr().unwrap());
        peer_udp.send_to(&data, destination).unwrap();
        let mut buffer = [0; 1];
        until("the queued datagram", || {
            nonblocking(udp.peek_from(&mut buffer)).unwrap().is_some()
        });
    }

    #[test]
    fn renewal_without_a_stall_keeps_sessions_and_queued_traffic() {
        // The control for the stalled case: the same backlog is released.
        let mut plane = Plane::new();
        plane.open(1_000);
        plane.queue();
        assert_eq!(plane.admit(plane.gate(60_000)), Admitted::Renewed);
        assert!(plane.handshake().is_some(), "a renewal cleared sessions");
        assert_eq!(plane.released(), (1, 1));
    }

    #[test]
    fn renewal_stalled_past_the_old_deadline_is_a_fresh_admission() {
        let mut plane = Plane::new();
        plane.open(1_000);
        plane.queue();
        let next = plane.gate(60_000);
        // The stall falls between the continuity decision and the
        // assignment, and crosses the old deadline.
        let shared = Arc::clone(&plane.shared);
        *plane.shared.test.renewal.lock().unwrap() = Some(Box::new(move || {
            shared.test.skew(Duration::from_secs(2));
        }));
        assert_eq!(plane.admit(next), Admitted::Fresh);
        assert_eq!(plane.handshake(), None, "sessions were not cleared");
        assert_eq!(
            plane.released(),
            (0, 0),
            "backlog from the lapsed grant was released"
        );
        assert_eq!(plane.shared.admission.lock().unwrap().grant, Some(next));
    }

    #[test]
    fn fresh_admission_discards_input_that_arrives_during_the_drain() {
        let mut plane = Plane::new();
        {
            let mut admission = plane.shared.admission.lock().unwrap();
            admission.stamp = Some(plane.stamp);
        }
        // A frame queued before admission, and more input that lands after
        // the utun queue was first drained and before the UDP queue is.
        plane.utun.send(&frame(&packet(1, 2))).unwrap();
        let utun = plane.utun.try_clone().unwrap();
        let peer_udp = plane.peer_udp.try_clone().unwrap();
        let udp = plane.devices.udp.try_clone().unwrap();
        let mut peer = Wire::new(&PrivateKey::new([22; 32]), [ip(2)].into());
        peer.replace([key(11)], [(ip(1), key(11))].into()).unwrap();
        peer.set_endpoint(key(11), Some(udp.local_addr().unwrap()))
            .unwrap();
        *plane.shared.test.drain.lock().unwrap() = Some(Box::new(move || {
            utun.send(&frame(&packet(1, 2))).unwrap();
            let (_, init) = network(peer.outgoing(&packet(2, 1)));
            peer_udp.send_to(&init, udp.local_addr().unwrap()).unwrap();
            let mut buffer = [0; 1];
            until("the datagram sent during the drain", || {
                nonblocking(udp.peek_from(&mut buffer)).unwrap().is_some()
            });
        }));
        assert_eq!(plane.admit(plane.gate(60_000)), Admitted::Fresh);
        assert!(
            plane.shared.test.drain.lock().unwrap().is_none(),
            "drain hook ran"
        );
        assert_eq!(
            plane.released(),
            (0, 0),
            "input from before the gate opened was released"
        );
        assert_eq!(plane.handshake(), None);
    }

    #[test]
    fn an_old_driver_handle_cannot_stop_its_replacement() {
        let runtime = private_runtime();
        let mut adapter = unprivileged(runtime.path());
        let old = adapter.packet_driver().unwrap().unwrap();
        adapter
            .shared
            .test
            .inject_panic
            .store(true, Ordering::SeqCst);
        adapter.shared.wake();
        until("the failed driver to end", || old.is_finished());
        // What configure does with fresh devices after uninstall.
        adapter.uninstall().unwrap();
        adapter.shared.reset(None);
        let new = adapter.packet_driver().unwrap().unwrap();
        drop(old);
        let passes = adapter.shared.test.passes.load(Ordering::SeqCst);
        adapter.shared.wake();
        until("the new driver to keep running", || {
            adapter.shared.test.passes.load(Ordering::SeqCst) > passes
        });
        assert!(!new.is_finished());
        new.stop().unwrap();
    }

    #[test]
    fn drive_panic_closes_admission_and_relay_like_the_driver() {
        let runtime = private_runtime();
        let mut adapter = unprivileged(runtime.path());
        {
            let mut admission = adapter.shared.admission.lock().unwrap();
            admission.filter = adapter.shared.filter.epoch();
            admission.stamp = Some(crate::AppliedRevision {
                epoch: 1,
                revision: 1,
            });
            admission.grant = Some(Gate {
                deadline: adapter.shared.now() + Duration::from_secs(60),
                required_revision: 1,
                epoch: 1,
            });
        }
        assert!(adapter.shared.admits());
        adapter.drive().unwrap();
        adapter
            .shared
            .test
            .inject_panic
            .store(true, Ordering::SeqCst);
        let error = adapter.drive().unwrap_err();
        assert!(error.to_string().contains("panicked"), "{error}");
        assert!(adapter.shared.failed.load(Ordering::SeqCst));
        assert_eq!(adapter.shared.admission.lock().unwrap().grant, None);
        assert!(adapter.drive().is_err());
        assert!(adapter.packet_driver().is_err());
    }

    #[test]
    fn persistent_send_errors_close_after_a_bound_and_path_errors_do_not_count() {
        let mut health = OutputHealth::default();
        let now = Tick::ZERO;
        let refused = || Err(io::Error::from_raw_os_error(libc::EIO));
        for _ in 0..1000 {
            for errno in [
                libc::ENOBUFS,
                libc::EHOSTUNREACH,
                libc::ENETUNREACH,
                libc::EHOSTDOWN,
                libc::ENETDOWN,
            ] {
                health
                    .record(now, Err(io::Error::from_raw_os_error(errno)))
                    .unwrap();
            }
            health
                .record(now, Err(io::ErrorKind::WouldBlock.into()))
                .unwrap();
        }
        assert_eq!(health.errors, 0, "path errors counted toward the limit");
        assert_eq!(health.unavailable, 6000);
        for _ in 1..SEND_FAILURE_LIMIT {
            health.record(now, refused()).unwrap();
        }
        health.record(now, Ok(())).unwrap();
        assert_eq!(health, OutputHealth::default(), "a success resets");
        for _ in 1..SEND_FAILURE_LIMIT {
            health.record(now, refused()).unwrap();
        }
        let error = health.record(now, refused()).unwrap_err();
        assert!(error.to_string().contains("32 times in a row"), "{error}");
    }

    #[test]
    fn an_unavailable_direction_backs_off_alone_with_a_growing_capped_interval() {
        let mut plane = Plane::new();
        plane.open(600_000);
        // Only the skew moves the clock, so no backoff lapses on its own.
        let now = plane.shared.clock.now().as_nanos() as u64;
        plane.shared.test.frozen_nanos.store(now, Ordering::SeqCst);
        let network = Direction::Network;
        plane.shared.test.send_errno[network as usize].store(libc::ENOBUFS, Ordering::SeqCst);
        // Each failure drops its datagram; the direction keeps trying until
        // the failures persist.
        for _ in 0..UNAVAILABLE_BEFORE_BACKOFF {
            plane.utun.send(&frame(&packet(1, 2))).unwrap();
        }
        assert_eq!(plane.released(), (0, 0));
        assert_eq!(
            plane.attempts(network),
            u64::from(UNAVAILABLE_BEFORE_BACKOFF)
        );
        let backing = plane.health().network;
        assert_eq!(backing.backoff, BACKOFF_FIRST);
        assert_eq!(backing.unavailable, UNAVAILABLE_BEFORE_BACKOFF);
        assert_eq!(backing.errors, 0);

        // During the backoff, utun input is dropped without a send
        // attempt, while the other direction still delivers.
        for _ in 0..5 {
            plane.utun.send(&frame(&packet(1, 2))).unwrap();
        }
        plane.queue_from_peer();
        assert_eq!(plane.released(), (0, 1));
        assert_eq!(
            plane.attempts(network),
            u64::from(UNAVAILABLE_BEFORE_BACKOFF)
        );
        assert_eq!(plane.attempts(Direction::Tunnel), 1);
        assert_eq!(plane.health().network.skipped, 5);
        assert_eq!(plane.health().tunnel, OutputHealth::default());

        // Each further failed attempt doubles the interval, up to the cap.
        let mut expected = BACKOFF_FIRST;
        while expected < BACKOFF_LIMIT {
            plane.shared.test.skew(plane.health().network.backoff);
            plane.utun.send(&frame(&packet(1, 2))).unwrap();
            assert_eq!(plane.released(), (0, 0));
            expected = (expected * 2).min(BACKOFF_LIMIT);
            assert_eq!(plane.health().network.backoff, expected);
        }
        plane.shared.test.skew(BACKOFF_LIMIT);
        plane.utun.send(&frame(&packet(1, 2))).unwrap();
        assert_eq!(plane.released(), (0, 0));
        assert_eq!(plane.health().network.backoff, BACKOFF_LIMIT);
        let attempts = plane.attempts(network);

        // Once the path recovers, the first send after the interval succeeds
        // and resets this direction only; the skipped total remains.
        plane.shared.test.send_errno[network as usize].store(0, Ordering::SeqCst);
        plane.utun.send(&frame(&packet(1, 2))).unwrap();
        assert_eq!(plane.released(), (0, 0), "sent during the backoff");
        assert_eq!(plane.attempts(network), attempts);
        plane.shared.test.skew(BACKOFF_LIMIT);
        plane.utun.send(&frame(&packet(1, 2))).unwrap();
        assert_eq!(plane.released(), (1, 0));
        assert_eq!(
            plane.health().network,
            OutputHealth {
                skipped: 6,
                ..OutputHealth::default()
            }
        );

        // The utun direction backs off on its own count, at release, while
        // the network direction stays healthy.
        let tunnel = Direction::Tunnel;
        plane.shared.test.send_errno[tunnel as usize].store(libc::ENOBUFS, Ordering::SeqCst);
        for _ in 0..UNAVAILABLE_BEFORE_BACKOFF {
            plane.queue_from_peer();
            assert_eq!(plane.released(), (0, 0));
        }
        let attempts = plane.attempts(tunnel);
        assert_eq!(plane.health().tunnel.backoff, BACKOFF_FIRST);
        plane.queue_from_peer();
        assert_eq!(plane.released(), (0, 0));
        assert_eq!(plane.attempts(tunnel), attempts, "sent during the backoff");
        assert_eq!(plane.health().tunnel.skipped, 1);
        plane.utun.send(&frame(&packet(1, 2))).unwrap();
        assert_eq!(plane.released(), (1, 0));
        assert_eq!(plane.health().network.backoff, Duration::ZERO);
    }

    #[test]
    fn renewal_after_a_route_change_is_a_fresh_admission() {
        let mut plane = Plane::new();
        plane.open(60_000);
        plane.queue();
        // Another thread read a route change and has not yet closed the
        // grant: the grant admits nothing, and nothing continues from it.
        plane.shared.routes.fetch_add(1, Ordering::SeqCst);
        assert!(!plane.shared.admits());
        assert_eq!(plane.shared.open_for(), None);
        assert_eq!(plane.admit(plane.gate(60_000)), Admitted::Fresh);
        assert_eq!(plane.handshake(), None, "sessions were not cleared");
        assert_eq!(plane.released(), (0, 0));
        assert!(plane.shared.admits());
    }

    #[test]
    fn fresh_admission_discards_queued_relay_input() {
        let mut plane = Plane::new();
        plane.shared.admission.lock().unwrap().stamp = Some(plane.stamp);
        let listener = UdpSocket::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();
        plane
            .peer_udp
            .send_to(b"held relay payload", address)
            .unwrap();
        let mut buffer = [0; 64];
        until("the queued relay datagram", || {
            nonblocking(listener.peek_from(&mut buffer))
                .unwrap()
                .is_some()
        });
        let relay = BTreeMap::from([(address, listener)]);
        assert_eq!(
            plane.admit_with(plane.gate(60_000), &relay).unwrap(),
            Admitted::Fresh
        );
        assert!(
            nonblocking(relay[&address].recv_from(&mut buffer))
                .unwrap()
                .is_none(),
            "relay input from before the gate opened survived admission"
        );
    }

    /// A drain hook that keeps the utun queue busy: each pass it queues as
    /// many frames as fit, until `total` frames have been queued.
    fn feeder(
        shared: std::sync::Weak<Shared>,
        utun: UnixDatagram,
        fed: Arc<std::sync::atomic::AtomicUsize>,
        total: usize,
    ) -> Box<dyn FnOnce() + Send> {
        Box::new(move || {
            while fed.load(Ordering::SeqCst) < total {
                match utun.send(&frame(&packet(1, 2))) {
                    Ok(_) => fed.fetch_add(1, Ordering::SeqCst),
                    // A full local datagram queue reports either.
                    Err(error)
                        if error.kind() == io::ErrorKind::WouldBlock
                            || error.raw_os_error() == Some(libc::ENOBUFS) =>
                    {
                        break
                    }
                    Err(error) => panic!("feeding the utun: {error}"),
                };
            }
            if fed.load(Ordering::SeqCst) < total {
                if let Some(shared) = shared.upgrade() {
                    let next = feeder(Arc::downgrade(&shared), utun, fed, total);
                    *shared.test.drain.lock().unwrap() = Some(next);
                }
            }
        })
    }

    #[test]
    fn a_fence_that_never_empties_fails_the_grant() {
        let mut plane = Plane::new();
        plane.shared.admission.lock().unwrap().stamp = Some(plane.stamp);
        plane.utun.send(&frame(&packet(1, 2))).unwrap();
        let fed = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let total = FENCE_BUDGET + 64;
        *plane.shared.test.drain.lock().unwrap() = Some(feeder(
            Arc::downgrade(&plane.shared),
            plane.utun.try_clone().unwrap(),
            Arc::clone(&fed),
            total,
        ));
        let error = plane.admit_with(plane.gate(60_000), &BTreeMap::new());
        let error = error.expect_err("a busy fence admitted");
        assert!(error.to_string().contains("remained busy"), "{error}");
        assert_eq!(plane.shared.admission.lock().unwrap().grant, None);
        assert!(!plane.shared.admits());
        assert!(fed.load(Ordering::SeqCst) < total, "the budget never bound");
    }

    #[test]
    fn fresh_admission_keeps_draining_after_udp_input_in_the_last_pass() {
        // Nothing is queued before admission, so the only input of the
        // first pass is UDP. That read alone must keep the fence going for
        // the utun frame that arrived in the same pass.
        let mut plane = Plane::new();
        plane.shared.admission.lock().unwrap().stamp = Some(plane.stamp);
        let utun = plane.utun.try_clone().unwrap();
        let peer_udp = plane.peer_udp.try_clone().unwrap();
        let udp = plane.devices.udp.try_clone().unwrap();
        let mut peer = Wire::new(&PrivateKey::new([22; 32]), [ip(2)].into());
        peer.replace([key(11)], [(ip(1), key(11))].into()).unwrap();
        peer.set_endpoint(key(11), Some(udp.local_addr().unwrap()))
            .unwrap();
        *plane.shared.test.drain.lock().unwrap() = Some(Box::new(move || {
            utun.send(&frame(&packet(1, 2))).unwrap();
            let (_, init) = network(peer.outgoing(&packet(2, 1)));
            peer_udp.send_to(&init, udp.local_addr().unwrap()).unwrap();
            let mut buffer = [0; 1];
            until("the datagram sent during the drain", || {
                nonblocking(udp.peek_from(&mut buffer)).unwrap().is_some()
            });
        }));
        assert_eq!(plane.admit(plane.gate(60_000)), Admitted::Fresh);
        assert!(plane.shared.test.drain.lock().unwrap().is_none());
        assert_eq!(
            plane.released(),
            (0, 0),
            "a frame queued during the last drain pass was released"
        );
    }

    /// A relay registration through a bound loopback listener, with an open
    /// grant under the current route generation.
    struct RelayCase {
        second: UdpSocket,
        listener: SocketAddr,
        registration: crate::Registration,
        stamp: crate::AppliedRevision,
        gate: Gate,
        _first: UdpSocket,
    }

    impl RelayCase {
        fn new(adapter: &mut MacosAdapter) -> Self {
            let (first, second) = (
                UdpSocket::bind("127.0.0.1:0").unwrap(),
                UdpSocket::bind("127.0.0.1:0").unwrap(),
            );
            second
                .set_read_timeout(Some(std::time::Duration::from_secs(2)))
                .unwrap();
            let listener = (0..16)
                .find_map(|_| {
                    let free = free_port();
                    adapter.bind_relay(free).ok().map(|()| free)
                })
                .expect("bind a loopback relay listener");
            let stamp = crate::AppliedRevision {
                epoch: 1,
                revision: 1,
            };
            let gate = Gate {
                deadline: adapter.shared.now() + std::time::Duration::from_secs(60),
                required_revision: 1,
                epoch: 1,
            };
            {
                let mut admission = adapter.shared.admission.lock().unwrap();
                admission.stamp = Some(stamp);
                admission.grant = Some(gate);
                admission.routes = adapter.shared.routes.load(Ordering::SeqCst);
                admission.filter = adapter.shared.filter.epoch();
            }
            let identity = |node: u128, key: u8| PeerIdentity {
                node: Uuid::from_u128(node),
                incarnation: 1,
                public_key: [key; 32],
            };
            let endpoints = [first.local_addr().unwrap(), second.local_addr().unwrap()];
            let registration = crate::Registration {
                scope: scope(),
                relay: Uuid::from_u128(2),
                revision: 1,
                pair: Pair::new(identity(1, 1), identity(3, 3)).unwrap(),
                sequence: 1,
                listener,
                endpoints,
                deadline: gate.deadline,
            };
            Self {
                second,
                listener,
                registration,
                stamp,
                gate,
                _first: first,
            }
        }

        fn datagram<'a>(&self, payload: &'a [u8]) -> RelayDatagram<'a> {
            RelayDatagram {
                registration: self.registration,
                enforced: self.stamp,
                gate: self.gate,
                direction: crate::Direction::FirstToSecond,
                destination: self.registration.endpoints[1],
                payload,
            }
        }

        fn delivered(&self, payload: &[u8]) {
            let mut buffer = [0; 64];
            let (size, from) = self.second.recv_from(&mut buffer).unwrap();
            assert_eq!((&buffer[..size], from), (payload, self.listener));
        }
    }

    #[test]
    fn a_relay_send_reads_route_changes_before_it_sends() {
        let runtime = private_runtime();
        let mut adapter = unprivileged(runtime.path());
        let case = RelayCase::new(&mut adapter);
        let payload = b"relay payload";
        assert!(adapter.send_relay(case.datagram(payload)).unwrap());
        case.delivered(payload);

        // A route message still queued on the monitor: the caller thread
        // reads it before the send, with no driver running. Closing moves
        // the admission generation that relay receipts carry.
        let admission = Adapter::admission(&adapter);
        adapter
            .shared
            .test
            .route_change
            .store(true, Ordering::SeqCst);
        assert!(!adapter.send_relay(case.datagram(payload)).unwrap());
        assert_eq!(adapter.shared.admission.lock().unwrap().grant, None);
        assert!(Adapter::admission(&adapter) > admission);
        // Reopening the grant without a new scan admits nothing.
        adapter.shared.admission.lock().unwrap().grant = Some(case.gate);
        assert!(!adapter.send_relay(case.datagram(payload)).unwrap());

        // A grant under the current generation releases again, until
        // another thread reads a change and bumps the generation, even
        // before that thread closes the grant.
        adapter.shared.admission.lock().unwrap().routes =
            adapter.shared.routes.load(Ordering::SeqCst);
        assert!(adapter.send_relay(case.datagram(payload)).unwrap());
        case.delivered(payload);
        adapter.shared.routes.fetch_add(1, Ordering::SeqCst);
        assert!(adapter.shared.admission.lock().unwrap().grant.is_some());
        assert!(!adapter.send_relay(case.datagram(payload)).unwrap());
        assert!(!adapter.shared.admits());

        case.second.set_nonblocking(true).unwrap();
        let mut buffer = [0; 64];
        assert!(nonblocking(case.second.recv_from(&mut buffer))
            .unwrap()
            .is_none());
    }

    #[test]
    fn drop_joins_a_running_driver_and_closes_every_descriptor() {
        let runtime = private_runtime();
        let mut adapter = unprivileged(runtime.path());
        let udp = UdpSocket::bind("127.0.0.1:0").unwrap();
        udp.set_nonblocking(true).unwrap();
        let listen = udp.local_addr().unwrap();
        let (ours, utun) = UnixDatagram::pair().unwrap();
        ours.set_nonblocking(true).unwrap();
        adapter.shared.reset(Some(Devices {
            tunnel: Tunnel::for_test(File::from(OwnedFd::from(ours)), c"lo0").unwrap(),
            udp,
            wire: Wire::new(&PrivateKey::new([11; 32]), [ip(1)].into()),
            local: [ip(1)].into(),
            hosts: BTreeSet::new(),
            next_timer: Instant::now() + Duration::from_secs(3600),
            health: DataPlaneHealth::default(),
            sentinel: None,
        }));
        let relay = free_port();
        adapter.bind_relay(relay).unwrap();
        let shared = Arc::downgrade(&adapter.shared);
        let driver = adapter.packet_driver().unwrap().unwrap();
        let passes = adapter.shared.test.passes.load(Ordering::SeqCst);
        adapter.shared.wake();
        until("the driver to run", || {
            adapter.shared.test.passes.load(Ordering::SeqCst) > passes
        });

        // When drop returns, the driver has ended and released everything:
        // no wait is needed beyond the spawn window `released` allows.
        drop(adapter);
        assert!(shared.upgrade().is_none(), "the shared state outlived drop");
        assert!(driver.is_finished());
        released("the UDP port after drop", || {
            UdpSocket::bind(listen).is_ok()
        });
        released("the relay after drop", || UdpSocket::bind(relay).is_ok());
        released("the utun after drop", || utun.send(b"x").is_err());
        driver.stop().unwrap();
    }

    #[test]
    fn the_admission_generation_moves_on_every_close_and_fresh_admission_only() {
        let mut plane = Plane::new();
        let admissions = |plane: &Plane| plane.shared.admissions.load(Ordering::SeqCst);
        plane.open(1_000);
        let start = admissions(&plane);
        assert_eq!(plane.admit(plane.gate(60_000)), Admitted::Renewed);
        assert_eq!(admissions(&plane), start, "a renewal moved the generation");
        plane.shared.revoke();
        assert!(admissions(&plane) > start);
        let closed = admissions(&plane);
        assert_eq!(plane.admit(plane.gate(60_000)), Admitted::Fresh);
        assert!(admissions(&plane) > closed);
    }

    #[test]
    fn a_route_change_read_during_a_relay_send_is_ordered_after_it() {
        let runtime = private_runtime();
        let mut adapter = unprivileged(runtime.path());
        let case = RelayCase::new(&mut adapter);
        let payload = b"relay payload";
        let before = adapter.shared.routes.load(Ordering::SeqCst);
        // Between the admission check and the syscall, the driver reads a
        // route change. It must wait for the send: the check and the send
        // hold the lock the bump takes.
        let shared = Arc::clone(&adapter.shared);
        let (reader, finished) = mpsc::channel();
        *adapter.shared.test.relay_send.lock().unwrap() = Some(Box::new(move || {
            assert!(
                matches!(
                    shared.monitor.try_lock(),
                    Err(std::sync::TryLockError::WouldBlock)
                ),
                "a relay send checked and sent without the monitor lock"
            );
            shared.test.route_change.store(true, Ordering::SeqCst);
            let driver = Arc::clone(&shared);
            std::thread::spawn(move || {
                driver.sync_routes();
                reader.send(()).unwrap();
            });
            assert_eq!(shared.routes.load(Ordering::SeqCst), before);
        }));
        assert!(adapter.send_relay(case.datagram(payload)).unwrap());
        case.delivered(payload);
        finished.recv().unwrap();
        // The change took effect after the send, and refuses the next one.
        assert_eq!(adapter.shared.routes.load(Ordering::SeqCst), before + 1);
        assert!(!adapter.send_relay(case.datagram(payload)).unwrap());
        assert_eq!(adapter.shared.admission.lock().unwrap().grant, None);
    }

    #[test]
    fn a_concurrent_handle_stop_cannot_keep_the_shared_state_past_drop() {
        let runtime = private_runtime();
        let mut adapter = unprivileged(runtime.path());
        let shared = Arc::downgrade(&adapter.shared);
        let driver = adapter.packet_driver().unwrap().unwrap();
        // The handle's stop holds the shared state until released.
        let (entered, holding) = mpsc::channel();
        let (release, released) = mpsc::channel::<()>();
        *adapter.shared.test.stopping.lock().unwrap() = Some(Box::new(move || {
            entered.send(()).unwrap();
            released.recv().unwrap();
        }));
        let stopping = std::thread::spawn(move || driver.stop());
        holding.recv().unwrap();
        // Drop would wait for that stop: the stopper slot is held.
        assert!(matches!(
            adapter.stoppers.try_lock(),
            Err(std::sync::TryLockError::WouldBlock)
        ));
        let stoppers = Arc::clone(&adapter.stoppers);
        let dropping = std::thread::spawn(move || {
            drop(adapter);
            shared.upgrade().is_none()
        });
        release.send(()).unwrap();
        assert!(
            dropping.join().unwrap(),
            "the shared state outlived drop while a handle was stopping"
        );
        stopping.join().unwrap().unwrap();
        assert!(stoppers.lock().unwrap().is_none());
    }

    fn free_port() -> SocketAddr {
        UdpSocket::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
    }

    #[test]
    fn uninstall_and_drop_release_every_descriptor_while_an_old_handle_lives() {
        let runtime = private_runtime();
        let mut adapter = unprivileged(runtime.path());
        // What configure hands over: a utun (a socketpair end here) and the
        // bound UDP socket, through the same reset.
        let (ours, utun) = UnixDatagram::pair().unwrap();
        ours.set_nonblocking(true).unwrap();
        let tunnel = Tunnel::for_test(File::from(OwnedFd::from(ours)), c"lo0").unwrap();
        let udp = UdpSocket::bind("127.0.0.1:0").unwrap();
        udp.set_nonblocking(true).unwrap();
        let listen = udp.local_addr().unwrap();
        adapter.shared.reset(Some(Devices {
            tunnel,
            udp,
            wire: Wire::new(&PrivateKey::new([11; 32]), [ip(1)].into()),
            local: [ip(1)].into(),
            hosts: BTreeSet::new(),
            next_timer: Instant::now() + Duration::from_secs(3600),
            health: DataPlaneHealth::default(),
            sentinel: None,
        }));
        let relay = free_port();
        adapter.bind_relay(relay).unwrap();
        let shared = Arc::downgrade(&adapter.shared);

        // A failed driver whose handle the caller keeps.
        let old = adapter.packet_driver().unwrap().unwrap();
        adapter
            .shared
            .test
            .inject_panic
            .store(true, Ordering::SeqCst);
        adapter.shared.wake();
        until("the failed driver to end", || old.is_finished());

        adapter.uninstall().unwrap();
        released("the UDP port after uninstall", || {
            UdpSocket::bind(listen).is_ok()
        });
        released("the utun descriptor after uninstall", || {
            utun.send(b"x").is_err()
        });

        // Dropping the adapter releases the relay listener, the route monitor
        // and the wake pipe, though the old handle is still alive.
        drop(adapter);
        assert!(shared.upgrade().is_none(), "the shared state outlived drop");
        released("the relay listener after drop", || {
            UdpSocket::bind(relay).is_ok()
        });
        assert!(old.stop().is_err());
    }

    /// The pass anchors of the plane's node and of `unprivileged`'s node.
    const PASS1: &str = "com.apple/000.canaveral.00000000000000000000000000000001";
    const PASS2: &str = "com.apple/000.canaveral.00000000000000000000000000000002";

    fn config(runtime: &std::path::Path) -> MacosConfig {
        MacosConfig {
            scope: scope(),
            node: Uuid::from_u128(2),
            overlay_prefixes: vec![prefix()],
            underlay: "lo0".into(),
            runtime: runtime.into(),
            provisioning: "/nonexistent/modelled".into(),
            #[cfg(feature = "macos-wire-tests")]
            fixture_peers: Vec::new(),
        }
    }

    #[test]
    fn open_requires_the_provisioned_packet_filter_and_clears_a_stale_pass() {
        type Unprovision = fn(&mut ModelPf);
        let cases: [(Unprovision, FilterRefusal); 3] = [
            (
                |pf| {
                    pf.anchors.remove(BLOCK_ANCHOR);
                },
                FilterRefusal::NotProvisioned,
            ),
            (
                |pf| {
                    pf.tokens.clear();
                    pf.enabled = false;
                },
                FilterRefusal::Disabled,
            ),
            (|pf| pf.main.clear(), FilterRefusal::NotReached),
        ];
        for (unprovision, refusal) in cases {
            let runtime = private_runtime();
            let model = Model::provisioned(&[prefix()]);
            unprovision(&mut model.pf());
            let error = MacosAdapter::open_with(
                config(runtime.path()),
                MacosClock::open().unwrap(),
                Arc::clone(&model) as Arc<dyn Pfctl>,
                model,
                &anchors(runtime.path()),
            )
            .err()
            .expect("an unprovisioned packet filter is refused");
            assert!(error.to_string().contains(&refusal.to_string()), "{error}");
        }

        // What a killed run of this owner left in its pass anchor goes at
        // open: the owner record names this installation, node and boot.
        let runtime = private_runtime();
        let model = Model::provisioned(&[prefix()]);
        model
            .pf()
            .anchors
            .insert(PASS2.into(), vec!["pass all".into()]);
        write_owner_record(
            runtime.path(),
            &owner_record(
                scope(),
                Uuid::from_u128(2),
                MacosClock::open().unwrap().boot_id(),
            ),
        );
        let adapter = unprivileged_with(runtime.path(), Arc::clone(&model));
        assert!(!model.pf().anchors.contains_key(PASS2));
        let status = adapter.packet_filter();
        assert_eq!(status.pass_anchor, PASS2);
        assert_eq!(status.last, Some(Ok(())));
        assert!(!status.utun_pass && !status.reference);
    }

    /// Leave an owner record for node 2's pass anchor, as a run that died
    /// would have.
    fn write_owner_record(runtime: &std::path::Path, record: &str) {
        let anchors = RuntimeDirectory::create(&anchors(runtime), system::service_user()).unwrap();
        anchors
            .publish(
                &format!("{}.owner", &PASS2["com.apple/".len()..]),
                record.as_bytes(),
            )
            .unwrap();
    }

    #[test]
    fn startup_refuses_rather_than_flushes_rules_without_ownership_evidence() {
        let boot = MacosClock::open().unwrap().boot_id();
        let node = Uuid::from_u128(2);
        let other = Scope {
            installation: Uuid::from_u128(18),
            ..scope()
        };
        let records = [
            None,
            Some(owner_record(other, node, boot)),
            Some(owner_record(scope(), Uuid::from_u128(3), boot)),
            Some(owner_record(scope(), node, Uuid::from_u128(99))),
            Some("garbage".into()),
        ];
        for record in records {
            let runtime = private_runtime();
            let model = Model::provisioned(&[prefix()]);
            let live = vec!["pass quick on lo0 inet from any to 198.18.221.2 no state".to_owned()];
            model.pf().anchors.insert(PASS2.into(), live.clone());
            if let Some(record) = &record {
                write_owner_record(runtime.path(), record);
            }
            let error = MacosAdapter::open_with(
                config(runtime.path()),
                MacosClock::open().unwrap(),
                Arc::clone(&model) as Arc<dyn Pfctl>,
                Arc::clone(&model) as Arc<dyn Provisioning>,
                &anchors(runtime.path()),
            )
            .err()
            .expect("rules without ownership evidence are refused");
            assert!(
                error
                    .to_string()
                    .contains(&FilterRefusal::Unowned(live.clone()).to_string()),
                "{record:?}: {error}"
            );
            // Refused, never flushed.
            assert_eq!(model.pf().anchors[PASS2], live, "{record:?}");
            assert!(
                !model.pf().log.iter().any(|run| run.contains("-F")),
                "{record:?}"
            );
        }
    }

    #[test]
    fn a_second_opener_with_another_runtime_directory_cannot_flush_live_rules() {
        let (first, second) = (private_runtime(), private_runtime());
        let model = Model::provisioned(&[prefix()]);
        let adapter = unprivileged_with(first.path(), Arc::clone(&model));
        adapter.shared.filter.prepare(&[ip(2)].into()).unwrap();
        let live = model.pf().anchors[PASS2].clone();
        model.pf().log.clear();
        // Its own runtime directory and owner lock, but the anchor lock is
        // the same system-wide one.
        let error = MacosAdapter::open_with(
            config(second.path()),
            MacosClock::open().unwrap(),
            Arc::clone(&model) as Arc<dyn Pfctl>,
            Arc::clone(&model) as Arc<dyn Provisioning>,
            &anchors(first.path()),
        )
        .err()
        .expect("a second opener of the same pass anchor is refused");
        assert_eq!(error.kind(), io::ErrorKind::WouldBlock, "{error}");
        assert!(model.pf().log.is_empty(), "{:?}", model.pf().log);
        assert_eq!(model.pf().anchors[PASS2], live);
        // Once the first owner is gone, the same opener starts normally.
        drop(adapter);
        MacosAdapter::open_with(
            config(second.path()),
            MacosClock::open().unwrap(),
            Arc::clone(&model) as Arc<dyn Pfctl>,
            Arc::clone(&model) as Arc<dyn Provisioning>,
            &anchors(first.path()),
        )
        .unwrap();
    }

    /// An adapter with stand-in devices whose sentinel is the model's, and
    /// a utun pass for them loaded.
    fn with_sentinel(runtime: &std::path::Path, model: &Arc<Model>) -> MacosAdapter {
        let adapter = unprivileged_with(runtime, Arc::clone(model));
        let Plane { mut devices, .. } = Plane::new();
        // No host routes: deleting one needs privilege.
        devices.hosts.clear();
        devices.sentinel = Some(adapter.shared.filter.sentinel(&[]).unwrap());
        adapter.shared.reset(Some(devices));
        adapter.prepare_filter(&[ip(1)].into()).unwrap();
        adapter.shared.filter.grant("lo0", None).unwrap();
        adapter
    }

    #[test]
    fn the_sentinel_is_released_only_after_the_pass_anchor_is_clear() {
        let runtime = private_runtime();
        let model = Model::provisioned(&[prefix()]);
        let mut adapter = with_sentinel(runtime.path(), &model);
        adapter.uninstall().unwrap();
        let log = model.pf().log.clone();
        let position = |entry: &str| log.iter().position(|run| run == entry);
        let cleared = position(&format!("-a {PASS2} -F rules")).unwrap();
        let released = position(&format!("sentinel release {PASS2}")).unwrap();
        assert!(cleared < released, "{log:?}");
        assert!(position(&format!("sentinel abandon {PASS2}")).is_none());

        // A clear that fails at uninstall keeps the utun and its sentinel.
        let runtime = private_runtime();
        let model = Model::provisioned(&[prefix()]);
        let mut adapter = with_sentinel(runtime.path(), &model);
        model.pf().hang = true;
        assert!(adapter.uninstall().is_err());
        assert!(adapter
            .shared
            .devices
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|devices| devices.sentinel.is_some()));
        // At drop it fails again: the sentinel is abandoned with the utun and
        // empties the anchor itself before either can go to another owner.
        drop(adapter);
        model.pf().hang = false;
        let log = model.pf().log.clone();
        assert!(
            log.contains(&format!("sentinel abandon {PASS2}")),
            "{log:?}"
        );
        assert!(
            !log.contains(&format!("sentinel release {PASS2}")),
            "{log:?}"
        );
        assert!(!model.pf().anchors.contains_key(PASS2));
    }

    #[test]
    fn a_relay_send_refuses_between_a_failed_verification_and_the_revoke() {
        let runtime = private_runtime();
        let model = Model::provisioned(&[prefix()]);
        let mut adapter = unprivileged_with(runtime.path(), Arc::clone(&model));
        // Stop the watcher, so nothing revokes behind the test's back.
        adapter.shared.closed.store(true, Ordering::SeqCst);
        adapter.shared.notify_watcher();
        let _ = adapter.workers.remove(0).recv();
        let case = RelayCase::new(&mut adapter);
        let payload = b"relay payload";
        assert!(adapter.send_relay(case.datagram(payload)).unwrap());
        case.delivered(payload);
        // The block anchor is flushed and a verification sees it: the epoch
        // has moved, and the grant is not yet revoked.
        model.pf().anchors.remove(BLOCK_ANCHOR);
        assert!(adapter.shared.filter.verify().is_err());
        assert!(adapter.shared.admission.lock().unwrap().grant.is_some());
        assert!(!adapter.send_relay(case.datagram(payload)).unwrap());
        let mut buffer = [0; 64];
        case.second.set_nonblocking(true).unwrap();
        assert!(nonblocking(case.second.recv_from(&mut buffer))
            .unwrap()
            .is_none());
    }

    #[test]
    fn read_back_refuses_a_drifted_packet_filter() {
        let runtime = private_runtime();
        let model = Model::provisioned(&[prefix()]);
        let adapter = unprivileged_with(runtime.path(), Arc::clone(&model));
        assert!(adapter.read_back().unwrap().is_none());
        model.pf().anchors.get_mut(BLOCK_ANCHOR).unwrap().pop();
        let error = adapter.read_back().unwrap_err();
        assert!(
            error.to_string().contains("differs from provisioning"),
            "{error}"
        );
        assert!(matches!(
            adapter.packet_filter().last,
            Some(Err(FilterRefusal::BlockDrift(_)))
        ));
    }

    #[test]
    fn uninstall_withdraws_before_the_utun_goes_and_releases_only_its_reference() {
        let runtime = private_runtime();
        let model = Model::provisioned(&[prefix()]);
        let mut adapter = unprivileged_with(runtime.path(), Arc::clone(&model));
        let local = [ip(1)].into();
        adapter.shared.filter.prepare(&local).unwrap();
        adapter.shared.filter.grant("utun99", None).unwrap();
        assert!(adapter.packet_filter().reference);
        assert_eq!(model.pf().tokens.len(), 2);
        model.pf().log.clear();
        adapter.uninstall().unwrap();
        let log = model.pf().log.clone();
        let cleared = log
            .iter()
            .position(|run| *run == format!("-a {PASS2} -F rules"));
        let released = log.iter().position(|run| run.starts_with("-X "));
        assert!(cleared.unwrap() < released.unwrap(), "{log:?}");
        assert!(!model.pf().anchors.contains_key(PASS2));
        // Provisioning's reference is untouched and keeps pf enabled.
        assert_eq!(model.pf().tokens, [7]);
        assert!(model.pf().enabled);

        // Drop does the same for an adapter that never uninstalled.
        adapter.shared.filter.prepare(&local).unwrap();
        adapter.shared.filter.grant("utun99", None).unwrap();
        drop(adapter);
        assert!(!model.pf().anchors.contains_key(PASS2));
        assert_eq!(model.pf().tokens, [7]);
    }

    #[test]
    fn uninstall_keeps_the_utun_while_the_pass_anchor_cannot_be_withdrawn() {
        let runtime = private_runtime();
        let model = Model::provisioned(&[prefix()]);
        let mut adapter = unprivileged_with(runtime.path(), Arc::clone(&model));
        let Plane { mut devices, .. } = Plane::new();
        // No host routes: deleting one needs privilege.
        devices.hosts.clear();
        adapter.shared.reset(Some(devices));
        adapter.shared.filter.prepare(&[ip(1)].into()).unwrap();
        adapter.shared.filter.grant("lo0", None).unwrap();
        model.pf().hang = true;
        assert!(adapter.uninstall().is_err());
        assert!(adapter.shared.devices.lock().unwrap().is_some());
        model.pf().hang = false;
        adapter.uninstall().unwrap();
        assert!(adapter.shared.devices.lock().unwrap().is_none());
        assert!(!model.pf().anchors.contains_key(PASS2));
    }

    /// Open a grant on the plane at the filter's current epoch.
    fn granted(plane: &Plane) {
        plane.shared.filter.prepare(&plane.devices.local).unwrap();
        plane.shared.filter.grant("lo0", None).unwrap();
        plane.open(60_000);
        assert!(plane.shared.admits());
    }

    #[test]
    fn the_watcher_closes_the_gate_on_any_packet_filter_drift() {
        type Drift = fn(&mut ModelPf);
        let drifts: [Drift; 5] = [
            |pf| pf.anchors.get_mut(PASS1).unwrap().push("pass all".into()),
            |pf| {
                pf.anchors.get_mut(BLOCK_ANCHOR).unwrap().pop();
            },
            |pf| {
                pf.tokens.clear();
                pf.enabled = false;
            },
            |pf| pf.main.clear(),
            |pf| pf.siblings.push("000.early".into()),
        ];
        for drift in drifts {
            let model = Model::provisioned(&[prefix()]);
            let plane = Plane::with_filter(&model);
            granted(&plane);
            let admissions = plane.shared.admissions.load(Ordering::SeqCst);
            watch_pass(&plane.shared);
            assert!(plane.shared.admits(), "no drift, no close");
            drift(&mut model.pf());
            watch_pass(&plane.shared);
            assert!(!plane.shared.admits());
            assert_eq!(plane.shared.admissions.load(Ordering::SeqCst), admissions);
            // The utun passes go with the grant.
            assert!(!plane.shared.filter.granted());
        }
    }

    #[test]
    fn the_watcher_reloads_the_deny_rules_first_and_reports_what_it_cannot() {
        type Drift = fn(&mut ModelPf);
        type Expected = fn(&FilterRefusal) -> bool;
        let restorable: [Drift; 4] = [
            |pf| {
                pf.anchors.remove(BLOCK_ANCHOR);
            },
            |pf| {
                pf.anchors.get_mut(BLOCK_ANCHOR).unwrap().pop();
            },
            |pf| {
                pf.tokens.clear();
                pf.enabled = false;
            },
            |pf| pf.anchors.get_mut(PASS1).unwrap().push("pass all".into()),
        ];
        for drift in restorable {
            let model = Model::provisioned(&[prefix()]);
            let plane = Plane::with_filter(&model);
            granted(&plane);
            drift(&mut model.pf());
            model.pf().log.clear();
            watch_pass(&plane.shared);
            assert!(!plane.shared.admits());
            let pf = model.pf();
            assert!(pf.enabled);
            assert_eq!(pf.anchors[BLOCK_ANCHOR], block_rules(&[prefix()]));
            assert_eq!(
                pf.anchors[PASS1],
                pass_rules(&[prefix()], &[ip(1)].into(), None)
            );
            // The first change the watcher makes is the repair, before the
            // utun passes are withdrawn.
            let first = pf
                .log
                .iter()
                .find(|run| run.contains(" -f -") || run.contains("-F") || *run == "-E")
                .cloned();
            assert!(
                matches!(first.as_deref(), Some("-E"))
                    || first == Some(format!("-a {BLOCK_ANCHOR} -f -"))
                    || first == Some(format!("-a {PASS1} -f -")),
                "{:?}",
                pf.log
            );
            drop(pf);
            let status = plane.shared.filter.status();
            assert_eq!((status.restored, status.degraded), (1, None));
            assert!(status.reference);
            // The next grant passes again.
            plane.shared.filter.grant("lo0", None).unwrap();
        }

        let degraded: [(Drift, Expected); 5] = [
            (|pf| pf.main.clear(), |r| *r == FilterRefusal::NotReached),
            // Reprovisioned for other prefixes while this adapter runs: it
            // is superseded and rewrites nothing, so the new deny rules stay.
            (
                |pf| {
                    let other = OverlayPrefix::new([198, 18, 222, 0].into(), 24).unwrap();
                    pf.provisioned = block_rules(&[other]);
                    pf.anchors
                        .insert(BLOCK_ANCHOR.into(), block_rules(&[other]));
                },
                |r| matches!(r, FilterRefusal::Superseded(_)),
            ),
            (
                |pf| pf.siblings.push("000.early".into()),
                |r| matches!(r, FilterRefusal::EarlierAnchor(_)),
            ),
            (
                |pf| pf.main.insert(0, "pass quick all".into()),
                |r| matches!(r, FilterRefusal::EarlierRule(_)),
            ),
            (
                |pf| pf.hang = true,
                |r| matches!(r, FilterRefusal::Unavailable(_)),
            ),
        ];
        for (drift, expected) in degraded {
            let model = Model::provisioned(&[prefix()]);
            let plane = Plane::with_filter(&model);
            granted(&plane);
            drift(&mut model.pf());
            watch_pass(&plane.shared);
            assert!(!plane.shared.admits());
            let status = plane.shared.filter.status();
            assert!(
                status.degraded.as_ref().is_some_and(expected),
                "{:?}",
                status.degraded
            );
            assert_eq!(status.restored, 0);
            // Repaired by someone else: the next verification clears it.
            model.pf().hang = false;
            *model.pf() = std::mem::take(&mut *Model::provisioned(&[prefix()]).pf());
            model
                .pf()
                .anchors
                .insert(PASS1.into(), pass_rules(&[prefix()], &[ip(1)].into(), None));
            plane.shared.filter.verify().unwrap();
            assert_eq!(plane.shared.filter.status().degraded, None);
        }
    }

    #[test]
    fn a_failed_verification_revokes_only_grants_decided_before_it() {
        let model = Model::provisioned(&[prefix()]);
        let plane = Plane::with_filter(&model);
        granted(&plane);
        let decided = plane.shared.filter.epoch();
        model.pf().anchors.remove(BLOCK_ANCHOR);
        assert!(plane.shared.filter.verify().is_err());
        let failed_at = plane.shared.filter.epoch();
        assert!(failed_at > decided);
        // Repaired, and granted again after the refusal: that grant stays.
        model
            .pf()
            .anchors
            .insert(BLOCK_ANCHOR.into(), block_rules(&[prefix()]));
        plane.shared.filter.grant("lo0", None).unwrap();
        plane.open(60_000);
        assert!(plane.shared.admits());
        // A grant at the superseded epoch cannot admit again.
        plane.shared.admission.lock().unwrap().filter = decided;
        assert!(!plane.shared.admits());
    }

    #[test]
    fn the_watcher_verifies_a_configured_utun_without_a_grant() {
        let model = Model::provisioned(&[prefix()]);
        let plane = Plane::with_filter(&model);
        plane.shared.filter.prepare(&plane.devices.local).unwrap();
        // No grant, no utun: nothing to watch.
        model.pf().anchors.remove(BLOCK_ANCHOR);
        watch_pass(&plane.shared);
        assert!(!model.pf().anchors.contains_key(BLOCK_ANCHOR));
        // A configured utun: the deny rules are watched and reloaded.
        plane.shared.owned_tunnel.store(1, Ordering::SeqCst);
        watch_pass(&plane.shared);
        assert_eq!(model.pf().anchors[BLOCK_ANCHOR], block_rules(&[prefix()]));
        assert_eq!(plane.shared.filter.status().restored, 1);
    }

    #[test]
    fn the_watcher_withdraws_a_lapsed_grant_but_not_one_in_progress() {
        let model = Model::provisioned(&[prefix()]);
        let plane = Plane::with_filter(&model);
        granted(&plane);
        watch_pass(&plane.shared);
        assert!(plane.shared.filter.granted());
        plane.shared.test.skew(Duration::from_secs(120));
        assert!(!plane.shared.admits());
        {
            let _granting = Granting::start(&plane.shared);
            watch_pass(&plane.shared);
            assert!(plane.shared.filter.granted());
        }
        watch_pass(&plane.shared);
        assert!(!plane.shared.filter.granted());
        assert_eq!(
            model.pf().anchors[PASS1],
            pass_rules(&[prefix()], &[ip(1)].into(), None)
        );
    }

    #[test]
    fn a_revoke_wakes_the_watcher_thread_to_withdraw() {
        let runtime = private_runtime();
        let model = Model::provisioned(&[prefix()]);
        let adapter = unprivileged_with(runtime.path(), Arc::clone(&model));
        adapter.shared.filter.prepare(&[ip(1)].into()).unwrap();
        adapter.shared.filter.grant("utun99", None).unwrap();
        // No grant is open: the revoke's wakeup is the watcher's cue.
        adapter.shared.revoke();
        until("the watcher to withdraw", || {
            !adapter.packet_filter().utun_pass
        });
        assert_eq!(
            model.pf().anchors[PASS2],
            pass_rules(&[prefix()], &[ip(1)].into(), None)
        );
    }

    #[test]
    fn a_grant_admits_only_at_the_filter_epoch_it_was_verified_at() {
        let model = Model::provisioned(&[prefix()]);
        let mut plane = Plane::with_filter(&model);
        granted(&plane);
        let epoch = plane.shared.filter.epoch();
        assert_eq!(plane.admit(plane.gate(60_000)), Admitted::Renewed);
        // A withdrawal moves the epoch: what was open closes, and the next
        // grant is a fresh admission.
        plane.shared.filter.withdraw().unwrap();
        assert!(plane.shared.filter.epoch() > epoch);
        assert!(!plane.shared.admits());
        plane.shared.filter.grant("lo0", None).unwrap();
        assert_eq!(plane.admit(plane.gate(60_000)), Admitted::Fresh);
        assert!(plane.shared.admits());
        // A grant decided at an older epoch admits nothing.
        let stale = plane.shared.filter.epoch() - 1;
        let routes = plane.shared.sync_routes();
        let gate = plane.gate(60_000);
        let mut admission = plane.shared.admission.lock().unwrap();
        assert!(admit(
            &plane.shared,
            &mut plane.devices,
            &BTreeMap::new(),
            &mut admission,
            gate,
            routes,
            stale,
        )
        .is_err());
        drop(admission);
        assert!(!plane.shared.admits());
    }

    /// Open a sixty-second grant at the current route generation and
    /// filter epoch, as a passing `set_gate` would.
    fn open_grant(adapter: &MacosAdapter) {
        let mut admission = adapter.shared.admission.lock().unwrap();
        admission.stamp = Some(crate::AppliedRevision {
            epoch: 1,
            revision: 1,
        });
        admission.grant = Some(gate_for(adapter));
        admission.routes = adapter.shared.routes.load(Ordering::SeqCst);
        admission.filter = adapter.shared.filter.epoch();
    }

    fn gate_for(adapter: &MacosAdapter) -> Gate {
        Gate {
            deadline: adapter.shared.now() + Duration::from_secs(60),
            required_revision: 1,
            epoch: 1,
        }
    }

    /// End the watcher thread, so the test alone runs watch passes.
    fn stop_watcher(adapter: &mut MacosAdapter) {
        adapter.shared.closed.store(true, Ordering::SeqCst);
        adapter.shared.notify_watcher();
        let _ = adapter.workers.remove(0).recv();
        adapter.shared.closed.store(false, Ordering::SeqCst);
    }

    /// Finding: the adapter neither noticed nor stopped granting when its
    /// sentinel died first.
    #[test]
    fn the_sentinel_ending_first_closes_admission_and_withdraws_the_utun_passes() {
        let runtime = private_runtime();
        let model = Model::provisioned(&[prefix()]);
        let mut adapter = with_sentinel(runtime.path(), &model);
        stop_watcher(&mut adapter);
        open_grant(&adapter);
        assert!(adapter.shared.admits());
        assert!(adapter.shared.filter.granted());
        model.pf().sentinel_ended = true;
        watch_pass(&adapter.shared);
        assert!(!adapter.shared.admits());
        assert!(
            !adapter.shared.filter.granted(),
            "a utun pass outlived the sentinel guarding its name"
        );
        assert_eq!(
            model.pf().anchors[PASS2],
            pass_rules(&[prefix()], &[ip(1)].into(), None)
        );
        let status = adapter.packet_filter();
        assert!(status.sentinel_lost && status.isolation_degraded());
        // Closed until configured again, which starts a new sentinel.
        let error = adapter.set_gate(Some(gate_for(&adapter))).unwrap_err();
        assert!(error.to_string().contains("configure again"), "{error}");
        // Nothing is left to release at uninstall.
        adapter.uninstall().unwrap();
        assert!(!model
            .pf()
            .log
            .iter()
            .any(|run| run.starts_with("sentinel release")));

        // A grant that comes before the watcher's next pass sees it too.
        let runtime = private_runtime();
        let model = Model::provisioned(&[prefix()]);
        let mut adapter = with_sentinel(runtime.path(), &model);
        stop_watcher(&mut adapter);
        model.pf().sentinel_ended = true;
        let error = adapter.set_gate(Some(gate_for(&adapter))).unwrap_err();
        assert!(error.to_string().contains("sentinel ended"), "{error}");
        assert!(adapter.packet_filter().sentinel_lost);
        assert!(!adapter.shared.admits());
    }

    /// Finding: a sentinel that died first left a failed clear at drop to
    /// release the utun with stale passes.
    #[test]
    fn drop_abandons_a_fresh_sentinel_when_the_first_ended_and_the_clear_fails() {
        let runtime = private_runtime();
        let model = Model::provisioned(&[prefix()]);
        let mut adapter = with_sentinel(runtime.path(), &model);
        stop_watcher(&mut adapter);
        {
            let mut pf = model.pf();
            pf.hang = true;
            pf.sentinel_ended = true;
            pf.log.clear();
        }
        drop(adapter);
        let mut pf = model.pf();
        pf.hang = false;
        let start = pf
            .log
            .iter()
            .position(|run| *run == format!("sentinel start {PASS2}"));
        let abandon = pf
            .log
            .iter()
            .position(|run| *run == format!("sentinel abandon {PASS2}"));
        assert!(start.is_some() && start < abandon, "{:?}", pf.log);
        assert!(!pf.anchors.contains_key(PASS2));
    }

    /// Finding: the watcher's panic closed admission but reported nothing.
    #[test]
    fn a_watcher_that_ends_closes_admission_and_is_reported() {
        let runtime = private_runtime();
        let model = Model::provisioned(&[prefix()]);
        let mut adapter = unprivileged_with(runtime.path(), Arc::clone(&model));
        adapter.shared.filter.prepare(&[ip(1)].into()).unwrap();
        adapter.shared.filter.grant("utun99", None).unwrap();
        open_grant(&adapter);
        assert!(adapter.shared.admits());
        *adapter.shared.test.watch_pass.lock().unwrap() =
            Some(Box::new(|| panic!("injected watcher panic")));
        adapter.shared.notify_watcher();
        until("the watcher's end to be reported", || {
            adapter.packet_filter().watcher_lost
        });
        assert!(!adapter.shared.admits());
        let status = adapter.packet_filter();
        assert!(status.isolation_degraded());
        until("the utun passes to go", || {
            !adapter.packet_filter().utun_pass
        });
        // Configuring again ends a failure, never a lost watcher.
        adapter.shared.reset(None);
        let error = adapter.set_gate(Some(gate_for(&adapter))).unwrap_err();
        assert!(
            error.to_string().contains("watcher is not running"),
            "{error}"
        );
        open_grant(&adapter);
        assert!(!adapter.shared.admits());
    }

    /// Finding: admission stayed open whatever became of the watcher.
    #[test]
    fn a_stalled_watcher_closes_admission_and_revokes_when_it_resumes() {
        let runtime = private_runtime();
        let model = Model::provisioned(&[prefix()]);
        let adapter = unprivileged_with(runtime.path(), Arc::clone(&model));
        adapter.shared.filter.prepare(&[ip(1)].into()).unwrap();
        adapter.shared.filter.grant("utun99", None).unwrap();
        open_grant(&adapter);
        assert!(adapter.shared.admits());
        let (entered, inside) = mpsc::channel();
        let (resume, held) = mpsc::channel::<()>();
        *adapter.shared.test.watch_pass.lock().unwrap() = Some(Box::new(move || {
            entered.send(()).unwrap();
            let _ = held.recv();
        }));
        adapter.shared.notify_watcher();
        inside.recv_timeout(Duration::from_secs(5)).unwrap();
        // The watcher hangs mid-pass while its heartbeat ages past the
        // deadline: admission closes without it.
        adapter
            .shared
            .test
            .watch_skew_nanos
            .fetch_add(WATCH_DEADLINE.as_nanos() as u64, Ordering::SeqCst);
        assert!(!adapter.shared.admits());
        assert!(adapter.shared.open_for().is_none());
        let status = adapter.packet_filter();
        assert!(status.watcher_stalled && status.isolation_degraded());
        assert!(adapter.shared.admission.lock().unwrap().grant.is_some());
        // It resumes: the grant decided before the stall is revoked before
        // the heartbeat is fresh again, and the utun passes go.
        resume.send(()).unwrap();
        until("a fresh heartbeat", || {
            !adapter.packet_filter().watcher_stalled
        });
        assert_ne!(
            adapter.shared.admission.lock().unwrap().filter,
            adapter.shared.filter.epoch()
        );
        assert!(!adapter.shared.admits());
        until("the utun passes to go", || {
            !adapter.packet_filter().utun_pass
        });
    }

    #[test]
    fn a_pause_before_heartbeat_publication_cannot_revive_an_old_grant() {
        let model = Model::provisioned(&[prefix()]);
        let mut plane = Plane::with_filter(&model);
        granted(&plane);
        let shared = Arc::clone(&plane.shared);
        let (started, epoch, _) = shared.watch_start();
        shared.filter.enforcement().watch_started = Some(started);
        assert!(shared.admits());
        shared.filter.verify().unwrap();
        let held = Arc::clone(&shared);
        let drifted = Arc::clone(&model);
        *shared.test.watch_publish.lock().unwrap() = Some(Box::new(move || {
            held.test
                .watch_skew_nanos
                .fetch_add(WATCH_DEADLINE.as_nanos() as u64, Ordering::SeqCst);
            drifted.pf().anchors.remove(BLOCK_ANCHOR);
        }));
        shared.watch_verified(started, epoch);
        // No release or status observer ran during the pause. Publication
        // itself must retire the epoch.
        assert_ne!(shared.filter.epoch(), epoch);
        assert!(shared.watched_epoch().is_none());
        assert!(!shared.admits());

        // A late commit independently checks freshness, even with no
        // observer around to close the gate.
        let routes = shared.sync_routes();
        let gate = plane.gate(60_000);
        let mut admission = shared.admission().unwrap();
        assert!(admit(
            &shared,
            &mut plane.devices,
            &BTreeMap::new(),
            &mut admission,
            gate,
            routes,
            epoch
        )
        .is_err());
    }

    #[test]
    fn a_grant_cannot_commit_after_its_watch_epoch_expires() {
        let model = Model::provisioned(&[prefix()]);
        let mut plane = Plane::with_filter(&model);
        granted(&plane);
        let shared = Arc::clone(&plane.shared);
        shared.filter.enforcement().watch_started = Some(shared.watch_now());
        assert!(shared.admits());
        let held = Arc::clone(&shared);
        *shared.test.renewal.lock().unwrap() = Some(Box::new(move || {
            held.test
                .watch_skew_nanos
                .fetch_add(WATCH_DEADLINE.as_nanos() as u64, Ordering::SeqCst);
        }));
        let gate = plane.gate(60_000);
        assert!(plane.admit_with(gate, &BTreeMap::new()).is_err());
        assert!(!shared.admits());
    }

    #[test]
    fn status_remains_available_during_a_stuck_pfctl() {
        let model = Model::provisioned(&[prefix()]);
        let plane = Plane::with_filter(&model);
        granted(&plane);
        let shared = Arc::clone(&plane.shared);
        let started = shared.watch_now();
        shared.filter.enforcement().watch_started = Some(started);
        let (entered, inside) = mpsc::channel();
        let (resume, held) = mpsc::channel::<()>();
        model.pauses.lock().unwrap().before_command = Some(Box::new(move || {
            entered.send(()).unwrap();
            let _ = held.recv();
        }));
        let verify = Arc::clone(&shared);
        let checking = std::thread::spawn(move || verify.filter.verify());
        inside.recv_timeout(Duration::from_secs(5)).unwrap();
        shared
            .test
            .watch_skew_nanos
            .fetch_add(WATCH_DEADLINE.as_nanos() as u64, Ordering::SeqCst);
        let (reported, status) = mpsc::channel();
        let reporting = std::thread::spawn(move || {
            let _ = reported.send(shared.filter_status());
        });
        let result = status.recv_timeout(Duration::from_secs(5));
        resume.send(()).unwrap();
        checking.join().unwrap().unwrap();
        reporting.join().unwrap();
        let status = result.expect("status blocked behind pfctl");
        assert!(status.watcher_stalled && status.isolation_degraded());
        assert!(!plane.shared.admits());
    }

    #[test]
    fn failed_withdrawal_after_sentinel_loss_is_reported_and_retried_first() {
        let runtime = private_runtime();
        let model = Model::provisioned(&[prefix()]);
        let mut adapter = with_sentinel(runtime.path(), &model);
        stop_watcher(&mut adapter);
        open_grant(&adapter);
        assert!(adapter.shared.admits());
        {
            let mut pf = model.pf();
            pf.sentinel_ended = true;
            pf.refuse_withdrawal = true;
            pf.log.clear();
        }
        watch_pass(&adapter.shared);
        assert!(!adapter.shared.admits());
        let status = adapter.packet_filter();
        assert!(status.sentinel_lost && status.utun_pass && status.withdrawal_failed.is_some());
        assert_eq!(model.pf().log.as_slice(), [format!("-a {PASS2} -f -")]);
        // A successful verification cannot clear the withdrawal refusal.
        model
            .pf()
            .anchors
            .insert(PASS2.into(), pass_rules(&[prefix()], &[ip(1)].into(), None));
        adapter.shared.filter.verify().unwrap();
        assert!(adapter.packet_filter().withdrawal_failed.is_some());
        model.pf().refuse_withdrawal = false;
        watch_pass(&adapter.shared);
        let status = adapter.packet_filter();
        assert!(status.sentinel_lost && !status.utun_pass && status.withdrawal_failed.is_none());
        assert!(!adapter.shared.admits());
    }

    /// Finding: an owner record matching this owner survived a clean
    /// teardown.
    #[test]
    fn a_clean_teardown_removes_the_owner_record() {
        let record = |runtime: &std::path::Path| {
            anchors(runtime).join(format!("{}.owner", &PASS2["com.apple/".len()..]))
        };
        let runtime = private_runtime();
        let model = Model::provisioned(&[prefix()]);
        let mut adapter = with_sentinel(runtime.path(), &model);
        assert!(
            record(runtime.path()).exists(),
            "written before the first load"
        );
        adapter.uninstall().unwrap();
        assert!(
            !record(runtime.path()).exists(),
            "uninstall left the record"
        );
        adapter.prepare_filter(&[ip(1)].into()).unwrap();
        assert!(record(runtime.path()).exists());
        drop(adapter);
        assert!(!record(runtime.path()).exists(), "drop left the record");

        // A drop whose clear fails keeps it: the anchor may still hold this
        // owner's rules, and the next open in this boot flushes them on it
        // and then removes it.
        let runtime = private_runtime();
        let model = Model::provisioned(&[prefix()]);
        let adapter = with_sentinel(runtime.path(), &model);
        model.pf().hang = true;
        drop(adapter);
        model.pf().hang = false;
        assert!(record(runtime.path()).exists());
        model
            .pf()
            .anchors
            .insert(PASS2.into(), vec!["pass all".into()]);
        let adapter = unprivileged_with(runtime.path(), Arc::clone(&model));
        assert!(!model.pf().anchors.contains_key(PASS2));
        assert!(!record(runtime.path()).exists());
        drop(adapter);
    }
}
