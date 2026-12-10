use super::*;
use canaverald::{SshEndpoint, SshSocket};
use russh::{
    keys::{self, ssh_key::private::Ed25519Keypair},
    server, Channel, ChannelId, Sig,
};
use russh_sftp::{protocol as sftp, server as sftp_server};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::fs::PermissionsExt;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::net::{UnixListener, UnixStream};
use tokio::task::JoinSet;

#[derive(Clone, Copy, Eq, PartialEq)]
pub(super) enum Mode {
    Ready,
    AuthStall,
    ChannelStall,
    ExecUnknown,
    CloseWithoutExit,
    ExitWithoutClose,
    IgnoreKill,
    SubsystemStall,
    PtyStall,
    SftpVersionStall,
    SftpOversized,
    SftpNoReplace,
    SftpRenameLost,
    RejectPty,
    Rekey,
    OpenTowardNode,
    ExitThenTail,
    SignalThenTail,
}

pub(super) fn private(seed: u8, comment: &str) -> keys::PrivateKey {
    keys::PrivateKey::new(Ed25519Keypair::from_seed(&[seed; 32]).into(), comment).unwrap()
}

pub(super) struct FixtureSsh {
    pub endpoint: Arc<Endpoint>,
    pub root: PathBuf,
    pub mode: watch::Sender<Mode>,
    pub host: Arc<Mutex<keys::PrivateKey>>,
    pub counts: Arc<Counts>,
    task: JoinHandle<()>,
    _temp: tempfile::TempDir,
}

#[derive(Default)]
pub(super) struct Counts {
    pub connected: AtomicUsize,
    pub closed: AtomicUsize,
    pub exec: AtomicUsize,
    pub channel_opens: AtomicUsize,
    pub channel_closes: AtomicUsize,
    pub resize: AtomicUsize,
    pub signal: AtomicUsize,
    pub commits: AtomicUsize,
    pub auth: AtomicUsize,
    pub flooded: AtomicUsize,
    pub reverse: Mutex<Vec<(&'static str, String)>>,
    pub windows: Mutex<Vec<(u32, u32)>>,
    pub entered: tokio::sync::Notify,
    pub release: tokio::sync::Notify,
}

pub(super) enum Address {
    Tcp(std::net::SocketAddr),
    Unix(PathBuf),
}

pub(super) struct Endpoint(pub Address);

impl SshEndpoint for Endpoint {
    fn connect(&self, _: LeaseTarget, _: Uuid) -> CapabilityFuture<'_, SshSocket> {
        Box::pin(async {
            let error = |_| ErrorCode::CapabilityUnavailable;
            match &self.0 {
                Address::Tcp(remote) => Ok(SshSocket::from_stream(
                    TcpStream::connect(remote).await.map_err(error)?,
                )),
                Address::Unix(remote) => Ok(SshSocket::from_stream(
                    UnixStream::connect(remote).await.map_err(error)?,
                )),
            }
        })
    }
}

enum Accepted {
    Tcp(TcpStream),
    Unix(UnixStream),
}

enum Listener {
    Tcp(TcpListener),
    Unix(UnixListener),
}

