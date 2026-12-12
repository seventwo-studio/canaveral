use crate::{
    fixtures::{DirectoryOrigin, MemoryOrigin},
    Cache, Cancellation, Classification, Digest, Error, Exposure, Floors, ImageId, Limits,
    MediaKind, OperationId, Origin, OriginStream, Revision,
};
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, BufReader, Cursor, Read, Write};
use std::os::unix::{fs::PermissionsExt, process::ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    mpsc, Arc, RwLock,
};
use std::time::Duration;
use tempfile::TempDir;
use tokio::sync::Notify;
use uuid::Uuid;

const WAIT: Duration = Duration::from_secs(30);
const CHILD: &str = "CANAVERAL_IMAGE_CACHE_CHILD";
// A child transiently inherits even close-on-exec file descriptions during
// startup. Keep lock probes in other tests outside that window.
pub(crate) static CRASH_CHILD_STARTUP: RwLock<()> = RwLock::new(());
const CONTENT: &[u8] = b"known image";
const EXECUTION: Uuid = Uuid::from_u128(51);

fn op(value: u64) -> OperationId {
    OperationId::new(value).unwrap()
}

fn project(value: u128) -> Uuid {
    Uuid::from_u128(value)
}

fn asset(project: u128, content: &[u8]) -> (ImageId, Revision) {
    let digest = Digest::of(content);
    (
        ImageId::new(Uuid::from_u128(project), digest).unwrap(),
        Revision {
            digest,
            size: content.len() as u64,
            media: MediaKind::Opaque,
        },
    )
}

pub(crate) fn fixture() -> (TempDir, PathBuf) {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().canonicalize().unwrap().join("cache");
    fs::create_dir(&path).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
    (temp, path)
}

async fn fetch_bytes(
    cache: &Cache,
    id: ImageId,
    revision: Revision,
    operation: u64,
    bytes: &[u8],
) -> Result<(), Error> {
    let origin = MemoryOrigin(BTreeMap::from([(id, bytes.to_vec())]));
    cache
        .fetch(
            id,
            revision,
            op(operation),
            Arc::new(origin),
            &Cancellation::default(),
        )
        .await
}

fn floors(position: u64, referenced: &[ImageId]) -> Floors {
    Floors {
        position: op(position),
        referenced: referenced.iter().copied().collect(),
    }
}

fn classification(cache: &Cache, id: ImageId) -> Option<Classification> {
    cache
        .inspect()
        .unwrap()
        .observations
        .into_iter()
        .find(|observation| observation.image == Some(id) || observation.name == id.name().as_str())
        .map(|observation| observation.state)
}

#[tokio::test]
async fn refuses_bad_digest_oversize_and_truncation() {
    let (_temp, path) = fixture();
    let cache = Cache::create(&path, Limits::default()).unwrap();
    let (id, revision) = asset(1, CONTENT);
    let mut corrupt = CONTENT.to_vec();
    corrupt[0] ^= 1;
    let oversized = [CONTENT, b"!"].concat();
    for (bytes, expected) in [
        (corrupt.as_slice(), Error::BadDigest),
        (oversized.as_slice(), Error::Oversize),
        (&CONTENT[..CONTENT.len() - 1], Error::Truncated),
    ] {
        assert_eq!(
            fetch_bytes(&cache, id, revision, 1, bytes).await,
            Err(expected)
        );
        assert!(cache.inspect().unwrap().observations.is_empty());
    }
    fetch_bytes(&cache, id, revision, 1, CONTENT).await.unwrap();
    assert_eq!(classification(&cache, id), Some(Classification::Verified));
}

struct PausedOrigin {
    entered: Notify,
    release: Notify,
    opens: AtomicUsize,
    bytes: &'static [u8],
}

impl PausedOrigin {
    fn new(bytes: &'static [u8]) -> Arc<Self> {
        Arc::new(Self {
            entered: Notify::new(),
            release: Notify::new(),
            opens: AtomicUsize::new(0),
            bytes,
        })
    }
}

impl Origin for PausedOrigin {
    async fn open(&self, _: ImageId, _: Revision) -> Result<OriginStream, Error> {
        self.opens.fetch_add(1, Ordering::SeqCst);
        self.entered.notify_one();
        self.release.notified().await;
        Ok(Box::new(Cursor::new(self.bytes)))
    }
}

struct StalledReader(Notify);
impl Origin for StalledReader {
    async fn open(&self, _: ImageId, _: Revision) -> Result<OriginStream, Error> {
        self.0.notify_one();
        let (reader, writer) = tokio::io::duplex(16);
        Ok(Box::new(KeepWriter(reader, writer)))
    }
}
struct KeepWriter(
    tokio::io::DuplexStream,
    #[allow(dead_code)] tokio::io::DuplexStream,
);
impl tokio::io::AsyncRead for KeepWriter {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        context: &mut std::task::Context<'_>,
        buffer: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.0).poll_read(context, buffer)
    }
}

