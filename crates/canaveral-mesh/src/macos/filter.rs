//! Kernel egress enforcement: packet filter (pf) anchors that the adapter
//! drives through `/sbin/pfctl`.
//!
//! The stock main ruleset ends with `anchor "com.apple/*"`, which evaluates
//! every anchor directly under `com.apple` in name order. Two of them are
//! Canaveral's, so no change to the main ruleset is needed:
//!
//! - `com.apple/001.canaveral`, laid down by installation provisioning:
//!   `block drop quick` in both directions, on every interface, for packets
//!   to or from each overlay prefix.
//! - `com.apple/000.canaveral.<node>`, owned by one adapter and evaluated
//!   first: `pass quick` on lo0 to and from the node's own overlay
//!   addresses, and while a grant is open, on the owned utun from them into
//!   the prefix and from the prefix to them.
//!
//! A `quick` match ends evaluation, so a packet to or from a prefix that no
//! pass rule takes is dropped before any later anchor or rule sees it. Pass
//! rules keep no state, so withdrawing one takes effect on the next packet.
//!
//! pfctl's output is parsed strictly: anything unrecognised refuses, and a
//! refusal closes the gate.

use super::system;
use super::OverlayPrefix;
use crate::NodeId;
use std::collections::BTreeSet;
use std::ffi::CString;
use std::fmt;
use std::fs::File;
use std::io::{self, Read, Write};
use std::net::IpAddr;
use std::os::fd::{AsRawFd, RawFd};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

pub(super) const PFCTL: &str = "/sbin/pfctl";
/// The provisioned block anchor.
pub const BLOCK_ANCHOR: &str = "com.apple/001.canaveral";
const BLOCK_LOCK: &str = "block.lock";
const BLOCK_NAME: &str = "001.canaveral";
/// What a pass anchor's name starts with, before the node ID. A prefix
/// match proves nothing: only the exact names in `PacketFilter::earlier` are
/// exempt from the sibling check.
const PASS_NAME: &str = "000.canaveral.";
const APPLE: &str = "com.apple";
/// How the stock main ruleset prints its `com.apple` anchor point.
const HOOK: &str = "anchor \"com.apple/*\" all";
/// One pfctl run is killed after this long and counts as a refusal.
pub(super) const PFCTL_LIMIT: Duration = Duration::from_secs(2);
/// Output beyond this size from one run is a refusal.
const OUTPUT_LIMIT: usize = 64 * 1024;
/// The notice every macOS pfctl prints on its diagnostic stream.
const ALTQ: [&str; 2] = [
    "No ALTQ support in kernel",
    "ALTQ related functions disabled",
];
/// What pfctl prints on its diagnostic stream when it enables, releases
/// and flushes.
const ENABLED: &str = "pf enabled";
/// What `pfctl -X` prints when it released the last enable reference.
const RELEASED_LAST: &str = "pf disabled";
/// What hosted macOS 15 `pfctl -X` prints around the count when other
/// enable references remain, as in `recorded::RELEASE_SHARED`.
const RELEASED_SHARED: (&str, &str) = (
    "disable request successful. ",
    " more pf enable reference(s) remaining, pf still enabled.",
);
pub(super) const CLEARED: &str = "rules cleared";
/// What pfctl prints, with a zero exit, for an anchor that does not exist.
pub(super) const NO_ANCHOR: &str = "pfctl: DIOCGETRULES: Invalid argument";
/// What macOS 15 pfctl prints on its diagnostic stream for every `-f` load,
/// anchors included, before the ALTQ notice and a blank line.
const LOAD_NOTICE: [&str; 3] = [
    "pfctl: Use of -f option, could result in flushing of rules",
    "present in the main ruleset added by the system at startup.",
    "See /etc/pf.conf for further details.",
];

/// Why the packet filter does not hold. Each one closes the gate.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum FilterRefusal {
    /// pfctl failed, ran past its bound or printed something unrecognised.
    Unavailable(String),
    /// pf is not enabled.
    Disabled,
    /// The main ruleset does not evaluate `anchor "com.apple/*"`.
    NotReached,
    /// A main-ruleset rule before that anchor point could pass overlay
    /// traffic: a `pass quick`, another anchor or a rule not recognised.
    EarlierRule(String),
    /// An anchor under `com.apple` that is not a Canaveral pass anchor is
    /// evaluated before the block anchor.
    EarlierAnchor(String),
    /// The provisioned block anchor is missing or empty.
    NotProvisioned,
    /// The block anchor holds other rules than the provisioned set.
    BlockDrift(Vec<String>),
    /// The adapter's pass anchor holds other rules than it loaded.
    PassDrift(Vec<String>),
    /// At open, the pass anchor holds rules and nothing shows that this
    /// owner loaded them: the owner record is missing, or names another
    /// installation, node or boot. The adapter refuses rather than flush.
    Unowned(Vec<String>),
    /// The provisioning source no longer holds the rules this adapter was
    /// configured with: it changed, is missing or cannot be trusted. A
    /// reprovisioning has superseded this adapter, so it rewrites nothing.
    Superseded(String),
}

impl fmt::Display for FilterRefusal {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unavailable(detail) => write!(formatter, "pfctl unavailable: {detail}"),
            Self::Disabled => write!(formatter, "pf is not enabled"),
            Self::NotReached => write!(
                formatter,
                "the main ruleset does not evaluate anchor \"com.apple/*\""
            ),
            Self::EarlierRule(rule) => write!(
                formatter,
                "a main-ruleset rule before the com.apple anchor point can pass overlay traffic: {rule}"
            ),
            Self::EarlierAnchor(name) => write!(
                formatter,
                "anchor com.apple/{name} is evaluated before {BLOCK_ANCHOR}"
            ),
            Self::NotProvisioned => write!(
                formatter,
                "the provisioned block anchor {BLOCK_ANCHOR} is missing"
            ),
            Self::BlockDrift(rules) => {
                write!(formatter, "{BLOCK_ANCHOR} differs from provisioning: {rules:?}")
            }
            Self::PassDrift(rules) => write!(formatter, "the pass anchor drifted: {rules:?}"),
            Self::Unowned(rules) => write!(
                formatter,
                "the pass anchor holds rules this owner has no record of loading: {rules:?}"
            ),
            Self::Superseded(detail) => write!(
                formatter,
                "the block anchor provisioning differs from this adapter's configuration: {detail}"
            ),
        }
    }
}

impl std::error::Error for FilterRefusal {}

impl From<FilterRefusal> for io::Error {
    fn from(refusal: FilterRefusal) -> Self {
        io::Error::other(refusal)
    }
}

/// The packet filter as the operator sees it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PacketFilterStatus {
    pub block_anchor: &'static str,
    pub pass_anchor: String,
    /// The pass anchor may still contain rules for the owned utun.
    pub utun_pass: bool,
    /// This adapter holds a pf enable reference.
    pub reference: bool,
    /// Full verifications run so far.
    pub checks: u64,
    /// The outcome of the last verification.
    pub last: Option<Result<(), FilterRefusal>>,
    /// Drifts the adapter repaired by loading the deny rules again: pf
    /// enabled, the block anchor and its own pass anchor.
    pub restored: u64,
    /// Isolation is degraded: pf drifted in a way the adapter cannot
    /// repair (the hook, an earlier rule or anchor, pfctl itself), so
    /// plaintext may leave on another interface. The gate stays closed;
    /// this clears at the next verification that passes.
    pub degraded: Option<FilterRefusal>,
    /// A withdrawal failed. Cleared only by a confirmed withdrawal or clear.
    pub withdrawal_failed: Option<FilterRefusal>,
    /// The pass anchor's sentinel ended while the adapter ran: nothing
    /// would empty the anchor if the adapter died. Admission stays closed
    /// and withdrawal is retried until the adapter is uninstalled
    /// and configured again, which starts a new sentinel.
    pub sentinel_lost: bool,
    /// The watcher panicked: drift is no longer detected
    /// or repaired. Admission stays closed for the rest of the adapter's
    /// life.
    pub watcher_lost: bool,
    /// The watcher has not finished a pass within its deadline: admission
    /// is closed until a full check passes under a new epoch.
    pub watcher_stalled: bool,
}

impl PacketFilterStatus {
    /// Kernel isolation is not what the adapter verified: a refusal it
    /// cannot repair, or a supervising component that ended or stalled.
    pub fn isolation_degraded(&self) -> bool {
        self.degraded.is_some()
            || self.withdrawal_failed.is_some()
            || self.sentinel_lost
            || self.watcher_lost
            || self.watcher_stalled
    }
}

/// One finished pfctl run.
#[derive(Clone, Debug, Default)]
pub(super) struct Run {
    pub success: bool,
    pub stdout: String,
    pub stderr: String,
}

/// How the adapter reaches pfctl. Tests substitute a model of pf.
pub(super) trait Pfctl: Send + Sync {
    fn run(&self, arguments: &[&str], input: Option<&str>) -> io::Result<Run>;
    /// Keep a lock or sentinel pipe alive until the mutation itself exits.
    fn run_holding(&self, arguments: &[&str], input: Option<&str>, held: &File) -> io::Result<Run>;

    /// Start the sentinel for `anchor`, holding `held` (the owned utun and
    /// the anchor lock) for as long as it runs.
    fn sentinel(self: Arc<Self>, anchor: &str, held: &[RawFd]) -> io::Result<Box<dyn Sentinel>>;
}

/// Where the block anchor's rules come from: the file installation
/// provisioning loads into the anchor. The adapter is configured from it at
/// open and repairs the block anchor only while it still holds those rules.
/// Tests substitute a model.
pub(super) trait Provisioning: Send + Sync {
    /// The provisioned block rules, one per line, as they are now.
    fn rules(&self) -> io::Result<Vec<String>>;
    /// Exclusive host-wide lock shared with the installer. Never wait for it.
    fn lock_updates(&self) -> io::Result<File>;
}

/// The provisioned rules file: a regular file owned by the service's user
/// (root in production) that neither group nor others can write, opened
/// without following a symbolic link. It holds exactly the block rules,
/// one per line.
pub(super) struct ProvisionedFile {
    pub path: std::path::PathBuf,
    pub locks: std::path::PathBuf,
    pub owner: libc::uid_t,
}

/// Boot provisioning, installer updates and adapter repair use the same
/// persistent file. Replacing it would split the lock across two inodes.
pub(super) fn lock_block_updates(locks: &system::RuntimeDirectory) -> io::Result<File> {
    let lock = locks.lock_file(BLOCK_LOCK)?;
    if !lock.metadata()?.is_file() {
        return Err(io::Error::other(
            "the block anchor lock must be a regular file",
        ));
    }
    lock.try_lock().map_err(io::Error::from)?;
    Ok(lock)
}

impl Provisioning for ProvisionedFile {
    fn lock_updates(&self) -> io::Result<File> {
        lock_block_updates(&system::RuntimeDirectory::open(&self.locks, self.owner)?)
    }

    fn rules(&self) -> io::Result<Vec<String>> {
        use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
        let file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&self.path)?;
        let metadata = file.metadata()?;
        if !metadata.is_file() || metadata.uid() != self.owner || metadata.mode() & 0o022 != 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "{} must be a regular file owned by the service that only it can write",
                    self.path.display()
                ),
            ));
        }
        let mut bytes = Vec::new();
        file.take(OUTPUT_LIMIT as u64 + 1).read_to_end(&mut bytes)?;
        if bytes.len() > OUTPUT_LIMIT {
            return Err(io::Error::other("the provisioned rules file is too large"));
        }
        let text = String::from_utf8(bytes)
            .map_err(|_| io::Error::other("the provisioned rules file is not UTF-8"))?;
        Ok(text.lines().map(str::to_owned).collect())
    }
}

/// A process that holds the owned utun and the pass anchor's lock beside
/// the adapter. Pass rules name the utun, and a utun name is reused once
/// its last descriptor closes, so the name must never be released while a
/// pass names it. In process the adapter clears first and then releases
/// the sentinel. If the process ends any other way (a SIGKILL, a crash, a
/// clear that failed at drop), the sentinel's input reaches end of file
/// and it empties the pass anchor, retrying until pf confirms it is empty,
/// before its copies close: only then can the utun name or the anchor go
/// to anyone else.
pub(super) trait Sentinel: Send {
    /// The pass anchor names this utun no more: end without touching pf.
    fn release(self: Box<Self>) -> io::Result<()>;
    /// The pass anchor may still name this utun: empty it, then end.
    fn abandon(self: Box<Self>);
    /// The sentinel has ended on its own (it was killed, or it could not
    /// start its program). Once true, it stays true.
    fn ended(&mut self) -> bool;
    /// A pass-writing child keeps the cleanup pipe from reaching EOF early.
    fn cleanup_fence(&self) -> io::Result<Option<File>>;
}

pub(super) struct SystemPfctl;

impl Pfctl for SystemPfctl {
    fn run(&self, arguments: &[&str], input: Option<&str>) -> io::Result<Run> {
        bounded(PFCTL, arguments, input, PFCTL_LIMIT)
    }

    fn run_holding(&self, arguments: &[&str], input: Option<&str>, held: &File) -> io::Result<Run> {
        bounded_holding(PFCTL, arguments, input, PFCTL_LIMIT, &[held.as_raw_fd()])
    }

    fn sentinel(self: Arc<Self>, anchor: &str, held: &[RawFd]) -> io::Result<Box<dyn Sentinel>> {
        Ok(Box::new(SystemSentinel::start(
            PFCTL,
            anchor,
            held,
            PFCTL_LIMIT,
        )?))
    }
}