impl FixtureSsh {
    pub async fn new(user: keys::PublicKey, unix: bool) -> Self {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("workspace");
        std::fs::create_dir(&root).unwrap();
        let (listener, address) = if unix {
            let path = temp.path().join("ssh");
            (
                Listener::Unix(UnixListener::bind(&path).unwrap()),
                Address::Unix(path),
            )
        } else {
            let listener = loopback().await;
            let address = listener.local_addr().unwrap();
            (Listener::Tcp(listener), Address::Tcp(address))
        };
        let host = Arc::new(Mutex::new(private(31, "")));
        let counts = Arc::<Counts>::default();
        let (mode, modes) = watch::channel(Mode::Ready);
        let task = tokio::spawn({
            let root = root.clone();
            let counts = counts.clone();
            let host = host.clone();
            async move {
                let mut workers = JoinSet::new();
                loop {
                    tokio::select! {
                        completed = workers.join_next(), if !workers.is_empty() => {
                            if let Some(result) = completed { result.unwrap(); }
                        }
                        stream = async {
                            match &listener {
                                Listener::Tcp(socket) => Accepted::Tcp(socket.accept().await.unwrap().0),
                                Listener::Unix(socket) => Accepted::Unix(socket.accept().await.unwrap().0),
                            }
                        } => {
                            let key = host.lock().unwrap().clone();
                            let mut config = server::Config {
                                keys: vec![key],
                                auth_rejection_time: Duration::ZERO,
                                auth_rejection_time_initial: Some(Duration::ZERO),
                                ..Default::default()
                            };
                            if *modes.borrow() == Mode::Rekey {
                                config.limits = russh::Limits::new(1 << 26, 1 << 26, Duration::from_secs(2));
                            }
                            let config = Arc::new(config);
                            let handler = Handler {
                                root: root.clone(), user: user.clone(), counts: counts.clone(),
                                mode: modes.clone(), channels: BTreeMap::new(), terminals: BTreeSet::new(),
                                waiting: BTreeSet::new(), files: JoinSet::new(),
                            };
                            workers.spawn(async move {
                                match stream {
                                    Accepted::Tcp(stream) => serve(stream, config, handler).await,
                                    Accepted::Unix(stream) => serve(stream, config, handler).await,
                                }
                            });
                        }
                    }
                }
            }
        });
        Self {
            endpoint: Arc::new(Endpoint(address)),
            root,
            host,
            counts,
            mode,
            task,
            _temp: temp,
        }
    }
}

impl Drop for FixtureSsh {
    fn drop(&mut self) {
        self.task.abort();
    }
}

struct Handler {
    root: PathBuf,
    user: keys::PublicKey,
    counts: Arc<Counts>,
    mode: watch::Receiver<Mode>,
    channels: BTreeMap<ChannelId, Channel<server::Msg>>,
    terminals: BTreeSet<ChannelId>,
    waiting: BTreeSet<ChannelId>,
    files: JoinSet<()>,
}

impl Handler {
    fn armed(&self, mode: Mode) -> bool {
        if *self.mode.borrow() == mode {
            self.counts.entered.notify_one();
            true
        } else {
            false
        }
    }
}

impl server::Handler for Handler {
    type Error = russh::Error;

    async fn auth_publickey(
        &mut self,
        user: &str,
        key: server::VerifiedPublicKey<'_>,
    ) -> Result<server::Auth, Self::Error> {
        self.counts.auth.fetch_add(1, Ordering::SeqCst);
        if self.armed(Mode::AuthStall) {
            std::future::pending::<()>().await;
        }
        Ok(
            if user == "fixture" && key.public_key.key_data() == self.user.key_data() {
                server::Auth::Accept
            } else {
                server::Auth::reject()
            },
        )
    }

    async fn channel_open_session(
        &mut self,
        channel: Channel<server::Msg>,
        reply: server::ChannelOpenHandle,
        _: &mut server::Session,
    ) -> Result<(), Self::Error> {
        if self.armed(Mode::ChannelStall) {
            std::future::pending::<()>().await;
        }
        self.counts.channel_opens.fetch_add(1, Ordering::SeqCst);
        self.channels.insert(channel.id(), channel);
        reply.accept().await;
        Ok(())
    }

    async fn channel_close(
        &mut self,
        channel: ChannelId,
        _: &mut server::Session,
    ) -> Result<(), Self::Error> {
        self.channels.remove(&channel);
        self.counts.channel_closes.fetch_add(1, Ordering::SeqCst);
        self.counts.entered.notify_one();
        Ok(())
    }

    async fn pty_request(
        &mut self,
        channel: ChannelId,
        _: &str,
        _: u32,
        _: u32,
        _: u32,
        _: u32,
        _: &[(russh::Pty, u32)],
        session: &mut server::Session,
    ) -> Result<(), Self::Error> {
        if self.armed(Mode::PtyStall) {
            return Ok(());
        }
        if self.armed(Mode::RejectPty) {
            return session.channel_failure(channel);
        }
        self.terminals.insert(channel);
        session.channel_success(channel)
    }

