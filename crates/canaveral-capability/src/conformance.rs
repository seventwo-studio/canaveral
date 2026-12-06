//! Reusable transport-neutral assertions. Adapters provide a fresh workspace
//! and the executable fixtures from their own platform.

use super::*;
use std::future::Future;

pub trait Harness {
    fn advertisement(&self) -> &Advertisement;
    fn call(&mut self, request: Request) -> impl Future<Output = Reply>;

    /// Yield to the adapter between observations of a running process.
    /// Use a scheduler yield or an event, never a fixed sleep.
    fn progress(&mut self) -> impl Future<Output = ()>;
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

pub async fn unsupported(h: &mut impl Harness) {
    for &op in Operation::ALL.iter().chain([&Operation::Unknown]) {
        if !h.advertisement().supports(op) {
            assert_eq!(
                call::<Value>(h, op, None, Empty {}).await,
                Err(Error::CapabilityUnsupported),
                "{op:?}"
            );
        }
    }
}

pub struct OperationCase {
    pub success: Request,
    pub refusal: Request,
    pub refusal_error: Error,
    pub bounds: Request,
    pub bounds_error: Error,
    pub assert_success: fn(Value),
}

/// Adapters of additional capabilities supply target-specific successful and
/// failed fixtures. The matrix rejects missing, duplicate or unadvertised cases.
pub async fn matrix(h: &mut impl Harness, operations: &[Operation], cases: Vec<OperationCase>) {
    for op in operations {
        assert_eq!(
            cases
                .iter()
                .filter(|case| case.success.operation == *op)
                .count(),
            usize::from(h.advertisement().supports(*op)),
            "{op:?}"
        );
    }
    for case in cases {
        let op = case.success.operation;
        assert!(operations.contains(&op) && h.advertisement().supports(op));
        assert_eq!(case.refusal.operation, op);
        assert_eq!(case.bounds.operation, op);
        (case.assert_success)(h.call(case.success).await.decode().unwrap());
        assert_eq!(h.call(case.refusal).await, Reply::Error(case.refusal_error));
        assert_eq!(h.call(case.bounds).await, Reply::Error(case.bounds_error));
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
    };
    let written: Written = call(h, FilesWrite, Some(1), &write).await.unwrap();
    assert_eq!(written.bytes, 5);
    assert_eq!(
        call::<Written>(h, FilesWrite, Some(1), &write).await,
        Ok(written)
    );
    let replacement = Write {
        replace: true,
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
    let _: Empty = call(h, FilesDelete, Some(14), Path { path: path.clone() })
        .await
        .unwrap();
    assert_eq!(
        call::<Empty>(h, FilesDelete, Some(15), Path { path }).await,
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
    let restore: TerminalOutput = call(
        h,
        TerminalReconnect,
        Some(107),
        TerminalRead { session, cursor: 0 },
    )
    .await
    .unwrap();
    assert_eq!(restore.output.offset, 0);
    assert_eq!(
        call::<TerminalOutput>(
            h,
            TerminalReconnect,
            Some(108),
            TerminalRead { session, cursor: 0 }
        )
        .await,
        Err(Error::Conflict)
    );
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
