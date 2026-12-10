use super::{CapabilityFuture, CapabilityResult};
use canaveral_domain::{ErrorCode, LeaseTarget, ProjectScope};
use russh::{
    client,
    keys::{
        self,
        key::PrivateKeyWithHashAlg,
        ssh_key::{private::Ed25519Keypair, Algorithm, Fingerprint, HashAlg},
    },
    Preferred,
};
use rustix::fs::{Mode, OFlags};
use std::{
    borrow::Cow,
    fs::File,
    io::{self, Read, Write},
    num::NonZeroU16,
    os::unix::fs::MetadataExt,
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    sync::{OwnedSemaphorePermit, Semaphore},
    task::JoinHandle,
    time::timeout,
};
use uuid::Uuid;

pub(super) const SSH_WINDOW: u32 = 32 * 1024;
pub(super) const SSH_PACKET: u32 = 32 * 1024;
pub(super) const PHASE: Duration = Duration::from_secs(5);
/// The node cannot verify the server key on a later exchange, so any rekey
/// retires the transport. AES-GCM keeps the library's 1 GiB byte limits;
/// time alone never forces a rekey of a healthy transport.
pub(super) const REKEY_TIME_LIMIT: Duration = Duration::from_secs(10 * 365 * 24 * 60 * 60);

trait Transport: AsyncRead + AsyncWrite + Send + Unpin {}
impl<T: AsyncRead + AsyncWrite + Send + Unpin> Transport for T {}

/// A connection on the assigned execution's private attachment.
pub struct SshSocket(Box<dyn Transport>);

impl SshSocket {
    pub fn from_stream(stream: impl AsyncRead + AsyncWrite + Send + Unpin + 'static) -> Self {
        Self(Box::new(stream))
    }
}

/// Resolve the target through the supervisor's lease attachment and fence the
/// supplied execution. The caller cannot select a destination or address.
pub trait SshEndpoint: Send + Sync {
    fn connect(&self, target: LeaseTarget, execution: Uuid) -> CapabilityFuture<'_, SshSocket>;
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub struct SshProjectSecret {
    pub project: ProjectScope,
    pub secret: Uuid,
}

/// Resolve credential material using the installation's project secret store.
pub trait SshSecretResolver: Send + Sync {
    fn resolve(
        &self,
        target: LeaseTarget,
        reference: SshProjectSecret,
    ) -> CapabilityFuture<'_, SshKey>;
}

/// An Ed25519 credential. A driver can obtain only its public representation.
pub struct SshKey(Arc<keys::PrivateKey>);

impl SshKey {
    pub fn generate() -> CapabilityResult<Self> {
        let mut seed = zeroize::Zeroizing::new([0; 32]);
        getrandom::fill(seed.as_mut()).map_err(|_| ErrorCode::Internal)?;
        let keypair = Ed25519Keypair::from_seed(&seed);
        let key = keys::PrivateKey::new(keypair.into(), "").map_err(|_| ErrorCode::Internal)?;
        Ok(Self(Arc::new(key)))
    }

    pub fn from_openssh(encoded: &str) -> CapabilityResult<Self> {
        if encoded.len() > 16 * 1024 {
            return Err(ErrorCode::CapabilityPermissionDenied);
        }
        let key = keys::decode_secret_key(encoded, None)
            .map_err(|_| ErrorCode::CapabilityPermissionDenied)?;
        if key.algorithm() != Algorithm::Ed25519 {
            return Err(ErrorCode::CapabilityPermissionDenied);
        }
        Ok(Self(Arc::new(key)))
    }

