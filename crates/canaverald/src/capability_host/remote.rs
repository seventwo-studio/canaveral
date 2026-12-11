//! Versioned, mutually authenticated control traffic for managed file transfers.

use super::{
    contract, CapabilityCall, CapabilityCaller, CapabilityFuture, CapabilityHop, DisplayStream,
    FileTransferRoute, LifecycleOperation, NetworkHandle, NetworkOperation, TargetAdvertisement,
    CAPABILITY_CONNECT_TIMEOUT, CAPABILITY_REVOCATION_POLL,
};
use crate::now;
use canaveral_domain::{
    Actor, BulkLeaseRefusal, ErrorCode, LeaseScope, LeaseTarget, NodeActor, ProjectScope, Query,
    QueryKind, Store, View,
};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    net::SocketAddr,
    num::NonZeroU64,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::watch,
    task::JoinSet,
    time::{interval, timeout, MissedTickBehavior},
};
use uuid::Uuid;

pub mod data;
mod relay;
mod retained;
pub use retained::StagingLimits;
mod tls;
pub use super::LocalCapabilityHop;
pub use tls::NodeCredentials;

const FRAME_BYTES: usize = 4096;
const MAX_CONNECTIONS: usize = 64;
const CONTROL_WRITE_TIMEOUT: Duration = Duration::from_secs(2);
const CONTROL_TIMEOUT: Duration = Duration::from_secs(15);
type Result<T> = std::result::Result<T, Refusal>;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "reason", content = "detail", rename_all = "snake_case")]
pub enum Refusal {
    Lease(BulkLeaseRefusal),
    StaleIncarnation,
    ControlAuthorityRevoked,
    WrongExecution,
    Fenced,
    TargetUnavailable,
    UnsupportedOperation,
    JobLimit,
    TargetLimit,
    NodeLimit,
    TransferBytes,
    TargetBytes,
    NodeBytes,
    Cancelled,
    Protocol,
    Unavailable,
}

impl Refusal {
    fn revokes_session(self) -> bool {
        matches!(
            self,
            Self::Lease(_)
                | Self::StaleIncarnation
                | Self::ControlAuthorityRevoked
                | Self::WrongExecution
                | Self::Fenced
                // The data authority check uses this when the host leaf loses trust.
                | Self::TargetUnavailable
        )
    }
}

impl From<Refusal> for ErrorCode {
    fn from(refusal: Refusal) -> Self {
        match refusal {
            Refusal::Lease(BulkLeaseRefusal::TargetUnavailable) => Self::CapabilityUnavailable,
            Refusal::Lease(_) => Self::CapabilityLeaseEnded,
            Refusal::UnsupportedOperation => Self::CapabilityUnsupported,
            Refusal::JobLimit | Refusal::TargetLimit | Refusal::NodeLimit => Self::CapabilityBusy,
            Refusal::TransferBytes | Refusal::TargetBytes | Refusal::NodeBytes => {
                Self::CapabilityLimitExceeded
            }
            Refusal::Cancelled => Self::CapabilityCancelled,
            _ => Self::CapabilityUnavailable,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct AdmissionLimits {
    pub per_job: usize,
    pub per_target: usize,
    pub per_node: usize,
}

impl Default for AdmissionLimits {
    fn default() -> Self {
        Self {
            per_job: 2,
            per_target: 4,
            per_node: 32,
        }
    }
}

struct Admission {
    limits: AdmissionLimits,
    in_flight: Mutex<BTreeMap<LeaseScope, usize>>,
}

impl Admission {
    fn new(limits: AdmissionLimits) -> Result<Self> {
        if limits.per_job == 0
            || limits.per_job > limits.per_target
            || limits.per_target > limits.per_node
            || limits.per_node >= MAX_CONNECTIONS
        {
            return Err(Refusal::NodeLimit);
        }
        Ok(Self {
            limits,
            in_flight: Mutex::default(),
        })
    }

    fn take(&self, scope: LeaseScope) -> Result<AdmissionSlot<'_>> {
        let mut jobs = self.in_flight.lock().map_err(|_| Refusal::Unavailable)?;
        if jobs.get(&scope).copied().unwrap_or_default() >= self.limits.per_job {
            return Err(Refusal::JobLimit);
        }
        let target: usize = jobs
            .iter()
            .filter(|(other, _)| target_key(other) == target_key(&scope))
            .map(|(_, count)| count)
            .sum();
        if target >= self.limits.per_target {
            return Err(Refusal::TargetLimit);
        }
        if jobs.values().sum::<usize>() >= self.limits.per_node {
            return Err(Refusal::NodeLimit);
        }
        *jobs.entry(scope).or_default() += 1;
        Ok(AdmissionSlot {
            scope,
            admission: self,
        })
    }
}

fn target_key(scope: &LeaseScope) -> (ProjectScope, Uuid) {
    (scope.project, scope.request_id)
}

struct AdmissionSlot<'a> {
    scope: LeaseScope,
    admission: &'a Admission,
}

impl Drop for AdmissionSlot<'_> {
    fn drop(&mut self) {
        if let Ok(mut jobs) = self.admission.in_flight.lock() {
            if let std::collections::btree_map::Entry::Occupied(mut job) = jobs.entry(self.scope) {
                *job.get_mut() -= 1;
                if *job.get() == 0 {
                    job.remove();
                }
            }
        }
    }
}

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum Action {
    Discover,
    Prepare {
        channel: Uuid,
        operation: contract::Operation,
    },
    CancelFiles {
        channel: Uuid,
        download: bool,
        transfer: u64,
        mutation: u64,
    },
}

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Open {
    target: LeaseTarget,
    verifier: canaveral_domain::Verifier,
    action: Action,
}

