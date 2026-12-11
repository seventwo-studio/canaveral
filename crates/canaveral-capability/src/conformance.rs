//! Reusable transport-neutral assertions. Adapters provide a fresh workspace
//! and the executable fixtures from their own platform.

use super::*;
use std::future::Future;

pub mod lifecycle;
pub mod network;

pub mod property;
pub mod streams;

pub trait Harness {
    fn advertisement(&self) -> &Advertisement;
    fn call(&mut self, request: Request) -> impl Future<Output = Reply>;

    /// Yield to the adapter between observations of a running process.
    /// Use a scheduler yield or an event, never a fixed sleep.
    fn progress(&mut self) -> impl Future<Output = ()>;

    /// Whether the caller's channel still holds `stream` as a reservation
    /// from a stream-backed call.
    fn stream_reserved(&self, stream: u64) -> bool;
}

async fn call<T: serde::de::DeserializeOwned>(
    h: &mut impl Harness,
    op: Operation,
    mutation: Option<u64>,
    args: impl Serialize,
) -> Result<T> {
    h.call(Request::new(op, mutation, args).unwrap())
        .await
        .decode()
}

/// Well-formed version 1 arguments for `op`. A stream-backed call reserves
/// `stream`.
pub fn sample_arguments(op: Operation, stream: u64) -> Value {
    use Operation::*;
    let process = Process {
        program: "/bin/true".into(),
        args: Vec::new(),
        env: Default::default(),
        cwd: String::new(),
        stdin: Bytes::default(),
        timeout_ms: 1_000,
    };
    let value = match op {
        FilesList => serde_json::to_value(List {
            path: String::new(),
            cursor: None,
            limit: 1,
        }),
        FilesStat | FilesDelete => serde_json::to_value(Path { path: "x".into() }),
        FilesRead => serde_json::to_value(Read {
            path: "x".into(),
            offset: 0,
            limit: 1,
        }),
        FilesWrite => serde_json::to_value(Write {
            path: "x".into(),
            data: Bytes::default(),
            replace: false,
            mode: 0o600,
        }),
        FilesUpload => serde_json::to_value(Upload::Status(TransferId { transfer: 1 })),
        FilesDownload => serde_json::to_value(Download::Close(TransferId { transfer: 1 })),
        FilesMkdir => serde_json::to_value(Mkdir {
            path: "x".into(),
            mode: 0o700,
        }),
        TerminalOpen => serde_json::to_value(crate::TerminalOpen {
            process,
            rows: 24,
            cols: 80,
        }),
        TerminalAttach | TerminalReconnect => serde_json::to_value(TerminalRead {
            session: 1,
            cursor: 0,
        }),
        TerminalResize => serde_json::to_value(crate::TerminalResize {
            session: 1,
            rows: 24,
            cols: 80,
        }),
        TerminalWrite => serde_json::to_value(crate::TerminalWrite {
            session: 1,
            data: Bytes::default(),
        }),
        TerminalClose => serde_json::to_value(TerminalId { session: 1 }),
        CommandsRun => serde_json::to_value(process),
        CommandsInspect => serde_json::to_value(Inspect {
            command: 1,
            stdout: 0,
            stderr: 0,
        }),
        CommandsCancel => serde_json::to_value(CommandId { command: 1 }),
        DisplayOpen => serde_json::to_value(crate::DisplayOpen {
            max_width: 640,
            max_height: 480,
        }),
        DisplayFrames => serde_json::to_value(crate::DisplayFrames {
            view: 1,
            cursor: 0,
            control: stream,
        }),
        DisplayClose => serde_json::to_value(ViewId { view: 1 }),
        InputPointer => serde_json::to_value(Pointer {
            x: 0,
            y: 0,
            buttons: 0,
        }),
        InputKeys => serde_json::to_value(Keys {
            codes: vec!["KeyA".into()],
            pressed: true,
        }),
        InputText => serde_json::to_value(Text { text: "a".into() }),
        InputGestures => serde_json::to_value(Gestures {
            points: vec![GesturePoint {
                touch: 0,
                x: 0,
                y: 0,
                time_ms: 0,
            }],
        }),
        AccessibilityTree => serde_json::to_value(crate::AccessibilityTree {
            cursor: None,
            limit: 1,
        }),
        AccessibilityQuery => serde_json::to_value(crate::AccessibilityQuery {
            selector: "button".into(),
            cursor: None,
            limit: 1,
        }),
        AccessibilityAct => serde_json::to_value(crate::AccessibilityAct {
            node: "1".into(),
            action: "press".into(),
        }),
        AppsInstall => serde_json::to_value(AppInstall { path: "app".into() }),
        AppsLaunch | AppsTerminate => serde_json::to_value(AppId { app: "app".into() }),
        AppsList => serde_json::to_value(AppList {
            cursor: None,
            limit: 1,
        }),
        NetworkTunnel => serde_json::to_value(crate::NetworkTunnel { port: 443, stream }),
        NetworkForward => serde_json::to_value(crate::NetworkForward {
            port: 8443,
            control: stream,
        }),
        LifecycleStart | LifecycleStop | LifecycleRestart => serde_json::to_value(Empty {}),
        LifecycleSnapshot => serde_json::to_value(Snapshot {
            name: "snapshot".into(),
        }),
        LifecycleRestore => serde_json::to_value(SnapshotId {
            snapshot: "snapshot".into(),
        }),
        Unknown => serde_json::to_value(Empty {}),
    };
    value.unwrap()
}