    pub fn public_key(&self) -> CapabilityResult<String> {
        self.0
            .public_key()
            .to_openssh()
            .map_err(|_| ErrorCode::Internal)
    }
}

pub enum SshCredential {
    Injected(Arc<SshKey>),
    Project {
        reference: SshProjectSecret,
        resolver: Arc<dyn SshSecretResolver>,
    },
}

impl SshCredential {
    pub(super) async fn key(&self, target: LeaseTarget) -> CapabilityResult<Arc<keys::PrivateKey>> {
        match self {
            Self::Injected(key) => Ok(key.0.clone()),
            Self::Project {
                reference,
                resolver,
            } => {
                if reference.project != target.scope.project || reference.secret.is_nil() {
                    return Err(ErrorCode::CapabilityPermissionDenied);
                }
                Ok(deadline(resolver.resolve(target, *reference)).await??.0)
            }
        }
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub struct SshHostKey([u8; 32]);

impl SshHostKey {
    pub fn from_openssh(encoded: &str) -> CapabilityResult<Self> {
        if encoded.len() > 4096 {
            return Err(ErrorCode::InvalidRequest);
        }
        let parsed =
            keys::PublicKey::from_openssh(encoded).map_err(|_| ErrorCode::InvalidRequest)?;
        Self::from_key(&parsed).ok_or(ErrorCode::InvalidRequest)
    }

    fn from_key(key: &keys::PublicKey) -> Option<Self> {
        if key.algorithm() != Algorithm::Ed25519 {
            return None;
        }
        match key.fingerprint(HashAlg::Sha256) {
            Fingerprint::Sha256(digest) => Some(Self(digest)),
            _ => None,
        }
    }
}

pub(super) struct Pin {
    directory: Arc<File>,
    path: std::path::PathBuf,
    attested: Option<SshHostKey>,
    cached: Mutex<Option<SshHostKey>>,
}

impl Pin {
    pub fn new(
        directory: &Path,
        execution: Uuid,
        attested: Option<SshHostKey>,
    ) -> io::Result<Self> {
        let handle = File::from(rustix::fs::open(
            directory,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )?);
        let metadata = handle.metadata()?;
        if metadata.uid() != rustix::process::geteuid().as_raw() || metadata.mode() & 0o077 != 0 {
            return Err(io::Error::from(io::ErrorKind::PermissionDenied));
        }
        Ok(Self {
            directory: Arc::new(handle),
            path: directory.join(format!("ssh-{execution}.host-key")),
            attested,
            cached: Mutex::new(None),
        })
    }

    pub fn directory(&self) -> Arc<File> {
        self.directory.clone()
    }

    /// Remove the pin of an ended execution. A missing pin is already removed.
    pub fn retire(&self) -> io::Result<()> {
        let filename = self.path.file_name().ok_or(io::ErrorKind::InvalidInput)?;
        match rustix::fs::unlinkat(&*self.directory, filename, rustix::fs::AtFlags::empty()) {
            Ok(()) | Err(rustix::io::Errno::NOENT) => {}
            Err(error) => return Err(error.into()),
        }
        self.directory.sync_all()
    }

    fn read(&self) -> CapabilityResult<Option<SshHostKey>> {
        let cached = *self.cached.lock().map_err(|_| ErrorCode::Internal)?;
        let expected = cached.or(self.attested);
        let filename = self
            .path
            .file_name()
            .ok_or(ErrorCode::CapabilityUnavailable)?;
        let mut file = match rustix::fs::openat(
            &*self.directory,
            filename,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        ) {
            Ok(file) => File::from(file),
            Err(rustix::io::Errno::NOENT) => {
                if cached.is_some() {
                    return Err(ErrorCode::CapabilityUnavailable);
                }
                return Ok(self.attested);
            }
            Err(_) => return Err(ErrorCode::CapabilityUnavailable),
        };
        let metadata = file
            .metadata()
            .map_err(|_| ErrorCode::CapabilityUnavailable)?;
        if !metadata.is_file() || metadata.len() != 32 {
            return Err(ErrorCode::CapabilityUnavailable);
        }
        let mut digest = [0; 32];
        file.read_exact(&mut digest)
            .map_err(|_| ErrorCode::CapabilityUnavailable)?;
        let key = SshHostKey(digest);
        if expected.is_some_and(|expected| key != expected) {
            return Err(ErrorCode::CapabilitySshHostKeyChanged);
        }
        Ok(Some(key))
    }

    fn save(&self, actual: SshHostKey) -> CapabilityResult<()> {
        if self.read()?.is_some_and(|expected| expected != actual) {
            return Err(ErrorCode::CapabilitySshHostKeyChanged);
        }
        let parent = self.path.parent().ok_or(ErrorCode::CapabilityUnavailable)?;
        let mut temp = tempfile::NamedTempFile::new_in(parent)
            .map_err(|_| ErrorCode::CapabilityUnavailable)?;
        temp.write_all(&actual.0)
            .and_then(|_| temp.as_file().sync_all())
            .map_err(|_| ErrorCode::CapabilityUnavailable)?;
        match temp.persist_noclobber(&self.path) {
            Ok(_) => self
                .directory
                .sync_all()
                .map_err(|_| ErrorCode::CapabilityUnavailable),
            Err(error) if error.error.kind() == io::ErrorKind::AlreadyExists => {
                if self.read()? == Some(actual) {
                    self.directory
                        .sync_all()
                        .map_err(|_| ErrorCode::CapabilityUnavailable)
                } else {
                    Err(ErrorCode::CapabilitySshHostKeyChanged)
                }
            }
            Err(_) => Err(ErrorCode::CapabilityUnavailable),
        }?;
        *self.cached.lock().map_err(|_| ErrorCode::Internal)? = Some(actual);
        Ok(())
    }
}

#[derive(Debug)]
pub(super) struct PeerError(ErrorCode);

impl From<russh::Error> for PeerError {
    fn from(_: russh::Error) -> Self {
        Self(ErrorCode::CapabilityIo)
    }
}

pub(super) struct Peer {
    expected: Arc<Mutex<Option<SshHostKey>>>,
    initial_exchange_complete: bool,
    lease: Uuid,
    execution: Uuid,
}

impl client::Handler for Peer {
    type Error = PeerError;

    async fn check_server_key(
        &mut self,
        public: &russh::keys::PublicKeyOrCertificate,
    ) -> Result<bool, Self::Error> {
        let keys::PublicKeyOrCertificate::PublicKey { key, .. } = public else {
            return Err(PeerError(ErrorCode::CapabilitySshHostKeyChanged));
        };
        let actual =
            SshHostKey::from_key(key).ok_or(PeerError(ErrorCode::CapabilitySshHostKeyChanged))?;
        let mut expected = self
            .expected
            .lock()
            .map_err(|_| PeerError(ErrorCode::Internal))?;
        if expected.is_some_and(|old| old != actual) {
            return Err(PeerError(ErrorCode::CapabilitySshHostKeyChanged));
        }
        *expected = Some(actual);
        Ok(true)
    }

    async fn kex_done(
        &mut self,
        _: Option<&[u8]>,
        names: &russh::Names,
        _: &mut client::Session,
    ) -> Result<(), Self::Error> {
        // russh 0.66 checks the server key only on the initial exchange.
        if self.initial_exchange_complete {
            // Either side reached the 1 GiB AES-GCM byte limit, or the server
            // asked to rekey. Running commands lose their exit evidence.
            tracing::warn!(
                condition = "ssh_transport_retired_at_rekey",
                lease_id = %self.lease,
                execution_id = %self.execution,
                "SSH key re-exchange retired the transport; running commands become unknown and hold the execution"
            );
            return Err(PeerError(ErrorCode::CapabilityChannelLost));
        }
        if !names.strict_kex() {
            return Err(PeerError(ErrorCode::CapabilityUnsupported));
        }
        self.initial_exchange_complete = true;
        Ok(())
    }

    // The guest's server may open channels toward the node. The node offers
    // no forwarding, agent, X11 or session service, so every typed request is
    // refused before a channel exists. Unknown types use the library refusal.
    async fn server_channel_open_forwarded_tcpip(
        &mut self,
        _: russh::Channel<client::Msg>,
        _: &str,
        _: u32,
        _: &str,
        _: u32,
        reply: client::ChannelOpenHandle,
        _: &mut client::Session,
    ) -> Result<(), Self::Error> {
        refuse(reply).await
    }

    async fn server_channel_open_forwarded_streamlocal(
        &mut self,
        _: russh::Channel<client::Msg>,
        _: &str,
        reply: client::ChannelOpenHandle,
        _: &mut client::Session,
    ) -> Result<(), Self::Error> {
        refuse(reply).await
    }

    async fn server_channel_open_agent_forward(
        &mut self,
        _: russh::Channel<client::Msg>,
        reply: client::ChannelOpenHandle,
        _: &mut client::Session,
    ) -> Result<(), Self::Error> {
        refuse(reply).await
    }

    async fn server_channel_open_session(
        &mut self,
        _: russh::Channel<client::Msg>,
        reply: client::ChannelOpenHandle,
        _: &mut client::Session,
    ) -> Result<(), Self::Error> {
        refuse(reply).await
    }

    async fn server_channel_open_direct_tcpip(
        &mut self,
        _: russh::Channel<client::Msg>,
        _: &str,
        _: u32,
        _: &str,
        _: u32,
        reply: client::ChannelOpenHandle,
        _: &mut client::Session,
    ) -> Result<(), Self::Error> {
        refuse(reply).await
    }

    async fn server_channel_open_direct_streamlocal(
        &mut self,
        _: russh::Channel<client::Msg>,
        _: &str,
        reply: client::ChannelOpenHandle,
        _: &mut client::Session,
    ) -> Result<(), Self::Error> {
        refuse(reply).await
    }

    async fn server_channel_open_x11(
        &mut self,
        _: russh::Channel<client::Msg>,
        _: &str,
        _: u32,
        reply: client::ChannelOpenHandle,
        _: &mut client::Session,
    ) -> Result<(), Self::Error> {
        refuse(reply).await
    }
}

async fn refuse(reply: client::ChannelOpenHandle) -> Result<(), PeerError> {
    reply
        .reject(russh::ChannelOpenFailure::AdministrativelyProhibited)
        .await;
    Ok(())
}

struct Proxy(JoinHandle<()>);

impl Drop for Proxy {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// The node-wide budget of open SSH transports, shared by every provider.
///
/// Each command, terminal and file session holds its own transport, so a
/// stalled reader can block only its own job. The budget refuses a transport
/// over the bound instead of queueing it.
#[derive(Clone)]
pub struct SshTransports(Arc<Semaphore>);

impl SshTransports {
    /// The bound a node uses unless its operator sets another.
    pub const NODE_LIMIT: NonZeroU16 = NonZeroU16::new(64).unwrap();

    pub fn new(limit: NonZeroU16) -> Self {
        Self(Arc::new(Semaphore::new(limit.get().into())))
    }
}

impl Default for SshTransports {
    fn default() -> Self {
        Self::new(Self::NODE_LIMIT)
    }
}

/// The target and node permits one transport holds until it is dropped.
pub(super) struct Permits {
    _target: OwnedSemaphorePermit,
    _node: OwnedSemaphorePermit,
}

/// Opens one authenticated transport per job for a single binding.
pub(super) struct Dialer {
    pub endpoint: Arc<dyn SshEndpoint>,
    pub credential: SshCredential,
    pub pin: Pin,
    pub target: LeaseTarget,
    pub execution: Uuid,
    pub account: String,
    pub per_target: Arc<Semaphore>,
    pub node: SshTransports,
}

impl Dialer {
    fn reserve(&self) -> CapabilityResult<Permits> {
        let refuse = |bound: &'static str| {
            tracing::warn!(
                condition = "ssh_transport_limit_reached",
                bound,
                lease_id = %self.target.scope.lease_id,
                execution_id = %self.execution,
                "SSH transport refused at the concurrent transport bound"
            );
            ErrorCode::CapabilityLimitExceeded
        };
        let target = self
            .per_target
            .clone()
            .try_acquire_owned()
            .map_err(|_| refuse("target"))?;
        let node = self
            .node
            .0
            .clone()
            .try_acquire_owned()
            .map_err(|_| refuse("node"))?;
        Ok(Permits {
            _target: target,
            _node: node,
        })
    }

    /// Reserve a transport within both bounds, then attach, verify the host
    /// key and authenticate it.
    pub async fn connect(&self) -> CapabilityResult<Connection> {
        let permits = self.reserve()?;
        let key = self.credential.key(self.target).await?;
        Connection::connect(
            &*self.endpoint,
            self.target,
            self.execution,
            &self.pin,
            &self.account,
            key,
            permits,
        )
        .await
    }
}

/// One authenticated transport. Dropping it closes the attachment and returns
/// its permits, including when the task that owns it panics.
pub(super) struct Connection {
    pub handle: Arc<client::Handle<Peer>>,
    proxy: Proxy,
    _liveness: Proxy,
    _permits: Permits,
}

const LIVENESS_INTERVAL: Duration = Duration::from_secs(10);
const LIVENESS_REPLY: Duration = Duration::from_secs(20);

/// Probe the server with at most one ping outstanding and return when one goes
/// unanswered. russh's own keepalive queues an entry per probe until the
/// server answers and resets its miss count on any traffic, so a server that
/// never answers but keeps sending would grow that queue without bound.
async fn liveness<P>(mut ping: impl FnMut() -> P)
where
    P: std::future::Future<Output = Result<(), russh::Error>>,
{
    loop {
        tokio::time::sleep(LIVENESS_INTERVAL).await;
        if !matches!(timeout(LIVENESS_REPLY, ping()).await, Ok(Ok(()))) {
            return;
        }
    }
}

fn client_config() -> client::Config {
    client::Config {
        window_size: SSH_WINDOW,
        maximum_packet_size: SSH_PACKET,
        channel_buffer_size: 4,
        // The node runs its own liveness probe; see `liveness`.
        keepalive_interval: None,
        inactivity_timeout: Some(Duration::from_secs(300)),
        limits: russh::Limits {
            rekey_time_limit: REKEY_TIME_LIMIT,
            ..russh::Limits::default()
        },
        preferred: Preferred {
            kex: Cow::Borrowed(&[
                russh::kex::CURVE25519,
                russh::kex::EXTENSION_OPENSSH_STRICT_KEX_AS_CLIENT,
            ]),
            key: Cow::Borrowed(&[Algorithm::Ed25519]),
            host_key_certificates: Cow::Borrowed(&[]),
            cipher: Cow::Borrowed(&[russh::cipher::AES_256_GCM, russh::cipher::AES_128_GCM]),
            mac: Cow::Borrowed(&[russh::mac::HMAC_SHA256]),
            compression: Cow::Borrowed(&[russh::compression::NONE]),
        },
        ..Default::default()
    }
}

pub(super) async fn deadline<T>(
    future: impl std::future::Future<Output = T>,
) -> CapabilityResult<T> {
    timeout(PHASE, future)
        .await
        .map_err(|_| ErrorCode::CapabilityDeadlineExceeded)
}

impl Connection {
    pub async fn connect(
        endpoint: &dyn SshEndpoint,
        target: LeaseTarget,
        execution: Uuid,
        pin: &Pin,
        user: &str,
        key: Arc<keys::PrivateKey>,
        permits: Permits,
    ) -> CapabilityResult<Self> {
        let expected = Arc::new(Mutex::new(pin.read()?));
        let SshSocket(mut remote) = deadline(endpoint.connect(target, execution)).await??;
        let (local, mut proxy) = tokio::io::duplex(SSH_WINDOW as usize);
        let proxy = Proxy(tokio::spawn(async move {
            let _ = tokio::io::copy_bidirectional(&mut proxy, &mut remote).await;
        }));
        let config = client_config();
        let mut handle = deadline(client::connect_stream(
            Arc::new(config),
            local,
            Peer {
                expected: expected.clone(),
                initial_exchange_complete: false,
                lease: target.scope.lease_id,
                execution,
            },
        ))
        .await?
        .map_err(|error| error.0)?;
        let key = PrivateKeyWithHashAlg::new(key, None);
        let authentication = deadline(handle.authenticate_publickey(user, key))
            .await?
            .map_err(|_| ErrorCode::CapabilityIo)?;
        if !authentication.success() {
            return Err(ErrorCode::CapabilityPermissionDenied);
        }
        let actual = expected
            .lock()
            .map_err(|_| ErrorCode::Internal)?
            .ok_or(ErrorCode::CapabilityIo)?;
        pin.save(actual)?;
        let handle = Arc::new(handle);
        let probe = handle.clone();
        let liveness = Proxy(tokio::spawn(async move {
            let target = &probe;
            liveness(|| target.send_ping()).await;
            let _ = probe
                .disconnect(russh::Disconnect::ByApplication, "", "")
                .await;
        }));
        Ok(Self {
            handle,
            proxy,
            _liveness: liveness,
            _permits: permits,
        })
    }

    pub async fn channel(&self) -> CapabilityResult<russh::Channel<client::Msg>> {
        deadline(self.handle.channel_open_session())
            .await
            .map_err(|_| ErrorCode::CapabilityChannelLost)?
            .map_err(|_| ErrorCode::CapabilityIo)
    }

    /// Disconnect and let the attachment flush within the phase deadline,
    /// then drop it. Dropping without this still closes the attachment, but
    /// can cut off the final channel close and disconnect messages.
    pub async fn close(mut self) {
        if !self.handle.is_closed() {
            let _ = deadline(
                self.handle
                    .disconnect(russh::Disconnect::ByApplication, "", ""),
            )
            .await;
        }
        let _ = deadline(&mut self.proxy.0).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use canaveral_domain::{LeaseScope, NodeActor};
    use std::os::unix::fs::PermissionsExt;
    use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream};

    struct Raw(Mutex<Option<DuplexStream>>);

    impl SshEndpoint for Raw {
        fn connect(&self, _: LeaseTarget, _: Uuid) -> CapabilityFuture<'_, SshSocket> {
            Box::pin(async {
                Ok(SshSocket::from_stream(
                    self.0.lock().unwrap().take().unwrap(),
                ))
            })
        }
    }

    struct StalledAttachment;

    impl SshEndpoint for StalledAttachment {
        fn connect(&self, _: LeaseTarget, _: Uuid) -> CapabilityFuture<'_, SshSocket> {
            Box::pin(std::future::pending())
        }
    }