async fn participants(cache: &Cache, id: ImageId, count: usize) {
    tokio::time::timeout(WAIT, async {
        while cache.participants(id) < count {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("fetch waiters did not join");
}

#[tokio::test]
async fn stalled_open_times_out_and_stalled_body_can_be_cancelled() {
    let (_temp, path) = fixture();
    let limits = Limits {
        fetch_time: Duration::from_secs(1),
        ..Limits::default()
    };
    let cache = Cache::create(&path, limits).unwrap();
    let (id, revision) = asset(1, CONTENT);
    let origin = PausedOrigin::new(CONTENT);
    let cancel = Cancellation::default();
    let clone = cache.clone();
    let opening = origin.clone();
    tokio::time::pause();
    let request = tokio::spawn(async move {
        clone
            .fetch(id, revision, op(1), opening, &Cancellation::default())
            .await
    });
    origin.entered.notified().await;
    tokio::time::advance(limits.fetch_time).await;
    let completed = tokio::time::timeout(Duration::from_secs(2), request)
        .await
        .unwrap();
    assert_eq!(completed.unwrap(), Err(Error::TimedOut));
    tokio::time::resume();

    let body = Arc::new(StalledReader(Notify::new()));
    let clone = cache.clone();
    let read = body.clone();
    let token = cancel.clone();
    let request = tokio::spawn(async move { clone.fetch(id, revision, op(1), read, &token).await });
    tokio::time::timeout(WAIT, body.0.notified()).await.unwrap();
    cancel.cancel();
    assert_eq!(request.await.unwrap(), Err(Error::Cancelled));
    assert!(cache.inspect().unwrap().observations.is_empty());
}

#[tokio::test]
async fn concurrent_fetches_share_success_failure_and_cancellation() {
    for case in 0..3 {
        let (_temp, path) = fixture();
        let cache = Cache::create(&path, Limits::default()).unwrap();
        let (id, revision) = asset(1, CONTENT);
        let origin = PausedOrigin::new(if case == 1 { b"short" } else { CONTENT });
        let token = Cancellation::default();
        let mut jobs = Vec::new();
        for operation in 1..=4 {
            let cache = cache.clone();
            let origin = origin.clone();
            let token = if operation == 4 {
                token.clone()
            } else {
                Cancellation::default()
            };
            jobs.push(tokio::spawn(async move {
                cache
                    .fetch(id, revision, op(operation), origin, &token)
                    .await
            }));
        }
        tokio::time::timeout(WAIT, origin.entered.notified())
            .await
            .unwrap();
        participants(&cache, id, 4).await;
        let expected = match case {
            0 => Ok(()),
            1 => Err(Error::Truncated),
            _ => Err(Error::Cancelled),
        };
        if case == 2 {
            token.cancel();
        } else {
            origin.release.notify_one();
        }
        for job in jobs {
            assert_eq!(job.await.unwrap(), expected);
        }
        assert_eq!(origin.opens.load(Ordering::SeqCst), 1);
        assert_eq!(
            classification(&cache, id),
            (case == 0).then_some(Classification::Verified)
        );
        if case == 0 {
            for idempotent in [1, 2, 3, 4] {
                fetch_bytes(&cache, id, revision, idempotent, b"wrong bytes")
                    .await
                    .unwrap();
            }
        }
    }
}

#[tokio::test]
async fn budget_refuses_without_evicting_and_ids_remain_scoped() {
    let (_temp, path) = fixture();
    let (id, revision) = asset(1, CONTENT);
    let (another, revision2) = asset(2, CONTENT);
    let limits = Limits {
        entries: 1,
        total_bytes: revision.size * 2,
        fetch_bytes: revision.size,
        concurrent_fetches: 1,
        pins: 1,
        receipts: 4,
        ..Limits::default()
    };
    let cache = Cache::create(&path, limits).unwrap();
    let oversized = Revision {
        size: revision.size + 1,
        ..revision
    };
    assert_eq!(
        fetch_bytes(&cache, id, oversized, 1, CONTENT).await,
        Err(Error::Oversize)
    );
    fetch_bytes(&cache, id, revision, 1, CONTENT).await.unwrap();
    assert_eq!(
        fetch_bytes(&cache, id, oversized, 1, CONTENT).await,
        Err(Error::OperationConflict)
    );
    let live = cache
        .pin(id, EXECUTION, Exposure::Descriptor, op(2))
        .unwrap();
    assert_eq!(
        cache
            .pin(id, project(52), Exposure::Descriptor, op(3))
            .err(),
        Some(Error::Quota)
    );
    assert_eq!(
        fetch_bytes(&cache, another, revision2, 3, CONTENT).await,
        Err(Error::Quota)
    );
    assert_eq!(
        cache.collect(id, op(3), &floors(1, &[])),
        Err(Error::Pinned)
    );
    cache.unpin(id, EXECUTION, op(3)).unwrap();
    assert_eq!(
        cache.collect(id, op(4), &floors(1, &[])),
        Err(Error::Pinned)
    );
    drop(live);
    cache.collect(id, op(4), &floors(1, &[])).unwrap();
    assert_eq!(
        fetch_bytes(&cache, another, revision2, 5, CONTENT).await,
        Err(Error::Quota)
    );
    cache.retire(id.project, op(4)).unwrap();
    assert_eq!(
        fetch_bytes(&cache, id, revision, 1, CONTENT).await,
        Err(Error::Retired)
    );
    fetch_bytes(&cache, another, revision2, 5, CONTENT)
        .await
        .unwrap();
}

#[tokio::test]
async fn in_flight_reservations_bound_bytes_and_concurrency() {
    let (_temp, path) = fixture();
    let (id, revision) = asset(1, CONTENT);
    let (another, revision2) = asset(2, b"x");
    for limits in [
        Limits {
            concurrent_fetches: 1,
            ..Limits::default()
        },
        Limits {
            total_bytes: revision.size,
            ..Limits::default()
        },
    ] {
        let case = path.with_file_name(format!("case-{}", limits.total_bytes));
        fs::create_dir(&case).unwrap();
        fs::set_permissions(&case, fs::Permissions::from_mode(0o700)).unwrap();
        let cache = Cache::create(&case, limits).unwrap();
        let origin = PausedOrigin::new(CONTENT);
        let copy = cache.clone();
        let download = origin.clone();
        let token = Cancellation::default();
        let cancel = token.clone();
        let pending =
            tokio::spawn(async move { copy.fetch(id, revision, op(1), download, &cancel).await });
        tokio::time::timeout(WAIT, origin.entered.notified())
            .await
            .unwrap();
        assert_eq!(
            fetch_bytes(&cache, another, revision2, 2, b"x").await,
            Err(Error::Quota)
        );
        assert_eq!(cache.retire(id.project, op(1)), Err(Error::Busy));
        token.cancel();
        assert_eq!(pending.await.unwrap(), Err(Error::Cancelled));
        fetch_bytes(&cache, another, revision2, 2, b"x")
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn project_lookup_and_files_have_no_cross_project_digest_alias() {
    use std::os::unix::fs::MetadataExt;
    let (_temp, path) = fixture();
    let cache = Cache::create(&path, Limits::default()).unwrap();
    let (first, revision) = asset(1, CONTENT);
    let (second, _) = asset(2, CONTENT);
    let unknown = asset(2, b"unrelated").0;
    fetch_bytes(&cache, first, revision, 1, CONTENT)
        .await
        .unwrap();
    for id in [second, unknown] {
        assert_eq!(
            cache.pin(id, EXECUTION, Exposure::Descriptor, op(2)).err(),
            Some(Error::Missing)
        );
        assert_eq!(cache.scrub(id), Err(Error::Missing));
        assert_eq!(cache.unpin(id, EXECUTION, op(2)), Err(Error::Missing));
    }
    let empty = Arc::new(MemoryOrigin::default());
    assert_eq!(
        cache
            .fetch(second, revision, op(2), empty, &Cancellation::default())
            .await,
        Err(Error::Origin)
    );
    fetch_bytes(&cache, second, revision, 1, CONTENT)
        .await
        .unwrap();
    let first_file = fs::metadata(path.join(first.name())).unwrap();
    let second_file = fs::metadata(path.join(second.name())).unwrap();
    assert_ne!(first_file.ino(), second_file.ino());
    assert_eq!(first_file.nlink(), 1);
    assert_eq!(second_file.nlink(), 1);
    cache.collect(first, op(3), &floors(1, &[second])).unwrap();
    assert_eq!(
        classification(&cache, second),
        Some(Classification::Verified)
    );
}

#[tokio::test]
async fn collection_floors_are_authoritative_and_monotonic() {
    let (_temp, path) = fixture();
    let cache = Cache::create(&path, Limits::default()).unwrap();
    let (id, revision) = asset(1, CONTENT);
    fetch_bytes(&cache, id, revision, 1, CONTENT).await.unwrap();
    assert_eq!(
        cache.collect(id, op(2), &floors(10, &[id])),
        Err(Error::Referenced)
    );
    drop(cache);
    let (cache, _) = Cache::open(&path, Limits::default()).unwrap();
    assert_eq!(
        cache.collect(id, op(2), &floors(9, &[])),
        Err(Error::StaleFloor)
    );
    assert_eq!(
        cache.collect(id, op(2), &floors(10, &[])),
        Err(Error::StaleFloor)
    );
    cache.collect(id, op(2), &floors(11, &[])).unwrap();
    cache.collect(id, op(2), &floors(11, &[])).unwrap();
    assert_eq!(classification(&cache, id), None);
}

#[tokio::test]
async fn substituted_files_links_and_parent_are_refused() {
    let (_temp, path) = fixture();
    let cache = Cache::create(&path, Limits::default()).unwrap();
    let (id, revision) = asset(1, CONTENT);
    fetch_bytes(&cache, id, revision, 1, CONTENT).await.unwrap();
    let name = path.join(id.name());
    let saved = path.join("original");
    fs::rename(&name, &saved).unwrap();
    fs::write(&name, CONTENT).unwrap();
    fs::set_permissions(&name, fs::Permissions::from_mode(0o600)).unwrap();
    assert_eq!(
        cache.pin(id, EXECUTION, Exposure::Descriptor, op(2)).err(),
        Some(Error::Unowned)
    );
    assert_eq!(
        cache.collect(id, op(2), &floors(1, &[])),
        Err(Error::Unowned)
    );
    // Copying the marker is insufficient to adopt a different inode.
    let mut marker = [0; 4096];
    let length = rustix::fs::fgetxattr(
        fs::File::open(&saved).unwrap(),
        "user.canaveral.image-file-v1",
        &mut marker[..],
    )
    .unwrap();
    rustix::fs::fsetxattr(
        fs::File::open(&name).unwrap(),
        "user.canaveral.image-file-v1",
        &marker[..length],
        rustix::fs::XattrFlags::CREATE,
    )
    .unwrap();
    assert_eq!(
        cache.pin(id, EXECUTION, Exposure::Descriptor, op(2)).err(),
        Some(Error::Unowned)
    );
    assert!(name.exists());
    fs::remove_file(&name).unwrap();
    std::os::unix::fs::symlink(&saved, &name).unwrap();
    assert_eq!(
        cache.pin(id, EXECUTION, Exposure::Descriptor, op(2)).err(),
        Some(Error::Unowned)
    );
    fs::remove_file(&name).unwrap();
    fs::rename(&saved, &name).unwrap();
    fs::hard_link(&name, &saved).unwrap();
    assert_eq!(
        cache.pin(id, EXECUTION, Exposure::Descriptor, op(2)).err(),
        Some(Error::Unowned)
    );
    assert_eq!(
        cache.collect(id, op(2), &floors(1, &[])),
        Err(Error::Unowned)
    );
    fs::remove_file(&saved).unwrap();
    let mut altered: serde_json::Value = serde_json::from_slice(&marker[..length]).unwrap();
    altered["nonce"] = project(99).to_string().into();
    let altered = serde_json::to_vec(&altered).unwrap();
    let file = fs::File::open(&name).unwrap();
    rustix::fs::fsetxattr(
        &file,
        "user.canaveral.image-file-v1",
        &altered,
        rustix::fs::XattrFlags::REPLACE,
    )
    .unwrap();
    assert_eq!(
        cache.pin(id, EXECUTION, Exposure::Descriptor, op(2)).err(),
        Some(Error::Unowned)
    );
    rustix::fs::fsetxattr(
        &file,
        "user.canaveral.image-file-v1",
        &marker[..length],
        rustix::fs::XattrFlags::REPLACE,
    )
    .unwrap();
    let displaced = path.with_file_name("displaced");
    fs::rename(&path, &displaced).unwrap();
    fs::create_dir(&path).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(
        cache.pin(id, EXECUTION, Exposure::Descriptor, op(2)).err(),
        Some(Error::PrivateRoot)
    );
    assert_eq!(fs::read(displaced.join(id.name())).unwrap(), CONTENT);
}

#[tokio::test]
async fn corrupt_bytes_are_quarantined_on_scrub_and_first_pin_after_restart() {
    let (_temp, path) = fixture();
    let cache = Cache::create(&path, Limits::default()).unwrap();
    let mut images = Vec::new();
    for project in 1..=2 {
        let (id, revision) = asset(project, CONTENT);
        fetch_bytes(&cache, id, revision, project as u64, CONTENT)
            .await
            .unwrap();
        let mut flip = CONTENT.to_vec();
        flip[0] ^= 1;
        fs::write(path.join(id.name()), flip).unwrap();
        images.push(id);
    }
    // A media fault need not change timestamps. Preserve the cached stamp
    // to prove that scrub checks bytes even when metadata appears unchanged.
    cache.assume_current_stamp(images[0]);
    assert_eq!(cache.scrub(images[0]), Err(Error::Corrupt));
    assert_eq!(
        classification(&cache, images[0]),
        Some(Classification::Quarantined)
    );
    drop(cache);
    let (cache, _) = Cache::open(&path, Limits::default()).unwrap();
    assert_eq!(
        classification(&cache, images[1]),
        Some(Classification::Unverified)
    );
    assert_eq!(
        cache
            .pin(images[1], EXECUTION, Exposure::Descriptor, op(3))
            .err(),
        Some(Error::Corrupt)
    );
    assert_eq!(
        classification(&cache, images[1]),
        Some(Classification::Quarantined)
    );
}

#[tokio::test]
async fn journal_rollback_is_refused_and_missing_and_unowned_are_classified() {
    let (_temp, path) = fixture();
    let cache = Cache::create(&path, Limits::default()).unwrap();
    let journal = path.join(crate::disk::JOURNAL);
    let old = fs::read(&journal).unwrap();
    let (id, revision) = asset(1, CONTENT);
    fetch_bytes(&cache, id, revision, 1, CONTENT).await.unwrap();
    let pin = cache
        .pin(id, EXECUTION, Exposure::Descriptor, op(2))
        .unwrap();
    drop(pin);
    drop(cache);
    fs::remove_file(path.join(id.name())).unwrap();
    fs::write(path.join("foreign"), b"foreign").unwrap();
    let (cache, recovery) = Cache::open(&path, Limits::default()).unwrap();
    assert_eq!(classification(&cache, id), Some(Classification::Missing));
    assert_eq!(
        fetch_bytes(&cache, id, revision, 8, CONTENT).await,
        Err(Error::Pinned)
    );
    assert!(!path.join(id.name()).exists());
    assert!(recovery
        .observations
        .iter()
        .any(|entry| entry.state == Classification::Unowned && entry.name == "foreign"));
    let saved = path.join("saved-checkpoint");
    fs::rename(&journal, &saved).unwrap();
    fs::write(&journal, b"foreign checkpoint").unwrap();
    assert_eq!(cache.unpin(id, EXECUTION, op(3)), Err(Error::JournalBehind));
    assert_eq!(fs::read(&journal).unwrap(), b"foreign checkpoint");
    drop(cache);
    fs::remove_file(&journal).unwrap();
    fs::rename(saved, &journal).unwrap();
    fs::write(&journal, old).unwrap();
    assert!(matches!(
        Cache::open(&path, Limits::default()),
        Err(Error::JournalBehind)
    ));
    assert_eq!(fs::read(path.join("foreign")).unwrap(), b"foreign");
}

thread_local! {
    static HOOK: RefCell<Option<Box<dyn FnOnce()>>> = RefCell::new(None);
}

pub(crate) fn boundary(point: &str) {
    if point == "collect-intent" {
        HOOK.with(|hook| {
            if let Some(hook) = hook.borrow_mut().take() {
                hook();
            }
        });
    }
    if std::env::var("CANAVERAL_IMAGE_POINT").as_deref() != Ok(point) {
        return;
    }
    static COUNT: AtomicUsize = AtomicUsize::new(0);
    let after: usize = std::env::var("CANAVERAL_IMAGE_SKIP")
        .unwrap()
        .parse()
        .unwrap();
    if COUNT.fetch_add(1, Ordering::SeqCst) != after {
        return;
    }
    println!("IMAGE_CHILD PARKED");
    std::io::stdout().flush().unwrap();
    loop {
        std::thread::park();
    }
}

#[tokio::test]
async fn pin_and_collect_have_a_deterministic_winner() {
    let (_temp, path) = fixture();
    let cache = Cache::create(&path, Limits::default()).unwrap();
    let (id, revision) = asset(1, CONTENT);
    fetch_bytes(&cache, id, revision, 1, CONTENT).await.unwrap();
    let pin = cache
        .pin(id, EXECUTION, Exposure::Descriptor, op(2))
        .unwrap();
    assert_eq!(
        cache.collect(id, op(3), &floors(1, &[])),
        Err(Error::Pinned)
    );
    drop(pin);
    assert_eq!(
        cache.collect(id, op(3), &floors(1, &[])),
        Err(Error::Pinned)
    );
    cache.unpin(id, EXECUTION, op(3)).unwrap();

    let (entered, observing) = mpsc::channel();
    let (resume, paused) = mpsc::channel();
    let collector = cache.clone();
    let collect = std::thread::spawn(move || {
        HOOK.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move || {
                entered.send(()).unwrap();
                paused.recv_timeout(WAIT).unwrap();
            }))
        });
        collector.collect(id, op(4), &floors(1, &[]))
    });
    observing.recv_timeout(WAIT).unwrap();
    let (launch, attempts) = mpsc::channel();
    let pin = std::thread::spawn(move || {
        launch.send(()).unwrap();
        cache.pin(id, EXECUTION, Exposure::Descriptor, op(5)).err()
    });
    attempts.recv_timeout(WAIT).unwrap();
    resume.send(()).unwrap();
    collect.join().unwrap().unwrap();
    assert_eq!(pin.join().unwrap(), Some(Error::Missing));
}

#[tokio::test]
async fn fixture_directory_origin_serves_raw_sparse_bytes_and_path_exposure() {
    let (temp, path) = fixture();
    let media = temp.path().join("media");
    fs::create_dir(&media).unwrap();
    let mut bytes = vec![0; 1024 * 1024];
    bytes[0] = 17;
    let (id, revision) = asset(1, &bytes);
    let revision = Revision {
        media: MediaKind::RawDisk,
        ..revision
    };
    fs::write(media.join(id.name()), &bytes).unwrap();
    let cache = Cache::create(&path, Limits::default()).unwrap();
    let origin = DirectoryOrigin::open_root(&media).unwrap();
    cache
        .fetch(
            id,
            revision,
            op(1),
            Arc::new(origin),
            &Cancellation::default(),
        )
        .await
        .unwrap();
    let pin = cache.pin(id, EXECUTION, Exposure::Path, op(2)).unwrap();
    assert_eq!(pin.path(), Some(path.join(id.name()).as_path()));
    assert_eq!(
        rustix::fs::fcntl_getfl(pin.descriptor()).unwrap() & rustix::fs::OFlags::ACCMODE,
        rustix::fs::OFlags::RDONLY
    );
    let mut read = Vec::new();
    pin.file().read_to_end(&mut read).unwrap();
    assert_eq!(read, bytes);
    assert_eq!(pin.file().metadata().unwrap().len(), revision.size);
}

#[cfg(feature = "testing-http")]
#[tokio::test]
async fn loopback_fixture_serves_exact_project_revision() {
    use crate::fixtures::HttpOrigin;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    assert!(matches!(
        HttpOrigin::new("192.0.2.1:42".parse().unwrap()),
        Err(Error::Invalid)
    ));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap();
    let (id, revision) = asset(5, CONTENT);
    let serve = tokio::spawn(async move {
        let (mut client, _) = listener.accept().await.unwrap();
        let mut request = Vec::new();
        while !request.ends_with(b"\r\n\r\n") {
            assert!(request.len() < 4096);
            request.push(client.read_u8().await.unwrap());
        }
        assert!(request.starts_with(format!("GET /{} HTTP/1.1\r\n", id.name()).as_bytes()));
        client
            .write_all(
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n",
                    CONTENT.len()
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        client.write_all(CONTENT).await.unwrap();
    });
    let (_temp, path) = fixture();
    let cache = Cache::create(&path, Limits::default()).unwrap();
    cache
        .fetch(
            id,
            revision,
            op(1),
            Arc::new(HttpOrigin::new(port).unwrap()),
            &Cancellation::default(),
        )
        .await
        .unwrap();
    serve.await.unwrap();
    assert_eq!(classification(&cache, id), Some(Classification::Verified));
}

#[test]
fn private_root_and_live_lock_are_fail_closed() {
    let (temp, path) = fixture();
    assert!(matches!(
        Cache::open(&path, Limits::default()),
        Err(Error::JournalBehind)
    ));
    assert!(matches!(
        Cache::create(Path::new("relative"), Limits::default()),
        Err(Error::PrivateRoot)
    ));
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(matches!(
        Cache::create(&path, Limits::default()),
        Err(Error::PrivateRoot)
    ));
    fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
    let cache = Cache::create(&path, Limits::default()).unwrap();
    assert!(matches!(
        Cache::open(&path, Limits::default()),
        Err(Error::Busy)
    ));
    assert!(matches!(
        Cache::create(&path, Limits::default()),
        Err(Error::PrivateRoot)
    ));
    drop(cache);
    let alias = temp.path().join("alias");
    std::os::unix::fs::symlink(path, &alias).unwrap();
    assert!(matches!(
        Cache::open(&alias, Limits::default()),
        Err(Error::PrivateRoot)
    ));
}

#[tokio::test]
async fn crash_child() {
    let Some(path) = std::env::var_os(CHILD) else {
        return;
    };
    let action = std::env::var("CANAVERAL_IMAGE_ACTION").unwrap();
    if action == "create" {
        Cache::create(Path::new(&path), Limits::default()).unwrap();
        panic!("child passed requested initialisation boundary");
    }
    let (cache, _) = Cache::open(Path::new(&path), Limits::default()).unwrap();
    let (id, revision) = asset(1, CONTENT);
    match action.as_str() {
        "quarantine" => assert_eq!(cache.scrub(id), Err(Error::Corrupt)),
        "repair" => fetch_bytes(&cache, id, revision, 5, CONTENT).await.unwrap(),
        "fetch" => fetch_bytes(&cache, id, revision, 1, CONTENT).await.unwrap(),
        "pin" => {
            let _guard = cache
                .pin(id, EXECUTION, Exposure::Descriptor, op(2))
                .unwrap();
        }
        "unpin" => cache.unpin(id, EXECUTION, op(3)).unwrap(),
        "collect-full" => with_disk_fault(
            full_while_reserved(PathBuf::from(path), "checkpoint-write"),
            || cache.collect(id, op(4), &floors(1, &[])).unwrap(),
        ),
        "collect" => cache.collect(id, op(4), &floors(1, &[])).unwrap(),
        _ => unreachable!(),
    }
    panic!("child passed requested crash boundary");
}

struct KilledChild(Child);
impl Drop for KilledChild {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn kill_at(path: &Path, action: &str, point: &str, skip: usize) {
    let child = {
        let _startup = CRASH_CHILD_STARTUP.write().unwrap();
        Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "tests::crash_child", "--nocapture"])
            .env(CHILD, path)
            .env("CANAVERAL_IMAGE_ACTION", action)
            .env("CANAVERAL_IMAGE_POINT", point)
            .env("CANAVERAL_IMAGE_SKIP", skip.to_string())
            .stdout(Stdio::piped())
            .spawn()
    }
    .unwrap();
    let mut child = KilledChild(child);
    let stdout = child.0.stdout.take().unwrap();
    let (event, listen) = mpsc::channel();
    let observer = std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if line == "IMAGE_CHILD PARKED" {
                event.send(()).unwrap();
                break;
            }
        }
    });
    listen
        .recv_timeout(WAIT)
        .unwrap_or_else(|error| panic!("{action} {point}[{skip}]: {error}"));
    child.0.kill().unwrap();
    assert_eq!(child.0.wait().unwrap().signal(), Some(9));
    observer.join().unwrap();
}