/// Every unadvertised operation, called with well-formed arguments, answers
/// `capability_unsupported` and leaves no stream reservation behind.
pub async fn unsupported(h: &mut impl Harness) {
    let mut stream = 1_000_000;
    for &op in Operation::ALL.iter().chain([&Operation::Unknown]) {
        if h.advertisement().supports(op) {
            continue;
        }
        stream += 1;
        let request = Request {
            version: VERSION,
            operation: op,
            mutation: None,
            arguments: sample_arguments(op, stream),
        };
        if op != Operation::Unknown {
            assert_eq!(request.validate_arguments(), Ok(()), "{op:?}");
        }
        assert_eq!(
            h.call(request).await.decode::<Value>(),
            Err(Error::CapabilityUnsupported),
            "{op:?}"
        );
        assert!(!h.stream_reserved(stream), "{op:?} kept its reservation");
    }
}

pub async fn files(h: &mut impl Harness) {
    use Operation::*;
    let path = "contract-file".to_owned();
    let data = Bytes::new(b"first".to_vec()).unwrap();
    let write = Write {
        path: path.clone(),
        data: data.clone(),
        replace: false,
        mode: 0o600,
    };
    let written: Written = call(h, FilesWrite, Some(1), &write).await.unwrap();
    assert_eq!(written.bytes, 5);
    assert_eq!(
        call::<Written>(h, FilesWrite, Some(1), &write).await,
        Ok(written)
    );
    let replacement = Write {
        replace: true,
        mode: 0o600,
        ..write.clone()
    };
    assert_eq!(
        call::<Written>(h, FilesWrite, Some(1), &replacement).await,
        Err(Error::Conflict)
    );
    assert_eq!(
        call::<Written>(h, FilesWrite, Some(2), &write).await,
        Err(Error::Conflict)
    );
    let file: FileInfo = call(h, FilesStat, None, Path { path: path.clone() })
        .await
        .unwrap();
    assert_eq!((file.kind, file.bytes), (FileKind::File, 5));
    let entries: Page<FileInfo> = call(
        h,
        FilesList,
        None,
        List {
            path: String::new(),
            cursor: None,
            limit: 1,
        },
    )
    .await
    .unwrap();
    assert_eq!(entries.entries, vec![file]);
    assert_eq!(
        call::<Page<FileInfo>>(
            h,
            FilesList,
            None,
            List {
                path: String::new(),
                cursor: None,
                limit: u32::MAX,
            }
        )
        .await,
        Err(Error::LimitExceeded)
    );
    assert_eq!(
        call::<Page<FileInfo>>(
            h,
            FilesList,
            None,
            List {
                path: String::new(),
                cursor: Some("invalid".to_owned()),
                limit: 1,
            }
        )
        .await,
        Err(Error::CursorExpired)
    );
    assert_eq!(
        call::<FileInfo>(
            h,
            FilesStat,
            None,
            Path {
                path: "../outside".into()
            }
        )
        .await,
        Err(Error::InvalidPath)
    );

    let read = Read {
        path: path.clone(),
        offset: 0,
        limit: 5,
    };
    let range: ByteRange = call(h, FilesRead, None, &read).await.unwrap();
    assert_eq!(
        range,
        ByteRange {
            offset: 0,
            data,
            eof: true
        }
    );
    assert_eq!(
        call::<ByteRange>(
            h,
            FilesRead,
            None,
            Read {
                limit: u32::MAX,
                ..read.clone()
            }
        )
        .await,
        Err(Error::LimitExceeded)
    );
    assert_eq!(
        call::<ByteRange>(h, FilesRead, None, Read { offset: 6, ..read }).await,
        Err(Error::InvalidRequest)
    );

    let manifest = Manifest::of(b"second");
    let begin = UploadBegin {
        path: path.clone(),
        manifest: manifest.clone(),
        replace: true,
        mode: 0o600,
    };
    let too_large = UploadBegin {
        manifest: Manifest {
            bytes: h.advertisement().limits.transfer_bytes + 1,
            ..manifest.clone()
        },
        ..begin.clone()
    };
    assert_eq!(
        call::<TransferPosition>(h, FilesUpload, Some(3), Upload::Begin(too_large)).await,
        Err(Error::LimitExceeded)
    );
    let started: TransferPosition = call(h, FilesUpload, Some(4), Upload::Begin(begin.clone()))
        .await
        .unwrap();
    let transfer = started.transfer;
    assert_eq!(started.offset, 0);
    let first = UploadChunk {
        transfer,
        offset: 0,
        data: Bytes::new(b"sec".to_vec()).unwrap(),
    };
    let advanced: TransferPosition = call(h, FilesUpload, Some(5), Upload::Chunk(first.clone()))
        .await
        .unwrap();
    assert_eq!(advanced.offset, 3);
    assert_eq!(
        call::<TransferPosition>(h, FilesUpload, Some(6), Upload::Chunk(first)).await,
        Err(Error::InvalidRequest)
    );
    let cursor: TransferPosition = call(
        h,
        FilesUpload,
        None,
        Upload::Status(TransferId { transfer }),
    )
    .await
    .unwrap();
    assert_eq!(cursor.offset, 3);
    let _: TransferPosition = call(
        h,
        FilesUpload,
        Some(7),
        Upload::Chunk(UploadChunk {
            transfer,
            offset: cursor.offset,
            data: Bytes::new(b"ond".to_vec()).unwrap(),
        }),
    )
    .await
    .unwrap();
    let finished: TransferPosition = call(
        h,
        FilesUpload,
        Some(8),
        Upload::Finish(TransferId { transfer }),
    )
    .await
    .unwrap();
    assert_eq!(finished.offset, 6);
    let failed: TransferPosition = call(h, FilesUpload, Some(9), Upload::Begin(begin))
        .await
        .unwrap();
    assert_eq!(
        call::<TransferPosition>(
            h,
            FilesUpload,
            Some(10),
            Upload::Finish(TransferId {
                transfer: failed.transfer
            })
        )
        .await,
        Err(Error::IntegrityMismatch)
    );

    let open = Download::Open(DownloadOpen { path: path.clone() });
    let download: DownloadReady = call(h, FilesDownload, Some(11), open).await.unwrap();
    assert_eq!(download.manifest, manifest);
    let _: Written = call(h, FilesWrite, Some(12), replacement).await.unwrap();
    let mut verify = Verifier::new(download.manifest, 6).unwrap();
    for offset in [0, 3] {
        let args = DownloadRead {
            transfer: download.transfer,
            offset,
            limit: 3,
        };
        let chunk: ByteRange = call(h, FilesDownload, None, Download::Read(args.clone()))
            .await
            .unwrap();
        assert_eq!(chunk.eof, offset == 3);
        verify.chunk(chunk.offset, &chunk.data).unwrap();
        assert_eq!(
            call::<ByteRange>(
                h,
                FilesDownload,
                None,
                Download::Read(DownloadRead {
                    limit: u32::MAX,
                    ..args
                })
            )
            .await,
            Err(Error::LimitExceeded)
        );
    }
    verify.finish().unwrap();
    let _: Empty = call(
        h,
        FilesDownload,
        Some(13),
        Download::Close(TransferId {
            transfer: download.transfer,
        }),
    )
    .await
    .unwrap();
    if !h.advertisement().supports(FilesMkdir) {
        // An adapter without mkdir refuses it with the one stable error and
        // still pages and deletes the file it wrote.
        assert_eq!(
            call::<Empty>(
                h,
                FilesMkdir,
                Some(14),
                Mkdir {
                    path: "contract-directory".into(),
                    mode: 0o700
                }
            )
            .await,
            Err(Error::CapabilityUnsupported)
        );
        let only: Page<FileInfo> = call(
            h,
            FilesList,
            None,
            List {
                path: String::new(),
                cursor: None,
                limit: 1,
            },
        )
        .await
        .unwrap();
        assert_eq!(only.entries[0].name, path);
        assert!(only.cursor.is_none());
        let _: Empty = call(h, FilesDelete, Some(17), Path { path: path.clone() })
            .await
            .unwrap();
        assert_eq!(
            call::<Empty>(h, FilesDelete, Some(18), Path { path }).await,
            Err(Error::NotFound)
        );
        return;
    }
    let dir = "contract-directory".to_owned();
    assert_eq!(
        call::<Empty>(
            h,
            FilesMkdir,
            Some(14),
            Mkdir {
                path: dir.clone(),
                mode: 0o4700
            }
        )
        .await,
        Err(Error::InvalidRequest)
    );
    let _: Empty = call(
        h,
        FilesMkdir,
        Some(15),
        Mkdir {
            path: dir.clone(),
            mode: 0o700,
        },
    )
    .await
    .unwrap();
    let first: Page<FileInfo> = call(
        h,
        FilesList,
        None,
        List {
            path: String::new(),
            cursor: None,
            limit: 1,
        },
    )
    .await
    .unwrap();
    let next: Page<FileInfo> = call(
        h,
        FilesList,
        None,
        List {
            path: String::new(),
            cursor: first.cursor,
            limit: 1,
        },
    )
    .await
    .unwrap();
    assert_eq!(first.entries[0].name, dir);
    assert_eq!(first.entries[0].kind, FileKind::Directory);
    assert_eq!(next.entries[0].name, path);
    assert!(next.cursor.is_none());
    let _: Empty = call(h, FilesDelete, Some(16), Path { path: dir })
        .await
        .unwrap();
    let _: Empty = call(h, FilesDelete, Some(17), Path { path: path.clone() })
        .await
        .unwrap();
    assert_eq!(
        call::<Empty>(h, FilesDelete, Some(18), Path { path }).await,
        Err(Error::NotFound)
    );
}