    async fn exec_request(
        &mut self,
        channel: ChannelId,
        line: &[u8],
        session: &mut server::Session,
    ) -> Result<(), Self::Error> {
        self.counts.exec.fetch_add(1, Ordering::SeqCst);
        if self.armed(Mode::ExecUnknown) {
            return Ok(());
        }
        session.channel_success(channel)?;
        if self.armed(Mode::OpenTowardNode) {
            tokio::spawn(open_toward_node(session.handle(), self.counts.clone()));
        }
        if self.armed(Mode::CloseWithoutExit) {
            return session.close(channel);
        }
        if self.armed(Mode::ExitThenTail) {
            session.data(channel, b"head".as_slice())?;
            session.exit_status_request(channel, 0)?;
            tokio::spawn(tail_on_release(
                session.handle(),
                channel,
                self.counts.clone(),
            ));
            return Ok(());
        }
        if self.armed(Mode::SignalThenTail) {
            session.data(channel, b"head".as_slice())?;
            self.waiting.insert(channel);
            return Ok(());
        }
        if self.armed(Mode::ExitWithoutClose) {
            return session.exit_status_request(channel, 19);
        }
        let line = std::str::from_utf8(line).unwrap();
        if self.terminals.contains(&channel) {
            session.data(channel, b"pty ready\n".as_slice())?;
        } else if line == "cd './' && exec '/bin/echo' 'literal ; arguments'" {
            session.data(channel, b"literal ; arguments\n".as_slice())?;
            session.exit_status_request(channel, 0)?;
            session.close(channel)?;
        } else if line.contains("/bin/echo") {
            assert!(line.starts_with("cd './' && exec '/bin/echo'"));
            assert!(line.ends_with("'literal ; $(still literal)'"));
            session.data(channel, b"literal ; $(still literal)\n".as_slice())?;
            session.extended_data(channel, 1, b"diagnostic".as_slice())?;
            session.exit_status_request(channel, 17)?;
            session.close(channel)?;
        } else if line.contains("/bin/yes") || line.ends_with("'/dev/zero'") {
            session.data(channel, vec![b'X'; 192 * 1024])?;
            self.waiting.insert(channel);
        } else if line.ends_with("'/dev/urandom'") {
            tokio::spawn(flood(session.handle(), channel, self.counts.clone()));
            self.waiting.insert(channel);
        } else if line.ends_with("'/dev/random'") {
            tokio::spawn(stream_then_exit(session.handle(), channel));
        } else {
            self.waiting.insert(channel);
        }
        Ok(())
    }

    async fn data(
        &mut self,
        channel: ChannelId,
        data: &[u8],
        session: &mut server::Session,
    ) -> Result<(), Self::Error> {
        if self.terminals.contains(&channel) {
            session.data(channel, data.to_vec())?;
        }
        Ok(())
    }

