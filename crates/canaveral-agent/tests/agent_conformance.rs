#![cfg(any(target_os = "linux", target_os = "macos"))]

use canaveral_agent::{Agent, Shared, StartError};
use canaveral_agent_protocol::{self as wire, Binding, Fault, Message, Session, Side};
use canaveral_capability::{
    conformance::{self, Harness},
    *,
};
use std::path::Path as OsPath;
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use tokio::task::JoinHandle;
use uuid::Uuid;

const OBSERVE: Duration = Duration::from_secs(30);
/// The shipped executable, which verifies the workspace mount root.
const AGENT: &str = env!("CARGO_BIN_EXE_canaveral-agent");
/// The test-only executable on an unverified workspace, for running the
/// suites against temporary directories.
const UNVERIFIED_AGENT: &str = env!("CARGO_BIN_EXE_canaveral-agent-unverified-test");

fn binding() -> Binding {
    Binding {
        target: Uuid::from_u128(1),
        generation: 1,
        session: Uuid::from_u128(2),
    }
}

fn identity() -> (u32, u32) {
    (
        rustix::process::getuid().as_raw(),
        rustix::process::getgid().as_raw(),
    )
}

fn workspace() -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix("canaveral-agent-")
        .tempdir_in(env!("CARGO_MANIFEST_DIR"))
        .unwrap()
}

struct Client<R, W> {
    reader: R,
    writer: W,
    session: Session,
    advertisement: Advertisement,
    last: u64,
}

impl<R: AsyncRead + Unpin, W: AsyncWrite + Unpin> Client<R, W> {
    async fn connect(mut reader: R, mut writer: W, binding: Binding) -> Self {
        let mut session = Session::new(Side::Node, binding.clone()).unwrap();
        let hello = Message::Hello {
            versions: vec![wire::VERSION],
            contract_versions: vec![canaveral_capability::VERSION],
            binding,
        };
        session.outgoing(&hello).unwrap();
        wire::send(&mut writer, &hello, OBSERVE).await.unwrap();
        let ready = wire::receive(&mut reader, OBSERVE).await.unwrap();
        session.incoming(&ready).unwrap();
        let Message::Ready { advertisement, .. } = ready else {
            panic!("expected ready")
        };
        Self {
            reader,
            writer,
            session,
            advertisement,
            last: 0,
        }
    }

    async fn send(&mut self, message: Message) {
        self.session.outgoing(&message).unwrap();
        wire::send(&mut self.writer, &message, OBSERVE)
            .await
            .unwrap();
    }

    async fn receive(&mut self) -> Message {
        let message = wire::receive(&mut self.reader, OBSERVE).await.unwrap();
        self.session.incoming(&message).unwrap();
        message
    }
}

impl<R: AsyncRead + Unpin, W: AsyncWrite + Unpin> Harness for Client<R, W> {
    fn advertisement(&self) -> &Advertisement {
        &self.advertisement
    }

    async fn call(&mut self, request: Request) -> Reply {
        self.last += 1;
        self.send(Message::Request {
            id: self.last,
            request,
        })
        .await;
        match self.receive().await {
            Message::Reply { id, reply } if id == self.last => reply,
            _ => panic!("expected correlated reply"),
        }
    }

    async fn progress(&mut self) {
        self.send(Message::Ping { nonce: 1 }).await;
        assert_eq!(self.receive().await, Message::Pong { nonce: 1 });
    }

    fn stream_reserved(&self, stream: u64) -> bool {
        self.session.stream_reserved(stream)
    }
}

/// Another process in the guest that renames and relinks workspace
/// directories. Its outside locations share the workspace's filesystem.
struct Hostile {
    root: std::path::PathBuf,
    outside: tempfile::TempDir,
    moved: u32,
}

impl Hostile {
    fn new(root: &OsPath) -> Self {
        Self {
            root: root.to_owned(),
            outside: workspace(),
            moved: 0,
        }
    }

    fn fresh(&mut self) -> std::path::PathBuf {
        self.moved += 1;
        self.outside.path().join(self.moved.to_string())
    }
}

impl conformance::Workspace for Hostile {
    fn root(&self) -> String {
        self.root.to_str().unwrap().to_owned()
    }

    fn move_out(&mut self, path: &str) {
        let destination = self.fresh();
        std::fs::rename(self.root.join(path), destination).unwrap();
    }

    fn swap_for_link(&mut self, path: &str) {
        let destination = self.fresh();
        std::fs::rename(self.root.join(path), &destination).unwrap();
        std::os::unix::fs::symlink(destination, self.root.join(path)).unwrap();
    }

    fn outside(&self) -> Vec<(String, Vec<u8>)> {
        fn visit(base: &OsPath, path: &OsPath, entries: &mut Vec<(String, Vec<u8>)>) {
            for entry in std::fs::read_dir(path).unwrap() {
                let path = entry.unwrap().path();
                let name = path.strip_prefix(base).unwrap().display().to_string();
                let metadata = std::fs::symlink_metadata(&path).unwrap();
                if metadata.is_dir() {
                    entries.push((format!("{name}/"), Vec::new()));
                    visit(base, &path, entries);
                } else {
                    entries.push((name, std::fs::read(&path).unwrap()));
                }
            }
        }
        let mut entries = Vec::new();
        visit(self.outside.path(), self.outside.path(), &mut entries);
        entries.sort();
        entries
    }
}

type MemoryClient = Client<
    tokio::io::ReadHalf<tokio::io::DuplexStream>,
    tokio::io::WriteHalf<tokio::io::DuplexStream>,
>;

async fn memory(
    agent: Shared<Agent>,
    binding: Binding,
) -> (MemoryClient, JoinHandle<Shared<Agent>>) {
    memory_with_buffer(agent, binding, 8192, Fault::Disconnected).await
}

async fn memory_with_buffer(
    agent: Shared<Agent>,
    binding: Binding,
    buffer: usize,
    expected: Fault,
) -> (MemoryClient, JoinHandle<Shared<Agent>>) {
    let (a, b) = tokio::io::duplex(buffer);
    let (a_read, a_write) = tokio::io::split(a);
    let (b_read, b_write) = tokio::io::split(b);
    let agent_binding = binding.clone();
    let task = tokio::spawn(async move {
        assert_eq!(
            canaveral_agent::serve_with_tick(
                &agent,
                Some(agent_binding),
                a_read,
                a_write,
                Duration::from_millis(1)
            )
            .await,
            Err(expected),
        );
        agent
    });
    (Client::connect(b_read, b_write, binding).await, task)
}

/// Test workspaces are temporary directories, not mount roots. The test is
/// the only party that renames anything in them, so it opts out of the
/// mount check, which `files::tests::workspace_must_be_a_mount_root` and
/// `agent_refuses_a_workspace_that_is_not_a_mount_root` exercise.
fn agent(root: &OsPath, limits: Limits) -> Shared<Agent> {
    let (uid, gid) = identity();
    let binding = binding();
    Shared::new(
        Agent::with_unverified_workspace(
            root,
            uid,
            gid,
            binding.target,
            binding.generation,
            limits,
        )
        .unwrap(),
    )
}

fn process(program: &str, args: &[&str]) -> Process {
    Process {
        program: program.into(),
        args: args.iter().map(|value| (*value).to_owned()).collect(),
        cwd: String::new(),
        env: Default::default(),
        stdin: Bytes::default(),
        timeout_ms: 20_000,
    }
}

async fn suite(
    client: &mut Client<impl AsyncRead + Unpin, impl AsyncWrite + Unpin>,
    root: &OsPath,
) {
    let mut hostile = Hostile::new(root);
    conformance::unsupported(client).await;
    network::conformance(client).await;

    // The shared files suite skips its directory checks for adapters without
    // mkdir, so the agent must keep advertising it.
    assert!(client.advertisement().supports(Operation::FilesMkdir));
    conformance::files(client).await;
    conformance::processes(
        client,
        process("/bin/echo", &["literal ; arguments"]),
        process("/bin/cat", &["/dev/zero"]),
        process("/bin/cat", &[]),
    )
    .await;
    conformance::direct_execution(client, &hostile).await;
    conformance::process_signal(client, process("/bin/sh", &["-c", "kill -TERM $$"]), 15).await;
    conformance::workspace_boundary(client, &mut hostile).await;
}

#[tokio::test]
async fn in_process_conformance() {
    let root = workspace();
    let (mut client, task) = memory(agent(root.path(), Limits::default()), binding()).await;
    tokio::time::timeout(OBSERVE, suite(&mut client, root.path()))
        .await
        .unwrap();
    drop(client);
    task.await.unwrap();
}

type ChildClient = Client<tokio::process::ChildStdout, tokio::process::ChildStdin>;

async fn launch_child(
    root: &OsPath,
    staging: Option<&OsPath>,
    transfer_bytes: Option<u64>,
    work_gate: Option<&OsPath>,
) -> (ChildClient, tokio::process::Child) {
    let (uid, gid) = identity();
    use tokio::io::AsyncReadExt;
    let mut binding = binding();
    let mut command = tokio::process::Command::new(UNVERIFIED_AGENT);
    command
        .arg(root)
        .args([uid.to_string(), gid.to_string(), binding.target.to_string()]);
    if let Some(parent) = staging {
        let mut argument = std::ffi::OsString::from("managed-stage-parent:");
        argument.push(parent.as_os_str());
        command.arg(argument);
    }
    if let Some(limit) = transfer_bytes {
        command.arg(format!("managed-transfer-bytes:{limit}"));
    }
    if let Some(gate) = work_gate {
        command.env("CANAVERAL_TEST_FILE_WORK_GATE", gate);
    }
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut stdout = child.stdout.take().unwrap();
    binding.generation = tokio::time::timeout(OBSERVE, stdout.read_u64())
        .await
        .unwrap()
        .unwrap();
    let client = Client::connect(stdout, child.stdin.take().unwrap(), binding).await;
    (client, child)
}

