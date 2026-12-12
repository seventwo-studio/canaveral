use super::*;
use canaveral_agent_protocol::{MANAGED_FILE_WORK_TIMEOUT, MAX_FRAME_BYTES};
use canaveral_domain::Verifier;
use std::collections::BTreeSet;
use tokio::time::Instant;

type Peer = rustls::pki_types::CertificateDer<'static>;

type ClientLane = data::DataLane<tokio_rustls::client::TlsStream<TcpStream>>;
type TransferKey = (LeaseScope, Uuid, bool, u64);
type TransferReply = super::super::CapabilityResult<contract::Reply>;

const DATA_IDLE: Duration = Duration::from_secs(30);
const CLIENT_DATA_IDLE: Duration = Duration::from_secs(25);
const SLOW_REPLY: Duration = MANAGED_FILE_WORK_TIMEOUT.saturating_add(CONTROL_TIMEOUT);

struct CachedLane {
    caller: CapabilityCaller,
    lane: ClientLane,
    used: Instant,
}

#[derive(Default)]
pub(super) struct CachedLanes {
    idle: BTreeMap<TransferKey, CachedLane>,
    in_use: BTreeSet<TransferKey>,
}

struct CheckedOut<'a> {
    lanes: &'a Mutex<CachedLanes>,
    key: TransferKey,
}

impl Drop for CheckedOut<'_> {
    fn drop(&mut self) {
        if let Ok(mut lanes) = self.lanes.lock() {
            lanes.in_use.remove(&self.key);
        }
    }
}

struct DataBinding {
    open: Open,
    generation: NonZeroU64,
    reusable: bool,
    transfer: Option<u64>,
}