#[tokio::test]
async fn recovery_reconciles_every_checkpoint_and_effect_boundary() {
    const JOURNAL: [&str; 4] = [
        "journal-staged",
        "journal-pinned",
        "journal-renamed",
        "journal-durable",
    ];
    #[derive(Clone, Copy)]
    struct Case<'a> {
        action: &'a str,
        point: &'a str,
        skip: usize,
        present: bool,
        pinned: bool,
    }

    let mut cases = Vec::new();
    for point in JOURNAL {
        let durable = point != "journal-staged";
        for skip in 0..3 {
            cases.push(Case {
                action: "fetch",
                point,
                skip,
                present: skip == 2 || (skip == 1 && durable),
                pinned: false,
            });
            cases.push(Case {
                action: "collect",
                point,
                skip,
                present: skip < 2,
                pinned: false,
            });
        }
        cases.push(Case {
            action: "pin",
            point,
            skip: 0,
            present: true,
            pinned: durable,
        });
        cases.push(Case {
            action: "unpin",
            point,
            skip: 0,
            present: true,
            pinned: !durable,
        });
    }
    for (point, present) in [
        ("fetch-intent", false),
        ("fetch-stage", false),
        ("fetch-verified", false),
        ("fetch-flushed", false),
        ("publish-intent", true),
        ("blob-renamed", true),
        ("blob-directory-synced", true),
        ("publish-complete", true),
    ] {
        cases.push(Case {
            action: "fetch",
            point,
            skip: 0,
            present,
            pinned: false,
        });
    }
    for (point, present) in [
        ("collect-floor", true),
        ("collect-intent", true),
        ("owned-unlinked", false),
        ("collect-unlinked", false),
        ("collect-complete", false),
    ] {
        cases.push(Case {
            action: "collect",
            point,
            skip: 0,
            present,
            pinned: false,
        });
    }
    let (id, revision) = asset(1, CONTENT);
    for case in cases {
        eprintln!("crash {} {} {}", case.action, case.point, case.skip);
        let (_temp, path) = fixture();
        let cache = Cache::create(&path, Limits::default()).unwrap();
        if case.action != "fetch" {
            fetch_bytes(&cache, id, revision, 1, CONTENT).await.unwrap();
            if case.action == "unpin" {
                drop(
                    cache
                        .pin(id, EXECUTION, Exposure::Descriptor, op(2))
                        .unwrap(),
                );
            }
        }
        drop(cache);
        kill_at(&path, case.action, case.point, case.skip);
        let (cache, recovery) = Cache::open(&path, Limits::default()).unwrap();
        if matches!(
            case.point,
            "fetch-stage" | "fetch-verified" | "fetch-flushed" | "journal-staged"
        ) {
            assert!(recovery
                .observations
                .iter()
                .any(|observation| observation.state == Classification::Staging));
        }
        assert_eq!(
            classification(&cache, id),
            case.present.then_some(Classification::Unverified)
        );
        assert!(!cache
            .inspect()
            .unwrap()
            .observations
            .iter()
            .any(|entry| entry.state == Classification::Staging));
        if case.action == "collect" && !case.present {
            assert_eq!(cache.collect(id, op(4), &floors(1, &[id])), Ok(()));
        }
        if case.present {
            assert_eq!(
                cache.collect(id, op(9), &floors(2, &[])),
                if case.pinned {
                    Err(Error::Pinned)
                } else {
                    Ok(())
                }
            );
        }
    }
}

