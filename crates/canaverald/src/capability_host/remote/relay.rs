use super::*;
use canaveral_agent_protocol::MAX_FRAME_BYTES;
use canaveral_domain::Verifier;
use tokio::time::Instant;

type Peer = rustls::pki_types::CertificateDer<'static>;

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
        let mut lane = self.data.open(stream)?;
        let header: DataOpen = timeout(CAPABILITY_CONNECT_TIMEOUT, read_frame(lane.transport()?))
            .await
            .map_err(|_| Refusal::Unavailable)??;
        let open = Open {
            target: header.target,
            verifier: header.verifier,
            action: Action::Prepare {
                channel: header.channel,
                operation: header.operation,
            },
        };
        let chunk = header.chunk_bytes.min(lane.chunk_bytes());
        let expiry = Instant::now() + CONTROL_TIMEOUT;
        let result = tokio::time::timeout_at(expiry, async {
            tokio::select! {
                biased;
                refusal = self.monitor(&peer, &open) => Err(refusal),
                result = self.relay(&peer, &open, header.bytes, chunk, &mut lane, expiry) => result,
            }
        })
        .await
        .unwrap_or(Err(Refusal::Unavailable));
        if let Err(reason) = result {
            // A partial frame has already retired the socket. Only send a
            // refusal if the lane is still positioned on a frame boundary.
            if lane.transport().is_ok() {
                lane.write_control(&DataResponse::Refused { reason })
                    .await?;
            }
            return Err(reason);
        }
        Ok(())
    }

    async fn relay(
        self: &Arc<Self>,
        peer: &[Peer],
        open: &Open,
        bytes: usize,
        chunk: u32,
        lane: &mut data::DataLane<impl AsyncRead + AsyncWrite + Unpin>,
        expiry: Instant,
    ) -> Result<()> {
        check_length(bytes)?;
        if chunk == 0 {
            return Err(Refusal::Protocol);
        }
        let Action::Prepare { channel, operation } = open.action else {
            return Err(Refusal::Protocol);
        };
        self.validate(peer, open).await?;
        let _slot = self.data_jobs.take(open.target.scope)?;
        if !matches!(
            operation,
            contract::Operation::FilesUpload | contract::Operation::FilesDownload
        ) {
            return Err(Refusal::UnsupportedOperation);
        }
        lane.write_control(&DataResponse::Ready { chunk_bytes: chunk })
            .await?;
        let call: CapabilityCall = receive_message(lane, bytes, chunk, expiry).await?;
        if call.channel != channel || call.request.operation != operation {
            return Err(Refusal::Protocol);
        }
        self.validate(peer, open).await?;
        let generation = self
            .hop
            .connector
            .managed_agent_generation(open.target)
            .ok_or(Refusal::TargetUnavailable)?;
        let caller = CapabilityCaller {
            target: open.target,
            verifier: open.verifier,
        };
        let receipt = self
            .retained
            .publication_receipt(open.target.scope, &call, generation);
        let reply = match receipt {
            Err(error) => Err(error),
            Ok(Some(reply)) => Ok(reply),
            Ok(None) => self.forward(peer, caller, call, generation).await?,
        };
        self.validate(peer, open).await?;
        self.check_generation(open.target, generation)?;
        let reply = encode(&reply)?;
        lane.write_control(&DataResponse::Reply { bytes: reply.len() })
            .await?;
        send_message(lane, &reply, chunk, expiry).await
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
        if let Some(action) = cancel_action(&call) {
            return match self.call(caller, action).await? {
                Response::Transfer(outcome) => outcome,
                _ => Err(Refusal::Protocol.into()),
            };
        }
        let publication = call.request.operation == contract::Operation::FilesUpload
            && matches!(call.request.args(), Ok(contract::Upload::Finish(_)));
        let address = self
            .data_endpoint
            .as_ref()
            .and_then(|endpoint| endpoint(caller.target.node))
            .ok_or(ErrorCode::CapabilityRemote)?;
        let request = encode(&call)?;
        let stream = self
            .connect_to(caller.target.node, address, data::ALPN)
            .await?;
        let mut lane = self.data.open(stream)?;
        let request_header = DataOpen {
            target: caller.target,
            verifier: caller.verifier,
            channel: call.channel,
            operation: call.request.operation,
            bytes: request.len(),
            chunk_bytes: lane.chunk_bytes(),
        };
        write_frame(lane.transport()?, &request_header).await?;
        let expiry = Instant::now() + CONTROL_TIMEOUT;
        let mut sent = false;
        let outcome = tokio::time::timeout_at(expiry, async {
            let chunk = match read_frame(lane.transport()?).await? {
                DataResponse::Ready { chunk_bytes }
                    if (1..=lane.chunk_bytes()).contains(&chunk_bytes) =>
                {
                    chunk_bytes
                }
                DataResponse::Refused { reason } => return Err(transfer_refusal(reason)),
                _ => return Err(Refusal::Protocol.into()),
            };
            sent = true;
            send_message(&mut lane, &request, chunk, expiry).await?;
            drop(request);
            match read_frame(lane.transport()?).await? {
                DataResponse::Reply { bytes } => receive_message::<
                    super::super::CapabilityResult<contract::Reply>,
                >(&mut lane, bytes, chunk, expiry)
                .await
                .map_err(Into::into),
                DataResponse::Refused { reason } => Err(transfer_refusal(reason)),
                _ => Err(Refusal::Protocol.into()),
            }
        })
        .await
        .unwrap_or(Err(ErrorCode::CapabilityUnavailable));
        match outcome {
            Ok(Ok(contract::Reply::Unknown | contract::Reply::Error(contract::Error::Unknown)))
                if publication =>
            {
                Err(ErrorCode::CapabilityPublishUncertain)
            }
            Err(_) if sent && publication => Err(ErrorCode::CapabilityPublishUncertain),
            Err(ErrorCode::CapabilityUnavailable) if sent => Err(ErrorCode::CapabilityChannelLost),
            Ok(result) => result,
            Err(error) => Err(error),
        }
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