fn transfer_id(request: &contract::Request) -> Option<(bool, u64)> {
    use contract::{Download, Operation, Upload};
    match request.operation {
        Operation::FilesUpload => Some((
            false,
            match request.args().ok()? {
                Upload::Begin(_) => request.mutation?,
                Upload::Chunk(args) => args.transfer,
                Upload::Finish(args) | Upload::Abort(args) | Upload::Status(args) => args.transfer,
                Upload::Unknown => return None,
            },
        )),
        Operation::FilesDownload => Some((
            true,
            match request.args().ok()? {
                Download::Open(_) => request.mutation?,
                Download::Read(args) => args.transfer,
                Download::Close(args) => args.transfer,
                Download::Unknown => return None,
            },
        )),
        _ => None,
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct DataOpen {
    target: LeaseTarget,
    verifier: Verifier,
    channel: Uuid,
    operation: contract::Operation,
    bytes: usize,
    chunk_bytes: u32,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum DataResponse {
    Ready { chunk_bytes: u32 },
    Reply { bytes: usize },
    Refused { reason: Refusal },
}

impl<S: Store + 'static> Host<S> {
    /// Set the limits of the separate data listener before starting it.
    pub fn with_data_limits(mut self, limits: data::DataLimits) -> Result<Self> {
        self.data = data::DataAdmission::new(limits)?;
        Ok(self)
    }

    pub fn with_staging_limits(mut self, limits: StagingLimits) -> Result<Self> {
        self.retained = Arc::new(retained::Retained::new(self.data_jobs.limits, limits)?);
        Ok(self)
    }

    /// The caller binds a second, mesh-private listener for data traffic.
    pub async fn serve_data(
        self: Arc<Self>,
        listener: TcpListener,
        shutdown: watch::Receiver<()>,
    ) -> std::io::Result<()> {
        struct Listening<'a>(&'a AtomicBool);
        impl Drop for Listening<'_> {
            fn drop(&mut self) {
                self.0.store(false, Ordering::Release);
            }
        }
        if self.data_listening.swap(true, Ordering::AcqRel) {
            return Err(std::io::ErrorKind::AlreadyExists.into());
        }
        let _listening = Listening(&self.data_listening);
        self.clone()
            .serve_lane(|| listener.accept(), shutdown, data::ALPN)
            .await
    }

    pub(super) async fn data_connection(
        self: &Arc<Self>,
        socket: impl AsyncRead + AsyncWrite + Unpin,
    ) -> Result<()> {
        let (stream, peer) = self.accept_peer(socket, data::ALPN).await?;
        let reusable = stream.get_ref().1.alpn_protocol() == Some(data::REUSE_ALPN);
        let mut lane = self.data.open(stream)?;
        let first: DataOpen = timeout(CAPABILITY_CONNECT_TIMEOUT, read_frame(lane.transport()?))
            .await
            .map_err(|_| Refusal::Unavailable)??;
        let channel = first.channel;
        let open = Open {
            target: first.target,
            verifier: first.verifier,
            action: Action::Prepare {
                channel: first.channel,
                operation: first.operation,
            },
        };
        let generation = async {
            self.validate(&peer, &open).await?;
            self.hop
                .connector
                .managed_agent_generation(open.target)
                .ok_or(Refusal::TargetUnavailable)
        }
        .await;
        let result = match generation {
            Ok(generation) => {
                let mut binding = DataBinding {
                    open,
                    generation,
                    reusable,
                    transfer: None,
                };
                tokio::select! {
                    biased;
                    refusal = self.monitor_data(&peer, &open, generation) => {
                        if reusable {
                            // Drop immediately. A partial exchange must not delay revocation.
                            if refusal.revokes_session() {
                                if let Ok(session) = self.hop.session(
                                    CapabilityCaller { target: open.target, verifier: open.verifier },
                                    Some(channel),
                                ) {
                                    session.revoke.notify_one();
                                }
                            }
                            return Err(refusal);
                        }
                        Err(refusal)
                    }
                    result = self.relay_stream(&peer, &mut binding, first, &mut lane) => result,
                }
            }
            Err(refusal) => Err(refusal),
        };
        if let Err(reason) = result {
            if lane.transport().is_ok() {
                lane.write_control(&DataResponse::Refused { reason })
                    .await?;
            }
        }
        result
    }

    pub(super) async fn validate_data_authority(&self, peer: &[Peer], open: &Open) -> Result<()> {
        timeout(CAPABILITY_CONNECT_TIMEOUT, async {
            let cluster = tls::Cluster::load(&*self.hop.store).await?;
            self.credentials.verify_current_host(&cluster, self.node)?;
            self.validate_in(&cluster, peer, open).await
        })
        .await
        .unwrap_or(Err(Refusal::Unavailable))
    }

    async fn monitor_data(&self, peer: &[Peer], open: &Open, generation: NonZeroU64) -> Refusal {
        let mut changes = self.hop.changes.subscribe();
        let mut poll = interval(CAPABILITY_REVOCATION_POLL);
        poll.set_missed_tick_behavior(MissedTickBehavior::Skip);
        poll.tick().await;
        loop {
            tokio::select! {
                _ = poll.tick() => {}
                _ = changes.changed() => {}
            }
            let result = self.validate_data_authority(peer, open).await;
            if let Err(refusal) =
                result.and_then(|()| self.check_generation(open.target, generation))
            {
                return refusal;
            }
        }
    }

    async fn relay_stream(
        self: &Arc<Self>,
        peer: &[Peer],
        binding: &mut DataBinding,
        mut header: DataOpen,
        lane: &mut data::DataLane<impl AsyncRead + AsyncWrite + Unpin>,
    ) -> Result<()> {
        loop {
            let last = self.relay(peer, binding, &header, lane).await?;
            if !binding.reusable || last {
                return Ok(());
            }
            header = timeout(DATA_IDLE, read_frame(lane.transport()?))
                .await
                .map_err(|_| Refusal::Unavailable)??;
        }
    }

    async fn relay(
        self: &Arc<Self>,
        peer: &[Peer],
        binding: &mut DataBinding,
        header: &DataOpen,
        lane: &mut data::DataLane<impl AsyncRead + AsyncWrite + Unpin>,
    ) -> Result<bool> {
        let open = &binding.open;
        let Action::Prepare { channel, operation } = open.action else {
            return Err(Refusal::Protocol);
        };
        if header.target != open.target
            || !header.verifier.matches(open.verifier)
            || header.channel != channel
            || header.operation != operation
        {
            return Err(Refusal::Protocol);
        }
        check_length(header.bytes)?;
        let chunk = header.chunk_bytes.min(lane.chunk_bytes());
        if chunk == 0 {
            return Err(Refusal::Protocol);
        }
        if !matches!(
            operation,
            contract::Operation::FilesUpload | contract::Operation::FilesDownload
        ) {
            return Err(Refusal::UnsupportedOperation);
        }
        let expires = Instant::now() + CONTROL_TIMEOUT;
        let _slot = self.data_jobs.take(open.target.scope)?;
        self.check_generation(open.target, binding.generation)?;
        lane.write_control(&DataResponse::Ready { chunk_bytes: chunk })
            .await?;
        let call: CapabilityCall = receive_message(lane, header.bytes, chunk, expires).await?;
        if call.channel != channel || call.request.operation != operation {
            return Err(Refusal::Protocol);
        }
        let (_, transfer) = transfer_id(&call.request).ok_or(Refusal::Protocol)?;
        if binding
            .transfer
            .is_some_and(|expected| transfer != expected)
        {
            return Err(Refusal::Protocol);
        }
        binding.transfer = Some(transfer);
        self.validate(peer, open).await?;
        self.check_generation(open.target, binding.generation)?;
        let caller = CapabilityCaller {
            target: open.target,
            verifier: open.verifier,
        };
        let long_work = call.request.managed_file_work();
        let finish = matches!(operation, contract::Operation::FilesUpload) && long_work;
        let reply_expires = if binding.reusable && long_work {
            Instant::now() + SLOW_REPLY
        } else {
            expires
        };
        tokio::time::timeout_at(reply_expires, async {
            let receipt =
                self.retained
                    .publication_receipt(open.target.scope, &call, binding.generation);
            let reply = match receipt {
                Err(error) => Err(error),
                Ok(Some(reply)) => Ok(reply),
                Ok(None) => self.forward(peer, caller, call, binding.generation).await?,
            };
            self.validate(peer, open).await?;
            self.check_generation(open.target, binding.generation)?;
            let reply = encode(&reply)?;
            lane.write_control(&DataResponse::Reply { bytes: reply.len() })
                .await?;
            send_message(lane, &reply, chunk, reply_expires).await
        })
        .await
        .map_err(|_| Refusal::Unavailable)??;
        Ok(finish)
    }

    async fn forward(
        self: &Arc<Self>,
        peer: &[Peer],
        caller: CapabilityCaller,
        call: CapabilityCall,
        generation: NonZeroU64,
    ) -> Result<super::super::CapabilityResult<contract::Reply>> {
        let mut session = self
            .hop
            .session(caller, Some(call.channel))
            .map_err(|_| Refusal::WrongExecution)?;
        let active = session
            .ready()
            .await
            .map_err(|_| Refusal::TargetUnavailable)?;
        if active.guest_generation != Some(generation) {
            return Err(Refusal::WrongExecution);
        }
        if !active.guest_transfer(call.request.operation) {
            return Err(Refusal::UnsupportedOperation);
        }
        let limits = active
            .guest_limits
            .as_ref()
            .ok_or(Refusal::TargetUnavailable)?;
        Ok(
            match self
                .retained
                .admit(caller.target.scope, &call, limits, generation)
            {
                Ok(retained::AdmissionResult::Reply(reply)) => Ok(reply),
                Err(error) => Err(error),
                Ok(retained::AdmissionResult::Forward(mut transfer)) => {
                    transfer.watch(self.clone(), peer.to_vec(), caller, generation);
                    transfer
                        .invoke(self.hop.clone(), caller, call, generation)
                        .await
                }
            },
        )
    }

    fn check_generation(&self, target: LeaseTarget, expected: NonZeroU64) -> Result<()> {
        if self.hop.connector.managed_agent_generation(target) != Some(expected) {
            return Err(Refusal::WrongExecution);
        }
        Ok(())
    }
}

