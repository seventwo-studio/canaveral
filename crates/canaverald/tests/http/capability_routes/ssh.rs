use super::ssh_fixture::{private, FixtureSsh, Mode};
use super::*;
use canaverald::{
    ProviderBindings, SshBinding, SshCredential, SshHostKey, SshKey, SshProjectSecret, SshProvider,
    SshSecretResolver, SshTransports, SshUnresolved,
};
use russh::keys::ssh_key::LineEnding;
use std::os::unix::fs::PermissionsExt;
use std::sync::atomic::{AtomicUsize, Ordering};

struct Host {
    target: LeaseTarget,
    ssh: Arc<SshProvider>,
}

impl TargetConnector for Host {
    fn connect(&self, _: LeaseTarget) -> CapabilityFuture<'_, AgentConnection> {
        panic!("SSH-only fixtures have no agent")
    }

    fn providers(&self, target: LeaseTarget) -> ProviderBindings {
        let mut providers = ProviderBindings::default();
        if target == self.target {
            self.ssh.bind(&mut providers);
        }
        providers
    }
}

struct Routes {
    server: CapabilityServer,
    fixture: Fixture,
    base: String,
    lease: EphemeralLease,
    key: Auth,
    _private: tempfile::TempDir,
}

impl Routes {
    async fn new(
        sftp: bool,
        rig: &FixtureSsh,
        credential: SshCredential,
        host_key: Option<SshHostKey>,
    ) -> Self {
        Self::with_credential(
            sftp,
            rig.endpoint.clone(),
            "fixture",
            |_| credential,
            host_key,
        )
        .await
    }

    async fn with_credential(
        sftp: bool,
        endpoint: Arc<dyn canaverald::SshEndpoint>,
        account: &str,
        credential: impl FnOnce(ProjectScope) -> SshCredential,
        host_key: Option<SshHostKey>,
    ) -> Self {
        Self::bounded(
            sftp,
            endpoint,
            account,
            credential,
            host_key,
            SshTransports::default(),
        )
        .await
    }

    async fn bounded(
        sftp: bool,
        endpoint: Arc<dyn canaverald::SshEndpoint>,
        account: &str,
        credential: impl FnOnce(ProjectScope) -> SshCredential,
        host_key: Option<SshHostKey>,
        transports: SshTransports,
    ) -> Self {
        Self::build(
            sftp, endpoint, account, credential, host_key, transports, true,
        )
        .await
    }

    async fn build(
        sftp: bool,
        endpoint: Arc<dyn canaverald::SshEndpoint>,
        account: &str,
        credential: impl FnOnce(ProjectScope) -> SshCredential,
        host_key: Option<SshHostKey>,
        transports: SshTransports,
        claim_lease: bool,
    ) -> Self {
        let fixture = Fixture::build().await;
        seed_ephemeral_matrix(&fixture, "submitEphemeral").await;
        let (base, lease) = reserve(&fixture, 2700, 2701, 1).await;
        let target = LeaseTarget {
            scope: canaveral_domain::LeaseScope {
                project: fixture.project,
                request_id: id(2700),
                lease_id: lease.id,
            },
            node: lease.node,
        };
        let private = tempfile::tempdir().unwrap();
        std::fs::set_permissions(private.path(), PermissionsExt::from_mode(0o700)).unwrap();
        let ssh = SshProvider::new(
            private.path(),
            SshBinding {
                target,
                execution: id(2702),
                account: account.into(),
                host_key,
                confined_files: sftp,
            },
            endpoint,
            credential(fixture.project),
            transports,
        )
        .unwrap();
        let server = start(
            fixture.s.clone(),
            fixture.node,
            Arc::new(Host { target, ssh }),
            ChangeSignal::default(),
        )
        .await;
        let key = if claim_lease {
            claim(&server, &fixture, &base).await
        } else {
            Auth::default()
        };
        Self {
            server,
            fixture,
            base,
            lease,
            key,
            _private: private,
        }
    }

    async fn client(&self) -> Harness<'_> {
        Harness::new(&self.server, self.base.clone(), self.key.clone()).await
    }

    async fn http_call(&self, ad: Uuid, request: cap::Request) -> Reply {
        self.server
            .send(
                Method::PUT,
                &format!(
                    "{}/capabilities/{}",
                    self.base,
                    request.operation.wire_name().unwrap()
                ),
                &self.key,
                Some(json!(CapabilityCall {
                    channel: ad,
                    request
                })),
                None,
            )
            .await
    }
}

fn key(seed: u8) -> (russh::keys::PrivateKey, SshCredential) {
    let source = private(seed, "fixture");
    let pem = source.to_openssh(LineEnding::LF).unwrap();
    let credential = SshCredential::Injected(Arc::new(SshKey::from_openssh(&pem).unwrap()));
    (source, credential)
}

async fn replay<T: serde::de::DeserializeOwned>(
    h: &mut Harness<'_>,
    operation: cap::Operation,
    mutation: u64,
    arguments: impl serde::Serialize,
) -> T {
    let call = cap::Request::new(operation, Some(mutation), arguments).unwrap();
    let reply = conformance::Harness::call(h, call.clone()).await;
    assert_eq!(conformance::Harness::call(h, call).await, reply);
    reply.decode().unwrap()
}

fn bytes(data: &[u8]) -> cap::Bytes {
    cap::Bytes::new(data.to_vec()).unwrap()
}

