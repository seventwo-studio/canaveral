#![cfg(any(target_os = "linux", target_os = "macos"))]

use canaveral_agent::Agent;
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
}

type MemoryClient = Client<
    tokio::io::ReadHalf<tokio::io::DuplexStream>,
    tokio::io::WriteHalf<tokio::io::DuplexStream>,
>;

async fn memory(agent: Agent, binding: Binding) -> (MemoryClient, JoinHandle<Agent>) {
    let (a, b) = tokio::io::duplex(8192);
    let (a_read, a_write) = tokio::io::split(a);
    let (b_read, b_write) = tokio::io::split(b);
    let agent_binding = binding.clone();
    let task = tokio::spawn(async move {
        let mut agent = agent;
        assert_eq!(
            canaveral_agent::serve(&mut agent, agent_binding, a_read, a_write).await,
            Err(Fault::Disconnected),
        );
        agent
    });
    (Client::connect(b_read, b_write, binding).await, task)
}

fn agent(root: &OsPath, limits: Limits) -> Agent {
    let (uid, gid) = identity();
    let binding = binding();
    Agent::with_limits(root, uid, gid, binding.target, binding.generation, limits).unwrap()
}

fn process(program: &str, args: &[&str]) -> Process {
    Process {
        program: program.into(),
        args: args.iter().map(|value| (*value).to_owned()).collect(),
        timeout_ms: 20_000,
    }
}

async fn suite(client: &mut impl Harness) {
    conformance::unsupported(client).await;
    conformance::files(client).await;
    conformance::processes(
        client,
        process("/bin/echo", &["literal ; arguments"]),
        process("/bin/cat", &["/dev/zero"]),
        process("/bin/cat", &[]),
    )
    .await;
}

#[tokio::test]
async fn in_process_conformance() {
    let root = workspace();
    let (mut client, task) = memory(agent(root.path(), Limits::default()), binding()).await;
    tokio::time::timeout(OBSERVE, suite(&mut client))
        .await
        .unwrap();
    drop(client);
    task.await.unwrap();
}

#[tokio::test]
async fn child_process_conformance() {
    let root = workspace();
    let (uid, gid) = identity();
    let binding = binding();
    let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_canaveral-agent"))
        .arg(root.path())
        .args([
            uid.to_string(),
            gid.to_string(),
            binding.target.to_string(),
            binding.generation.to_string(),
            binding.session.to_string(),
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut client = Client::connect(
        child.stdout.take().unwrap(),
        child.stdin.take().unwrap(),
        binding,
    )
    .await;
    tokio::time::timeout(OBSERVE, suite(&mut client))
        .await
        .unwrap();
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
            source: Side::Agent,
            manifest: None,
            terminal: Some(TerminalRead { session, cursor: 0 }),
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
        client.session.consumed(1, 4).unwrap();
        offset += 4;
    }
    client
        .send(Message::StreamAbort {
            id: 1,
            error: Error::Cancelled,
        })
        .await;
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
    assert_eq!(
        invoke::<FileInfo>(
            &mut client,
            Operation::FilesStat,
            None,
            Path {
                path: "socket".into()
            }
        )
        .await,
        Err(Error::InvalidPath)
    );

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
            process: process("/bin/echo", &["longer than the replay window"]),
            rows: 24,
            cols: 80,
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
        Err(Error::PermissionDenied)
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
            }
        )
        .await,
        Err(Error::LimitExceeded)
    );

    let begin = Upload::Begin(UploadBegin {
        path: "d".into(),
        manifest: Manifest::of(b""),
        replace: false,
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