pub async fn processes(h: &mut impl Harness, echo: Process, waiting: Process, terminal: Process) {
    use Operation::*;
    let command: CommandId = call(h, CommandsRun, Some(100), &echo).await.unwrap();
    let mut cursor = Inspect {
        command: command.command,
        stdout: 0,
        stderr: 0,
    };
    let mut output = Vec::new();
    loop {
        let status: CommandStatus = call(h, CommandsInspect, None, &cursor).await.unwrap();
        cursor.stdout += status.stdout.data.as_slice().len() as u64;
        cursor.stderr += status.stderr.data.as_slice().len() as u64;
        output.extend_from_slice(status.stdout.data.as_slice());
        if status.state == ProcessState::Exited && status.stdout.eof && status.stderr.eof {
            assert_eq!(status.code, Some(0));
            break;
        }
        h.progress().await;
    }
    assert_eq!(output, b"literal ; arguments\n");
    // Acknowledge the final bytes so the finished command releases its slot
    // on adapters that advertise only two.
    let acknowledged: CommandStatus = call(h, CommandsInspect, None, &cursor).await.unwrap();
    assert!(acknowledged.stdout.data.as_slice().is_empty() && acknowledged.stdout.eof);
    assert_eq!(
        call::<CommandStatus>(
            h,
            CommandsInspect,
            None,
            Inspect {
                stdout: u64::MAX,
                ..cursor
            }
        )
        .await,
        Err(Error::InvalidRequest)
    );
    let waiting: CommandId = call(h, CommandsRun, Some(101), waiting).await.unwrap();
    // OpenSSH can acknowledge exec before the child creates its process
    // group. Output proves the command has started and can receive a signal.
    let waiting_cursor = Inspect {
        command: waiting.command,
        stdout: 0,
        stderr: 0,
    };
    loop {
        let status: CommandStatus = call(h, CommandsInspect, None, &waiting_cursor)
            .await
            .unwrap();
        assert_eq!(status.state, ProcessState::Running);
        if !status.stdout.data.as_slice().is_empty() {
            break;
        }
        h.progress().await;
    }
    let _: Empty = call(h, CommandsCancel, Some(102), &waiting).await.unwrap();
    let cancelled: CommandStatus = call(
        h,
        CommandsInspect,
        None,
        Inspect {
            command: waiting.command,
            stdout: 0,
            stderr: 0,
        },
    )
    .await
    .unwrap();
    assert_eq!(cancelled.state, ProcessState::Cancelled);
    assert_eq!(
        call::<Empty>(
            h,
            CommandsCancel,
            Some(103),
            CommandId { command: u64::MAX }
        )
        .await,
        Err(Error::NotFound)
    );
    assert_eq!(
        call::<CommandId>(
            h,
            CommandsRun,
            Some(104),
            Process {
                timeout_ms: u32::MAX,
                ..echo
            }
        )
        .await,
        Err(Error::InvalidRequest)
    );

    let opened: TerminalId = call(
        h,
        TerminalOpen,
        Some(105),
        crate::TerminalOpen {
            process: terminal.clone(),
            rows: 24,
            cols: 80,
        },
    )
    .await
    .unwrap();
    let session = opened.session;
    let _: Empty = call(
        h,
        TerminalResize,
        Some(106),
        crate::TerminalResize {
            session,
            rows: 30,
            cols: 96,
        },
    )
    .await
    .unwrap();
    let attached: TerminalOutput =
        call(h, TerminalAttach, None, TerminalRead { session, cursor: 0 })
            .await
            .unwrap();
    assert_eq!(attached.output.offset, 0);
    let line = b"terminal conformance";
    let written: Written = call(
        h,
        TerminalWrite,
        Some(109),
        crate::TerminalWrite {
            session,
            data: Bytes::new([line.as_slice(), b"\n"].concat()).unwrap(),
        },
    )
    .await
    .unwrap();
    assert_eq!(written.bytes as usize, line.len() + 1);
    let mut cursor = 0;
    let mut replay = Vec::new();
    while !replay.windows(line.len()).any(|window| window == line) {
        let page: TerminalOutput = call(h, TerminalAttach, None, TerminalRead { session, cursor })
            .await
            .unwrap();
        assert!(!page.output.eof, "terminal exited before echoing input");
        replay.extend_from_slice(page.output.data.as_slice());
        cursor += page.output.data.as_slice().len() as u64;
        h.progress().await;
    }
    assert_eq!(
        call::<TerminalOutput>(
            h,
            TerminalAttach,
            None,
            TerminalRead {
                session,
                cursor: u64::MAX
            }
        )
        .await,
        Err(Error::InvalidRequest)
    );
    assert_eq!(
        call::<Empty>(
            h,
            TerminalResize,
            Some(110),
            crate::TerminalResize {
                session,
                rows: 0,
                cols: 96
            }
        )
        .await,
        Err(Error::InvalidRequest)
    );
    let _: Empty = call(h, TerminalClose, Some(111), &opened).await.unwrap();
    assert_eq!(
        call::<Empty>(h, TerminalClose, Some(112), &opened).await,
        Err(Error::NotFound)
    );
    assert_eq!(
        call::<Written>(
            h,
            TerminalWrite,
            Some(113),
            crate::TerminalWrite {
                session,
                data: Bytes::default()
            }
        )
        .await,
        Err(Error::NotFound)
    );
    assert_eq!(
        call::<TerminalId>(
            h,
            TerminalOpen,
            Some(114),
            crate::TerminalOpen {
                process: terminal,
                rows: 0,
                cols: 80
            }
        )
        .await,
        Err(Error::InvalidRequest)
    );
}