#[test]
fn unowned_stage_names_are_reported_and_left_alone() {
    let (_temp, path) = fixture();
    let cache = Cache::create(&path, Limits::default()).unwrap();
    let name = crate::disk::stage_name(project(7));
    drop(cache);
    fs::write(path.join(&name), b"outside ownership").unwrap();
    let (_cache, recovery) = Cache::open(&path, Limits::default()).unwrap();
    let states = recovery
        .observations
        .into_iter()
        .map(|item| item.state)
        .collect::<Vec<_>>();
    assert_eq!(states, vec![Classification::Unowned]);
    assert_eq!(fs::read(path.join(&name)).unwrap(), b"outside ownership");
}

#[tokio::test]
async fn publishing_never_overwrites_a_foreign_destination() {
    let (_temp, path) = fixture();
    let cache = Cache::create(&path, Limits::default()).unwrap();
    let (id, revision) = asset(1, CONTENT);
    let origin = PausedOrigin::new(CONTENT);
    let copy = cache.clone();
    let download = origin.clone();
    let work = tokio::spawn(async move {
        copy.fetch(id, revision, op(1), download, &Cancellation::default())
            .await
    });
    tokio::time::timeout(WAIT, origin.entered.notified())
        .await
        .unwrap();
    let destination = path.join(id.name());
    fs::write(&destination, b"foreign").unwrap();
    origin.release.notify_one();
    assert_eq!(work.await.unwrap(), Err(Error::Unowned));
    assert_eq!(fs::read(destination).unwrap(), b"foreign");
    assert_eq!(classification(&cache, id), Some(Classification::Unowned));
    assert!(cache
        .inspect()
        .unwrap()
        .observations
        .iter()
        .all(|entry| entry.state != Classification::Staging));
}