/// The sentinel's program, run by `/bin/sh` with the anchor as `$1`,
/// pfctl's path as `$2` and the bound on one pfctl run, in whole seconds,
/// as `$3`, with the accepted read-back diagnostics in `$4` and `$5`. It
/// ignores hang-up, interrupt and termination. A zero exit with an empty
/// anchor or the recognized absent-anchor diagnostic ends cleanup.
///
/// Each pfctl run is bounded like the adapter's own: a timer kills it once
/// it has run for `$3` seconds, and the attempt counts as failed. pfctl,
/// the timer and `sleep` get none of the held descriptors (3 and up), so a
/// child that outlives the sentinel never holds the utun or the anchor
/// lock. The sentinel itself holds both until the anchor reads back empty:
/// a pfctl that never returns, even to SIGKILL, keeps them held, and a new
/// open of the anchor is refused meanwhile.
const SENTINEL: &str = r#"trap '' HUP INT TERM PIPE
anchor=$1 pfctl=$2 limit=$3 altq=$4 absent=$5
bounded() {
  "$@" 3>&- 4>&- 5>&- 6>&- 7>&- 8>&- 9>&- &
  run=$!
  (sleep "$limit"; kill -9 "$run") </dev/null >/dev/null 2>&1 3>&- 4>&- 5>&- 6>&- 7>&- 8>&- 9>&- &
  timer=$!
  wait "$run"
  status=$?
  kill -9 "$timer" 2>/dev/null
  wait "$timer" 2>/dev/null
  return "$status"
}
IFS= read -r verdict
[ "$verdict" = release ] && exit 0
while :; do
  bounded "$pfctl" -a "$anchor" -F rules >/dev/null 2>&1
  if rules=$(bounded "$pfctl" -a "$anchor" -s rules 2>&1); then
    case "$rules" in
      ''|"$altq"|"$absent"|"$altq
$absent") exit 0 ;;
    esac
  fi
  sleep 1 3>&- 4>&- 5>&- 6>&- 7>&- 8>&- 9>&-
done
"#;

pub(super) struct SystemSentinel(Option<system::Spawned>);

impl SystemSentinel {
    pub(super) fn start(
        pfctl: &str,
        anchor: &str,
        held: &[RawFd],
        limit: Duration,
    ) -> io::Result<Self> {
        let c = |text: &str| {
            CString::new(text).map_err(|_| io::Error::other("a sentinel argument contains NUL"))
        };
        let arguments = [
            c("-c")?,
            c(SENTINEL)?,
            c("canaveral-pass-sentinel")?,
            c(anchor)?,
            c(pfctl)?,
            c(&limit.as_secs().max(1).to_string())?,
            c(&ALTQ.join("\n"))?,
            c(NO_ANCHOR)?,
        ];
        let environment = [c("PATH=/usr/bin:/bin:/usr/sbin:/sbin")?, c("LC_ALL=C")?];
        let child = system::spawn_holding(c"/bin/sh", &arguments, &environment, held)?;
        Ok(Self(Some(child)))
    }
}

impl Sentinel for SystemSentinel {
    fn release(mut self: Box<Self>) -> io::Result<()> {
        let mut child = self.0.take().expect("a sentinel is released once");
        let told = child
            .stdin
            .take()
            .map_or(Ok(()), |mut stdin| stdin.write_all(b"release\n"));
        let deadline = Instant::now() + PFCTL_LIMIT;
        let ended = loop {
            match child.try_wait()? {
                Some(clean) => break clean,
                None if Instant::now() >= deadline => {
                    // The anchor is already clear, so ending it here leaves
                    // nothing behind.
                    child.kill();
                    break false;
                }
                None => thread::sleep(Duration::from_millis(1)),
            }
        };
        told?;
        if ended {
            Ok(())
        } else {
            Err(io::Error::other(
                "the pass anchor sentinel did not end when released",
            ))
        }
    }

    fn abandon(mut self: Box<Self>) {
        if let Some(child) = self.0.take() {
            child.detach();
        }
    }

    fn cleanup_fence(&self) -> io::Result<Option<File>> {
        let stdin = self
            .0
            .as_ref()
            .and_then(|child| child.stdin.as_ref())
            .ok_or_else(|| io::Error::other("the pass anchor sentinel has no cleanup pipe"))?;
        stdin.try_clone().map(Some)
    }

    fn ended(&mut self) -> bool {
        let Some(child) = self.0.as_mut() else {
            return true;
        };
        // Leave disposal to the caller, which closes admission as soon as
        // it observes the exit. A transient interrupted poll is retried.
        match child.try_wait() {
            Ok(None) => false,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => false,
            _ => true,
        }
    }
}

impl Drop for SystemSentinel {
    /// Neither released nor abandoned (an unwinding panic): the anchor may
    /// still name the utun, so the sentinel empties it.
    fn drop(&mut self) {
        if let Some(child) = self.0.take() {
            child.detach();
        }
    }
}

/// Run `program` by absolute path with an explicit argument vector, no
/// shell and a fixed environment, feed it `input`, and kill it once it has
/// run for `limit`. The child inherits its three pipes and no other
/// descriptor of the adapter (see [`system::spawn`]).
pub(super) fn bounded(
    program: &str,
    arguments: &[&str],
    input: Option<&str>,
    limit: Duration,
) -> io::Result<Run> {
    bounded_holding(program, arguments, input, limit, &[])
}

fn bounded_holding(
    program: &str,
    arguments: &[&str],
    input: Option<&str>,
    limit: Duration,
    held: &[RawFd],
) -> io::Result<Run> {
    let deadline = Instant::now() + limit;
    let c = |text: &str| {
        CString::new(text).map_err(|_| io::Error::other("a pfctl argument contains NUL"))
    };
    let path = c(program)?;
    let arguments = arguments
        .iter()
        .map(|argument| c(argument))
        .collect::<io::Result<Vec<_>>>()?;
    let environment = [c("PATH=/usr/bin:/bin:/usr/sbin:/sbin")?, c("LC_ALL=C")?];
    let mut child = if held.is_empty() {
        system::spawn(&path, &arguments, &environment, input.is_some())?
    } else {
        system::spawn_retaining(
            &path,
            &arguments,
            &environment,
            input.is_some(),
            held,
            false,
        )?
    };
    let stdout = child.stdout.take().map(collect);
    let stderr = child.stderr.take().map(collect);
    // The rules are a few hundred bytes: they fit the pipe buffer, so this
    // write does not wait on the child. Closing stdin ends the input.
    let written = match (input, child.stdin.take()) {
        (Some(input), Some(mut stdin)) => stdin.write_all(input.as_bytes()),
        _ => Ok(()),
    };
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break Some(status);
        }
        if Instant::now() >= deadline {
            child.kill();
            break None;
        }
        thread::sleep(Duration::from_millis(1));
    };
    // The pipes close with the child, so the readers end.
    let stdout = stdout.map(|reader| reader.join()).transpose();
    let stderr = stderr.map(|reader| reader.join()).transpose();
    let Some(status) = status else {
        return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            format!("{program} ran past {limit:?} and was killed"),
        ));
    };
    written?;
    let text = |bytes: Option<io::Result<Vec<u8>>>| -> io::Result<String> {
        String::from_utf8(bytes.unwrap_or(Ok(Vec::new()))?)
            .map_err(|_| io::Error::other(format!("{program} printed bytes that are not UTF-8")))
    };
    let (stdout, stderr) = match (stdout, stderr) {
        (Ok(stdout), Ok(stderr)) => (text(stdout)?, text(stderr)?),
        _ => {
            return Err(io::Error::other(format!(
                "{program} output reader panicked"
            )))
        }
    };
    Ok(Run {
        success: status,
        stdout,
        stderr,
    })
}

fn collect(mut pipe: impl Read + Send + 'static) -> thread::JoinHandle<io::Result<Vec<u8>>> {
    thread::spawn(move || {
        let mut bytes = Vec::new();
        (&mut pipe)
            .take(OUTPUT_LIMIT as u64 + 1)
            .read_to_end(&mut bytes)?;
        if bytes.len() > OUTPUT_LIMIT {
            // Keep reading so the child is not blocked on a full pipe.
            io::copy(&mut pipe, &mut io::sink())?;
            return Err(io::Error::other("pfctl output exceeds the limit"));
        }
        Ok(bytes)
    })
}

fn unrecognised(what: &str, line: &str) -> FilterRefusal {
    FilterRefusal::Unavailable(format!("unrecognised pfctl {what} output: {line:?}"))
}

/// Diagnostic lines other than the ALTQ notice.
fn notices(run: &Run) -> impl Iterator<Item = &str> {
    run.stderr
        .lines()
        .filter(|line| !line.is_empty() && !ALTQ.contains(line))
}

fn failed(what: &str, run: &Run) -> FilterRefusal {
    FilterRefusal::Unavailable(format!(
        "pfctl {what} failed: {}",
        notices(run).collect::<Vec<_>>().join("; ")
    ))
}

/// The run succeeded and printed nothing on its diagnostic stream beyond
/// the ALTQ notice and `allowed`.
pub(super) fn quiet(what: &str, run: &Run, allowed: &[&str]) -> Result<(), FilterRefusal> {
    if !run.success {
        return Err(failed(what, run));
    }
    match notices(run).find(|line| !allowed.contains(line)) {
        Some(line) => Err(unrecognised(what, line)),
        None => Ok(()),
    }
}

/// `pfctl -a <anchor> -f -`: the load succeeded. The diagnostic stream may
/// hold the ALTQ notice and, whole and in order, the `-f` notice macOS 15
/// prints for every load; nothing else, and nothing on standard output.
pub(super) fn parse_load(run: &Run) -> Result<(), FilterRefusal> {
    if !run.success {
        return Err(failed("-f", run));
    }
    let notices: Vec<&str> = notices(run).collect();
    if !(notices.is_empty() || notices == LOAD_NOTICE) {
        // Name the first line that departs from the notice.
        let line = notices
            .iter()
            .enumerate()
            .find(|(index, line)| LOAD_NOTICE.get(*index) != Some(*line))
            .map_or(notices[0], |(_, line)| *line);
        return Err(unrecognised("-f", line));
    }
    match run.stdout.lines().find(|line| !line.is_empty()) {
        Some(line) => Err(unrecognised("-f", line)),
        None => Ok(()),
    }
}

/// `pfctl -E`: the reference token. The token line may be on either stream.
pub(super) fn parse_token(run: &Run) -> Result<u64, FilterRefusal> {
    if !run.success {
        return Err(failed("-E", run));
    }
    let mut token = None;
    for line in run.stdout.lines().chain(run.stderr.lines()) {
        if line.is_empty() || ALTQ.contains(&line) || line == ENABLED {
            continue;
        }
        match line
            .strip_prefix("Token : ")
            .filter(|digits| !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit()))
            .and_then(|digits| digits.parse::<u64>().ok())
        {
            Some(value) if token.is_none() && value != 0 => token = Some(value),
            _ => return Err(unrecognised("-E", line)),
        }
    }
    token.ok_or_else(|| FilterRefusal::Unavailable("pfctl -E printed no reference token".into()))
}

/// `pfctl -X`: the reference was released, as the last one or with a
/// count of others remaining. Exactly one of those lines, beside the ALTQ
/// notice, and nothing on standard output.
pub(super) fn parse_release(run: &Run) -> Result<(), FilterRefusal> {
    if !run.success {
        return Err(failed("-X", run));
    }
    let released = |line: &str| {
        line == RELEASED_LAST
            || line
                .strip_prefix(RELEASED_SHARED.0)
                .and_then(|rest| rest.strip_suffix(RELEASED_SHARED.1))
                .is_some_and(numeric)
    };
    let mut lines = notices(run);
    match (lines.next(), lines.next()) {
        (Some(line), None) if released(line) => {}
        (None, _) => return Err(unrecognised("-X", "")),
        (Some(line), None) | (_, Some(line)) => return Err(unrecognised("-X", line)),
    }
    match run.stdout.lines().find(|line| !line.is_empty()) {
        Some(line) => Err(unrecognised("-X", line)),
        None => Ok(()),
    }
}

/// `pfctl -s info`: whether pf is enabled. The status line is read
/// exactly; the counters after it only have to have the counter shape.
pub(super) fn parse_enabled(run: &Run) -> Result<bool, FilterRefusal> {
    quiet("-s info", run, &[])?;
    let mut lines = run.stdout.lines();
    let first = lines.next().unwrap_or_default();
    let words: Vec<&str> = first.split_whitespace().collect();
    let enabled = match words.get(..2) {
        Some(["Status:", "Enabled"]) => true,
        Some(["Status:", "Disabled"]) => false,
        _ => return Err(unrecognised("-s info", first)),
    };
    let mut rest = &words[2..];
    if let ["for", days, "days", clock, tail @ ..] = rest {
        if !(numeric(days) && is_clock(clock)) {
            return Err(unrecognised("-s info", first));
        }
        rest = tail;
    }
    if !matches!(rest, [] | ["Debug:", _]) {
        return Err(unrecognised("-s info", first));
    }
    match lines.find(|line| !(line.trim().is_empty() || heading(line) || counter(line))) {
        Some(line) => Err(unrecognised("-s info", line)),
        None => Ok(enabled),
    }
}

fn numeric(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit())
}

fn is_clock(text: &str) -> bool {
    let parts: Vec<&str> = text.split(':').collect();
    parts.len() == 3 && parts.iter().all(|part| part.len() == 2 && numeric(part))
}

/// A section heading such as `State Table   Total   Rate`.
fn heading(line: &str) -> bool {
    line.starts_with(|first: char| first.is_ascii_uppercase())
        && line
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, ' ' | '-' | '_' | '.'))
}

/// An indented counter such as `  searches   12   2.4/s`.
fn counter(line: &str) -> bool {
    let Some(body) = line.strip_prefix("  ") else {
        return false;
    };
    let words: Vec<&str> = body.split_whitespace().collect();
    let name = words
        .iter()
        .take_while(|word| word.chars().all(|c| c.is_ascii_alphabetic() || c == '-'))
        .count();
    let values = &words[name..];
    name > 0
        && !values.is_empty()
        && values.iter().all(|value| {
            numeric(value)
                || value.strip_suffix("/s").is_some_and(|rate| {
                    rate.split_once('.')
                        .is_some_and(|(whole, part)| numeric(whole) && numeric(part))
                })
        })
}

/// `pfctl -s rules` on the main ruleset: the `com.apple` anchor point is
/// evaluated, and nothing before it can pass a packet with `quick`.
pub(super) fn check_main(run: &Run) -> Result<(), FilterRefusal> {
    quiet("-s rules", run, &[])?;
    for line in run.stdout.lines() {
        if line == HOOK {
            return Ok(());
        }
        let words: Vec<&str> = line.split_whitespace().collect();
        match words.first().copied() {
            // Normalisation and shaping decide nothing; a block never passes;
            // a pass without quick is overridden by the anchor's quick rules.
            Some("scrub" | "scrub-anchor" | "dummynet-anchor" | "block") => {}
            Some("pass") if !words.contains(&"quick") => {}
            _ => return Err(FilterRefusal::EarlierRule(line.to_owned())),
        }
    }
    Err(FilterRefusal::NotReached)
}