/// Populate the three named entries with a link, a second hard link to a
/// regular file, and a special file appropriate to the target.
pub async fn other_files(h: &mut impl Harness, names: [&str; 3]) {
    let list: Page<FileInfo> = call(
        h,
        Operation::FilesList,
        None,
        List {
            path: String::new(),
            cursor: None,
            limit: h.advertisement().limits.list_entries,
        },
    )
    .await
    .unwrap();
    for path in names {
        assert!(list
            .entries
            .iter()
            .any(|entry| entry.name == path && entry.kind == FileKind::Other));
        let info: FileInfo = call(h, Operation::FilesStat, None, Path { path: path.into() })
            .await
            .unwrap();
        assert_eq!(info.kind, FileKind::Other);
        assert_eq!(
            call::<ByteRange>(
                h,
                Operation::FilesRead,
                None,
                Read {
                    path: path.into(),
                    offset: 0,
                    limit: 1
                }
            )
            .await,
            Err(Error::InvalidPath),
        );
    }
}

pub trait ReconnectingHarness: Harness {
    fn reconnect(&mut self) -> impl Future<Output = ()>;
}

/// Fixtures supply a blocking process and a PTY echo process. The suite owns
/// the expected state transitions, upload offsets and resulting bytes.
pub async fn reconnecting(h: &mut impl ReconnectingHarness, waiting: Process, terminal: Process) {
    use Operation::*;
    let data = b"resumable";
    let manifest = Manifest::of(data);
    let path = "resume".to_owned();
    let begun: TransferPosition = call(
        h,
        FilesUpload,
        Some(1),
        Upload::Begin(UploadBegin {
            path: path.clone(),
            manifest: manifest.clone(),
            replace: false,
            mode: 0o640,
        }),
    )
    .await
    .unwrap();
    let transfer = begun.transfer;
    let _: TransferPosition = call(
        h,
        FilesUpload,
        Some(2),
        Upload::Chunk(UploadChunk {
            transfer,
            offset: 0,
            data: Bytes::new(data[..4].to_vec()).unwrap(),
        }),
    )
    .await
    .unwrap();
    let job: CommandId = call(h, CommandsRun, Some(3), waiting).await.unwrap();
    let terminal: TerminalId = call(
        h,
        TerminalOpen,
        Some(4),
        crate::TerminalOpen {
            process: terminal,
            rows: 24,
            cols: 80,
        },
    )
    .await
    .unwrap();
    let cursor = TerminalRead {
        session: terminal.session,
        cursor: 0,
    };
    let _: TerminalOutput = call(h, TerminalAttach, None, &cursor).await.unwrap();
    let _: Written = call(
        h,
        TerminalWrite,
        Some(5),
        crate::TerminalWrite {
            session: terminal.session,
            data: Bytes::new(b"proof\n".to_vec()).unwrap(),
        },
    )
    .await
    .unwrap();
    let before = loop {
        let reply: TerminalOutput = call(h, TerminalAttach, None, &cursor).await.unwrap();
        if reply
            .output
            .data
            .as_slice()
            .windows(5)
            .any(|bytes| bytes == b"proof")
        {
            break reply.output.data;
        }
        h.progress().await;
    };
    h.reconnect().await;
    let status: CommandStatus = call(
        h,
        CommandsInspect,
        None,
        Inspect {
            command: job.command,
            stdout: 0,
            stderr: 0,
        },
    )
    .await
    .unwrap();
    assert_eq!(status.state, ProcessState::Cancelled);
    let after: TerminalOutput = call(h, TerminalReconnect, Some(6), cursor).await.unwrap();
    assert!(after.output.data.as_slice().starts_with(before.as_slice()));
    let position: TransferPosition = call(
        h,
        FilesUpload,
        None,
        Upload::Status(TransferId { transfer }),
    )
    .await
    .unwrap();
    assert_eq!(position.offset, 4);
    let _: TransferPosition = call(
        h,
        FilesUpload,
        Some(7),
        Upload::Chunk(UploadChunk {
            transfer,
            offset: position.offset,
            data: Bytes::new(data[4..].to_vec()).unwrap(),
        }),
    )
    .await
    .unwrap();
    let finish = Upload::Finish(TransferId { transfer });
    let receipt: TransferPosition = call(h, FilesUpload, Some(8), &finish).await.unwrap();
    assert_eq!(receipt.offset, data.len() as u64);
    assert_eq!(
        call::<TransferPosition>(h, FilesUpload, Some(8), finish).await,
        Ok(receipt)
    );
    let range: ByteRange = call(
        h,
        FilesRead,
        None,
        Read {
            path: path.clone(),
            offset: 0,
            limit: data.len() as u32,
        },
    )
    .await
    .unwrap();
    assert_eq!(range.data.as_slice(), data);

    let wrong: TransferPosition = call(
        h,
        FilesUpload,
        Some(9),
        Upload::Begin(UploadBegin {
            path: path.clone(),
            manifest,
            replace: true,
            mode: 0o600,
        }),
    )
    .await
    .unwrap();
    let transfer = wrong.transfer;
    let _: TransferPosition = call(
        h,
        FilesUpload,
        Some(10),
        Upload::Chunk(UploadChunk {
            transfer,
            offset: 0,
            data: Bytes::new(vec![b'x'; data.len()]).unwrap(),
        }),
    )
    .await
    .unwrap();
    assert_eq!(
        call::<TransferPosition>(
            h,
            FilesUpload,
            Some(11),
            Upload::Finish(TransferId { transfer })
        )
        .await,
        Err(Error::IntegrityMismatch)
    );
    let range: ByteRange = call(
        h,
        FilesRead,
        None,
        Read {
            path,
            offset: 0,
            limit: data.len() as u32,
        },
    )
    .await
    .unwrap();
    assert_eq!(range.data.as_slice(), data);
    let _: Empty = call(h, TerminalClose, Some(12), terminal).await.unwrap();
}