#[derive(Deserialize, Serialize)]
#[serde(
    tag = "kind",
    content = "id",
    rename_all = "snake_case",
    deny_unknown_fields
)]
enum Control {
    Cancel,
    Ping(u64),
}

#[derive(Deserialize, Serialize)]
#[serde(
    tag = "kind",
    content = "value",
    rename_all = "snake_case",
    deny_unknown_fields
)]
enum Response {
    Route(Box<TargetAdvertisement>),
    Transfer(super::CapabilityResult<contract::Reply>),
    Prepared,
    Refused(Refusal),
    Pong(u64),
}

async fn read_frame<T: DeserializeOwned>(reader: &mut (impl AsyncRead + Unpin)) -> Result<T> {
    let len = reader.read_u32().await.map_err(|_| Refusal::Protocol)? as usize;
    if !(1..=FRAME_BYTES).contains(&len) {
        return Err(Refusal::Protocol);
    }
    let mut bytes = vec![0; len];
    reader
        .read_exact(&mut bytes)
        .await
        .map_err(|_| Refusal::Protocol)?;
    serde_json::from_slice(&bytes).map_err(|_| Refusal::Protocol)
}

async fn write_frame(writer: &mut (impl AsyncWrite + Unpin), frame: &impl Serialize) -> Result<()> {
    let bytes = serde_json::to_vec(frame).map_err(|_| Refusal::Protocol)?;
    if bytes.len() > FRAME_BYTES {
        return Err(Refusal::Protocol);
    }
    timeout(CONTROL_WRITE_TIMEOUT, async {
        writer.write_u32(bytes.len() as u32).await?;
        writer.write_all(&bytes).await?;
        writer.flush().await
    })
    .await
    .map_err(|_| Refusal::Unavailable)?
    .map_err(|_| Refusal::Unavailable)
}

async fn read(store: &impl Store, kind: QueryKind) -> Result<View> {
    let reply = timeout(
        CAPABILITY_CONNECT_TIMEOUT,
        store.read(Query {
            actor: Actor::Internal,
            at: now(),
            kind,
        }),
    )
    .await
    .map_err(|_| Refusal::Unavailable)?
    .map_err(|_| Refusal::Unavailable)?
    .map_err(|_| Refusal::Unavailable)?;
    Ok(reply.value)
}