#[test]
fn unsupported_filesystem_and_bounded_inventory_are_refused() {
    assert!(matches!(
        Cache::create(Path::new("/dev"), Limits::default()),
        Err(Error::UnsupportedFilesystem)
    ));
    let (_temp, path) = fixture();
    let directory = fs::File::open(&path).unwrap();
    fs::write(path.join("one"), []).unwrap();
    fs::write(path.join("two"), []).unwrap();
    assert_eq!(
        crate::disk::Disk::scan_names(&directory, 1),
        Err(Error::DirectoryLimit)
    );
    assert!(matches!(
        Cache::create(&path, Limits::default()),
        Err(Error::DirectoryLimit)
    ));
    assert!(matches!(
        DirectoryOrigin::open_root(&path.join("missing")),
        Err(Error::Io)
    ));
    assert!(matches!(
        Cache::create(
            &path,
            Limits {
                entries: 0,
                ..Limits::default()
            }
        ),
        Err(Error::Invalid)
    ));
    assert!(matches!(
        crate::journal::Journal::decode(br#"CNVIMG01{"entries":[],"downloads":[],"deleting":null,"receipts":{},"retired":{},"floors":null}"#),
        Err(Error::Journal)
    ));
}

#[tokio::test]
async fn retired_projects_do_not_consume_release_capacity() {
    let (_temp, path) = fixture();
    let limits = Limits {
        receipts: 4,
        ..Limits::default()
    };
    let cache = Cache::create(&path, limits).unwrap();
    let (id, revision) = asset(1, CONTENT);
    fetch_bytes(&cache, id, revision, 1, CONTENT).await.unwrap();
    drop(
        cache
            .pin(id, EXECUTION, Exposure::Descriptor, op(2))
            .unwrap(),
    );
    for project_id in 100..103 {
        cache.retire(project(project_id), op(1)).unwrap();
    }
    drop(cache);
    let (cache, _) = Cache::open(&path, limits).unwrap();
    cache.unpin(id, EXECUTION, op(3)).unwrap();
    cache.unpin(id, EXECUTION, op(3)).unwrap();
    assert_eq!(
        cache.unpin(id, project(4), op(3)),
        Err(Error::OperationConflict)
    );
    let (other, revision) = asset(2, CONTENT);
    fetch_bytes(&cache, other, revision, 1, CONTENT)
        .await
        .unwrap();
}

#[tokio::test]
async fn quarantined_referenced_image_can_be_repaired() {
    let (_temp, path) = fixture();
    let cache = Cache::create(&path, Limits::default()).unwrap();
    let (id, revision) = asset(1, CONTENT);
    fetch_bytes(&cache, id, revision, 1, CONTENT).await.unwrap();
    fs::write(path.join(id.name()), b"damaged").unwrap();
    assert_eq!(cache.scrub(id), Err(Error::Corrupt));
    assert_eq!(
        cache.collect(id, op(2), &floors(1, &[id])),
        Err(Error::Referenced)
    );
    let origin = PausedOrigin::new(CONTENT);
    let cloned = cache.clone();
    let source = origin.clone();
    let mut repair = tokio::spawn(async move {
        cloned
            .fetch(id, revision, op(3), source, &Cancellation::default())
            .await
    });
    tokio::select! {
        () = origin.entered.notified() => {}
        result = &mut repair => panic!("repair refused before fetching: {result:?}"),
    }
    assert_eq!(cache.collect(id, op(4), &floors(2, &[])), Err(Error::Busy));
    origin.release.notify_one();
    repair.await.unwrap().unwrap();
    assert_eq!(fs::read(path.join(id.name())).unwrap(), CONTENT);
}

#[tokio::test]
async fn quarantine_withdraws_path_even_with_a_live_descriptor() {
    let (_temp, path) = fixture();
    let cache = Cache::create(&path, Limits::default()).unwrap();
    let (id, revision) = asset(1, CONTENT);
    fetch_bytes(&cache, id, revision, 1, CONTENT).await.unwrap();
    let pin = cache.pin(id, EXECUTION, Exposure::Path, op(2)).unwrap();
    let published = pin.path().unwrap();
    fs::write(published, b"damaged").unwrap();
    assert_eq!(cache.scrub(id), Err(Error::Corrupt));
    assert!(!published.exists());
    assert_eq!(pin.file().metadata().unwrap().len(), 7);
    assert_eq!(
        fetch_bytes(&cache, id, revision, 3, CONTENT).await,
        Err(Error::Pinned)
    );
    cache.unpin(id, EXECUTION, op(4)).unwrap();
    assert_eq!(
        fetch_bytes(&cache, id, revision, 3, CONTENT).await,
        Err(Error::Pinned)
    );
    drop(pin);
    fetch_bytes(&cache, id, revision, 3, CONTENT).await.unwrap();
}

#[tokio::test]
async fn duplicated_pin_descriptor_protects_image_until_closed() {
    let (_temp, path) = fixture();
    let cache = Cache::create(&path, Limits::default()).unwrap();
    let (id, revision) = asset(1, CONTENT);
    fetch_bytes(&cache, id, revision, 1, CONTENT).await.unwrap();
    let pin = cache
        .pin(id, EXECUTION, Exposure::Descriptor, op(2))
        .unwrap();
    let descriptor = pin.file().try_clone().unwrap();
    cache.unpin(id, EXECUTION, op(3)).unwrap();
    drop(pin);
    assert_eq!(
        cache.collect(id, op(4), &floors(1, &[])),
        Err(Error::Pinned)
    );
    drop(descriptor);
    cache.collect(id, op(4), &floors(1, &[])).unwrap();
}

#[test]
fn unsafe_ancestor_refuses_create_and_open() {
    let (temp, path) = fixture();
    fs::set_permissions(temp.path(), fs::Permissions::from_mode(0o777)).unwrap();
    assert!(matches!(
        Cache::create(&path, Limits::default()),
        Err(Error::PrivateRoot)
    ));
    fs::set_permissions(temp.path(), fs::Permissions::from_mode(0o1777)).unwrap();
    drop(Cache::create(&path, Limits::default()).unwrap());
    fs::set_permissions(temp.path(), fs::Permissions::from_mode(0o777)).unwrap();
    assert!(matches!(
        Cache::open(&path, Limits::default()),
        Err(Error::PrivateRoot)
    ));
}

#[tokio::test]
async fn each_project_has_its_own_byte_entry_pin_and_receipt_budget() {
    use crate::ProjectLimits;
    let (a, revision) = asset(1, CONTENT);
    let b = asset(1, b"x");
    let (other, other_revision) = asset(2, CONTENT);
    for per_project in [
        ProjectLimits {
            total_bytes: revision.size,
            ..ProjectLimits::default()
        },
        ProjectLimits {
            entries: 1,
            ..ProjectLimits::default()
        },
        ProjectLimits {
            receipts: 1,
            ..ProjectLimits::default()
        },
    ] {
        let (_temp, path) = fixture();
        let cache = Cache::create(
            &path,
            Limits {
                per_project,
                ..Limits::default()
            },
        )
        .unwrap();
        fetch_bytes(&cache, a, revision, 1, CONTENT).await.unwrap();
        assert_eq!(
            fetch_bytes(&cache, b.0, b.1, 2, b"x").await,
            Err(Error::Quota)
        );
        fetch_bytes(&cache, other, other_revision, 1, CONTENT)
            .await
            .unwrap();
        let projects = cache.inspect().unwrap().projects;
        for id in [a, other] {
            let usage = &projects[&id.project];
            assert_eq!(
                (usage.bytes, usage.entries, usage.receipts),
                (revision.size, 1, 1)
            );
        }
    }

    let (_temp, path) = fixture();
    let cache = Cache::create(
        &path,
        Limits {
            per_project: ProjectLimits {
                pins: 1,
                ..ProjectLimits::default()
            },
            ..Limits::default()
        },
    )
    .unwrap();
    for id in [a, other] {
        fetch_bytes(&cache, id, revision, 1, CONTENT).await.unwrap();
        drop(
            cache
                .pin(id, EXECUTION, Exposure::Descriptor, op(2))
                .unwrap(),
        );
        assert_eq!(cache.inspect().unwrap().projects[&id.project].pins, 1);
    }
    assert_eq!(
        cache.pin(a, project(9), Exposure::Descriptor, op(3)).err(),
        Some(Error::Quota)
    );
}

#[tokio::test]
async fn pending_ids_consume_project_receipts_and_conflict_before_commit() {
    let (_temp, path) = fixture();
    let (first, r1) = asset(1, CONTENT);
    let (same_project, r2) = asset(1, b"x");
    let (other_project, r3) = asset(2, b"x");
    let limits = Limits {
        receipts: 3,
        per_project: crate::ProjectLimits {
            receipts: 2,
            concurrent_fetches: 1,
            ..crate::ProjectLimits::default()
        },
        ..Limits::default()
    };
    let cache = Cache::create(&path, limits).unwrap();
    let origin = PausedOrigin::new(CONTENT);
    let launch = |sequence| {
        let cache = cache.clone();
        let origin = origin.clone();
        tokio::spawn(async move {
            cache
                .fetch(first, r1, op(sequence), origin, &Cancellation::default())
                .await
        })
    };
    let first_waiter = launch(1);
    tokio::time::timeout(WAIT, origin.entered.notified())
        .await
        .unwrap();
    assert_eq!(
        fetch_bytes(&cache, same_project, r2, 1, b"x").await,
        Err(Error::OperationConflict)
    );
    assert_eq!(
        fetch_bytes(&cache, same_project, r2, 2, b"x").await,
        Err(Error::Quota)
    );
    let second_waiter = launch(2);
    participants(&cache, first, 2).await;
    assert_eq!(
        cache.inspect().unwrap().projects[&first.project].pending_receipts,
        2
    );
    fetch_bytes(&cache, other_project, r3, 1, b"x")
        .await
        .unwrap();
    assert_eq!(
        fetch_bytes(&cache, asset(3, b"x").0, r3, 1, b"x").await,
        Err(Error::Quota)
    );
    assert_eq!(
        tokio::time::timeout(WAIT, fetch_bytes(&cache, first, r1, 3, CONTENT))
            .await
            .unwrap(),
        Err(Error::Quota)
    );
    assert_eq!(cache.forget_project(first.project), Err(Error::Busy));
    origin.release.notify_one();
    first_waiter.await.unwrap().unwrap();
    second_waiter.await.unwrap().unwrap();
}

#[tokio::test]
async fn release_reservation_survives_reopen_and_floor_forgetting_requires_drain() {
    let (_temp, path) = fixture();
    let limits = Limits {
        receipts: 3,
        retirement_floors: 1,
        per_project: crate::ProjectLimits {
            receipts: 3,
            ..crate::ProjectLimits::default()
        },
        ..Limits::default()
    };
    let cache = Cache::create(&path, limits).unwrap();
    let (id, revision) = asset(1, CONTENT);
    let (other, other_revision) = asset(2, b"x");
    fetch_bytes(&cache, id, revision, 1, CONTENT).await.unwrap();
    drop(
        cache
            .pin(id, EXECUTION, Exposure::Descriptor, op(2))
            .unwrap(),
    );
    assert_eq!(cache.forget_project(id.project), Err(Error::Busy));
    cache.retire(other.project, op(5)).unwrap();
    assert_eq!(cache.retire(project(3), op(1)), Err(Error::Quota));
    assert_eq!(
        fetch_bytes(&cache, other, other_revision, 6, b"x").await,
        Err(Error::Quota)
    );
    drop(cache);
    let (cache, _) = Cache::open(&path, limits).unwrap();
    cache.unpin(id, EXECUTION, op(3)).unwrap();
    assert_eq!(cache.unpin(id, EXECUTION, op(3)), Ok(()));
    assert_eq!(cache.collect(id, op(4), &floors(1, &[])), Err(Error::Quota));
    assert_eq!(cache.retire(id.project, op(1)), Err(Error::Quota));
    assert_eq!(
        fetch_bytes(&cache, other, other_revision, 1, b"x").await,
        Err(Error::Retired)
    );
    // The test stands in for a durable daemon tombstone for project 2.
    cache.forget_project(other.project).unwrap();
    cache.retire(id.project, op(3)).unwrap();
    assert_eq!(cache.forget_project(id.project), Err(Error::Busy));
    cache.collect(id, op(4), &floors(1, &[])).unwrap();
    assert_eq!(cache.forget_project(id.project), Err(Error::Busy));
    cache.retire(id.project, op(4)).unwrap();
    cache.forget_project(id.project).unwrap();
    assert!(cache.inspect().unwrap().projects.is_empty());
    cache.retire(project(3), op(1)).unwrap();
}

#[tokio::test]
async fn verification_allows_another_project_to_finish_and_keeps_its_own_file_locked() {
    let (_temp, path) = fixture();
    let cache = Cache::create(&path, Limits::default()).unwrap();
    let (verifying, r1) = asset(1, CONTENT);
    let (other, r2) = asset(2, b"x");
    fetch_bytes(&cache, verifying, r1, 1, CONTENT)
        .await
        .unwrap();
    let (started, wait_for_start) = tokio::sync::oneshot::channel();
    let (resume, paused) = mpsc::channel();
    cache.at_point("verify-begin", move || {
        started.send(()).unwrap();
        paused.recv_timeout(WAIT).unwrap();
    });
    let clone = cache.clone();
    let scrub = tokio::task::spawn_blocking(move || clone.scrub(verifying));
    tokio::time::timeout(WAIT, wait_for_start)
        .await
        .unwrap()
        .unwrap();
    let clone = cache.clone();
    tokio::time::timeout(WAIT, async move {
        fetch_bytes(&clone, other, r2, 1, b"x").await.unwrap();
        tokio::task::spawn_blocking(move || {
            drop(
                clone
                    .pin(other, EXECUTION, Exposure::Descriptor, op(2))
                    .unwrap(),
            );
            clone.unpin(other, EXECUTION, op(3)).unwrap();
            assert_eq!(
                clone.collect(verifying, op(2), &floors(1, &[])),
                Err(Error::Pinned)
            );
        })
        .await
        .unwrap();
    })
    .await
    .unwrap();
    // A changed stamp after the descriptor was taken cannot be blessed.
    fs::write(path.join(verifying.name()), b"damaged").unwrap();
    resume.send(()).unwrap();
    assert_eq!(scrub.await.unwrap(), Err(Error::Busy));
    fs::write(path.join(verifying.name()), CONTENT).unwrap();
    cache.scrub(verifying).unwrap();
}

#[tokio::test]
async fn stage_is_read_back_after_flush() {
    let (_temp, path) = fixture();
    let cache = Cache::create(&path, Limits::default()).unwrap();
    let (id, revision) = asset(1, CONTENT);
    let root = path.clone();
    cache.at_point("fetch-flushed", move || {
        let stage = fs::read_dir(root)
            .unwrap()
            .map(Result::unwrap)
            .find(|entry| crate::disk::Disk::stage_nonce(&entry.file_name()).is_some())
            .unwrap();
        let mut bytes = CONTENT.to_vec();
        bytes[0] ^= 1;
        fs::write(stage.path(), bytes).unwrap();
    });
    assert_eq!(
        fetch_bytes(&cache, id, revision, 1, CONTENT).await,
        Err(Error::Corrupt)
    );
    assert!(!path.join(id.name()).exists());
    fetch_bytes(&cache, id, revision, 1, CONTENT).await.unwrap();
}

struct ExactWithoutEof(Arc<Notify>);

impl Origin for ExactWithoutEof {
    async fn open(&self, _: ImageId, _: Revision) -> Result<OriginStream, Error> {
        struct Reader(bool, Arc<Notify>);
        impl tokio::io::AsyncRead for Reader {
            fn poll_read(
                mut self: std::pin::Pin<&mut Self>,
                _: &mut std::task::Context<'_>,
                buf: &mut tokio::io::ReadBuf<'_>,
            ) -> std::task::Poll<std::io::Result<()>> {
                if self.0 {
                    self.1.notify_one();
                    return std::task::Poll::Pending;
                }
                self.0 = true;
                buf.put_slice(CONTENT);
                std::task::Poll::Ready(Ok(()))
            }
        }
        Ok(Box::new(Reader(false, self.0.clone())))
    }
}

#[tokio::test(start_paused = true)]
async fn origin_must_return_eof_after_the_last_byte() {
    let (_temp, path) = fixture();
    let limits = Limits {
        fetch_time: Duration::from_secs(10),
        ..Limits::default()
    };
    let cache = Cache::create(&path, limits).unwrap();
    let (id, revision) = asset(1, CONTENT);
    let entered = Arc::new(Notify::new());
    let origin = Arc::new(ExactWithoutEof(entered.clone()));
    let clone = cache.clone();
    let pending = tokio::spawn(async move {
        clone
            .fetch(id, revision, op(1), origin, &Cancellation::default())
            .await
    });
    let mut pending = pending;
    tokio::select! {
        () = entered.notified() => {}
        result = &mut pending => panic!("fetch completed without EOF: {result:?}"),
    }
    tokio::time::advance(limits.fetch_time).await;
    assert_eq!(pending.await.unwrap(), Err(Error::TimedOut));
    assert!(!path.join(id.name()).exists());
    fetch_bytes(&cache, id, revision, 1, CONTENT).await.unwrap();
}

#[tokio::test]
async fn moved_root_fences_unresolved_fetch_until_recovery() {
    let (_temp, path) = fixture();
    let cache = Cache::create(&path, Limits::default()).unwrap();
    let (id, revision) = asset(1, CONTENT);
    let origin = PausedOrigin::new(CONTENT);
    let clone = cache.clone();
    let source = origin.clone();
    let download = tokio::spawn(async move {
        clone
            .fetch(id, revision, op(1), source, &Cancellation::default())
            .await
    });
    tokio::time::timeout(WAIT, origin.entered.notified())
        .await
        .unwrap();
    let displaced = path.with_file_name("displaced");
    fs::rename(&path, &displaced).unwrap();
    origin.release.notify_one();
    assert_eq!(download.await.unwrap(), Err(Error::RecoveryRequired));
    fs::rename(displaced, &path).unwrap();
    assert_eq!(
        fetch_bytes(&cache, id, revision, 1, CONTENT).await,
        Err(Error::RecoveryRequired)
    );
    assert_eq!(
        cache.retire(id.project, op(1)),
        Err(Error::RecoveryRequired)
    );
    drop(cache);
    let (cache, _) = Cache::open(&path, Limits::default()).unwrap();
    fetch_bytes(&cache, id, revision, 1, CONTENT).await.unwrap();
}

#[tokio::test]
async fn publication_claim_orders_cancellation_at_the_watermark() {
    let (id, revision) = asset(1, CONTENT);
    for (point, result) in [
        ("fetch-claim", Err(Error::Cancelled)),
        ("publish-intent", Ok(())),
    ] {
        let (_temp, path) = fixture();
        let cache = Cache::create(&path, Limits::default()).unwrap();
        let cancellation = Cancellation::default();
        let cancel = cancellation.clone();
        cache.at_point(point, move || cancel.cancel());
        let origin = Arc::new(MemoryOrigin(BTreeMap::from([(id, CONTENT.to_vec())])));
        assert_eq!(
            cache
                .fetch(id, revision, op(1), origin, &cancellation)
                .await,
            result
        );
        assert_eq!(path.join(id.name()).exists(), result.is_ok());
        drop(cache);
        let (_cache, _) = Cache::open(&path, Limits::default()).unwrap();
        assert_eq!(path.join(id.name()).exists(), result.is_ok());
    }
}

type Fault = Box<dyn FnMut(&str) -> Result<(), Error>>;

thread_local! {
    static DISK_FAULT: RefCell<Option<Fault>> = RefCell::new(None);
}

pub(crate) fn disk_fault(point: &str) -> Result<(), Error> {
    DISK_FAULT.with(|inject| {
        inject
            .borrow_mut()
            .as_mut()
            .map_or(Ok(()), |inject| inject(point))
    })
}

fn with_disk_fault<T>(
    fault: impl FnMut(&str) -> Result<(), Error> + 'static,
    run: impl FnOnce() -> T,
) -> T {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            DISK_FAULT.with(|inject| inject.borrow_mut().take());
        }
    }
    DISK_FAULT.with(|inject| *inject.borrow_mut() = Some(Box::new(fault)));
    let _reset = Reset;
    run()
}