/// A node's pass anchor name under `com.apple`.
pub(super) fn pass_leaf(node: NodeId) -> String {
    format!("{PASS_NAME}{}", node.simple())
}

/// `pfctl -a com.apple -s Anchors`: nothing sorts before the block anchor
/// but the anchors named exactly in `allowed`, which in production is this
/// adapter's own pass anchor alone.
///
/// Any other listed anchor refuses, whatever its filter rules read back as,
/// a name that merely starts like a pass anchor (`000.canaveral.vendor`)
/// included: verification reads back only the adapter's own pass anchor, so
/// another one could hold any rule.
/// An empty filter-rule listing does not show that an anchor passes
/// nothing: it may hold a translation rule with a pass action, which the
/// filter-rule listing does not show, and an anchor flushed after it passed
/// a flow leaves that flow's state, which pf matches before it evaluates the
/// block anchor's `quick` rules. pf keeps a flushed anchor and still lists
/// it, so flushing one does not clear this refusal.
pub(super) fn check_siblings(run: &Run, allowed: &[String]) -> Result<(), FilterRefusal> {
    quiet("-s Anchors", run, &[])?;
    for line in run.stdout.lines() {
        let name = line
            .strip_prefix("  com.apple/")
            .filter(|name| !name.is_empty() && !name.contains(['/', ' ', '\t']))
            .ok_or_else(|| unrecognised("-s Anchors", line))?;
        if name < BLOCK_NAME && !allowed.iter().any(|allowed| allowed == name) {
            return Err(FilterRefusal::EarlierAnchor(name.to_owned()));
        }
    }
    Ok(())
}

/// What `pfctl -a <anchor> -s rules` showed for that one anchor.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum Anchor {
    /// pf has no such anchor. Legitimate only where nothing is expected in
    /// it: before provisioning, and in a pass anchor with nothing loaded or
    /// after it was flushed. Wherever rules are expected it is a refusal.
    Absent,
    /// The anchor exists and holds these rules, possibly none.
    Rules(Vec<String>),
}

impl Anchor {
    /// The rules, none for an absent anchor.
    pub fn rules(self) -> Vec<String> {
        match self {
            Self::Absent => Vec::new(),
            Self::Rules(rules) => rules,
        }
    }
}

/// `pfctl -a <anchor> -s rules`, asked of exactly one anchor (never a
/// wildcard). macOS 15 reports an anchor that does not exist with a zero
/// exit, nothing on standard output and `DIOCGETRULES: Invalid argument`
/// after the ALTQ notice: only that exact shape reads as absent. Any other
/// diagnostic line, alone or beside it, is unrecognised.
pub(super) fn anchor_rules(run: &Run) -> Result<Anchor, FilterRefusal> {
    if run.success && run.stdout.is_empty() && notices(run).eq([NO_ANCHOR]) {
        return Ok(Anchor::Absent);
    }
    quiet("-a -s rules", run, &[])?;
    Ok(Anchor::Rules(
        run.stdout.lines().map(str::to_owned).collect(),
    ))
}

/// Whether an anchor read back holds exactly `expected`, in any order.
/// pfctl's default ruleset optimizer may reorder the rules it loads: on
/// hosted macOS 15 it printed a pass anchor's IPv4 and IPv6 rules grouped by
/// interface and direction, not in the order they were written. Each
/// adapter anchor holds quick rules of one action only (block in the block
/// anchor, pass in a pass anchor), so when the two hold the same rules the
/// same number of times their order cannot change what the anchor decides.
/// Any added, missing, changed or repeated rule is still a mismatch.
pub(super) fn same_rules(found: &[String], expected: &[String]) -> bool {
    let sorted = |rules: &[String]| {
        let mut rules = rules.to_vec();
        rules.sort_unstable();
        rules
    };
    found.len() == expected.len() && sorted(found) == sorted(expected)
}

fn family(prefix: OverlayPrefix) -> &'static str {
    if prefix.network.is_ipv4() {
        "inet"
    } else {
        "inet6"
    }
}

fn cidr(prefix: OverlayPrefix) -> String {
    format!("{}/{}", prefix.network, prefix.length)
}

/// The provisioned block rules, as pfctl prints them.
pub fn block_rules(prefixes: &[OverlayPrefix]) -> Vec<String> {
    prefixes
        .iter()
        .flat_map(|&prefix| {
            let (family, network) = (family(prefix), cidr(prefix));
            [
                format!("block drop quick {family} from any to {network}"),
                format!("block drop quick {family} from {network} to any"),
            ]
        })
        .collect()
}

/// The adapter's pass rules, as pfctl prints them: lo0 to and from each
/// local overlay address, and with `utun`, that interface from each local
/// address into its prefix and from the prefix to it.
pub(super) fn pass_rules(
    prefixes: &[OverlayPrefix],
    local: &BTreeSet<IpAddr>,
    utun: Option<&str>,
) -> Vec<String> {
    let mut rules = Vec::new();
    for &prefix in prefixes {
        let (family, network) = (family(prefix), cidr(prefix));
        for &address in local.iter().filter(|&&address| prefix.contains(address)) {
            rules.push(format!(
                "pass quick on lo0 {family} from any to {address} no state"
            ));
            rules.push(format!(
                "pass quick on lo0 {family} from {address} to any no state"
            ));
            if let Some(utun) = utun {
                let on = if mutation::active("pf-widen-pass") {
                    String::new()
                } else {
                    format!(" on {utun}")
                };
                rules.push(format!(
                    "pass out quick{on} {family} from {address} to {network} no state"
                ));
                rules.push(format!(
                    "pass in quick{on} {family} from {network} to {address} no state"
                ));
            }
        }
    }
    rules
}

fn text(rules: &[String]) -> String {
    rules.iter().map(|rule| format!("{rule}\n")).collect()
}

/// The adapter's view of pf: its own pass anchor, its enable reference and
/// the outcome of each verification.
pub(super) struct PacketFilter {
    pfctl: Arc<dyn Pfctl>,
    /// The authoritative source of the block rules, read again at every
    /// check and around every repair.
    provisioning: Arc<dyn Provisioning>,
    prefixes: Vec<OverlayPrefix>,
    pass_anchor: String,
    /// The anchors under `com.apple` that may sort before the block anchor,
    /// by exact name: this adapter's own pass anchor and, in production,
    /// nothing else. Only the hosted fixture adds to it
    /// (`with_fixture_peers`), and that method exists only in its build.
    earlier: Vec<String>,
    /// Admission and status share this lock. It never spans kernel or
    /// filesystem calls, other locks, or worker waits.
    enforcement: Mutex<EnforcementState>,
    /// Serializes rule operations, which may block.
    state: Mutex<State>,
}

#[derive(Default)]
pub(super) struct EnforcementState {
    pub epoch: u64,
    pub watch_started: Option<u64>,
    pub watcher_lost: bool,
    pub sentinel_lost: bool,
    utun: bool,
    reference: bool,
    checks: u64,
    last: Option<Result<(), FilterRefusal>>,
    restored: u64,
    degraded: Option<FilterRefusal>,
    pub withdrawal_failed: Option<FilterRefusal>,
}

#[derive(Default)]
struct State {
    local: BTreeSet<IpAddr>,
    /// The rules the pass anchor must hold.
    pass: Vec<String>,
    utun: bool,
    token: Option<u64>,
}

impl PacketFilter {
    pub fn new(
        pfctl: Arc<dyn Pfctl>,
        provisioning: Arc<dyn Provisioning>,
        prefixes: Vec<OverlayPrefix>,
        node: NodeId,
    ) -> Self {
        Self {
            pfctl,
            provisioning,
            prefixes,
            pass_anchor: format!("{APPLE}/{}", pass_leaf(node)),
            earlier: vec![pass_leaf(node)],
            enforcement: Mutex::new(EnforcementState::default()),
            state: Mutex::new(State::default()),
        }
    }

    /// The hosted fixture runs several nodes on one runner, and pf keeps
    /// listing a pass anchor after it is flushed, so each fixture adapter
    /// also tolerates the other fixture nodes' pass anchors, by exact name.
    /// This exists only in the fixture build (`test` with
    /// `macos-wire-tests`); a production adapter exempts its own anchor
    /// alone.
    #[cfg(all(test, feature = "macos-wire-tests"))]
    pub fn with_fixture_peers(mut self, peers: &[NodeId]) -> Self {
        self.earlier
            .extend(peers.iter().map(|peer| pass_leaf(*peer)));
        self
    }

    #[cfg(test)]
    pub fn epoch(&self) -> u64 {
        self.enforcement().epoch
    }

    pub fn enforcement(&self) -> std::sync::MutexGuard<'_, EnforcementState> {
        self.enforcement
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn refuse(&self, refusal: &FilterRefusal) {
        let mut enforcement = self.enforcement();
        enforcement.epoch += 1;
        enforcement.degraded = Some(refusal.clone());
    }