/// The fixture emits a continuous byte stream without reading stdin.
pub async fn process_backpressure(h: &mut impl Harness, fixture: Process) {
    let limit = h.advertisement().limits.process_output_bytes;
    let slots = h.advertisement().limits.concurrent_commands;
    let mut ids = Vec::new();
    for mutation in 1..=u64::from(slots) {
        let id: CommandId = call(h, Operation::CommandsRun, Some(mutation), &fixture)
            .await
            .unwrap();
        ids.push(id);
    }
    let next = u64::from(slots) + 1;
    assert_eq!(
        call::<CommandId>(h, Operation::CommandsRun, Some(next), &fixture).await,
        Err(Error::LimitExceeded)
    );
    let mut inspect = Inspect {
        command: ids[0].command,
        stdout: u64::from(limit) + 1,
        stderr: 0,
    };
    assert_eq!(
        call::<CommandStatus>(h, Operation::CommandsInspect, None, &inspect).await,
        Err(Error::InvalidRequest)
    );
    inspect.stdout = 0;
    while inspect.stdout <= u64::from(limit) {
        let reply: CommandStatus = call(h, Operation::CommandsInspect, None, &inspect)
            .await
            .unwrap();
        assert_eq!(reply.state, ProcessState::Running);
        assert_eq!(reply.stdout.offset, inspect.stdout);
        inspect.stdout += reply.stdout.data.as_slice().len() as u64;
        h.progress().await;
    }
    for (offset, id) in ids.into_iter().enumerate() {
        let _: Empty = call(
            h,
            Operation::CommandsCancel,
            Some(next + 1 + offset as u64),
            id,
        )
        .await
        .unwrap();
    }
}