async fn inspect_until_complete(h: &mut Harness<'_>, command: u64) -> cap::CommandStatus {
    timeout(WAIT, async {
        loop {
            let status: cap::CommandStatus = h
                .invoke(
                    cap::Operation::CommandsInspect,
                    None,
                    cap::Inspect {
                        command,
                        stdout: 0,
                        stderr: 0,
                    },
                )
                .await
                .unwrap();
            if status.state != cap::ProcessState::Running {
                return status;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn ssh_commands_terminal_replay_exit_and_cancel_over_loopback() {
    use cap::Operation::*;
    let (key, credential) = key(32);
    let rig = FixtureSsh::new(key.public_key().clone(), false).await;
    let routes = Routes::new(false, &rig, credential, None).await;
    let mut h = routes.client().await;
    assert!(h.ad.advertisement.supports(TerminalReconnect));
    assert!(h.ad.advertisement.supports(CommandsRun));
    assert!(!h.ad.advertisement.supports(FilesRead));
    assert!(!h.ad.advertisement.supports(NetworkTunnel));
    timeout(WAIT, conformance::unsupported(&mut h))
        .await
        .unwrap();
    let id: cap::CommandId = replay(
        &mut h,
        CommandsRun,
        2,
        process("/bin/echo", &["literal ; $(still literal)"]),
    )
    .await;
    let exited = inspect_until_complete(&mut h, id.command).await;
    assert_eq!(exited.state, cap::ProcessState::Exited);
    assert_eq!(exited.code, Some(17));
    assert_eq!(
        exited.stdout.data.as_slice(),
        b"literal ; $(still literal)\n"
    );
    assert_eq!(exited.stderr.data.as_slice(), b"diagnostic");
    let id: cap::CommandId = replay(&mut h, CommandsRun, 3, process("/bin/sleep", &["100"])).await;
    replay::<cap::Empty>(&mut h, CommandsCancel, 4, id.clone()).await;
    assert_eq!(
        inspect_until_complete(&mut h, id.command).await.state,
        cap::ProcessState::Cancelled
    );

    let terminal: cap::TerminalId = replay(
        &mut h,
        TerminalOpen,
        5,
        cap::TerminalOpen {
            process: process("/bin/sh", &[]),
            rows: 24,
            cols: 80,
        },
    )
    .await;
    let first = timeout(WAIT, async {
        loop {
            let first: cap::TerminalOutput = h
                .invoke(
                    TerminalAttach,
                    None,
                    cap::TerminalRead {
                        session: terminal.session,
                        cursor: 0,
                    },
                )
                .await
                .unwrap();
            if !first.output.data.as_slice().is_empty() {
                break first;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(first.output.data.as_slice(), b"pty ready\n");
    let offset = first.output.data.as_slice().len() as u64;
    let _: cap::Empty = replay(
        &mut h,
        TerminalResize,
        6,
        cap::TerminalResize {
            session: terminal.session,
            cols: 100,
            rows: 30,
        },
    )
    .await;
    let written: cap::Written = replay(
        &mut h,
        TerminalWrite,
        7,
        cap::TerminalWrite {
            session: terminal.session,
            data: bytes(b"ping"),
        },
    )
    .await;
    assert_eq!(written.bytes, 4);
    h.change_socket().await;
    let resumed: cap::TerminalOutput = replay(
        &mut h,
        TerminalReconnect,
        8,
        cap::TerminalRead {
            session: terminal.session,
            cursor: 0,
        },
    )
    .await;
    assert_eq!(
        &resumed.output.data.as_slice()[..offset as usize],
        b"pty ready\n"
    );
    let echo = timeout(WAIT, async {
        loop {
            let echo: cap::TerminalOutput = h
                .invoke(
                    TerminalAttach,
                    None,
                    cap::TerminalRead {
                        session: terminal.session,
                        cursor: offset,
                    },
                )
                .await
                .unwrap();
            if !echo.output.data.as_slice().is_empty() {
                break echo;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(echo.output.data.as_slice(), b"ping");
    replay::<cap::Empty>(&mut h, TerminalClose, 9, terminal).await;
    assert_eq!(rig.counts.exec.load(Ordering::SeqCst), 3);
    assert_eq!(rig.counts.signal.load(Ordering::SeqCst), 1);
    assert_eq!(rig.counts.resize.load(Ordering::SeqCst), 1);
    assert_eq!(*rig.counts.windows.lock().unwrap(), [(100, 30)]);
    drop(h);
    routes.server.stop().await;
}

#[tokio::test]
async fn ssh_sftp_pages_files_transfers_and_symlink_refusals_over_unix() {
    use cap::Operation::*;
    let (key, credential) = key(33);
    let rig = FixtureSsh::new(key.public_key().clone(), true).await;
    let routes = Routes::new(true, &rig, credential, None).await;
    std::fs::write(rig.root.join("first"), b"abcdef").unwrap();
    std::os::unix::fs::symlink("first", rig.root.join("alias")).unwrap();
    std::os::unix::fs::symlink(".", rig.root.join("shortcut")).unwrap();
    let mut h = routes.client().await;
    assert!(h.ad.advertisement.supports(FilesUpload));
    assert!(!h.ad.advertisement.supports(FilesMkdir));
    let page: cap::Page<cap::FileInfo> = h
        .invoke(
            FilesList,
            None,
            cap::List {
                path: String::new(),
                cursor: None,
                limit: 1,
            },
        )
        .await
        .unwrap();
    assert_eq!(page.entries[0].name, "alias");
    assert_eq!(page.entries[0].kind, cap::FileKind::Other);
    let next: cap::Page<cap::FileInfo> = h
        .invoke(
            FilesList,
            None,
            cap::List {
                path: String::new(),
                cursor: page.cursor,
                limit: 2,
            },
        )
        .await
        .unwrap();
    assert_eq!(next.entries[0].name, "first");
    let file: cap::FileInfo = h
        .invoke(
            FilesStat,
            None,
            cap::Path {
                path: "first".into(),
            },
        )
        .await
        .unwrap();
    assert_eq!((file.kind, file.bytes), (cap::FileKind::File, 6));
    let read: cap::ByteRange = h
        .invoke(
            FilesRead,
            None,
            cap::Read {
                path: "first".into(),
                offset: 2,
                limit: 2,
            },
        )
        .await
        .unwrap();
    assert_eq!(read.data.as_slice(), b"cd");
    for path in ["../first", "/first", "alias", "shortcut/first"] {
        assert_eq!(
            h.invoke::<cap::ByteRange>(
                FilesRead,
                None,
                cap::Read {
                    path: path.into(),
                    offset: 0,
                    limit: 6,
                }
            )
            .await,
            Err(cap::Error::InvalidPath),
            "{path}"
        );
    }
    assert_eq!(
        h.invoke::<cap::Empty>(
            FilesDelete,
            Some(1),
            cap::Path {
                path: "alias".into()
            }
        )
        .await,
        Err(cap::Error::InvalidPath)
    );

    let write = |replace, data: &[u8]| cap::Write {
        path: "written".into(),
        data: bytes(data),
        replace,
        mode: 0o640,
    };
    let written: cap::Written = replay(&mut h, FilesWrite, 2, write(false, b"alpha")).await;
    assert_eq!(written.bytes, 5);
    let _: cap::Written = replay(&mut h, FilesWrite, 3, write(true, b"omega")).await;
    assert_eq!(std::fs::read(rig.root.join("written")).unwrap(), b"omega");
    let data = b"fixture transfer";
    let manifest = cap::Manifest::of(data);
    let upload: cap::TransferPosition = replay(
        &mut h,
        FilesUpload,
        4,
        cap::Upload::Begin(cap::UploadBegin {
            path: "uploaded".into(),
            manifest: manifest.clone(),
            replace: false,
            mode: 0o600,
        }),
    )
    .await;
    let uploaded: cap::TransferPosition = replay(
        &mut h,
        FilesUpload,
        5,
        cap::Upload::Chunk(cap::UploadChunk {
            transfer: upload.transfer,
            offset: 0,
            data: bytes(data),
        }),
    )
    .await;
    let progress: cap::TransferPosition = h
        .invoke(
            FilesUpload,
            None,
            cap::Upload::Status(cap::TransferId {
                transfer: upload.transfer,
            }),
        )
        .await
        .unwrap();
    assert_eq!(uploaded, progress);
    let finished: cap::TransferPosition = replay(
        &mut h,
        FilesUpload,
        6,
        cap::Upload::Finish(cap::TransferId {
            transfer: upload.transfer,
        }),
    )
    .await;
    assert_eq!(finished, progress);
    assert_eq!(std::fs::read(rig.root.join("uploaded")).unwrap(), data);
    let ready: cap::DownloadReady = replay(
        &mut h,
        FilesDownload,
        7,
        cap::Download::Open(cap::DownloadOpen {
            path: "uploaded".into(),
        }),
    )
    .await;
    assert_eq!(ready.manifest, manifest);
    let read: cap::ByteRange = h
        .invoke(
            FilesDownload,
            None,
            cap::Download::Read(cap::DownloadRead {
                transfer: ready.transfer,
                offset: 0,
                limit: 1024,
            }),
        )
        .await
        .unwrap();
    assert!(read.eof);
    assert_eq!(read.data.as_slice(), data);
    replay::<cap::Empty>(
        &mut h,
        FilesDownload,
        8,
        cap::Download::Close(cap::TransferId {
            transfer: ready.transfer,
        }),
    )
    .await;
    let bad: cap::TransferPosition = replay(
        &mut h,
        FilesUpload,
        9,
        cap::Upload::Begin(cap::UploadBegin {
            path: "corrupt".into(),
            manifest,
            replace: false,
            mode: 0o600,
        }),
    )
    .await;
    let _: cap::TransferPosition = replay(
        &mut h,
        FilesUpload,
        10,
        cap::Upload::Chunk(cap::UploadChunk {
            transfer: bad.transfer,
            offset: 0,
            data: bytes(&[0; 16]),
        }),
    )
    .await;
    assert_eq!(
        h.invoke::<cap::Empty>(
            FilesUpload,
            Some(11),
            cap::Upload::Finish(cap::TransferId {
                transfer: bad.transfer
            })
        )
        .await,
        Err(cap::Error::IntegrityMismatch)
    );
    assert!(!rig.root.join("corrupt").exists());
    let abort: cap::TransferPosition = replay(
        &mut h,
        FilesUpload,
        12,
        cap::Upload::Begin(cap::UploadBegin {
            path: "aborted".into(),
            manifest: cap::Manifest::of(&[]),
            replace: false,
            mode: 0o600,
        }),
    )
    .await;
    replay::<cap::Empty>(
        &mut h,
        FilesUpload,
        13,
        cap::Upload::Abort(cap::TransferId {
            transfer: abort.transfer,
        }),
    )
    .await;
    replay::<cap::Empty>(
        &mut h,
        FilesDelete,
        14,
        cap::Path {
            path: "uploaded".into(),
        },
    )
    .await;
    assert!(!rig.root.join("uploaded").exists());
    assert_eq!(rig.counts.commits.load(Ordering::SeqCst), 4);
    drop(h);
    routes.server.stop().await;
}

fn run_request(mutation: u64) -> cap::Request {
    cap::Request::new(
        cap::Operation::CommandsRun,
        Some(mutation),
        process("/bin/sleep", &["100"]),
    )
    .unwrap()
}

/// The shared process checks the agent passes, run over SSH.
async fn shared_processes(h: &mut Harness<'_>) {
    conformance::processes(
        h,
        process("/bin/echo", &["literal ; arguments"]),
        process("/bin/cat", &["/dev/zero"]),
        process("/bin/cat", &[]),
    )
    .await;
}

#[tokio::test]
async fn ssh_passes_the_shared_process_checks() {
    let (key, credential) = key(55);
    let rig = FixtureSsh::new(key.public_key().clone(), true).await;
    let routes = Routes::new(false, &rig, credential, None).await;
    let mut h = routes.client().await;
    timeout(WAIT, shared_processes(&mut h)).await.unwrap();
    assert_eq!(*rig.counts.windows.lock().unwrap(), [(96, 30)]);
    assert_eq!(rig.counts.signal.load(Ordering::SeqCst), 1);
    drop(h);
    routes.server.stop().await;
}

#[tokio::test]
async fn ssh_close_without_exit_reports_unknown() {
    let (key, credential) = key(61);
    let rig = FixtureSsh::new(key.public_key().clone(), true).await;
    rig.mode.send_replace(Mode::CloseWithoutExit);
    let routes = Routes::new(false, &rig, credential, None).await;
    let mut h = routes.client().await;
    let command = h
        .invoke::<cap::CommandId>(
            cap::Operation::CommandsRun,
            Some(1),
            process("/bin/sleep", &["100"]),
        )
        .await
        .unwrap()
        .command;
    let status = inspect_until_complete(&mut h, command).await;
    assert_eq!(status.state, cap::ProcessState::Unknown);
    assert_eq!(status.code, None);
    assert_eq!(status.failure, None);
    routes.server.stop().await;
}

#[tokio::test]
async fn ssh_process_timeout_without_an_exit_report_is_unknown() {
    let (key, credential) = key(69);
    let rig = FixtureSsh::new(key.public_key().clone(), true).await;
    rig.mode.send_replace(Mode::IgnoreKill);
    let routes = Routes::new(false, &rig, credential, None).await;
    let mut h = routes.client().await;
    let mut spec = process("/bin/sleep", &["100"]);
    spec.timeout_ms = 250;
    timeout(
        WAIT,
        conformance::process_timeout(&mut h, spec, cap::ProcessState::Unknown),
    )
    .await
    .unwrap();
    transports_closed(&rig, 1).await;
    routes.server.stop().await;
}

#[tokio::test]
async fn ssh_exit_evidence_survives_deadline_without_channel_close() {
    let (key, credential) = key(62);
    let rig = FixtureSsh::new(key.public_key().clone(), true).await;
    rig.mode.send_replace(Mode::ExitWithoutClose);
    let routes = Routes::new(false, &rig, credential, None).await;
    let mut h = routes.client().await;
    let mut spec = process("/bin/sleep", &["100"]);
    spec.timeout_ms = 250;
    let command = h
        .invoke::<cap::CommandId>(cap::Operation::CommandsRun, Some(1), spec)
        .await
        .unwrap()
        .command;
    let status = inspect_until_complete(&mut h, command).await;
    assert_eq!(status.state, cap::ProcessState::Exited);
    assert_eq!(status.code, Some(19));
    routes.server.stop().await;
}

#[tokio::test]
async fn ssh_cancel_without_exit_report_cannot_succeed() {
    let (key, credential) = key(63);
    let rig = FixtureSsh::new(key.public_key().clone(), true).await;
    rig.mode.send_replace(Mode::IgnoreKill);
    let routes = Routes::new(false, &rig, credential, None).await;
    let ad = target(&routes.server, &routes.base, &routes.key).await;
    let mut spec = process("/bin/sleep", &["100"]);
    spec.timeout_ms = 500;
    let request = cap::Request::new(cap::Operation::CommandsRun, Some(1), spec).unwrap();
    let command: cap::CommandId =
        serde_json::from_value(routes.http_call(ad.channel, request).await.json()).unwrap();
    let cancel = cap::Request::new(cap::Operation::CommandsCancel, Some(2), command).unwrap();
    routes
        .http_call(ad.channel, cancel)
        .await
        .code(ErrorCode::CapabilityChannelLost);
    assert!(rig.counts.signal.load(Ordering::SeqCst) >= 1);
    routes.server.stop().await;
}

#[tokio::test]
async fn ssh_cancel_after_an_exit_status_keeps_trailing_output() {
    use cap::Operation::*;
    let (key, credential) = key(57);
    let rig = FixtureSsh::new(key.public_key().clone(), true).await;
    rig.mode.send_replace(Mode::ExitThenTail);
    let routes = Routes::new(false, &rig, credential, None).await;
    let mut h = routes.client().await;
    let id: cap::CommandId = h
        .invoke(CommandsRun, Some(1), process("/bin/sleep", &["100"]))
        .await
        .unwrap();
    // The command already reported exit status 0; cancel has its evidence.
    h.invoke::<cap::Empty>(
        CommandsCancel,
        Some(2),
        cap::CommandId {
            command: id.command,
        },
    )
    .await
    .unwrap();
    rig.counts.release.notify_one();
    let status = inspect_until_complete(&mut h, id.command).await;
    assert_eq!(status.state, cap::ProcessState::Exited);
    assert_eq!(status.code, Some(0));
    assert_eq!(status.stdout.data.as_slice(), b"headtail");
    assert!(status.stdout.eof);
    routes.server.stop().await;
}

#[tokio::test]
async fn ssh_acknowledged_cancel_closes_its_channel_and_transport() {
    use cap::Operation::*;
    let (key, credential) = key(58);
    let rig = FixtureSsh::new(key.public_key().clone(), true).await;
    rig.mode.send_replace(Mode::SignalThenTail);
    let routes = Routes::new(false, &rig, credential, None).await;
    let mut h = routes.client().await;
    let first: cap::CommandId = h
        .invoke(CommandsRun, Some(1), process("/bin/sleep", &["100"]))
        .await
        .unwrap();
    h.invoke::<cap::Empty>(
        CommandsCancel,
        Some(2),
        cap::CommandId {
            command: first.command,
        },
    )
    .await
    .unwrap();
    // The server reported the signal but never closes the channel.
    let cancelled: cap::CommandStatus = h
        .invoke(
            CommandsInspect,
            None,
            cap::Inspect {
                command: first.command,
                stdout: 4,
                stderr: 0,
            },
        )
        .await
        .unwrap();
    assert_eq!(cancelled.state, cap::ProcessState::Cancelled);
    // Later output is discarded, so the node closes the channel and the
    // job's transport itself instead of waiting for the deadline.
    transports_closed(&rig, 1).await;
    assert_eq!(rig.counts.channel_closes.load(Ordering::SeqCst), 1);
    // Evicting the drained command later finds nothing left open, and the
    // next command dials a transport of its own.
    for mutation in [3, 4] {
        let _: cap::CommandId = h
            .invoke(CommandsRun, Some(mutation), process("/bin/sleep", &["100"]))
            .await
            .unwrap();
    }
    assert_eq!(rig.counts.connected.load(Ordering::SeqCst), 3);
    assert_eq!(rig.counts.channel_closes.load(Ordering::SeqCst), 1);
    routes.server.stop().await;
}

#[tokio::test]
async fn ssh_finished_commands_keep_their_slot_until_output_is_acknowledged() {
    use cap::Operation::*;
    let (key, credential) = key(64);
    let rig = FixtureSsh::new(key.public_key().clone(), true).await;
    let routes = Routes::new(false, &rig, credential, None).await;
    let mut h = routes.client().await;
    let spec = process("/bin/echo", &["literal ; $(still literal)"]);
    let mut commands = Vec::new();
    for mutation in 1..=2 {
        let id: cap::CommandId = h.invoke(CommandsRun, Some(mutation), &spec).await.unwrap();
        commands.push(id.command);
    }
    for &command in &commands {
        assert_eq!(
            inspect_until_complete(&mut h, command).await.state,
            cap::ProcessState::Exited
        );
    }
    assert_eq!(
        h.invoke::<cap::CommandId>(CommandsRun, Some(3), &spec)
            .await,
        Err(cap::Error::LimitExceeded)
    );
    let status = inspect_until_complete(&mut h, commands[0]).await;
    let _: cap::CommandStatus = h
        .invoke(
            CommandsInspect,
            None,
            cap::Inspect {
                command: commands[0],
                stdout: status.stdout.data.as_slice().len() as u64,
                stderr: status.stderr.data.as_slice().len() as u64,
            },
        )
        .await
        .unwrap();
    let _: cap::CommandId = h.invoke(CommandsRun, Some(4), &spec).await.unwrap();
    routes.server.stop().await;
}

#[tokio::test]
async fn ssh_pty_bad_dimensions_and_rejection_leave_no_open_channel() {
    use cap::Operation::*;
    let (key, credential) = key(65);
    let rig = FixtureSsh::new(key.public_key().clone(), true).await;
    let routes = Routes::new(false, &rig, credential, None).await;
    let mut h = routes.client().await;
    let mut args = cap::TerminalOpen {
        process: process("/bin/sh", &[]),
        rows: 0,
        cols: 80,
    };
    assert_eq!(
        h.invoke::<cap::TerminalId>(TerminalOpen, Some(1), &args)
            .await,
        Err(cap::Error::InvalidRequest)
    );
    assert_eq!(rig.counts.channel_opens.load(Ordering::SeqCst), 0);
    assert_eq!(rig.counts.connected.load(Ordering::SeqCst), 0);
    rig.mode.send_replace(Mode::RejectPty);
    args.rows = 24;
    assert_eq!(
        h.invoke::<cap::TerminalId>(TerminalOpen, Some(2), &args)
            .await,
        Err(cap::Error::CapabilityUnsupported)
    );
    timeout(WAIT, async {
        while rig.counts.channel_closes.load(Ordering::SeqCst) != 1 {
            rig.counts.entered.notified().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(rig.counts.channel_opens.load(Ordering::SeqCst), 1);
    assert_eq!(rig.counts.exec.load(Ordering::SeqCst), 0);
    transports_closed(&rig, 1).await;
    routes.server.stop().await;
}

/// Advance the runtime clock one second at a time. The node samples its clock
/// every second and ends capability sessions when the store clock shows no
/// progress for five, so one large jump can close the session under test.
/// Between steps, wait until the wall clock has moved so the next sample
/// observes store-clock progress.
async fn advance_with_fresh_clock(seconds: u64) {
    for _ in 0..seconds {
        let wall = std::time::SystemTime::now();
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(1)).await;
        tokio::time::resume();
        while wall.elapsed().unwrap_or_default() < Duration::from_millis(2) {
            tokio::task::yield_now().await;
        }
    }
}

/// Moving the runtime clock makes the node's last clock sample stale, so it
/// refuses new capability streams with `ephemeral_clock_unavailable` until its
/// sampler runs again. Open the next socket once the node admits it.
async fn socket_after_clock_jump(h: &mut Harness<'_>) {
    h.change_socket().await;
    let socket = timeout(WAIT, async {
        loop {
            match ws_protocol(h.server, &h.base, &h.key, STREAM_PROTOCOL).await {
                Ok(socket) => break socket,
                Err(tokio_tungstenite::tungstenite::Error::Http(response))
                    if response.status() == 503
                        && response.body().as_ref().is_some_and(|body| {
                            String::from_utf8_lossy(body).contains("ephemeral_clock_unavailable")
                        }) =>
                {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                Err(error) => panic!("capability stream refused: {error}"),
            }
        }
    })
    .await
    .expect("the node must sample its clock again after the jump");
    h.socket = Some(socket);
}

#[tokio::test]
async fn ssh_both_terminal_routes_refuse_a_stale_reattachment() {
    use cap::Operation::*;
    let (key, credential) = key(66);
    let rig = FixtureSsh::new(key.public_key().clone(), true).await;
    let routes = Routes::new(false, &rig, credential, None).await;
    let mut h = routes.client().await;
    let mut other = routes.client().await;
    let mut spec = process("/bin/sh", &[]);
    spec.timeout_ms = 80_000;
    let terminal: cap::TerminalId = h
        .invoke(
            TerminalOpen,
            Some(1),
            cap::TerminalOpen {
                process: spec,
                rows: 24,
                cols: 80,
            },
        )
        .await
        .unwrap();
    let request = cap::TerminalRead {
        session: terminal.session,
        cursor: 0,
    };
    let _: cap::TerminalOutput = h.invoke(TerminalAttach, None, &request).await.unwrap();

    advance_with_fresh_clock(20).await;
    socket_after_clock_jump(&mut other).await;
    let _: cap::TerminalOutput = other.invoke(TerminalAttach, None, &request).await.unwrap();
    h.change_socket().await;
    other.change_socket().await;

    advance_with_fresh_clock(10).await;
    socket_after_clock_jump(&mut h).await;
    socket_after_clock_jump(&mut other).await;
    assert_eq!(
        h.invoke::<cap::TerminalOutput>(TerminalAttach, None, &request)
            .await,
        Err(cap::Error::CursorExpired)
    );
    assert_eq!(
        other
            .invoke::<cap::TerminalOutput>(TerminalReconnect, Some(2), &request)
            .await,
        Err(cap::Error::CursorExpired)
    );
    routes.server.stop().await;
}

fn write_request(mutation: u64) -> cap::Request {
    cap::Request::new(
        cap::Operation::FilesWrite,
        Some(mutation),
        cap::Write {
            path: "existing".into(),
            mode: 0o600,
            replace: true,
            data: bytes(b"new"),
        },
    )
    .unwrap()
}

#[tokio::test]
async fn ssh_sftp_lost_rename_reply_is_held_without_a_second_commit() {
    let (key, credential) = key(67);
    let rig = FixtureSsh::new(key.public_key().clone(), true).await;
    std::fs::write(rig.root.join("existing"), b"old").unwrap();
    let routes = Routes::new(true, &rig, credential, None).await;
    let ad = target(&routes.server, &routes.base, &routes.key).await;
    rig.mode.send_replace(Mode::SftpRenameLost);
    routes
        .http_call(ad.channel, write_request(1))
        .await
        .code(ErrorCode::CapabilityChannelLost);
    assert_eq!(std::fs::read(rig.root.join("existing")).unwrap(), b"new");
    rig.mode.send_replace(Mode::Ready);
    let replacement = target(&routes.server, &routes.base, &routes.key).await;
    assert_ne!(replacement.channel, ad.channel);
    routes
        .http_call(replacement.channel, write_request(1))
        .await
        .code(ErrorCode::CapabilityUnavailable);
    assert_eq!(rig.counts.commits.load(Ordering::SeqCst), 1);
    routes.server.stop().await;
}

#[tokio::test]
async fn ssh_unresolved_records_are_read_before_removal_and_removal_waits_for_providers() {
    let (key, credential) = key(54);
    let rig = FixtureSsh::new(key.public_key().clone(), true).await;
    std::fs::write(rig.root.join("existing"), b"old").unwrap();
    let routes = Routes::new(true, &rig, credential, None).await;
    let ad = target(&routes.server, &routes.base, &routes.key).await;
    rig.mode.send_replace(Mode::ExecUnknown);
    routes
        .http_call(ad.channel, run_request(1))
        .await
        .code(ErrorCode::CapabilityChannelLost);
    rig.mode.send_replace(Mode::SftpRenameLost);
    let files = target(&routes.server, &routes.base, &routes.key).await;
    routes
        .http_call(files.channel, write_request(2))
        .await
        .code(ErrorCode::CapabilityChannelLost);
    let execution = id(2702);
    let private = routes._private.path().to_path_buf();
    // The bound provider holds the execution; removal is refused.
    assert_eq!(
        SshProvider::remove_execution(&private, execution)
            .unwrap_err()
            .kind(),
        std::io::ErrorKind::WouldBlock
    );
    let Routes {
        server, _private, ..
    } = routes;
    server.stop().await;

    let held = [
        format!("ssh-{execution}.exec-0.pending"),
        format!("ssh-{execution}.host-key"),
        format!("ssh-{execution}.lock"),
        format!("ssh-{execution}.publish-0.pending"),
    ];
    assert_eq!(private_state(&private), held);
    // Another execution's state in the same directory is left alone.
    let other = id(2703);
    std::fs::write(private.join(format!("ssh-{other}.host-key")), [0; 32]).unwrap();

    // Reading changes nothing, so a crash before the supervisor records the
    // outcomes loses nothing.
    let unresolved = SshProvider::unresolved_execution(&private, execution).unwrap();
    assert_eq!(
        SshProvider::unresolved_execution(&private, execution).unwrap(),
        unresolved
    );
    let [SshUnresolved::Command { mutation: 1 }, SshUnresolved::Publication { record }] =
        unresolved.as_slice()
    else {
        panic!("unexpected unresolved records: {unresolved:?}");
    };
    assert_eq!(record["attempt"], 2);
    assert_eq!(record["destination"], "existing");
    assert_eq!(record["replace"], true);
    assert!(record["staging"].is_string());
    let mut unchanged = held.to_vec();
    unchanged.push(format!("ssh-{other}.host-key"));
    unchanged.sort();
    assert_eq!(private_state(&private), unchanged);

    SshProvider::remove_execution(&private, execution).unwrap();
    assert_eq!(private_state(&private), [format!("ssh-{other}.host-key")]);
    assert_eq!(
        SshProvider::unresolved_execution(&private, execution).unwrap(),
        []
    );
    SshProvider::remove_execution(&private, execution).unwrap();
    assert_eq!(
        SshProvider::unresolved_execution(&private, Uuid::nil())
            .unwrap_err()
            .kind(),
        std::io::ErrorKind::InvalidInput
    );
}

fn private_state(dir: &Path) -> Vec<String> {
    let mut names: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

#[tokio::test]
async fn ssh_sftp_checks_eof_slots_scan_and_atomic_replace() {
    use cap::Operation::*;
    let (key, credential) = key(68);
    let rig = FixtureSsh::new(key.public_key().clone(), true).await;
    std::fs::write(rig.root.join("existing"), b"old").unwrap();
    std::fs::create_dir(rig.root.join("large")).unwrap();
    for index in 0..1025 {
        std::fs::File::create(rig.root.join("large").join(index.to_string())).unwrap();
    }
    rig.mode.send_replace(Mode::SftpNoReplace);
    let routes = Routes::new(true, &rig, credential, None).await;
    let mut h = routes.client().await;
    assert_eq!(
        h.invoke::<cap::ByteRange>(
            FilesRead,
            None,
            cap::Read {
                path: "existing".into(),
                offset: 4,
                limit: 1,
            }
        )
        .await,
        Err(cap::Error::InvalidRequest)
    );
    let eof: cap::ByteRange = h
        .invoke(
            FilesRead,
            None,
            cap::Read {
                path: "existing".into(),
                offset: 3,
                limit: 1,
            },
        )
        .await
        .unwrap();
    assert!(eof.eof && eof.data.as_slice().is_empty());
    routes
        .http_call(h.ad.channel, write_request(1))
        .await
        .code(ErrorCode::CapabilityUnsupported);
    let open = cap::Download::Open(cap::DownloadOpen {
        path: "existing".into(),
    });
    for mutation in [2, 3] {
        let _: cap::DownloadReady = h
            .invoke(FilesDownload, Some(mutation), &open)
            .await
            .unwrap();
    }
    assert_eq!(
        h.invoke::<cap::DownloadReady>(FilesDownload, Some(4), &open)
            .await,
        Err(cap::Error::LimitExceeded)
    );
    assert_eq!(
        h.invoke::<cap::Page<cap::FileInfo>>(
            FilesList,
            None,
            cap::List {
                path: "large".into(),
                cursor: None,
                limit: 1,
            }
        )
        .await,
        Err(cap::Error::LimitExceeded)
    );
    assert_eq!(std::fs::read(rig.root.join("existing")).unwrap(), b"old");
    routes.server.stop().await;
}

#[tokio::test]
async fn ssh_changed_host_key_is_refused_before_authentication_and_unknown_exec_is_held() {
    let (key, credential) = key(36);
    let rig = FixtureSsh::new(key.public_key().clone(), true).await;
    let routes = Routes::new(true, &rig, credential, None).await;
    let ad = target(&routes.server, &routes.base, &routes.key).await;
    rig.mode.send_replace(Mode::ExecUnknown);
    routes
        .http_call(ad.channel, run_request(1))
        .await
        .code(ErrorCode::CapabilityChannelLost);
    assert_eq!(rig.counts.exec.load(Ordering::SeqCst), 1);
    assert_eq!(rig.counts.auth.load(Ordering::SeqCst), 1);
    let execution = id(2702);
    assert_eq!(
        private_state(routes._private.path()),
        [
            format!("ssh-{execution}.exec-0.pending"),
            format!("ssh-{execution}.host-key"),
            format!("ssh-{execution}.lock"),
        ]
    );
    assert_eq!(
        std::fs::metadata(
            routes
                ._private
                .path()
                .join(format!("ssh-{}.host-key", id(2702)))
        )
        .unwrap()
        .len(),
        32
    );

    // Reopen under the same execution with the same server key first.
    // The restarted channel cannot blindly execute another command.
    rig.mode.send_replace(Mode::Ready);
    let retry = target(&routes.server, &routes.base, &routes.key).await;
    assert_ne!(retry.channel, ad.channel);
    routes
        .http_call(retry.channel, run_request(1))
        .await
        .code(ErrorCode::CapabilityUnavailable);
    assert_eq!(rig.counts.exec.load(Ordering::SeqCst), 1);

    // Recreate the provider to force verification against the disk pin
    // rather than the live SSH socket or the in-memory fingerprint.
    let pin = routes._private.path().to_path_buf();
    let fixture = routes.fixture;
    let base = routes.base;
    let token = routes.key;
    let target_scope = LeaseTarget {
        scope: canaveral_domain::LeaseScope {
            project: fixture.project,
            request_id: id(2700),
            lease_id: routes.lease.id,
        },
        node: routes.lease.node,
    };
    routes.server.stop().await;
    for changed in [false, true] {
        let auth_before = rig.counts.auth.load(Ordering::SeqCst);
        if changed {
            *rig.host.lock().unwrap() = private(39, "");
        }
        let provider = SshProvider::new(
            &pin,
            SshBinding {
                target: target_scope,
                execution: id(2702),
                account: "fixture".into(),
                host_key: None,
                confined_files: true,
            },
            rig.endpoint.clone(),
            SshCredential::Injected(Arc::new(
                SshKey::from_openssh(&key.to_openssh(LineEnding::LF).unwrap()).unwrap(),
            )),
            SshTransports::default(),
        )
        .unwrap();
        let server = start(
            fixture.s.clone(),
            fixture.node,
            Arc::new(Host {
                target: target_scope,
                ssh: provider,
            }),
            ChangeSignal::default(),
        )
        .await;
        let new = target(&server, &base, &token).await;
        let call = CapabilityCall {
            channel: new.channel,
            request: run_request(1),
        };
        server
            .send(
                Method::PUT,
                &format!("{base}/capabilities/commands.run"),
                &token,
                Some(json!(call)),
                None,
            )
            .await
            .code(ErrorCode::CapabilityUnavailable);
        // The held run opened no transport. A file call dials its own,
        // which verifies the server key against the disk pin.
        let stat = CapabilityCall {
            channel: new.channel,
            request: cap::Request::new(
                cap::Operation::FilesStat,
                None,
                cap::Path {
                    path: "absent".into(),
                },
            )
            .unwrap(),
        };
        server
            .send(
                Method::PUT,
                &format!("{base}/capabilities/files.stat"),
                &token,
                Some(json!(stat)),
                None,
            )
            .await
            .code(if changed {
                ErrorCode::CapabilitySshHostKeyChanged
            } else {
                ErrorCode::CapabilityNotFound
            });
        if changed {
            assert_eq!(rig.counts.auth.load(Ordering::SeqCst), auth_before);
        }
        assert_eq!(rig.counts.exec.load(Ordering::SeqCst), 1);
        server.stop().await;
    }
}

#[tokio::test]
async fn ssh_credential_and_attested_key_refusals_do_not_create_a_tofu_pin() {
    let (approved, _) = key(38);
    let rig = FixtureSsh::new(approved.public_key().clone(), false).await;
    let (_, wrong) = key(37);
    let routes = Routes::new(false, &rig, wrong, None).await;
    let ad = target(&routes.server, &routes.base, &routes.key).await;
    routes
        .http_call(ad.channel, run_request(1))
        .await
        .code(ErrorCode::CapabilityPermissionDenied);
    transports_closed(&rig, 1).await;
    assert_eq!(
        private_state(routes._private.path()),
        [format!("ssh-{}.lock", id(2702))]
    );
    assert_eq!(rig.counts.exec.load(Ordering::SeqCst), 0);
    routes.server.stop().await;

    let host =
        SshHostKey::from_openssh(&private(40, "").public_key().to_openssh().unwrap()).unwrap();
    let (_, credential) = key(38);
    let routes = Routes::new(false, &rig, credential, Some(host)).await;
    let ad = target(&routes.server, &routes.base, &routes.key).await;
    routes
        .http_call(ad.channel, run_request(1))
        .await
        .code(ErrorCode::CapabilitySshHostKeyChanged);
    assert_eq!(
        private_state(routes._private.path()),
        [format!("ssh-{}.lock", id(2702))]
    );
    assert_eq!(rig.counts.auth.load(Ordering::SeqCst), 1);
    transports_closed(&rig, 2).await;
    routes.server.stop().await;
}

#[tokio::test]
async fn ssh_output_flood_is_bounded_and_lease_end_closes_the_transport() {
    let (key, credential) = key(41);
    let rig = FixtureSsh::new(key.public_key().clone(), false).await;
    let mut routes = Routes::new(false, &rig, credential, None).await;
    let mut h = routes.client().await;
    timeout(
        WAIT,
        conformance::process_backpressure(&mut h, process("/bin/yes", &[])),
    )
    .await
    .expect("SSH command backpressure and cancel");
    let terminal: cap::TerminalId = h
        .invoke(
            cap::Operation::TerminalOpen,
            Some(6),
            cap::TerminalOpen {
                process: process("/bin/sh", &[]),
                rows: 24,
                cols: 80,
            },
        )
        .await
        .unwrap();
    let output: cap::TerminalOutput = h
        .invoke(
            cap::Operation::TerminalAttach,
            None,
            cap::TerminalRead {
                session: terminal.session,
                cursor: 0,
            },
        )
        .await
        .unwrap();
    assert!(output.output.data.as_slice().starts_with(b"pty ready") || !output.output.eof);
    let mut socket = h.socket.take().unwrap();
    let channel = h.ad.channel;
    drop(h);
    revoke(
        End::Release,
        &routes.fixture,
        &mut routes.server,
        &routes.lease,
        2700,
    )
    .await;
    assert_eq!(
        ws_frame(&mut socket).await["problem"]["code"],
        "capability_lease_ended"
    );
    // The two backpressure commands closed their transports when cancelled;
    // lease end closes the terminal's.
    transports_closed(&rig, 3).await;
    routes
        .http_call(channel, run_request(4))
        .await
        .code(ErrorCode::NotFound);
    assert_eq!(rig.counts.connected.load(Ordering::SeqCst), 3);
    routes.server.stop().await;
}

struct Secret {
    credential: String,
    reads: Arc<AtomicUsize>,
}

impl SshSecretResolver for Secret {
    fn resolve(
        &self,
        target: LeaseTarget,
        reference: SshProjectSecret,
    ) -> CapabilityFuture<'_, SshKey> {
        Box::pin(async move {
            assert_eq!(target.scope.project, reference.project);
            assert_eq!(reference.secret, id(2710));
            self.reads.fetch_add(1, Ordering::SeqCst);
            SshKey::from_openssh(&self.credential)
        })
    }
}

const SECRET_COMMENT: &str = "synthetic-project-secret-comment";
const SECRET_SEED: u8 = 51;

#[tokio::test]
async fn ssh_project_secret_worker() {
    if std::env::var_os("CANAVERAL_SSH_SECRET_SCAN").is_none() {
        return;
    }
    tracing_subscriber::fmt()
        .with_max_level(tracing::Level::TRACE)
        .with_ansi(false)
        .try_init()
        .unwrap();
    let key = private(SECRET_SEED, SECRET_COMMENT);
    let rig = FixtureSsh::new(key.public_key().clone(), true).await;
    let reads = Arc::new(AtomicUsize::new(0));
    let resolver = Arc::new(Secret {
        credential: key.to_openssh(LineEnding::LF).unwrap().to_string(),
        reads: reads.clone(),
    });
    let routes = Routes::with_credential(
        false,
        rig.endpoint.clone(),
        "fixture",
        |project| SshCredential::Project {
            reference: SshProjectSecret {
                project,
                secret: id(2710),
            },
            resolver: resolver.clone(),
        },
        None,
    )
    .await;
    let ad = target(&routes.server, &routes.base, &routes.key).await;
    let reply = routes.http_call(ad.channel, run_request(1)).await;
    reply.assert_status(200);
    println!("successful response {}", reply.json());
    assert_eq!(reads.load(Ordering::SeqCst), 1);
    routes.server.stop().await;

    let unapproved = Routes::with_credential(
        false,
        rig.endpoint.clone(),
        "fixture",
        |mut project| {
            project.project_id = id(999);
            SshCredential::Project {
                reference: SshProjectSecret {
                    project,
                    secret: id(2710),
                },
                resolver,
            }
        },
        None,
    )
    .await;
    let ad = target(&unapproved.server, &unapproved.base, &unapproved.key).await;
    let reply = unapproved.http_call(ad.channel, run_request(1)).await;
    reply.code(ErrorCode::CapabilityPermissionDenied);
    println!("refused response {}", reply.json());
    assert_eq!(reads.load(Ordering::SeqCst), 1);
    unapproved.server.stop().await;
}

#[tokio::test]
async fn ssh_project_secret_stays_out_of_captured_logs_and_responses() {
    let output = timeout(
        WAIT,
        tokio::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "capability_routes::ssh::ssh_project_secret_worker",
                "--nocapture",
            ])
            .env("CANAVERAL_SSH_SECRET_SCAN", "1")
            .kill_on_drop(true)
            .output(),
    )
    .await
    .unwrap()
    .unwrap();
    let captured = String::from_utf8_lossy(&output.stdout);
    let errors = String::from_utf8_lossy(&output.stderr);
    for marker in ["-----BEGIN OPENSSH PRIVATE KEY-----", SECRET_COMMENT] {
        assert!(
            !captured.contains(marker) && !errors.contains(marker),
            "credential bytes appeared in captured output"
        );
    }
    for line in private(SECRET_SEED, SECRET_COMMENT)
        .to_openssh(LineEnding::LF)
        .unwrap()
        .lines()
        .skip(1)
        .take(4)
    {
        assert!(
            !captured.contains(line) && !errors.contains(line),
            "credential bytes appeared in captured output"
        );
    }
    assert!(
        output.status.success(),
        "secret-scan worker failed with {}",
        output.status
    );
    assert!(captured.contains("successful response") && captured.contains("refused response"));
}

#[tokio::test]
async fn ssh_auth_channel_open_and_subsystem_phases_have_deadlines() {
    let fixtures = [
        Mode::AuthStall,
        Mode::ChannelStall,
        Mode::PtyStall,
        Mode::SubsystemStall,
        Mode::SftpVersionStall,
        Mode::SftpOversized,
    ];
    let tests = fixtures.into_iter().map(|mode| async move {
        let (key, credential) = key(51);
        let rig = FixtureSsh::new(key.public_key().clone(), false).await;
        rig.mode.send_replace(mode);
        let routes = Routes::new(true, &rig, credential, None).await;
        let ad = target(&routes.server, &routes.base, &routes.key).await;
        let request = match mode {
            Mode::SubsystemStall | Mode::SftpVersionStall | Mode::SftpOversized => {
                cap::Request::new(
                    cap::Operation::FilesStat,
                    None,
                    cap::Path {
                        path: "first".into(),
                    },
                )
                .unwrap()
            }
            Mode::PtyStall => cap::Request::new(
                cap::Operation::TerminalOpen,
                Some(1),
                cap::TerminalOpen {
                    process: process("/bin/sh", &[]),
                    rows: 24,
                    cols: 80,
                },
            )
            .unwrap(),
            _ => run_request(1),
        };
        let start = tokio::time::Instant::now();
        let reply = routes.http_call(ad.channel, request).await;
        let sftp_failed = matches!(
            mode,
            Mode::ChannelStall | Mode::SftpVersionStall | Mode::SftpOversized
        );
        reply.code(if sftp_failed {
            ErrorCode::CapabilityChannelLost
        } else {
            ErrorCode::CapabilityDeadlineExceeded
        });
        if mode == Mode::SftpOversized {
            assert!(start.elapsed() < Duration::from_secs(5));
        } else {
            assert!(start.elapsed() >= Duration::from_secs(5));
        }
        assert_eq!(rig.counts.exec.load(Ordering::SeqCst), 0);
        routes.server.stop().await;
    });
    futures_util::future::join_all(tests).await;
}

struct Capture(Arc<std::sync::Mutex<Vec<u8>>>);

impl std::io::Write for Capture {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Capture warnings as JSON lines on this test's thread. `#[tokio::test]`
/// runs every spawned task on that thread.
fn capture_warnings() -> (
    Arc<std::sync::Mutex<Vec<u8>>>,
    tracing::subscriber::DefaultGuard,
) {
    let output = Arc::new(std::sync::Mutex::new(Vec::new()));
    let writer = output.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::WARN)
        .json()
        .with_writer(move || Capture(writer.clone()))
        .finish();
    (output, tracing::subscriber::set_default(subscriber))
}

fn warnings(output: &std::sync::Mutex<Vec<u8>>) -> Vec<serde_json::Value> {
    output
        .lock()
        .unwrap()
        .split(|byte| *byte == b'\n')
        .filter(|line| !line.is_empty())
        .map(|line| serde_json::from_slice(line).unwrap())
        .collect()
}

#[tokio::test]
async fn ssh_rekey_closes_the_unverified_transport() {
    let (key, credential) = key(52);
    let (logs, _subscriber) = capture_warnings();
    let rig = FixtureSsh::new(key.public_key().clone(), false).await;
    rig.mode.send_replace(Mode::Rekey);
    let routes = Routes::new(false, &rig, credential, None).await;
    let mut h = routes.client().await;
    let id: cap::CommandId = h
        .invoke(
            cap::Operation::CommandsRun,
            Some(1),
            process("/bin/sleep", &["100"]),
        )
        .await
        .unwrap();
    assert_ne!(id.command, 0);
    timeout(WAIT, async {
        while rig.counts.closed.load(Ordering::SeqCst) != 1 {
            rig.counts.entered.notified().await;
        }
    })
    .await
    .expect("server-initiated rekey must close the transport");
    assert_eq!(rig.counts.exec.load(Ordering::SeqCst), 1);
    let retired: Vec<_> = warnings(&logs)
        .into_iter()
        .filter(|line| line["fields"]["condition"] == "ssh_transport_retired_at_rekey")
        .collect();
    assert_eq!(retired.len(), 1, "the operator must see the retirement");
    assert_eq!(retired[0]["level"], "WARN");
    assert_eq!(
        retired[0]["fields"]["lease_id"],
        routes.lease.id.to_string()
    );
    assert_eq!(
        retired[0]["fields"]["execution_id"],
        super::id(2702).to_string()
    );
    // The rekey retires only that job's transport. The command had no exit
    // report, so it is unknown and new commands stay held on the same
    // capability channel instead of running again.
    rig.mode.send_replace(Mode::Ready);
    let status = inspect_until_complete(&mut h, id.command).await;
    assert_eq!(status.state, cap::ProcessState::Unknown);
    routes
        .http_call(h.ad.channel, run_request(2))
        .await
        .code(ErrorCode::CapabilityUnavailable);
    assert_eq!(rig.counts.exec.load(Ordering::SeqCst), 1);
    assert_eq!(rig.counts.connected.load(Ordering::SeqCst), 1);
    routes.server.stop().await;
}

#[tokio::test]
async fn ssh_refuses_every_channel_the_server_opens_toward_the_node() {
    let (key, credential) = key(53);
    let rig = FixtureSsh::new(key.public_key().clone(), true).await;
    rig.mode.send_replace(Mode::OpenTowardNode);
    let routes = Routes::new(false, &rig, credential, None).await;
    let mut h = routes.client().await;
    let id: cap::CommandId = h
        .invoke(
            cap::Operation::CommandsRun,
            Some(1),
            process("/bin/sleep", &["100"]),
        )
        .await
        .unwrap();
    timeout(WAIT, async {
        while rig.counts.reverse.lock().unwrap().len() < 7 {
            rig.counts.entered.notified().await;
        }
    })
    .await
    .expect("the fixture must try every server-opened channel type");
    let outcomes = rig.counts.reverse.lock().unwrap().clone();
    let kinds: Vec<_> = outcomes.iter().map(|(kind, _)| *kind).collect();
    assert_eq!(
        kinds,
        [
            "session",
            "agent",
            "x11",
            "direct-tcpip",
            "forwarded-tcpip",
            "direct-streamlocal",
            "forwarded-streamlocal"
        ]
    );
    for (kind, outcome) in &outcomes {
        assert_eq!(
            outcome, "refused AdministrativelyProhibited",
            "{kind} channel from the guest"
        );
    }
    // Refusing the guest's channels leaves the node's own transport usable.
    rig.mode.send_replace(Mode::Ready);
    h.invoke::<cap::Empty>(
        cap::Operation::CommandsCancel,
        Some(2),
        cap::CommandId {
            command: id.command,
        },
    )
    .await
    .unwrap();
    let status = inspect_until_complete(&mut h, id.command).await;
    assert_eq!(status.state, cap::ProcessState::Cancelled);
    // The cancel travelled over the job's transport after the refusals; once
    // acknowledged, that transport closes.
    transports_closed(&rig, 1).await;
    routes.server.stop().await;
}

/// Wait until the fixture has seen `count` transports end, then check none
/// is still open.
async fn transports_closed(rig: &FixtureSsh, count: usize) {
    transports_settled(rig, count, 0).await;
}

/// Wait until the fixture has seen `closed` transports end, then check that
/// exactly `open` remain.
async fn transports_settled(rig: &FixtureSsh, closed: usize, open: usize) {
    timeout(WAIT, async {
        while rig.counts.closed.load(Ordering::SeqCst) < closed {
            rig.counts.entered.notified().await;
        }
    })
    .await
    .expect("every ended job transport must close");
    assert_eq!(rig.counts.closed.load(Ordering::SeqCst), closed);
    assert_eq!(rig.counts.connected.load(Ordering::SeqCst), closed + open);
}

#[tokio::test]
async fn ssh_stalled_reader_blocks_only_its_own_job() {
    use cap::Operation::*;
    let (key, credential) = key(75);
    let rig = FixtureSsh::new(key.public_key().clone(), true).await;
    let routes = Routes::new(false, &rig, credential, None).await;
    let mut h = routes.client().await;
    // Nobody reads this command, so its output buffer fills and its reader
    // stops while the server keeps sending.
    let stalled: cap::CommandId = h
        .invoke(CommandsRun, Some(1), process("/bin/cat", &["/dev/urandom"]))
        .await
        .unwrap();
    timeout(WAIT, async {
        while rig.counts.flooded.load(Ordering::SeqCst) < 256 * 1024 {
            rig.counts.entered.notified().await;
        }
    })
    .await
    .expect("the flood must outrun the unread output buffer");
    // A second command on the same target streams 1 MiB and exits. On a
    // shared transport its output would interleave with the flood, and the
    // unread channel's full queue would stop the transport after about
    // 288 KiB of the flood: 128 KiB buffered, one 32 KiB message waiting for
    // room and four queued.
    let streamed: cap::CommandId = h
        .invoke(CommandsRun, Some(2), process("/bin/cat", &["/dev/random"]))
        .await
        .expect("a stalled reader must not block another job's transport");
    let mut output = Vec::new();
    let status = timeout(WAIT, async {
        loop {
            let status: cap::CommandStatus = h
                .invoke(
                    CommandsInspect,
                    None,
                    cap::Inspect {
                        command: streamed.command,
                        stdout: output.len() as u64,
                        stderr: 0,
                    },
                )
                .await
                .unwrap();
            output.extend_from_slice(status.stdout.data.as_slice());
            if status.state != cap::ProcessState::Running && status.stdout.eof {
                return status;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the second job must deliver its full output");
    assert_eq!(status.state, cap::ProcessState::Exited);
    assert_eq!(status.code, Some(0));
    assert_eq!(output.len(), super::ssh_fixture::STREAMED);
    assert!(output.iter().all(|byte| *byte == b'B'));
    let still: cap::CommandStatus = h
        .invoke(
            CommandsInspect,
            None,
            cap::Inspect {
                command: stalled.command,
                stdout: 0,
                stderr: 0,
            },
        )
        .await
        .unwrap();
    assert_eq!(still.state, cap::ProcessState::Running);
    h.invoke::<cap::Empty>(
        CommandsCancel,
        Some(3),
        cap::CommandId {
            command: stalled.command,
        },
    )
    .await
    .unwrap();
    transports_closed(&rig, 2).await;
    routes.server.stop().await;
}

#[tokio::test]
async fn ssh_transport_bound_refuses_instead_of_queueing() {
    use cap::Operation::*;
    let (key, credential) = key(76);
    let (logs, _subscriber) = capture_warnings();
    let rig = FixtureSsh::new(key.public_key().clone(), true).await;
    let routes = Routes::bounded(
        false,
        rig.endpoint.clone(),
        "fixture",
        |_| credential,
        None,
        SshTransports::new(std::num::NonZeroU16::MIN),
    )
    .await;
    let mut h = routes.client().await;
    let first: cap::CommandId = h
        .invoke(CommandsRun, Some(1), process("/bin/sleep", &["100"]))
        .await
        .unwrap();
    routes
        .http_call(h.ad.channel, run_request(2))
        .await
        .code(ErrorCode::CapabilityLimitExceeded);
    assert_eq!(rig.counts.connected.load(Ordering::SeqCst), 1);
    let refused: Vec<_> = warnings(&logs)
        .into_iter()
        .filter(|line| line["fields"]["condition"] == "ssh_transport_limit_reached")
        .collect();
    assert_eq!(refused.len(), 1);
    assert_eq!(refused[0]["fields"]["bound"], "node");
    assert_eq!(
        refused[0]["fields"]["lease_id"],
        routes.lease.id.to_string()
    );
    assert_eq!(
        refused[0]["fields"]["execution_id"],
        super::id(2702).to_string()
    );
    // Closing the first transport returns its place.
    h.invoke::<cap::Empty>(
        CommandsCancel,
        Some(3),
        cap::CommandId {
            command: first.command,
        },
    )
    .await
    .unwrap();
    transports_closed(&rig, 1).await;
    let _: cap::CommandId = h
        .invoke(CommandsRun, Some(4), process("/bin/sleep", &["100"]))
        .await
        .unwrap();
    assert_eq!(rig.counts.connected.load(Ordering::SeqCst), 2);
    routes.server.stop().await;
}

#[tokio::test]
async fn ssh_failed_handshake_affects_only_its_own_job() {
    use cap::Operation::*;
    let (key, credential) = key(77);
    let rig = FixtureSsh::new(key.public_key().clone(), true).await;
    let routes = Routes::new(false, &rig, credential, None).await;
    let mut h = routes.client().await;
    let running: cap::CommandId = h
        .invoke(CommandsRun, Some(1), process("/bin/sleep", &["100"]))
        .await
        .unwrap();
    // The next connection presents another host key. Each transport checks
    // the pin, so that job alone is refused before authentication.
    let original = rig.host.lock().unwrap().clone();
    *rig.host.lock().unwrap() = private(39, "");
    let auth = rig.counts.auth.load(Ordering::SeqCst);
    routes
        .http_call(h.ad.channel, run_request(2))
        .await
        .code(ErrorCode::CapabilitySshHostKeyChanged);
    assert_eq!(rig.counts.auth.load(Ordering::SeqCst), auth);
    assert_eq!(rig.counts.exec.load(Ordering::SeqCst), 1);
    transports_settled(&rig, 1, 1).await;
    // The running job and the capability channel are unaffected.
    h.invoke::<cap::Empty>(
        CommandsCancel,
        Some(3),
        cap::CommandId {
            command: running.command,
        },
    )
    .await
    .unwrap();
    let status = inspect_until_complete(&mut h, running.command).await;
    assert_eq!(status.state, cap::ProcessState::Cancelled);
    *rig.host.lock().unwrap() = original;
    let _: cap::CommandId = h
        .invoke(CommandsRun, Some(4), process("/bin/sleep", &["100"]))
        .await
        .unwrap();
    assert_eq!(rig.counts.exec.load(Ordering::SeqCst), 2);
    routes.server.stop().await;
}

#[tokio::test]
async fn ssh_file_session_reopens_after_its_transport_retires() {
    let (key, credential) = key(78);
    let rig = FixtureSsh::new(key.public_key().clone(), true).await;
    std::fs::write(rig.root.join("kept"), b"kept").unwrap();
    rig.mode.send_replace(Mode::Rekey);
    let routes = Routes::new(true, &rig, credential, None).await;
    let mut h = routes.client().await;
    assert_eq!(kept_bytes(&mut h).await, 4);
    // The server's rekey retires the file session's transport.
    transports_closed(&rig, 1).await;
    rig.mode.send_replace(Mode::Ready);
    // The next file call opens a new transport on the same capability channel.
    assert_eq!(kept_bytes(&mut h).await, 4);
    assert_eq!(rig.counts.connected.load(Ordering::SeqCst), 2);
    routes.server.stop().await;
}

async fn kept_bytes(h: &mut Harness<'_>) -> u64 {
    let info: cap::FileInfo = h
        .invoke(
            cap::Operation::FilesStat,
            None,
            cap::Path {
                path: "kept".into(),
            },
        )
        .await
        .unwrap();
    info.bytes
}
struct Mixed {
    target: LeaseTarget,
    ssh: [Arc<SshProvider>; 2],
    display: Arc<canaverald::RfbProvider>,
    lifecycle: Arc<canaverald::LifecycleProvider>,
    driver: Arc<SwapExecution>,
}

impl TargetConnector for Mixed {
    fn connect(&self, _: LeaseTarget) -> CapabilityFuture<'_, AgentConnection> {
        panic!("mixed host providers require no guest transport")
    }

    fn providers(&self, target: LeaseTarget) -> ProviderBindings {
        let mut providers = ProviderBindings::default();
        if self.target == target {
            let selected = self.driver.selected.load(Ordering::SeqCst);
            self.ssh[selected].bind(&mut providers);
            self.display.bind(&mut providers);
        }
        providers
    }

    fn lifecycle(&self, target: LeaseTarget) -> Option<Arc<canaverald::LifecycleProvider>> {
        (self.target == target).then(|| self.lifecycle.clone())
    }
}

struct SwapExecution {
    selected: AtomicUsize,
    sequence: Mutex<canaverald::LifecycleSequence>,
    sockets: [PathBuf; 2],
    old: Arc<super::ssh_fixture::Counts>,
}

impl canaverald::RfbEndpoint for SwapExecution {
    fn connect(&self, _: LeaseTarget) -> CapabilityFuture<'_, canaverald::RfbSocket> {
        Box::pin(async {
            let path = &self.sockets[self.selected.load(Ordering::SeqCst)];
            canaverald::RfbSocket::connect(path)
                .await
                .map_err(|_| ErrorCode::CapabilityUnavailable)
        })
    }
}

impl canaverald::LifecycleDriver for SwapExecution {
    fn status(&self, target: LeaseTarget) -> CapabilityFuture<'_, canaverald::LifecycleStatus> {
        Box::pin(async move {
            Ok(canaverald::LifecycleStatus {
                execution: target.scope.lease_id,
                power: canaverald::LifecyclePower::Running { agent: None },
                ledger_sequence: *self.sequence.lock().unwrap(),
            })
        })
    }

    fn record_sequence(
        &self,
        target: LeaseTarget,
        execution: Uuid,
        previous: canaverald::LifecycleSequence,
        next: canaverald::LifecycleSequence,
    ) -> Result<(), ErrorCode> {
        let mut record = self.sequence.lock().unwrap();
        if target.scope.lease_id != execution || *record != previous {
            return Err(ErrorCode::CapabilityUnavailable);
        }
        *record = next;
        Ok(())
    }

    fn apply<'a>(
        &'a self,
        attempt: canaverald::LifecycleAttempt,
        authority: &'a dyn canaverald::LifecycleAuthority,
    ) -> CapabilityFuture<'a, Option<canaverald::LifecycleObservation>> {
        Box::pin(async move {
            authority.check().await?;
            assert_eq!(attempt.operation, canaverald::LifecycleOperation::Restart);
            timeout(WAIT, async {
                while self.old.closed.load(Ordering::SeqCst) != 1 {
                    self.old.entered.notified().await;
                }
            })
            .await
            .unwrap();
            self.selected.store(1, Ordering::SeqCst);
            Ok(Some(canaverald::LifecycleObservation {
                attempt,
                power: canaverald::LifecyclePower::Running { agent: None },
                result: Ok(()),
            }))
        })
    }

    fn observe(
        &self,
        _: canaverald::LifecycleAttempt,
    ) -> CapabilityFuture<'_, Option<canaverald::LifecycleObservation>> {
        Box::pin(async { Ok(None) })
    }
}

#[tokio::test]
async fn ssh_and_rfb_share_lifecycle_binding_and_restart_fences_old_channels() {
    use cap::Operation::*;
    let (keys, first_credential) = key(61);
    let (_, second_credential) = key(61);
    let old = FixtureSsh::new(keys.public_key().clone(), true).await;
    let new = FixtureSsh::new(keys.public_key().clone(), true).await;
    *new.host.lock().unwrap() = private(63, "");
    std::fs::write(old.root.join("generation"), b"old").unwrap();
    std::fs::write(new.root.join("generation"), b"new").unwrap();
    let before = super::rfb::Scripted::new(2, 2);
    let after = super::rfb::Scripted::new(3, 3);

    let fixture = Fixture::build().await;
    seed_ephemeral_matrix(&fixture, "submitEphemeral").await;
    let (base, lease) = reserve(&fixture, 2750, 2751, 1).await;
    let target = LeaseTarget {
        scope: canaveral_domain::LeaseScope {
            project: fixture.project,
            request_id: id(2750),
            lease_id: lease.id,
        },
        node: lease.node,
    };
    let root = tempfile::tempdir().unwrap();
    std::fs::set_permissions(root.path(), PermissionsExt::from_mode(0o700)).unwrap();
    let bind = |generation, rig: &FixtureSsh, credential| {
        SshProvider::new(
            root.path(),
            SshBinding {
                target,
                execution: id(generation),
                account: "fixture".into(),
                host_key: None,
                confined_files: true,
            },
            rig.endpoint.clone(),
            credential,
            SshTransports::default(),
        )
        .unwrap()
    };
    let driver = Arc::new(SwapExecution {
        selected: 0.into(),
        sequence: Mutex::new(canaverald::LifecycleSequence::Uninitialized),
        sockets: [before.path.clone(), after.path.clone()],
        old: old.counts.clone(),
    });
    let server = start(
        fixture.s.clone(),
        fixture.node,
        Arc::new(Mixed {
            target,
            ssh: [
                bind(2752, &old, first_credential),
                bind(2753, &new, second_credential),
            ],
            display: canaverald::RfbProvider::new(target, driver.clone()),
            lifecycle: canaverald::LifecycleProvider::create(root.path(), target, driver.clone())
                .await
                .unwrap(),
            driver,
        }),
        ChangeSignal::default(),
    )
    .await;
    let key = claim(&server, &fixture, &base).await;
    let mut client = Harness::new(&server, base.clone(), key.clone()).await;
    for operation in [
        CommandsRun,
        TerminalOpen,
        FilesRead,
        DisplayOpen,
        InputKeys,
        LifecycleRestart,
    ] {
        assert!(client.ad.advertisement.supports(operation));
    }
    assert!(!client.ad.advertisement.supports(NetworkTunnel));
    let old_read: cap::ByteRange = client
        .invoke(
            FilesRead,
            None,
            cap::Read {
                path: "generation".into(),
                offset: 0,
                limit: 32,
            },
        )
        .await
        .unwrap();
    assert_eq!(old_read.data.as_slice(), b"old");
    let view = super::rfb::open_view(&client, 1).await;
    let mut display = super::rfb::open_stream(&client, view.view, 0).await;
    assert_eq!(super::rfb::event(&mut display).await["type"], "open");
    super::rfb::credit(&mut display).await;
    assert_eq!(super::rfb::frame(&mut display).await.width, 2);

    let call = CapabilityCall {
        channel: client.ad.channel,
        request: cap::Request::new(LifecycleRestart, None, cap::Empty {}).unwrap(),
    };
    server
        .send_id(
            Method::PUT,
            &format!("{base}/capabilities/lifecycle.restart"),
            &key,
            Some(json!(call)),
            None,
            id(2754),
        )
        .await
        .assert_status(200);
    network_problem(&mut display, ErrorCode::CapabilityChannelLost, 4412).await;
    let mut replacement = Harness::new(&server, base.clone(), key.clone()).await;
    assert_ne!(replacement.ad.channel, client.ad.channel);
    let new_read: cap::ByteRange = replacement
        .invoke(
            FilesRead,
            None,
            cap::Read {
                path: "generation".into(),
                offset: 0,
                limit: 32,
            },
        )
        .await
        .unwrap();
    assert_eq!(new_read.data.as_slice(), b"new");
    let view = super::rfb::open_view(&replacement, 1).await;
    let mut display = super::rfb::open_stream(&replacement, view.view, 0).await;
    assert_eq!(super::rfb::event(&mut display).await["type"], "open");
    super::rfb::credit(&mut display).await;
    assert_eq!(super::rfb::frame(&mut display).await.width, 3);
    drop(display);
    server.stop().await;
}

#[tokio::test]
async fn ssh_openssh_unprivileged_smoke() {
    use std::os::fd::OwnedFd;
    let daemon = Path::new("/usr/sbin/sshd");
    if !daemon.is_file()
        || (cfg!(target_os = "linux") && !Path::new("/run/sshd").is_dir())
        || (cfg!(target_os = "macos") && !Path::new("/var/empty").is_dir())
    {
        eprintln!("OpenSSH smoke: skipped, sshd or its runtime directory is absent");
        return;
    }
    if rustix::process::geteuid().is_root() {
        eprintln!("OpenSSH smoke: skipped, fixture requires an unprivileged account");
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let host = private(71, "");
    let (client_key, credential) = key(72);
    let account = std::env::var("USER").expect("runner account");
    let host_file = root.path().join("host");
    let allowed = root.path().join("authorized_keys");
    let config = root.path().join("sshd_config");
    std::fs::write(
        &host_file,
        host.to_openssh(LineEnding::LF).unwrap().as_bytes(),
    )
    .unwrap();
    std::fs::set_permissions(&host_file, PermissionsExt::from_mode(0o600)).unwrap();
    std::fs::write(
        &allowed,
        format!("{}\n", client_key.public_key().to_openssh().unwrap()),
    )
    .unwrap();
    std::fs::set_permissions(&allowed, PermissionsExt::from_mode(0o600)).unwrap();
    std::fs::write(
        &config,
        format!(
            "HostKey {}\nAuthorizedKeysFile {}\nUsePAM no\nStrictModes no\n\
         PermitRootLogin no\nPasswordAuthentication no\nKbdInteractiveAuthentication no\n\
         PubkeyAuthentication yes\nAllowTcpForwarding no\nX11Forwarding no\n\
         AllowAgentForwarding no\nPermitTunnel no\nLogLevel ERROR\n",
            host_file.display(),
            allowed.display(),
        ),
    )
    .unwrap();
    let listener = loopback().await;
    let address = listener.local_addr().unwrap();
    let expected = SshHostKey::from_openssh(&host.public_key().to_openssh().unwrap()).unwrap();
    let routes = Routes::with_credential(
        false,
        Arc::new(super::ssh_fixture::Endpoint(
            super::ssh_fixture::Address::Tcp(address),
        )),
        &account,
        |_| credential,
        Some(expected),
    )
    .await;
    // Each job dials its own transport, so serve every connection with its
    // own inetd-mode daemon and keep them to check that each one ends.
    let daemons = Arc::new(Mutex::new(Vec::new()));
    let accepting = tokio::spawn({
        let daemons = daemons.clone();
        async move {
            loop {
                let socket = listener.accept().await.unwrap().0.into_std().unwrap();
                socket.set_nonblocking(false).unwrap();
                let reader = OwnedFd::from(socket.try_clone().unwrap());
                let writer = OwnedFd::from(socket);
                let child = tokio::process::Command::new(daemon)
                    .args(["-i", "-e", "-f"])
                    .arg(&config)
                    .stdin(Stdio::from(reader))
                    .stdout(Stdio::from(writer))
                    .stderr(Stdio::inherit())
                    .kill_on_drop(true)
                    .spawn()
                    .unwrap();
                daemons.lock().unwrap().push(child);
            }
        }
    });
    let request = async {
        let mut h = routes.client().await;
        let command: cap::CommandId = h
            .invoke(
                cap::Operation::CommandsRun,
                Some(1),
                process("/bin/echo", &["real sshd"]),
            )
            .await
            .unwrap();
        let status = inspect_until_complete(&mut h, command.command).await;
        assert_eq!(status.code, Some(0));
        assert_eq!(status.stdout.data.as_slice(), b"real sshd\n");
        let _: cap::CommandStatus = h
            .invoke(
                cap::Operation::CommandsInspect,
                None,
                cap::Inspect {
                    command: command.command,
                    stdout: status.stdout.data.as_slice().len() as u64,
                    stderr: status.stderr.data.as_slice().len() as u64,
                },
            )
            .await
            .unwrap();
        shared_processes(&mut h).await;
    };
    timeout(WAIT * 2, request).await.unwrap();
    routes.server.stop().await;
    accepting.abort();
    let daemons = std::mem::take(&mut *daemons.lock().unwrap());
    assert!(daemons.len() > 1, "each job has its own transport");
    for mut child in daemons {
        timeout(WAIT, child.wait()).await.unwrap().unwrap();
    }
    eprintln!("OpenSSH smoke: ran unprivileged on a private 127.0.0.1 attachment");
}

#[tokio::test]
async fn ssh_revocation_interrupts_a_command_waiting_for_its_exec_reply() {
    let (key, credential) = key(74);
    let rig = FixtureSsh::new(key.public_key().clone(), true).await;
    rig.mode.send_replace(Mode::ExecUnknown);
    let mut routes = Routes::new(false, &rig, credential, None).await;
    let ad = target(&routes.server, &routes.base, &routes.key).await;
    let path = format!("{}/capabilities/commands.run", routes.base);
    let mut request = tokio::spawn({
        let client = routes.server.request(Method::PUT, &path, &routes.key);
        let call = CapabilityCall {
            channel: ad.channel,
            request: run_request(1),
        };
        async move { collect(client.json(&call).send().await.unwrap()).await }
    });
    timeout(WAIT, async {
        tokio::select! {
            _ = &mut request => panic!("exec returned before the fixture entered its reply gate"),
            () = rig.counts.entered.notified() => {}
        }
    })
    .await
    .unwrap();
    revoke(
        End::DisableOrganisation,
        &routes.fixture,
        &mut routes.server,
        &routes.lease,
        2700,
    )
    .await;
    let refused = timeout(WAIT, request).await.unwrap().unwrap();
    // The operation may have reached exec. The response is a typed
    // revocation and no replacement attempt is performed.
    refused.code(ErrorCode::CapabilityLeaseEnded);
    timeout(WAIT, async {
        while rig.counts.closed.load(Ordering::SeqCst) != 1 {
            rig.counts.entered.notified().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(rig.counts.exec.load(Ordering::SeqCst), 1);
    routes
        .http_call(ad.channel, run_request(2))
        .await
        .code(ErrorCode::NotFound);
    routes.server.stop().await;
}

#[tokio::test]
async fn ssh_passes_the_shared_file_checks() {
    let (key, credential) = key(56);
    let rig = FixtureSsh::new(key.public_key().clone(), true).await;
    let routes = Routes::new(true, &rig, credential, None).await;
    let mut h = routes.client().await;
    timeout(WAIT, conformance::files(&mut h)).await.unwrap();
    assert!(!rig.root.join("contract-directory").exists());
    assert_eq!(std::fs::read_dir(&rig.root).unwrap().count(), 0);
    routes.server.stop().await;
}

#[tokio::test]
async fn mcp_ssh_discovers_and_enforces_reduced_operations() {
    use super::rfb::mcp::Peer;

    let (source, credential) = key(38);
    let rig = FixtureSsh::new(source.public_key().clone(), false).await;
    let host =
        SshHostKey::from_openssh(&private(40, "").public_key().to_openssh().unwrap()).unwrap();
    let routes = Routes::build(
        false,
        rig.endpoint.clone(),
        "fixture",
        |_| credential,
        Some(host),
        SshTransports::default(),
        false,
    )
    .await;
    let f = &routes.fixture;
    let mut peer = Peer::new(&routes.server.base, f.project, &f.key);
    let lease = json!({"requestId":id(2700),"leaseId":routes.lease.id});
    let capabilities = peer.success("capabilities_list", lease).await;
    let target = &capabilities["structuredContent"]["value"];
    let operations = target["advertisement"]["operations"].as_array().unwrap();
    assert!(operations.contains(&json!("commands.run")));
    for omitted in [
        "files.stat",
        "display.open",
        "input.text",
        "lifecycle.start",
    ] {
        assert!(!operations.contains(&json!(omitted)), "{omitted}");
    }

    let channel = &target["channel"];
    for (name, arguments) in [
        ("files_stat", json!({"path":"fixture"})),
        (
            "display_screenshot",
            json!({"operationId":id(2710),"mutation":1}),
        ),
        (
            "input_text",
            json!({"operationId":id(2711),"mutation":2,"text":"fixture"}),
        ),
        ("lifecycle_start", json!({"operationId":id(2712)})),
    ] {
        let mut arguments = arguments;
        arguments["requestId"] = json!(id(2700));
        arguments["leaseId"] = json!(routes.lease.id);
        arguments["channel"] = channel.clone();
        let reply = peer.call(name, arguments).await;
        assert_eq!(reply["isError"], true, "{name}");
        assert_eq!(
            reply["structuredContent"]["code"], "capability_unsupported",
            "{name}"
        );
    }
    let failed = peer
        .call(
            "commands_run",
            json!({
                "requestId":id(2700),"leaseId":routes.lease.id,"channel":channel,
                "operationId":id(2713),"mutation":3,
                "program":"/bin/echo","args":[],"env":{},"cwd":"","stdin":"","timeout_ms":1000
            }),
        )
        .await;
    assert_eq!(failed["isError"], true);
    assert_eq!(failed["structuredContent"]["code"], "ssh_host_key_changed");
    assert_eq!(failed["structuredContent"]["status"], 502);
    assert_eq!(rig.counts.auth.load(Ordering::SeqCst), 0);
    peer.finish(&[&f.key]).await;
    routes.server.stop().await;

    let routes = Routes::build(
        false,
        rig.endpoint.clone(),
        "fixture",
        |_| key(38).1,
        None,
        SshTransports::default(),
        false,
    )
    .await;
    let f = &routes.fixture;
    let mut peer = Peer::new(&routes.server.base, f.project, &f.key);
    let channel = peer
        .success(
            "capabilities_list",
            json!({
                "requestId":id(2700),"leaseId":routes.lease.id
            }),
        )
        .await["structuredContent"]["value"]["channel"]
        .clone();
    let command = peer.success("commands_run", json!({
        "requestId":id(2700),"leaseId":routes.lease.id,"channel":channel,
        "operationId":id(2714),"mutation":1,
        "program":"/bin/echo","args":["literal ; $(still literal)"],"env":{},"cwd":"","stdin":"","timeout_ms":1000
    })).await["structuredContent"]["value"]["command"].clone();
    let receipt = timeout(WAIT, async {
        loop {
            let inspection = peer
                .success(
                    "commands_inspect",
                    json!({
                        "requestId":id(2700),"leaseId":routes.lease.id,"channel":channel,
                        "command":command,"stdout":0,"stderr":0
                    }),
                )
                .await;
            if inspection["structuredContent"]["value"]["state"] != "running" {
                break inspection;
            }
        }
    })
    .await
    .unwrap();
    let result = &receipt["structuredContent"]["value"];
    assert_eq!(result["state"], "exited");
    assert_eq!(result["code"], 17);
    assert_eq!(result["stdout"]["data"], "literal ; $(still literal)\n");
    peer.finish(&[&f.key]).await;
    routes.server.stop().await;
}