    fn set_token(&self, state: &mut State, token: Option<u64>) {
        state.token = token;
        self.enforcement().reference = token.is_some();
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    #[cfg(test)]
    pub fn status(&self) -> PacketFilterStatus {
        self.status_at(&self.enforcement(), false)
    }

    pub fn status_at(&self, state: &EnforcementState, stalled: bool) -> PacketFilterStatus {
        PacketFilterStatus {
            block_anchor: BLOCK_ANCHOR,
            pass_anchor: self.pass_anchor.clone(),
            utun_pass: state.utun,
            reference: state.reference,
            checks: state.checks,
            last: state.last.clone(),
            restored: state.restored,
            degraded: state.degraded.clone(),
            withdrawal_failed: state.withdrawal_failed.clone(),
            sentinel_lost: state.sentinel_lost,
            watcher_lost: state.watcher_lost,
            watcher_stalled: stalled,
        }
    }

    /// The pass anchor's name under `com.apple`, which also names its
    /// system-wide lock and owner record.
    pub fn pass_leaf(&self) -> &str {
        self.pass_anchor
            .strip_prefix("com.apple/")
            .unwrap_or(&self.pass_anchor)
    }

    /// Start the sentinel that holds `held` and empties this pass anchor
    /// if the adapter ends without clearing it.
    pub fn sentinel(&self, held: &[RawFd]) -> io::Result<Box<dyn Sentinel>> {
        Arc::clone(&self.pfctl).sentinel(&self.pass_anchor, held)
    }

    #[cfg(test)]
    pub fn granted(&self) -> bool {
        self.state().utun
    }

    fn run(&self, arguments: &[&str], input: Option<&str>) -> Result<Run, FilterRefusal> {
        self.pfctl.run(arguments, input).map_err(|error| {
            FilterRefusal::Unavailable(format!("pfctl {}: {error}", arguments.join(" ")))
        })
    }

    fn run_holding(
        &self,
        arguments: &[&str],
        input: Option<&str>,
        held: &File,
    ) -> Result<Run, FilterRefusal> {
        self.pfctl
            .run_holding(arguments, input, held)
            .map_err(|error| {
                FilterRefusal::Unavailable(format!("pfctl {}: {error}", arguments.join(" ")))
            })
    }

    /// `pfctl -a <anchor> -s rules` for exactly the one anchor named.
    fn anchor(&self, anchor: &str) -> Result<Anchor, FilterRefusal> {
        anchor_rules(&self.run(&["-a", anchor, "-s", "rules"], None)?)
    }

    /// Make the pass anchor hold exactly `rules`, then expect them.
    fn load(
        &self,
        state: &mut State,
        rules: Vec<String>,
        utun: bool,
        held: Option<&File>,
    ) -> Result<(), FilterRefusal> {
        // Whatever happens next, a grant verified before it is out of date.
        {
            let mut enforcement = self.enforcement();
            if state.utun && !utun {
                enforcement.epoch += 1;
            }
            // A load can take effect even if its caller never gets a reply.
            enforcement.utun |= utun;
        }
        state.pass = rules;
        let anchor = self.pass_anchor.as_str();
        let loaded = if state.pass.is_empty() {
            // Flush only what is there: an absent or empty anchor already
            // holds nothing.
            self.anchor(anchor).and_then(|found| {
                if found.rules().is_empty() {
                    return Ok(());
                }
                let run = self.run(&["-a", anchor, "-F", "rules"], None)?;
                quiet("-F rules", &run, &[CLEARED])
            })
        } else {
            let args = ["-a", anchor, "-f", "-"];
            let rules = text(&state.pass);
            match held {
                Some(held) => self.run_holding(&args, Some(&rules), held),
                None => self.run(&args, Some(&rules)),
            }
            .and_then(|run| parse_load(&run))
        };
        let loaded = loaded.and_then(|()| {
            if !utun {
                let found = self.anchor(anchor)?.rules();
                if !same_rules(&found, &state.pass) {
                    return Err(FilterRefusal::PassDrift(found));
                }
            }
            Ok(())
        });
        // After a failure the anchor may still hold utun passes.
        let was_utun = state.utun;
        state.utun = utun || (loaded.is_err() && was_utun);
        let mut enforcement = self.enforcement();
        enforcement.utun = state.utun;
        if let Err(refusal) = &loaded {
            enforcement.epoch += 1;
            if utun || !was_utun {
                enforcement.degraded = Some(refusal.clone());
            }
        }
        if !utun && (was_utun || enforcement.withdrawal_failed.is_some()) {
            enforcement.withdrawal_failed = loaded.as_ref().err().cloned();
        }
        loaded
    }

    /// The provisioning source still holds exactly the block rules this
    /// adapter was configured with. Anything else, an unreadable or
    /// untrusted file included, means a reprovisioning superseded it.
    fn provisioned(&self) -> Result<(), FilterRefusal> {
        let rules = self
            .provisioning
            .rules()
            .map_err(|error| FilterRefusal::Superseded(error.to_string()))?;
        if rules != block_rules(&self.prefixes) {
            return Err(FilterRefusal::Superseded(format!("it now holds {rules:?}")));
        }
        Ok(())
    }

    fn check(&self, state: &State) -> Result<(), FilterRefusal> {
        // First: an adapter whose configuration was superseded repairs
        // nothing, so its refusal must come before any repairable one.
        self.provisioned()?;
        if !parse_enabled(&self.run(&["-s", "info"], None)?)? {
            return Err(FilterRefusal::Disabled);
        }
        check_main(&self.run(&["-s", "rules"], None)?)?;
        check_siblings(
            &self.run(&["-a", APPLE, "-s", "Anchors"], None)?,
            &self.earlier,
        )?;
        // The block anchor must be present and exact: absent or empty is
        // unprovisioned.
        let block = match self.anchor(BLOCK_ANCHOR)? {
            Anchor::Rules(rules) if !rules.is_empty() => rules,
            Anchor::Absent | Anchor::Rules(_) => return Err(FilterRefusal::NotProvisioned),
        };
        if !same_rules(&block, &block_rules(&self.prefixes)) {
            return Err(FilterRefusal::BlockDrift(block));
        }
        // The pass anchor may be absent only while nothing is loaded in it.
        let pass = self.anchor(&self.pass_anchor)?.rules();
        if !same_rules(&pass, &state.pass) {
            return Err(FilterRefusal::PassDrift(pass));
        }
        self.provisioned()
    }

    fn verify_locked(&self, state: &mut State) -> Result<(), FilterRefusal> {
        let result = self.check(state);
        let mut enforcement = self.enforcement();
        if result == Err(FilterRefusal::Disabled) {
            // Disabling pf invalidates every reference. The kernel may hand
            // our old token value to someone else, so it is never released.
            state.token = None;
            enforcement.reference = false;
        }
        enforcement.checks += 1;
        enforcement.last = Some(result.clone());
        enforcement.degraded = result.as_ref().err().cloned();
        if result.is_err() {
            enforcement.epoch += 1;
        }
        result
    }

    /// Everything a grant rests on: pf enabled, the anchor point reached,
    /// nothing earlier that passes, the block anchor as provisioned and the
    /// pass anchor as loaded.
    pub fn verify(&self) -> Result<(), FilterRefusal> {
        self.verify_locked(&mut self.state())
    }

    /// At open, with the system-wide anchor lock held: drop whatever an
    /// earlier run of this owner left in its pass anchor (it may name a utun
    /// that is now someone else's), then require the provisioned state.
    /// `owned` is the evidence that the rules found are this owner's: the
    /// owner record names this installation, node and boot. Without it a
    /// non-empty anchor is refused, never flushed.
    pub fn start(&self, owned: bool) -> Result<(), FilterRefusal> {
        let mut state = self.state();
        self.enforcement().epoch += 1;
        state.local.clear();
        if !owned {
            let found = self.anchor(&self.pass_anchor)?.rules();
            if !found.is_empty() {
                let refusal = FilterRefusal::Unowned(found);
                self.enforcement().last = Some(Err(refusal.clone()));
                return Err(refusal);
            }
        }
        self.load(&mut state, Vec::new(), false, None)?;
        self.verify_locked(&mut state)
    }

    /// After a refused verification: load the deny rules again wherever the
    /// adapter can, before anything else. pf disabled is enabled under a new
    /// reference, a missing or drifted block anchor is loaded with the
    /// provisioned rules, and the pass anchor goes back to the lo0 passes
    /// (the utun passes went with the grant). A drift it cannot repair (the
    /// hook, an earlier rule or anchor, pfctl itself) is recorded as
    /// degraded isolation and returned, and so is a superseded
    /// configuration, for which nothing at all is rewritten. Admission
    /// stays closed either way: the refusal already moved the epoch.
    pub fn restore(&self) -> Result<(), FilterRefusal> {
        let mut state = self.state();
        let result = self.restore_locked(&mut state);
        let mut enforcement = self.enforcement();
        enforcement.checks += 1;
        enforcement.last = Some(result.clone().map(drop));
        match &result {
            Ok(repaired) => {
                enforcement.restored += u64::from(*repaired);
                enforcement.degraded = None;
            }
            Err(refusal) => enforcement.degraded = Some(refusal.clone()),
        }
        result.map(drop)
    }

    /// Returns whether anything was repaired.
    fn restore_locked(&self, state: &mut State) -> Result<bool, FilterRefusal> {
        let mut repaired = false;
        // One repair per kind of drift; each is checked again in full.
        for _ in 0..4 {
            let refusal = match self.check(state) {
                Ok(()) => return Ok(repaired),
                Err(refusal) => refusal,
            };
            self.refuse(&refusal);
            match refusal {
                FilterRefusal::Disabled => {
                    // Disabling invalidated every reference, ours included.
                    self.set_token(state, None);
                    self.enable_provisioned(state)?;
                }
                FilterRefusal::NotProvisioned | FilterRefusal::BlockDrift(_) => {
                    let updates = self.lock_updates()?;
                    self.provisioned()?;
                    let rules = text(&block_rules(&self.prefixes));
                    parse_load(&self.run_holding(
                        &["-a", BLOCK_ANCHOR, "-f", "-"],
                        Some(&rules),
                        &updates,
                    )?)?;
                    // Detect changes by a writer that did not take the lock.
                    self.provisioned()?;
                }
                FilterRefusal::PassDrift(_) => {
                    let rules = pass_rules(&self.prefixes, &state.local, None);
                    self.load(state, rules, false, None)?;
                }
                other => return Err(other),
            }
            repaired = true;
        }
        self.check(state).map(|()| repaired)
    }

    fn lock_updates(&self) -> Result<File, FilterRefusal> {
        self.provisioning
            .lock_updates()
            .map_err(|error| FilterRefusal::Unavailable(format!("block anchor lock: {error}")))
    }

    fn enable_provisioned(&self, state: &mut State) -> Result<(), FilterRefusal> {
        let updates = self.lock_updates()?;
        self.provisioned()?;
        let token = parse_token(&self.run_holding(&["-E"], None, &updates)?)?;
        self.set_token(state, Some(token));
        Ok(())
    }

    /// At configure, before the utun exists: take this adapter's enable
    /// reference, load the lo0 passes for `local` and verify.
    pub fn prepare(&self, local: &BTreeSet<IpAddr>) -> Result<(), FilterRefusal> {
        let mut state = self.state();
        if state.token.is_none() {
            if let Err(refusal) = self.enable_provisioned(&mut state) {
                self.refuse(&refusal);
                return Err(refusal);
            }
        }
        state.local = local.clone();
        let rules = pass_rules(&self.prefixes, local, None);
        self.load(&mut state, rules, false, None)?;
        self.verify_locked(&mut state)
    }

    /// As part of an admission: load the utun passes and verify. The caller
    /// must still hold the enforcement epoch it had before this operation.
    pub fn grant(&self, utun: &str, held: Option<&File>) -> Result<(), FilterRefusal> {
        let mut state = self.state();
        if let Err(refusal) = self.provisioned() {
            self.refuse(&refusal);
            return Err(refusal);
        }
        let rules = pass_rules(&self.prefixes, &state.local, Some(utun));
        self.load(&mut state, rules, true, held)?;
        self.verify_locked(&mut state)
    }

    fn withdraw_locked(&self, state: &mut State) -> Result<(), FilterRefusal> {
        if !state.utun || mutation::active("pf-keep-pass") {
            return Ok(());
        }
        let rules = pass_rules(&self.prefixes, &state.local, None);
        self.load(state, rules, false, None)
    }

    /// After a close: back to the lo0 passes. Nothing if no utun pass is
    /// loaded.
    pub fn withdraw(&self) -> Result<(), FilterRefusal> {
        self.withdraw_locked(&mut self.state())
    }

    /// Withdraw only while `closed` holds, checked under the filter lock.
    pub fn withdraw_if(&self, closed: impl FnOnce() -> bool) -> Result<(), FilterRefusal> {
        let mut state = self.state();
        if !state.utun || !closed() {
            return Ok(());
        }
        self.withdraw_locked(&mut state)
    }

    /// At uninstall, before the utun is released: empty the pass anchor.
    pub fn clear(&self) -> Result<(), FilterRefusal> {
        let mut state = self.state();
        if mutation::active("pf-keep-pass") {
            return Ok(());
        }
        state.local.clear();
        self.enforcement().epoch += 1;
        self.load(&mut state, Vec::new(), false, None)
    }

    /// Release this adapter's enable reference. pf stays enabled while
    /// anyone else holds one.
    pub fn release(&self) -> Result<(), FilterRefusal> {
        let mut state = self.state();
        let Some(token) = state.token else {
            return Ok(());
        };
        self.set_token(&mut state, None);
        parse_release(&self.run(&["-X", &token.to_string()], None)?)
    }

    #[cfg(all(test, feature = "macos-wire-tests"))]
    pub fn token_for_fixture(&self) -> Option<u64> {
        self.state().token
    }
}

/// Test-only: `MESH_MACOS_MUTATION=pf-widen-pass` drops the interface from
/// the utun pass rules; `pf-keep-pass` leaves them loaded after close and
/// uninstall. The hosted fixture shows that each fails at its designated
/// assertion with egress observed.
mod mutation {
    #[cfg(all(test, feature = "macos-wire-tests"))]
    pub(super) fn active(name: &str) -> bool {
        static MUTATION: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
        MUTATION
            .get_or_init(|| std::env::var("MESH_MACOS_MUTATION").ok())
            .as_deref()
            == Some(name)
    }

    #[cfg(not(all(test, feature = "macos-wire-tests")))]
    pub(super) fn active(_: &str) -> bool {
        false
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::os::unix::net::UnixStream;

    /// pfctl output captured on the hosted `core / macOS mesh wire` runner
    /// (macOS 15.8.2, build 24H232) from its `PFCTL_RECORD` lines, over two
    /// runs. Every constant here is a capture; the fixtures' survey prints
    /// and parses each shape again on every hosted run.
    pub(in crate::macos) mod recorded {
        pub const ALTQ: &str = "No ALTQ support in kernel\nALTQ related functions disabled\n";
        pub const ENABLE: &str = "No ALTQ support in kernel\nALTQ related functions disabled\npf enabled\nToken : 17095634679207649166\n";
        /// `pfctl -X <token>` releasing the last reference.
        pub const RELEASE: &str =
            "No ALTQ support in kernel\nALTQ related functions disabled\npf disabled\n";
        /// `pfctl -X <token>` releasing one of several references.
        pub const RELEASE_SHARED: &str = "No ALTQ support in kernel\nALTQ related functions disabled\ndisable request successful. 2 more pf enable reference(s) remaining, pf still enabled.\n";
        /// `pfctl -a <anchor> -f -`: the diagnostic stream of every load.
        pub const LOAD: &str = "pfctl: Use of -f option, could result in flushing of rules\npresent in the main ruleset added by the system at startup.\nSee /etc/pf.conf for further details.\n\nNo ALTQ support in kernel\nALTQ related functions disabled\n";
        /// The block anchor read back after loading IPv4 and IPv6 prefixes.
        pub const BLOCK_READ_BACK: &str = "block drop quick inet from any to 198.18.221.0/24\nblock drop quick inet from 198.18.221.0/24 to any\nblock drop quick inet6 from any to fd42:7a3e:221::/64\nblock drop quick inet6 from fd42:7a3e:221::/64 to any\n";
        /// A pass anchor's lo0 rules read back, IPv4 and IPv6.
        pub const PASS_READ_BACK: &str = "pass quick on lo0 inet from any to 198.18.221.9 no state\npass quick on lo0 inet from 198.18.221.9 to any no state\npass quick on lo0 inet6 from any to fd42:7a3e:221::9 no state\npass quick on lo0 inet6 from fd42:7a3e:221::9 to any no state\n";
        /// A pass anchor's lo0 and utun rules for IPv4 and IPv6, read back
        /// on hosted macOS 15 after loading them in `pass_rules` order:
        /// pfctl grouped them by interface and direction.
        pub const PASS_UTUN_READ_BACK: &str = "pass quick on lo0 inet from any to 198.18.221.9 no state\npass quick on lo0 inet from 198.18.221.9 to any no state\npass quick on lo0 inet6 from any to fd42:7a3e:221::9 no state\npass quick on lo0 inet6 from fd42:7a3e:221::9 to any no state\npass out quick on utun99 inet from 198.18.221.9 to 198.18.221.0/24 no state\npass out quick on utun99 inet6 from fd42:7a3e:221::9 to fd42:7a3e:221::/64 no state\npass in quick on utun99 inet from 198.18.221.0/24 to 198.18.221.9 no state\npass in quick on utun99 inet6 from fd42:7a3e:221::/64 to fd42:7a3e:221::9 no state\n";
        pub const INFO_ENABLED: &str = "Status: Enabled for 0 days 00:00:00           Debug: Urgent\n\nState Table                          Total             Rate\n  current entries                        0               \n  searches                               0               \n  inserts                                0               \n  removals                               0               \nCounters\n  match                                  0               \n  bad-offset                             0               \n  fragment                               0               \n  short                                  0               \n  normalize                              0               \n  memory                                 0               \n  bad-timestamp                          0               \n  congestion                             0               \n  ip-option                              0               \n  proto-cksum                            0               \n  state-mismatch                         0               \n  state-insert                           0               \n  state-limit                            0               \n  src-limit                              0               \n  synproxy                               0               \n  dummynet                               0               \n  invalid-port                           0               \n";
        /// `pfctl -s info` after the last reference was released.
        pub const INFO_RELEASED: &str = "Status: Disabled for 0 days 00:00:00          Debug: Urgent\n\nState Table                          Total             Rate\n  current entries                        0               \n  searches                               0               \n  inserts                                0               \n  removals                               0               \nCounters\n  match                                  0               \n  bad-offset                             0               \n  fragment                               0               \n  short                                  0               \n  normalize                              0               \n  memory                                 0               \n  bad-timestamp                          0               \n  congestion                             0               \n  ip-option                              0               \n  proto-cksum                            0               \n  state-mismatch                         0               \n  state-insert                           0               \n  state-limit                            0               \n  src-limit                              0               \n  synproxy                               0               \n  dummynet                               0               \n  invalid-port                           0               \n";
        pub const INFO_DISABLED: &str = "Status: Disabled                              Debug: Urgent\n\nState Table                          Total             Rate\n  current entries                        0               \n  searches                               0            0.0/s\n  inserts                                0            0.0/s\n  removals                               0            0.0/s\nCounters\n  match                                  0            0.0/s\n  bad-offset                             0            0.0/s\n  fragment                               0            0.0/s\n  short                                  0            0.0/s\n  normalize                              0            0.0/s\n  memory                                 0            0.0/s\n  bad-timestamp                          0            0.0/s\n  congestion                             0            0.0/s\n  ip-option                              0            0.0/s\n  proto-cksum                            0            0.0/s\n  state-mismatch                         0            0.0/s\n  state-insert                           0            0.0/s\n  state-limit                            0            0.0/s\n  src-limit                              0            0.0/s\n  synproxy                               0            0.0/s\n  dummynet                               0            0.0/s\n  invalid-port                           0            0.0/s\n";
        /// `pfctl -a com.apple/001.canaveral -s rules` before provisioning:
        /// a zero exit, no standard output, and this diagnostic stream.
        pub const ANCHOR_ABSENT: &str = "No ALTQ support in kernel\nALTQ related functions disabled\npfctl: DIOCGETRULES: Invalid argument\n";
        pub const MAIN: &str =
            "scrub-anchor \"com.apple/*\" all fragment reassemble\nanchor \"com.apple/*\" all\n";
        pub const SIBLINGS: &str = "  com.apple/200.AirDrop\n  com.apple/250.ApplicationFirewall\n";
    }

    /// A model of pf behind pfctl: the main ruleset, anchors, references.
    #[derive(Default)]
    pub(in crate::macos) struct ModelPf {
        pub enabled: bool,
        pub main: Vec<String>,
        pub siblings: Vec<String>,
        pub anchors: BTreeMap<String, Vec<String>>,
        pub tokens: Vec<u64>,
        pub next_token: u64,
        pub log: Vec<String>,
        /// Every run from now on fails like a pfctl that hangs past its bound.
        pub hang: bool,
        pub refuse_withdrawal: bool,
        /// What the provisioning source holds now.
        pub provisioned: Vec<String>,
        /// The sentinel has ended on its own.
        pub sentinel_ended: bool,
    }

    #[derive(Default)]
    pub(in crate::macos) struct Pauses {
        pub before_lock: Option<Box<dyn FnOnce() + Send>>,
        pub before_command: Option<Box<dyn FnOnce() + Send>>,
    }

    pub(in crate::macos) struct Model {
        state: Mutex<ModelPf>,
        locks: Option<tempfile::TempDir>,
        pub pauses: Mutex<Pauses>,
    }

    impl Model {
        /// A Mac as provisioning leaves it for `prefixes`.
        pub fn provisioned(prefixes: &[OverlayPrefix]) -> Arc<Self> {
            let mut pf = ModelPf {
                enabled: true,
                main: recorded::MAIN.lines().map(str::to_owned).collect(),
                siblings: vec!["200.AirDrop".into(), "250.ApplicationFirewall".into()],
                tokens: vec![7],
                next_token: 100,
                ..ModelPf::default()
            };
            pf.anchors
                .insert(BLOCK_ANCHOR.into(), block_rules(prefixes));
            pf.provisioned = block_rules(prefixes);
            Arc::new(Self {
                state: Mutex::new(pf),
                locks: None,
                pauses: Mutex::new(Pauses::default()),
            })
        }

        fn with_repair_lock(prefixes: &[OverlayPrefix]) -> Arc<Self> {
            let mut model = Self::provisioned(prefixes);
            Arc::get_mut(&mut model).unwrap().locks = Some(tempfile::tempdir().unwrap());
            model
        }

        pub fn pf(&self) -> std::sync::MutexGuard<'_, ModelPf> {
            self.state.lock().unwrap()
        }
    }