pub async fn process_timeout(h: &mut impl Harness, fixture: Process, expected: ProcessState) {
    let id: CommandId = call(h, Operation::CommandsRun, Some(1), fixture)
        .await
        .unwrap();
    loop {
        let status: CommandStatus = call(
            h,
            Operation::CommandsInspect,
            None,
            Inspect {
                command: id.command,
                stdout: 0,
                stderr: 0,
            },
        )
        .await
        .unwrap();
        match status.state {
            observed if observed == expected => return,
            ProcessState::Running => h.progress().await,
            other => panic!("unexpected process state {other:?}"),
        }
    }
}

/// Changes the workspace behind the adapter's back, as another process in
/// the guest could.
pub trait Workspace {
    /// The workspace root as an absolute guest path.
    fn root(&self) -> String;
    /// Rename the directory at `path` to a fresh location outside the
    /// workspace on the same filesystem.
    fn move_out(&mut self, path: &str);
    /// Replace `path` with a symbolic link to an outside copy of it.
    fn swap_for_link(&mut self, path: &str);
    /// Every entry below the outside locations with file contents, sorted.
    fn outside(&self) -> Vec<(String, Vec<u8>)>;
}

/// A file the kernel cannot execute directly fails with `invalid_request`
/// instead of running through a shell. The fixture would create a directory
/// if a shell ran it.
pub async fn direct_execution(h: &mut impl Harness, w: &impl Workspace) {
    use Operation::*;
    let script = Write {
        path: "plain-script".into(),
        data: Bytes::new(b"mkdir shell-ran\n".to_vec()).unwrap(),
        replace: false,
        mode: 0o755,
    };
    let _: Written = call(h, FilesWrite, Some(2_000), &script).await.unwrap();
    let program = Process {
        program: format!("{}/plain-script", w.root()),
        args: Vec::new(),
        env: Default::default(),
        cwd: String::new(),
        stdin: Bytes::default(),
        timeout_ms: 10_000,
    };
    assert_eq!(
        call::<CommandId>(h, CommandsRun, Some(2_001), &program).await,
        Err(Error::InvalidRequest)
    );
    assert_eq!(
        call::<TerminalId>(
            h,
            TerminalOpen,
            Some(2_002),
            crate::TerminalOpen {
                process: program,
                rows: 24,
                cols: 80,
            }
        )
        .await,
        Err(Error::InvalidRequest)
    );
    assert_eq!(
        call::<FileInfo>(
            h,
            FilesStat,
            None,
            Path {
                path: "shell-ran".into()
            }
        )
        .await,
        Err(Error::NotFound)
    );
}