async fn stop_child(mut client: ChildClient, child: tokio::process::Child) {
    client.writer.shutdown().await.unwrap();
    drop(client);
    let output = tokio::time::timeout(OBSERVE, child.wait_with_output())
        .await
        .unwrap()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[tokio::test]
async fn child_process_conformance() {
    let root = workspace();
    let (mut client, child) = launch_child(root.path(), None, None, None).await;
    tokio::time::timeout(OBSERVE, suite(&mut client, root.path()))
        .await
        .unwrap();
    stop_child(client, child).await;
}

#[tokio::test]
async fn managed_child_snapshots_default_ceiling_within_the_relay_deadline() {
    let root = workspace();
    let private = workspace();
    std::fs::File::create(root.path().join("source"))
        .unwrap()
        .set_len(DEFAULT_MANAGED_TRANSFER_BYTES)
        .unwrap();
    let (mut client, child) = launch_child(root.path(), Some(private.path()), None, None).await;
    assert!(client.advertisement().managed_staging);
    let request = Request::new(
        Operation::FilesDownload,
        Some(1),
        Download::Open(DownloadOpen {
            path: "source".into(),
        }),
    )
    .unwrap();
    client.last = 1;
    client.send(Message::Request { id: 1, request }).await;
    let Message::Reply { id: 1, reply } = read_managed_reply(&mut client).await else {
        panic!("expected a snapshot reply within the managed relay deadline");
    };
    let ready: DownloadReady = reply.decode().unwrap();
    assert_eq!(ready.manifest.bytes, DEFAULT_MANAGED_TRANSFER_BYTES);
    let bytes: ByteRange = invoke(
        &mut client,
        Operation::FilesDownload,
        None,
        Download::Read(DownloadRead {
            transfer: ready.transfer,
            offset: DEFAULT_MANAGED_TRANSFER_BYTES - 1,
            limit: 1,
        }),
    )
    .await
    .unwrap();
    assert_eq!(bytes.data.as_slice(), &[0]);
    assert!(bytes.eof);
    client.progress().await;
    stop_child(client, child).await;
}

async fn read_managed_reply(client: &mut ChildClient) -> Message {
    let mut heartbeat = tokio::time::interval(wire::KEEPALIVE_INTERVAL);
    heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut nonce = 1u64;
    let mut ping_pending = false;
    let mut reply = None;
    let exchange = async {
        loop {
            let frame = {
                let read = wire::receive(&mut client.reader, wire::MANAGED_FILE_WORK_TIMEOUT);
                tokio::pin!(read);
                loop {
                    tokio::select! {
                        result = &mut read => break result.unwrap(),
                        _ = heartbeat.tick(), if !ping_pending && reply.is_none() => {
                            nonce += 1;
                            let ping = Message::Ping { nonce };
                            client.session.outgoing(&ping).unwrap();
                            wire::send(&mut client.writer, &ping, OBSERVE).await.unwrap();
                            ping_pending = true;
                        }
                    }
                }
            };
            client.session.incoming(&frame).unwrap();
            // Drain the pending heartbeat before handing the session back.
            match frame {
                Message::Pong { .. } => {
                    ping_pending = false;
                    if let Some(reply) = reply.take() {
                        return reply;
                    }
                }
                frame if !ping_pending => return frame,
                frame => {
                    assert!(reply.replace(frame).is_none());
                }
            }
        }
    };
    tokio::time::timeout(wire::MANAGED_FILE_WORK_TIMEOUT, exchange)
        .await
        .unwrap()
}

#[cfg(debug_assertions)]
#[tokio::test]
async fn managed_child_heartbeats_continue_during_slow_copy_and_verify() {
    const BYTES: u64 = 128 * 1024 * 1024;
    let private = workspace();
    let gate = private.path().join("release-file-work");
    let source = workspace();
    let sink = workspace();
    let upload_stage = workspace();
    let download_stage = workspace();
    std::fs::File::create(source.path().join("source"))
        .unwrap()
        .set_len(BYTES)
        .unwrap();
    let (mut downloader, download_child) = launch_child(
        source.path(),
        Some(download_stage.path()),
        Some(BYTES),
        Some(&gate),
    )
    .await;
    let (mut uploader, upload_child) = launch_child(
        sink.path(),
        Some(upload_stage.path()),
        Some(BYTES),
        Some(&gate),
    )
    .await;

    let begin = Upload::Begin(UploadBegin {
        path: "published".into(),
        manifest: Manifest::of(b"verify this"),
        replace: false,
        mode: 0o600,
    });
    let started: TransferPosition = invoke(&mut uploader, Operation::FilesUpload, Some(1), begin)
        .await
        .unwrap();
    let _: TransferPosition = invoke(
        &mut uploader,
        Operation::FilesUpload,
        Some(2),
        Upload::Chunk(UploadChunk {
            transfer: started.transfer,
            offset: 0,
            data: Bytes::new(b"verify this".to_vec()).unwrap(),
        }),
    )
    .await
    .unwrap();

    let download = Request::new(
        Operation::FilesDownload,
        Some(1),
        Download::Open(DownloadOpen {
            path: "source".into(),
        }),
    )
    .unwrap();
    let publish = Request::new(
        Operation::FilesUpload,
        Some(3),
        Upload::Finish(TransferId {
            transfer: started.transfer,
        }),
    )
    .unwrap();
    let started = tokio::time::Instant::now();
    tokio::join!(
        downloader.send(Message::Request {
            id: 1,
            request: download
        }),
        uploader.send(Message::Request {
            id: 3,
            request: publish
        }),
    );
    tokio::join!(downloader.progress(), uploader.progress());
    // Hold both workers beyond the old relay deadline, then prove they
    // are still answering rather than relying on eventual completion.
    tokio::time::sleep_until(started + Duration::from_secs(16)).await;
    tokio::join!(downloader.progress(), uploader.progress());
    assert!(!sink.path().join("published").exists());
    std::fs::write(&gate, []).unwrap();

    let (download, publish) = tokio::join!(
        async {
            let reply = read_managed_reply(&mut downloader).await;
            stop_child(downloader, download_child).await;
            reply
        },
        async {
            let reply = read_managed_reply(&mut uploader).await;
            stop_child(uploader, upload_child).await;
            reply
        },
    );
    let Message::Reply { id: 1, reply } = download else {
        panic!("expected snapshot")
    };
    assert_eq!(
        reply.decode::<DownloadReady>().unwrap().manifest.bytes,
        BYTES
    );
    let Message::Reply { id: 3, reply } = publish else {
        panic!("expected publication")
    };
    assert_eq!(reply.decode::<TransferPosition>().unwrap().offset, 11);
    assert_eq!(
        std::fs::read(sink.path().join("published")).unwrap(),
        b"verify this"
    );
}

async fn invoke<T: serde::de::DeserializeOwned>(
    client: &mut impl Harness,
    op: Operation,
    mutation: Option<u64>,
    args: impl serde::Serialize,
) -> canaveral_capability::Result<T> {
    client
        .call(Request::new(op, mutation, args).unwrap())
        .await
        .decode()
}

#[tokio::test]
async fn terminal_reconnect_and_credited_stream() {
    let root = workspace();
    let (mut client, task) = memory(agent(root.path(), Limits::default()), binding()).await;
    let terminal: TerminalId = invoke(
        &mut client,
        Operation::TerminalOpen,
        Some(1),
        TerminalOpen {
            process: process("/bin/cat", &[]),
            rows: 24,
            cols: 80,
        },
    )
    .await
    .unwrap();
    let session = terminal.session;
    let _: Written = invoke(
        &mut client,
        Operation::TerminalWrite,
        Some(2),
        TerminalWrite {
            session,
            data: Bytes::new(b"credited replay\n".to_vec()).unwrap(),
        },
    )
    .await
    .unwrap();
    let output = tokio::time::timeout(OBSERVE, async {
        loop {
            let view: TerminalOutput = invoke(
                &mut client,
                Operation::TerminalAttach,
                None,
                TerminalRead { session, cursor: 0 },
            )
            .await
            .unwrap();
            if view.output.data.as_slice().len() >= b"credited replay".len() {
                break view.output.data;
            }
            client.progress().await;
        }
    })
    .await
    .unwrap();
    drop(client);
    let target = task.await.unwrap();
    let mut next = binding();
    next.session = Uuid::from_u128(3);
    let (mut client, task) = memory(target, next).await;
    let replay: TerminalOutput = invoke(
        &mut client,
        Operation::TerminalReconnect,
        Some(3),
        TerminalRead { session, cursor: 0 },
    )
    .await
    .unwrap();
    assert!(replay.output.data.as_slice().starts_with(output.as_slice()));

    client
        .send(Message::StreamOpen {
            id: 1,
            binding: wire::StreamBinding::Terminal {
                terminal: TerminalRead { session, cursor: 0 },
            },
        })
        .await;
    assert_eq!(client.receive().await, Message::StreamReady { id: 1 });
    client.progress().await;
    let mut offset = 0;
    for _ in 0..2 {
        client.send(Message::StreamCredit { id: 1, bytes: 4 }).await;
        assert_eq!(
            client.receive().await,
            Message::StreamData {
                id: 1,
                offset,
                data: Bytes::new(output.as_slice()[offset as usize..offset as usize + 4].to_vec())
                    .unwrap(),
            }
        );
        client.session.consumed(1, Side::Agent, 4).unwrap();
        offset += 4;
    }
    client
        .send(Message::StreamAbort {
            id: 1,
            error: Error::Cancelled,
        })
        .await;
    assert_eq!(client.receive().await, Message::StreamAborted { id: 1 });
    let _: Empty = invoke(&mut client, Operation::TerminalClose, Some(4), terminal)
        .await
        .unwrap();
    drop(client);
    task.await.unwrap();
}

#[tokio::test]
async fn process_group_cancellation_and_clean_exit_kill_descendants() {
    let root = workspace();
    let (mut client, task) = memory(agent(root.path(), Limits::default()), binding()).await;
    // The test shell is an explicit fixture. A descendant holds stdout open:
    // EOF can only arrive after both the shell and its descendant exit.
    for (id, shell, cancel) in [
        (1, "sleep 600 & printf ready; wait", true),
        (3, "sleep 600 & printf ready", false),
    ] {
        let job: CommandId = invoke(
            &mut client,
            Operation::CommandsRun,
            Some(id),
            process("/bin/sh", &["-c", shell]),
        )
        .await
        .unwrap();
        let view = Inspect {
            command: job.command,
            stdout: 0,
            stderr: 0,
        };
        tokio::time::timeout(OBSERVE, async {
            loop {
                let status: CommandStatus =
                    invoke(&mut client, Operation::CommandsInspect, None, &view)
                        .await
                        .unwrap();
                if status.stdout.data.as_slice() == b"ready" {
                    break;
                }
                client.progress().await;
            }
        })
        .await
        .unwrap();
        if cancel {
            let _: Empty = invoke(&mut client, Operation::CommandsCancel, Some(id + 1), &job)
                .await
                .unwrap();
        }
        tokio::time::timeout(OBSERVE, async {
            loop {
                let result: CommandStatus = invoke(
                    &mut client,
                    Operation::CommandsInspect,
                    None,
                    Inspect {
                        stdout: 5,
                        ..view.clone()
                    },
                )
                .await
                .unwrap();
                if result.stdout.eof && result.stderr.eof {
                    assert_eq!(
                        result.state,
                        if cancel {
                            ProcessState::Cancelled
                        } else {
                            ProcessState::Exited
                        }
                    );
                    break;
                }
                client.progress().await;
            }
        })
        .await
        .unwrap();
    }
    drop(client);
    task.await.unwrap();
}

#[tokio::test]
async fn file_symlink_race_and_path_types() {
    use std::os::unix::fs::symlink;
    let root = workspace();
    let outside = workspace();
    std::fs::write(outside.path().join("sentinel"), b"outside").unwrap();
    std::fs::create_dir(root.path().join("moving")).unwrap();
    std::fs::write(root.path().join("moving/sentinel"), b"inside").unwrap();
    symlink(outside.path(), root.path().join("escape")).unwrap();
    std::fs::hard_link(outside.path().join("sentinel"), root.path().join("hard")).unwrap();
    let (mut client, task) = memory(agent(root.path(), Limits::default()), binding()).await;
    for path in ["escape/sentinel", "hard", "../outside", "/etc/passwd"] {
        let read = Read {
            path: path.into(),
            offset: 0,
            limit: 32,
        };
        assert_eq!(
            invoke::<ByteRange>(&mut client, Operation::FilesRead, None, read).await,
            Err(Error::InvalidPath)
        );
    }
    assert!(std::process::Command::new("mkfifo")
        .arg(root.path().join("socket"))
        .status()
        .unwrap()
        .success());
    conformance::other_files(&mut client, ["escape", "hard", "socket"]).await;
    // The local macOS filesystem can reject invalid UTF-8 before readdir.
    let skipped = {
        use std::os::unix::ffi::OsStrExt;
        match std::fs::write(
            root.path().join(std::ffi::OsStr::from_bytes(b"bad-\xff")),
            b"",
        ) {
            Ok(()) => 1,
            Err(error)
                if cfg!(target_os = "macos")
                    && matches!(
                        error.raw_os_error(),
                        Some(libc::EPERM | libc::EINVAL | libc::EILSEQ)
                    ) =>
            {
                0
            }
            Err(error) => panic!("could not create fixture name: {error}"),
        }
    };
    for path in ["a:b", "a\\b"] {
        std::fs::write(root.path().join(path), b"").unwrap();
    }
    let listing: Page<FileInfo> = invoke(
        &mut client,
        Operation::FilesList,
        None,
        List {
            path: String::new(),
            cursor: None,
            limit: 32,
        },
    )
    .await
    .unwrap();
    assert_eq!(listing.skipped, skipped);
    for path in ["a:b", "a\\b"] {
        assert!(listing.entries.iter().any(|entry| entry.name == path));
    }

    let (enter, mut parked) = tokio::sync::mpsc::channel(1);
    let (step, mut resume) = tokio::sync::mpsc::channel(1);
    let location = root.path().to_owned();
    let external = outside.path().to_owned();
    let race = tokio::spawn(async move {
        for _ in 0..32 {
            std::fs::rename(location.join("moving"), location.join("parked")).unwrap();
            symlink(&external, location.join("moving")).unwrap();
            enter.send(()).await.unwrap();
            resume.recv().await.unwrap();
            std::fs::remove_file(location.join("moving")).unwrap();
            std::fs::rename(location.join("parked"), location.join("moving")).unwrap();
        }
    });
    for id in 1..=32 {
        parked.recv().await.unwrap();
        let path = "moving/sentinel".to_owned();
        let write = Write {
            path: path.clone(),
            data: Bytes::new(b"inside".to_vec()).unwrap(),
            replace: true,
            mode: 0o600,
        };
        let request = Request::new(Operation::FilesWrite, Some(id), write).unwrap();
        let (reply, result) = tokio::join!(client.call(request), step.send(()));
        result.unwrap();
        assert!(matches!(
            reply,
            Reply::Ok(_) | Reply::Error(Error::InvalidPath | Error::NotFound)
        ));
    }
    race.await.unwrap();
    let begin = Upload::Begin(UploadBegin {
        path: "moving/sentinel".into(),
        manifest: Manifest::of(b""),
        replace: true,
        mode: 0o600,
    });
    let started: TransferPosition = invoke(&mut client, Operation::FilesUpload, Some(33), begin)
        .await
        .unwrap();
    std::fs::rename(root.path().join("moving"), root.path().join("parked")).unwrap();
    symlink(outside.path(), root.path().join("moving")).unwrap();
    let finish = Upload::Finish(TransferId {
        transfer: started.transfer,
    });
    assert_eq!(
        invoke::<TransferPosition>(&mut client, Operation::FilesUpload, Some(34), finish).await,
        Err(Error::InvalidPath),
    );
    assert_eq!(
        std::fs::read_dir(root.path().join("parked"))
            .unwrap()
            .count(),
        1
    );
    assert_eq!(
        std::fs::read(outside.path().join("sentinel")).unwrap(),
        b"outside"
    );
    drop(client);
    task.await.unwrap();
}

#[tokio::test]
async fn wire_cancellation_and_terminal_replay_overflow() {
    let root = workspace();
    let limits = Limits {
        terminal_replay_bytes: 8,
        ..Limits::default()
    };
    let (mut client, task) = memory(agent(root.path(), limits), binding()).await;
    let request = Message::Request {
        id: 1,
        request: Request::new(
            Operation::FilesWrite,
            Some(1),
            Write {
                path: "never-written".to_owned(),
                data: Bytes::default(),
                replace: false,
                mode: 0o600,
            },
        )
        .unwrap(),
    };
    let cancel = Message::Cancel { id: 1 };
    client.session.outgoing(&request).unwrap();
    client.session.outgoing(&cancel).unwrap();
    client.last = 1;
    let batch = [
        wire::encode(&request).unwrap(),
        wire::encode(&cancel).unwrap(),
    ]
    .concat();
    client.writer.write_all(&batch).await.unwrap();
    assert_eq!(
        client.receive().await,
        Message::Reply {
            id: 1,
            reply: Reply::Error(Error::Cancelled)
        }
    );
    assert!(!root.path().join("never-written").exists());
    let terminal: TerminalId = invoke(
        &mut client,
        Operation::TerminalOpen,
        Some(2),
        TerminalOpen {
            process: process("/bin/cat", &[]),
            rows: 24,
            cols: 80,
        },
    )
    .await
    .unwrap();
    let _: Written = invoke(
        &mut client,
        Operation::TerminalWrite,
        Some(3),
        TerminalWrite {
            session: terminal.session,
            data: Bytes::new(b"longer than the replay window\n".to_vec()).unwrap(),
        },
    )
    .await
    .unwrap();
    tokio::time::timeout(OBSERVE, async {
        loop {
            let reply = invoke::<TerminalOutput>(
                &mut client,
                Operation::TerminalAttach,
                None,
                TerminalRead {
                    session: terminal.session,
                    cursor: 0,
                },
            )
            .await;
            match reply {
                Err(Error::CursorExpired) => break,
                Ok(_) => client.progress().await,
                other => panic!("unexpected replay response {other:?}"),
            }
        }
    })
    .await
    .unwrap();
    drop(client);
    task.await.unwrap();
}

#[tokio::test]
async fn adapter_bounds_and_deadlines() {
    let root = workspace();
    let limits = Limits {
        list_entries: 2,
        directory_scan_entries: 16,
        file_bytes: 8,
        transfer_bytes: 8,
        chunk_bytes: 4,
        concurrent_transfers: 1,
        concurrent_commands: 1,
        concurrent_terminals: 1,
        process_output_bytes: 12,
        terminal_replay_bytes: 16,
        receipts: 2,
        ..Limits::default()
    };
    let (_, gid) = identity();
    let binding = binding();
    assert!(matches!(
        Agent::new(root.path(), 0, gid, binding.target, binding.generation),
        Err(StartError::Identity)
    ));
    std::fs::write(root.path().join("a"), b"a").unwrap();
    std::fs::write(root.path().join("b"), b"b").unwrap();
    std::fs::write(root.path().join("c"), b"too-large-for-bound").unwrap();

    let (mut client, task) = memory(agent(root.path(), limits), binding).await;
    let list = List {
        path: String::new(),
        cursor: None,
        limit: 2,
    };
    let first: Page<FileInfo> = invoke(&mut client, Operation::FilesList, None, &list)
        .await
        .unwrap();
    assert_eq!(
        first
            .entries
            .iter()
            .map(|item| item.name.as_str())
            .collect::<Vec<_>>(),
        ["a", "b"]
    );
    let second: Page<FileInfo> = invoke(
        &mut client,
        Operation::FilesList,
        None,
        List {
            cursor: first.cursor,
            ..list.clone()
        },
    )
    .await
    .unwrap();
    assert_eq!(second.entries[0].name, "c");
    assert_eq!(second.cursor, None);
    assert_eq!(
        invoke::<ByteRange>(
            &mut client,
            Operation::FilesRead,
            None,
            Read {
                path: "c".into(),
                offset: 0,
                limit: 1
            }
        )
        .await,
        Err(Error::LimitExceeded)
    );
    assert_eq!(
        invoke::<Written>(
            &mut client,
            Operation::FilesWrite,
            Some(1),
            Write {
                path: "d".into(),
                data: Bytes::new(b"12345".to_vec()).unwrap(),
                replace: false,
                mode: 0o600,
            }
        )
        .await,
        Err(Error::LimitExceeded)
    );

    let begin = Upload::Begin(UploadBegin {
        path: "d".into(),
        manifest: Manifest::of(b""),
        replace: false,
        mode: 0o600,
    });
    let position: TransferPosition = invoke(&mut client, Operation::FilesUpload, Some(2), &begin)
        .await
        .unwrap();
    assert_eq!(
        invoke::<TransferPosition>(&mut client, Operation::FilesUpload, Some(3), &begin).await,
        Err(Error::LimitExceeded)
    );
    let _: Empty = invoke(
        &mut client,
        Operation::FilesUpload,
        Some(4),
        Upload::Abort(TransferId {
            transfer: position.transfer,
        }),
    )
    .await
    .unwrap();
    assert_eq!(
        invoke::<TransferPosition>(&mut client, Operation::FilesUpload, Some(2), &begin).await,
        Err(Error::Conflict)
    );
    let pos: TransferPosition = invoke(&mut client, Operation::FilesUpload, Some(5), &begin)
        .await
        .unwrap();
    let stored: TransferPosition = invoke(
        &mut client,
        Operation::FilesUpload,
        Some(6),
        Upload::Finish(TransferId {
            transfer: pos.transfer,
        }),
    )
    .await
    .unwrap();
    assert_eq!(stored.offset, 0);

    let waiting = process("/bin/cat", &["/dev/zero"]);
    let id: CommandId = invoke(&mut client, Operation::CommandsRun, Some(7), &waiting)
        .await
        .unwrap();
    assert_eq!(
        invoke::<CommandId>(&mut client, Operation::CommandsRun, Some(8), waiting).await,
        Err(Error::LimitExceeded)
    );
    let inspect = Inspect {
        command: id.command,
        stdout: 0,
        stderr: 0,
    };
    tokio::time::timeout(OBSERVE, async {
        loop {
            let item: CommandStatus =
                invoke(&mut client, Operation::CommandsInspect, None, &inspect)
                    .await
                    .unwrap();
            if item.stdout.data.as_slice().len() == 4 {
                break;
            }
            client.progress().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        invoke::<CommandStatus>(
            &mut client,
            Operation::CommandsInspect,
            None,
            Inspect {
                stdout: 13,
                ..inspect
            }
        )
        .await,
        Err(Error::InvalidRequest)
    );
    let _: Empty = invoke(&mut client, Operation::CommandsCancel, Some(9), &id)
        .await
        .unwrap();

    let terminal = TerminalOpen {
        process: process("/bin/cat", &[]),
        rows: 24,
        cols: 80,
    };
    let id: TerminalId = invoke(&mut client, Operation::TerminalOpen, Some(10), &terminal)
        .await
        .unwrap();
    assert_eq!(
        invoke::<TerminalId>(&mut client, Operation::TerminalOpen, Some(11), &terminal).await,
        Err(Error::LimitExceeded)
    );
    assert_eq!(
        invoke::<Written>(
            &mut client,
            Operation::TerminalWrite,
            Some(12),
            TerminalWrite {
                session: id.session,
                data: Bytes::new(b"12345".to_vec()).unwrap(),
            }
        )
        .await,
        Err(Error::LimitExceeded)
    );
    let _: Empty = invoke(&mut client, Operation::TerminalClose, Some(13), id)
        .await
        .unwrap();
    for id in 0..16 {
        std::fs::write(root.path().join(format!("extra-{id}")), []).unwrap();
    }
    assert_eq!(
        invoke::<Page<FileInfo>>(&mut client, Operation::FilesList, None, list).await,
        Err(Error::LimitExceeded)
    );
    drop(client);
    task.await.unwrap();

    let target = agent(
        root.path(),
        Limits {
            timeout_ms: 10,
            reconnect_ms: 10,
            ..Limits::default()
        },
    );
    let mut session = self::binding();
    session.session = Uuid::from_u128(4);
    let (mut client, task) = memory(target, session).await;
    let timeout: CommandId = invoke(
        &mut client,
        Operation::CommandsRun,
        Some(1),
        Process {
            timeout_ms: 10,
            ..process("/bin/cat", &["/dev/zero"])
        },
    )
    .await
    .unwrap();
    tokio::time::timeout(OBSERVE, async {
        loop {
            let status: CommandStatus = invoke(
                &mut client,
                Operation::CommandsInspect,
                None,
                Inspect {
                    command: timeout.command,
                    stdout: 0,
                    stderr: 0,
                },
            )
            .await
            .unwrap();
            if status.state == ProcessState::TimedOut {
                break;
            }
            client.progress().await;
        }
    })
    .await
    .unwrap();
    drop(client);
    task.await.unwrap();
}

struct BrokerHarness {
    control: tokio::net::UnixStream,
    parent: Binding,
    client: Option<Client<tokio::net::unix::OwnedReadHalf, tokio::net::unix::OwnedWriteHalf>>,
    child: tokio::process::Child,
}

impl BrokerHarness {
    async fn start(root: &OsPath) -> Self {
        use std::os::fd::AsRawFd;
        use tokio::io::AsyncReadExt;
        const CONTROL: i32 = 7;
        let (control, guest) = std::os::unix::net::UnixStream::pair().unwrap();
        let inherited = guest.as_raw_fd();
        let (uid, gid) = identity();
        let mut binding = binding();
        let mut command = tokio::process::Command::new(UNVERIFIED_AGENT);
        command
            .arg(root)
            .args([
                uid.to_string(),
                gid.to_string(),
                binding.target.to_string(),
                format!("broker:{CONTROL}"),
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .kill_on_drop(true);
        // SAFETY: the inherited Unix endpoint stays open until spawn returns.
        // The post-fork callback calls only async-signal-safe descriptor operations.
        unsafe {
            command.pre_exec(move || {
                if libc::dup2(inherited, CONTROL) < 0 || libc::fcntl(CONTROL, libc::F_SETFD, 0) < 0
                {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let child = command.spawn().unwrap();
        drop(guest);
        control.set_nonblocking(true).unwrap();
        let mut control = tokio::net::UnixStream::from_std(control).unwrap();
        binding.generation = tokio::time::timeout(OBSERVE, control.read_u64())
            .await
            .unwrap()
            .unwrap();
        assert_ne!(binding.generation, 0);
        let mut owner = Self {
            control,
            parent: binding,
            client: None,
            child,
        };
        owner.connect().await;
        owner
    }

    async fn offer(&mut self) -> tokio::net::UnixStream {
        use rustix::net::{sendmsg, SendAncillaryBuffer, SendAncillaryMessage, SendFlags};
        use std::io::IoSlice;
        use std::mem::MaybeUninit;
        use std::os::fd::AsFd;
        use tokio::io::AsyncReadExt;
        let (guest, node) = std::os::unix::net::UnixStream::pair().unwrap();
        node.set_nonblocking(true).unwrap();
        let node = tokio::net::UnixStream::from_std(node).unwrap();
        loop {
            self.control.writable().await.unwrap();
            let sent = self.control.try_io(tokio::io::Interest::WRITABLE, || {
                let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
                let mut buffer = SendAncillaryBuffer::new(&mut space);
                let fds = [guest.as_fd()];
                assert!(buffer.push(SendAncillaryMessage::ScmRights(&fds)));
                sendmsg(
                    &self.control,
                    &[IoSlice::new(&[1])],
                    &mut buffer,
                    SendFlags::empty(),
                )
                .map_err(Into::into)
            });
            match sent {
                Ok(1) => break,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => continue,
                other => panic!("broker did not accept descriptor {other:?}"),
            }
        }
        assert_eq!(
            tokio::time::timeout(OBSERVE, self.control.read_u8())
                .await
                .unwrap()
                .unwrap(),
            1
        );
        drop(guest);
        node
    }

    async fn connect(&mut self) {
        self.client.take();
        self.parent.session = Uuid::new_v4();
        let (read, write) = self.offer().await.into_split();
        self.client = Some(Client::connect(read, write, self.parent.clone()).await);
    }

    async fn stop(mut self) {
        drop(self.client.take());
        drop(self.control);
        assert!(tokio::time::timeout(OBSERVE, self.child.wait())
            .await
            .unwrap()
            .unwrap()
            .success());
    }
}

impl Harness for BrokerHarness {
    fn advertisement(&self) -> &Advertisement {
        self.client.as_ref().unwrap().advertisement()
    }
    async fn call(&mut self, request: Request) -> Reply {
        self.client.as_mut().unwrap().call(request).await
    }
    async fn progress(&mut self) {
        self.client.as_mut().unwrap().progress().await
    }
    fn stream_reserved(&self, stream: u64) -> bool {
        self.client.as_ref().unwrap().stream_reserved(stream)
    }
}

impl conformance::ReconnectingHarness for BrokerHarness {
    async fn reconnect(&mut self) {
        self.connect().await;
    }
}

#[tokio::test]
async fn broker_reconnect_preserves_terminals_transfers_and_receipts() {
    let root = workspace();
    let mut guest = BrokerHarness::start(root.path()).await;
    let generation = guest.parent.generation;
    tokio::time::timeout(
        OBSERVE,
        conformance::reconnecting(
            &mut guest,
            process("/bin/cat", &["/dev/zero"]),
            process("/bin/cat", &[]),
        ),
    )
    .await
    .unwrap();
    use std::os::unix::fs::PermissionsExt;
    assert_eq!(
        std::fs::metadata(root.path().join("resume"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o640
    );
    #[cfg(target_os = "linux")]
    {
        let _: DownloadReady = invoke(
            &mut guest,
            Operation::FilesDownload,
            Some(13),
            Download::Open(DownloadOpen {
                path: "resume".to_owned(),
            }),
        )
        .await
        .unwrap();
        let pid = guest.child.id().unwrap();
        // Descendants of the same UID cannot open the unlinked snapshot through
        // the agent's procfs descriptors once it has disabled dumpability.
        assert_eq!(
            std::fs::read_link(format!("/proc/{pid}/fd/0"))
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::PermissionDenied,
        );
    }
    guest.stop().await;
    let mut restarted = BrokerHarness::start(root.path()).await;
    restarted.client.take();
    assert_ne!(restarted.parent.generation, generation);
    let mut node = restarted.offer().await;
    let mut stale = restarted.parent.clone();
    stale.generation = generation;
    wire::send(
        &mut node,
        &Message::Hello {
            versions: vec![wire::VERSION],
            contract_versions: vec![1],
            binding: stale,
        },
        OBSERVE,
    )
    .await
    .unwrap();
    assert_eq!(
        wire::receive(&mut node, OBSERVE).await,
        Err(Fault::Disconnected)
    );
    restarted.stop().await;
}

#[tokio::test]
async fn literal_process_environment_working_directory_and_stdin() {
    let root = workspace();
    std::fs::create_dir(root.path().join("nested")).unwrap();
    std::os::unix::fs::symlink(root.path(), root.path().join("link")).unwrap();
    let mut client = BrokerHarness::start(root.path()).await;
    let mut spec = process(
        "/bin/sh",
        &[
            "-c",
            "printf '%s:' \"$CANAVERAL_TEST_VALUE\"; /bin/pwd; /bin/cat",
        ],
    );
    spec.env
        .insert("CANAVERAL_TEST_VALUE".into(), "literal ; 42".into());
    spec.cwd = "nested".to_owned();
    spec.stdin = Bytes::new(b"input\n".to_vec()).unwrap();
    let mut invalid = spec.clone();
    invalid.cwd = "link".into();
    assert_eq!(
        invoke::<CommandId>(&mut client, Operation::CommandsRun, Some(1), invalid).await,
        Err(Error::InvalidPath)
    );
    let mut invalid = spec.clone();
    invalid.env.insert("bad=name".into(), "x".into());
    assert_eq!(
        invoke::<CommandId>(&mut client, Operation::CommandsRun, Some(2), invalid).await,
        Err(Error::InvalidRequest)
    );
    let id: CommandId = invoke(&mut client, Operation::CommandsRun, Some(3), spec)
        .await
        .unwrap();
    let mut bytes = Vec::new();
    tokio::time::timeout(OBSERVE, async {
        loop {
            let value: CommandStatus = invoke(
                &mut client,
                Operation::CommandsInspect,
                None,
                Inspect {
                    command: id.command,
                    stdout: bytes.len() as u64,
                    stderr: 0,
                },
            )
            .await
            .unwrap();
            bytes.extend_from_slice(value.stdout.data.as_slice());
            if value.stdout.eof && value.state == ProcessState::Exited {
                break;
            }
            client.progress().await;
        }
    })
    .await
    .unwrap();
    let path = root.path().join("nested").canonicalize().unwrap();
    assert_eq!(
        String::from_utf8(bytes).unwrap(),
        format!("literal ; 42:{}\ninput\n", path.display())
    );
    client.stop().await;
}

#[tokio::test]
async fn shared_backpressure_and_timeout_contracts() {
    let root = workspace();
    let (mut client, task) = memory(
        agent(
            root.path(),
            Limits {
                process_output_bytes: 4096,
                ..Limits::default()
            },
        ),
        binding(),
    )
    .await;
    tokio::time::timeout(
        OBSERVE,
        conformance::process_backpressure(&mut client, process("/bin/cat", &["/dev/zero"])),
    )
    .await
    .unwrap();
    drop(client);
    task.await.unwrap();

    let (mut client, task) = memory(agent(root.path(), Limits::default()), binding()).await;
    let mut blocking = process("/bin/cat", &["/dev/zero"]);
    blocking.timeout_ms = 25;
    tokio::time::timeout(
        OBSERVE,
        conformance::process_timeout(
            &mut client,
            blocking,
            canaveral_capability::ProcessState::TimedOut,
        ),
    )
    .await
    .unwrap();
    drop(client);
    task.await.unwrap();
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn terminal_close_cleans_platform_process_groups() {
    let root = workspace();
    let lock_path = root.path().join("busy");
    let file = std::fs::File::create(&lock_path).unwrap();
    let (mut client, task) = memory(agent(root.path(), Limits::default()), binding()).await;
    let job = "set -m; flock busy -c 'printf locked; exec sleep 600' & wait";
    let terminal: TerminalId = invoke(
        &mut client,
        Operation::TerminalOpen,
        Some(1),
        TerminalOpen {
            process: process("/bin/bash", &["-c", job]),
            rows: 24,
            cols: 80,
        },
    )
    .await
    .unwrap();
    tokio::time::timeout(OBSERVE, async {
        loop {
            let reply: TerminalOutput = invoke(
                &mut client,
                Operation::TerminalAttach,
                None,
                TerminalRead {
                    session: terminal.session,
                    cursor: 0,
                },
            )
            .await
            .unwrap();
            if reply
                .output
                .data
                .as_slice()
                .windows(6)
                .any(|bytes| bytes == b"locked")
            {
                break;
            }
            client.progress().await;
        }
    })
    .await
    .unwrap();
    let mode = rustix::fs::FlockOperation::NonBlockingLockExclusive;
    assert_eq!(
        rustix::fs::flock(&file, mode),
        Err(rustix::io::Errno::WOULDBLOCK)
    );
    let _: Empty = invoke(&mut client, Operation::TerminalClose, Some(2), terminal)
        .await
        .unwrap();
    tokio::time::timeout(OBSERVE, async {
        loop {
            match rustix::fs::flock(&file, mode) {
                Ok(()) => break,
                Err(rustix::io::Errno::WOULDBLOCK) => tokio::task::yield_now().await,
                Err(error) => panic!("unexpected lock error {error}"),
            }
        }
    })
    .await
    .unwrap();
    drop(client);
    task.await.unwrap();
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn terminal_close_cleans_platform_process_groups() {
    let root = workspace();
    let (mut client, task) = memory(agent(root.path(), Limits::default()), binding()).await;
    let shell = "printf '%s\n' \"$$\"; exec sleep 600";
    let terminal: TerminalId = invoke(
        &mut client,
        Operation::TerminalOpen,
        Some(1),
        TerminalOpen {
            process: process("/bin/sh", &["-c", shell]),
            rows: 24,
            cols: 80,
        },
    )
    .await
    .unwrap();
    let pid = tokio::time::timeout(OBSERVE, async {
        loop {
            let reply: TerminalOutput = invoke(
                &mut client,
                Operation::TerminalAttach,
                None,
                TerminalRead {
                    session: terminal.session,
                    cursor: 0,
                },
            )
            .await
            .unwrap();
            let text = std::str::from_utf8(reply.output.data.as_slice()).unwrap();
            if text.contains('\n') {
                break text.trim().parse::<i32>().unwrap();
            }
            client.progress().await;
        }
    })
    .await
    .unwrap();
    let _: Empty = invoke(&mut client, Operation::TerminalClose, Some(2), terminal)
        .await
        .unwrap();
    // Close signals at once; the agent collects the leader on a later tick
    // without blocking, after which the process ID is gone.
    let pid = rustix::process::Pid::from_raw(pid).unwrap();
    tokio::time::timeout(OBSERVE, async {
        while rustix::process::test_kill_process(pid) != Err(rustix::io::Errno::SRCH) {
            client.progress().await;
        }
    })
    .await
    .unwrap();
    drop(client);
    task.await.unwrap();
}

#[tokio::test]
async fn process_context_bounds_apply_before_spawn() {
    let root = workspace();
    let limits = Limits {
        env_entries: 1,
        env_bytes: 4,
        stdin_bytes: 2,
        ..Limits::default()
    };
    let (mut client, task) = memory(agent(root.path(), limits), binding()).await;
    let base = process("/bin/cat", &[]);
    for (index, spec) in [
        Process {
            env: [("A".into(), "x".into()), ("B".into(), "y".into())].into(),
            ..base.clone()
        },
        Process {
            env: [("A".into(), "1234".into())].into(),
            ..base.clone()
        },
        Process {
            stdin: Bytes::new(b"123".to_vec()).unwrap(),
            ..base.clone()
        },
    ]
    .into_iter()
    .enumerate()
    {
        assert_eq!(
            invoke::<CommandId>(
                &mut client,
                Operation::CommandsRun,
                Some(index as u64 + 1),
                spec
            )
            .await,
            Err(Error::InvalidRequest)
        );
    }
    drop(client);
    task.await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn live_agent_expires_idle_and_absolute_transfers_and_terminals() {
    for active in [false, true] {
        let root = workspace();
        let limits = Limits {
            idle_ms: 1_000,
            absolute_ms: 1_500,
            ..Limits::default()
        };
        let (mut client, task) = memory(agent(root.path(), limits), binding()).await;
        let upload: TransferPosition = invoke(
            &mut client,
            Operation::FilesUpload,
            Some(1),
            Upload::Begin(UploadBegin {
                path: "expired".into(),
                manifest: Manifest::of(b"ab"),
                replace: false,
                mode: 0o600,
            }),
        )
        .await
        .unwrap();
        let terminal: TerminalId = invoke(
            &mut client,
            Operation::TerminalOpen,
            Some(2),
            TerminalOpen {
                process: process("/bin/cat", &[]),
                rows: 24,
                cols: 80,
            },
        )
        .await
        .unwrap();
        let attach = TerminalRead {
            session: terminal.session,
            cursor: 0,
        };
        let _: TerminalOutput = invoke(&mut client, Operation::TerminalAttach, None, &attach)
            .await
            .unwrap();
        let status = Upload::Status(TransferId {
            transfer: upload.transfer,
        });
        if active {
            tokio::time::advance(Duration::from_millis(800)).await;
            let _: TransferPosition = invoke(
                &mut client,
                Operation::FilesUpload,
                Some(3),
                Upload::Chunk(UploadChunk {
                    transfer: upload.transfer,
                    offset: 0,
                    data: Bytes::new(vec![b'a']).unwrap(),
                }),
            )
            .await
            .unwrap();
            let _: Empty = invoke(
                &mut client,
                Operation::TerminalResize,
                Some(4),
                TerminalResize {
                    session: terminal.session,
                    rows: 25,
                    cols: 80,
                },
            )
            .await
            .unwrap();
            tokio::time::advance(Duration::from_millis(300)).await;
            assert_eq!(
                invoke::<TransferPosition>(&mut client, Operation::FilesUpload, None, &status)
                    .await
                    .unwrap()
                    .offset,
                1
            );
            let _: TerminalOutput = invoke(&mut client, Operation::TerminalAttach, None, &attach)
                .await
                .unwrap();
            tokio::time::advance(Duration::from_millis(450)).await;
        } else {
            tokio::time::advance(Duration::from_millis(1_100)).await;
        }
        assert_eq!(
            invoke::<TransferPosition>(&mut client, Operation::FilesUpload, None, status).await,
            Err(Error::NotFound)
        );
        assert_eq!(
            invoke::<TerminalOutput>(&mut client, Operation::TerminalAttach, None, attach).await,
            Err(Error::NotFound)
        );
        assert!(!root.path().join("expired").exists());
        drop(client);
        task.await.unwrap();
    }
}

#[path = "agent_conformance/network.rs"]
mod network;

/// The agent's own aborts must be acknowledged within the documented 10 s,
/// even while the node keeps the channel alive with Ping.
#[tokio::test(start_paused = true)]
async fn unacknowledged_agent_abort_closes_the_channel() {
    for acknowledge in [false, true] {
        let root = workspace();
        let (a, b) = tokio::io::duplex(8192);
        let (a_read, a_write) = tokio::io::split(a);
        let (b_read, b_write) = tokio::io::split(b);
        let task = tokio::spawn({
            let agent = agent(root.path(), Limits::default());
            async move {
                canaveral_agent::serve_with_tick(
                    &agent,
                    Some(binding()),
                    a_read,
                    a_write,
                    Duration::from_millis(1),
                )
                .await
            }
        });
        let mut client = Client::connect(b_read, b_write, binding()).await;
        // This agent serves no transfer binding and aborts the open.
        client
            .send(Message::StreamOpen {
                id: 1,
                binding: wire::StreamBinding::Transfer {
                    transfer: 1,
                    source: Side::Agent,
                    manifest: None,
                },
            })
            .await;
        assert_eq!(
            client.receive().await,
            Message::StreamAbort {
                id: 1,
                error: Error::CapabilityUnsupported,
            }
        );
        if acknowledge {
            client.send(Message::StreamAborted { id: 1 }).await;
        }
        let started = tokio::time::Instant::now();
        // Ping every 3 s for 15 s; the agent answers each until it closes.
        let mut answered = 0;
        for nonce in 1..=5 {
            tokio::time::sleep(Duration::from_secs(3)).await;
            let ping = Message::Ping { nonce };
            client.session.outgoing(&ping).unwrap();
            if wire::send(&mut client.writer, &ping, OBSERVE)
                .await
                .is_err()
            {
                break;
            }
            match wire::receive(&mut client.reader, OBSERVE).await {
                Ok(message) => {
                    assert_eq!(message, Message::Pong { nonce });
                    client.session.incoming(&message).unwrap();
                    answered += 1;
                }
                Err(_) => break,
            }
        }
        if acknowledge {
            assert_eq!(answered, 5);
            drop(client);
            assert_eq!(task.await.unwrap(), Err(Fault::Disconnected));
        } else {
            assert_eq!(answered, 3, "pings at 3, 6 and 9 s are answered");
            assert_eq!(
                task.await.unwrap(),
                Err(Fault::PeerDeadline(wire::DeadlineKind::AbortAck))
            );
            assert!(started.elapsed() < Duration::from_secs(13));
        }
    }
}

/// The abort deadline holds while the agent is blocked writing: a node that
/// stops reading after the agent's abort, while still sending Pings, fills
/// the pipe with Pongs. The agent must close with the abort-acknowledgement
/// fault within 10 s of the abort, not wait out the 30 s frame timeout. The
/// node sends fewer Pings than the agent's input queue holds, so the
/// agent's input-stall bound, which would close a node that keeps flooding
/// earlier, does not decide the outcome.
#[tokio::test(start_paused = true)]
async fn abort_deadline_caps_a_blocked_write() {
    let root = workspace();
    let (a, b) = tokio::io::duplex(1024);
    let (a_read, a_write) = tokio::io::split(a);
    let (b_read, b_write) = tokio::io::split(b);
    let task = tokio::spawn({
        let agent = agent(root.path(), Limits::default());
        async move {
            canaveral_agent::serve_with_tick(
                &agent,
                Some(binding()),
                a_read,
                a_write,
                Duration::from_millis(1),
            )
            .await
        }
    });
    let mut client = Client::connect(b_read, b_write, binding()).await;
    client
        .send(Message::StreamOpen {
            id: 1,
            binding: wire::StreamBinding::Transfer {
                transfer: 1,
                source: Side::Agent,
                manifest: None,
            },
        })
        .await;
    assert!(matches!(
        client.receive().await,
        Message::StreamAbort { id: 1, .. }
    ));
    let aborted = tokio::time::Instant::now();
    // Each Ping is valid once the agent has answered the previous one; the
    // node never reads the answers, so the agent's Pong write blocks once
    // the Pongs fill the pipe.
    let queue = wire::MAX_PENDING + wire::MAX_STREAMS * 3;
    let pong = wire::encode(&Message::Pong { nonce: 99 }).unwrap().len();
    let pings = 1024 / pong + 8;
    assert!(pings < queue, "{pings} Pings fit the input queue");
    for nonce in 1..=pings as u64 {
        let ping = Message::Ping { nonce };
        wire::send(&mut client.writer, &ping, OBSERVE)
            .await
            .unwrap();
    }
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert!(!task.is_finished(), "the blocked write holds the channel");
    assert_eq!(
        task.await.unwrap(),
        Err(Fault::PeerDeadline(wire::DeadlineKind::AbortAck))
    );
    assert!(
        aborted.elapsed() <= Duration::from_secs(10),
        "closed {:?} after the abort",
        aborted.elapsed()
    );
}

/// A target whose call stalls, as a file write whose `sync_all` blocks
/// would. Each call reports that it started and then blocks until released,
/// or for at most 30 s.
struct Stalling {
    advertisement: Advertisement,
    entered: Option<tokio::sync::oneshot::Sender<()>>,
    release: std::sync::mpsc::Receiver<()>,
    disconnected: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl Target for Stalling {
    fn advertisement(&self) -> &Advertisement {
        &self.advertisement
    }

    fn invoke(&mut self, _request: Request) -> Reply {
        if let Some(entered) = self.entered.take() {
            let _ = entered.send(());
        }
        let _ = self.release.recv_timeout(Duration::from_secs(30));
        Reply::Error(Error::Io)
    }
}

impl canaveral_agent::ServedTarget for Stalling {
    fn accepts(&self, _binding: &Binding) -> bool {
        true
    }

    fn disconnected(&mut self) {
        self.disconnected
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }
}

/// The abort deadline is hard: a target call that blocks for 30 s with an
/// abort outstanding cannot hold the channel open. It closes 10 s after the
/// abort, the reply the call returns at 30 s is never written, and
/// disconnect cleanup runs only after the transport was released.
#[tokio::test(start_paused = true)]
async fn abort_deadline_holds_while_a_target_call_blocks() {
    use std::sync::atomic::Ordering;
    use tokio::io::AsyncReadExt;
    let (entered, started) = tokio::sync::oneshot::channel();
    let (release, stalled) = std::sync::mpsc::channel();
    let disconnected = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let target = Shared::new(Stalling {
        advertisement: Advertisement {
            managed_staging: false,
            version: canaveral_capability::VERSION,
            operations: Vec::new(),
            limits: Limits::default(),
        },
        entered: Some(entered),
        release: stalled,
        disconnected: disconnected.clone(),
    });
    let (a, b) = tokio::io::duplex(8192);
    let (a_read, a_write) = tokio::io::split(a);
    let (b_read, b_write) = tokio::io::split(b);
    let task = tokio::spawn(async move {
        canaveral_agent::serve_with_tick(
            &target,
            Some(binding()),
            a_read,
            a_write,
            Duration::from_millis(1),
        )
        .await
    });
    let mut client = Client::connect(b_read, b_write, binding()).await;
    client
        .send(Message::StreamOpen {
            id: 1,
            binding: wire::StreamBinding::Transfer {
                transfer: 1,
                source: Side::Agent,
                manifest: None,
            },
        })
        .await;
    assert!(matches!(
        client.receive().await,
        Message::StreamAbort { id: 1, .. }
    ));
    let aborted = tokio::time::Instant::now();
    client
        .send(Message::Request {
            id: 1,
            request: Request::new(
                Operation::FilesStat,
                None,
                Path {
                    path: "stall".into(),
                },
            )
            .unwrap(),
        })
        .await;
    // The call is running on its blocking thread. The paused clock does not
    // move by itself meanwhile, so the test steps it.
    started.await.unwrap();
    let mut byte = [0; 1];
    tokio::time::advance(Duration::from_millis(9_990) - aborted.elapsed()).await;
    assert!(
        tokio::time::timeout(Duration::ZERO, client.reader.read(&mut byte))
            .await
            .is_err(),
        "nothing arrives and the channel is open before the deadline"
    );
    tokio::time::advance(Duration::from_millis(10)).await;
    assert_eq!(
        client.reader.read(&mut byte).await.unwrap(),
        0,
        "the channel closes at the deadline"
    );
    assert_eq!(aborted.elapsed(), Duration::from_secs(10));
    assert!(
        !disconnected.load(Ordering::SeqCst),
        "the transport is released before disconnect cleanup"
    );
    // The call returns at 30 s. Its reply is discarded, never written.
    tokio::time::advance(Duration::from_secs(20)).await;
    release.send(()).unwrap();
    assert_eq!(
        task.await.unwrap(),
        Err(Fault::PeerDeadline(wire::DeadlineKind::AbortAck))
    );
    assert!(disconnected.load(Ordering::SeqCst));
    let mut rest = Vec::new();
    client.reader.read_to_end(&mut rest).await.unwrap();
    assert!(rest.is_empty(), "no frame after the deadline");
}

/// The shipped executable checks the mount precondition at startup and
/// has no opt-out: with the former opt-out variable set, it still refuses
/// a temporary directory, before announcing a generation, and names the
/// reason.
#[tokio::test]
async fn executable_refuses_a_workspace_that_is_not_a_mount_root() {
    let root = workspace();
    let (uid, gid) = identity();
    let output = tokio::time::timeout(
        OBSERVE,
        tokio::process::Command::new(AGENT)
            .env("CANAVERAL_AGENT_UNVERIFIED_WORKSPACE", "1")
            .arg(root.path())
            .args([
                uid.to_string(),
                gid.to_string(),
                binding().target.to_string(),
            ])
            .stdin(Stdio::null())
            .output(),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(!output.status.success());
    assert!(output.stdout.is_empty(), "no generation is announced");
    assert_eq!(
        String::from_utf8_lossy(&output.stderr).trim(),
        StartError::WorkspaceNotMountRoot.to_string()
    );
}

/// The shipped binary has no path around the mount check under any feature
/// combination. This test build enables `unverified-workspace`, so it also
/// covers the case where the feature is on: the binary's source names no
/// opt-out and reads no environment, and the built artifact contains
/// neither the former opt-out variable nor the test helper's name.
#[test]
fn shipped_binary_has_no_workspace_opt_out() {
    let source = include_str!("../src/main.rs");
    let code: String = source
        .lines()
        .filter(|line| !line.trim_start().starts_with("//"))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(code.contains("executable::main(canaveral_agent::Agent::new)"));
    for forbidden in ["unverified", "Unverified", "env::", "env!", "cfg(", "with_"] {
        assert!(!code.contains(forbidden), "main.rs contains {forbidden}");
    }
    let executable = include_str!("../src/executable.rs");
    for forbidden in ["unverified", "env::var", "Precondition"] {
        assert!(
            !executable.contains(forbidden),
            "executable.rs contains {forbidden}"
        );
    }
    let artifact = std::fs::read(AGENT).unwrap();
    for forbidden in [
        &b"CANAVERAL_AGENT_UNVERIFIED_WORKSPACE"[..],
        b"canaveral-agent-unverified-test",
    ] {
        assert!(
            !artifact
                .windows(forbidden.len())
                .any(|window| window == forbidden),
            "the shipped artifact contains {}",
            String::from_utf8_lossy(forbidden)
        );
    }
}

/// Fill a pipe through `filler`, a descriptor that shares the write end's
/// open file description, until a write of even one byte would block. The
/// description's mode is left as it was. Returns the number of bytes.
fn fill_pipe(filler: &std::io::PipeWriter) -> usize {
    use rustix::fs::{fcntl_getfl, fcntl_setfl, OFlags};
    use std::io::Write;
    let flags = fcntl_getfl(filler).unwrap();
    fcntl_setfl(filler, flags | OFlags::NONBLOCK).unwrap();
    let mut filled = 0;
    let mut writer = filler;
    for size in [4096, 1] {
        loop {
            match writer.write(&vec![0; size]) {
                Ok(bytes) => filled += bytes,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(error) => panic!("{error}"),
            }
        }
    }
    fcntl_setfl(filler, flags).unwrap();
    filled
}

/// After the abort-acknowledgement deadline the agent begins at most one
/// further write call, of at most `MAX_WRITE_BYTES`, over a real pipe as in
/// stdio mode. The node stops reading after the agent's abort, the pipe is
/// filled so the agent's next frame blocks, and the deadline passes. The
/// reader then drains the pipe: it holds the filler and at most that one
/// bounded call, and end of file follows, because the agent's cancelled
/// write left no system call running that could complete once the pipe has
/// room.
#[tokio::test(start_paused = true)]
async fn at_most_one_bounded_write_after_the_abort_deadline_on_a_real_pipe() {
    use std::os::fd::OwnedFd;
    use tokio::io::AsyncReadExt;
    let root = workspace();
    let (read_end, write_end) = std::io::pipe().unwrap();
    let filler = write_end.try_clone().unwrap();
    let writer = canaveral_agent::stdio::NonBlocking::new(OwnedFd::from(write_end)).unwrap();
    let reader = canaveral_agent::stdio::NonBlocking::new(OwnedFd::from(read_end)).unwrap();
    let (a, b) = tokio::io::duplex(8192);
    let task = tokio::spawn({
        let agent = agent(root.path(), Limits::default());
        async move {
            canaveral_agent::serve_with_tick(
                &agent,
                Some(binding()),
                a,
                writer,
                Duration::from_millis(1),
            )
            .await
        }
    });
    let mut client = Client::connect(reader, b, binding()).await;
    client
        .send(Message::StreamOpen {
            id: 1,
            binding: wire::StreamBinding::Transfer {
                transfer: 1,
                source: Side::Agent,
                manifest: None,
            },
        })
        .await;
    assert!(matches!(
        client.receive().await,
        Message::StreamAbort { id: 1, .. }
    ));
    let aborted = tokio::time::Instant::now();
    let filled = fill_pipe(&filler);
    drop(filler);
    assert!(filled > 0);
    // The agent's Pong now blocks on the full pipe.
    let ping = Message::Ping { nonce: 1 };
    client.session.outgoing(&ping).unwrap();
    wire::send(&mut client.writer, &ping, OBSERVE)
        .await
        .unwrap();
    // Let the agent read the Ping and start its Pong, which blocks; time
    // does not move meanwhile. Then step the clock to the deadline (a
    // blocking-thread writer would hold the paused clock still).
    for _ in 0..20 {
        tokio::task::yield_now().await;
    }
    tokio::time::advance(Duration::from_secs(10)).await;
    assert_eq!(
        task.await.unwrap(),
        Err(Fault::PeerDeadline(wire::DeadlineKind::AbortAck))
    );
    assert_eq!(aborted.elapsed(), Duration::from_secs(10));
    // Drain: the filler, at most one bounded call, then end of file.
    // Real time from here: a child forked by a concurrent test can hold the
    // write end until its exec, and the paused clock would expire the bound
    // at once.
    tokio::time::resume();
    let mut drained = Vec::new();
    tokio::time::timeout(OBSERVE, client.reader.read_to_end(&mut drained))
        .await
        .unwrap()
        .unwrap();
    assert!(
        drained.len() >= filled && drained.len() - filled <= canaveral_agent::MAX_WRITE_BYTES,
        "at most one bounded write after the deadline: {} of {filled}",
        drained.len()
    );
    assert!(drained[..filled].iter().all(|byte| *byte == 0));
}

/// The state a recording target shares with its test.
#[derive(Clone, Default)]
struct Log(std::sync::Arc<std::sync::Mutex<Vec<String>>>);

impl Log {
    fn push(&self, event: impl Into<String>) {
        self.0.lock().unwrap().push(event.into());
    }

    fn events(&self) -> Vec<String> {
        self.0.lock().unwrap().clone()
    }
}

/// A target that records every call. The mutation with ID 1 reports that
/// it started and then blocks until released.
struct Recording {
    advertisement: Advertisement,
    log: Log,
    entered: Option<tokio::sync::oneshot::Sender<()>>,
    release: std::sync::mpsc::Receiver<()>,
}

impl Target for Recording {
    fn advertisement(&self) -> &Advertisement {
        &self.advertisement
    }

    fn invoke(&mut self, request: Request) -> Reply {
        let mutation = request.mutation.unwrap_or(0);
        self.log.push(format!("start {mutation}"));
        if mutation == 1 {
            if let Some(entered) = self.entered.take() {
                let _ = entered.send(());
            }
            let _ = self.release.recv_timeout(OBSERVE);
        }
        self.log.push(format!("end {mutation}"));
        Reply::Error(Error::Conflict)
    }
}

impl canaveral_agent::ServedTarget for Recording {
    fn accepts(&self, _binding: &Binding) -> bool {
        true
    }

    fn disconnected(&mut self) {
        self.log.push("disconnected");
    }
}

/// Work after close. Channel A runs mutation 1, which blocks holding the
/// target. Channel B has an unacknowledged abort and dispatches mutation 2,
/// which queues behind it. B's deadline passes and B closes. Mutation 2
/// never runs, and B's `disconnected` runs exactly once, after mutation 1
/// returns.
#[tokio::test(start_paused = true)]
async fn queued_call_never_runs_after_close() {
    use tokio::io::AsyncReadExt;
    let log = Log::default();
    let (entered, started) = tokio::sync::oneshot::channel();
    let (release, stalled) = std::sync::mpsc::channel();
    let shared = std::sync::Arc::new(Shared::new(Recording {
        advertisement: Advertisement {
            managed_staging: false,
            version: canaveral_capability::VERSION,
            operations: Vec::new(),
            limits: Limits::default(),
        },
        log: log.clone(),
        entered: Some(entered),
        release: stalled,
    }));
    // Ticks would also queue behind mutation 1; keep them out of the way.
    let quiet = Duration::from_secs(3_600);
    let serve = |shared: std::sync::Arc<Shared<Recording>>| {
        let (a, b) = tokio::io::duplex(8192);
        let (a_read, a_write) = tokio::io::split(a);
        let task = tokio::spawn(async move {
            canaveral_agent::serve_with_tick(&shared, Some(binding()), a_read, a_write, quiet).await
        });
        (b, task)
    };
    let mutation = |id: u64, mutation: u64| Message::Request {
        id,
        request: Request::new(
            Operation::FilesWrite,
            Some(mutation),
            Path {
                path: format!("m{mutation}"),
            },
        )
        .unwrap(),
    };
    let (a, a_task) = serve(shared.clone());
    let (a_read, a_write) = tokio::io::split(a);
    let mut first = Client::connect(a_read, a_write, binding()).await;
    first.progress().await;
    let (b, b_task) = serve(shared.clone());
    let (b_read, b_write) = tokio::io::split(b);
    let mut second = Client::connect(b_read, b_write, binding()).await;
    second.progress().await;
    second
        .send(Message::StreamOpen {
            id: 1,
            binding: wire::StreamBinding::Transfer {
                transfer: 1,
                source: Side::Agent,
                manifest: None,
            },
        })
        .await;
    assert!(matches!(
        second.receive().await,
        Message::StreamAbort { id: 1, .. }
    ));
    first.send(mutation(1, 1)).await;
    started.await.unwrap();
    // B reads mutation 2, answers the Ping, and in the same step dispatches
    // the mutation, whose call then waits for the target.
    second.send(mutation(1, 2)).await;
    second.progress().await;
    tokio::time::advance(Duration::from_secs(10)).await;
    let mut byte = [0; 1];
    assert_eq!(
        tokio::time::timeout(OBSERVE, second.reader.read(&mut byte))
            .await
            .unwrap()
            .unwrap(),
        0,
        "channel B closed at its deadline"
    );
    release.send(()).unwrap();
    assert_eq!(
        b_task.await.unwrap(),
        Err(Fault::PeerDeadline(wire::DeadlineKind::AbortAck))
    );
    // Give a queued call every chance to run.
    tokio::task::spawn_blocking(|| std::thread::sleep(Duration::from_millis(200)))
        .await
        .unwrap();
    let events = log.events();
    assert_eq!(
        events[..3],
        ["start 1", "end 1", "disconnected"],
        "B disconnects after mutation 1 returns"
    );
    assert!(
        !events.iter().any(|event| event.ends_with(" 2")),
        "mutation 2 never runs: {events:?}"
    );
    // Channel A's call completed and its reply was written. Once the test
    // is idle the paused clock reaches A's idle deadline, and A closes too.
    assert_eq!(
        first.receive().await,
        Message::Reply {
            id: 1,
            reply: Reply::Error(Error::Conflict),
        }
    );
    drop(first);
    assert!(matches!(
        a_task.await.unwrap(),
        Err(Fault::Disconnected | Fault::Idle)
    ));
    let events = log.events();
    assert!(!events.iter().any(|event| event.ends_with(" 2")));
    assert_eq!(
        events
            .iter()
            .filter(|event| *event == "disconnected")
            .count(),
        2,
        "exactly once per channel: {events:?}"
    );
}

/// Work after close when the `serve` future is dropped: channel A runs
/// mutation 1, which blocks holding the target, and channel B dispatches
/// mutation 2, which queues behind it. B's task is then aborted. Mutation 2
/// never runs, and B's `disconnected` runs exactly once, after mutation 1
/// returns.
#[tokio::test(start_paused = true)]
async fn aborted_serve_never_runs_a_queued_call() {
    let log = Log::default();
    let (entered, started) = tokio::sync::oneshot::channel();
    let (release, stalled) = std::sync::mpsc::channel();
    let shared = std::sync::Arc::new(Shared::new(Recording {
        advertisement: Advertisement {
            managed_staging: false,
            version: canaveral_capability::VERSION,
            operations: Vec::new(),
            limits: Limits::default(),
        },
        log: log.clone(),
        entered: Some(entered),
        release: stalled,
    }));
    let quiet = Duration::from_secs(3_600);
    let serve = |shared: std::sync::Arc<Shared<Recording>>| {
        let (a, b) = tokio::io::duplex(8192);
        let (a_read, a_write) = tokio::io::split(a);
        let task = tokio::spawn(async move {
            canaveral_agent::serve_with_tick(&shared, Some(binding()), a_read, a_write, quiet).await
        });
        (b, task)
    };
    let mutation = |id: u64, mutation: u64| Message::Request {
        id,
        request: Request::new(
            Operation::FilesWrite,
            Some(mutation),
            Path {
                path: format!("m{mutation}"),
            },
        )
        .unwrap(),
    };
    let (a, a_task) = serve(shared.clone());
    let (a_read, a_write) = tokio::io::split(a);
    let mut first = Client::connect(a_read, a_write, binding()).await;
    first.progress().await;
    let (b, b_task) = serve(shared.clone());
    let (b_read, b_write) = tokio::io::split(b);
    let mut second = Client::connect(b_read, b_write, binding()).await;
    second.progress().await;
    first.send(mutation(1, 1)).await;
    started.await.unwrap();
    // B reads mutation 2, answers the Ping, and in the same step dispatches
    // the mutation, whose call then waits for the target.
    second.send(mutation(1, 2)).await;
    second.progress().await;
    b_task.abort();
    assert!(b_task.await.unwrap_err().is_cancelled());
    release.send(()).unwrap();
    // Give the queued call and the cleanup every chance to run.
    for _ in 0..50 {
        tokio::task::spawn_blocking(|| std::thread::sleep(Duration::from_millis(10)))
            .await
            .unwrap();
        if log.events().len() >= 3 {
            break;
        }
    }
    tokio::task::spawn_blocking(|| std::thread::sleep(Duration::from_millis(100)))
        .await
        .unwrap();
    let events = log.events();
    assert_eq!(
        events,
        ["start 1", "end 1", "disconnected"],
        "B disconnects once, after mutation 1, and mutation 2 never runs"
    );
    assert_eq!(
        first.receive().await,
        Message::Reply {
            id: 1,
            reply: Reply::Error(Error::Conflict),
        }
    );
    drop(first);
    assert!(matches!(
        a_task.await.unwrap(),
        Err(Fault::Disconnected | Fault::Idle)
    ));
}

/// A target whose mutation 1 panics, recording every call.
struct Panicking {
    advertisement: Advertisement,
    log: Log,
}

impl Target for Panicking {
    fn advertisement(&self) -> &Advertisement {
        &self.advertisement
    }

    fn invoke(&mut self, request: Request) -> Reply {
        let mutation = request.mutation.unwrap_or(0);
        self.log.push(format!("start {mutation}"));
        if mutation == 1 {
            panic!("mutation 1 panics");
        }
        Reply::Error(Error::Conflict)
    }
}

impl canaveral_agent::ServedTarget for Panicking {
    fn accepts(&self, _binding: &Binding) -> bool {
        true
    }

    fn tick(&mut self) -> Result<()> {
        self.log.push("tick");
        Ok(())
    }

    fn disconnected(&mut self) {
        self.log.push("disconnected");
    }
}

/// A target call that panics is a failed call: the channel closes with
/// `Fault::Io`, the request pipelined behind it never starts, and
/// `disconnected` still runs exactly once, on the target as the panic left
/// it. A later channel on the same target starts no call either.
#[tokio::test]
async fn a_panicking_call_still_disconnects_once() {
    let log = Log::default();
    let shared = std::sync::Arc::new(Shared::new(Panicking {
        advertisement: Advertisement {
            managed_staging: false,
            version: canaveral_capability::VERSION,
            operations: Vec::new(),
            limits: Limits::default(),
        },
        log: log.clone(),
    }));
    let quiet = Duration::from_secs(3_600);
    let (a, b) = tokio::io::duplex(8192);
    let (a_read, a_write) = tokio::io::split(a);
    let task = tokio::spawn({
        let shared = shared.clone();
        async move {
            canaveral_agent::serve_with_tick(&shared, Some(binding()), a_read, a_write, quiet).await
        }
    });
    let (b_read, b_write) = tokio::io::split(b);
    let mut client = Client::connect(b_read, b_write, binding()).await;
    let mutation = |id: u64, mutation: u64| Message::Request {
        id,
        request: Request::new(
            Operation::FilesWrite,
            Some(mutation),
            Path {
                path: format!("m{mutation}"),
            },
        )
        .unwrap(),
    };
    client.send(mutation(1, 1)).await;
    client.send(mutation(2, 2)).await;
    assert_eq!(
        tokio::time::timeout(OBSERVE, task).await.unwrap().unwrap(),
        Err(Fault::Io)
    );
    // Ticks before the panic ran; nothing but cleanup runs after it.
    assert_eq!(since_panic(&log), ["start 1", "disconnected"]);
    // A later channel: its first call fails, it closes, and it too
    // disconnects once.
    let (a, b) = tokio::io::duplex(8192);
    let (a_read, a_write) = tokio::io::split(a);
    let later = tokio::spawn({
        let shared = shared.clone();
        async move {
            canaveral_agent::serve_with_tick(&shared, Some(binding()), a_read, a_write, quiet).await
        }
    });
    let (b_read, mut b_write) = tokio::io::split(b);
    let mut session = Session::new(Side::Node, binding()).unwrap();
    let hello = Message::Hello {
        versions: vec![wire::VERSION],
        contract_versions: vec![canaveral_capability::VERSION],
        binding: binding(),
    };
    session.outgoing(&hello).unwrap();
    // The channel can already have closed on its first tick.
    let _ = wire::send(&mut b_write, &hello, OBSERVE).await;
    assert_eq!(
        tokio::time::timeout(OBSERVE, later).await.unwrap().unwrap(),
        Err(Fault::Io)
    );
    drop(b_read);
    assert_eq!(
        since_panic(&log),
        ["start 1", "disconnected", "disconnected"]
    );
}

/// The events from the panicking call on.
fn since_panic(log: &Log) -> Vec<String> {
    let events = log.events();
    let start = events.iter().position(|event| event == "start 1").unwrap();
    events[start..].to_vec()
}