impl<S: Store + 'static> Client<S> {
    pub fn with_data_endpoint(
        mut self,
        limits: data::DataLimits,
        endpoint: impl Fn(NodeActor) -> Option<SocketAddr> + Send + Sync + 'static,
    ) -> Result<Self> {
        self.data = data::DataAdmission::new(limits)?;
        self.data_lanes = Mutex::default();
        self.data_endpoint = Some(Arc::new(endpoint));
        Ok(self)
    }

    pub(crate) fn has_data_endpoint(&self, target: NodeActor) -> bool {
        self.data_endpoint
            .as_ref()
            .and_then(|endpoint| endpoint(target))
            .is_some()
    }

    pub(crate) fn has_data_route(&self) -> bool {
        self.data_endpoint.is_some()
    }

    #[cfg(test)]
    pub(super) fn cached_address(
        &self,
        caller: CapabilityCaller,
        call: &CapabilityCall,
    ) -> Option<SocketAddr> {
        let (download, id) = transfer_id(&call.request)?;
        self.data_lanes
            .lock()
            .ok()?
            .idle
            .get_mut(&(caller.target.scope, call.channel, download, id))?
            .lane
            .transport()
            .ok()?
            .get_ref()
            .0
            .local_addr()
            .ok()
    }

    #[cfg(test)]
    pub(super) fn take_cached_lane(
        &self,
        caller: CapabilityCaller,
        call: &CapabilityCall,
    ) -> Option<ClientLane> {
        let (download, id) = transfer_id(&call.request)?;
        self.data_lanes
            .lock()
            .ok()?
            .idle
            .remove(&(caller.target.scope, call.channel, download, id))
            .map(|cached| cached.lane)
    }

    fn checkout(
        &self,
        key: TransferKey,
        caller: CapabilityCaller,
    ) -> super::super::CapabilityResult<(CheckedOut<'_>, Option<ClientLane>)> {
        let mut lanes = self.data_lanes.lock().map_err(|_| ErrorCode::Internal)?;
        if !lanes.in_use.insert(key) {
            return Err(ErrorCode::CapabilityBusy);
        }
        lanes
            .idle
            .retain(|_, cached| cached.used.elapsed() < CLIENT_DATA_IDLE);
        let cached = lanes.idle.remove(&key).filter(|cached| {
            cached.caller.target == caller.target && cached.caller.verifier.matches(caller.verifier)
        });
        Ok((
            CheckedOut {
                lanes: &self.data_lanes,
                key,
            },
            cached.map(|entry| entry.lane),
        ))
    }

    async fn evict_idle_lane(&self, target: Option<NodeActor>) -> bool {
        let evicted = {
            let Ok(mut lanes) = self.data_lanes.lock() else {
                return false;
            };
            let oldest = lanes
                .idle
                .iter()
                .filter(|(_, cached)| target.is_none_or(|node| node == cached.caller.target.node))
                .min_by_key(|(_, cached)| cached.used)
                .map(|(key, _)| *key);
            oldest.and_then(|key| lanes.idle.remove(&key))
        };
        let Some(mut cached) = evicted else {
            return false;
        };
        if let Ok(stream) = cached.lane.transport() {
            // Wait for the peer to release its slot before trying to reconnect.
            let _ = timeout(CAPABILITY_CONNECT_TIMEOUT, async {
                stream.shutdown().await?;
                let mut buffer = [0; FRAME_BYTES];
                while stream.read(&mut buffer).await? != 0 {}
                Ok::<_, std::io::Error>(())
            })
            .await;
        }
        true
    }

    async fn data_lane(
        &self,
        caller: CapabilityCaller,
        address: SocketAddr,
    ) -> super::super::CapabilityResult<(ClientLane, bool)> {
        let target = caller.target.node;
        if !self.data.available() {
            if !self.evict_idle_lane(Some(target)).await {
                self.evict_idle_lane(None).await;
            }
            if !self.data.available() {
                return Err(Refusal::NodeLimit.into());
            }
        }
        let stream = match self.connect_to(target, address, data::REUSE_ALPN).await {
            Err(Refusal::Unavailable) if self.evict_idle_lane(Some(target)).await => {
                self.connect_to(target, address, data::REUSE_ALPN).await?
            }
            result => result?,
        };
        let reusable = stream.get_ref().1.alpn_protocol() == Some(data::REUSE_ALPN);
        Ok((self.data.open(stream)?, reusable))
    }

    /// Forward one existing file operation. Socket loss after sending an
    /// operation means the result is unknown to this caller.
    pub async fn invoke_transfer(
        &self,
        caller: CapabilityCaller,
        call: CapabilityCall,
    ) -> super::super::CapabilityResult<contract::Reply> {
        if !matches!(
            call.request.operation,
            contract::Operation::FilesUpload | contract::Operation::FilesDownload
        ) {
            return Err(ErrorCode::CapabilityUnsupported);
        }
        call.request
            .validate_arguments()
            .map_err(super::super::contract_error)?;
        let (download, transfer) = transfer_id(&call.request).ok_or(ErrorCode::InvalidRequest)?;
        let key = (caller.target.scope, call.channel, download, transfer);
        if let Some(action) = cancel_action(&call) {
            if let Ok(mut lanes) = self.data_lanes.lock() {
                lanes.idle.remove(&key);
            }
            return match self.call(caller, action).await? {
                Response::Transfer(outcome) => outcome,
                _ => Err(Refusal::Protocol.into()),
            };
        }
        let long_work = call.request.managed_file_work();
        let publication = !download && long_work;
        let address = self
            .data_endpoint
            .as_ref()
            .and_then(|endpoint| endpoint(caller.target.node))
            .ok_or(ErrorCode::CapabilityRemote)?;
        let request = encode(&call)?;
        let (_in_use, cached) = self.checkout(key, caller)?;
        let had_cached = cached.is_some();
        let (mut lane, mut reusable) = match cached {
            Some(mut lane) => {
                self.verify_connected_host(caller.target.node, lane.transport()?, data::REUSE_ALPN)
                    .await?;
                (lane, true)
            }
            None => self.data_lane(caller, address).await?,
        };
        let mut exchange = begin_exchange(&mut lane, caller, &call, request.len()).await;
        if had_cached && matches!(exchange, Err(ErrorCode::CapabilityUnavailable)) {
            // No operation bytes were sent. The idle peer may have already closed.
            drop(lane);
            (lane, reusable) = self.data_lane(caller, address).await?;
            exchange = begin_exchange(&mut lane, caller, &call, request.len()).await;
        }
        let (chunk, expiry) = exchange?;
        let outcome = async {
            send_message(&mut lane, &request, chunk, expiry).await?;
            drop(request);
            let reply_expires = if reusable && long_work {
                Instant::now() + SLOW_REPLY
            } else {
                expiry
            };
            tokio::time::timeout_at(reply_expires, async {
                match read_frame(lane.transport()?).await? {
                    DataResponse::Reply { bytes } => {
                        receive_message::<TransferReply>(&mut lane, bytes, chunk, reply_expires)
                            .await
                            .map_err(Into::into)
                    }
                    DataResponse::Refused { reason } => Err(transfer_refusal(reason)),
                    _ => Err(Refusal::Protocol.into()),
                }
            })
            .await
            .unwrap_or(Err(ErrorCode::CapabilityUnavailable))
        }
        .await;
        if reusable && !publication && outcome.is_ok() {
            if let Ok(mut lanes) = self.data_lanes.lock() {
                lanes.idle.insert(
                    key,
                    CachedLane {
                        caller,
                        lane,
                        used: Instant::now(),
                    },
                );
            }
        }
        match outcome {
            Ok(Ok(contract::Reply::Unknown | contract::Reply::Error(contract::Error::Unknown)))
                if publication =>
            {
                Err(ErrorCode::CapabilityPublishUncertain)
            }
            Err(_) if publication => Err(ErrorCode::CapabilityPublishUncertain),
            Err(ErrorCode::CapabilityUnavailable) => Err(ErrorCode::CapabilityChannelLost),
            Ok(result) => result,
            Err(error) => Err(error),
        }
    }
}