    /// The order pfctl's optimizer printed a loaded anchor in on hosted
    /// macOS 15 (`recorded::PASS_UTUN_READ_BACK`): rules grouped by the
    /// words before the address family, the groups in the order they first
    /// appear, each group in written order.
    fn optimized(rules: Vec<String>) -> Vec<String> {
        let group = |rule: &str| rule.split(" inet").next().unwrap_or_default().to_owned();
        let mut groups: Vec<String> = Vec::new();
        for rule in &rules {
            if !groups.contains(&group(rule)) {
                groups.push(group(rule));
            }
        }
        let mut rules = rules;
        rules.sort_by_key(|rule| groups.iter().position(|seen| *seen == group(rule)));
        rules
    }

    fn ok(stdout: String, stderr: &str) -> io::Result<Run> {
        Ok(Run {
            success: true,
            stdout,
            stderr: format!("{}{stderr}", recorded::ALTQ),
        })
    }

    /// A sentinel on the model: abandoning it empties its anchor, as the
    /// real one does once the adapter's process has ended.
    pub(in crate::macos) struct ModelSentinel {
        model: Arc<Model>,
        anchor: String,
    }

    impl Sentinel for ModelSentinel {
        fn cleanup_fence(&self) -> io::Result<Option<File>> {
            Ok(None)
        }
        fn release(self: Box<Self>) -> io::Result<()> {
            self.model
                .pf()
                .log
                .push(format!("sentinel release {}", self.anchor));
            Ok(())
        }

        fn abandon(self: Box<Self>) {
            let mut pf = self.model.pf();
            pf.log.push(format!("sentinel abandon {}", self.anchor));
            pf.anchors.remove(&self.anchor);
        }

        fn ended(&mut self) -> bool {
            self.model.pf().sentinel_ended
        }
    }

    // A concurrent test's fork can hold a fleeting copy of a close-on-exec
    // descriptor. Wait only for that close when no modeled writer holds it.
    fn lock_after_child_exit(locks: &system::RuntimeDirectory) -> io::Result<File> {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match lock_block_updates(locks) {
                Err(error)
                    if error.kind() == io::ErrorKind::WouldBlock && Instant::now() < deadline =>
                {
                    thread::yield_now();
                }
                result => return result,
            }
        }
    }

    impl Provisioning for Model {
        fn lock_updates(&self) -> io::Result<File> {
            let pause = self.pauses.lock().unwrap().before_lock.take();
            if let Some(pause) = pause {
                pause();
            }
            match &self.locks {
                Some(locks) => lock_after_child_exit(&system::RuntimeDirectory::create(
                    &locks.path().join("locks"),
                    system::service_user(),
                )?),
                // Most tests exercise filter decisions, without taking a real lock.
                None => File::open("/dev/null"),
            }
        }
        fn rules(&self) -> io::Result<Vec<String>> {
            Ok(self.pf().provisioned.clone())
        }
    }

    impl Pfctl for Model {
        fn run_holding(
            &self,
            arguments: &[&str],
            input: Option<&str>,
            _held: &File,
        ) -> io::Result<Run> {
            if let Some(locks) = &self.locks {
                if matches!(arguments, ["-E"] | ["-a", BLOCK_ANCHOR, "-f", "-"]) {
                    let directory = system::RuntimeDirectory::open(
                        &locks.path().join("locks"),
                        system::service_user(),
                    )
                    .unwrap();
                    assert!(
                        matches!(lock_block_updates(&directory), Err(error) if error.kind() == io::ErrorKind::WouldBlock)
                    );
                }
            }
            self.run(arguments, input)
        }
        fn sentinel(
            self: Arc<Self>,
            anchor: &str,
            _held: &[RawFd],
        ) -> io::Result<Box<dyn Sentinel>> {
            self.pf().log.push(format!("sentinel start {anchor}"));
            Ok(Box::new(ModelSentinel {
                model: self,
                anchor: anchor.into(),
            }))
        }