    async fn window_change_request(
        &mut self,
        _: ChannelId,
        cols: u32,
        rows: u32,
        _: u32,
        _: u32,
        _: &mut server::Session,
    ) -> Result<(), Self::Error> {
        self.counts.windows.lock().unwrap().push((cols, rows));
        self.counts.resize.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    async fn signal(
        &mut self,
        channel: ChannelId,
        signal: Sig,
        session: &mut server::Session,
    ) -> Result<(), Self::Error> {
        assert!(matches!(signal, Sig::KILL));
        self.counts.signal.fetch_add(1, Ordering::SeqCst);
        if self.armed(Mode::IgnoreKill) {
            return Ok(());
        }
        if self.armed(Mode::ExitThenTail) {
            return Ok(());
        }
        if self.armed(Mode::SignalThenTail) {
            session.exit_signal_request(channel, signal, false, "synthetic termination", "")?;
            tokio::spawn(tail_on_release(
                session.handle(),
                channel,
                self.counts.clone(),
            ));
            return Ok(());
        }
        self.waiting.remove(&channel);
        session.exit_signal_request(channel, signal, false, "synthetic termination", "")?;
        session.close(channel)
    }

    async fn subsystem_request(
        &mut self,
        id: ChannelId,
        name: &str,
        session: &mut server::Session,
    ) -> Result<(), Self::Error> {
        assert_eq!(name, "sftp");
        if self.armed(Mode::SubsystemStall) {
            return Ok(());
        }
        session.channel_success(id)?;
        if self.armed(Mode::SftpVersionStall) {
            return Ok(());
        }
        if self.armed(Mode::SftpOversized) {
            return session.data(id, (64_u32 * 1024 + 1).to_be_bytes().to_vec());
        }
        let connection = self.channels.remove(&id).unwrap().into_stream();
        let fs = Files {
            root: self.root.clone(),
            handles: BTreeMap::new(),
            count: 0,
            counts: self.counts.clone(),
            mode: self.mode.clone(),
        };
        self.files.spawn(sftp_server::run(connection, fs));
        Ok(())
    }
}

/// Send output until the channel closes, so a reader that stops reading
/// falls behind and stalls.
async fn flood(handle: server::Handle, channel: ChannelId, counts: Arc<Counts>) {
    const CHUNK: usize = 32 * 1024;
    while handle.data(channel, vec![b'Z'; CHUNK]).await.is_ok() {
        counts.flooded.fetch_add(CHUNK, Ordering::SeqCst);
        counts.entered.notify_one();
    }
}

/// Bytes the fixture's `/dev/random` command writes before it exits.
pub(super) const STREAMED: usize = 1024 * 1024;

/// Write `STREAMED` bytes as the server's window allows, then exit and close.
async fn stream_then_exit(handle: server::Handle, channel: ChannelId) {
    for _ in 0..STREAMED / (32 * 1024) {
        if handle.data(channel, vec![b'B'; 32 * 1024]).await.is_err() {
            return;
        }
    }
    let _ = handle.exit_status_request(channel, 0).await;
    let _ = handle.close(channel).await;
}

/// RFC 4254 lets output follow an exit report. Send it, and then close, when
/// the test releases it.
async fn tail_on_release(handle: server::Handle, channel: ChannelId, counts: Arc<Counts>) {
    counts.release.notified().await;
    let _ = handle.data(channel, b"tail".to_vec()).await;
    let _ = handle.close(channel).await;
}

/// A hostile server opens every channel type the protocol lets it open toward
/// the client and records how the node answered each one.
async fn open_toward_node(handle: server::Handle, counts: Arc<Counts>) {
    type Opened<'a> = std::pin::Pin<
        Box<
            dyn std::future::Future<Output = Result<Channel<server::Msg>, russh::Error>>
                + Send
                + 'a,
        >,
    >;
    let attempts: [(&'static str, Opened<'_>); 7] = [
        ("session", Box::pin(handle.channel_open_session())),
        ("agent", Box::pin(handle.channel_open_agent())),
        ("x11", Box::pin(handle.channel_open_x11("127.0.0.1", 6010))),
        (
            "direct-tcpip",
            Box::pin(handle.channel_open_direct_tcpip("169.254.169.254", 80, "127.0.0.1", 1)),
        ),
        (
            "forwarded-tcpip",
            Box::pin(handle.channel_open_forwarded_tcpip("127.0.0.1", 22, "127.0.0.1", 2)),
        ),
        (
            "direct-streamlocal",
            Box::pin(handle.channel_open_direct_streamlocal("/var/run/docker.sock")),
        ),
        (
            "forwarded-streamlocal",
            Box::pin(handle.channel_open_forwarded_streamlocal("/tmp/agent.sock")),
        ),
    ];
    for (kind, attempt) in attempts {
        let outcome = match timeout(WAIT, attempt).await {
            Ok(Ok(_)) => "accepted".to_owned(),
            Ok(Err(russh::Error::ChannelOpenFailure(reason))) => format!("refused {reason:?}"),
            Ok(Err(error)) => format!("error {error}"),
            Err(_) => "stalled".to_owned(),
        };
        counts.reverse.lock().unwrap().push((kind, outcome));
        counts.entered.notify_one();
    }
}

async fn serve<S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Send + Unpin + 'static>(
    stream: S,
    config: Arc<server::Config>,
    handler: Handler,
) {
    let count = handler.counts.clone();
    count.connected.fetch_add(1, Ordering::SeqCst);
    if let Ok((_, driver)) = server::start_stream(config, stream, handler).await {
        let _ = driver.await;
    }
    count.closed.fetch_add(1, Ordering::SeqCst);
    count.entered.notify_one();
}

enum Open {
    File(std::fs::File),
    Directory(VecDeque<sftp::File>),
}