    #[test]
    fn injected_keys_are_fresh_and_expose_only_the_public_half() {
        let first = SshKey::generate().unwrap().public_key().unwrap();
        let second = SshKey::generate().unwrap().public_key().unwrap();
        assert_ne!(first, second);
        assert!(SshHostKey::from_openssh(&first).is_ok());
        assert_eq!(
            SshKey::from_openssh(&first).err(),
            Some(ErrorCode::CapabilityPermissionDenied)
        );
    }

    fn target() -> LeaseTarget {
        LeaseTarget {
            scope: LeaseScope {
                project: ProjectScope {
                    organisation_id: Uuid::from_u128(1),
                    project_id: Uuid::from_u128(2),
                },
                request_id: Uuid::from_u128(3),
                lease_id: Uuid::from_u128(4),
            },
            node: NodeActor {
                node_id: Uuid::from_u128(5),
                incarnation: 1,
            },
        }
    }

    async fn handshake(endpoint: &dyn SshEndpoint) -> CapabilityResult<Connection> {
        handshake_holding(endpoint, permits()).await
    }

    async fn handshake_holding(
        endpoint: &dyn SshEndpoint,
        permits: Permits,
    ) -> CapabilityResult<Connection> {
        let root = tempfile::tempdir().unwrap();
        std::fs::set_permissions(root.path(), PermissionsExt::from_mode(0o700)).unwrap();
        let execution = Uuid::from_u128(6);
        let pin = Pin::new(root.path(), execution, None).unwrap();
        Connection::connect(
            endpoint,
            target(),
            execution,
            &pin,
            "fixture",
            SshKey::generate().unwrap().0,
            permits,
        )
        .await
    }