        fn run(&self, arguments: &[&str], input: Option<&str>) -> io::Result<Run> {
            let pause = self.pauses.lock().unwrap().before_command.take();
            if let Some(pause) = pause {
                pause();
            }
            let mut pf = self.pf();
            pf.log.push(arguments.join(" "));
            if pf.hang {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "ran past its bound",
                ));
            }
            let lines = |rules: &[String]| text(rules);
            match arguments {
                ["-s", "info"] => ok(
                    if pf.enabled {
                        recorded::INFO_ENABLED
                    } else {
                        recorded::INFO_DISABLED
                    }
                    .into(),
                    "",
                ),
                ["-s", "rules"] => ok(lines(&pf.main), ""),
                ["-a", "com.apple", "-s", "Anchors"] => {
                    let mut names: Vec<String> = pf
                        .anchors
                        .keys()
                        .filter_map(|anchor| anchor.strip_prefix("com.apple/"))
                        .map(str::to_owned)
                        .chain(pf.siblings.iter().cloned())
                        .collect();
                    names.sort();
                    ok(
                        names
                            .iter()
                            .map(|name| format!("  com.apple/{name}\n"))
                            .collect(),
                        "",
                    )
                }
                ["-a", anchor, "-s", "rules"] => match pf.anchors.get(*anchor) {
                    Some(rules) => ok(lines(rules), ""),
                    None => Ok(Run {
                        success: true,
                        stdout: String::new(),
                        stderr: recorded::ANCHOR_ABSENT.into(),
                    }),
                },
                ["-a", anchor, "-f", "-"] => {
                    let rules = input
                        .unwrap_or_default()
                        .lines()
                        .map(str::to_owned)
                        .collect();
                    if pf.refuse_withdrawal
                        && *anchor != BLOCK_ANCHOR
                        && !input.unwrap_or_default().contains("pass out")
                    {
                        return Ok(Run::default());
                    }
                    pf.anchors.insert((*anchor).into(), optimized(rules));
                    Ok(Run {
                        success: true,
                        stdout: String::new(),
                        stderr: recorded::LOAD.into(),
                    })
                }
                ["-a", anchor, "-F", "rules"] => {
                    pf.anchors.remove(*anchor);
                    ok(String::new(), "rules cleared\n")
                }
                ["-E"] => {
                    let token = pf.next_token;
                    pf.next_token += 1;
                    pf.tokens.push(token);
                    pf.enabled = true;
                    ok(String::new(), &format!("pf enabled\nToken : {token}\n"))
                }
                ["-X", token] => {
                    let token: u64 = token.parse().unwrap();
                    pf.tokens.retain(|&held| held != token);
                    pf.enabled = !pf.tokens.is_empty();
                    let released = match pf.tokens.len() {
                        0 => "pf disabled\n".to_owned(),
                        left => format!(
                            "disable request successful. {left} more pf enable reference(s) remaining, pf still enabled.\n"
                        ),
                    };
                    ok(String::new(), &released)
                }
                other => panic!("unexpected pfctl call {other:?}"),
            }
        }
    }

    pub(in crate::macos) fn prefix() -> OverlayPrefix {
        OverlayPrefix::new([198, 18, 221, 0].into(), 24).unwrap()
    }

    fn prefix6() -> OverlayPrefix {
        OverlayPrefix::new("fd42:7a3e:221::".parse().unwrap(), 64).unwrap()
    }

    fn local() -> BTreeSet<IpAddr> {
        [IpAddr::from([198, 18, 221, 1])].into()
    }

    fn run(stdout: &str, stderr: &str) -> Run {
        Run {
            success: true,
            stdout: stdout.into(),
            stderr: stderr.into(),
        }
    }

    #[test]
    fn the_rules_are_block_both_ways_and_pass_only_the_owned_addresses() {
        let prefixes = [prefix(), prefix6()];
        assert_eq!(
            block_rules(&prefixes),
            [
                "block drop quick inet from any to 198.18.221.0/24",
                "block drop quick inet from 198.18.221.0/24 to any",
                "block drop quick inet6 from any to fd42:7a3e:221::/64",
                "block drop quick inet6 from fd42:7a3e:221::/64 to any",
            ]
        );
        let local: BTreeSet<IpAddr> = [
            IpAddr::from([198, 18, 221, 1]),
            "fd42:7a3e:221::1".parse().unwrap(),
            // Outside every prefix: never passed.
            IpAddr::from([10, 0, 0, 1]),
        ]
        .into();
        assert_eq!(
            pass_rules(&prefixes, &local, None),
            [
                "pass quick on lo0 inet from any to 198.18.221.1 no state",
                "pass quick on lo0 inet from 198.18.221.1 to any no state",
                "pass quick on lo0 inet6 from any to fd42:7a3e:221::1 no state",
                "pass quick on lo0 inet6 from fd42:7a3e:221::1 to any no state",
            ]
        );
        assert_eq!(
            pass_rules(&[prefix()], &local, Some("utun7")),
            [
                "pass quick on lo0 inet from any to 198.18.221.1 no state",
                "pass quick on lo0 inet from 198.18.221.1 to any no state",
                "pass out quick on utun7 inet from 198.18.221.1 to 198.18.221.0/24 no state",
                "pass in quick on utun7 inet from 198.18.221.0/24 to 198.18.221.1 no state",
            ]
        );
        // A family without a local address has no pass at all.
        assert!(pass_rules(
            &[prefix6()],
            &[IpAddr::from([198, 18, 221, 1])].into(),
            Some("utun7")
        )
        .is_empty());
    }

    #[test]
    fn pfctl_output_is_parsed_strictly() {
        assert_eq!(
            parse_token(&run("", recorded::ENABLE)),
            Ok(17095634679207649166)
        );
        // The token on standard output is the same token.
        assert_eq!(parse_token(&run("Token : 5\n", recorded::ALTQ)), Ok(5));
        for bad in [
            "pf enabled\n",
            "pf enabled\nToken : \n",
            "pf enabled\nToken : +5\n",
            "pf enabled\nToken : 0\n",
            "pf enabled\nToken : 5\nToken : 6\n",
            "pf enabled\nToken : 5\nsomething else\n",
        ] {
            assert!(parse_token(&run("", bad)).is_err(), "{bad:?}");
        }
        assert!(parse_token(&Run::default()).is_err());

        assert_eq!(parse_release(&run("", "pf disabled\n")), Ok(()));
        assert_eq!(parse_release(&run("", recorded::RELEASE)), Ok(()));
        assert_eq!(parse_release(&run("", recorded::RELEASE_SHARED)), Ok(()));
        for bad in [
            "",
            "disable request successful\n",
            "disable request successful.  more pf enable reference(s) remaining, pf still enabled.\n",
            "disable request successful. one more pf enable reference(s) remaining, pf still enabled.\n",
            "disable request successful. 1 more pf enable reference(s) remaining, pf still enabled\n",
            "pf disabled\npf disabled\n",
            "pf disabled\nsomething else\n",
        ] {
            assert!(parse_release(&run("", bad)).is_err(), "{bad:?}");
        }
        assert!(parse_release(&run("", "pfctl: DIOCSTOPREF: Invalid argument\n")).is_err());
        assert!(parse_release(&run("anything\n", "")).is_err());

        assert_eq!(
            parse_enabled(&run(recorded::INFO_ENABLED, recorded::ALTQ)),
            Ok(true)
        );
        assert_eq!(parse_enabled(&run(recorded::INFO_DISABLED, "")), Ok(false));
        assert_eq!(parse_enabled(&run("Status: Enabled\n", "")), Ok(true));
        for bad in [
            "Status: enabled for 0 days 00:00:12\n",
            "Status: Enabled for zero days 00:00:12\n",
            "Status: Enabled for 0 days 00:00\n",
            "Status: Enabled for 0 days 00:00:12  Debug:\n",
            "Status: Enabled\nsomething: else\n",
            "Status: Enabled\n  match   twelve\n",
            "",
        ] {
            assert!(parse_enabled(&run(bad, "")).is_err(), "{bad:?}");
        }
        assert!(parse_enabled(&run(recorded::INFO_ENABLED, "warning\n")).is_err());

        assert_eq!(check_main(&run(recorded::MAIN, recorded::ALTQ)), Ok(()));
        assert_eq!(
            check_main(&run(
                "block drop all\npass in all flags S/SA keep state\nanchor \"com.apple/*\" all\n",
                ""
            )),
            Ok(())
        );
        assert_eq!(check_main(&run("", "")), Err(FilterRefusal::NotReached));
        assert_eq!(
            check_main(&run(
                "scrub-anchor \"com.apple/*\" all fragment reassemble\n",
                ""
            )),
            Err(FilterRefusal::NotReached)
        );
        for earlier in [
            "pass quick all",
            "pass in log quick on en0 all",
            "anchor \"other\" all",
            "match out all",
        ] {
            assert_eq!(
                check_main(&run(&format!("{earlier}\n{}", recorded::MAIN), "")),
                Err(FilterRefusal::EarlierRule(earlier.into()))
            );
        }
        // Rules after the anchor point are never reached by overlay traffic.
        assert_eq!(
            check_main(&run(&format!("{}pass quick all\n", recorded::MAIN), "")),
            Ok(())
        );

        let own = ["000.canaveral.1".to_owned()];
        assert_eq!(check_siblings(&run(recorded::SIBLINGS, ""), &own), Ok(()));
        assert_eq!(
            check_siblings(
                &run(
                    "  com.apple/000.canaveral.1\n  com.apple/001.canaveral\n",
                    ""
                ),
                &own
            ),
            Ok(())
        );
        for (earlier, name) in [
            ("  com.apple/000.aaa\n", "000.aaa"),
            ("  com.apple/000.canaveral\n", "000.canaveral"),
            ("  com.apple/001.canavera\n", "001.canavera"),
            // Only the exact name is exempt: another node's pass anchor, or
            // one that merely starts with the pass name, refuses.
            ("  com.apple/000.canaveral.2\n", "000.canaveral.2"),
            ("  com.apple/000.canaveral.1.x\n", "000.canaveral.1.x"),
            ("  com.apple/000.canaveral.vendor\n", "000.canaveral.vendor"),
        ] {
            // Listed is enough: the check reads nothing in the anchor, so a
            // flushed one, empty in the filter-rule listing, refuses too.
            assert_eq!(
                check_siblings(&run(earlier, ""), &own),
                Err(FilterRefusal::EarlierAnchor(name.into()))
            );
        }
        for bad in [
            "com.apple/200.AirDrop\n",
            "  other/1\n",
            "  com.apple/a/b\n",
            "  com.apple/\n",
        ] {
            assert!(check_siblings(&run(bad, ""), &own).is_err(), "{bad:?}");
        }

        assert_eq!(
            anchor_rules(&run("pass all\n", "")),
            Ok(Anchor::Rules(vec!["pass all".into()]))
        );
        // An existing anchor with no filter rules prints nothing at all.
        assert_eq!(
            anchor_rules(&run("", recorded::ALTQ)),
            Ok(Anchor::Rules(Vec::new()))
        );
    }

    /// The hosted captures of a load, a release and pf's rendering of the
    /// rules parse as the adapter needs them.
    #[test]
    fn loads_releases_and_rule_renderings_match_the_hosted_captures() {
        assert_eq!(parse_load(&run("", recorded::LOAD)), Ok(()));
        assert_eq!(parse_load(&run("", recorded::ALTQ)), Ok(()));
        let refused = |run: &Run| {
            assert!(
                matches!(parse_load(run), Err(FilterRefusal::Unavailable(_))),
                "{run:?}"
            )
        };
        // The notice only whole, in order, beside a successful load.
        refused(&Run {
            success: false,
            ..run("", recorded::LOAD)
        });
        refused(&run("anything\n", recorded::LOAD));
        refused(&run("", &format!("{}\n", LOAD_NOTICE[0])));
        refused(&run(
            "",
            &format!("{}\n{}\n", LOAD_NOTICE[1], LOAD_NOTICE[0]),
        ));
        refused(&run(
            "",
            &format!("{}pfctl: Syntax error in config file\n", recorded::LOAD),
        ));
        refused(&run("", "pfctl: Syntax error in config file\n"));

        assert_eq!(parse_release(&run("", recorded::RELEASE)), Ok(()));
        assert_eq!(
            parse_enabled(&run(recorded::INFO_RELEASED, recorded::ALTQ)),
            Ok(false)
        );

        // pf renders the rules exactly as the adapter writes them.
        let prefixes = [prefix(), prefix6()];
        assert_eq!(
            anchor_rules(&run(recorded::BLOCK_READ_BACK, recorded::ALTQ)),
            Ok(Anchor::Rules(block_rules(&prefixes)))
        );
        let local: BTreeSet<IpAddr> = [
            IpAddr::from([198, 18, 221, 9]),
            "fd42:7a3e:221::9".parse().unwrap(),
        ]
        .into();
        assert_eq!(
            anchor_rules(&run(recorded::PASS_READ_BACK, recorded::ALTQ)),
            Ok(Anchor::Rules(pass_rules(&prefixes, &local, None)))
        );
        // With utun passes for both families pf prints the same rules in
        // another order; the read-back comparison accepts exactly those.
        let expected = pass_rules(&prefixes, &local, Some("utun99"));
        let found = anchor_rules(&run(recorded::PASS_UTUN_READ_BACK, recorded::ALTQ))
            .unwrap()
            .rules();
        assert_ne!(found, expected);
        assert_eq!(found, optimized(expected.clone()));
        assert!(same_rules(&found, &expected));
        let mut extra = found.clone();
        extra.push("pass quick inet from any to 198.18.221.0/24 no state".into());
        let mut repeated = found[1..].to_vec();
        repeated.push(found[2].clone());
        let mut widened = found.clone();
        widened[4] = widened[4].replace(" on utun99", "");
        for drifted in [extra, found[1..].to_vec(), repeated, widened, Vec::new()] {
            assert!(!same_rules(&drifted, &expected), "{drifted:?}");
        }
    }

    /// A grant for both families verifies although pf printed its pass
    /// anchor in another order than it was loaded in.
    #[test]
    fn a_dual_stack_grant_verifies_the_pass_anchor_pf_reordered() {
        let prefixes = vec![prefix(), prefix6()];
        let model = Model::provisioned(&prefixes);
        let pf = PacketFilter::new(
            Arc::clone(&model) as Arc<dyn Pfctl>,
            Arc::clone(&model) as Arc<dyn Provisioning>,
            prefixes.clone(),
            uuid::Uuid::from_u128(1),
        );
        let local: BTreeSet<IpAddr> = [
            IpAddr::from([198, 18, 221, 1]),
            "fd42:7a3e:221::1".parse().unwrap(),
        ]
        .into();
        pf.start(true).unwrap();
        pf.prepare(&local).unwrap();
        pf.grant("utun7", None).unwrap();
        let loaded = pass_rules(&prefixes, &local, Some("utun7"));
        assert_ne!(model.pf().anchors[PASS], loaded);
        pf.verify().unwrap();
        assert!(pf.status().utun_pass);
        // A widened pass is still drift, wherever pf printed it.
        let widened = model.pf().anchors[PASS]
            .iter()
            .map(|rule| rule.replace(" on utun7", ""))
            .collect();
        model.pf().anchors.insert(PASS.into(), widened);
        assert!(matches!(pf.verify(), Err(FilterRefusal::PassDrift(_))));
        // Withdrawing reloads the lo0 passes, which verify again.
        pf.withdraw().unwrap();
        assert!(!pf.status().utun_pass);
        pf.verify().unwrap();
    }

    /// The hosted capture of an absent anchor reads as absent, and only
    /// that exact shape does.
    #[test]
    fn an_absent_anchor_is_recognised_only_in_the_hosted_shape() {
        let absent = run("", recorded::ANCHOR_ABSENT);
        assert_eq!(anchor_rules(&absent), Ok(Anchor::Absent));
        assert_eq!(anchor_rules(&absent).unwrap().rules(), Vec::<String>::new());
        let refused = |run: &Run| {
            assert!(
                matches!(anchor_rules(run), Err(FilterRefusal::Unavailable(_))),
                "{run:?}"
            )
        };
        // The same diagnostic with a failing exit, beside output, beside
        // another notice or twice is not the shape pfctl prints.
        refused(&Run {
            success: false,
            ..absent.clone()
        });
        refused(&run("pass all\n", recorded::ANCHOR_ABSENT));
        refused(&run(
            "",
            &format!("{}pfctl: something else\n", recorded::ANCHOR_ABSENT),
        ));
        refused(&run(
            "",
            &format!("{}{NO_ANCHOR}\n", recorded::ANCHOR_ABSENT),
        ));
        // Any other diagnostic line stays unrecognised.
        for other in [
            "pfctl: DIOCGETRULES: Device busy\n",
            "pfctl: /dev/pf: Permission denied\n",
            "pfctl: DIOCGETRULES: Invalid argument (anchor)\n",
        ] {
            refused(&run("", &format!("{}{other}", recorded::ALTQ)));
        }
    }

    /// Absence is legitimate only where nothing is expected: the block
    /// anchor must be present and exact, and the pass anchor may be absent
    /// only while nothing is loaded in it.
    #[test]
    fn an_absent_anchor_refuses_wherever_rules_are_expected() {
        // The block anchor absent, as the hosted runner prints it.
        let model = Model::provisioned(&[prefix()]);
        model.pf().anchors.remove(BLOCK_ANCHOR);
        assert_eq!(
            filter(&model).start(true),
            Err(FilterRefusal::NotProvisioned)
        );
        // Present but empty is no better.
        let model = Model::provisioned(&[prefix()]);
        model.pf().anchors.insert(BLOCK_ANCHOR.into(), Vec::new());
        assert_eq!(
            filter(&model).start(true),
            Err(FilterRefusal::NotProvisioned)
        );

        // The pass anchor absent with nothing loaded: fine, at start and
        // after a clear.
        let model = Model::provisioned(&[prefix()]);
        let pf = filter(&model);
        assert_eq!(pf.start(true), Ok(()));
        assert!(!model.pf().anchors.contains_key(PASS));
        pf.prepare(&local()).unwrap();
        pf.clear().unwrap();
        assert!(!model.pf().anchors.contains_key(PASS));
        assert_eq!(pf.verify(), Ok(()));

        // Absent while rules are loaded in it: drift.
        pf.prepare(&local()).unwrap();
        model.pf().anchors.remove(PASS);
        assert_eq!(pf.verify(), Err(FilterRefusal::PassDrift(Vec::new())));
    }

    fn filter(model: &Arc<Model>) -> PacketFilter {
        PacketFilter::new(
            Arc::clone(model) as Arc<dyn Pfctl>,
            Arc::clone(model) as Arc<dyn Provisioning>,
            vec![prefix()],
            uuid::Uuid::from_u128(1),
        )
    }

    const PASS: &str = "com.apple/000.canaveral.00000000000000000000000000000001";

    #[test]
    fn the_pass_anchor_holds_utun_rules_only_between_grant_and_close() {
        let model = Model::provisioned(&[prefix()]);
        // A run that died left a stale utun pass behind.
        model
            .pf()
            .anchors
            .insert(PASS.into(), vec!["pass all".into()]);
        let filter = filter(&model);
        assert_eq!(filter.status().pass_anchor, PASS);
        filter.start(true).unwrap();
        assert!(!model.pf().anchors.contains_key(PASS));

        filter.prepare(&local()).unwrap();
        let reference = model.pf().tokens.last().copied().unwrap();
        assert_eq!(
            model.pf().anchors[PASS],
            pass_rules(&[prefix()], &local(), None)
        );
        assert!(filter.status().reference);
        // A second configure keeps the one reference.
        filter.prepare(&local()).unwrap();
        assert_eq!(model.pf().tokens.len(), 2);

        model.pf().log.clear();
        filter.grant("utun7", None).unwrap();
        let epoch = filter.epoch();
        assert_eq!(
            model.pf().anchors[PASS],
            pass_rules(&[prefix()], &local(), Some("utun7"))
        );
        // Loaded first, then read back in full before the gate may open.
        assert_eq!(
            model.pf().log,
            [
                format!("-a {PASS} -f -"),
                "-s info".into(),
                "-s rules".into(),
                "-a com.apple -s Anchors".into(),
                format!("-a {BLOCK_ANCHOR} -s rules"),
                format!("-a {PASS} -s rules"),
            ]
        );
        assert!(filter.status().utun_pass);
        // A renewal keeps the epoch.
        filter.grant("utun7", None).unwrap();
        assert_eq!(filter.epoch(), epoch);
        assert_eq!(filter.verify(), Ok(()));

        // Close: back to the lo0 passes, and the epoch moves.
        filter.withdraw().unwrap();
        assert_eq!(
            model.pf().anchors[PASS],
            pass_rules(&[prefix()], &local(), None)
        );
        assert!(filter.epoch() > epoch);
        assert!(!filter.status().utun_pass);
        // Nothing to withdraw: no pfctl run.
        model.pf().log.clear();
        filter.withdraw().unwrap();
        filter.withdraw_if(|| true).unwrap();
        assert!(model.pf().log.is_empty());
        // Only while closed.
        filter.grant("utun7", None).unwrap();
        filter.withdraw_if(|| false).unwrap();
        assert!(filter.status().utun_pass);
        filter.withdraw_if(|| true).unwrap();
        assert!(!filter.status().utun_pass);

        // Uninstall empties the anchor; the reference goes last and only ours.
        filter.grant("utun7", None).unwrap();
        filter.clear().unwrap();
        assert!(!model.pf().anchors.contains_key(PASS));
        filter.release().unwrap();
        assert!(!model.pf().tokens.contains(&reference));
        assert_eq!(model.pf().tokens, [7]);
        assert!(model.pf().enabled, "provisioning's reference keeps pf on");
        assert!(!filter.status().reference);
        filter.release().unwrap();
    }

    /// pf keeps a flushed anchor and lists it. A listed earlier anchor
    /// refuses whether it holds a rule or reads back empty, as one does once
    /// its rules are flushed: an empty filter-rule listing shows neither the
    /// state an earlier pass left nor a translation rule's pass. The check
    /// never reads the foreign anchor, and a grant is refused while it is
    /// listed. Only once pf no longer lists it does a grant verify.
    #[test]
    fn a_listed_earlier_anchor_refuses_even_when_emptied() {
        let model = Model::provisioned(&[prefix()]);
        let filter = filter(&model);
        filter.start(true).unwrap();
        filter.prepare(&local()).unwrap();
        filter.verify().unwrap();
        let early = "com.apple/000.early";
        let refused = Err(FilterRefusal::EarlierAnchor("000.early".into()));
        for rules in [
            vec!["pass quick all".to_owned()],
            vec!["block drop quick inet from any to 192.0.2.99".to_owned()],
            // Flushed: pf still lists it.
            Vec::new(),
        ] {
            model.pf().anchors.insert(early.into(), rules);
            model.pf().log.clear();
            assert_eq!(filter.verify(), refused);
            assert!(
                !model.pf().log.iter().any(|run| run.contains("000.early")),
                "the foreign anchor's rules are never read: {:?}",
                model.pf().log
            );
            assert_eq!(filter.grant("utun7", None), refused);
        }
        model.pf().anchors.remove(early);
        filter.grant("utun7", None).unwrap();
        filter.verify().unwrap();
    }

    /// The pass name is a prefix, not proof of ownership. A foreign anchor
    /// named like a pass anchor sorts before the block anchor, and
    /// verification reads back only this node's exact pass anchor, so such a
    /// sibling could hold any rule while verify and grant passed. Only the
    /// adapter's own anchor name is exempt; every other earlier sibling
    /// refuses, another node's pass anchor included.
    #[test]
    fn a_sibling_named_like_a_pass_anchor_refuses() {
        let model = Model::provisioned(&[prefix()]);
        let filter = filter(&model);
        filter.start(true).unwrap();
        filter.prepare(&local()).unwrap();
        filter.verify().unwrap();
        for name in [
            "000.canaveral.vendor",
            "000.canaveral.",
            "000.canaveral.00000000000000000000000000000001x",
            "000.canaveral.00000000000000000000000000000002",
        ] {
            let sibling = format!("{APPLE}/{name}");
            let refused = Err(FilterRefusal::EarlierAnchor(name.into()));
            for rules in [vec!["pass quick all".to_owned()], Vec::new()] {
                model.pf().anchors.insert(sibling.clone(), rules);
                assert_eq!(filter.verify(), refused, "{name}");
                let epoch = filter.epoch();
                assert_eq!(filter.grant("utun7", None), refused, "{name}");
                assert!(
                    filter.epoch() > epoch,
                    "{name}: a refused grant moves the epoch"
                );
                // The caller withdraws what a refused grant loaded.
                filter.withdraw().unwrap();
            }
            model.pf().anchors.remove(&sibling);
            filter.grant("utun7", None).unwrap();
            filter.verify().unwrap();
            filter.withdraw().unwrap();
        }
    }

    #[test]
    fn every_drift_refuses_and_moves_the_epoch() {
        type Drift = fn(&mut ModelPf);
        type Expected = fn(&FilterRefusal) -> bool;
        let cases: [(Drift, Expected); 8] = [
            (|pf| pf.enabled = false, |r| *r == FilterRefusal::Disabled),
            (|pf| pf.main.clear(), |r| *r == FilterRefusal::NotReached),
            (
                |pf| pf.main.insert(0, "pass quick all".into()),
                |r| matches!(r, FilterRefusal::EarlierRule(_)),
            ),
            (
                |pf| pf.siblings.push("000.early".into()),
                |r| matches!(r, FilterRefusal::EarlierAnchor(_)),
            ),
            (
                |pf| {
                    pf.anchors.remove(BLOCK_ANCHOR);
                },
                |r| *r == FilterRefusal::NotProvisioned,
            ),
            (
                |pf| {
                    pf.anchors.get_mut(BLOCK_ANCHOR).unwrap().pop();
                },
                |r| matches!(r, FilterRefusal::BlockDrift(_)),
            ),
            (
                |pf| pf.anchors.get_mut(PASS).unwrap().push("pass all".into()),
                |r| matches!(r, FilterRefusal::PassDrift(_)),
            ),
            (
                |pf| pf.hang = true,
                |r| matches!(r, FilterRefusal::Unavailable(_)),
            ),
        ];
        for (drift, expected) in cases {
            let model = Model::provisioned(&[prefix()]);
            let filter = filter(&model);
            filter.start(true).unwrap();
            filter.prepare(&local()).unwrap();
            filter.grant("utun7", None).unwrap();
            let epoch = filter.epoch();
            drift(&mut model.pf());
            let refusal = filter.verify().unwrap_err();
            assert!(expected(&refusal), "{refusal:?}");
            assert!(filter.epoch() > epoch);
            assert_eq!(filter.status().last, Some(Err(refusal.clone())));
            if refusal == FilterRefusal::Disabled {
                // Every reference is gone: ours is forgotten, not released.
                assert!(!filter.status().reference);
            }
            model.pf().hang = false;
            let regrant = filter.grant("utun7", None);
            match refusal {
                // The pass anchor is the adapter's own: a grant reloads it.
                // A pfctl that hung once may answer the next time.
                FilterRefusal::PassDrift(_) | FilterRefusal::Unavailable(_) => {
                    assert!(regrant.is_ok(), "{refusal:?}");
                }
                // Anything provisioning or someone else owns keeps refusing,
                // and the refused grant leaves no utun pass behind.
                _ => {
                    assert!(regrant.is_err(), "{refusal:?}");
                    filter.withdraw().unwrap();
                    assert!(!filter.status().utun_pass);
                    assert_eq!(
                        model.pf().anchors[PASS],
                        pass_rules(&[prefix()], &local(), None),
                        "{refusal:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn start_flushes_only_with_ownership_evidence() {
        let model = Model::provisioned(&[prefix()]);
        let filter = filter(&model);
        // Nothing there: no evidence needed, and nothing is flushed.
        filter.start(false).unwrap();
        assert!(!model.pf().log.iter().any(|run| run.contains("-F")));
        let live = pass_rules(&[prefix()], &local(), Some("utun7"));
        model.pf().anchors.insert(PASS.into(), live.clone());
        assert_eq!(
            filter.start(false),
            Err(FilterRefusal::Unowned(live.clone()))
        );
        assert_eq!(model.pf().anchors[PASS], live);
        assert_eq!(
            filter.status().last,
            Some(Err(FilterRefusal::Unowned(live)))
        );
        filter.start(true).unwrap();
        assert!(!model.pf().anchors.contains_key(PASS));
    }

    #[test]
    fn restore_repairs_every_drift_it_can_in_one_pass() {
        let model = Model::provisioned(&[prefix()]);
        let filter = filter(&model);
        filter.start(true).unwrap();
        filter.prepare(&local()).unwrap();
        filter.grant("utun7", None).unwrap();
        // `pfctl -d` and a flush of the block anchor, together.
        {
            let mut pf = model.pf();
            pf.enabled = false;
            pf.tokens.clear();
            pf.anchors.remove(BLOCK_ANCHOR);
        }
        let epoch = filter.epoch();
        assert_eq!(filter.verify(), Err(FilterRefusal::Disabled));
        filter.restore().unwrap();
        assert!(filter.epoch() > epoch, "a repair never revives a grant");
        let pf = model.pf();
        assert!(pf.enabled);
        assert_eq!(pf.anchors[BLOCK_ANCHOR], block_rules(&[prefix()]));
        drop(pf);
        let status = filter.status();
        assert!(status.reference && status.degraded.is_none());
        assert_eq!((status.restored, status.last), (1, Some(Ok(()))));

        // What only someone else can fix stays degraded, repaired parts kept.
        model.pf().main.clear();
        model.pf().anchors.remove(BLOCK_ANCHOR);
        assert_eq!(filter.restore(), Err(FilterRefusal::NotReached));
        assert_eq!(filter.status().degraded, Some(FilterRefusal::NotReached));
    }

    /// A stand-in pfctl for the sentinel: it logs each run, keeps one
    /// anchor's rules in a file, and fails its first `failures` flushes.
    fn fake_pfctl(directory: &std::path::Path, failures: usize) -> String {
        fake_pfctl_hanging(directory, 0, failures)
    }

    /// As [`fake_pfctl`], with the first `hangs` flushes never returning:
    /// each records its pid in `hung` and becomes a long `sleep`. Every
    /// read records in `fds` which descriptors from 3 to 9 it was given.
    fn fake_pfctl_hanging(directory: &std::path::Path, hangs: usize, failures: usize) -> String {
        use std::os::unix::fs::PermissionsExt;
        let path = directory.join("pfctl");
        let (log, state, count) = (
            directory.join("log"),
            directory.join("rules"),
            directory.join("count"),
        );
        let (hung, fds) = (directory.join("hung"), directory.join("fds"));
        let bad_readback = directory.join("bad-readback");
        std::fs::write(&state, "pass all\n").unwrap();
        std::fs::write(
            &path,
            format!(
                "#!/bin/sh\necho \"$*\" >> '{log}'\ncase \"$3\" in\n\
                 -F) echo x >> '{count}'; n=$(wc -l < '{count}')\n\
                 [ $n -le {hangs} ] && {{ echo $$ >> '{hung}'; exec /bin/sleep 60; }}\n\
                 [ $n -le {limit} ] && exit 1; : > '{state}' ;;\n\
                 -s) for fd in 3 4 5 6 7 8 9; do {{ : >&$fd; }} 2>/dev/null && echo $fd; done >> '{fds}'\n\
                 if [ -f '{bad_readback}' ]; then rm '{bad_readback}'; echo unknown >&2; fi\n\
                 cat '{state}' ;;\nesac\n",
                limit = hangs + failures,
                hung = hung.display(),
                fds = fds.display(),
                bad_readback = bad_readback.display(),
                log = log.display(),
                state = state.display(),
                count = count.display(),
            ),
        )
        .unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
        path.to_str().unwrap().to_owned()
    }

    /// A descriptor the sentinel holds, and a way to see that it let go:
    /// the read end reaches end of file only once every write end is closed.
    fn held_pipe() -> (UnixStream, UnixStream) {
        UnixStream::pair().unwrap()
    }

    fn let_go(read: &mut UnixStream) -> bool {
        let mut byte = [0; 1];
        matches!(read.read(&mut byte), Ok(0))
    }

    #[test]
    fn an_abandoned_sentinel_empties_the_anchor_before_it_lets_go() {
        use std::os::fd::AsRawFd;
        let directory = tempfile::tempdir().unwrap();
        // pf refuses the first two flushes.
        let pfctl = fake_pfctl(directory.path(), 2);
        let lock_path = directory.path().join("anchor.lock");
        let lock = std::fs::File::create(&lock_path).unwrap();
        lock.try_lock().unwrap();
        let (mut read, write) = held_pipe();
        let sentinel = Box::new(
            SystemSentinel::start(
                &pfctl,
                PASS,
                &[write.as_raw_fd(), lock.as_raw_fd()],
                PFCTL_LIMIT,
            )
            .unwrap(),
        );
        drop((write, lock));
        let locked = || std::fs::File::open(&lock_path).unwrap().try_lock().is_err();
        // The adapter's process is gone: its end of the sentinel's input
        // closes without a release.
        read.set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let started = Instant::now();
        sentinel.abandon();
        thread::sleep(Duration::from_millis(300));
        // Still flushing: the utun and the anchor lock are held.
        assert!(locked());
        assert_eq!(
            std::fs::read_to_string(directory.path().join("rules")).unwrap(),
            "pass all\n"
        );
        assert!(let_go(&mut read), "the sentinel kept the utun");
        assert!(started.elapsed() >= Duration::from_secs(2));
        assert_eq!(
            std::fs::read_to_string(directory.path().join("rules")).unwrap(),
            ""
        );
        assert!(!locked(), "the sentinel kept the anchor lock");
        let log = std::fs::read_to_string(directory.path().join("log")).unwrap();
        assert_eq!(
            log.lines().last(),
            Some(format!("-a {PASS} -s rules").as_str()),
            "{log}"
        );
        assert_eq!(
            log.lines()
                .filter(|run| *run == format!("-a {PASS} -F rules"))
                .count(),
            3,
            "{log}"
        );
    }

    #[test]
    fn a_pass_writer_postpones_sentinel_cleanup_until_it_exits() {
        let directory = tempfile::tempdir().unwrap();
        let pfctl = fake_pfctl(directory.path(), 0);
        let lock_path = directory.path().join("anchor.lock");
        let lock = File::create(&lock_path).unwrap();
        lock.try_lock().unwrap();
        let (mut read, write) = held_pipe();
        let sentinel = Box::new(
            SystemSentinel::start(
                &pfctl,
                PASS,
                &[write.as_raw_fd(), lock.as_raw_fd()],
                PFCTL_LIMIT,
            )
            .unwrap(),
        );
        let cleanup = sentinel.cleanup_fence().unwrap().unwrap();
        // A stand-in writer waits for the caller to close its copy and
        // then sends the release word through the inherited descriptor.
        // If the descriptor is missing, EOF would cause a flush instead.
        let mut child = system::spawn_retaining(
            c"/bin/sh",
            &[
                c"-c".into(),
                c"IFS= read -r word; printf '%s\\n' \"$word\" >&3".into(),
            ],
            &[],
            true,
            &[cleanup.as_raw_fd()],
            false,
        )
        .unwrap();
        drop((cleanup, write, lock));
        sentinel.abandon();
        assert!(File::open(&lock_path).unwrap().try_lock().is_err());
        child.stdin.take().unwrap().write_all(b"release\n").unwrap();
        read.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        assert!(let_go(&mut read));
        assert_eq!(
            std::fs::read_to_string(directory.path().join("rules")).unwrap(),
            "pass all\n"
        );
    }

    #[test]
    fn a_block_writer_retains_the_installer_lock_until_it_exits() {
        let directory = tempfile::tempdir().unwrap();
        let directory = system::RuntimeDirectory::create(
            &directory.path().join("locks"),
            system::service_user(),
        )
        .unwrap();
        let lock = lock_block_updates(&directory).unwrap();
        let child =
            system::spawn_retaining(c"/bin/cat", &[], &[], true, &[lock.as_raw_fd()], false)
                .unwrap();
        drop(lock);
        assert!(
            matches!(lock_block_updates(&directory), Err(error) if error.kind() == io::ErrorKind::WouldBlock)
        );
        drop(child);
        lock_after_child_exit(&directory).unwrap();
    }

    #[test]
    fn sentinel_retries_an_unrecognised_empty_readback() {
        let directory = tempfile::tempdir().unwrap();
        let pfctl = fake_pfctl(directory.path(), 0);
        std::fs::write(directory.path().join("bad-readback"), "").unwrap();
        let (mut read, write) = held_pipe();
        let sentinel = Box::new(
            SystemSentinel::start(&pfctl, PASS, &[write.as_raw_fd()], PFCTL_LIMIT).unwrap(),
        );
        drop(write);
        sentinel.abandon();
        read.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        assert!(let_go(&mut read));
        let log = std::fs::read_to_string(directory.path().join("log")).unwrap();
        assert_eq!(
            log.lines()
                .filter(|line| line.ends_with("-s rules"))
                .count(),
            2
        );
    }

    #[test]
    fn a_released_sentinel_ends_without_touching_pf() {
        use std::os::fd::AsRawFd;
        let directory = tempfile::tempdir().unwrap();
        let pfctl = fake_pfctl(directory.path(), 0);
        let (mut read, write) = held_pipe();
        let sentinel = Box::new(
            SystemSentinel::start(&pfctl, PASS, &[write.as_raw_fd()], PFCTL_LIMIT).unwrap(),
        );
        drop(write);
        read.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
        sentinel.release().unwrap();
        assert!(let_go(&mut read));
        assert!(!directory.path().join("log").exists());
        assert_eq!(
            std::fs::read_to_string(directory.path().join("rules")).unwrap(),
            "pass all\n"
        );
    }

    /// Finding: the sentinel's pfctl runs were unbounded, so one that never
    /// returned held the utun and the anchor lock forever. Each run is now
    /// killed at its bound and retried, and none is given the held
    /// descriptors.
    #[test]
    fn a_sentinel_kills_a_pfctl_run_past_its_bound_and_retries() {
        use std::os::fd::AsRawFd;
        let directory = tempfile::tempdir().unwrap();
        // The first flush never returns.
        let pfctl = fake_pfctl_hanging(directory.path(), 1, 0);
        let lock_path = directory.path().join("anchor.lock");
        let lock = std::fs::File::create(&lock_path).unwrap();
        lock.try_lock().unwrap();
        let (mut read, write) = held_pipe();
        let sentinel = Box::new(
            SystemSentinel::start(
                &pfctl,
                PASS,
                &[write.as_raw_fd(), lock.as_raw_fd()],
                Duration::from_secs(1),
            )
            .unwrap(),
        );
        drop((write, lock));
        read.set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let started = Instant::now();
        sentinel.abandon();
        assert!(let_go(&mut read), "a hung pfctl run kept the utun held");
        assert!(started.elapsed() >= Duration::from_secs(1));
        assert_eq!(
            std::fs::read_to_string(directory.path().join("rules")).unwrap(),
            ""
        );
        assert!(
            std::fs::File::open(&lock_path).unwrap().try_lock().is_ok(),
            "the sentinel kept the anchor lock"
        );
        // The hung run was killed, not left behind.
        let hung = std::fs::read_to_string(directory.path().join("hung"))
            .unwrap()
            .trim()
            .to_owned();
        let alive = std::process::Command::new("/bin/kill")
            .args(["-0", &hung])
            .stderr(std::process::Stdio::null())
            .status()
            .unwrap();
        assert!(!alive.success(), "the hung pfctl run lives on");
        // No run was given the utun or the anchor lock.
        assert_eq!(
            std::fs::read_to_string(directory.path().join("fds")).unwrap(),
            ""
        );
        let log = std::fs::read_to_string(directory.path().join("log")).unwrap();
        assert_eq!(
            log.lines()
                .filter(|run| *run == format!("-a {PASS} -F rules"))
                .count(),
            2,
            "{log}"
        );
    }

    /// Finding: nothing noticed a sentinel that died first.
    #[test]
    fn a_sentinel_that_was_killed_reads_as_ended() {
        let directory = tempfile::tempdir().unwrap();
        let pfctl = fake_pfctl(directory.path(), 0);
        let mut sentinel = SystemSentinel::start(&pfctl, PASS, &[], PFCTL_LIMIT).unwrap();
        assert!(!sentinel.ended());
        let pid = sentinel.0.as_ref().unwrap().id();
        let killed = std::process::Command::new("/bin/kill")
            .args(["-9", &pid.to_string()])
            .status()
            .unwrap();
        assert!(killed.success());
        let deadline = Instant::now() + Duration::from_secs(5);
        while !sentinel.ended() {
            assert!(
                Instant::now() < deadline,
                "the killed sentinel never read as ended"
            );
            thread::sleep(Duration::from_millis(5));
        }
        assert!(sentinel.ended(), "ended stays ended");
        // It never ran a flush: it was killed before any verdict.
        assert!(!directory.path().join("log").exists());
    }

    #[test]
    fn start_refuses_a_mac_without_the_provisioned_state() {
        for unprovision in [
            (|pf: &mut ModelPf| {
                pf.anchors.remove(BLOCK_ANCHOR);
            }) as fn(&mut ModelPf),
            |pf| {
                pf.enabled = false;
                pf.tokens.clear();
            },
            |pf| pf.main.clear(),
        ] {
            let model = Model::provisioned(&[prefix()]);
            unprovision(&mut model.pf());
            assert!(filter(&model).start(true).is_err());
        }
        // Provisioned for another prefix set: the adapter's configuration
        // is not what provisioning holds, and it rewrites nothing.
        let model = Model::provisioned(&[prefix(), prefix6()]);
        assert!(matches!(
            filter(&model).start(true),
            Err(FilterRefusal::Superseded(_))
        ));
        assert_eq!(
            model.pf().anchors[BLOCK_ANCHOR],
            block_rules(&[prefix(), prefix6()])
        );
        // Provisioned for this adapter, but the anchor holds other rules.
        let model = Model::provisioned(&[prefix()]);
        model
            .pf()
            .anchors
            .insert(BLOCK_ANCHOR.into(), block_rules(&[prefix(), prefix6()]));
        assert!(matches!(
            filter(&model).start(true),
            Err(FilterRefusal::BlockDrift(_))
        ));
    }

    /// Finding: repair rewrote the host-wide block anchor from the
    /// adapter's own startup prefixes, so a legitimate reprovisioning lost
    /// its deny rules to an adapter it had superseded.
    #[test]
    fn a_superseded_adapter_rewrites_nothing_and_reports_it() {
        let reprovisioned = block_rules(&[prefix(), prefix6()]);
        // Reprovisioned while the adapter runs: the file and the anchor
        // both hold the new rules. The old adapter refuses and repairs
        // nothing, so the new deny rules stay.
        let model = Model::provisioned(&[prefix()]);
        let old = filter(&model);
        old.start(true).unwrap();
        old.prepare(&local()).unwrap();
        old.grant("utun7", None).unwrap();
        let epoch = old.epoch();
        {
            let mut pf = model.pf();
            pf.provisioned = reprovisioned.clone();
            pf.anchors
                .insert(BLOCK_ANCHOR.into(), reprovisioned.clone());
            pf.log.clear();
        }
        assert!(matches!(old.verify(), Err(FilterRefusal::Superseded(_))));
        assert!(old.epoch() > epoch, "the refusal closes admission");
        assert!(matches!(old.restore(), Err(FilterRefusal::Superseded(_))));
        let pf = model.pf();
        assert_eq!(pf.anchors[BLOCK_ANCHOR], reprovisioned);
        assert!(
            !pf.log
                .iter()
                .any(|run| run.contains(" -f ") || run.contains("-F") || run == "-E"),
            "{:?}",
            pf.log
        );
        drop(pf);
        assert!(matches!(
            old.status().degraded,
            Some(FilterRefusal::Superseded(_))
        ));

        // A drifted block anchor whose provisioning has moved on is not
        // loaded from the old configuration either, and neither is pf
        // enabled again.
        let model = Model::provisioned(&[prefix()]);
        let old = filter(&model);
        old.start(true).unwrap();
        {
            let mut pf = model.pf();
            pf.provisioned = reprovisioned.clone();
            pf.anchors.remove(BLOCK_ANCHOR);
            pf.enabled = false;
            pf.tokens.clear();
        }
        assert!(old.restore().is_err());
        assert!(!model.pf().anchors.contains_key(BLOCK_ANCHOR));
        assert!(!model.pf().enabled);

        // A missing or untrusted provisioning file is no authority either.
        let model = Model::provisioned(&[prefix()]);
        let old = filter(&model);
        old.start(true).unwrap();
        model.pf().provisioned.clear();
        model.pf().anchors.remove(BLOCK_ANCHOR);
        assert!(matches!(old.restore(), Err(FilterRefusal::Superseded(_))));
        assert!(!model.pf().anchors.contains_key(BLOCK_ANCHOR));
    }

    #[test]
    fn installer_completing_before_the_repair_lock_keeps_its_anchor() {
        let model = Model::with_repair_lock(&[prefix()]);
        let old = filter(&model);
        old.start(true).unwrap();
        model.pf().anchors.remove(BLOCK_ANCHOR);
        let reprovisioned = block_rules(&[prefix(), prefix6()]);
        let installer = Arc::clone(&model);
        let rules = reprovisioned.clone();
        model.pauses.lock().unwrap().before_lock = Some(Box::new(move || {
            // Complete the install under the common lock after the old
            // adapter's initial drift check and before its attempted load.
            let lock = installer.lock_updates().unwrap();
            installer.pf().provisioned = rules.clone();
            installer
                .run_holding(&["-a", BLOCK_ANCHOR, "-f", "-"], Some(&text(&rules)), &lock)
                .unwrap();
            let read_back = installer
                .run(&["-a", BLOCK_ANCHOR, "-s", "rules"], None)
                .unwrap();
            assert_eq!(anchor_rules(&read_back), Ok(Anchor::Rules(rules)));
        }));
        model.pf().log.clear();
        assert!(matches!(old.restore(), Err(FilterRefusal::Superseded(_))));
        let pf = model.pf();
        assert_eq!(pf.anchors[BLOCK_ANCHOR], reprovisioned);
        assert_eq!(pf.log.iter().filter(|run| run.contains(" -f ")).count(), 1);
    }

    #[test]
    fn the_provisioned_rules_file_is_trusted_only_as_the_service_wrote_it() {
        use std::os::unix::fs::PermissionsExt;
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("block.rules");
        let rules = block_rules(&[prefix()]);
        std::fs::write(&path, text(&rules)).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        let owner = system::service_user();
        let file = ProvisionedFile {
            path: path.clone(),
            locks: directory.path().into(),
            owner,
        };
        assert_eq!(file.rules().unwrap(), rules);
        // Writable by others, owned by someone else, a symbolic link, a
        // directory or missing: refused.
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o666)).unwrap();
        assert!(file.rules().is_err());
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        let foreign = ProvisionedFile {
            path: path.clone(),
            locks: directory.path().into(),
            owner: owner + 1,
        };
        assert!(foreign.rules().is_err());
        let link = directory.path().join("link.rules");
        std::os::unix::fs::symlink(&path, &link).unwrap();
        assert!(ProvisionedFile {
            path: link,
            locks: directory.path().into(),
            owner
        }
        .rules()
        .is_err());
        assert!(ProvisionedFile {
            path: directory.path().into(),
            locks: directory.path().into(),
            owner
        }
        .rules()
        .is_err());
        assert!(ProvisionedFile {
            path: directory.path().join("missing"),
            locks: directory.path().into(),
            owner
        }
        .rules()
        .is_err());
    }

    #[test]
    fn provisioning_rejects_a_fifo_without_waiting_for_a_writer() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("block.rules");
        assert!(std::process::Command::new("/usr/bin/mkfifo")
            .arg(&path)
            .status()
            .unwrap()
            .success());
        let file = ProvisionedFile {
            path,
            locks: directory.path().into(),
            owner: system::service_user(),
        };
        let (done, result) = std::sync::mpsc::channel();
        let reader = thread::spawn(move || {
            done.send(file.rules().unwrap_err().kind()).unwrap();
        });
        assert_eq!(
            result.recv_timeout(Duration::from_secs(5)).unwrap(),
            io::ErrorKind::PermissionDenied
        );
        reader.join().unwrap();
    }

    #[test]
    fn pfctl_runs_are_bounded_and_get_a_fixed_environment() {
        let run = bounded("/usr/bin/env", &[], None, PFCTL_LIMIT).unwrap();
        assert!(run.success);
        let mut environment: Vec<&str> = run.stdout.lines().collect();
        environment.sort_unstable();
        assert_eq!(
            environment,
            ["LC_ALL=C", "PATH=/usr/bin:/bin:/usr/sbin:/sbin"]
        );

        // Input arrives on standard input, without a shell.
        let run = bounded("/bin/cat", &[], Some("rule one\nrule; two\n"), PFCTL_LIMIT).unwrap();
        assert_eq!(run.stdout, "rule one\nrule; two\n");
        let run = bounded("/bin/echo", &["$HOME", "a;b"], None, PFCTL_LIMIT).unwrap();
        assert_eq!(run.stdout, "$HOME a;b\n");
        assert!(
            !bounded("/usr/bin/false", &[], None, PFCTL_LIMIT)
                .unwrap()
                .success
        );

        let started = Instant::now();
        let error = bounded("/bin/sleep", &["5"], None, Duration::from_millis(100)).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert!(started.elapsed() < Duration::from_secs(4));

        // Endless output is cut off; the run is killed at its bound.
        let started = Instant::now();
        assert!(bounded("/usr/bin/yes", &[], None, Duration::from_millis(200)).is_err());
        assert!(started.elapsed() < Duration::from_secs(4));
        assert!(bounded("/nonexistent/pfctl", &[], None, PFCTL_LIMIT).is_err());
        let run = bounded("/bin/pwd", &[], None, PFCTL_LIMIT).unwrap();
        assert_eq!(run.stdout, "/\n");
    }
}