/// Host-side protocol service. The supervisor supplies its enrolled identity,
/// a private listener and a store with authoritative lease reads.
pub struct Host<S> {
    hop: Arc<LocalCapabilityHop<S>>,
    node: NodeActor,
    credentials: NodeCredentials,
    admission: Admission,
    data_jobs: Admission,
    retained: Arc<retained::Retained>,
    data: data::DataAdmission,
    data_listening: AtomicBool,
}

impl<S: Store + 'static> Host<S> {
    pub fn new(
        hop: Arc<LocalCapabilityHop<S>>,
        credentials: NodeCredentials,
        limits: AdmissionLimits,
    ) -> Result<Self> {
        Ok(Self {
            node: hop.node.ok_or(Refusal::TargetUnavailable)?,
            hop,
            credentials,
            admission: Admission::new(limits)?,
            data_jobs: Admission::new(limits)?,
            retained: Arc::new(retained::Retained::new(limits, StagingLimits::default())?),
            data: data::DataAdmission::new(data::DataLimits::default())?,
            data_listening: AtomicBool::new(false),
        })
    }

    pub async fn serve(
        self: Arc<Self>,
        listener: TcpListener,
        shutdown: watch::Receiver<()>,
    ) -> std::io::Result<()> {
        self.serve_accepting(|| listener.accept(), shutdown).await
    }

    async fn serve_accepting<F>(
        self: Arc<Self>,
        mut accept: impl FnMut() -> F,
        shutdown: watch::Receiver<()>,
    ) -> std::io::Result<()>
    where
        F: std::future::Future<Output = std::io::Result<(TcpStream, SocketAddr)>>,
    {
        self.serve_lane(&mut accept, shutdown, tls::ALPN).await
    }

    async fn serve_lane<F>(
        self: Arc<Self>,
        mut accept: impl FnMut() -> F,
        mut shutdown: watch::Receiver<()>,
        protocol: &'static [u8],
    ) -> std::io::Result<()>
    where
        F: std::future::Future<Output = std::io::Result<(TcpStream, SocketAddr)>>,
    {
        let limit = if protocol == data::ALPN {
            self.data.stream_limit()
        } else {
            MAX_CONNECTIONS
        };
        let mut retry_at = tokio::time::Instant::now();
        let mut connections = JoinSet::new();
        loop {
            tokio::select! {
                biased;
                _ = shutdown.changed() => {
                    connections.shutdown().await;
                    return Ok(());
                }
                Some(_) = connections.join_next(), if !connections.is_empty() => {}
                (socket, _) = crate::transport::accept_resilient(&mut accept, &mut retry_at) => {
                    if connections.len() < limit {
                        if protocol == data::ALPN && socket.set_nodelay(true).is_err() {
                            continue;
                        }
                        let host = Arc::clone(&self);
                                                connections.spawn(async move {
                            let _ = if protocol == data::ALPN {
                                host.data_connection(socket).await
                            } else {
                                host.connection(socket).await
                            };
                        });
                    }
                }
            }
        }
    }

    async fn connection(&self, socket: impl AsyncRead + AsyncWrite + Unpin) -> Result<()> {
        let (stream, peer) = self.accept_peer(socket, tls::ALPN).await?;
        let (mut reader, mut writer) = tokio::io::split(stream);
        let open: Open = timeout(CAPABILITY_CONNECT_TIMEOUT, read_frame(&mut reader))
            .await
            .map_err(|_| Refusal::Unavailable)??;
        let response = timeout(
            CONTROL_TIMEOUT,
            self.exchange(&peer, open, &mut reader, &mut writer),
        )
        .await;
        let response = match response {
            Ok(Ok(response)) => response,
            Ok(Err(refusal)) => Response::Refused(refusal),
            Err(_) => Response::Refused(Refusal::Unavailable),
        };
        write_frame(&mut writer, &response).await?;
        timeout(CONTROL_WRITE_TIMEOUT, writer.shutdown())
            .await
            .map_err(|_| Refusal::Unavailable)?
            .map_err(|_| Refusal::Unavailable)
    }

    async fn accept_peer<T: AsyncRead + AsyncWrite + Unpin>(
        &self,
        socket: T,
        protocol: &[u8],
    ) -> Result<(
        tokio_rustls::server::TlsStream<T>,
        Vec<rustls::pki_types::CertificateDer<'static>>,
    )> {
        let cluster = tls::Cluster::load(&*self.hop.store).await?;
        cluster.host(self.node)?;
        let mut config = self.credentials.server(&cluster, protocol)?;
        if protocol == data::ALPN {
            config.alpn_protocols.insert(0, data::REUSE_ALPN.to_vec());
        }
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
        let stream = timeout(CAPABILITY_CONNECT_TIMEOUT, acceptor.accept(socket))
            .await
            .map_err(|_| Refusal::Unavailable)?
            .map_err(|_| Refusal::ControlAuthorityRevoked)?;
        let session = stream.get_ref().1;
        let peer = tls::peer(
            session.alpn_protocol(),
            session.peer_certificates(),
            if protocol == data::ALPN && session.alpn_protocol() == Some(data::REUSE_ALPN) {
                data::REUSE_ALPN
            } else {
                protocol
            },
        )?
        .to_vec();
        // Authenticate before accepting a lease proof from this connection.
        tls::Cluster::load(&*self.hop.store).await?.control(&peer)?;
        Ok((stream, peer))
    }

    async fn validate(
        &self,
        peer: &[rustls::pki_types::CertificateDer<'_>],
        open: &Open,
    ) -> Result<()> {
        let cluster = tls::Cluster::load(&*self.hop.store).await?;
        self.validate_in(&cluster, peer, open).await
    }

    async fn validate_in(
        &self,
        cluster: &tls::Cluster,
        peer: &[rustls::pki_types::CertificateDer<'_>],
        open: &Open,
    ) -> Result<()> {
        let control = cluster.control(peer)?;
        if open.target.node.node_id != self.node.node_id {
            return Err(Refusal::WrongExecution);
        }
        if open.target.node.incarnation != self.node.incarnation {
            return Err(Refusal::StaleIncarnation);
        }
        self.hop
            .clock
            .sample(&*self.hop.store)
            .await
            .map_err(|_| Refusal::Unavailable)?;
        match read(
            &*self.hop.store,
            QueryKind::BulkLease {
                control,
                target: open.target,
                verifier: open.verifier,
            },
        )
        .await?
        {
            View::BulkLease(result) => result.map(drop).map_err(Refusal::Lease),
            _ => Err(Refusal::Unavailable),
        }
    }

    async fn monitor(
        &self,
        peer: &[rustls::pki_types::CertificateDer<'_>],
        open: &Open,
    ) -> Refusal {
        let mut changes = self.hop.changes.subscribe();
        let mut poll = interval(CAPABILITY_REVOCATION_POLL);
        poll.set_missed_tick_behavior(MissedTickBehavior::Skip);
        poll.tick().await;
        loop {
            tokio::select! {
                _ = poll.tick() => {}
                _ = changes.changed() => {}
            }
            if let Err(refusal) = self.validate(peer, open).await {
                return refusal;
            }
        }
    }

    async fn exchange(
        &self,
        peer: &[rustls::pki_types::CertificateDer<'_>],
        open: Open,
        reader: &mut (impl AsyncRead + Unpin),
        writer: &mut (impl AsyncWrite + Unpin),
    ) -> Result<Response> {
        let dispatch = async {
            self.validate(peer, &open).await?;
            let _slot = if matches!(open.action, Action::CancelFiles { .. }) {
                None
            } else {
                Some(self.admission.take(open.target.scope)?)
            };
            let generation = self
                .hop
                .connector
                .managed_agent_generation(open.target)
                .ok_or(Refusal::TargetUnavailable)?;
            let response = self.dispatch(&open, generation).await?;
            self.validate(peer, &open).await?;
            if self.hop.connector.managed_agent_generation(open.target) != Some(generation) {
                return Err(Refusal::WrongExecution);
            }
            Ok(response)
        };
        let monitor = self.monitor(peer, &open);
        tokio::pin!(dispatch, monitor);
        loop {
            tokio::select! {
                biased;
                control = read_frame(reader) => match control? {
                    Control::Cancel => return Err(Refusal::Cancelled),
                    Control::Ping(id) => write_frame(writer, &Response::Pong(id)).await?,
                },
                reason = &mut monitor => return Err(reason),
                result = &mut dispatch => return result,
            }
        }
    }

    async fn dispatch(&self, open: &Open, generation: NonZeroU64) -> Result<Response> {
        let caller = CapabilityCaller {
            target: open.target,
            verifier: open.verifier,
        };
        let channel = match open.action {
            Action::Discover => None,
            Action::Prepare { channel, operation } => {
                if !matches!(
                    operation,
                    contract::Operation::FilesUpload | contract::Operation::FilesDownload
                ) {
                    return Err(Refusal::UnsupportedOperation);
                }
                Some(channel)
            }
            Action::CancelFiles { channel, .. } => Some(channel),
        };
        // Pin the generation negotiated by the existing ordered guest session.
        let mut session = self.hop.session(caller, channel).map_err(|error| {
            if error == ErrorCode::CapabilityBusy {
                Refusal::NodeLimit
            } else {
                Refusal::WrongExecution
            }
        })?;
        let active = session
            .ready()
            .await
            .map_err(|_| Refusal::TargetUnavailable)?;
        if active.guest_generation != Some(generation) {
            return Err(Refusal::WrongExecution);
        }
        match open.action {
            Action::Discover => {
                if !managed_route(&active, Some(generation)) {
                    return Err(Refusal::TargetUnavailable);
                }
                let mut advertisement = active.advertisement.clone();
                advertisement.operations.retain(|operation| {
                    self.data_listening.load(Ordering::Acquire) && active.guest_transfer(*operation)
                });
                if let Some(guest) = &active.guest_limits {
                    let ceiling = self.retained.ceiling();
                    advertisement.limits.transfer_bytes = guest.transfer_bytes.min(ceiling);
                    if guest.transfer_bytes > ceiling {
                        // Snapshot creation can allocate the full advertised guest bound.
                        advertisement
                            .operations
                            .retain(|op| *op != contract::Operation::FilesDownload);
                    }
                }
                Ok(Response::Route(Box::new(TargetAdvertisement {
                    channel: session.channel,
                    advertisement,
                    file_transfer_route: Some(FileTransferRoute::ManagedAgent),
                })))
            }
            Action::Prepare { operation, .. } if active.guest_transfer(operation) => {
                Ok(Response::Prepared)
            }
            Action::CancelFiles {
                channel,
                download,
                transfer,
                mutation,
            } => {
                use contract::{Download, Operation, Request, TransferId, Upload};
                let id = TransferId { transfer };
                let request = if download {
                    Request::new(
                        Operation::FilesDownload,
                        Some(mutation),
                        Download::Close(id),
                    )
                } else {
                    Request::new(Operation::FilesUpload, Some(mutation), Upload::Abort(id))
                }
                .map_err(|_| Refusal::Protocol)?;
                if !active.guest_transfer(request.operation) {
                    return Err(Refusal::UnsupportedOperation);
                }
                let call = CapabilityCall { channel, request };
                let outcome = match self.retained.admit(
                    caller.target.scope,
                    &call,
                    active
                        .guest_limits
                        .as_ref()
                        .ok_or(Refusal::TargetUnavailable)?,
                    generation,
                ) {
                    Ok(retained::AdmissionResult::Forward(transfer)) => {
                        transfer
                            .invoke(self.hop.clone(), caller, call, generation)
                            .await
                    }
                    Ok(retained::AdmissionResult::Reply(reply)) => Ok(reply),
                    Err(error) => Err(error),
                };
                Ok(Response::Transfer(outcome))
            }
            Action::Prepare { .. } => Err(Refusal::UnsupportedOperation),
        }
    }
}

type ResolveEndpoint = Arc<dyn Fn(NodeActor) -> Option<SocketAddr> + Send + Sync>;

/// A control daemon's capability client. The mesh supervisor resolves each
/// enrolled host incarnation to its private capability endpoint.
pub struct Client<S> {
    store: Arc<S>,
    credentials: NodeCredentials,
    endpoint: ResolveEndpoint,
    data_endpoint: Option<ResolveEndpoint>,
    data_lanes: Mutex<relay::CachedLanes>,
    data: data::DataAdmission,
}

impl<S: Store + 'static> Client<S> {
    pub fn new(
        store: Arc<S>,
        credentials: NodeCredentials,
        endpoint: impl Fn(NodeActor) -> Option<SocketAddr> + Send + Sync + 'static,
    ) -> Self {
        Self {
            store,
            credentials,
            endpoint: Arc::new(endpoint),
            data_endpoint: None,
            data: data::DataAdmission::default(),
            data_lanes: Mutex::default(),
        }
    }

    pub async fn discover(&self, caller: CapabilityCaller) -> Result<TargetAdvertisement> {
        match self.call(caller, Action::Discover).await? {
            Response::Route(mut route) => {
                if !self.has_data_endpoint(caller.target.node) {
                    route.advertisement.operations.clear();
                }
                Ok(*route)
            }
            _ => Err(Refusal::Protocol),
        }
    }

    pub async fn prepare(
        &self,
        caller: CapabilityCaller,
        channel: Uuid,
        operation: contract::Operation,
    ) -> Result<()> {
        match self
            .call(caller, Action::Prepare { channel, operation })
            .await?
        {
            Response::Prepared => Ok(()),
            _ => Err(Refusal::Protocol),
        }
    }

    async fn connect(
        &self,
        target: NodeActor,
    ) -> Result<tokio_rustls::client::TlsStream<TcpStream>> {
        let address = (self.endpoint)(target).ok_or(Refusal::TargetUnavailable)?;
        self.connect_to(target, address, tls::ALPN).await
    }

    async fn connect_to(
        &self,
        target: NodeActor,
        address: SocketAddr,
        protocol: &[u8],
    ) -> Result<tokio_rustls::client::TlsStream<TcpStream>> {
        let cluster = tls::Cluster::load(&*self.store).await?;
        cluster.host(target)?;
        let mut config = self.credentials.client_for(cluster, target, protocol)?;
        if protocol == data::REUSE_ALPN {
            config.alpn_protocols.push(data::ALPN.to_vec());
        }
        let connector = tokio_rustls::TlsConnector::from(Arc::new(config));
        timeout(CAPABILITY_CONNECT_TIMEOUT, async {
            let socket = TcpStream::connect(address)
                .await
                .map_err(|_| Refusal::Unavailable)?;
            if matches!(protocol, data::ALPN | data::REUSE_ALPN) {
                socket.set_nodelay(true).map_err(|_| Refusal::Unavailable)?;
            }
            let name = rustls::pki_types::ServerName::IpAddress(address.ip().into());
            let stream = connector
                .connect(name, socket)
                .await
                .map_err(|_| Refusal::Unavailable)?;
            let expected = if protocol == data::REUSE_ALPN
                && stream.get_ref().1.alpn_protocol() == Some(data::ALPN)
            {
                data::ALPN
            } else {
                protocol
            };
            self.verify_connected_host(target, &stream, expected)
                .await?;
            Ok(stream)
        })
        .await
        .map_err(|_| Refusal::Unavailable)?
    }

    async fn verify_connected_host(
        &self,
        target: NodeActor,
        stream: &tokio_rustls::client::TlsStream<TcpStream>,
        protocol: &[u8],
    ) -> Result<()> {
        let session = stream.get_ref().1;
        let (leaf, intermediates) = tls::peer(
            session.alpn_protocol(),
            session.peer_certificates(),
            protocol,
        )?
        .split_first()
        .ok_or(Refusal::TargetUnavailable)?;
        let cluster = tls::Cluster::load(&*self.store).await?;
        cluster.host(target)?;
        cluster
            .verify_host(
                target,
                leaf,
                intermediates,
                rustls::pki_types::UnixTime::now(),
            )
            .map_err(|_| Refusal::TargetUnavailable)
    }

    async fn call(&self, caller: CapabilityCaller, action: Action) -> Result<Response> {
        let mut stream = self.connect(caller.target.node).await?;
        write_frame(
            &mut stream,
            &Open {
                target: caller.target,
                verifier: caller.verifier,
                action,
            },
        )
        .await?;
        match timeout(
            CONTROL_TIMEOUT + CONTROL_WRITE_TIMEOUT,
            read_frame(&mut stream),
        )
        .await
        .map_err(|_| Refusal::Unavailable)??
        {
            Response::Refused(refusal) => Err(refusal),
            result => Ok(result),
        }
    }
}

pub(crate) struct RoutingHop<S> {
    pub local: Arc<LocalCapabilityHop<S>>,
    pub remote: Option<Client<S>>,
}

impl<S: Store + 'static> RoutingHop<S> {
    fn remote_for(&self, target: LeaseTarget) -> Option<&Client<S>> {
        self.remote.as_ref().filter(|_| {
            self.local
                .node
                .is_some_and(|node| node.node_id != target.node.node_id)
        })
    }
}

impl<S: Store + 'static> CapabilityHop for RoutingHop<S> {
    fn advertisement(&self, caller: CapabilityCaller) -> CapabilityFuture<'_, TargetAdvertisement> {
        Box::pin(async move {
            if self
                .local
                .node
                .is_some_and(|node| node.node_id != caller.target.node.node_id)
            {
                if let Some(remote) = &self.remote {
                    match remote.discover(caller).await {
                        Err(Refusal::TargetUnavailable) => {
                            // Preserve the compatibility response when the managed route is absent.
                        }
                        result => return result.map_err(Into::into),
                    }
                }
            }
            self.local.advertisement(caller).await
        })
    }

    fn invoke(
        &self,
        caller: CapabilityCaller,
        call: CapabilityCall,
    ) -> CapabilityFuture<'_, contract::Reply> {
        if let Some(remote) = self
            .remote_for(caller.target)
            .filter(|remote| remote.has_data_endpoint(caller.target.node))
        {
            return Box::pin(remote.invoke_transfer(caller, call));
        }
        self.local.invoke(caller, call)
    }

    fn open_network(
        &self,
        caller: CapabilityCaller,
        channel: Uuid,
        operation: NetworkOperation,
    ) -> CapabilityFuture<'_, NetworkHandle> {
        self.local.open_network(caller, channel, operation)
    }

    fn open_display(
        &self,
        caller: CapabilityCaller,
        channel: Uuid,
        args: contract::DisplayFrames,
    ) -> CapabilityFuture<'_, DisplayStream> {
        self.local.open_display(caller, channel, args)
    }

    fn channel_end(&self, caller: CapabilityCaller, channel: Uuid) -> CapabilityFuture<'_, ()> {
        if self
            .remote_for(caller.target)
            .is_some_and(|remote| remote.has_data_endpoint(caller.target.node))
        {
            // The API polls the lease independently. A subsequent call discovers
            // loss of the host's channel through its generation binding.
            return Box::pin(std::future::pending());
        }
        self.local.channel_end(caller, channel)
    }

    fn invoke_lifecycle(
        &self,
        caller: CapabilityCaller,
        channel: Uuid,
        id: Option<Uuid>,
        operation: LifecycleOperation,
    ) -> CapabilityFuture<'_, ()> {
        self.local.invoke_lifecycle(caller, channel, id, operation)
    }
}

fn managed_route(active: &super::ActiveProviders, generation: Option<NonZeroU64>) -> bool {
    generation.is_some()
        && generation == active.guest_generation
        && [
            contract::Operation::FilesUpload,
            contract::Operation::FilesDownload,
        ]
        .into_iter()
        .any(|operation| active.guest_transfer(operation))
}

pub(super) async fn local_route(
    hop: &LocalCapabilityHop<impl Store>,
    target: LeaseTarget,
    active: &super::ActiveProviders,
) -> Option<FileTransferRoute> {
    if managed_route(active, hop.connector.managed_agent_generation(target))
        && tls::Cluster::load(&*hop.store)
            .await
            .is_ok_and(|cluster| cluster.host(target.node).is_ok())
    {
        Some(FileTransferRoute::ManagedAgent)
    } else {
        active.ssh_transfer_route()
    }
}

#[cfg(test)]
mod tests;