struct Files {
    root: PathBuf,
    handles: BTreeMap<sftp::SftpHandle, Open>,
    count: u32,
    counts: Arc<Counts>,
    mode: watch::Receiver<Mode>,
}

impl Files {
    fn path(&self, requested: &sftp::SftpString) -> Result<PathBuf, sftp::StatusCode> {
        let name = requested
            .to_str()
            .map_err(|_| sftp::StatusCode::BadMessage)?;
        let path = Path::new(name);
        if path.is_absolute()
            || path
                .components()
                .any(|part| matches!(part, std::path::Component::ParentDir))
        {
            return Err(sftp::StatusCode::PermissionDenied);
        }
        Ok(self.root.join(path))
    }

    fn register(&mut self, id: u32, open: Open) -> sftp::Handle {
        self.count += 1;
        let handle = self.count.to_be_bytes().to_vec().into();
        self.handles.insert(handle, open);
        sftp::Handle {
            id,
            handle: self.count.to_be_bytes().to_vec().into(),
        }
    }

    fn file(&mut self, handle: &sftp::SftpHandle) -> Result<&mut std::fs::File, sftp::StatusCode> {
        match self.handles.get_mut(handle) {
            Some(Open::File(file)) => Ok(file),
            _ => Err(sftp::StatusCode::NoSuchFile),
        }
    }
}

fn status(id: u32) -> sftp::Status {
    sftp::Status {
        id,
        status_code: sftp::StatusCode::Ok,
        error_message: String::new(),
        language_tag: String::new(),
    }
}

fn file_error(error: std::io::Error) -> sftp::StatusCode {
    match error.kind() {
        std::io::ErrorKind::NotFound => sftp::StatusCode::NoSuchFile,
        std::io::ErrorKind::PermissionDenied => sftp::StatusCode::PermissionDenied,
        _ => sftp::StatusCode::Failure,
    }
}

impl sftp_server::Handler for Files {
    type Error = sftp::StatusCode;
    fn unimplemented(&self) -> Self::Error {
        sftp::StatusCode::OpUnsupported
    }

    async fn init(
        &mut self,
        _: u32,
        _: std::collections::HashMap<String, String>,
    ) -> Result<sftp::Version, Self::Error> {
        let mut reply = sftp::Version::new();
        if *self.mode.borrow() != Mode::SftpNoReplace {
            reply
                .extensions
                .insert("posix-rename@openssh.com".into(), "1".into());
        }
        Ok(reply)
    }

    async fn lstat(&mut self, id: u32, path: sftp::SftpString) -> Result<sftp::Attrs, Self::Error> {
        let attrs = (&std::fs::symlink_metadata(self.path(&path)?).map_err(file_error)?).into();
        Ok(sftp::Attrs { id, attrs })
    }

    async fn open(
        &mut self,
        id: u32,
        path: sftp::SftpString,
        flags: sftp::OpenFlags,
        _: sftp::FileAttributes,
    ) -> Result<sftp::Handle, Self::Error> {
        use sftp::OpenFlags as F;
        let file = std::fs::OpenOptions::new()
            .read(flags.contains(F::READ))
            .write(flags.contains(F::WRITE))
            .create(flags.contains(F::CREATE))
            .create_new(flags.contains(F::EXCLUDE))
            .open(self.path(&path)?)
            .map_err(file_error)?;
        Ok(self.register(id, Open::File(file)))
    }

    async fn close(
        &mut self,
        id: u32,
        handle: sftp::SftpHandle,
    ) -> Result<sftp::Status, Self::Error> {
        self.handles
            .remove(&handle)
            .ok_or(sftp::StatusCode::NoSuchFile)?;
        Ok(status(id))
    }

    async fn read(
        &mut self,
        id: u32,
        handle: sftp::SftpHandle,
        offset: u64,
        len: u32,
    ) -> Result<sftp::Data, Self::Error> {
        let file = self.file(&handle)?;
        file.seek(SeekFrom::Start(offset)).map_err(file_error)?;
        let mut data = vec![0; len.min(32_768) as usize];
        let count = file.read(&mut data).map_err(file_error)?;
        if count == 0 {
            return Err(sftp::StatusCode::Eof);
        }
        data.truncate(count);
        Ok(sftp::Data { id, data })
    }

