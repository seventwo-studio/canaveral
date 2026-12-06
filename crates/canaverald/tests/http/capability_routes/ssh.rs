use super::ssh_fixture::{private, FixtureSsh, Mode};
use super::*;
use canaverald::{
    ProviderBindings, SshBinding, SshCredential, SshHostKey, SshKey, SshProjectSecret, SshProvider,
    SshSecretResolver,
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
        Self::build(sftp, endpoint, account, credential, host_key, true).await
    }

    async fn build(
        sftp: bool,
        endpoint: Arc<dyn canaverald::SshEndpoint>,
        account: &str,
        credential: impl FnOnce(ProjectScope) -> SshCredential,
        host_key: Option<SshHostKey>,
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
    let pins: Vec<_> = std::fs::read_dir(routes._private.path()).unwrap().collect();
    assert_eq!(pins.len(), 1);
    assert_eq!(pins[0].as_ref().unwrap().metadata().unwrap().len(), 32);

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
    let auth_before = rig.counts.auth.load(Ordering::SeqCst);
    *rig.host.lock().unwrap() = private(39, "");
    let credential = SshCredential::Injected(Arc::new(
        SshKey::from_openssh(&key.to_openssh(LineEnding::LF).unwrap()).unwrap(),
    ));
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
        credential,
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
        .code(ErrorCode::CapabilitySshHostKeyChanged);
    assert_eq!(rig.counts.auth.load(Ordering::SeqCst), auth_before);
    assert_eq!(rig.counts.exec.load(Ordering::SeqCst), 1);
    server.stop().await;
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
    assert!(std::fs::read_dir(routes._private.path())
        .unwrap()
        .next()
        .is_none());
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
    assert!(std::fs::read_dir(routes._private.path())
        .unwrap()
        .next()
        .is_none());
    assert_eq!(rig.counts.auth.load(Ordering::SeqCst), 1);
    routes.server.stop().await;
}

#[tokio::test]
async fn ssh_output_flood_is_bounded_and_lease_end_closes_the_transport() {
    let (key, credential) = key(41);
    let rig = FixtureSsh::new(key.public_key().clone(), false).await;
    let mut routes = Routes::new(false, &rig, credential, None).await;
    let mut h = routes.client().await;
    let id: cap::CommandId = h
        .invoke(
            cap::Operation::CommandsRun,
            Some(1),
            process("/bin/yes", &[]),
        )
        .await
        .unwrap();
    let status = inspect_until_complete(&mut h, id.command).await;
    assert_eq!(status.state, cap::ProcessState::Failed);
    assert_eq!(status.failure, Some(cap::Error::LimitExceeded));
    let mut offset = 0;
    for _ in 0..=4 {
        let output: cap::CommandStatus = h
            .invoke(
                cap::Operation::CommandsInspect,
                None,
                cap::Inspect {
                    command: id.command,
                    stdout: offset,
                    stderr: 0,
                },
            )
            .await
            .unwrap();
        offset += output.stdout.data.as_slice().len() as u64;
        if output.stdout.eof {
            break;
        }
    }
    assert_eq!(offset, 128 * 1024);
    let terminal: cap::TerminalId = h
        .invoke(
            cap::Operation::TerminalOpen,
            Some(2),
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
    timeout(WAIT, async {
        while rig.counts.closed.load(Ordering::SeqCst) != 1 {
            rig.counts.entered.notified().await;
        }
    })
    .await
    .unwrap();
    routes
        .http_call(channel, run_request(4))
        .await
        .code(ErrorCode::NotFound);
    assert_eq!(rig.counts.connected.load(Ordering::SeqCst), 1);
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
        let sftp_failed = matches!(mode, Mode::SftpVersionStall | Mode::SftpOversized);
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

#[tokio::test]
async fn ssh_rekey_closes_the_unverified_transport() {
    let (key, credential) = key(52);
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
    routes.server.stop().await;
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
    let fixture = async {
        let socket = timeout(WAIT, listener.accept())
            .await
            .unwrap()
            .unwrap()
            .0
            .into_std()
            .unwrap();
        socket.set_nonblocking(false).unwrap();
        let reader = OwnedFd::from(socket.try_clone().unwrap());
        let writer = OwnedFd::from(socket);
        tokio::process::Command::new(daemon)
            .args(["-i", "-e", "-f"])
            .arg(&config)
            .stdin(Stdio::from(reader))
            .stdout(Stdio::from(writer))
            .stderr(Stdio::inherit())
            .kill_on_drop(true)
            .spawn()
            .unwrap()
    };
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
    };
    let ((), mut child) = timeout(WAIT, async { tokio::join!(request, fixture) })
        .await
        .unwrap();
    routes.server.stop().await;
    timeout(WAIT, child.wait()).await.unwrap().unwrap();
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
                "program":"fixture","args":[],"env":{},"cwd":".","stdin":"","timeout_ms":1000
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