async fn begin_exchange(
    lane: &mut ClientLane,
    caller: CapabilityCaller,
    call: &CapabilityCall,
    length: usize,
) -> super::super::CapabilityResult<(u32, Instant)> {
    let header = DataOpen {
        target: caller.target,
        verifier: caller.verifier,
        channel: call.channel,
        operation: call.request.operation,
        bytes: length,
        chunk_bytes: lane.chunk_bytes(),
    };
    let expiry = Instant::now() + CONTROL_TIMEOUT;
    lane.write_control(&header).await?;
    match tokio::time::timeout_at(expiry, read_frame(lane.transport()?))
        .await
        .map_err(|_| Refusal::Unavailable)??
    {
        DataResponse::Ready { chunk_bytes } if (1..=lane.chunk_bytes()).contains(&chunk_bytes) => {
            Ok((chunk_bytes, expiry))
        }
        DataResponse::Refused { reason } => Err(transfer_refusal(reason)),
        _ => Err(Refusal::Protocol.into()),
    }
}

fn transfer_refusal(refusal: Refusal) -> ErrorCode {
    match refusal {
        Refusal::WrongExecution | Refusal::StaleIncarnation => ErrorCode::CapabilityChannelLost,
        error => error.into(),
    }
}

fn cancel_action(call: &CapabilityCall) -> Option<Action> {
    use contract::{Download, Operation, Upload};
    let (download, id) = match call.request.operation {
        Operation::FilesUpload => match call.request.args().ok()? {
            Upload::Abort(id) => (false, id),
            _ => return None,
        },
        Operation::FilesDownload => match call.request.args().ok()? {
            Download::Close(id) => (true, id),
            _ => return None,
        },
        _ => return None,
    };
    Some(Action::CancelFiles {
        channel: call.channel,
        download,
        transfer: id.transfer,
        mutation: call.request.mutation?,
    })
}