    async fn write(
        &mut self,
        id: u32,
        handle: sftp::SftpHandle,
        offset: u64,
        data: Vec<u8>,
    ) -> Result<sftp::Status, Self::Error> {
        let file = self.file(&handle)?;
        file.seek(SeekFrom::Start(offset)).map_err(file_error)?;
        file.write_all(&data).map_err(file_error)?;
        Ok(status(id))
    }

    async fn fstat(
        &mut self,
        id: u32,
        handle: sftp::SftpHandle,
    ) -> Result<sftp::Attrs, Self::Error> {
        let attrs = (&self.file(&handle)?.metadata().map_err(file_error)?).into();
        Ok(sftp::Attrs { id, attrs })
    }

    async fn fsetstat(
        &mut self,
        id: u32,
        handle: sftp::SftpHandle,
        attrs: sftp::FileAttributes,
    ) -> Result<sftp::Status, Self::Error> {
        let permissions = PermissionsExt::from_mode(attrs.permissions.unwrap());
        self.file(&handle)?
            .set_permissions(permissions)
            .map_err(file_error)?;
        Ok(status(id))
    }

    async fn opendir(
        &mut self,
        id: u32,
        path: sftp::SftpString,
    ) -> Result<sftp::Handle, Self::Error> {
        let entries = std::fs::read_dir(self.path(&path)?).map_err(file_error)?;
        let data = entries
            .map(|entry| {
                let entry = entry.map_err(file_error)?;
                let attrs = (&std::fs::symlink_metadata(entry.path()).map_err(file_error)?).into();
                Ok(sftp::File {
                    filename: entry.file_name().to_string_lossy().as_ref().into(),
                    longname: String::new(),
                    attrs,
                })
            })
            .collect::<Result<_, Self::Error>>()?;
        Ok(self.register(id, Open::Directory(data)))
    }

    async fn readdir(
        &mut self,
        id: u32,
        handle: sftp::SftpHandle,
    ) -> Result<sftp::Name, Self::Error> {
        match self.handles.get_mut(&handle) {
            Some(Open::Directory(entries)) => {
                let file = entries.pop_front().ok_or(sftp::StatusCode::Eof)?;
                Ok(sftp::Name {
                    id,
                    files: vec![file],
                })
            }
            _ => Err(sftp::StatusCode::NoSuchFile),
        }
    }

    async fn remove(
        &mut self,
        id: u32,
        path: sftp::SftpString,
    ) -> Result<sftp::Status, Self::Error> {
        std::fs::remove_file(self.path(&path)?).map_err(file_error)?;
        self.counts.commits.fetch_add(1, Ordering::SeqCst);
        Ok(status(id))
    }

    async fn rmdir(
        &mut self,
        id: u32,
        path: sftp::SftpString,
    ) -> Result<sftp::Status, Self::Error> {
        std::fs::remove_dir(self.path(&path)?).map_err(file_error)?;
        self.counts.commits.fetch_add(1, Ordering::SeqCst);
        Ok(status(id))
    }

    async fn rename(
        &mut self,
        id: u32,
        old: sftp::SftpString,
        new: sftp::SftpString,
    ) -> Result<sftp::Status, Self::Error> {
        let old = self.path(&old)?;
        let new = self.path(&new)?;
        std::fs::hard_link(&old, new).map_err(file_error)?;
        std::fs::remove_file(old).map_err(file_error)?;
        self.counts.commits.fetch_add(1, Ordering::SeqCst);
        Ok(status(id))
    }

    async fn extended(
        &mut self,
        id: u32,
        request: String,
        data: Vec<u8>,
    ) -> Result<sftp::Packet, Self::Error> {
        assert_eq!(request, "posix-rename@openssh.com");
        let (old, new): (sftp::SftpString, sftp::SftpString) =
            russh_sftp::de::from_bytes(&mut data.into())
                .map_err(|_| sftp::StatusCode::BadMessage)?;
        std::fs::rename(self.path(&old)?, self.path(&new)?).map_err(file_error)?;
        self.counts.commits.fetch_add(1, Ordering::SeqCst);
        if *self.mode.borrow() == Mode::SftpRenameLost {
            std::future::pending::<()>().await;
        }
        Ok(status(id).into())
    }
}