/// A command ended by a signal reports that signal and no exit code.
pub async fn process_signal(h: &mut impl Harness, fixture: Process, signal: i32) {
    let command: CommandId = call(h, Operation::CommandsRun, Some(2_100), &fixture)
        .await
        .unwrap();
    let inspect = Inspect {
        command: command.command,
        stdout: 0,
        stderr: 0,
    };
    loop {
        let status: CommandStatus = call(h, Operation::CommandsInspect, None, &inspect)
            .await
            .unwrap();
        if status.state != ProcessState::Running {
            assert_eq!(
                (status.state, status.code, status.signal, status.failure),
                (ProcessState::Exited, None, Some(signal), None)
            );
            break;
        }
        h.progress().await;
    }
}

struct Mutations(u64);

impl Mutations {
    fn next(&mut self) -> Option<u64> {
        self.0 += 1;
        Some(self.0)
    }
}

/// Creates `boundary-N` with `depth` nested directories `a/b/c` and a file
/// `f` in the deepest one. Returns the deepest directory.
async fn boundary_tree(
    h: &mut impl Harness,
    m: &mut Mutations,
    serial: &mut u32,
    depth: usize,
) -> String {
    *serial += 1;
    let mut path = format!("boundary-{serial}");
    for part in [""]
        .into_iter()
        .chain(["a", "b", "c"].into_iter().take(depth))
    {
        if !part.is_empty() {
            path = format!("{path}/{part}");
        }
        let mkdir = Mkdir {
            path: path.clone(),
            mode: 0o700,
        };
        let _: Empty = call(h, Operation::FilesMkdir, m.next(), mkdir)
            .await
            .unwrap();
    }
    let write = Write {
        path: format!("{path}/f"),
        data: Bytes::new(b"inside".to_vec()).unwrap(),
        replace: false,
        mode: 0o600,
    };
    let _: Written = call(h, Operation::FilesWrite, m.next(), write)
        .await
        .unwrap();
    path
}