fn check_length(bytes: usize) -> Result<()> {
    if !(1..=MAX_FRAME_BYTES).contains(&bytes) {
        return Err(Refusal::Protocol);
    }
    Ok(())
}

fn encode(message: &impl Serialize) -> Result<Vec<u8>> {
    struct Bounded(Vec<u8>);

    impl std::io::Write for Bounded {
        fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
            if data.len() > MAX_FRAME_BYTES - self.0.len() {
                return Err(std::io::ErrorKind::InvalidData.into());
            }
            self.0.extend_from_slice(data);
            Ok(data.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    let mut encoded = Bounded(Vec::new());
    serde_json::to_writer(&mut encoded, message).map_err(|_| Refusal::Protocol)?;
    Ok(encoded.0)
}

async fn send_message(
    lane: &mut data::DataLane<impl AsyncRead + AsyncWrite + Unpin>,
    bytes: &[u8],
    chunk: u32,
    expiry: Instant,
) -> Result<()> {
    let mut offset = 0;
    for part in bytes.chunks(chunk as usize) {
        lane.send(offset, part, expiry).await?;
        offset += part.len() as u64;
    }
    Ok(())
}

async fn receive_message<T: DeserializeOwned>(
    lane: &mut data::DataLane<impl AsyncRead + AsyncWrite + Unpin>,
    length: usize,
    chunk: u32,
    expiry: Instant,
) -> Result<T> {
    check_length(length)?;
    let mut bytes = Vec::with_capacity(length);
    while bytes.len() < length {
        let credit = (length - bytes.len()).min(chunk as usize) as u32;
        let part = lane.receive(bytes.len() as u64, credit, expiry).await?;
        if part.len() != credit as usize {
            return Err(Refusal::Protocol);
        }
        bytes.extend_from_slice(&part);
    }
    serde_json::from_slice(&bytes).map_err(|_| Refusal::Protocol)
}
