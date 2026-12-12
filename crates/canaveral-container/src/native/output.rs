use crate::{output::Ring, Error, Execution, MemberOutput};
use std::{
    collections::BTreeMap,
    fs::{self, DirBuilder},
    os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{net::unix::pipe, sync::oneshot, task::JoinHandle};

const MAX_ACTIVE_MEMBERS: usize = 64;
type Rings = Arc<Mutex<[Ring; 2]>>;
type Key = (Execution, String);

/// A clone exposes only snapshots and never acquires the runtime lock.
#[derive(Clone, Default)]
pub struct OutputReader(Arc<Mutex<BTreeMap<Key, Rings>>>);

impl OutputReader {
    pub fn snapshot(&self, execution: Execution) -> Vec<MemberOutput> {
        let rings: Vec<_> = self
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .filter(|((owner, _), _)| *owner == execution)
            .map(|((_, name), rings)| (name.clone(), Arc::clone(rings)))
            .collect();
        Self::render(rings)
    }

    /// Take the stopped execution's rings before attempting container removal.
    pub fn take(&self, execution: Execution) -> Vec<MemberOutput> {
        let mut all = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let keys: Vec<_> = all
            .keys()
            .filter(|(owner, _)| *owner == execution)
            .cloned()
            .collect();
        let rings = keys
            .into_iter()
            .filter_map(|key| all.remove(&key).map(|rings| (key.1, rings)))
            .collect();
        drop(all);
        Self::render(rings)
    }

    fn render(rings: Vec<(String, Rings)>) -> Vec<MemberOutput> {
        rings
            .into_iter()
            .map(|(member, rings)| {
                let rings = rings.lock().unwrap_or_else(|e| e.into_inner());
                MemberOutput {
                    member,
                    stdout: rings[0].snapshot(),
                    stderr: rings[1].snapshot(),
                }
            })
            .collect()
    }
}

pub(super) struct Collector {
    directory: PathBuf,
    reader: OutputReader,
    tasks: Mutex<BTreeMap<Key, Capture>>,
    drain: tokio::runtime::Runtime,
}

struct Capture {
    rings: Rings,
    paths: [PathBuf; 2],
    stop: Option<oneshot::Sender<()>>,
    drain: JoinHandle<()>,
}

impl Drop for Capture {
    fn drop(&mut self) {
        self.drain.abort();
        for path in &self.paths {
            let _ = fs::remove_file(path);
        }
    }
}

impl Collector {
    pub(super) fn open(root: &Path) -> Result<Self, Error> {
        let directory = root.join("stdio");
        if let Err(error) = DirBuilder::new().mode(0o700).create(&directory) {
            if error.kind() != std::io::ErrorKind::AlreadyExists {
                return Err(error.into());
            }
        }
        let metadata = fs::symlink_metadata(&directory)?;
        if !metadata.is_dir()
            || metadata.uid() != rustix::process::geteuid().as_raw()
            || metadata.mode() & 0o7777 != 0o700
        {
            return Err(Error::PrivateDirectory);
        }
        let directory = directory.canonicalize()?;
        // A prior worker's pipes can survive a crash, but hold no persistent data.
        for entry in fs::read_dir(&directory)? {
            let entry = entry?;
            if !entry.file_type()?.is_fifo() {
                return Err(Error::PrivateDirectory);
            }
            fs::remove_file(entry.path())?;
        }
        Ok(Self {
            directory,
            reader: OutputReader::default(),
            tasks: Mutex::default(),
            drain: tokio::runtime::Builder::new_multi_thread()
                .worker_threads(1)
                .enable_all()
                .build()?,
        })
    }

    pub(super) fn reader(&self) -> OutputReader {
        self.reader.clone()
    }

    pub(super) fn open_member(
        &self,
        execution: Execution,
        name: &str,
        id: &str,
    ) -> Option<[String; 2]> {
        let mut tasks = self.tasks.lock().ok()?;
        let key = (execution, name.to_owned());
        if let Some(capture) = tasks.get(&key) {
            return Some(
                capture
                    .paths
                    .clone()
                    .map(|path| path.to_string_lossy().into_owned()),
            );
        }
        let mut readers = self.reader.0.lock().ok()?;
        if readers.len() >= MAX_ACTIVE_MEMBERS && !readers.contains_key(&key) {
            return None;
        }
        let paths =
            ["stdout", "stderr"].map(|stream| self.directory.join(format!("{id}.{stream}")));
        let names = [paths[0].to_str()?.to_owned(), paths[1].to_str()?.to_owned()];
        // The shim parses stdout as a URI before opening both original paths.
        // Fall back to NullIO when a path would require URI escaping.
        if names.iter().any(|name| {
            name.bytes()
                .any(|byte| byte == b'%' || byte.is_ascii_control())
        }) {
            return None;
        }
        let endpoints = (|| {
            let _runtime = self.drain.enter();
            Some([open_pipe(&paths[0]).ok()?, open_pipe(&paths[1]).ok()?])
        })();
        let Some(endpoints) = endpoints else {
            for path in &paths {
                let _ = fs::remove_file(path);
            }
            return None;
        };
        let rings = Rings::default();
        readers.insert(key.clone(), Arc::clone(&rings));
        let (stop, ending) = oneshot::channel();
        let drain = self.drain.spawn(drain(
            endpoints,
            Arc::clone(&rings),
            ending,
            pipe::Receiver::try_read,
        ));
        tasks.insert(
            key,
            Capture {
                rings,
                paths,
                stop: Some(stop),
                drain,
            },
        );
        Some(names)
    }

    pub(super) async fn finish(&self, execution: Execution, name: &str) {
        let capture = self
            .tasks
            .lock()
            .ok()
            .and_then(|mut tasks| tasks.remove(&(execution, name.to_owned())));
        if let Some(mut capture) = capture {
            if let Some(stop) = capture.stop.take() {
                let _ = stop.send(());
            }
            if !matches!(
                tokio::time::timeout(Duration::from_millis(100), &mut capture.drain).await,
                Ok(Ok(()))
            ) {
                capture.drain.abort();
                for ring in capture
                    .rings
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .iter_mut()
                {
                    ring.mark_truncated();
                }
            }
        }
    }

    pub(super) fn discard(&self, execution: Execution) {
        if let Ok(mut rings) = self.reader.0.lock() {
            rings.retain(|(owner, _), _| *owner != execution);
        }
    }
}

pub(super) fn task_streams(
    paths: Option<[String; 2]>,
    on_unavailable: impl FnOnce(),
) -> [String; 2] {
    paths.unwrap_or_else(|| {
        on_unavailable();
        // Empty stdio selects go-runc's NullIO, which opens /dev/null
        // read-only. Explicit paths make the shim open its sink for writing.
        ["/dev/null".into(), "/dev/null".into()]
    })
}

fn open_pipe(path: &Path) -> std::io::Result<pipe::Receiver> {
    rustix::fs::mkfifoat(
        rustix::fs::CWD,
        path,
        rustix::fs::Mode::RUSR | rustix::fs::Mode::WUSR,
    )?;
    // The local write end keeps an idle stream open until the shim opens it.
    pipe::OpenOptions::new()
        .read_write(true)
        .open_receiver(path)
}

async fn drain(
    [stdout, stderr]: [pipe::Receiver; 2],
    rings: Rings,
    mut ending: oneshot::Receiver<()>,
    read: impl Fn(&pipe::Receiver, &mut [u8]) -> std::io::Result<usize>,
) {
    let append = |index: usize, bytes: &[u8]| {
        if let Ok(mut rings) = rings.lock() {
            rings[index].push(bytes);
        }
    };
    let mut out = [0; 8192];
    let mut err = [0; 8192];
    let mut capture = true;
    loop {
        tokio::select! {
            biased;
            _ = &mut ending => break,
            value = async {
                if capture {
                    tokio::select! {
                        ready = stdout.readable() => ready.and_then(|_| read(&stdout, &mut out)).map(|n| (0, n)),
                        ready = stderr.readable() => ready.and_then(|_| read(&stderr, &mut err)).map(|n| (1, n)),
                    }
                } else {
                    // Tokio's readiness or read path failed. Keep the FIFO readers
                    // open and discard via nonblocking syscalls until task deletion.
                    let stdout = rustix::io::read(&stdout, &mut out);
                    let stderr = rustix::io::read(&stderr, &mut err);
                    if !stdout.is_ok_and(|n| n > 0) && !stderr.is_ok_and(|n| n > 0) {
                        tokio::time::sleep(Duration::from_millis(2)).await;
                    }
                    Ok((0, 0))
                }
            } => {
                match value {
                    Ok((index, n)) if capture => append(index, if index == 0 { &out[..n] } else { &err[..n] }),
                    Err(error) if error.kind() != std::io::ErrorKind::WouldBlock => {
                        eprintln!("condition=host_executor_output_drain_discarding");
                        if let Ok(mut rings) = rings.lock() {
                            for ring in rings.iter_mut() {
                                ring.mark_truncated();
                            }
                        }
                        capture = false;
                    }
                    _ => {}
                }
            }
        }
        tokio::task::yield_now().await;
    }
    // Called after the shim has deleted the task. Bypass readiness caching to
    // drain the final queued bytes, with a bound even if a writer lingered.
    for (index, pipe) in [&stdout, &stderr].into_iter().enumerate() {
        for _ in 0..128 {
            match rustix::io::read(pipe, &mut out) {
                Ok(n) if n != 0 => {
                    if capture {
                        append(index, &out[..n]);
                    }
                }
                _ => break,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncWriteExt;

    #[test]
    fn unavailable_capture_gives_the_shim_writable_sinks() {
        use rustix::fs::{open, Mode, OFlags};
        let reported = std::cell::Cell::new(false);
        let paths = task_streams(None, || reported.set(true));
        assert!(reported.get());
        assert_eq!(paths, ["/dev/null", "/dev/null"]);
        // Match containerd's open flags for a non-FIFO output destination.
        let sink = open(&paths[0], OFlags::WRONLY | OFlags::APPEND, Mode::empty()).unwrap();
        assert_eq!(rustix::io::write(&sink, b"discard").unwrap(), 7);
    }

    #[tokio::test]
    async fn fifo_keeps_draining_after_capture_read_fails() {
        use rustix::fs::{open, Mode, OFlags};
        use std::sync::atomic::{AtomicBool, Ordering};

        let directory = tempfile::tempdir().unwrap();
        let paths = ["stdout", "stderr"].map(|name| directory.path().join(name));
        let pipes = paths.each_ref().map(|path| open_pipe(path).unwrap());
        // The shim opens the write end first, then holds an additional read
        // end. NONBLOCK makes a missing executor reader fail with ENXIO
        // instead of hanging the test at the writer open.
        let [mut stdout, mut stderr] = paths.each_ref().map(|path| {
            let writer = open(path, OFlags::WRONLY | OFlags::NONBLOCK, Mode::empty()).unwrap();
            pipe::Sender::from_owned_fd(writer).unwrap()
        });
        let _shim_readers = paths
            .each_ref()
            .map(|path| open(path, OFlags::RDONLY, Mode::empty()).unwrap());
        let rings = Rings::default();
        let fault = Arc::new(AtomicBool::new(false));
        let (stop, ending) = oneshot::channel();
        let handle = tokio::spawn(drain(pipes, rings.clone(), ending, {
            let fault = fault.clone();
            move |pipe, buf| {
                if fault.load(Ordering::Acquire) {
                    Err(std::io::ErrorKind::Other.into())
                } else {
                    pipe.try_read(buf)
                }
            }
        }));
        tokio::time::timeout(Duration::from_secs(5), async {
            stdout.write_all(b"stdout before fault").await.unwrap();
            stderr.write_all(b"stderr before fault").await.unwrap();
            loop {
                let ready = rings
                    .lock()
                    .unwrap()
                    .iter()
                    .all(|ring| !ring.snapshot().text.is_empty());
                if ready {
                    break;
                }
                tokio::task::yield_now().await;
            }
            fault.store(true, Ordering::Release);
            let bytes = vec![b'x'; 512 * 1024];
            let (out, err) = tokio::join!(stdout.write_all(&bytes), stderr.write_all(&bytes));
            out.unwrap();
            err.unwrap();
        })
        .await
        .expect("FIFO stopped draining while the shim's writers were open");
        stop.send(()).unwrap();
        handle.await.unwrap();
        let rings = rings.lock().unwrap();
        for (ring, expected) in rings
            .iter()
            .zip(["stdout before fault", "stderr before fault"])
        {
            let tail = ring.snapshot();
            assert!(tail.truncated);
            assert_eq!(tail.text, expected);
        }
    }

    #[test]
    fn stopped_rings_release_capacity_before_destroy() {
        use std::num::NonZeroU64;
        let temp = tempfile::tempdir().unwrap();
        let collector = Collector::open(temp.path()).unwrap();
        let id = uuid::Uuid::from_u128(1).try_into().unwrap();
        let execution = Execution {
            organisation: id,
            workload: id,
            permit: id,
            slot: 0,
            generation: NonZeroU64::MIN,
            node_incarnation: NonZeroU64::MIN,
        };
        let mut members = Vec::new();
        for i in 0..MAX_ACTIVE_MEMBERS {
            let member = format!("member-{i}");
            assert!(collector.open_member(execution, &member, &member).is_some());
            members.push(member);
        }
        let other = Execution {
            slot: 1,
            ..execution
        };
        assert!(collector.open_member(other, "extra", "extra").is_none());
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        for member in members {
            runtime.block_on(collector.finish(execution, &member));
        }
        assert_eq!(collector.reader().take(execution).len(), MAX_ACTIVE_MEMBERS);
        assert!(collector.open_member(other, "extra", "extra").is_some());
    }
}