/// The second of two operations never reaches a directory that left the
/// workspace in between, and no operation follows a symbolic link at any
/// path component. Nothing outside the workspace changes.
pub async fn workspace_boundary(h: &mut impl Harness, w: &mut impl Workspace) {
    use Operation::*;
    let mut m = Mutations(3_000);
    let mut serial = 0;

    // A directory moved out between two operations. Operation 6 begins an
    // upload before the move and finishes it after.
    for operation in 0..BOUNDARY_OPERATIONS {
        let dir = boundary_tree(h, &mut m, &mut serial, 1).await;
        let mut upload = None;
        if operation == 6 {
            let begin = Upload::Begin(UploadBegin {
                path: format!("{dir}/new"),
                manifest: Manifest::of(b"x"),
                replace: false,
                mode: 0o600,
            });
            let begun: TransferPosition = call(h, FilesUpload, m.next(), begin).await.unwrap();
            let chunk = Upload::Chunk(UploadChunk {
                transfer: begun.transfer,
                offset: 0,
                data: Bytes::new(b"x".to_vec()).unwrap(),
            });
            let _: TransferPosition = call(h, FilesUpload, m.next(), chunk).await.unwrap();
            upload = Some(begun.transfer);
        }
        w.move_out(&dir);
        let before = w.outside();
        let result = boundary_operation(h, &mut m, operation, &dir, upload).await;
        assert_eq!(result, Err(Error::NotFound), "moved, operation {operation}");
        assert_eq!(w.outside(), before, "moved, operation {operation}");
    }

    // A symbolic link swapped in for each component of
    // `boundary-N/a/b/c/f`. Commands are skipped at the leaf, whose
    // directory is still inside the workspace.
    for component in 1..=5 {
        let leaf = component == 5;
        let operations = if leaf { 8 } else { BOUNDARY_OPERATIONS };
        for operation in 0..operations {
            let dir = boundary_tree(h, &mut m, &mut serial, 3).await;
            let target = if leaf {
                format!("{dir}/f")
            } else {
                dir.split('/').take(component).collect::<Vec<_>>().join("/")
            };
            w.swap_for_link(&target);
            let before = w.outside();
            let result = boundary_operation(h, &mut m, operation, &dir, None).await;
            let expected = match (leaf, operation) {
                (true, 0 | 1) => Ok(()),
                (true, 4) => Err(Error::Conflict),
                _ => Err(Error::InvalidPath),
            };
            assert_eq!(
                result, expected,
                "link at {component}, operation {operation}"
            );
            assert_eq!(
                w.outside(),
                before,
                "link at {component}, operation {operation}"
            );
        }
    }
}

const BOUNDARY_OPERATIONS: u8 = 10;

/// One operation on `dir` or its file `f`: list, stat, read, write, mkdir,
/// delete, upload, download, command and terminal. A stat that succeeds
/// must not report a file, and the commands would write `f` if they ran.
async fn boundary_operation(
    h: &mut impl Harness,
    m: &mut Mutations,
    operation: u8,
    dir: &str,
    upload: Option<u64>,
) -> Result<()> {
    use Operation::*;
    let file = format!("{dir}/f");
    let process = Process {
        program: "/bin/sh".into(),
        args: vec!["-c".into(), "echo escaped > f".into()],
        env: Default::default(),
        cwd: dir.into(),
        stdin: Bytes::default(),
        timeout_ms: 10_000,
    };
    let list = List {
        path: dir.into(),
        cursor: None,
        limit: 8,
    };
    let read = Read {
        path: file.clone(),
        offset: 0,
        limit: 8,
    };
    let write = Write {
        path: file.clone(),
        data: Bytes::new(b"replaced".to_vec()).unwrap(),
        replace: true,
        mode: 0o600,
    };
    let mkdir = Mkdir {
        path: file.clone(),
        mode: 0o700,
    };
    let transfer = match upload {
        Some(transfer) => Upload::Finish(TransferId { transfer }),
        None => Upload::Begin(UploadBegin {
            path: file.clone(),
            manifest: Manifest::of(b"x"),
            replace: true,
            mode: 0o600,
        }),
    };
    let download = Download::Open(DownloadOpen { path: file.clone() });
    let terminal = crate::TerminalOpen {
        process: process.clone(),
        rows: 24,
        cols: 80,
    };
    match operation {
        0 => call::<Page<FileInfo>>(h, FilesList, None, list)
            .await
            .map(drop),
        1 => call::<FileInfo>(h, FilesStat, None, Path { path: file })
            .await
            .map(|info| assert_ne!(info.kind, FileKind::File)),
        2 => call::<ByteRange>(h, FilesRead, None, read).await.map(drop),
        3 => call::<Written>(h, FilesWrite, m.next(), write)
            .await
            .map(drop),
        4 => call::<Empty>(h, FilesMkdir, m.next(), mkdir)
            .await
            .map(drop),
        5 => call::<Empty>(h, FilesDelete, m.next(), Path { path: file })
            .await
            .map(drop),
        6 => call::<Value>(h, FilesUpload, m.next(), transfer)
            .await
            .map(drop),
        7 => call::<DownloadReady>(h, FilesDownload, m.next(), download)
            .await
            .map(drop),
        8 => call::<CommandId>(h, CommandsRun, m.next(), process)
            .await
            .map(drop),
        _ => call::<TerminalId>(h, TerminalOpen, m.next(), terminal)
            .await
            .map(drop),
    }
}