#[tokio::test]
async fn recovery_reclaims_abandoned_space_before_writing_and_can_spend_its_reserve() {
    let (_temp, path) = fixture();
    drop(Cache::create(&path, Limits::default()).unwrap());
    kill_at(&path, "fetch", "journal-pinned", 0);
    let mut first_attempt = true;
    let root = path.clone();
    let (cache, _) = with_disk_fault(
        move |point| {
            if point != "restore-checkpoint" {
                return Ok(());
            }
            assert_eq!(root.join(".images.reserve").exists(), first_attempt);
            if std::mem::take(&mut first_attempt) {
                Err(Error::DiskFull)
            } else {
                Ok(())
            }
        },
        || Cache::open(&path, Limits::default()).unwrap(),
    );
    assert!(path.join(".images.reserve").exists());
    drop(cache);

    let (_temp, path) = fixture();
    drop(Cache::create(&path, Limits::default()).unwrap());
    kill_at(&path, "fetch", "fetch-flushed", 0);
    let root = path.clone();
    let mut first_attempt = true;
    let (_cache, recovery) = with_disk_fault(
        move |point| {
            if point != "checkpoint-before-stage" {
                return Ok(());
            }
            assert!(!fs::read_dir(&root)
                .unwrap()
                .map(Result::unwrap)
                .any(|entry| crate::disk::Disk::stage_nonce(&entry.file_name()).is_some()));
            assert_eq!(root.join(".images.reserve").exists(), first_attempt);
            if std::mem::take(&mut first_attempt) {
                Err(Error::DiskFull)
            } else {
                Ok(())
            }
        },
        || Cache::open(&path, Limits::default()).unwrap(),
    );
    assert!(recovery
        .observations
        .iter()
        .any(|entry| entry.state == Classification::Staging));
    assert!(path.join(".images.reserve").exists());
}

fn full_while_reserved(path: PathBuf, step: &'static str) -> impl FnMut(&str) -> Result<(), Error> {
    move |point| {
        if point == step && path.join(".images.reserve").exists() {
            Err(Error::DiskFull)
        } else {
            Ok(())
        }
    }
}

#[tokio::test]
async fn collection_spends_and_restores_the_reserve() {
    for (step, during_intent) in [
        ("checkpoint-before-stage", true),
        ("checkpoint-write", true),
        ("checkpoint-write", false),
    ] {
        let (_temp, path) = fixture();
        let cache = Cache::create(&path, Limits::default()).unwrap();
        let (id, revision) = asset(1, CONTENT);
        fetch_bytes(&cache, id, revision, 1, CONTENT).await.unwrap();
        // Install the floor first so the fault hits the deletion intent.
        let floor = floors(1, &[]);
        let (missing, _) = asset(2, CONTENT);
        assert_eq!(cache.collect(missing, op(2), &floor), Err(Error::Missing));
        let root = path.clone();
        let mut fault = full_while_reserved(root.clone(), step);
        with_disk_fault(
            move |point| {
                if root.join(id.name()).exists() == during_intent {
                    fault(point)
                } else {
                    Ok(())
                }
            },
            || cache.collect(id, op(4), &floor).unwrap(),
        );
        assert!(!path.join(id.name()).exists());
        assert!(path.join(".images.reserve").exists());
    }
}