    fn permits() -> Permits {
        let one = || Arc::new(Semaphore::new(1)).try_acquire_owned().unwrap();
        Permits {
            _target: one(),
            _node: one(),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn oversized_ssh_banner_and_packet_are_refused_without_waiting_for_more_bytes() {
        for incoming in [
            [b'x'; 256].to_vec(),
            [
                b"SSH-2.0-fixture\r\n".as_slice(),
                &(8 * 1024 * 1024u32).to_be_bytes(),
            ]
            .concat(),
        ] {
            let (node, mut peer) = tokio::io::duplex(8192);
            peer.write_all(&incoming).await.unwrap();
            let start = tokio::time::Instant::now();
            let result = handshake(&Raw(Mutex::new(Some(node)))).await;
            assert_eq!(result.err(), Some(ErrorCode::CapabilityIo));
            assert_eq!(start.elapsed(), Duration::ZERO);
            drop(peer);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn attachment_identification_and_key_exchange_stalls_time_out() {
        let start = tokio::time::Instant::now();
        let result = handshake(&StalledAttachment).await;
        assert_eq!(result.err(), Some(ErrorCode::CapabilityDeadlineExceeded));
        assert_eq!(start.elapsed(), PHASE);
        for banner in [false, true] {
            let (node, mut peer) = tokio::io::duplex(8192);
            if banner {
                peer.write_all(b"SSH-2.0-fixture\r\n").await.unwrap();
            }
            let start = tokio::time::Instant::now();
            let result = handshake(&Raw(Mutex::new(Some(node)))).await;
            assert_eq!(result.err(), Some(ErrorCode::CapabilityDeadlineExceeded));
            assert_eq!(start.elapsed(), PHASE);
            let mut hello = Vec::new();
            timeout(Duration::from_secs(1), peer.read_to_end(&mut hello))
                .await
                .unwrap()
                .unwrap();
            assert!(hello.starts_with(b"SSH-2.0-"));
            assert!(hello.len() <= SSH_WINDOW as usize);
        }
    }

    #[test]
    fn the_client_never_rekeys_on_time_and_keeps_the_byte_limits() {
        // russh measures this limit on the system clock, so it is checked on
        // the configuration rather than by waiting an hour. The library
        // default of one hour would retire every long-lived transport.
        let limits = client_config().limits;
        assert_eq!(limits.rekey_time_limit, REKEY_TIME_LIMIT);
        assert!(REKEY_TIME_LIMIT >= Duration::from_secs(365 * 24 * 60 * 60));
        assert_eq!(limits.rekey_read_limit, 1 << 30);
        assert_eq!(limits.rekey_write_limit, 1 << 30);
    }

    #[tokio::test(start_paused = true)]
    async fn liveness_keeps_one_probe_outstanding_and_stops_when_it_is_unanswered() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let answered = AtomicUsize::new(0);
        let probe = timeout(Duration::from_secs(95), async {
            liveness(|| {
                answered.fetch_add(1, Ordering::SeqCst);
                std::future::ready(Ok(()))
            })
            .await
        })
        .await;
        assert!(
            probe.is_err(),
            "an answering server keeps the probe running"
        );
        assert_eq!(answered.load(Ordering::SeqCst), 9);

        let sent = AtomicUsize::new(0);
        let start = tokio::time::Instant::now();
        liveness(|| {
            sent.fetch_add(1, Ordering::SeqCst);
            std::future::pending()
        })
        .await;
        assert_eq!(start.elapsed(), LIVENESS_INTERVAL + LIVENESS_REPLY);
        assert_eq!(sent.load(Ordering::SeqCst), 1);
        assert!(client_config().keepalive_interval.is_none());
    }

    struct Accepting;

    impl russh::server::Handler for Accepting {
        type Error = russh::Error;

        async fn auth_publickey(
            &mut self,
            _: &str,
            _: russh::server::VerifiedPublicKey<'_>,
        ) -> Result<russh::server::Auth, Self::Error> {
            Ok(russh::server::Auth::Accept)
        }

        async fn channel_open_session(
            &mut self,
            _: russh::Channel<russh::server::Msg>,
            reply: russh::server::ChannelOpenHandle,
            _: &mut russh::server::Session,
        ) -> Result<(), Self::Error> {
            reply.accept().await;
            Ok(())
        }
    }

    #[tokio::test(start_paused = true)]
    async fn an_idle_answering_transport_outlives_the_inactivity_timeout() {
        let (endpoint, server) = in_memory_server();
        let connection = handshake(&endpoint).await.unwrap();
        let inactivity = client_config().inactivity_timeout.unwrap();
        tokio::time::sleep(inactivity * 3).await;
        assert!(!connection.handle.is_closed());
        assert!(connection.channel().await.is_ok());
        server.abort();
    }

    fn in_memory_server() -> (Raw, JoinHandle<()>) {
        let (node, guest) = tokio::io::duplex(SSH_WINDOW as usize);
        let key = keys::PrivateKey::new(Ed25519Keypair::from_seed(&[7; 32]).into(), "").unwrap();
        let config = russh::server::Config {
            keys: vec![key],
            inactivity_timeout: None,
            ..Default::default()
        };
        let server = tokio::spawn(async move {
            let (_, driver) = russh::server::start_stream(Arc::new(config), guest, Accepting)
                .await
                .unwrap();
            let _ = driver.await;
        });
        (Raw(Mutex::new(Some(node))), server)
    }

    #[tokio::test]
    async fn a_panicking_job_task_closes_its_transport_and_returns_its_permits() {
        let (endpoint, server) = in_memory_server();
        let target = Arc::new(Semaphore::new(1));
        let node = SshTransports::new(NonZeroU16::MIN);
        let permits = Permits {
            _target: target.clone().try_acquire_owned().unwrap(),
            _node: node.0.clone().try_acquire_owned().unwrap(),
        };
        let connection = handshake_holding(&endpoint, permits).await.unwrap();
        let job = tokio::spawn(async move {
            let _owned = connection;
            panic!("job task failure");
        });
        assert!(job.await.unwrap_err().is_panic());
        timeout(Duration::from_secs(5), server)
            .await
            .expect("the server must see the transport end")
            .unwrap();
        assert_eq!(target.available_permits(), 1);
        assert_eq!(node.0.available_permits(), 1);
    }

    #[test]
    fn each_bound_refuses_its_extra_transport_without_waiting() {
        let root = tempfile::tempdir().unwrap();
        std::fs::set_permissions(root.path(), PermissionsExt::from_mode(0o700)).unwrap();
        let dialer = |per_target, node| Dialer {
            endpoint: Arc::new(StalledAttachment),
            credential: SshCredential::Injected(Arc::new(SshKey::generate().unwrap())),
            pin: Pin::new(root.path(), Uuid::from_u128(6), None).unwrap(),
            target: target(),
            execution: Uuid::from_u128(6),
            account: "fixture".into(),
            per_target: Arc::new(Semaphore::new(per_target)),
            node,
        };
        let node = SshTransports::new(NonZeroU16::new(2).unwrap());
        let narrow = dialer(1, node.clone());
        let held = narrow.reserve().unwrap();
        assert_eq!(
            narrow.reserve().err(),
            Some(ErrorCode::CapabilityLimitExceeded)
        );
        assert_eq!(node.0.available_permits(), 1, "refused at the target bound");
        let wide = dialer(5, node.clone());
        let _second = wide.reserve().unwrap();
        assert_eq!(
            wide.reserve().err(),
            Some(ErrorCode::CapabilityLimitExceeded)
        );
        assert_eq!(
            wide.per_target.available_permits(),
            4,
            "refused at the node bound"
        );
        drop(held);
        assert!(wide.reserve().is_ok());
    }
}