#[tokio::test]
async fn degraded_open_refuses_fetch_until_collection_restores_the_reserve() {
    let (_temp, path) = fixture();
    let cache = Cache::create(&path, Limits::default()).unwrap();
    let (id, revision) = asset(1, CONTENT);
    fetch_bytes(&cache, id, revision, 1, CONTENT).await.unwrap();
    drop(
        cache
            .pin(id, EXECUTION, Exposure::Descriptor, op(2))
            .unwrap(),
    );
    let root = path.clone();
    with_disk_fault(
        move |point| {
            if point == "reserve-allocate"
                || (point == "checkpoint-write" && root.join(".images.reserve").exists())
            {
                return Err(Error::DiskFull);
            }
            Ok(())
        },
        || cache.unpin(id, EXECUTION, op(3)).unwrap(),
    );
    assert!(!path.join(".images.reserve").exists());
    drop(cache);

    let root = path.clone();
    let (cache, _) = with_disk_fault(
        move |point| {
            if point == "reserve-allocate" && root.join(id.name()).exists() {
                return Err(Error::DiskFull);
            }
            Ok(())
        },
        || Cache::open(&path, Limits::default()).unwrap(),
    );
    assert!(!path.join(".images.reserve").exists());
    let (new_id, new_revision) = asset(2, CONTENT);
    let origin = Arc::new(MemoryOrigin(BTreeMap::new()));
    let mut attempted = false;
    with_disk_fault(
        move |point| {
            assert_eq!(point, "reserve-allocate");
            assert!(!std::mem::replace(&mut attempted, true));
            Err(Error::DiskFull)
        },
        || {
            assert_eq!(
                cache.test_fetch_admission(new_id, new_revision, op(1), origin),
                Err(Error::DiskFull)
            )
        },
    );
    let root = path.clone();
    with_disk_fault(
        move |point| {
            if point == "reserve-allocate" && root.join(id.name()).exists() {
                return Err(Error::DiskFull);
            }
            Ok(())
        },
        || cache.collect(id, op(4), &floors(1, &[])).unwrap(),
    );
    assert!(path.join(".images.reserve").exists());
    fetch_bytes(&cache, new_id, new_revision, 1, CONTENT)
        .await
        .unwrap();
}

#[tokio::test]
async fn degraded_fetch_restores_the_reserve_when_space_returns() {
    let (_temp, path) = fixture();
    drop(Cache::create(&path, Limits::default()).unwrap());
    let reserve = path.join(".images.reserve");
    fs::remove_file(&reserve).unwrap();
    let (cache, _) = with_disk_fault(
        |point| {
            assert_eq!(point, "reserve-allocate");
            Err(Error::DiskFull)
        },
        || Cache::open(&path, Limits::default()).unwrap(),
    );
    assert!(!reserve.exists());
    let (id, revision) = asset(1, CONTENT);
    fetch_bytes(&cache, id, revision, 1, CONTENT).await.unwrap();
    assert!(reserve.exists());
}

#[tokio::test]
async fn reopen_reports_disk_full_when_recovery_publish_cannot_allocate() {
    let (_temp, path) = fixture();
    drop(Cache::create(&path, Limits::default()).unwrap());
    kill_at(&path, "fetch", "blob-renamed", 0);
    let reserve = path.join(".images.reserve");
    fs::remove_file(&reserve).unwrap();
    let mut attempted = false;
    let result = with_disk_fault(
        move |point| {
            assert_eq!(point, "checkpoint-before-stage");
            assert!(!std::mem::replace(&mut attempted, true));
            Err(Error::DiskFull)
        },
        || Cache::open(&path, Limits::default()),
    );
    assert!(matches!(result, Err(Error::DiskFull)));
    assert!(!reserve.exists());
    let (cache, _) = Cache::open(&path, Limits::default()).unwrap();
    let (id, _) = asset(1, CONTENT);
    assert_eq!(classification(&cache, id), Some(Classification::Unverified));
    drop(
        cache
            .pin(id, EXECUTION, Exposure::Descriptor, op(2))
            .unwrap(),
    );
    assert!(reserve.exists());
}

#[tokio::test]
async fn unmarked_reserve_stage_is_reclaimed_on_open_collect_and_unpin() {
    let (_temp, path) = fixture();
    let cache = Cache::create(&path, Limits::default()).unwrap();
    let (id, revision) = asset(1, CONTENT);
    fetch_bytes(&cache, id, revision, 1, CONTENT).await.unwrap();
    drop(
        cache
            .pin(id, EXECUTION, Exposure::Descriptor, op(2))
            .unwrap(),
    );
    drop(cache);

    let mut marker = [0; 4096];
    let len = rustix::fs::fgetxattr(
        fs::File::open(&path).unwrap(),
        "user.canaveral.image-root-v1",
        &mut marker[..],
    )
    .unwrap();
    let mark: serde_json::Value = serde_json::from_slice(&marker[..len]).unwrap();
    let root = mark["root"].as_str().unwrap().parse().unwrap();
    let stage = path.join(crate::disk::stage_name(root));
    let reserve = path.join(".images.reserve");
    let plant_stage = || {
        fs::remove_file(&reserve).unwrap();
        fs::File::create(&stage).unwrap();
        fs::set_permissions(&stage, fs::Permissions::from_mode(0o600)).unwrap();
    };
    let assert_restored = || {
        assert!(reserve.exists());
        assert!(!stage.exists());
    };

    plant_stage();
    let (cache, _) = Cache::open(&path, Limits::default()).unwrap();
    assert_restored();
    plant_stage();
    cache.unpin(id, EXECUTION, op(3)).unwrap();
    assert_restored();
    plant_stage();
    cache.collect(id, op(4), &floors(1, &[])).unwrap();
    assert_restored();
}

#[tokio::test]
async fn collection_recovers_after_crashes_while_spending_or_restoring_the_reserve() {
    for (point, present) in [
        ("owned-unlinked", true),
        ("reserve-released", true),
        ("reserve-created", false),
        ("reserve-staged", false),
        ("reserve-renamed", false),
    ] {
        let (_temp, path) = fixture();
        let cache = Cache::create(&path, Limits::default()).unwrap();
        let (id, revision) = asset(1, CONTENT);
        fetch_bytes(&cache, id, revision, 1, CONTENT).await.unwrap();
        let floor = floors(1, &[]);
        let (missing, _) = asset(2, CONTENT);
        assert_eq!(cache.collect(missing, op(2), &floor), Err(Error::Missing));
        drop(cache);
        kill_at(&path, "collect-full", point, 0);
        let (cache, _) = Cache::open(&path, Limits::default()).unwrap();
        assert_eq!(path.join(id.name()).exists(), present);
        assert!(path.join(".images.reserve").exists());
        cache.collect(id, op(4), &floor).unwrap();
        assert!(!path.join(id.name()).exists());
    }
}

#[tokio::test]
async fn collection_does_not_spend_its_reserve_on_flush_failure() {
    let (_temp, path) = fixture();
    let cache = Cache::create(&path, Limits::default()).unwrap();
    let (id, revision) = asset(1, CONTENT);
    fetch_bytes(&cache, id, revision, 1, CONTENT).await.unwrap();
    let root = path.clone();
    let mut attempted = false;
    assert_eq!(
        with_disk_fault(
            move |point| {
                if point == "checkpoint-stage-flush" {
                    assert!(!std::mem::replace(&mut attempted, true));
                    assert!(root.join(".images.reserve").exists());
                    return Err(Error::DiskFull);
                }
                Ok(())
            },
            || cache.collect(id, op(4), &floors(1, &[])),
        ),
        Err(Error::DiskFull)
    );
    assert!(path.join(".images.reserve").exists());
    assert!(path.join(id.name()).exists());
}

#[tokio::test]
async fn watermark_flush_failure_fences_before_checkpoint_rename() {
    let (_temp, path) = fixture();
    let cache = Cache::create(&path, Limits::default()).unwrap();
    let checkpoint = path.join(".images");
    let before = fs::read(&checkpoint).unwrap();
    assert_eq!(
        with_disk_fault(
            |point| if point == "watermark-flush" {
                Err(Error::DiskFull)
            } else {
                Ok(())
            },
            || cache.retire(project(81), op(1))
        ),
        Err(Error::RecoveryRequired)
    );
    assert_eq!(fs::read(checkpoint).unwrap(), before);
    assert_eq!(cache.inspect(), Err(Error::RecoveryRequired));
    drop(cache);
    let (_, recovery) = Cache::open(&path, Limits::default()).unwrap();
    assert_eq!(recovery.projects[&project(81)].retired_through, Some(op(1)));
}

#[test]
fn initialization_resumes_owned_cuts_and_refuses_a_foreign_lock() {
    for point in [
        "create-marked",
        "create-lock",
        "journal-staged",
        "journal-pinned",
        "journal-renamed",
        "journal-durable",
        "create-completed",
    ] {
        let (_temp, path) = fixture();
        kill_at(&path, "create", point, 0);
        if point == "create-lock" {
            drop(Cache::create(&path, Limits::default()).unwrap());
        }
        let (_, inventory) = Cache::open(&path, Limits::default()).unwrap();
        assert!(inventory.observations.is_empty());
    }
    let (_temp, path) = fixture();
    let foreign = path.join(".images.lock");
    fs::write(&foreign, b"foreign").unwrap();
    assert!(matches!(
        Cache::create(&path, Limits::default()),
        Err(Error::PrivateRoot)
    ));
    assert!(matches!(
        Cache::open(&path, Limits::default()),
        Err(Error::JournalBehind)
    ));
    assert_eq!(fs::read(foreign).unwrap(), b"foreign");

    let (_temp, path) = fixture();
    drop(Cache::create(&path, Limits::default()).unwrap());
    let dir = fs::File::open(&path).unwrap();
    rustix::fs::fremovexattr(&dir, "user.canaveral.image-root-v1").unwrap();
    for remove_checkpoint in [false, true] {
        if remove_checkpoint {
            fs::remove_file(path.join(".images")).unwrap();
        }
        assert!(matches!(
            Cache::open(&path, Limits::default()),
            Err(Error::JournalBehind)
        ));
        assert!(matches!(
            Cache::create(&path, Limits::default()),
            Err(Error::JournalBehind)
        ));
    }
}

#[tokio::test]
async fn quarantine_and_repair_recover_each_intent_and_effect_cut() {
    let (id, revision) = asset(1, CONTENT);
    for (action, point, repaired) in [
        ("quarantine", "journal-pinned", false),
        ("quarantine", "quarantine-intent", false),
        ("quarantine", "quarantine-renamed", false),
        ("quarantine", "quarantine-directory-synced", false),
        ("repair", "fetch-intent", false),
        ("repair", "repair-unlinked", false),
        ("repair", "fetch-stage", false),
        ("repair", "publish-intent", true),
        ("repair", "blob-renamed", true),
        ("repair", "publish-complete", true),
    ] {
        eprintln!("{action} {point}");
        let (_temp, path) = fixture();
        let cache = Cache::create(&path, Limits::default()).unwrap();
        fetch_bytes(&cache, id, revision, 1, CONTENT).await.unwrap();
        fs::write(path.join(id.name()), b"damaged").unwrap();
        if action == "repair" {
            assert_eq!(cache.scrub(id), Err(Error::Corrupt));
        } else {
            // A recorded path consumer survives even if its descriptor did not.
            cache.assume_current_stamp(id);
            drop(cache.pin(id, EXECUTION, Exposure::Path, op(2)).unwrap());
        }
        drop(cache);
        kill_at(&path, action, point, 0);
        let (cache, recovery) = Cache::open(&path, Limits::default()).unwrap();
        assert_eq!(path.join(id.name()).exists(), repaired);
        let entry = recovery
            .observations
            .iter()
            .find(|entry| entry.image == Some(id))
            .unwrap();
        if repaired {
            assert_eq!(entry.state, Classification::Unverified);
        } else {
            assert_eq!(entry.state, Classification::Quarantined);
        }
        if action == "quarantine" {
            assert_eq!(entry.pins.iter().copied().collect::<Vec<_>>(), [EXECUTION]);
            assert_eq!(
                fetch_bytes(&cache, id, revision, 5, CONTENT).await,
                Err(Error::Pinned)
            );
            cache.unpin(id, EXECUTION, op(3)).unwrap();
        }
        fetch_bytes(&cache, id, revision, 5, CONTENT).await.unwrap();
        assert_eq!(fs::read(path.join(id.name())).unwrap(), CONTENT);
    }
}

#[tokio::test]
async fn quarantine_collision_never_replaces_a_foreign_file() {
    let (_temp, path) = fixture();
    let cache = Cache::create(&path, Limits::default()).unwrap();
    let (id, revision) = asset(1, CONTENT);
    fetch_bytes(&cache, id, revision, 1, CONTENT).await.unwrap();
    fs::write(path.join(id.name()), b"damaged").unwrap();
    let root = path.clone();
    let found = Arc::new(std::sync::OnceLock::new());
    let saved = found.clone();
    assert_eq!(
        with_disk_fault(
            move |point| {
                if point != "quarantine-before-rename" {
                    return Ok(());
                }
                let journal =
                    crate::journal::Journal::decode(&fs::read(root.join(".images")).unwrap())
                        .unwrap();
                let name = root.join(journal.entries[0].name());
                fs::write(&name, b"foreign").unwrap();
                saved.set(name).unwrap();
                Ok(())
            },
            || cache.scrub(id)
        ),
        Err(Error::RecoveryRequired)
    );
    let collision = found.get().unwrap();
    assert_eq!(fs::read(collision).unwrap(), b"foreign");
    assert_eq!(cache.inspect(), Err(Error::RecoveryRequired));
    drop(cache);
    fs::remove_file(collision).unwrap();
    let (cache, _) = Cache::open(&path, Limits::default()).unwrap();
    assert_eq!(
        classification(&cache, id),
        Some(Classification::Quarantined)
    );
    assert!(!path.join(id.name()).exists());
}

#[tokio::test]
async fn recovery_hashes_a_ready_stage_again_before_publishing_it() {
    let (_temp, path) = fixture();
    drop(Cache::create(&path, Limits::default()).unwrap());
    kill_at(&path, "fetch", "publish-intent", 0);
    let journal =
        crate::journal::Journal::decode(&fs::read(path.join(".images")).unwrap()).unwrap();
    let stage = crate::disk::stage_name(journal.downloads[0].stage);
    let mut bytes = CONTENT.to_vec();
    bytes[0] ^= 1;
    fs::write(path.join(stage), bytes).unwrap();
    let (cache, _) = Cache::open(&path, Limits::default()).unwrap();
    let (id, revision) = asset(1, CONTENT);
    assert!(!path.join(id.name()).exists());
    fetch_bytes(&cache, id, revision, 1, CONTENT).await.unwrap();
    assert_eq!(fs::read(path.join(id.name())).unwrap(), CONTENT);
}

#[test]
fn checkpoint_limit_is_inclusive_and_staging_nonce_is_bound_to_its_name() {
    use crate::disk::{stage_name, Disk, CHECKPOINT_BYTES};
    let (_temp, path) = fixture();
    drop(Cache::create(&path, Limits::default()).unwrap());
    let (disk, mark) = Disk::acquire(&path, false).unwrap();
    let mut checkpoint = crate::journal::Journal::default().encode().unwrap();
    checkpoint.resize(CHECKPOINT_BYTES, b' ');
    let mark = disk.publish(mark, &checkpoint, false, || true).unwrap();
    assert_eq!(
        disk.checkpoint(mark, false).unwrap().len(),
        CHECKPOINT_BYTES
    );
    checkpoint.push(b' ');
    assert_eq!(
        disk.publish(Some(mark), &checkpoint, false, || true),
        Err(Error::Quota)
    );
    let original = project(22);
    let impostor = stage_name(project(23));
    drop(disk.make_stage(original).unwrap());
    fs::rename(path.join(stage_name(original)), path.join(&impostor)).unwrap();
    drop(disk);
    let (_, recovered) = Cache::open(&path, Limits::default()).unwrap();
    assert!(recovered.observations.iter().any(|entry| {
        entry.name == impostor.as_str() && entry.state == Classification::Unowned
    }));
    assert!(path.join(impostor).exists());
}

#[tokio::test]
async fn checkpoint_and_watermark_reject_unknown_nested_fields() {
    let (_temp, path) = fixture();
    let cache = Cache::create(&path, Limits::default()).unwrap();
    let (id, revision) = asset(1, CONTENT);
    fetch_bytes(&cache, id, revision, 1, CONTENT).await.unwrap();
    let bytes = fs::read(path.join(".images")).unwrap();
    let checkpoint: serde_json::Value = serde_json::from_slice(&bytes[8..]).unwrap();
    for pointer in [
        "/entries/0",
        "/entries/0/id",
        "/entries/0/revision",
        "/entries/0/binding",
        "/entries/0/binding/file",
    ] {
        let mut tampered = checkpoint.clone();
        tampered.pointer_mut(pointer).unwrap()["future"] = true.into();
        let mut bytes = b"CNVIMG02".to_vec();
        serde_json::to_writer(&mut bytes, &tampered).unwrap();
        assert!(
            matches!(crate::journal::Journal::decode(&bytes), Err(Error::Journal)),
            "{pointer}"
        );
    }
    drop(cache);
    let dir = fs::File::open(&path).unwrap();
    let tag = "user.canaveral.image-root-v1";
    let mut marker = [0; 4096];
    let len = rustix::fs::fgetxattr(&dir, tag, &mut marker[..]).unwrap();
    let value: serde_json::Value = serde_json::from_slice(&marker[..len]).unwrap();
    for pointer in ["", "/directory", "/lock"] {
        let mut tampered = value.clone();
        tampered.pointer_mut(pointer).unwrap()["future"] = true.into();
        rustix::fs::fsetxattr(
            &dir,
            tag,
            &serde_json::to_vec(&tampered).unwrap(),
            rustix::fs::XattrFlags::REPLACE,
        )
        .unwrap();
        assert!(
            matches!(Cache::open(&path, Limits::default()), Err(Error::Journal)),
            "{pointer}"
        );
    }
    rustix::fs::fsetxattr(&dir, tag, &marker[..len], rustix::fs::XattrFlags::REPLACE).unwrap();
    let (disk, mark) = crate::disk::Disk::acquire(&path, false).unwrap();
    let mut prior = b"CNVIMG01".to_vec();
    prior.extend_from_slice(&crate::journal::Journal::default().encode().unwrap()[8..]);
    disk.publish(mark, &prior, false, || true).unwrap();
    drop(disk);
    assert!(matches!(
        Cache::open(&path, Limits::default()),
        Err(Error::Journal)
    ));
    assert_eq!(fs::read(path.join(".images")).unwrap(), prior);
}

#[tokio::test]
async fn dropping_a_fetch_during_waiter_handoff_cancels_publication() {
    let (_temp, path) = fixture();
    let cache = Cache::create(&path, Limits::default()).unwrap();
    let (id, revision) = asset(1, CONTENT);
    let origin = PausedOrigin::new(CONTENT);
    let (begun, wait_for_begin) = tokio::sync::oneshot::channel();
    let (resume, paused) = mpsc::channel();
    cache.at_point("fetch-waiter", move || {
        begun.send(()).unwrap();
        paused.recv_timeout(WAIT).unwrap();
    });
    let clone = cache.clone();
    let source = origin.clone();
    let pending = tokio::spawn(async move {
        clone
            .fetch(id, revision, op(1), source, &Cancellation::default())
            .await
    });
    tokio::time::timeout(WAIT, wait_for_begin)
        .await
        .unwrap()
        .unwrap();
    pending.abort();
    assert!(pending.await.unwrap_err().is_cancelled());
    origin.release.notify_one();
    // Finalization runs while the blocking admission task is still holding
    // its result. A dropped caller must already have cancelled the flight.
    tokio::time::timeout(WAIT, async {
        while cache.participants(id) != 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    resume.send(()).unwrap();
    assert!(!path.join(id.name()).exists());
    fetch_bytes(&cache, id, revision, 1, CONTENT).await.unwrap();
}
